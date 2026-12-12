//! Module: hex_toolkit::desktop_shell
//! Purpose: Supply native desktop components with checked EWMH tasks, workspaces and actions.
//! Created: 2026-11-26
//! Architecture: An explicit HexTk display owns every X11 token. Immutable snapshots feed
//! panel/desktop widgets; asynchronous requests use the existing serialized X11 worker.
//! Geometry and struts use physical root coordinates; widget rendering keeps exact output scale.

use crate::gdk_desktop::GdkNativeDisplay;
use crate::x11::{
    X11Atom, X11AtomName, X11DesktopOperation as O, X11DesktopResult as R,
    X11NativeDesktopOperation, X11PeerWindow, X11PropertyData,
};
use crate::x11_worker::{X11Operation, X11OperationResult};
use std::collections::BTreeSet;

const CARDINAL: u32 = 6;
const WINDOW: u32 = 33;
const ATOM: u32 = 4;
const MAX_TASKS: usize = 1024;
const MAX_WORKSPACES: u32 = 64;
const MAX_TITLE_BYTES: usize = 1024;
const PAGER_SOURCE: u32 = 2;
const CURRENT_TIME: u32 = 0;
const ICONIC_STATE: u32 = 3;
const STATE_TOGGLE: u32 = 2;
const ALL_WORKSPACES: u32 = u32::MAX;
const STRUT_WORDS: usize = 12;

pub type DesktopShellResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopTask {
    pub window: u32,
    pub title: String,
    pub workspace: Option<u32>,
    pub minimized: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopSnapshot {
    pub tasks: Vec<DesktopTask>,
    pub active: Option<u32>,
    pub workspace: u32,
    pub workspace_names: Vec<String>,
    pub showing_desktop: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopTaskAction {
    Activate,
    Minimize,
    Close,
    ToggleMaximized,
}

/// Window IDs are observations on this display, never portable native tokens. Each action
/// requalifies its ID through the current connection. A client disappearing during a snapshot
/// is skipped; malformed global state and transport failures remain errors.
#[derive(Clone)]
pub struct DesktopShell {
    display: GdkNativeDisplay,
    root: X11PeerWindow,
}

impl DesktopShell {
    pub fn new(display: &GdkNativeDisplay) -> Self {
        Self {
            display: display.clone(),
            root: display.get_default_screen().get_root_window(),
        }
    }

    async fn execute(&self, operation: O) -> DesktopShellResult<R> {
        let pending = self
            .display
            .worker()
            .submit(X11Operation::Desktop(operation))
            .map_err(|error| error.error)?;
        match pending.await? {
            X11OperationResult::Desktop(result) => Ok(result),
            _ => Err("unexpected desktop reply".into()),
        }
    }

    async fn atom(&self, name: &[u8]) -> DesktopShellResult<X11Atom> {
        let pending = self
            .display
            .worker()
            .submit(X11Operation::InternAtom {
                name: X11AtomName::new(name.to_vec())?,
                only_if_exists: false,
            })
            .map_err(|error| error.error)?;
        match pending.await? {
            X11OperationResult::AtomInterned(Some(atom)) => Ok(atom),
            _ => Err("desktop atom unavailable".into()),
        }
    }

    async fn peer(&self, window: u32) -> DesktopShellResult<X11PeerWindow> {
        match self.execute(O::PeerWindow { id: window }).await? {
            R::PeerWindow(peer) => Ok(peer),
            _ => Err("desktop window unavailable".into()),
        }
    }

    async fn property(
        &self,
        peer: X11PeerWindow,
        name: &[u8],
        format: u8,
        property_type: Option<u32>,
    ) -> DesktopShellResult<Option<Vec<u8>>> {
        let R::Property(property) = self
            .execute(O::ReadProperty {
                window: Some(peer),
                name: X11AtomName::new(name.to_vec())?,
            })
            .await?
        else {
            return Err("unexpected desktop property reply".into());
        };
        let Some(property) = property.filter(|property| property.property_type.is_some()) else {
            return Ok(None);
        };
        if property.format != format
            || property.bytes_after != 0
            || property_type.is_some_and(|expected| {
                property.property_type.as_ref().map(|atom| atom.id()) != Some(expected)
            })
        {
            return Err("invalid desktop property type or incomplete value".into());
        }
        Ok(property.data.map(|data| data.encoded().to_vec()))
    }

    async fn words(
        &self,
        peer: X11PeerWindow,
        name: &[u8],
        kind: u32,
    ) -> DesktopShellResult<Vec<u32>> {
        let bytes = self
            .property(peer, name, 32, Some(kind))
            .await?
            .unwrap_or_default();
        if bytes.len() % size_of::<u32>() != 0 {
            return Err("invalid desktop word array".into());
        }
        Ok(bytes
            .chunks_exact(size_of::<u32>())
            .map(|word| u32::from_le_bytes(word.try_into().unwrap()))
            .collect())
    }

    async fn root_word(&self, name: &[u8], kind: u32) -> DesktopShellResult<Option<u32>> {
        let words = self.words(self.root, name, kind).await?;
        // xfwm4 publishes two words here; only the first is the authoritative active-window ID.
        // Other scalar properties still require a single protocol word.
        let xfwm_active = name == b"_NET_ACTIVE_WINDOW" && words.len() == 2;
        if words.len() > 1 && !xfwm_active {
            return Err(format!(
                "invalid desktop scalar {}: {words:?}",
                String::from_utf8_lossy(name)
            )
            .into());
        }
        Ok(words.first().copied())
    }

    pub async fn snapshot(&self) -> DesktopShellResult<DesktopSnapshot> {
        let count = self
            .root_word(b"_NET_NUMBER_OF_DESKTOPS", CARDINAL)
            .await?
            .unwrap_or(1)
            .clamp(1, MAX_WORKSPACES);
        let workspace = self
            .root_word(b"_NET_CURRENT_DESKTOP", CARDINAL)
            .await?
            .unwrap_or(0)
            .min(count - 1);
        let active = self
            .root_word(b"_NET_ACTIVE_WINDOW", WINDOW)
            .await?
            .filter(|id| *id != 0);
        let showing_desktop = self
            .root_word(b"_NET_SHOWING_DESKTOP", CARDINAL)
            .await?
            .unwrap_or(0)
            != 0;
        let names = self
            .property(self.root, b"_NET_DESKTOP_NAMES", 8, None)
            .await?
            .unwrap_or_default();
        let names: Vec<_> = names
            .split(|byte| *byte == 0)
            .filter(|name| !name.is_empty())
            .map(|name| String::from_utf8_lossy(name).into_owned())
            .collect();
        let workspace_names = (0..count)
            .map(|index| {
                names
                    .get(index as usize)
                    .cloned()
                    .unwrap_or_else(|| format!("Workspace {}", index + 1))
            })
            .collect();
        let ids = self.words(self.root, b"_NET_CLIENT_LIST", WINDOW).await?;
        if ids.len() > MAX_TASKS {
            return Err("too many desktop clients".into());
        }
        let skip = self.atom(b"_NET_WM_STATE_SKIP_TASKBAR").await?.id();
        let hidden = self.atom(b"_NET_WM_STATE_HIDDEN").await?.id();
        let desktop = self.atom(b"_NET_WM_WINDOW_TYPE_DESKTOP").await?.id();
        let dock = self.atom(b"_NET_WM_WINDOW_TYPE_DOCK").await?.id();
        let mut tasks = Vec::new();
        let mut seen = BTreeSet::new();
        for id in ids {
            if !seen.insert(id) {
                continue;
            }
            let read = async {
                let peer = self.peer(id).await?;
                let kinds = self.words(peer, b"_NET_WM_WINDOW_TYPE", ATOM).await?;
                let states = self.words(peer, b"_NET_WM_STATE", ATOM).await?;
                if kinds.contains(&desktop) || kinds.contains(&dock) || states.contains(&skip) {
                    return Ok::<_, Box<dyn std::error::Error>>(None);
                }
                let mut title = self.property(peer, b"_NET_WM_NAME", 8, None).await?;
                if title.as_ref().is_none_or(Vec::is_empty) {
                    title = self.property(peer, b"WM_NAME", 8, None).await?;
                }
                let title = title.unwrap_or_default();
                let title = String::from_utf8_lossy(&title[..title.len().min(MAX_TITLE_BYTES)])
                    .replace('\0', "");
                let desktops = self.words(peer, b"_NET_WM_DESKTOP", CARDINAL).await?;
                let workspace = desktops
                    .first()
                    .copied()
                    .filter(|value| *value != ALL_WORKSPACES);
                Ok(Some(DesktopTask {
                    window: id,
                    title: if title.is_empty() {
                        format!("Window {id}")
                    } else {
                        title
                    },
                    workspace,
                    minimized: states.contains(&hidden),
                }))
            }
            .await;
            if let Ok(Some(task)) = read {
                tasks.push(task);
            }
            if self.display.is_closed() {
                return Err("desktop connection closed".into());
            }
        }
        Ok(DesktopSnapshot {
            tasks,
            active,
            workspace,
            workspace_names,
            showing_desktop,
        })
    }

    async fn message(
        &self,
        window: X11PeerWindow,
        name: &[u8],
        payload: [u32; 5],
    ) -> DesktopShellResult<()> {
        let message_type = self.atom(name).await?;
        match self
            .execute(O::SelectedClientMessage {
                destination: self.root,
                window,
                message_type,
                payload,
                event_mask: crate::x11::X11EventMask::from_bits(
                    crate::x11::X11EventMask::SUBSTRUCTURE.bits()
                        | crate::x11::X11EventMask::SUBSTRUCTURE_REDIRECT.bits(),
                )?,
            })
            .await?
        {
            R::Sent(_) => Ok(()),
            _ => Err("desktop action was not sent".into()),
        }
    }

    pub async fn task_action(
        &self,
        window: u32,
        action: DesktopTaskAction,
    ) -> DesktopShellResult<()> {
        let window = self.peer(window).await?;
        match action {
            DesktopTaskAction::Activate => {
                self.message(
                    window,
                    b"_NET_ACTIVE_WINDOW",
                    [PAGER_SOURCE, CURRENT_TIME, 0, 0, 0],
                )
                .await
            }
            DesktopTaskAction::Minimize => {
                self.message(window, b"WM_CHANGE_STATE", [ICONIC_STATE, 0, 0, 0, 0])
                    .await
            }
            DesktopTaskAction::Close => {
                self.message(
                    window,
                    b"_NET_CLOSE_WINDOW",
                    [CURRENT_TIME, PAGER_SOURCE, 0, 0, 0],
                )
                .await
            }
            DesktopTaskAction::ToggleMaximized => {
                let vertical = self.atom(b"_NET_WM_STATE_MAXIMIZED_VERT").await?.id();
                let horizontal = self.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ").await?.id();
                self.message(
                    window,
                    b"_NET_WM_STATE",
                    [STATE_TOGGLE, vertical, horizontal, PAGER_SOURCE, 0],
                )
                .await
            }
        }
    }

    pub async fn switch_workspace(&self, workspace: u32) -> DesktopShellResult<()> {
        let count = self
            .root_word(b"_NET_NUMBER_OF_DESKTOPS", CARDINAL)
            .await?
            .unwrap_or(1);
        if workspace >= count {
            return Err("workspace does not exist".into());
        }
        self.message(
            self.root,
            b"_NET_CURRENT_DESKTOP",
            [workspace, CURRENT_TIME, 0, 0, 0],
        )
        .await
    }

    pub async fn show_desktop(&self, show: bool) -> DesktopShellResult<()> {
        self.message(
            self.root,
            b"_NET_SHOWING_DESKTOP",
            [u32::from(show), 0, 0, 0, 0],
        )
        .await
    }

    /// Reserve a top-edge panel in physical root coordinates. The owning component releases
    /// the reservation by destroying its window. Non-top outputs do not reserve unrelated rows.
    pub async fn reserve_top_panel(
        &self,
        window: u32,
        x: u32,
        width: u32,
        height: u32,
        top: u32,
    ) -> DesktopShellResult<()> {
        let window = self.peer(window).await?;
        let mut words = [0; STRUT_WORDS];
        let native_reservation = [x, top, width, height];
        if top == 0 && width > 0 {
            words[2] = height;
            words[8] = x;
            words[9] = x
                .checked_add(width - 1)
                .ok_or("panel reservation overflow")?;
        }
        for (name, values) in [
            (
                crate::desktop_wm::PANEL_RESERVATION_PROPERTY,
                native_reservation.as_slice(),
            ),
            (b"_NET_WM_STRUT_PARTIAL".as_slice(), words.as_slice()),
            (b"_NET_WM_STRUT".as_slice(), &words[..4]),
        ] {
            let property = self.atom(name).await?;
            let property_type = self.atom(b"CARDINAL").await?;
            let data = X11PropertyData::from_words(values.to_vec())?;
            match self
                .execute(O::Native(X11NativeDesktopOperation::PeerPropertyChange {
                    window,
                    property,
                    property_type,
                    data,
                }))
                .await?
            {
                R::Native(_) => (),
                _ => return Err("panel reservation was not sent".into()),
            }
        }
        Ok(())
    }
}

/// Native component layout preferences use logical units. They do not change monitor scales
/// and contain no executable commands. The optional directory is an absolute user-selected path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopComponentPreferences {
    pub panel_height: i32,
    pub desktop_color: String,
    pub desktop_directory: Option<std::path::PathBuf>,
}

impl Default for DesktopComponentPreferences {
    fn default() -> Self {
        Self {
            panel_height: Self::DEFAULT_PANEL_HEIGHT,
            desktop_color: "#253b53".into(),
            desktop_directory: None,
        }
    }
}

impl DesktopComponentPreferences {
    pub const DEFAULT_PANEL_HEIGHT: i32 = 36;
    pub const MIN_PANEL_HEIGHT: i32 = 16;
    pub const MAX_PANEL_HEIGHT: i32 = 128;

    pub fn path_for(scales: &std::path::Path) -> std::path::PathBuf {
        scales.with_extension("desktop.json")
    }

    pub fn validate(&self) -> Result<(), crate::display_scaling::OutputScaleConfigError> {
        use crate::display_scaling::OutputScaleConfigError::Invalid;
        const RGB_TEXT_LENGTH: usize = 7;
        if !(Self::MIN_PANEL_HEIGHT..=Self::MAX_PANEL_HEIGHT).contains(&self.panel_height) {
            return Err(Invalid("native panel height is outside its logical range"));
        }
        if self.desktop_color.len() != RGB_TEXT_LENGTH
            || !self.desktop_color.starts_with('#')
            || !self.desktop_color.as_bytes()[1..]
                .iter()
                .all(u8::is_ascii_hexdigit)
        {
            return Err(Invalid("desktop color must be #RRGGBB"));
        }
        if let Some(path) = &self.desktop_directory {
            if !path.is_absolute()
                || path
                    .to_str()
                    .is_none_or(|value| value.chars().any(char::is_control))
            {
                return Err(Invalid("desktop directory must be an absolute UTF-8 path"));
            }
        }
        Ok(())
    }

    pub fn load(
        path: &std::path::Path,
    ) -> Result<Self, crate::display_scaling::OutputScaleConfigError> {
        use crate::display_scaling::OutputScaleConfigError as E;
        use std::io::Read;
        const MAX_BYTES: u64 = 4096;
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
        if bytes.len() as u64 > MAX_BYTES {
            return Err(E::Invalid("native desktop preferences are too large"));
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let root = value
            .as_object()
            .ok_or(E::Invalid("expected native desktop object"))?;
        if root.len() != 4
            || root.keys().any(|key| {
                ![
                    "version",
                    "panel_height",
                    "desktop_color",
                    "desktop_directory",
                ]
                .contains(&key.as_str())
            })
            || root.get("version").and_then(serde_json::Value::as_u64) != Some(1)
        {
            return Err(E::Invalid("unknown native desktop fields or version"));
        }
        let preferences = Self {
            panel_height: root
                .get("panel_height")
                .and_then(serde_json::Value::as_i64)
                .and_then(|value| i32::try_from(value).ok())
                .ok_or(E::Invalid("invalid panel height"))?,
            desktop_color: root
                .get("desktop_color")
                .and_then(serde_json::Value::as_str)
                .ok_or(E::Invalid("invalid desktop color"))?
                .into(),
            desktop_directory: match root.get("desktop_directory") {
                Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(value)) => Some(value.into()),
                _ => return Err(E::Invalid("invalid desktop directory")),
            },
        };
        preferences.validate()?;
        Ok(preferences)
    }

    pub fn save(
        &self,
        path: &std::path::Path,
    ) -> Result<(), crate::display_scaling::OutputScaleConfigError> {
        self.validate()?;
        crate::display_scaling::replace_private_file(
            path,
            &serde_json::to_vec_pretty(&serde_json::json!({
                "version":1,"panel_height":self.panel_height,"desktop_color":self.desktop_color,"desktop_directory":self.desktop_directory
            }))?,
        )
    }
}
