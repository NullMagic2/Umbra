//! Module: hex_toolkit::desktop_panel
//! Purpose: Serve the Xfce panel control protocol and persist native launcher items.
//! Created: 2026-12-06
//! Architecture: One nonqueued D-Bus owner validates requests on a bounded worker and awaits
//! explicit UI completion. The caller owns native actions; no GTK plugins or legacy ABI load.
//! Launcher records contain desktop-entry IDs, never shell commands or arbitrary executable paths.

#[path = "desktop_panel/layout.rs"]
pub mod layout;
#[path = "desktop_panel/reservation.rs"]
pub mod reservation;
#[path = "desktop_panel/visibility.rs"]
pub mod visibility;

use self::layout::PanelLayout;

use crate::desktop_bus::{
    BUS_NO_REPLY_EXPECTED, BusMessage, BusMessageKind, BusValue, DesktopBusConnection,
};
use crate::display_scaling::{OutputScaleConfigError, replace_private_file};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::Duration;

pub const PANEL_SERVICE: &str = "org.xfce.Panel";
pub const PANEL_PATH: &str = "/org/xfce/Panel";
pub const MAX_PANEL_LAUNCHERS: usize = 32;
const MAX_RECORD_BYTES: usize = 64 * 1024;
const PANEL_ITEMS_VERSION: u64 = 4;
const PLACEMENT_PANEL_ITEMS_VERSION: u64 = 3;
const OUTPUT_PANEL_ITEMS_VERSION: u64 = 2;
const LEGACY_PANEL_ITEMS_VERSION: u64 = 1;
const LEGACY_RECORD_FIELDS: usize = 2;
const PANEL_RECORD_FIELDS: usize = 5;
const PANEL_CONFIGURATION_FIELDS: usize = 5;
const PLACEMENT_CONFIGURATION_FIELDS: usize = 4;
const OUTPUT_CONFIGURATION_FIELDS: usize = 3;
pub const MAX_PANELS: usize = 32;
pub const MIN_PANEL_HEIGHT: i32 =
    crate::desktop_shell::DesktopComponentPreferences::MIN_PANEL_HEIGHT;
pub const MAX_PANEL_HEIGHT: i32 =
    crate::desktop_shell::DesktopComponentPreferences::MAX_PANEL_HEIGHT;
const COMPLETION_CAPACITY: usize = 1;
const MAX_ARGUMENTS: usize = 64;
const MAX_ARGUMENT_BYTES: usize = 4096;
const MAX_NAME_BYTES: usize = 128;
const MAX_PENDING_CALLS: usize = 16;
const RECEIVE_STEP: Duration = Duration::from_millis(20);
const COMPLETION_TIMEOUT: Duration = Duration::from_secs(4);
const DO_NOT_QUEUE: u32 = 4;
const PRIMARY_OWNER: u32 = 1;
const INTROSPECT: &str = "org.freedesktop.DBus.Introspectable";
const PEER: &str = "org.freedesktop.DBus.Peer";

pub const PANEL_INTROSPECTION: &str = r#"<node name="/org/xfce/Panel">
 <interface name="org.xfce.Panel">
  <method name="DisplayPreferencesDialog"><arg name="active" direction="in" type="u"/><arg name="socket_id" direction="in" type="u"/></method>
  <method name="DisplayItemsDialog"><arg name="active" direction="in" type="u"/></method>
  <method name="Save"/>
  <method name="AddNewItem"><arg name="plugin_name" direction="in" type="s"/><arg name="arguments" direction="in" type="as"/></method>
  <method name="PluginEvent"><arg name="plugin_name" direction="in" type="s"/><arg name="name" direction="in" type="s"/><arg name="value" direction="in" type="v"/><arg name="succeed" direction="out" type="b"/></method>
  <method name="Terminate"><arg name="restart" direction="in" type="b"/></method>
 </interface>
 <interface name="org.freedesktop.DBus.Introspectable"><method name="Introspect"><arg name="xml" direction="out" type="s"/></method></interface>
 <interface name="org.freedesktop.DBus.Peer"><method name="Ping"/></interface>
</node>"#;

#[derive(Clone, Debug, PartialEq)]
pub enum PanelRequest {
    DisplayPreferences {
        active: u32,
        socket_id: u32,
    },
    DisplayItems {
        active: u32,
    },
    Save,
    AddNewItem {
        plugin: String,
        arguments: Vec<String>,
    },
    PluginEvent {
        plugin: String,
        name: String,
        value: BusValue,
    },
    Terminate {
        restart: bool,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum PanelResponse {
    Done,
    EventHandled(bool),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PanelError {
    pub name: &'static str,
    pub message: String,
}

impl PanelError {
    pub fn invalid(message: impl Into<String>) -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.InvalidArgs",
            message: message.into(),
        }
    }
    pub fn unsupported(message: impl Into<String>) -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.NotSupported",
            message: message.into(),
        }
    }
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            name: "org.freedesktop.DBus.Error.Failed",
            message: message.into(),
        }
    }
}

impl std::fmt::Display for PanelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.name, self.message)
    }
}

impl std::error::Error for PanelError {}

pub struct PanelCall {
    pub request: PanelRequest,
    active: Arc<AtomicBool>,
    completion: mpsc::SyncSender<Result<PanelResponse, PanelError>>,
}

impl PanelCall {
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    pub fn complete(self, response: Result<PanelResponse, PanelError>) {
        let _ = self.completion.send(response);
    }
}

/// The connection is private to the worker; drop joins it and releases the well-known name.
/// UI calls are bounded, caller-driven and acknowledged only after native action completion.
/// A timed-out queued action is canceled; a running action may already have applied.
pub struct PanelService {
    owner: String,
    requests: mpsc::Receiver<PanelCall>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl PanelService {
    pub fn connect_session() -> Result<Self, Box<dyn std::error::Error>> {
        Self::connect(DesktopBusConnection::connect_session()?)
    }

    pub fn connect(mut bus: DesktopBusConnection) -> Result<Self, Box<dyn std::error::Error>> {
        if bus.request_name(PANEL_SERVICE, DO_NOT_QUEUE)? != PRIMARY_OWNER {
            return Err("another panel already owns org.xfce.Panel".into());
        }
        let owner = bus.unique_name().to_owned();
        let (sender, requests) = mpsc::sync_channel(MAX_PENDING_CALLS);
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let worker = std::thread::Builder::new()
            .name("hexface-panel-bus".into())
            .spawn(move || serve(&mut bus, sender, stopped))?;
        Ok(Self {
            owner,
            requests,
            stop,
            worker: Some(worker),
        })
    }

    pub fn owner(&self) -> &str {
        &self.owner
    }

    pub fn try_next(&self) -> Result<Option<PanelCall>, PanelError> {
        match self.requests.try_recv() {
            Ok(call) => Ok(Some(call)),
            Err(mpsc::TryRecvError::Empty) => Ok(None),
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(PanelError::failed("panel service connection closed"))
            }
        }
    }
}

impl Drop for PanelService {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

fn serve(
    bus: &mut DesktopBusConnection,
    requests: mpsc::SyncSender<PanelCall>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::Acquire) {
        let message = match bus.receive(RECEIVE_STEP) {
            Ok(Some(message)) => message,
            Ok(None) => continue,
            Err(_) => return,
        };
        if message.kind != BusMessageKind::MethodCall {
            continue;
        }
        let response = match parse(&message) {
            Ok(ParsedRequest::Immediate(body)) => Ok(body),
            Err(error) => Err(error),
            Ok(ParsedRequest::Action(request)) => {
                let event = matches!(&request, PanelRequest::PluginEvent { .. });
                let (completion, response) = mpsc::sync_channel(COMPLETION_CAPACITY);
                let active = Arc::new(AtomicBool::new(true));
                let call = PanelCall {
                    request,
                    active: active.clone(),
                    completion,
                };
                if requests.try_send(call).is_err() {
                    Err(PanelError::failed(
                        "native panel request capacity exhausted",
                    ))
                } else {
                    let response = response.recv_timeout(COMPLETION_TIMEOUT);
                    active.store(false, Ordering::Release);
                    match response {
                        Ok(Ok(PanelResponse::EventHandled(handled))) if event => {
                            Ok(vec![BusValue::Bool(handled)])
                        }
                        Ok(Ok(PanelResponse::Done)) if !event => Ok(vec![]),
                        Ok(Ok(_)) => Err(PanelError::failed(
                            "native panel returned an incompatible response",
                        )),
                        Ok(Err(error)) => Err(error),
                        Err(_) => Err(PanelError::failed(
                            "native panel completion timed out; a running action may have applied",
                        )),
                    }
                }
            }
        };
        if message.flags & BUS_NO_REPLY_EXPECTED != 0 {
            continue;
        }
        let result = match response {
            Ok(body) => bus.reply(&message, body),
            Err(error) => {
                bus.reply_error(&message, error.name, vec![BusValue::String(error.message)])
            }
        };
        if result.is_err() {
            return;
        }
    }
}

enum ParsedRequest {
    Immediate(Vec<BusValue>),
    Action(PanelRequest),
}

fn parse(message: &BusMessage) -> Result<ParsedRequest, PanelError> {
    if message.path.as_deref() != Some(PANEL_PATH) {
        return Err(PanelError {
            name: "org.freedesktop.DBus.Error.UnknownObject",
            message: "unknown panel object".into(),
        });
    }
    match (
        message.interface.as_deref(),
        message.member.as_deref(),
        message.body.as_slice(),
    ) {
        (Some(INTROSPECT), Some("Introspect"), []) => {
            return Ok(ParsedRequest::Immediate(vec![BusValue::String(
                PANEL_INTROSPECTION.into(),
            )]));
        }
        (Some(PEER), Some("Ping"), []) => return Ok(ParsedRequest::Immediate(vec![])),
        (Some(PANEL_SERVICE) | None, _, _) => (),
        _ => {
            return Err(PanelError {
                name: "org.freedesktop.DBus.Error.UnknownMethod",
                message: "unknown panel interface or method".into(),
            });
        }
    }
    let action = match (message.member.as_deref(), message.body.as_slice()) {
        (Some("DisplayPreferencesDialog"), [BusValue::U32(active), BusValue::U32(socket_id)]) => {
            PanelRequest::DisplayPreferences {
                active: *active,
                socket_id: *socket_id,
            }
        }
        (Some("DisplayItemsDialog"), [BusValue::U32(active)]) => {
            PanelRequest::DisplayItems { active: *active }
        }
        (Some("Save"), []) => PanelRequest::Save,
        (
            Some("AddNewItem"),
            [
                BusValue::String(plugin),
                BusValue::Array {
                    element_signature,
                    values,
                },
            ],
        ) if element_signature == "s" && values.len() <= MAX_ARGUMENTS => {
            name_valid(plugin)?;
            let mut arguments = Vec::with_capacity(values.len());
            for value in values {
                let BusValue::String(value) = value else {
                    return Err(PanelError::invalid("expected string arguments"));
                };
                if value.len() > MAX_ARGUMENT_BYTES || value.contains('\0') {
                    return Err(PanelError::invalid("panel argument limit"));
                }
                arguments.push(value.clone());
            }
            PanelRequest::AddNewItem {
                plugin: plugin.clone(),
                arguments,
            }
        }
        (
            Some("PluginEvent"),
            [
                BusValue::String(plugin),
                BusValue::String(name),
                BusValue::Variant(value),
            ],
        ) => {
            name_valid(plugin)?;
            name_valid(name)?;
            if message
                .encode()
                .map_err(|error| PanelError::invalid(error.to_string()))?
                .len()
                > MAX_RECORD_BYTES
            {
                return Err(PanelError::invalid("panel event payload limit"));
            }
            PanelRequest::PluginEvent {
                plugin: plugin.clone(),
                name: name.clone(),
                value: *value.clone(),
            }
        }
        (Some("Terminate"), [BusValue::Bool(restart)]) => {
            PanelRequest::Terminate { restart: *restart }
        }
        (
            Some(
                "DisplayPreferencesDialog"
                | "DisplayItemsDialog"
                | "Save"
                | "AddNewItem"
                | "PluginEvent"
                | "Terminate",
            ),
            _,
        ) => return Err(PanelError::invalid("panel method signature mismatch")),
        _ => {
            return Err(PanelError {
                name: "org.freedesktop.DBus.Error.UnknownMethod",
                message: "unknown panel method".into(),
            });
        }
    };
    Ok(ParsedRequest::Action(action))
}

fn name_valid(name: &str) -> Result<(), PanelError> {
    if name.is_empty() || name.len() > MAX_NAME_BYTES || name.chars().any(char::is_control) {
        return Err(PanelError::invalid("panel name"));
    }
    Ok(())
}

/// Output connector names are stable keys; numeric IDs remain allocated across disconnects.
/// Legacy launchers seed newly discovered panels. Imports map private item IDs to original
/// desktop-entry IDs, preserving the registry's desktop-file activation identity.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PanelItems {
    pub launchers: Vec<String>,
    pub panels: BTreeMap<String, PanelConfiguration>,
    pub selected_panel: Option<String>,
    pub imports: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PanelConfiguration {
    pub id: u32,
    pub height: Option<i32>,
    pub layout: PanelLayout,
    pub visibility: visibility::VisibilitySettings,
    pub launchers: Vec<String>,
}

fn launcher_id_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ARGUMENT_BYTES
        && id.ends_with(".desktop")
        && !id.contains('/')
        && !id.chars().any(char::is_control)
}

fn launchers_valid(ids: &[String]) -> bool {
    ids.len() <= MAX_PANEL_LAUNCHERS && ids.iter().all(|id| launcher_id_valid(id))
}

impl PanelItems {
    pub fn path_for(scales: &Path) -> PathBuf {
        scales.with_extension("panel.json")
    }

    pub fn imports_path_for(scales: &Path) -> PathBuf {
        scales.with_extension("panel-imports")
    }

    pub fn bind_panels(&mut self, outputs: &[String]) -> Result<bool, OutputScaleConfigError> {
        let mut updated = self.clone();
        for output in outputs {
            if !updated.panels.contains_key(output)
                && !updated
                    .panels
                    .iter()
                    .any(|(key, panel)| panel.layout.output.as_ref().unwrap_or(key) == output)
            {
                let id = match updated.panels.values().map(|panel| panel.id).max() {
                    Some(id) => id
                        .checked_add(1)
                        .ok_or(OutputScaleConfigError::Invalid("panel ID capacity"))?,
                    None => 0,
                };
                updated.panels.insert(
                    output.clone(),
                    PanelConfiguration {
                        id,
                        height: None,
                        layout: PanelLayout::default(),
                        visibility: visibility::VisibilitySettings::default(),
                        launchers: updated.launchers.clone(),
                    },
                );
            }
        }
        let connected = |key: &String| {
            updated.panels.get(key).is_some_and(|panel| {
                outputs
                    .iter()
                    .any(|output| output == panel.layout.output.as_ref().unwrap_or(key))
            })
        };
        if updated
            .selected_panel
            .as_ref()
            .is_none_or(|key| !connected(key))
        {
            updated.selected_panel = updated.panels.keys().find(|key| connected(key)).cloned();
        }
        updated.validate()?;
        let changed = *self != updated;
        *self = updated;
        Ok(changed)
    }

    pub fn for_panel(&self, output: &str) -> Option<&PanelConfiguration> {
        self.panels.get(output)
    }

    pub fn panel_mut(&mut self, output: &str) -> Option<&mut PanelConfiguration> {
        self.panels.get_mut(output)
    }

    pub fn output_for_id(&self, id: u32) -> Option<&str> {
        self.panels
            .iter()
            .find_map(|(key, panel)| (panel.id == id).then_some(key.as_str()))
    }

    pub fn discard_unused_imports(&mut self) -> Vec<String> {
        let used: BTreeSet<_> = self
            .launchers
            .iter()
            .chain(self.panels.values().flat_map(|panel| &panel.launchers))
            .collect();
        let unused: Vec<_> = self
            .imports
            .keys()
            .filter(|id| !used.contains(id))
            .cloned()
            .collect();
        for id in &unused {
            self.imports.remove(id);
        }
        unused
    }

    pub fn validate(&self) -> Result<(), OutputScaleConfigError> {
        let mut ids = BTreeSet::new();
        if !launchers_valid(&self.launchers)
            || self.panels.len() > MAX_PANELS
            || self.panels.iter().any(|(key, panel)| {
                key.is_empty()
                    || key.len() > MAX_ARGUMENT_BYTES
                    || key.chars().any(char::is_control)
                    || !ids.insert(panel.id)
                    || panel.height.is_some_and(|height| {
                        !(MIN_PANEL_HEIGHT..=MAX_PANEL_HEIGHT).contains(&height)
                    })
                    || panel.layout.validate().is_err()
                    || panel.visibility.validate().is_err()
                    || !launchers_valid(&panel.launchers)
            })
            || self
                .selected_panel
                .as_ref()
                .is_some_and(|key| !self.panels.contains_key(key))
            || self.imports.len() > MAX_PANEL_LAUNCHERS
            || self
                .imports
                .iter()
                .any(|(id, original)| !launcher_id_valid(id) || !launcher_id_valid(original))
        {
            return Err(OutputScaleConfigError::Invalid(
                "invalid native panels, launcher IDs or capacity",
            ));
        }
        Ok(())
    }

    pub fn load(path: &Path) -> Result<Self, OutputScaleConfigError> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_RECORD_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(OutputScaleConfigError::Invalid("panel record too large"));
        }
        let value: serde_json::Value = serde_json::from_slice(&bytes)?;
        let root = value
            .as_object()
            .ok_or(OutputScaleConfigError::Invalid("panel record object"))?;
        let version = root.get("version").and_then(serde_json::Value::as_u64);
        let legacy = version == Some(LEGACY_PANEL_ITEMS_VERSION);
        if !(legacy && root.len() == LEGACY_RECORD_FIELDS
            || matches!(
                version,
                Some(
                    OUTPUT_PANEL_ITEMS_VERSION
                        | PLACEMENT_PANEL_ITEMS_VERSION
                        | PANEL_ITEMS_VERSION
                )
            ) && root.len() == PANEL_RECORD_FIELDS)
        {
            return Err(OutputScaleConfigError::Invalid(
                "panel record fields or version",
            ));
        }
        let launchers = parse_launchers(root.get("launchers"))?;
        let mut items = Self {
            launchers,
            ..Self::default()
        };
        if !legacy {
            let panels = root
                .get("panels")
                .and_then(serde_json::Value::as_object)
                .ok_or(OutputScaleConfigError::Invalid(
                    "panel configuration object",
                ))?;
            for (key, value) in panels {
                let panel = value
                    .as_object()
                    .ok_or(OutputScaleConfigError::Invalid("panel configuration"))?;
                if panel.len()
                    != if version == Some(PANEL_ITEMS_VERSION) {
                        PANEL_CONFIGURATION_FIELDS
                    } else if version == Some(PLACEMENT_PANEL_ITEMS_VERSION) {
                        PLACEMENT_CONFIGURATION_FIELDS
                    } else {
                        OUTPUT_CONFIGURATION_FIELDS
                    }
                {
                    return Err(OutputScaleConfigError::Invalid(
                        "panel configuration fields",
                    ));
                }
                let id = panel
                    .get("id")
                    .and_then(serde_json::Value::as_u64)
                    .and_then(|id| u32::try_from(id).ok())
                    .ok_or(OutputScaleConfigError::Invalid("panel ID"))?;
                let height = match panel.get("height") {
                    Some(serde_json::Value::Null) => None,
                    Some(value) => Some(
                        value
                            .as_i64()
                            .and_then(|value| i32::try_from(value).ok())
                            .ok_or(OutputScaleConfigError::Invalid("panel height"))?,
                    ),
                    None => return Err(OutputScaleConfigError::Invalid("panel height")),
                };
                items.panels.insert(
                    key.clone(),
                    PanelConfiguration {
                        id,
                        height,
                        layout: if matches!(
                            version,
                            Some(PLACEMENT_PANEL_ITEMS_VERSION | PANEL_ITEMS_VERSION)
                        ) {
                            PanelLayout::parse(
                                panel.get("layout").ok_or(OutputScaleConfigError::Invalid(
                                    "missing panel layout",
                                ))?,
                            )
                            .map_err(|_| OutputScaleConfigError::Invalid("invalid panel layout"))?
                        } else {
                            PanelLayout::default()
                        },
                        visibility: if version == Some(PANEL_ITEMS_VERSION) {
                            visibility::VisibilitySettings::parse(panel.get("visibility").ok_or(
                                OutputScaleConfigError::Invalid("missing panel visibility"),
                            )?)
                            .map_err(|_| {
                                OutputScaleConfigError::Invalid("invalid panel visibility")
                            })?
                        } else {
                            visibility::VisibilitySettings::default()
                        },
                        launchers: parse_launchers(panel.get("launchers"))?,
                    },
                );
            }
            items.selected_panel = match root.get("selected_panel") {
                Some(serde_json::Value::Null) => None,
                Some(serde_json::Value::String(key)) => Some(key.clone()),
                _ => return Err(OutputScaleConfigError::Invalid("selected panel")),
            };
            let imports = root
                .get("imports")
                .and_then(serde_json::Value::as_object)
                .ok_or(OutputScaleConfigError::Invalid("panel imports"))?;
            for (id, original) in imports {
                items.imports.insert(
                    id.clone(),
                    original
                        .as_str()
                        .ok_or(OutputScaleConfigError::Invalid("import desktop ID"))?
                        .to_owned(),
                );
            }
        }
        items.validate()?;
        Ok(items)
    }

    pub fn backup_before_upgrade(path: &Path) -> std::io::Result<()> {
        backup_legacy_record(
            path,
            PANEL_ITEMS_VERSION,
            &[
                LEGACY_PANEL_ITEMS_VERSION,
                OUTPUT_PANEL_ITEMS_VERSION,
                PLACEMENT_PANEL_ITEMS_VERSION,
            ],
        )
    }

    pub fn save(&self, path: &Path) -> Result<(), OutputScaleConfigError> {
        self.validate()?;
        let panels: BTreeMap<_, _> = self.panels.iter().map(|(key, panel)| (key, serde_json::json!({"id": panel.id, "height":panel.height, "layout":panel.layout.value(), "visibility":panel.visibility.value(), "launchers":panel.launchers}))).collect();
        let bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version":PANEL_ITEMS_VERSION,"launchers":self.launchers,"panels":panels,
            "selected_panel":self.selected_panel,"imports":self.imports
        }))?;
        if bytes.len() > MAX_RECORD_BYTES {
            return Err(OutputScaleConfigError::Invalid("panel record too large"));
        }
        Self::backup_before_upgrade(path)?;
        replace_private_file(path, &bytes)
    }
}

/// Keep the exact input before upgrading a known native record schema. Unknown versions reject
/// publication even when a caller holds an older in-memory draft. Backups never overwrite.
pub fn backup_legacy_record(path: &Path, current: u64, known_older: &[u64]) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    const MAX_BACKUP_ATTEMPTS: u32 = 4096;
    let metadata = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let invalid = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "unsupported existing panel record; refusing overwrite",
        )
    };
    if !metadata.is_file() || metadata.len() > MAX_RECORD_BYTES as u64 {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_RECORD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECORD_BYTES {
        return Err(invalid());
    }
    let value: serde_json::Value = serde_json::from_slice(&bytes)?;
    let version = value["version"].as_u64().ok_or_else(invalid)?;
    if version == current {
        return Ok(());
    }
    if !known_older.contains(&version) {
        return Err(invalid());
    }
    let parent = path.parent().ok_or_else(invalid)?;
    let name = path.file_name().ok_or_else(invalid)?.to_string_lossy();
    for attempt in 0..MAX_BACKUP_ATTEMPTS {
        let backup = parent.join(format!("{name}.pre-v{current}-{attempt}.bak"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(backup)
        {
            Ok(mut file) => {
                file.write_all(&bytes)?;
                file.sync_all()?;
                return Ok(());
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e),
        }
    }
    Err(std::io::Error::other("panel migration backup capacity"))
}

fn parse_launchers(
    value: Option<&serde_json::Value>,
) -> Result<Vec<String>, OutputScaleConfigError> {
    let values = value
        .and_then(serde_json::Value::as_array)
        .ok_or(OutputScaleConfigError::Invalid("panel launcher array"))?;
    if values.len() > MAX_PANEL_LAUNCHERS {
        return Err(OutputScaleConfigError::Invalid("panel launcher capacity"));
    }
    values
        .iter()
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .ok_or(OutputScaleConfigError::Invalid("panel launcher ID"))
        })
        .collect()
}
