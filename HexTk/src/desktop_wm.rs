//! Module: hex_toolkit.desktop_wm
//! Purpose: Own native desktop window frames and physical per-output placement policy.
//! Created: 2026-11-27
//! Architecture: One explicit X11 owner manages foreign clients. Rational output scales drive
//! decorations; dock reservations constrain maximization while fullscreen uses output bounds.
//! The session host invokes this manager before starting its native desktop components.

use crate::desktop_snap::{
    DesktopSnapConstraints, DesktopSnapController, DesktopSnapDragAnchor,
    DesktopSnapInteractionKind, DesktopSnapLayout, DesktopSnapPoint, DesktopSnapPreviewGeometry,
    DesktopSnapRequest, DesktopSnapRestoreGeometry, DesktopSnapSize, DesktopSnapState,
    DesktopSnapTarget, SNAP_DRAG_ACTIVATION_LOGICAL, SNAP_LAYOUTS_PROPERTY, SNAP_PREVIEW_PROPERTY,
    SNAP_PROTOCOL_VERSION, SNAP_REQUEST_PROPERTY, SNAP_STATE_PROPERTY,
};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::scaling::ScaleFactor;
use crate::surface::{CpuSurface, RgbaPixel};
use crate::x11::drag_grab::X11DragGrabLease;
use crate::x11::outputs::X11OutputOptions;
use crate::x11::wm::{X11WmConfigure, X11WmRequest};
use crate::x11::*;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

mod keyboard;
mod picker;
mod preview;

pub const OUTPUT_WORKAREAS_PROPERTY: &[u8] = b"_HEXTK_OUTPUT_WORKAREAS";
pub const PANEL_RESERVATION_PROPERTY: &[u8] = b"_HEXTK_PANEL_RESERVATION";
pub const WORKAREA_VERSION: u32 = 1;
pub const WORKAREA_RECORD_WORDS: usize = 8;
pub const FRAME_BORDER_LOGICAL: i64 = 4;
pub const FRAME_TITLE_LOGICAL: i64 = 32;
const FRAME_BUTTON_LOGICAL: i64 = 32;
const FRAME_BUTTON_COUNT: i64 = 3;
const TITLE_FONT_LOGICAL: f64 = 13.0;
const TITLE_BASELINE_LOGICAL: f64 = 22.0;
const TITLE_MARGIN_LOGICAL: f64 = 10.0;
const POINTS_PER_INCH: f64 = 72.0;
const MAX_TITLE_FONT_LOGICAL: f64 = 256.0;
const MAX_TITLE_CHARACTERS: usize = 128;
const MAX_CLIENTS: usize = 1024;
const DEFAULT_WORKSPACES: u32 = 4;
const MAX_WORKSPACES: u32 = 64;
const ALL_WORKSPACES: u32 = u32::MAX;
const ICCCM_NORMAL: u32 = 1;
const ICCCM_ICONIC: u32 = 3;
const MOTIF_DECORATIONS: u32 = 1 << 1;
const HINT_MIN_SIZE: u32 = 1 << 4;
const HINT_MAX_SIZE: u32 = 1 << 5;
const HINT_RESIZE_INC: u32 = 1 << 6;
const HINT_ASPECT: u32 = 1 << 7;
const HINT_BASE_SIZE: u32 = 1 << 8;
const INPUT_HINT: u32 = 1;
const POLL_INTERVAL: Duration = Duration::from_millis(20);
const REFRESH_INTERVAL: Duration = Duration::from_millis(250);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_EVENT_BATCH: usize = 256;
const RECOVERY_CAPACITY_GROWTH: u32 = 2;
const PRIMARY_BUTTON: u8 = 1;
const KEYSYM_ESCAPE: u32 = 0xff1b;
const EDGE_LEFT: u8 = 1;
const EDGE_RIGHT: u8 = 2;
const EDGE_TOP: u8 = 4;
const EDGE_BOTTOM: u8 = 8;
const MOVERESIZE_MOVE: u32 = 8;
const MOVERESIZE_CANCEL: u32 = 11;
const BAD_WINDOW: u8 = 3;
const NORMAL_CROSSING: u8 = 0;

pub type DesktopWmResult<T> = Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopWmOutput {
    pub name: String,
    pub bounds: PixelRect,
    pub scale: ScaleFactor,
    pub primary: bool,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct DesktopFrameExtents {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

impl DesktopFrameExtents {
    pub fn for_scale(scale: ScaleFactor, decorated: bool, fullscreen: bool) -> Self {
        if !decorated || fullscreen {
            return Self::default();
        }
        let border = scale
            .snap_edge(FRAME_BORDER_LOGICAL)
            .expect("bounded frame border") as u32;
        let title = scale
            .snap_edge(FRAME_TITLE_LOGICAL)
            .expect("bounded frame title") as u32;
        Self {
            left: border,
            right: border,
            top: title,
            bottom: border,
        }
    }

    pub fn outer(self, client: PixelRect) -> PixelRect {
        rect(
            client.x() - i64::from(self.left),
            client.y() - i64::from(self.top),
            client.width().saturating_add(self.left + self.right),
            client.height().saturating_add(self.top + self.bottom),
        )
    }

    pub fn inner(self, frame: PixelRect) -> PixelRect {
        rect(
            frame.x() + i64::from(self.left),
            frame.y() + i64::from(self.top),
            frame.width().saturating_sub(self.left + self.right).max(1),
            frame.height().saturating_sub(self.top + self.bottom).max(1),
        )
    }

    fn words(self) -> Vec<u32> {
        vec![self.left, self.right, self.top, self.bottom]
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopReservationEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DesktopReservation {
    pub bounds: PixelRect,
    pub edge: DesktopReservationEdge,
}

/// Reservations are physical root rectangles with inclusive strut ranges converted to half-open
/// bounds at the wire boundary. Internal-edge panels affect only their own output.
pub fn desktop_workarea(output: PixelRect, reservations: &[DesktopReservation]) -> PixelRect {
    if output.is_empty() {
        return output;
    }
    let (mut left, mut top, mut right, mut bottom) =
        (output.x(), output.y(), output.right(), output.bottom());
    for reservation in reservations {
        let Some(area) = output.intersection(reservation.bounds) else {
            continue;
        };
        match reservation.edge {
            DesktopReservationEdge::Left if area.x() == output.x() => left = left.max(area.right()),
            DesktopReservationEdge::Right if area.right() == output.right() => {
                right = right.min(area.x())
            }
            DesktopReservationEdge::Top if area.y() == output.y() => top = top.max(area.bottom()),
            DesktopReservationEdge::Bottom if area.bottom() == output.bottom() => {
                bottom = bottom.min(area.y())
            }
            _ => (),
        }
    }
    left = left.min(output.right() - 1);
    top = top.min(output.bottom() - 1);
    right = right.max(left + 1).min(output.right());
    bottom = bottom.max(top + 1).min(output.bottom());
    rect(left, top, (right - left) as u32, (bottom - top) as u32)
}

/// Resolve a published per-output rectangle only when its complete record and native bounds
/// agree. An invalid extension is ignored so another WM's standard workarea remains usable.
pub fn published_workarea(words: &[u32], bounds: PixelRect) -> Option<PixelRect> {
    if words.first() != Some(&WORKAREA_VERSION) || (words.len() - 1) % WORKAREA_RECORD_WORDS != 0 {
        return None;
    }
    if (words.len() - 1) / WORKAREA_RECORD_WORDS > crate::x11::outputs::MAX_X11_OUTPUTS {
        return None;
    }
    let mut found = None;
    for record in words[1..].chunks_exact(WORKAREA_RECORD_WORDS) {
        let output = wire_rect(&record[..4])?;
        let area = wire_rect(&record[4..])?;
        if output.intersection(area) != Some(area) || area.is_empty() {
            return None;
        }
        if output == bounds {
            if found.is_some() {
                return None;
            }
            found = Some(area);
        }
    }
    found
}

fn rect(x: i64, y: i64, width: u32, height: u32) -> PixelRect {
    PixelRect::new(x, y, width, height).expect("bounded X11 rectangle")
}

fn wire_rect(words: &[u32]) -> Option<PixelRect> {
    if words.len() != 4 {
        return None;
    }
    PixelRect::new(
        i64::from(words[0] as i32),
        i64::from(words[1] as i32),
        words[2],
        words[3],
    )
    .ok()
}

fn rectangle_words(area: PixelRect) -> [u32; 4] {
    [
        area.x() as i32 as u32,
        area.y() as i32 as u32,
        area.width(),
        area.height(),
    ]
}

fn geometry(area: PixelRect) -> X11WindowGeometry {
    X11WindowGeometry {
        x: area.x().clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
        y: area.y().clamp(i64::from(i16::MIN), i64::from(i16::MAX)) as i16,
        width: area.width().clamp(1, u32::from(u16::MAX)) as u16,
        height: area.height().clamp(1, u32::from(u16::MAX)) as u16,
    }
}

fn normal_on_output(
    bounds: PixelRect,
    old: ScaleFactor,
    output: &DesktopWmOutput,
    area: PixelRect,
) -> PixelRect {
    let dimension = |size: u32| {
        old.rescale_edge(i64::from(size), output.scale)
            .unwrap_or(1)
            .max(1) as u32
    };
    clamp_frame(
        rect(
            bounds.x(),
            bounds.y(),
            dimension(bounds.width()),
            dimension(bounds.height()),
        ),
        area,
    )
}

fn output_rank(output: &DesktopWmOutput, bounds: PixelRect) -> (u64, std::cmp::Reverse<u64>, bool) {
    let overlap = output
        .bounds
        .intersection(bounds)
        .map_or(0, |r| u64::from(r.width()) * u64::from(r.height()));
    let distance = (output.bounds.x() - bounds.x())
        .unsigned_abs()
        .saturating_add((output.bounds.y() - bounds.y()).unsigned_abs());
    (overlap, std::cmp::Reverse(distance), output.primary)
}

// Preserve client sizes when an output cannot contain them; keep the top-left grip reachable.
fn position_frame(frame: PixelRect, area: PixelRect) -> PixelRect {
    rect(
        frame.x().clamp(
            area.x(),
            (area.right() - i64::from(frame.width())).max(area.x()),
        ),
        frame.y().clamp(
            area.y(),
            (area.bottom() - i64::from(frame.height())).max(area.y()),
        ),
        frame.width(),
        frame.height(),
    )
}

fn clamp_frame(frame: PixelRect, area: PixelRect) -> PixelRect {
    let width = frame.width().min(area.width()).max(1);
    let height = frame.height().min(area.height()).max(1);
    rect(
        frame.x().clamp(area.x(), area.right() - i64::from(width)),
        frame.y().clamp(area.y(), area.bottom() - i64::from(height)),
        width,
        height,
    )
}

#[derive(Clone, Copy, Debug)]
struct SizeHints {
    min: Option<(u32, u32)>,
    max: Option<(u32, u32)>,
    base: (u32, u32),
    increment: (u32, u32),
    aspect: Option<[u32; 4]>,
    aspect_base: (u32, u32),
}

impl Default for SizeHints {
    fn default() -> Self {
        Self {
            min: None,
            max: None,
            base: (0, 0),
            increment: (1, 1),
            aspect: None,
            aspect_base: (0, 0),
        }
    }
}

impl SizeHints {
    fn from_words(words: &[u32]) -> Self {
        if words.len() < X11_NORMAL_SIZE_HINT_WORDS {
            return Self::default();
        }
        let flags = words[0];
        let positive = |value: u32| value > 0 && value <= i32::MAX as u32;
        let pair = |flag: u32, x: usize, y: usize| {
            (flags & flag != 0 && positive(words[x]) && positive(words[y]))
                .then_some((words[x], words[y]))
        };
        let explicit_base = (flags & HINT_BASE_SIZE != 0
            && words[15] <= i32::MAX as u32
            && words[16] <= i32::MAX as u32)
            .then_some((words[15], words[16]));
        let min = pair(HINT_MIN_SIZE, 5, 6).or(explicit_base);
        Self {
            min,
            max: pair(HINT_MAX_SIZE, 7, 8),
            base: explicit_base.or(min).unwrap_or_default(),
            increment: pair(HINT_RESIZE_INC, 9, 10).unwrap_or((1, 1)),
            aspect: (flags & HINT_ASPECT != 0
                && words[11..15].iter().all(|n| positive(*n))
                && u64::from(words[11]) * u64::from(words[14])
                    <= u64::from(words[13]) * u64::from(words[12]))
            .then_some([words[11], words[12], words[13], words[14]]),
            aspect_base: explicit_base.unwrap_or_default(),
        }
    }

    fn snap_constraints(self) -> DesktopSnapConstraints {
        let size = |(width, height)| DesktopSnapSize { width, height };
        DesktopSnapConstraints {
            minimum: size(self.min.unwrap_or((1, 1))),
            maximum: self.max.map(size),
            base: size(self.base),
            increment: size(self.increment),
            aspect: self.aspect,
            aspect_base: size(self.aspect_base),
        }
    }

    fn constrain(self, area: PixelRect) -> PixelRect {
        let axis = |value: u32, min: u32, max: u32, base: u32, increment: u32| {
            let cap = value.min(max).max(1);
            let minimum = min.min(cap).max(1);
            let size = cap.max(minimum);
            if size >= base {
                (base + (size - base) / increment.max(1) * increment.max(1)).clamp(minimum, cap)
            } else {
                size
            }
        };
        let min = self.min.unwrap_or((1, 1));
        let max = self.max.unwrap_or((u32::MAX, u32::MAX));
        let mut width = axis(area.width(), min.0, max.0, self.base.0, self.increment.0);
        let mut height = axis(area.height(), min.1, max.1, self.base.1, self.increment.1);
        if let Some([min_x, min_y, max_x, max_y]) = self.aspect {
            if u64::from(width) * u64::from(min_y) < u64::from(height) * u64::from(min_x) {
                height = axis(
                    (u64::from(width) * u64::from(min_y) / u64::from(min_x)).max(1) as u32,
                    1,
                    max.1,
                    self.base.1,
                    self.increment.1,
                );
            }
            if u64::from(width) * u64::from(max_y) > u64::from(height) * u64::from(max_x) {
                width = axis(
                    (u64::from(height) * u64::from(max_x) / u64::from(max_y)).max(1) as u32,
                    1,
                    max.0,
                    self.base.0,
                    self.increment.0,
                );
            }
        }
        rect(area.x(), area.y(), width, height)
    }

    fn constrain_normal(self, requested: PixelRect) -> PixelRect {
        let minimum = self.min.unwrap_or((1, 1));
        self.constrain(rect(
            requested.x(),
            requested.y(),
            requested.width().max(minimum.0),
            requested.height().max(minimum.1),
        ))
    }

    // Grow the requested capacity only when a legal size needs more room than the workarea.
    // Strict shared fitting preserves minimum, base, increment and aspect constraints. Invalid
    // or natively unrepresentable hints use bounded normal geometry so recovery stays reachable.
    fn constrain_recovery(self, requested: PixelRect, limit: DesktopSnapSize) -> PixelRect {
        let constraints = self.snap_constraints();
        let mut capacity = DesktopSnapSize {
            width: requested
                .width()
                .max(constraints.minimum.width)
                .max(constraints.base.width)
                .clamp(1, limit.width),
            height: requested
                .height()
                .max(constraints.minimum.height)
                .max(constraints.base.height)
                .clamp(1, limit.height),
        };
        loop {
            if let Ok(size) = constraints.fit(capacity) {
                return rect(requested.x(), requested.y(), size.width, size.height);
            }
            let next = DesktopSnapSize {
                width: capacity
                    .width
                    .saturating_mul(RECOVERY_CAPACITY_GROWTH)
                    .min(limit.width),
                height: capacity
                    .height
                    .saturating_mul(RECOVERY_CAPACITY_GROWTH)
                    .min(limit.height),
            };
            if next == capacity {
                let normal = self.constrain_normal(requested);
                return rect(
                    normal.x(),
                    normal.y(),
                    normal.width().min(limit.width),
                    normal.height().min(limit.height),
                );
            }
            capacity = next;
        }
    }
}

struct Client {
    window: X11PeerWindow,
    frame: X11Window,
    gc: X11GraphicsContext,
    bounds: PixelRect,
    normal: PixelRect,
    normal_scale: ScaleFactor,
    snap_restore: Option<DesktopSnapRestoreGeometry>,
    fullscreen_snap: Option<DesktopSnapTarget>,
    snap_output: String,
    output: String,
    scale: ScaleFactor,
    extents: DesktopFrameExtents,
    decorated: bool,
    dock: bool,
    desktop: bool,
    minimized: bool,
    mapped: bool,
    horizontal: bool,
    vertical: bool,
    fullscreen: bool,
    workspace: u32,
    states: BTreeSet<u32>,
    hints: SizeHints,
    title: String,
    original_border: u16,
    ignored_unmaps: u32,
    cursor: Option<X11CursorLease>,
}

#[derive(Clone, Copy)]
struct DragRestore {
    bounds: PixelRect,
    normal: PixelRect,
    normal_scale: ScaleFactor,
    horizontal: bool,
    vertical: bool,
    snap: Option<DesktopSnapTarget>,
    snap_restore: Option<DesktopSnapRestoreGeometry>,
}

#[derive(Clone, Copy)]
struct Drag {
    client: u32,
    root_x: i16,
    root_y: i16,
    bounds: PixelRect,
    edges: u8,
    lease: X11DragGrabLease,
    restore: DragRestore,
    activation_distance: i64,
    moved: bool,
    automatic_snap: bool,
    logical_restore: Option<DesktopSnapRestoreGeometry>,
    anchor: DesktopSnapDragAnchor,
    detached: bool,
    restored_scale: ScaleFactor,
    pointer: DesktopSnapPoint,
}

/// The manager is deliberately independent of the component host's connection and widgets.
/// Closing it releases redirect ownership; core save sets preserve live application windows.
pub struct DesktopWindowManager {
    connection: X11Connection,
    root: X11PeerWindow,
    check: X11Window,
    atoms: BTreeMap<Vec<u8>, X11Atom>,
    clients: BTreeMap<u32, Client>,
    order: Vec<u32>,
    outputs: Vec<DesktopWmOutput>,
    reservations: Vec<(u32, DesktopReservation)>,
    published: BTreeMap<Vec<u8>, Vec<u32>>,
    active: Option<u32>,
    workspace: u32,
    workspace_count: u32,
    showing_desktop: bool,
    drag: Option<Drag>,
    snapping: DesktopSnapController,
    keyboard: keyboard::SnapKeyboard,
    preview: Option<preview::SnapPreview>,
    picker: Option<picker::LayoutPicker>,
    picker_hover: Option<picker::PickerHover>,
    font_map: crate::font_chooser::FontMap,
    renderer: crate::Renderer,
    appearance_path: Option<std::path::PathBuf>,
    appearance: crate::desktop_scale_bridge::DesktopScaleBridgeProfile,
    cursor_search: crate::gdk_desktop::GdkCursorThemeSearch,
}

impl DesktopWindowManager {
    pub fn connect(name: &str) -> DesktopWmResult<Self> {
        let display = X11Display::parse(name)?;
        let cookie = crate::toolkit_init::xauthority_cookie(name);
        Self::new(X11Connection::connect(
            display,
            cookie.as_ref(),
            IO_TIMEOUT,
        )?)
    }

    pub fn new(mut connection: X11Connection) -> DesktopWmResult<Self> {
        connection.claim_window_manager()?;
        let root = connection.peer_window(connection.screen().root)?;
        let (check, _, _) = connection.create_output_window(
            root,
            X11WindowGeometry {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            },
            X11EventMask::PROPERTY_CHANGED,
            true,
        )?;
        let mut manager = Self {
            connection,
            root,
            check,
            atoms: BTreeMap::new(),
            clients: BTreeMap::new(),
            order: Vec::new(),
            outputs: Vec::new(),
            reservations: Vec::new(),
            published: BTreeMap::new(),
            active: None,
            workspace: 0,
            workspace_count: DEFAULT_WORKSPACES,
            showing_desktop: false,
            drag: None,
            snapping: DesktopSnapController::default(),
            keyboard: keyboard::SnapKeyboard::default(),
            preview: None,
            picker: None,
            picker_hover: None,
            font_map: crate::system_fonts::default_font_map(),
            renderer: crate::Renderer::software(),
            appearance_path: None,
            appearance: crate::desktop_scale_bridge::DesktopScaleBridgeProfile::default(),
            cursor_search: crate::gdk_desktop::GdkCursorThemeSearch::from_environment()?,
        };
        manager.initialize()?;
        manager.install_snap_keyboard()?;
        Ok(manager)
    }

    pub fn set_appearance_path(&mut self, path: std::path::PathBuf) {
        self.appearance_path = Some(path);
    }

    fn atom(&mut self, name: &[u8]) -> DesktopWmResult<X11Atom> {
        if let Some(atom) = self.atoms.get(name) {
            return Ok(*atom);
        }
        let atom = self
            .connection
            .intern_atom(&X11AtomName::new(name.to_vec())?, false)?
            .ok_or("WM atom unavailable")?;
        self.atoms.insert(name.to_vec(), atom);
        Ok(atom)
    }

    fn words(
        &mut self,
        window: X11PeerWindow,
        name: &[u8],
        kind: &[u8],
    ) -> DesktopWmResult<Vec<u32>> {
        let atom = self.atom(name)?;
        let kind = self.atom(kind)?;
        let p = self.connection.get_property(
            window,
            atom,
            Some(kind),
            0,
            (MAX_X11_PROPERTY_BYTES / size_of::<u32>()) as u32,
            false,
        )?;
        if p.property_type.is_none() {
            return Ok(Vec::new());
        }
        if p.format != 32 || p.bytes_after != 0 || p.property_type != Some(kind) {
            return Ok(Vec::new());
        }
        Ok(p.data
            .map(|data| {
                data.encoded()
                    .chunks_exact(size_of::<u32>())
                    .map(|w| u32::from_le_bytes(w.try_into().unwrap()))
                    .collect()
            })
            .unwrap_or_default())
    }

    fn set_words(
        &mut self,
        window: X11PeerWindow,
        name: &[u8],
        kind: &[u8],
        words: &[u32],
    ) -> DesktopWmResult<()> {
        let atom = self.atom(name)?;
        let kind = self.atom(kind)?;
        self.connection.change_peer_property(
            window,
            atom,
            kind,
            &X11PropertyData::from_words(words.to_vec())?,
        )?;
        Ok(())
    }

    fn root_words(&mut self, name: &[u8], kind: &[u8], words: Vec<u32>) -> DesktopWmResult<()> {
        if self.published.get(name) == Some(&words) {
            return Ok(());
        }
        self.set_words(self.root, name, kind, &words)?;
        self.published.insert(name.to_vec(), words);
        Ok(())
    }

    fn delete_root_property(&mut self, name: &[u8]) -> DesktopWmResult<()> {
        let property = self.atom(name)?;
        self.connection
            .desktop_operation(X11DesktopOperation::Native(
                X11NativeDesktopOperation::PropertyDelete {
                    window: self.root,
                    property,
                },
            ))?;
        self.published.remove(name);
        Ok(())
    }

    fn core(
        &mut self,
        window: X11PeerWindow,
        operation: X11PeerCoreOperation,
    ) -> DesktopWmResult<()> {
        self.connection
            .desktop_operation(X11DesktopOperation::Native(
                X11NativeDesktopOperation::PeerCore { window, operation },
            ))?;
        Ok(())
    }

    fn initialize(&mut self) -> DesktopWmResult<()> {
        let check = self.connection.peer_window(self.check.id())?;
        self.set_words(
            self.root,
            b"_NET_SUPPORTING_WM_CHECK",
            b"WINDOW",
            &[check.id()],
        )?;
        self.set_words(check, b"_NET_SUPPORTING_WM_CHECK", b"WINDOW", &[check.id()])?;
        let name = self.atom(b"_NET_WM_NAME")?;
        let utf8 = self.atom(b"UTF8_STRING")?;
        self.connection.change_peer_property(
            check,
            name,
            utf8,
            &X11PropertyData::from_bytes(
                format!(
                    "{} Window Manager",
                    crate::desktop_installation::DESKTOP_SESSION_NAME
                )
                .into_bytes(),
            )?,
        )?;
        let supported: &[&[u8]] = &[
            b"_NET_SUPPORTING_WM_CHECK",
            b"_NET_CLIENT_LIST",
            b"_NET_CLIENT_LIST_STACKING",
            b"_NET_ACTIVE_WINDOW",
            b"_NET_NUMBER_OF_DESKTOPS",
            b"_NET_CURRENT_DESKTOP",
            b"_NET_DESKTOP_NAMES",
            b"_NET_WM_DESKTOP",
            b"_NET_SHOWING_DESKTOP",
            b"_NET_WORKAREA",
            b"_NET_DESKTOP_GEOMETRY",
            b"_NET_DESKTOP_VIEWPORT",
            b"_NET_WM_STRUT",
            b"_NET_WM_STRUT_PARTIAL",
            OUTPUT_WORKAREAS_PROPERTY,
            SNAP_REQUEST_PROPERTY,
            SNAP_STATE_PROPERTY,
            SNAP_LAYOUTS_PROPERTY,
            keyboard::KEYBOARD_PROPERTY,
            SNAP_PREVIEW_PROPERTY,
            crate::desktop_snap::SNAP_PICKER_PROPERTY,
            b"_NET_FRAME_EXTENTS",
            b"_NET_REQUEST_FRAME_EXTENTS",
            b"_NET_CLOSE_WINDOW",
            b"_NET_MOVERESIZE_WINDOW",
            b"_NET_WM_MOVERESIZE",
            b"_NET_WM_WINDOW_TYPE",
            b"_NET_WM_WINDOW_TYPE_NORMAL",
            b"_NET_WM_WINDOW_TYPE_DIALOG",
            b"_NET_WM_WINDOW_TYPE_DOCK",
            b"_NET_WM_WINDOW_TYPE_DESKTOP",
            b"_NET_WM_STATE",
            b"_NET_WM_STATE_MAXIMIZED_HORZ",
            b"_NET_WM_STATE_MAXIMIZED_VERT",
            b"_NET_WM_STATE_FULLSCREEN",
            b"_NET_WM_STATE_HIDDEN",
            b"_NET_WM_STATE_FOCUSED",
            b"_NET_WM_STATE_SKIP_TASKBAR",
            b"_NET_WM_STATE_ABOVE",
            b"_NET_WM_STATE_BELOW",
            b"_NET_WM_STATE_STICKY",
        ];
        let mut ids = Vec::new();
        for name in supported {
            ids.push(self.atom(name)?.id());
        }
        self.root_words(b"_NET_SUPPORTED", b"ATOM", ids)?;
        self.delete_root_property(SNAP_PREVIEW_PROPERTY)?;
        self.delete_root_property(crate::desktop_snap::SNAP_PICKER_PROPERTY)?;
        self.root_words(
            SNAP_REQUEST_PROPERTY,
            b"CARDINAL",
            vec![SNAP_PROTOCOL_VERSION],
        )?;
        let mut layouts = vec![SNAP_PROTOCOL_VERSION];
        layouts.extend(DesktopSnapLayout::ALL.map(|layout| layout as u32));
        self.root_words(SNAP_LAYOUTS_PROPERTY, b"CARDINAL", layouts)?;
        self.root_words(
            b"_NET_NUMBER_OF_DESKTOPS",
            b"CARDINAL",
            vec![self.workspace_count],
        )?;
        self.root_words(b"_NET_CURRENT_DESKTOP", b"CARDINAL", vec![self.workspace])?;
        self.root_words(b"_NET_SHOWING_DESKTOP", b"CARDINAL", vec![0])?;
        let mut names = Vec::new();
        for i in 1..=self.workspace_count {
            names.extend(format!("Workspace {i}\0").bytes());
        }
        let property = self.atom(b"_NET_DESKTOP_NAMES")?;
        self.connection.change_peer_property(
            self.root,
            property,
            utf8,
            &X11PropertyData::from_bytes(names)?,
        )?;
        let screen = self
            .connection
            .setup()
            .screens
            .iter()
            .position(|screen| screen.root == self.root.id())
            .ok_or("WM screen unavailable")?;
        let selection = self.atom(format!("WM_S{screen}").as_bytes())?;
        self.connection
            .set_selection_owner(selection, Some(self.check), 0)?;
        if let Err(error) = self.connection.watch_outputs() {
            if !matches!(error, X11Error::Unsupported(_)) {
                return Err(error.into());
            }
        }
        self.refresh()?;
        let tree = self.connection.query_window_tree(self.root)?;
        for window in tree.children {
            if window.id() == self.check.id() {
                continue;
            }
            if self
                .connection
                .query_window_attributes(window)
                .is_ok_and(|a| a.map_state != X11WindowMapState::Unmapped && !a.override_redirect)
            {
                self.manage(window.id())?;
            }
        }
        self.publish_clients()?;
        Ok(())
    }

    /// Process native requests until the caller's optional bound. No shell command or subprocess
    /// owns WM policy. A second manager is refused rather than replacing the user's desktop.
    pub fn run(&mut self, duration: Option<Duration>) -> DesktopWmResult<()> {
        let start = Instant::now();
        let mut refresh = Instant::now();
        while duration.is_none_or(|duration| start.elapsed() < duration) {
            for index in 0..MAX_EVENT_BATCH {
                let timeout = if index == 0 {
                    POLL_INTERVAL
                } else {
                    Duration::ZERO
                };
                let Some(message) = self.connection.poll_message(timeout)? else {
                    break;
                };
                match message {
                    X11ServerMessage::Event(event) => {
                        if !event.synthetic
                            && matches!(event.kind, X11EventKind::SelectionCleared { owner_window, .. } if owner_window == self.check.id())
                        {
                            return self.shutdown();
                        }
                        if let Err(error) = self.event(event) {
                            if self.connection.is_closed() {
                                return Err(error);
                            }
                            eprintln!("HexTk WM client event: {error}");
                        }
                    }
                    X11ServerMessage::Error(error) => {
                        eprintln!("HexTk WM server request: {error:?}")
                    }
                    _ => (),
                }
            }
            if let Err(error) = self.poll_layout_picker() {
                self.close_layout_picker()?;
                eprintln!("HexTk WM layout picker: {error}");
            }
            if refresh.elapsed() >= REFRESH_INTERVAL {
                self.refresh()?;
                refresh = Instant::now();
            }
        }
        self.shutdown()
    }

    fn output_for(&self, bounds: PixelRect) -> DesktopWmOutput {
        self.outputs
            .iter()
            .max_by_key(|output| {
                (
                    output_rank(output, bounds),
                    std::cmp::Reverse(output.name.as_str()),
                )
            })
            .expect("WM always has an output")
            .clone()
    }

    fn area_for(&self, output: &DesktopWmOutput) -> PixelRect {
        let reservations: Vec<_> = self.reservations.iter().map(|(_, r)| *r).collect();
        desktop_workarea(output.bounds, &reservations)
    }

    fn output_at(&self, point: DesktopSnapPoint) -> Option<&DesktopWmOutput> {
        self.outputs
            .iter()
            .filter(|output| point.is_inside(output.bounds))
            .max_by_key(|output| output.primary)
    }

    fn layout_target(
        &self,
        id: u32,
        layout: DesktopSnapLayout,
        point: DesktopSnapPoint,
    ) -> DesktopWmResult<DesktopSnapTarget> {
        let output = self
            .output_at(point)
            .ok_or("layout point is outside every output")?;
        if self
            .clients
            .get(&id)
            .is_some_and(|client| client.fullscreen)
        {
            return Err("this window cannot accept snap placement".into());
        }
        self.layout_target_on(id, layout, output)
    }

    fn layout_target_on(
        &self,
        id: u32,
        layout: DesktopSnapLayout,
        output: &DesktopWmOutput,
    ) -> DesktopWmResult<DesktopSnapTarget> {
        let region = layout.region(self.area_for(output))?;
        let constrained = self.snap_frame_on(id, region, output)?;
        let frame = layout.align(
            region,
            DesktopSnapSize {
                width: constrained.width(),
                height: constrained.height(),
            },
        )?;
        Ok(DesktopSnapTarget {
            frame,
            layout: Some(layout),
        })
    }

    fn offer_snap(&mut self, id: u32, target: DesktopSnapTarget) -> DesktopWmResult<()> {
        if let Some(target) = self.snapping.offer(id, target)? {
            self.apply_snap(id, target)
        } else {
            if let Some(drag) = self.drag.as_mut().filter(|drag| drag.client == id) {
                // Explicit tools retain their target until another actual drag motion.
                drag.automatic_snap = false;
            }
            self.publish_snap_state(id)
        }
    }

    fn snap_target(&self, id: u32, frame: PixelRect) -> DesktopWmResult<PixelRect> {
        if self
            .clients
            .get(&id)
            .is_some_and(|client| client.fullscreen)
        {
            return Err("this window cannot accept snap placement".into());
        }
        self.snap_frame_on(id, frame, &self.output_for(frame))
    }

    fn snap_frame_on(
        &self,
        id: u32,
        frame: PixelRect,
        output: &DesktopWmOutput,
    ) -> DesktopWmResult<PixelRect> {
        DesktopSnapRequest::Place(frame).words()?;
        let client = self.clients.get(&id).ok_or("snap client is not managed")?;
        if client.dock || client.desktop {
            return Err("this window cannot accept snap placement".into());
        }
        let area = self.area_for(&output);
        if area.intersection(frame).is_none() {
            return Err("snap target misses usable output space".into());
        }
        let frame = clamp_frame(frame, area);
        let extents = self.frame_extents(&output, client.decorated, false);
        if frame.width() <= extents.left + extents.right
            || frame.height() <= extents.top + extents.bottom
        {
            return Err("snap region has no room for a client".into());
        }
        let capacity = extents.inner(frame);
        let size = client.hints.snap_constraints().fit(DesktopSnapSize {
            width: capacity.width(),
            height: capacity.height(),
        })?;
        let inner = rect(capacity.x(), capacity.y(), size.width, size.height);
        let constrained = extents.outer(inner);
        if constrained.width() > frame.width() || constrained.height() > frame.height() {
            return Err("snap target cannot contain the client and its decorations".into());
        }
        Ok(constrained)
    }

    /// All explicit snap sources use physical outer frames. Pointer moves defer placement
    /// until release; decorations and future layout/keyboard callers share this same entry.
    pub fn request_snap(&mut self, id: u32, request: DesktopSnapRequest) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client == id)
        {
            self.close_layout_picker()?;
        }
        if !self.clients.contains_key(&id) {
            return Err("snap client is not managed".into());
        }
        match request {
            DesktopSnapRequest::Place(frame) => {
                let target = DesktopSnapTarget {
                    frame: self.snap_target(id, frame)?,
                    layout: None,
                };
                self.offer_snap(id, target)?;
            }
            DesktopSnapRequest::Layout {
                layout,
                root_x,
                root_y,
            } => {
                let target = self.layout_target(
                    id,
                    layout,
                    DesktopSnapPoint {
                        x: i64::from(root_x),
                        y: i64::from(root_y),
                    },
                )?;
                self.offer_snap(id, target)?;
            }
            DesktopSnapRequest::Clear => {
                if let Some(drag) = self.drag.as_mut().filter(|drag| drag.client == id) {
                    drag.automatic_snap = false;
                }
                let placed = matches!(self.snapping.state(id), DesktopSnapState::Placed(_));
                self.snapping.clear(id);
                self.clients.get_mut(&id).unwrap().snap_restore = None;
                if placed {
                    let client = self.clients.get_mut(&id).unwrap();
                    client.normal = client.bounds;
                    client.normal_scale = client.scale;
                }
                self.publish_snap_state(id)?;
            }
            DesktopSnapRequest::Restore => {
                if self.drag.is_some() {
                    self.end_drag(false)?;
                }
                self.restore_snap(id)?;
            }
            DesktopSnapRequest::ToggleMaximize => {
                let client = &self.clients[&id];
                if client.dock || client.desktop || client.fullscreen {
                    return Err("this window cannot accept snap maximization".into());
                }
                if self.drag.is_some() {
                    self.end_drag(false)?;
                }
                if self.clients[&id].horizontal && self.clients[&id].vertical {
                    return self.restore_snap(id);
                }
                let atoms = [
                    self.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ")?.id(),
                    self.atom(b"_NET_WM_STATE_MAXIMIZED_VERT")?.id(),
                ];
                self.change_state(id, 2, &atoms)?;
            }
        }
        Ok(())
    }

    fn apply_snap(&mut self, id: u32, target: DesktopSnapTarget) -> DesktopWmResult<()> {
        let frame = self.snap_target(id, target.frame)?;
        let output = self.output_for(frame);
        self.set_snap_placement(id, DesktopSnapTarget { frame, ..target }, &output);
        self.arrange(id)
    }

    fn set_snap_placement(&mut self, id: u32, target: DesktopSnapTarget, output: &DesktopWmOutput) {
        let frame = target.frame;
        let extents = self.frame_extents(&output, self.clients[&id].decorated, false);
        let original = &self.clients[&id];
        let snapshot = if original.horizontal || original.vertical || original.fullscreen {
            DesktopSnapRestoreGeometry {
                client: original.normal,
                scale: original.normal_scale,
                output: self.output_for(original.normal).bounds,
            }
        } else {
            DesktopSnapRestoreGeometry {
                client: original.bounds,
                scale: original.scale,
                output: self.output_for(original.bounds).bounds,
            }
        };
        let client = self.clients.get_mut(&id).unwrap();
        client.snap_restore.get_or_insert(snapshot);
        client.snap_output = output.name.clone();
        let maximized = target.layout == Some(DesktopSnapLayout::Maximize);
        if maximized && !(client.horizontal || client.vertical) {
            client.normal = client.snap_restore.unwrap().client;
            client.normal_scale = client.snap_restore.unwrap().scale;
        }
        client.horizontal = maximized;
        client.vertical = maximized;
        client.bounds = extents.inner(frame);
        self.snapping
            .applied(id, DesktopSnapTarget { frame, ..target });
    }

    fn restored_client(
        &self,
        id: u32,
        snapshot: DesktopSnapRestoreGeometry,
        output: &DesktopWmOutput,
    ) -> DesktopWmResult<PixelRect> {
        let client = self
            .clients
            .get(&id)
            .ok_or("restore client is not managed")?;
        let wanted = snapshot.on_output(output.bounds, output.scale)?;
        let extents = self.frame_extents(output, client.decorated, false);
        let area = self.area_for(output);
        if area.width() <= extents.left + extents.right
            || area.height() <= extents.top + extents.bottom
        {
            return Err("workarea has no room for restored client".into());
        }
        let usable = extents.inner(area);
        let hints = client.hints.snap_constraints();
        let capacity = DesktopSnapSize {
            width: wanted.width().max(hints.minimum.width).min(usable.width()),
            height: wanted
                .height()
                .max(hints.minimum.height)
                .min(usable.height()),
        };
        let size = hints.fit(capacity).or_else(|_| {
            hints.fit(DesktopSnapSize {
                width: usable.width(),
                height: usable.height(),
            })
        })?;
        Ok(extents.inner(clamp_frame(
            extents.outer(rect(wanted.x(), wanted.y(), size.width, size.height)),
            area,
        )))
    }

    fn restore_snap(&mut self, id: u32) -> DesktopWmResult<()> {
        let client = self
            .clients
            .get(&id)
            .ok_or("restore client is not managed")?;
        if client.dock || client.desktop || client.fullscreen {
            return Err("window cannot be unsnapped in its current state".into());
        }
        let snapshot = client.snap_restore.or_else(|| {
            (client.horizontal || client.vertical).then_some(DesktopSnapRestoreGeometry {
                client: client.normal,
                scale: client.normal_scale,
                output: self.output_for(client.normal).bounds,
            })
        });
        let Some(snapshot) = snapshot else {
            return Ok(());
        };
        let output = self.output_for(client.bounds);
        let bounds = self.restored_client(id, snapshot, &output)?;
        self.snapping.clear(id);
        let client = self.clients.get_mut(&id).unwrap();
        client.bounds = bounds;
        client.normal = bounds;
        client.normal_scale = output.scale;
        client.horizontal = false;
        client.vertical = false;
        client.snap_restore = None;
        client.fullscreen_snap = None;
        self.arrange(id)
    }

    fn publish_snap_state(&mut self, id: u32) -> DesktopWmResult<()> {
        if let Some(client) = self.clients.get(&id) {
            self.set_words(
                client.window,
                SNAP_STATE_PROPERTY,
                b"CARDINAL",
                &self.snapping.state(id).words(),
            )?;
        }
        if let Err(error) = self.sync_snap_preview() {
            // A visual allocation failure withdraws the target without trapping the user's
            // input or allowing a placement whose outline could not be displayed.
            self.clear_snap_preview()?;
            if let Some(drag) = self.drag {
                self.snapping.clear(drag.client);
                if let Some(client) = self.clients.get(&drag.client) {
                    self.set_words(
                        client.window,
                        SNAP_STATE_PROPERTY,
                        b"CARDINAL",
                        &DesktopSnapState::Free.words(),
                    )?;
                }
            }
            eprintln!("HexTk WM snap preview: {error}");
        }
        Ok(())
    }

    fn clear_snap_preview(&mut self) -> DesktopWmResult<()> {
        if let Some(preview) = self.preview.take() {
            let retired = preview.destroy(&mut self.connection);
            let deleted = self.delete_root_property(SNAP_PREVIEW_PROPERTY);
            retired?;
            deleted?;
        }
        Ok(())
    }

    fn sync_snap_preview(&mut self) -> DesktopWmResult<()> {
        let desired = self.drag.filter(|drag| drag.edges == 0).and_then(|drag| {
            match self.snapping.state(drag.client) {
                DesktopSnapState::Pending(frame) => Some((
                    drag.client,
                    DesktopSnapPreviewGeometry {
                        frame,
                        scale: self.output_for(frame).scale,
                    },
                )),
                _ => None,
            }
        });
        if let Some((client, shape)) = desired {
            if self
                .preview
                .as_ref()
                .is_some_and(|preview| preview.client == client && preview.geometry == shape)
            {
                return Ok(());
            }
            self.clear_snap_preview()?;
            let preview =
                preview::SnapPreview::create(&mut self.connection, self.root, client, shape)?;
            let mut words = vec![SNAP_PROTOCOL_VERSION, client];
            words.extend(rectangle_words(shape.frame));
            words.extend([shape.scale.numerator(), shape.scale.denominator()]);
            words.extend(preview.windows());
            self.preview = Some(preview);
            self.root_words(SNAP_PREVIEW_PROPERTY, b"CARDINAL", words)?;
        } else {
            self.clear_snap_preview()?;
        }
        Ok(())
    }

    fn title(&mut self, window: X11PeerWindow) -> DesktopWmResult<String> {
        for name in [b"_NET_WM_NAME".as_slice(), b"WM_NAME"] {
            let property = self.atom(name)?;
            let value = self.connection.get_property(
                window,
                property,
                None,
                0,
                MAX_TITLE_CHARACTERS as u32,
                false,
            )?;
            if value.format == 8 {
                if let Some(data) = value.data {
                    let title: String = String::from_utf8_lossy(data.encoded())
                        .chars()
                        .filter(|c| !c.is_control())
                        .take(MAX_TITLE_CHARACTERS)
                        .collect();
                    if !title.is_empty() {
                        return Ok(title);
                    }
                }
            }
        }
        Ok("Application".into())
    }

    fn title_font(&self) -> (crate::text_attributes::TextFontDescription, f64) {
        let description = self
            .appearance
            .font_name
            .as_deref()
            .and_then(|name| {
                crate::text_attributes::TextFontDescriptionValue::from_string(name).ok()
            })
            .map(|value| value.description)
            .unwrap_or_else(|| crate::text_attributes::TextFontDescription {
                family: Some("Sans".into()),
                ..Default::default()
            });
        let size = if description.size > 0 {
            let size =
                f64::from(description.size) / f64::from(crate::text_attributes::TEXT_FONT_SCALE);
            if description.absolute_size {
                size
            } else {
                size * f64::from(self.appearance.font_dpi) / POINTS_PER_INCH
            }
        } else {
            TITLE_FONT_LOGICAL * f64::from(self.appearance.font_dpi)
                / f64::from(crate::desktop_scale_bridge::DEFAULT_FONT_DPI)
        };
        (description, size.clamp(1.0, MAX_TITLE_FONT_LOGICAL))
    }

    fn frame_extents(
        &self,
        output: &DesktopWmOutput,
        decorated: bool,
        fullscreen: bool,
    ) -> DesktopFrameExtents {
        let mut extents = DesktopFrameExtents::for_scale(output.scale, decorated, fullscreen);
        if !decorated || fullscreen {
            return extents;
        }
        let (description, size) = self.title_font();
        if let Ok(face) = self.font_map.resolve(&description) {
            let font = face.font();
            let metrics = font.metrics();
            let height = f64::from(i32::from(metrics.ascent) - i32::from(metrics.descent)) * size
                / f64::from(font.units_per_em());
            let logical = (height + FRAME_BORDER_LOGICAL as f64 * 2.0).ceil() as i64;
            extents.top = extents.top.max(
                output
                    .scale
                    .snap_edge(logical)
                    .unwrap_or(i64::from(u16::MAX)) as u32,
            );
        }
        let area = self.area_for(output);
        extents.left = extents.left.min(area.width().saturating_sub(1) / 2);
        extents.right = extents.left;
        extents.bottom = extents.bottom.min(area.height().saturating_sub(1) / 2);
        extents.top = extents
            .top
            .min(area.height().saturating_sub(extents.bottom + 1));
        extents
    }

    fn frame_cursor(&mut self, client: &mut Client) -> DesktopWmResult<()> {
        if client.dock || client.desktop {
            return Ok(());
        }
        let size = client
            .scale
            .snap_edge(i64::from(self.appearance.cursor_size))?
            .clamp(1, i64::from(MAX_X11_CURSOR_EDGE)) as u32;
        let lookup = self
            .cursor_search
            .lookup_physical("left_ptr", size, client.scale)?;
        let cursor = match lookup.source {
            crate::gdk_desktop::GdkCursorThemeSource::File { file, .. } => {
                let file = file.resized_physical(size)?;
                let frame = file.frames.first().ok_or("empty frame cursor")?;
                let [width, height] = frame.surface.dimensions();
                let image = X11CursorImage::new(
                    u16::try_from(width)?,
                    u16::try_from(height)?,
                    [
                        u16::try_from(frame.pixel_hotspot[0])?,
                        u16::try_from(frame.pixel_hotspot[1])?,
                    ],
                    frame.surface.pixels(),
                )?;
                Some(self.connection.create_native_cursor(image)?)
            }
            crate::gdk_desktop::GdkCursorThemeSource::FontGlyph(glyph) => {
                Some(self.connection.create_native_glyph_cursor(glyph)?)
            }
            crate::gdk_desktop::GdkCursorThemeSource::Missing => None,
        };
        self.connection
            .install_owned_window_cursor(client.frame, cursor)?;
        if let Some(old) = std::mem::replace(&mut client.cursor, cursor) {
            self.connection.retire_native_cursor(old)?;
        }
        Ok(())
    }

    fn decorated(&mut self, window: X11PeerWindow) -> DesktopWmResult<bool> {
        let motif = self.words(window, b"_MOTIF_WM_HINTS", b"_MOTIF_WM_HINTS")?;
        Ok(motif.len() < 3 || motif[0] & MOTIF_DECORATIONS == 0 || motif[2] != 0)
    }

    fn manage(&mut self, id: u32) -> DesktopWmResult<()> {
        if let Some(client) = self.clients.get_mut(&id) {
            client.minimized = false;
            return self.arrange(id);
        }
        if self.clients.len() >= MAX_CLIENTS {
            return Err("WM client limit reached".into());
        }
        let window = self.connection.peer_window(id)?;
        let attributes = self.connection.query_window_attributes(window)?;
        if attributes.override_redirect {
            return Ok(());
        }
        let native = self.connection.query_window_geometry(window)?;
        if native.depth == 0 {
            self.core(window, X11PeerCoreOperation::Map)?;
            return Ok(());
        }
        let origin = self
            .connection
            .translate_window_coordinates(window, self.root, 0, 0)?;
        let bounds = rect(
            i64::from(origin.x),
            i64::from(origin.y),
            u32::from(native.geometry.width),
            u32::from(native.geometry.height),
        );
        let output = self.output_for(bounds);
        let kinds = self.words(window, b"_NET_WM_WINDOW_TYPE", b"ATOM")?;
        let dock_atom = self.atom(b"_NET_WM_WINDOW_TYPE_DOCK")?.id();
        let desktop_atom = self.atom(b"_NET_WM_WINDOW_TYPE_DESKTOP")?.id();
        let dock = kinds.contains(&dock_atom);
        let desktop = kinds.contains(&desktop_atom);
        let decorated = !dock && !desktop && self.decorated(window)?;
        let state_words = self.words(window, b"_NET_WM_STATE", b"ATOM")?;
        let states: BTreeSet<_> = state_words.into_iter().collect();
        let horizontal = states.contains(&self.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ")?.id());
        let vertical = states.contains(&self.atom(b"_NET_WM_STATE_MAXIMIZED_VERT")?.id());
        let fullscreen = states.contains(&self.atom(b"_NET_WM_STATE_FULLSCREEN")?.id());
        let minimized = self
            .words(window, b"WM_HINTS", b"WM_HINTS")?
            .get(2)
            .copied()
            == Some(ICCCM_ICONIC);
        let workspace = self
            .words(window, b"_NET_WM_DESKTOP", b"CARDINAL")?
            .first()
            .copied()
            .unwrap_or(if dock || desktop {
                ALL_WORKSPACES
            } else {
                self.workspace
            });
        let workspace = if workspace == ALL_WORKSPACES {
            workspace
        } else {
            workspace.min(self.workspace_count - 1)
        };
        let hints =
            SizeHints::from_words(&self.words(window, b"WM_NORMAL_HINTS", b"WM_SIZE_HINTS")?);
        let title = self.title(window)?;
        let extents = self.frame_extents(&output, decorated, fullscreen);
        let bounds = if dock || desktop {
            bounds
        } else {
            extents.inner(clamp_frame(extents.outer(bounds), self.area_for(&output)))
        };
        let events = X11EventMask::from_bits(
            X11EventMask::DEFAULT.bits()
                | X11EventMask::SUBSTRUCTURE.bits()
                | X11EventMask::SUBSTRUCTURE_REDIRECT.bits(),
        )?;
        let (frame, _, _) = self.connection.create_output_window(
            self.root,
            geometry(extents.outer(bounds)),
            events,
            true,
        )?;
        let (gc, _) = self.connection.create_graphics_context(frame)?;
        let operation = (|| -> DesktopWmResult<()> {
            self.connection.wm_save_set(window, true)?;
            self.connection.set_peer_event_mask(
                window,
                X11EventMask::from_bits(
                    X11EventMask::STRUCTURE.bits()
                        | X11EventMask::PROPERTY_CHANGED.bits()
                        | X11EventMask::ENTER_WINDOW.bits(),
                )?,
            )?;
            self.connection.wm_configure(
                window,
                X11WmConfigure {
                    border: Some(0),
                    ..Default::default()
                },
            )?;
            self.core(
                window,
                X11PeerCoreOperation::Reparent {
                    parent: self.connection.peer_window(frame.id())?,
                    x: extents.left as i16,
                    y: extents.top as i16,
                },
            )?;
            self.core(window, X11PeerCoreOperation::Map)?;
            Ok(())
        })();
        if let Err(error) = operation {
            let _ = self.core(
                window,
                X11PeerCoreOperation::Reparent {
                    parent: self.root,
                    x: bounds.x() as i16,
                    y: bounds.y() as i16,
                },
            );
            let _ = self.connection.wm_save_set(window, false);
            let _ = self.connection.free_graphics_context(gc);
            let _ = self.connection.destroy_window(frame);
            return Err(error);
        }
        self.clients.insert(
            id,
            Client {
                window,
                frame,
                gc,
                bounds,
                normal: bounds,
                normal_scale: output.scale,
                snap_restore: None,
                fullscreen_snap: None,
                snap_output: output.name.clone(),
                output: output.name,
                scale: output.scale,
                extents,
                decorated,
                dock,
                desktop,
                minimized,
                mapped: false,
                horizontal,
                vertical,
                fullscreen,
                workspace,
                states,
                hints,
                title,
                original_border: native.border_width,
                ignored_unmaps: u32::from(attributes.map_state != X11WindowMapState::Unmapped),
                cursor: None,
            },
        );
        self.order.push(id);
        self.set_words(window, b"_NET_WM_DESKTOP", b"CARDINAL", &[workspace])?;
        self.arrange(id)?;
        if !dock && !desktop && !minimized {
            self.activate(id, 0)?;
        }
        self.refresh()?;
        self.publish_clients()
    }

    fn client_visible(&self, client: &Client) -> bool {
        !client.minimized
            && (client.workspace == ALL_WORKSPACES || client.workspace == self.workspace)
            && (!self.showing_desktop || client.desktop || client.dock)
    }

    fn arrange(&mut self, id: u32) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client == id)
            && self
                .clients
                .get(&id)
                .is_some_and(|client| !self.client_visible(client))
        {
            self.close_layout_picker()?;
        }
        // Cancel before removing the client: snapshot restoration needs its live record.
        if self.drag.is_some_and(|drag| drag.client == id)
            && self
                .clients
                .get(&id)
                .is_some_and(|client| !self.client_visible(client))
        {
            return self.end_drag(false);
        }
        let Some(mut client) = self.clients.remove(&id) else {
            return Ok(());
        };
        let result = (|| -> DesktopWmResult<()> {
            let output = self
                .drag
                .filter(|drag| {
                    drag.client == id
                        && drag.edges == 0
                        && drag.detached
                        && drag.logical_restore.is_some()
                })
                .and_then(|drag| self.output_at(drag.pointer).cloned())
                .or_else(|| {
                    (self.snapping.placement(id).is_some() || client.fullscreen_snap.is_some())
                        .then(|| {
                            self.outputs
                                .iter()
                                .find(|output| output.name == client.snap_output)
                                .cloned()
                        })
                        .flatten()
                })
                .unwrap_or_else(|| self.output_for(client.bounds));
            let area = self.area_for(&output);
            let changed = output.name != client.output || output.scale != client.scale;
            client.extents = self.frame_extents(&output, client.decorated, client.fullscreen);
            if client.fullscreen {
                client.bounds = output.bounds;
            } else if let Some(target) = self.snapping.placement(id) {
                client.bounds = client.extents.inner(target.frame);
            } else if client.horizontal || client.vertical {
                let target = client.extents.inner(area);
                let normal = normal_on_output(client.normal, client.normal_scale, &output, target);
                client.bounds = rect(
                    if client.horizontal {
                        target.x()
                    } else {
                        normal.x()
                    },
                    if client.vertical {
                        target.y()
                    } else {
                        normal.y()
                    },
                    if client.horizontal {
                        target.width()
                    } else {
                        normal.width()
                    },
                    if client.vertical {
                        target.height()
                    } else {
                        normal.height()
                    },
                );
                client.bounds = client.hints.constrain(client.bounds);
            } else if !client.dock
                && !client.desktop
                && self.drag.is_none_or(|drag| drag.client != id)
            {
                // A monitor change recomputes physical borders; clients retain physical sizes.
                // Client toolkits follow scale independently, without a second WM size writer.
                client.bounds = client
                    .extents
                    .inner(position_frame(client.extents.outer(client.bounds), area));
            }
            client.output = output.name;
            client.scale = output.scale;
            if changed || client.cursor.is_none() {
                self.frame_cursor(&mut client)?;
            }
            let frame_bounds = client.extents.outer(client.bounds);
            self.connection
                .configure_window(client.frame, geometry(frame_bounds))?;
            let inner = rect(
                i64::from(client.extents.left),
                i64::from(client.extents.top),
                client.bounds.width(),
                client.bounds.height(),
            );
            self.core(
                client.window,
                X11PeerCoreOperation::Configure(geometry(inner)),
            )?;
            self.set_words(
                client.window,
                b"_NET_FRAME_EXTENTS",
                b"CARDINAL",
                &client.extents.words(),
            )?;
            let visible = self.client_visible(&client);
            if visible != client.mapped {
                if visible {
                    self.connection.map_window(client.frame)?;
                } else {
                    self.connection
                        .window_core_operation(client.frame, X11CoreWindowOperation::Unmap)?;
                }
                client.mapped = visible;
            }
            self.set_words(
                client.window,
                b"WM_STATE",
                b"WM_STATE",
                &[if visible { ICCCM_NORMAL } else { ICCCM_ICONIC }, 0],
            )?;
            self.update_client_states(&mut client)?;
            self.core(
                client.window,
                X11PeerCoreOperation::SendConfigure {
                    width: inner.width() as u16,
                    height: inner.height() as u16,
                },
            )?;
            if changed || client.extents.top > 0 {
                self.paint(&client)?;
            }
            Ok(())
        })();
        self.clients.insert(id, client);
        result?;
        if let Some(target) = self.snapping.placement(id) {
            let client = &self.clients[&id];
            self.snapping.applied(
                id,
                DesktopSnapTarget {
                    frame: client.extents.outer(client.bounds),
                    ..target
                },
            );
        }
        self.publish_snap_state(id)
    }

    fn update_client_states(&mut self, client: &mut Client) -> DesktopWmResult<()> {
        for (name, enabled) in [
            (
                b"_NET_WM_STATE_MAXIMIZED_HORZ".as_slice(),
                client.horizontal,
            ),
            (b"_NET_WM_STATE_MAXIMIZED_VERT", client.vertical),
            (b"_NET_WM_STATE_FULLSCREEN", client.fullscreen),
            (b"_NET_WM_STATE_HIDDEN", client.minimized),
            (
                b"_NET_WM_STATE_FOCUSED",
                self.active == Some(client.window.id()),
            ),
        ] {
            let atom = self.atom(name)?.id();
            if enabled {
                client.states.insert(atom);
            } else {
                client.states.remove(&atom);
            }
        }
        self.set_words(
            client.window,
            b"_NET_WM_STATE",
            b"ATOM",
            &client.states.iter().copied().collect::<Vec<_>>(),
        )
    }

    fn paint(&mut self, client: &Client) -> DesktopWmResult<()> {
        if client.extents.top == 0 {
            return Ok(());
        }
        let frame = client.extents.outer(client.bounds);
        let color = if self.active == Some(client.window.id()) {
            RgbaPixel::new(45, 76, 115, u8::MAX)
        } else {
            RgbaPixel::new(86, 90, 98, u8::MAX)
        };
        let mut title = CpuSurface::new(
            PixelDimensions::new(frame.width(), client.extents.top)?,
            color,
        )?;
        let scale = f64::from(client.scale.numerator()) / f64::from(client.scale.denominator());
        let button = client.scale.snap_edge(FRAME_BUTTON_LOGICAL)? as u32;
        let available = frame
            .width()
            .saturating_sub(button.saturating_mul(FRAME_BUTTON_COUNT as u32));
        if available > 0 && !client.title.is_empty() {
            let (description, font_size) = self.title_font();
            let baseline = self
                .font_map
                .resolve(&description)
                .map(|face| {
                    let font = face.font();
                    let metrics = font.metrics();
                    (f64::from(client.extents.top)
                        + f64::from(i32::from(metrics.ascent) + i32::from(metrics.descent))
                            * font_size
                            * scale
                            / f64::from(font.units_per_em()))
                        / 2.0
                })
                .unwrap_or(TITLE_BASELINE_LOGICAL * scale);
            let mut options = crate::text_layout::ItemizedTextLineOptions::new(
                crate::vector_path::PathPoint::new(TITLE_MARGIN_LOGICAL * scale, baseline)?,
                font_size * scale,
            );
            options.missing_glyphs = crate::text_run::MissingGlyphPolicy::Notdef;
            let shaping = crate::text_run::TextShapingConfig::new(*b"Latn");
            let line = crate::text_layout::ItemizedTextLine::from_text(
                &self.font_map,
                &description,
                &client.title,
                options,
                &shaping,
            )?;
            let fills = line.vector_fills(
                crate::vector_path::FlattenOptions::default(),
                crate::ProfiledColor::from_pixel(RgbaPixel::WHITE, crate::RgbProfile::Srgb),
            )?;
            let scene = crate::vector_render::VectorScene::prepare(
                PixelDimensions::new(available, client.extents.top)?,
                color,
                crate::RgbProfile::Srgb,
                crate::vector_render::VectorCoverage::FourSamples,
                &fills,
            )?;
            let raster = self.renderer.render_vector(&scene)?;
            title.blit(
                &raster.surface,
                rect(0, 0, available, client.extents.top),
                0,
                0,
            )?;
        }
        // Buttons are native-density geometry, including their raster strokes and hit targets.
        for index in 0..FRAME_BUTTON_COUNT as u32 {
            let start = frame
                .width()
                .saturating_sub(button.saturating_mul(index + 1));
            let middle_x = start + button / 2;
            let middle_y = client.extents.top / 2;
            let radius = (button / 6).max(1);
            let stroke = client.scale.snap_edge(1)?.max(1) as u32;
            for offset in 0..radius * 2 {
                let x = middle_x.saturating_sub(radius) + offset;
                let y = match index {
                    0 => middle_y.saturating_sub(radius) + offset,
                    _ => middle_y,
                };
                if index == 0 {
                    title.fill_rect(
                        rect(i64::from(x), i64::from(y), stroke, stroke),
                        RgbaPixel::WHITE,
                    );
                    title.fill_rect(
                        rect(
                            i64::from(x),
                            i64::from(middle_y + radius - offset),
                            stroke,
                            stroke,
                        ),
                        RgbaPixel::WHITE,
                    );
                } else if index == 1 {
                    for edge_y in [middle_y.saturating_sub(radius), middle_y + radius] {
                        title.fill_rect(
                            rect(i64::from(x), i64::from(edge_y), stroke, stroke),
                            RgbaPixel::WHITE,
                        );
                    }
                    for edge_x in [middle_x.saturating_sub(radius), middle_x + radius] {
                        title.fill_rect(
                            rect(
                                i64::from(edge_x),
                                i64::from(middle_y.saturating_sub(radius) + offset),
                                stroke,
                                stroke,
                            ),
                            RgbaPixel::WHITE,
                        );
                    }
                } else {
                    title.fill_rect(
                        rect(i64::from(x), i64::from(y), stroke, stroke),
                        RgbaPixel::WHITE,
                    );
                }
            }
        }
        self.connection.upload_surface(
            client.frame,
            client.gc,
            &title,
            X11ImagePosition { x: 0, y: 0 },
        )?;
        for edge in [
            rect(
                0,
                i64::from(client.extents.top),
                client.extents.left,
                frame.height().saturating_sub(client.extents.top),
            ),
            rect(
                i64::from(frame.width().saturating_sub(client.extents.right)),
                i64::from(client.extents.top),
                client.extents.right,
                frame.height().saturating_sub(client.extents.top),
            ),
            rect(
                0,
                i64::from(frame.height().saturating_sub(client.extents.bottom)),
                frame.width(),
                client.extents.bottom,
            ),
        ] {
            if edge.is_empty() {
                continue;
            }
            let strip = CpuSurface::new(PixelDimensions::new(edge.width(), edge.height())?, color)?;
            self.connection.upload_surface(
                client.frame,
                client.gc,
                &strip,
                X11ImagePosition {
                    x: edge.x() as i16,
                    y: edge.y() as i16,
                },
            )?;
        }
        Ok(())
    }

    /// Re-fit placement intent after output, reservation or appearance changes. Recovery
    /// replaces the connector binding so reconnecting an old display never steals windows back.
    fn reflow_snap(&mut self, id: u32, geometry_changed: bool) -> DesktopWmResult<()> {
        let client = &self.clients[&id];
        let target = self.snapping.placement(id).or(client.fullscreen_snap);
        let Some(target) = target else {
            return Ok(());
        };
        let suspended = client.fullscreen;
        let mut outputs = self.outputs.clone();
        outputs.sort_by_key(|output| {
            std::cmp::Reverse((
                output.name == client.snap_output,
                output_rank(output, target.frame),
                std::cmp::Reverse(output.name.clone()),
            ))
        });
        for output in &outputs {
            let fitted = match target.layout {
                Some(layout) => self.layout_target_on(id, layout, output),
                None if !geometry_changed && output.name == client.snap_output => self
                    .snap_frame_on(id, target.frame, output)
                    .map(|frame| DesktopSnapTarget {
                        frame,
                        layout: None,
                    }),
                None => continue,
            };
            let Ok(fitted) = fitted else {
                continue;
            };
            if suspended {
                let client = self.clients.get_mut(&id).unwrap();
                client.fullscreen_snap = Some(fitted);
                client.snap_output = output.name.clone();
            } else {
                self.set_snap_placement(id, fitted, output);
            }
            return Ok(());
        }
        // A custom physical rectangle has no layout to preserve. Impossible layouts also
        // recover as floating windows without discarding their first logical restore snapshot.
        let output = outputs.first().expect("WM always has an output");
        let client = &self.clients[&id];
        let snapshot = client.snap_restore.unwrap_or(DesktopSnapRestoreGeometry {
            client: client.normal,
            scale: client.normal_scale,
            output: output.bounds,
        });
        let extents = self.frame_extents(output, client.decorated, false);
        let bounds = match self.restored_client(id, snapshot, output) {
            Ok(bounds) => bounds,
            Err(_) => {
                let wanted = snapshot.on_output(output.bounds, output.scale)?;
                let legal = client.hints.constrain_recovery(
                    wanted,
                    DesktopSnapSize {
                        width: u32::from(u16::MAX)
                            .saturating_sub(extents.left + extents.right)
                            .max(1),
                        height: u32::from(u16::MAX)
                            .saturating_sub(extents.top + extents.bottom)
                            .max(1),
                    },
                );
                extents.inner(position_frame(extents.outer(legal), self.area_for(output)))
            }
        };
        self.snapping.clear(id);
        let client = self.clients.get_mut(&id).unwrap();
        client.fullscreen_snap = None;
        client.horizontal = false;
        client.vertical = false;
        client.normal = bounds;
        client.normal_scale = output.scale;
        client.snap_output = output.name.clone();
        client.output = output.name.clone();
        client.bounds = if suspended { output.bounds } else { bounds };
        Ok(())
    }

    fn refresh(&mut self) -> DesktopWmResult<()> {
        if let Some(path) = self.connection.published_scale_policy_path()? {
            self.appearance_path =
                Some(crate::desktop_scale_bridge::DesktopScaleBridgeProfile::path_for(&path));
        }
        let mut appearance_changed = false;
        if let Some(path) = &self.appearance_path {
            if let Ok(profile) = crate::desktop_scale_bridge::DesktopScaleBridgeProfile::load(path)
            {
                if profile != self.appearance {
                    let search = crate::gdk_desktop::GdkCursorThemeSearch::from_environment()?;
                    self.cursor_search = if let Some(theme) = &profile.cursor_theme {
                        search.with_theme(theme)?
                    } else {
                        search
                    };
                    self.appearance = profile;
                    appearance_changed = true;
                }
            }
        }
        let root_geometry = self.connection.query_window_geometry(self.root)?.geometry;
        let root_bounds = rect(
            0,
            0,
            u32::from(root_geometry.width),
            u32::from(root_geometry.height),
        );
        let mut outputs = match self
            .connection
            .discover_outputs(&X11OutputOptions::default())
        {
            Ok(snapshot) if !snapshot.stable_topology => return Ok(()),
            Ok(snapshot) => snapshot
                .outputs
                .into_iter()
                .map(|output| DesktopWmOutput {
                    name: output.name,
                    bounds: output.bounds,
                    scale: output.scale,
                    primary: output.primary,
                })
                .collect::<Vec<_>>(),
            Err(X11Error::Unsupported(_)) => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        outputs.retain(|output| !output.bounds.is_empty());
        if outputs.is_empty() {
            outputs.push(DesktopWmOutput {
                name: "screen".into(),
                bounds: root_bounds,
                scale: ScaleFactor::default(),
                primary: true,
            });
        }
        let mut reservations = Vec::new();
        let docks: Vec<_> = self
            .clients
            .iter()
            .filter(|(_, c)| c.dock && c.mapped)
            .map(|(id, c)| (*id, c.window))
            .collect();
        for (id, window) in docks {
            if let Ok(values) = self.words(window, PANEL_RESERVATION_PROPERTY, b"CARDINAL") {
                if let Some(bounds) = wire_rect(&values).filter(|r| !r.is_empty()) {
                    reservations.push((
                        id,
                        DesktopReservation {
                            bounds,
                            edge: DesktopReservationEdge::Top,
                        },
                    ));
                    continue;
                }
            }
            let partial = self
                .words(window, b"_NET_WM_STRUT_PARTIAL", b"CARDINAL")
                .unwrap_or_default();
            let words = if partial.len() == 12 {
                partial
            } else {
                self.words(window, b"_NET_WM_STRUT", b"CARDINAL")
                    .unwrap_or_default()
            };
            reservations.extend(
                strut_reservations(root_bounds, &words)
                    .into_iter()
                    .map(|r| (id, r)),
            );
        }
        let geometry_changed = outputs != self.outputs || reservations != self.reservations;
        let changed = geometry_changed || appearance_changed;
        if changed {
            self.close_layout_picker()?;
        }
        if changed && self.drag.is_some() {
            self.end_drag(false)?;
        }
        self.outputs = outputs;
        self.reservations = reservations;
        let mut words = vec![WORKAREA_VERSION];
        for output in &self.outputs {
            words.extend(rectangle_words(output.bounds));
            words.extend(rectangle_words(self.area_for(output)));
        }
        self.root_words(OUTPUT_WORKAREAS_PROPERTY, b"CARDINAL", words)?;
        let global_reservations: Vec<_> = self.reservations.iter().map(|(_, r)| *r).collect();
        let global = desktop_workarea(root_bounds, &global_reservations);
        let mut words = Vec::new();
        for _ in 0..self.workspace_count {
            words.extend(rectangle_words(global));
        }
        self.root_words(b"_NET_WORKAREA", b"CARDINAL", words)?;
        self.root_words(
            b"_NET_DESKTOP_GEOMETRY",
            b"CARDINAL",
            vec![root_bounds.width(), root_bounds.height()],
        )?;
        self.root_words(
            b"_NET_DESKTOP_VIEWPORT",
            b"CARDINAL",
            vec![0; self.workspace_count as usize * 2],
        )?;
        if changed {
            let ids: Vec<_> = self.clients.keys().copied().collect();
            for id in ids {
                if appearance_changed {
                    if let Some(client) = self.clients.get_mut(&id) {
                        if let Some(cursor) = client.cursor.take() {
                            self.connection.retire_native_cursor(cursor)?;
                        }
                    }
                }
                if let Err(error) = self
                    .reflow_snap(id, geometry_changed)
                    .and_then(|()| self.arrange(id))
                {
                    eprintln!("HexTk WM output change: {error}");
                }
            }
        }
        self.restack()?;
        Ok(())
    }

    fn publish_clients(&mut self) -> DesktopWmResult<()> {
        self.root_words(b"_NET_CLIENT_LIST", b"WINDOW", self.order.clone())?;
        self.root_words(
            b"_NET_ACTIVE_WINDOW",
            b"WINDOW",
            vec![self.active.unwrap_or(0)],
        )?;
        self.restack()
    }

    fn restack(&mut self) -> DesktopWmResult<()> {
        let above = self.atom(b"_NET_WM_STATE_ABOVE")?.id();
        let below = self.atom(b"_NET_WM_STATE_BELOW")?.id();
        let mut order = self.order.clone();
        order.sort_by_key(|id| {
            let c = &self.clients[id];
            if c.desktop {
                0
            } else if c.states.contains(&below) {
                1
            } else if c.fullscreen {
                5
            } else if c.dock {
                4
            } else if c.states.contains(&above) {
                3
            } else {
                2
            }
        });
        if self.published.get(b"_NET_CLIENT_LIST_STACKING".as_slice()) == Some(&order) {
            return Ok(());
        }
        for id in &order {
            let client = &self.clients[id];
            self.connection
                .stack_window(client.frame, None, X11StackMode::Above)?;
        }
        if let Some(preview) = &self.preview {
            preview.raise(&mut self.connection)?;
        }
        self.raise_layout_picker()?;
        self.root_words(b"_NET_CLIENT_LIST_STACKING", b"WINDOW", order)
    }

    fn activate(&mut self, id: u32, time: u32) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client != id)
        {
            self.close_layout_picker()?;
        }
        let Some(client) = self.clients.get(&id) else {
            return Ok(());
        };
        if client.dock || client.desktop {
            return Ok(());
        }
        let workspace = client.workspace;
        let window = client.window;
        let hints = self.words(window, b"WM_HINTS", b"WM_HINTS")?;
        let passive = hints.len() < 2 || hints[0] & INPUT_HINT == 0 || hints[1] != 0;
        let take_focus = self.atom(b"WM_TAKE_FOCUS")?.id();
        let offered_focus = self
            .words(window, b"WM_PROTOCOLS", b"ATOM")?
            .contains(&take_focus);
        if !passive && !offered_focus {
            return Ok(());
        }
        if workspace != ALL_WORKSPACES && workspace != self.workspace {
            self.workspace = workspace;
            self.root_words(b"_NET_CURRENT_DESKTOP", b"CARDINAL", vec![workspace])?;
        }
        self.showing_desktop = false;
        self.root_words(b"_NET_SHOWING_DESKTOP", b"CARDINAL", vec![0])?;
        let old = self.active.replace(id);
        if let Some(client) = self.clients.get_mut(&id) {
            client.minimized = false;
        }
        self.order.retain(|other| *other != id);
        self.order.push(id);
        let ids: Vec<_> = self.clients.keys().copied().collect();
        for other in ids {
            self.arrange(other)?;
        }
        if passive {
            let time = if time == 0 {
                X11FocusTime::current_time()
            } else {
                X11FocusTime::timestamp(time)?
            };
            self.connection.set_input_focus(
                X11FocusDestination::Peer(window),
                X11FocusRevert::PointerRoot,
                time,
            )?;
        }
        if time != 0 && offered_focus {
            self.send(window, b"WM_PROTOCOLS", [take_focus, time, 0, 0, 0])?;
        }
        if old != self.active {
            self.publish_clients()?;
        } else {
            self.restack()?;
        }
        Ok(())
    }

    fn send(
        &mut self,
        window: X11PeerWindow,
        name: &[u8],
        payload: [u32; 5],
    ) -> DesktopWmResult<()> {
        let message_type = self.atom(name)?;
        self.connection
            .desktop_operation(X11DesktopOperation::ClientMessage {
                destination: window,
                window,
                message_type,
                payload,
            })?;
        Ok(())
    }

    fn close(&mut self, id: u32, time: u32) -> DesktopWmResult<()> {
        let Some(client) = self.clients.get(&id) else {
            return Ok(());
        };
        let window = client.window;
        let delete = self.atom(b"WM_DELETE_WINDOW")?.id();
        if self
            .words(window, b"WM_PROTOCOLS", b"ATOM")?
            .contains(&delete)
        {
            self.send(window, b"WM_PROTOCOLS", [delete, time, 0, 0, 0])?;
        } else {
            self.connection.wm_kill_client(window)?;
        }
        Ok(())
    }

    fn unmanage(&mut self, id: u32, destroyed: bool) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client == id)
        {
            self.close_layout_picker()?;
        }
        self.snapping.clear(id);
        let Some(client) = self.clients.remove(&id) else {
            return Ok(());
        };
        self.order.retain(|other| *other != id);
        let was_active = self.active == Some(id);
        if was_active {
            self.active = None;
        }
        if self.drag.is_some_and(|d| d.client == id) {
            self.end_drag(false)?;
        }
        let destroyed = if destroyed {
            true
        } else {
            match self.connection.query_window_attributes(client.window) {
                Ok(_) => false,
                Err(X11Error::ServerRequest(error)) if error.code == BAD_WINDOW => true,
                Err(error) => return Err(error.into()),
            }
        };
        if !destroyed {
            self.core(
                client.window,
                X11PeerCoreOperation::Reparent {
                    parent: self.root,
                    x: client.bounds.x() as i16,
                    y: client.bounds.y() as i16,
                },
            )?;
            self.connection.wm_configure(
                client.window,
                X11WmConfigure {
                    border: Some(client.original_border),
                    ..Default::default()
                },
            )?;
            self.connection.wm_save_set(client.window, false)?;
            for name in [
                b"_NET_FRAME_EXTENTS".as_slice(),
                b"WM_STATE",
                SNAP_STATE_PROPERTY,
            ] {
                let property = self.atom(name)?;
                self.connection
                    .desktop_operation(X11DesktopOperation::Native(
                        X11NativeDesktopOperation::PropertyDelete {
                            window: client.window,
                            property,
                        },
                    ))?;
            }
        }
        self.connection.free_graphics_context(client.gc)?;
        if let Some(cursor) = client.cursor {
            self.connection.retire_native_cursor(cursor)?;
        }
        if self.connection.validate_owned_window(client.frame).is_ok() {
            self.connection.destroy_window(client.frame)?;
        }
        if was_active {
            if let Some(next) = self
                .order
                .iter()
                .rev()
                .find(|id| {
                    self.clients
                        .get(id)
                        .is_some_and(|c| !c.dock && !c.desktop && c.mapped)
                })
                .copied()
            {
                self.activate(next, 0)?;
            }
        }
        self.refresh()?;
        self.publish_clients()
    }

    fn shutdown(&mut self) -> DesktopWmResult<()> {
        self.close_layout_picker()?;
        self.end_drag(false)?;
        self.release_snap_keyboard()?;
        let clients: Vec<_> = self.clients.keys().copied().collect();
        for id in clients {
            // Restore every surviving application, including minimized or off-workspace clients.
            if let Some(client) = self.clients.get(&id) {
                let _ = self.core(client.window, X11PeerCoreOperation::Map);
            }
            let _ = self.unmanage(id, false);
        }
        for name in [
            b"_NET_SUPPORTING_WM_CHECK".as_slice(),
            b"_NET_SUPPORTED",
            b"_NET_CLIENT_LIST",
            b"_NET_CLIENT_LIST_STACKING",
            b"_NET_ACTIVE_WINDOW",
            OUTPUT_WORKAREAS_PROPERTY,
            SNAP_REQUEST_PROPERTY,
            SNAP_LAYOUTS_PROPERTY,
            SNAP_PREVIEW_PROPERTY,
            crate::desktop_snap::SNAP_PICKER_PROPERTY,
            b"_NET_WORKAREA",
        ] {
            let property = self.atom(name)?;
            self.connection
                .desktop_operation(X11DesktopOperation::Native(
                    X11NativeDesktopOperation::PropertyDelete {
                        window: self.root,
                        property,
                    },
                ))?;
        }
        self.connection.destroy_window(self.check)?;
        self.connection
            .set_peer_event_mask(self.root, X11EventMask::from_bits(0)?)?;
        self.connection.synchronize()?;
        Ok(())
    }

    fn change_state(&mut self, id: u32, operation: u32, atoms: &[u32]) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client == id)
        {
            self.close_layout_picker()?;
        }
        if operation > 2 {
            return Ok(());
        }
        let horizontal = self.atom(b"_NET_WM_STATE_MAXIMIZED_HORZ")?.id();
        let vertical = self.atom(b"_NET_WM_STATE_MAXIMIZED_VERT")?.id();
        let fullscreen = self.atom(b"_NET_WM_STATE_FULLSCREEN")?.id();
        if operation == 0
            && atoms.contains(&horizontal)
            && atoms.contains(&vertical)
            && self
                .clients
                .get(&id)
                .is_some_and(|client| client.snap_restore.is_some() && !client.fullscreen)
        {
            self.restore_snap(id)?;
            return self.restack();
        }
        let previous_snap = self.snapping.placement(id);
        if atoms
            .iter()
            .any(|atom| [horizontal, vertical, fullscreen].contains(atom))
        {
            self.snapping.clear(id);
        }
        let hidden = self.atom(b"_NET_WM_STATE_HIDDEN")?.id();
        let focused = self.atom(b"_NET_WM_STATE_FOCUSED")?.id();
        let sticky = self.atom(b"_NET_WM_STATE_STICKY")?.id();
        let Some(client) = self.clients.get(&id) else {
            return Ok(());
        };
        let output = self.output_for(client.bounds);
        let area = self.area_for(&output);
        let client = self.clients.get_mut(&id).unwrap();
        let was_constrained = client.horizontal || client.vertical || client.fullscreen;
        let was_fullscreen = client.fullscreen;
        let mut seen = BTreeSet::new();
        for atom in atoms
            .iter()
            .copied()
            .filter(|atom| *atom != 0 && *atom != hidden && *atom != focused)
        {
            if !seen.insert(atom) {
                continue;
            }
            let enabled = match operation {
                0 => false,
                1 => true,
                _ => !client.states.contains(&atom),
            };
            if enabled {
                client.states.insert(atom);
            } else {
                client.states.remove(&atom);
            }
            if atom == horizontal {
                client.horizontal = enabled;
            }
            if atom == vertical {
                client.vertical = enabled;
            }
            if atom == fullscreen {
                client.fullscreen = enabled;
            }
            if atom == sticky {
                client.workspace = if enabled {
                    ALL_WORKSPACES
                } else {
                    self.workspace
                };
            }
        }
        let constrained = client.horizontal || client.vertical || client.fullscreen;
        if !was_fullscreen && client.fullscreen {
            client.fullscreen_snap = previous_snap;
        }
        let return_snap = if was_fullscreen && !client.fullscreen {
            client.fullscreen_snap.take()
        } else {
            None
        };
        if !was_constrained && constrained {
            client.normal = client
                .snap_restore
                .map_or(client.bounds, |snapshot| snapshot.client);
            client.normal_scale = client
                .snap_restore
                .map_or(client.scale, |snapshot| snapshot.scale);
        }
        if was_constrained && !constrained {
            client.bounds = normal_on_output(client.normal, client.normal_scale, &output, area);
        }
        if let Some(target) = return_snap {
            self.apply_snap(id, target)?;
            return self.restack();
        }
        self.arrange(id)?;
        self.restack()
    }

    fn configure(&mut self, id: u32, changes: X11WmConfigure) -> DesktopWmResult<()> {
        if self
            .picker
            .as_ref()
            .is_some_and(|picker| picker.client == id)
        {
            self.close_layout_picker()?;
        }
        if changes.x.is_some()
            || changes.y.is_some()
            || changes.width.is_some()
            || changes.height.is_some()
        {
            self.snapping.clear(id);
        }
        let Some(client) = self.clients.get_mut(&id) else {
            let window = self.connection.peer_window(id)?;
            self.connection.wm_configure(window, changes)?;
            return Ok(());
        };
        if !client.horizontal && !client.vertical && !client.fullscreen {
            if changes.x.is_some()
                || changes.y.is_some()
                || changes.width.is_some()
                || changes.height.is_some()
            {
                client.snap_restore = None;
            }
            client.bounds = rect(
                changes.x.map_or(client.bounds.x(), i64::from),
                changes.y.map_or(client.bounds.y(), i64::from),
                changes
                    .width
                    .map_or(client.bounds.width(), u32::from)
                    .max(1),
                changes
                    .height
                    .map_or(client.bounds.height(), u32::from)
                    .max(1),
            );
            if !client.dock && !client.desktop {
                client.bounds = client.hints.constrain_normal(client.bounds);
            }
            client.normal = client.bounds;
            client.normal_scale = client.scale;
        }
        if let Some(stack) = changes.stack {
            if stack == 0 {
                self.order.retain(|other| *other != id);
                self.order.push(id);
            } else if stack == 1 {
                self.order.retain(|other| *other != id);
                self.order.insert(0, id);
            }
        }
        self.arrange(id)?;
        self.refresh()?;
        self.restack()
    }

    fn event(&mut self, event: X11Event) -> DesktopWmResult<()> {
        if let Some(request) = X11WmRequest::decode(&event)? {
            return match request {
                X11WmRequest::Map { window, .. } => self.manage(window),
                X11WmRequest::Configure {
                    window, changes, ..
                } => self.configure(window, changes),
            };
        }
        match event.kind {
            X11EventKind::Destroy { window, .. } if !event.synthetic => {
                self.unmanage(window, true)?
            }
            X11EventKind::Unmap {
                event_window,
                window,
                ..
            } if event_window == window || event.synthetic => {
                if let Some(client) = self.clients.get_mut(&window) {
                    if client.ignored_unmaps > 0 {
                        client.ignored_unmaps -= 1;
                    } else {
                        self.unmanage(window, false)?;
                    }
                }
            }
            X11EventKind::Expose {
                window,
                remaining: 0,
                ..
            } => {
                if self.picker_expose(window)? {
                    return Ok(());
                }
                if let Some(preview) = &self.preview {
                    if preview.contains(window) {
                        return preview.repaint(&mut self.connection, window);
                    }
                }
                if let Some(id) = self
                    .clients
                    .iter()
                    .find(|(_, c)| c.frame.id() == window)
                    .map(|(id, _)| *id)
                {
                    if let Some(client) = self.clients.remove(&id) {
                        let result = self.paint(&client);
                        self.clients.insert(id, client);
                        result?;
                    }
                }
            }
            X11EventKind::PropertyChanged { window, atom, .. }
                if self.clients.contains_key(&window) =>
            {
                self.property_changed(window, atom)?
            }
            X11EventKind::ClientMessage {
                window,
                message_type,
                format: 32,
                data,
            } => {
                let mut words = [0; 5];
                for (slot, bytes) in words.iter_mut().zip(data.chunks_exact(size_of::<u32>())) {
                    *slot = u32::from_le_bytes(bytes.try_into().unwrap());
                }
                self.client_message(window, message_type, words)?;
            }
            X11EventKind::Crossing(crossing)
                if !crossing.entered && crossing.mode == NORMAL_CROSSING && !event.synthetic =>
            {
                self.leave_picker_hover(crossing.window);
            }
            X11EventKind::Crossing(crossing)
                if crossing.entered
                    && crossing.mode == NORMAL_CROSSING
                    && !event.synthetic
                    && self.drag.is_none()
                    && !self.showing_desktop =>
            {
                if self
                    .clients
                    .get(&crossing.window)
                    .is_some_and(|client| client.mapped)
                    && self.active != Some(crossing.window)
                {
                    self.activate(crossing.window, crossing.time_ms)?;
                }
            }
            X11EventKind::MappingChanged(change)
                if !event.synthetic
                    && matches!(
                        change.kind,
                        X11MappingKind::Keyboard | X11MappingKind::Modifier
                    ) =>
            {
                self.close_layout_picker()?;
                self.install_snap_keyboard()?;
            }
            X11EventKind::Input(input) if !event.synthetic => self.input(input)?,
            X11EventKind::SelectionCleared { selection, .. } if !event.synthetic => {
                let name = self
                    .connection
                    .get_atom_name(self.connection.observed_atom(selection)?)?;
                if name.as_bytes().starts_with(b"WM_S") {
                    return Err("WM selection ownership was lost".into());
                }
            }
            _ => (),
        }
        Ok(())
    }

    fn reconcile_client_constraints(&mut self, id: u32) -> DesktopWmResult<()> {
        if self.drag.is_some_and(|drag| drag.client == id) {
            self.snapping.clear(id);
        } else {
            self.reflow_snap(id, false)?;
        }
        self.arrange(id)
    }

    fn property_changed(&mut self, id: u32, atom: u32) -> DesktopWmResult<()> {
        let window = self.clients[&id].window;
        if atom == self.atom(b"_MOTIF_WM_HINTS")?.id() {
            if self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.client == id)
            {
                self.close_layout_picker()?;
            }
            let decorated = self.decorated(window)?;
            if let Some(client) = self.clients.get_mut(&id) {
                client.decorated = decorated && !client.dock && !client.desktop;
            }
            self.reconcile_client_constraints(id)?;
        } else if atom == self.atom(b"WM_NORMAL_HINTS")?.id() {
            if self
                .picker
                .as_ref()
                .is_some_and(|picker| picker.client == id)
            {
                self.close_layout_picker()?;
            }
            let hints =
                SizeHints::from_words(&self.words(window, b"WM_NORMAL_HINTS", b"WM_SIZE_HINTS")?);
            self.clients.get_mut(&id).unwrap().hints = hints;
            self.reconcile_client_constraints(id)?;
        } else if atom == self.atom(b"_NET_WM_NAME")?.id() || atom == self.atom(b"WM_NAME")?.id() {
            let title = self.title(window)?;
            self.clients.get_mut(&id).unwrap().title = title;
            self.arrange(id)?;
        } else if [
            self.atom(PANEL_RESERVATION_PROPERTY)?.id(),
            self.atom(b"_NET_WM_STRUT_PARTIAL")?.id(),
            self.atom(b"_NET_WM_STRUT")?.id(),
        ]
        .contains(&atom)
        {
            self.refresh()?;
        }
        Ok(())
    }

    fn client_message(&mut self, id: u32, atom: u32, words: [u32; 5]) -> DesktopWmResult<()> {
        if atom == self.atom(b"_NET_REQUEST_FRAME_EXTENTS")?.id() {
            let window = self.connection.peer_window(id)?;
            let native = self.connection.query_window_geometry(window)?.geometry;
            let output = self.output_for(rect(
                i64::from(native.x),
                i64::from(native.y),
                u32::from(native.width),
                u32::from(native.height),
            ));
            let decorated = self.decorated(window)?;
            let extents = self.frame_extents(&output, decorated, false);
            return self.set_words(window, b"_NET_FRAME_EXTENTS", b"CARDINAL", &extents.words());
        }
        if atom == self.atom(b"_NET_CURRENT_DESKTOP")?.id() {
            if words[0] < self.workspace_count {
                self.workspace = words[0];
                self.root_words(b"_NET_CURRENT_DESKTOP", b"CARDINAL", vec![self.workspace])?;
                self.active = None;
                let ids: Vec<_> = self.clients.keys().copied().collect();
                for id in ids {
                    self.arrange(id)?;
                }
                self.publish_clients()?;
                self.refresh()?;
            }
        } else if atom == self.atom(b"_NET_SHOWING_DESKTOP")?.id() {
            self.showing_desktop = words[0] != 0;
            self.root_words(
                b"_NET_SHOWING_DESKTOP",
                b"CARDINAL",
                vec![u32::from(self.showing_desktop)],
            )?;
            let ids: Vec<_> = self.clients.keys().copied().collect();
            for id in ids {
                self.arrange(id)?;
            }
        } else if atom == self.atom(b"_NET_NUMBER_OF_DESKTOPS")?.id() {
            if (1..=MAX_WORKSPACES).contains(&words[0]) {
                self.workspace_count = words[0];
                self.workspace = self.workspace.min(words[0] - 1);
                self.root_words(
                    b"_NET_NUMBER_OF_DESKTOPS",
                    b"CARDINAL",
                    vec![self.workspace_count],
                )?;
                self.root_words(b"_NET_CURRENT_DESKTOP", b"CARDINAL", vec![self.workspace])?;
                let ids: Vec<_> = self.clients.keys().copied().collect();
                for id in ids {
                    let client = self.clients.get_mut(&id).unwrap();
                    if client.workspace != ALL_WORKSPACES {
                        client.workspace = client.workspace.min(self.workspace_count - 1);
                    }
                    self.arrange(id)?;
                }
                self.refresh()?;
            }
        } else if !self.clients.contains_key(&id) {
            return Ok(());
        } else if atom == self.atom(SNAP_REQUEST_PROPERTY)?.id() {
            self.request_snap(id, DesktopSnapRequest::from_words(words)?)?;
        } else if atom == self.atom(b"_NET_ACTIVE_WINDOW")?.id() {
            self.activate(id, words[1])?;
        } else if atom == self.atom(b"_NET_CLOSE_WINDOW")?.id() {
            self.close(id, words[0])?;
        } else if atom == self.atom(b"_NET_WM_STATE")?.id() {
            self.change_state(id, words[0], &words[1..3])?;
        } else if atom == self.atom(b"WM_CHANGE_STATE")?.id() && words[0] == ICCCM_ICONIC {
            self.clients.get_mut(&id).unwrap().minimized = true;
            self.arrange(id)?;
        } else if atom == self.atom(b"_NET_WM_DESKTOP")?.id() {
            if words[0] == ALL_WORKSPACES || words[0] < self.workspace_count {
                let client = self.clients.get_mut(&id).unwrap();
                client.workspace = words[0];
                let window = client.window;
                self.set_words(window, b"_NET_WM_DESKTOP", b"CARDINAL", &[words[0]])?;
                self.arrange(id)?;
                self.refresh()?;
            }
        } else if atom == self.atom(b"_NET_MOVERESIZE_WINDOW")?.id() {
            let flag = |bit: u32| words[0] & (1u32 << bit) != 0;
            self.configure(
                id,
                X11WmConfigure {
                    x: flag(8).then_some(words[1] as i16),
                    y: flag(9).then_some(words[2] as i16),
                    width: flag(10).then_some(words[3].clamp(1, u32::from(u16::MAX)) as u16),
                    height: flag(11).then_some(words[4].clamp(1, u32::from(u16::MAX)) as u16),
                    ..Default::default()
                },
            )?;
        } else if atom == self.atom(b"_NET_WM_MOVERESIZE")?.id() {
            if words[2] == MOVERESIZE_CANCEL {
                self.end_drag(false)?;
            } else if words[2] <= MOVERESIZE_MOVE {
                let edges = match words[2] {
                    0 => EDGE_TOP | EDGE_LEFT,
                    1 => EDGE_TOP,
                    2 => EDGE_TOP | EDGE_RIGHT,
                    3 => EDGE_RIGHT,
                    4 => EDGE_BOTTOM | EDGE_RIGHT,
                    5 => EDGE_BOTTOM,
                    6 => EDGE_BOTTOM | EDGE_LEFT,
                    7 => EDGE_LEFT,
                    _ => 0,
                };
                self.begin_drag(id, words[0] as i16, words[1] as i16, edges)?;
            }
        }
        Ok(())
    }

    fn begin_drag(&mut self, id: u32, x: i16, y: i16, edges: u8) -> DesktopWmResult<()> {
        self.close_layout_picker()?;
        if self.drag.is_some() {
            self.end_drag(false)?;
        }
        let Some(client) = self.clients.get(&id) else {
            return Ok(());
        };
        if client.dock || client.desktop || client.fullscreen {
            return Ok(());
        }
        let frame = client.frame;
        let logical_restore = client.snap_restore.or_else(|| {
            (client.horizontal || client.vertical).then_some(DesktopSnapRestoreGeometry {
                client: client.normal,
                scale: client.normal_scale,
                output: self.output_for(client.normal).bounds,
            })
        });
        let anchor = DesktopSnapDragAnchor {
            frame: client.extents.outer(client.bounds),
            press: DesktopSnapPoint {
                x: i64::from(x),
                y: i64::from(y),
            },
            scale: client.scale,
            title_height: client.extents.top,
        };
        let restore = DragRestore {
            bounds: client.bounds,
            normal: client.normal,
            normal_scale: client.normal_scale,
            horizontal: client.horizontal,
            vertical: client.vertical,
            snap: self.snapping.placement(id),
            snap_restore: client.snap_restore,
        };
        let activation_distance = client.scale.snap_edge(SNAP_DRAG_ACTIVATION_LOGICAL)?.max(1);
        let report = self
            .connection
            .acquire_drag_grab(frame, self.root, Vec::new(), None)?;
        let Some(lease) = report.lease else {
            return Ok(());
        };
        let client = &self.clients[&id];
        let bounds = client.bounds;
        self.drag = Some(Drag {
            client: id,
            root_x: x,
            root_y: y,
            bounds,
            edges,
            lease,
            restore,
            activation_distance,
            moved: false,
            automatic_snap: true,
            logical_restore,
            anchor,
            detached: false,
            restored_scale: client.scale,
            pointer: anchor.press,
        });
        self.snapping.begin(
            id,
            if edges == 0 {
                DesktopSnapInteractionKind::Move
            } else {
                DesktopSnapInteractionKind::Resize
            },
        );
        if let Err(error) = self.publish_snap_state(id) {
            self.end_drag(false)?;
            return Err(error);
        }
        Ok(())
    }

    fn end_drag(&mut self, commit: bool) -> DesktopWmResult<()> {
        let preview_result = self.clear_snap_preview();
        let candidate = self.snapping.finish(commit);
        if let Some(drag) = self.drag.take() {
            self.connection.retire_drag_grab(drag.lease)?;
            if !commit || !drag.moved || (!drag.detached && drag.logical_restore.is_some()) {
                self.snapping.clear(drag.client);
                if let Some(client) = self.clients.get_mut(&drag.client) {
                    client.bounds = drag.restore.bounds;
                    client.normal = drag.restore.normal;
                    client.normal_scale = drag.restore.normal_scale;
                    client.horizontal = drag.restore.horizontal;
                    client.vertical = drag.restore.vertical;
                    client.snap_restore = drag.restore.snap_restore;
                    if let Some(target) = drag.restore.snap {
                        self.snapping.applied(drag.client, target);
                    }
                }
            } else if candidate.is_none() {
                let output = if drag.edges == 0 && drag.logical_restore.is_some() {
                    self.output_at(drag.pointer).cloned()
                } else {
                    None
                }
                .unwrap_or_else(|| self.output_for(self.clients[&drag.client].bounds));
                let bounds = if drag.edges == 0 {
                    if let Some(snapshot) = drag.logical_restore {
                        let restored = self.restored_client(drag.client, snapshot, &output)?;
                        let extents = self.frame_extents(
                            &output,
                            self.clients[&drag.client].decorated,
                            false,
                        );
                        let size = extents.outer(restored);
                        let frame = drag.anchor.place(
                            drag.pointer,
                            DesktopSnapSize {
                                width: size.width(),
                                height: size.height(),
                            },
                            output.scale,
                            extents.top,
                        )?;
                        extents.inner(clamp_frame(frame, self.area_for(&output)))
                    } else {
                        self.clients[&drag.client].bounds
                    }
                } else {
                    self.clients[&drag.client].bounds
                };
                let client = self.clients.get_mut(&drag.client).unwrap();
                client.bounds = bounds;
                client.normal = bounds;
                client.normal_scale = output.scale;
                client.snap_restore = None;
            }
            self.arrange(drag.client)?;
        }
        preview_result?;
        if let Some((id, frame)) = candidate {
            self.apply_snap(id, frame)?;
        }
        Ok(())
    }

    fn track_drag_snap(&mut self, point: DesktopSnapPoint) -> DesktopWmResult<()> {
        let Some(drag) = self.drag.filter(|drag| drag.edges == 0 && drag.moved) else {
            return Ok(());
        };
        let target = self
            .output_at(point)
            .and_then(|output| DesktopSnapLayout::at_pointer(output.bounds, output.scale, point))
            .and_then(|layout| self.layout_target(drag.client, layout, point).ok());
        // No hit and an impossible fit both withdraw the preceding candidate.
        self.snapping.track_pointer(drag.client, target)?;
        self.publish_snap_state(drag.client)
    }

    fn move_drag(&mut self, point: DesktopSnapPoint) -> DesktopWmResult<()> {
        let Some(drag) = self.drag else {
            return Ok(());
        };
        let dx = point.x - i64::from(drag.root_x);
        let dy = point.y - i64::from(drag.root_y);
        let active = self.drag.as_mut().unwrap();
        active.pointer = point;
        active.moved |= dx.abs().max(dy.abs()) >= drag.activation_distance;
        if !active.moved {
            return Ok(());
        }
        if drag.edges == 0 {
            if let Some(snapshot) = drag.logical_restore {
                let Some(output) = self.output_at(point).cloned() else {
                    return Ok(());
                };
                if !drag.detached || output.scale != drag.restored_scale {
                    // An impossible restored fit leaves the original placement and history intact.
                    let Ok(restored) = self.restored_client(drag.client, snapshot, &output) else {
                        return Ok(());
                    };
                    let extents =
                        self.frame_extents(&output, self.clients[&drag.client].decorated, false);
                    let outer = extents.outer(restored);
                    let frame = drag.anchor.place(
                        point,
                        DesktopSnapSize {
                            width: outer.width(),
                            height: outer.height(),
                        },
                        output.scale,
                        extents.top,
                    )?;
                    let bounds = extents.inner(frame);
                    self.snapping.clear(drag.client);
                    let client = self.clients.get_mut(&drag.client).unwrap();
                    client.horizontal = false;
                    client.vertical = false;
                    client.snap_restore = Some(snapshot);
                    client.bounds = bounds;
                    client.normal = bounds;
                    client.normal_scale = output.scale;
                    let active = self.drag.as_mut().unwrap();
                    active.detached = true;
                    active.restored_scale = output.scale;
                    active.root_x = i16::try_from(point.x)?;
                    active.root_y = i16::try_from(point.y)?;
                    active.bounds = bounds;
                    return self.arrange(drag.client);
                }
            }
        }
        if !drag.detached {
            self.snapping.clear(drag.client);
            let client = self.clients.get_mut(&drag.client).unwrap();
            client.horizontal = false;
            client.vertical = false;
            if drag.edges != 0 {
                client.snap_restore = None;
            }
            self.drag.as_mut().unwrap().detached = true;
        }
        let (mut x, mut y, mut right, mut bottom) = (
            drag.bounds.x(),
            drag.bounds.y(),
            drag.bounds.right(),
            drag.bounds.bottom(),
        );
        if drag.edges == 0 {
            x += dx;
            right += dx;
            y += dy;
            bottom += dy;
        } else {
            if drag.edges & EDGE_LEFT != 0 {
                x = (x + dx).min(right - 1);
            }
            if drag.edges & EDGE_RIGHT != 0 {
                right = (right + dx).max(x + 1);
            }
            if drag.edges & EDGE_TOP != 0 {
                y = (y + dy).min(bottom - 1);
            }
            if drag.edges & EDGE_BOTTOM != 0 {
                bottom = (bottom + dy).max(y + 1);
            }
        }
        if let Some(client) = self.clients.get_mut(&drag.client) {
            client.bounds =
                client
                    .hints
                    .constrain(rect(x, y, (right - x) as u32, (bottom - y) as u32));
            client.normal = client.bounds;
            client.normal_scale = client.scale;
        }
        self.arrange(drag.client)
    }

    fn input(&mut self, input: X11InputEvent) -> DesktopWmResult<()> {
        match self.picker_input(input) {
            Ok(true) => return Ok(()),
            Err(error) => {
                self.close_layout_picker()?;
                return Err(error);
            }
            Ok(false) => (),
        }
        if self.drag.is_none() && self.picker_secondary_press(input)? {
            return Ok(());
        }
        if self.drag.is_none() && self.keyboard_snap(input)? {
            return Ok(());
        }
        if self.drag.is_some() {
            if !input.same_screen || input.root != self.root.id() {
                return self.end_drag(false);
            }
            if input.kind == X11InputKind::KeyPress {
                if self
                    .connection
                    .keyboard_mapping()?
                    .row(input.detail)?
                    .contains(&KEYSYM_ESCAPE)
                {
                    return self.end_drag(false);
                }
                return Ok(());
            }
        }
        let point = DesktopSnapPoint {
            x: i64::from(input.root_x),
            y: i64::from(input.root_y),
        };
        if input.kind == X11InputKind::ButtonRelease && input.detail == PRIMARY_BUTTON {
            if self.drag.is_some() {
                self.move_drag(point)?;
                if self.drag.is_some_and(|drag| drag.automatic_snap) {
                    self.track_drag_snap(point)?;
                }
            }
            return self.end_drag(true);
        }
        if input.kind == X11InputKind::Motion {
            if self.drag.is_none() {
                self.hover_layout_picker(point);
            }
            self.move_drag(point)?;
            if let Some(drag) = self
                .drag
                .as_mut()
                .filter(|drag| drag.moved && drag.edges == 0)
            {
                drag.automatic_snap = true;
                self.track_drag_snap(point)?;
            }
            return Ok(());
        }
        if input.kind != X11InputKind::ButtonPress || input.detail != PRIMARY_BUTTON {
            return Ok(());
        }
        let Some(id) = self
            .clients
            .iter()
            .find(|(_, client)| client.frame.id() == input.window)
            .map(|(id, _)| *id)
        else {
            return Ok(());
        };
        self.activate(id, input.time_ms)?;
        let client = &self.clients[&id];
        let extents = client.extents;
        let bounds = extents.outer(client.bounds);
        let x = i64::from(input.x);
        let y = i64::from(input.y);
        let border = i64::from(extents.left);
        let button = client.scale.snap_edge(FRAME_BUTTON_LOGICAL)?;
        if y >= border
            && y < i64::from(extents.top)
            && x >= i64::from(bounds.width()) - button * FRAME_BUTTON_COUNT
        {
            let index = (i64::from(bounds.width()) - 1 - x) / button;
            match index {
                0 => self.close(id, input.time_ms)?,
                1 => {
                    self.request_snap(id, DesktopSnapRequest::ToggleMaximize)?;
                }
                2 => {
                    self.clients.get_mut(&id).unwrap().minimized = true;
                    self.arrange(id)?;
                }
                _ => (),
            }
        } else {
            let mut edges = 0;
            if x < border {
                edges |= EDGE_LEFT;
            }
            if x >= i64::from(bounds.width()) - i64::from(extents.right) {
                edges |= EDGE_RIGHT;
            }
            if y < border {
                edges |= EDGE_TOP;
            }
            if y >= i64::from(bounds.height()) - i64::from(extents.bottom) {
                edges |= EDGE_BOTTOM;
            }
            self.begin_drag(id, input.root_x, input.root_y, edges)?;
        }
        Ok(())
    }
}

/// EWMH strut distances use root edges and inclusive partial ranges. Invalid partial records
/// never become unbounded reservations. A four-word legacy strut spans the corresponding edge.
pub fn strut_reservations(root: PixelRect, words: &[u32]) -> Vec<DesktopReservation> {
    if ![4, 12].contains(&words.len()) {
        return Vec::new();
    }
    let mut result = Vec::new();
    for (index, edge) in [
        DesktopReservationEdge::Left,
        DesktopReservationEdge::Right,
        DesktopReservationEdge::Top,
        DesktopReservationEdge::Bottom,
    ]
    .into_iter()
    .enumerate()
    {
        let vertical = index < 2;
        let limit = if vertical {
            root.height()
        } else {
            root.width()
        };
        let distance = words[index].min(if vertical {
            root.width()
        } else {
            root.height()
        });
        if distance == 0 || limit == 0 {
            continue;
        }
        let (start, end) = if words.len() == 12 {
            (words[4 + index * 2], words[5 + index * 2])
        } else {
            (0, limit - 1)
        };
        if start > end || start >= limit {
            continue;
        }
        let length = end.min(limit - 1) - start + 1;
        let bounds = match edge {
            DesktopReservationEdge::Left => {
                rect(root.x(), root.y() + i64::from(start), distance, length)
            }
            DesktopReservationEdge::Right => rect(
                root.right() - i64::from(distance),
                root.y() + i64::from(start),
                distance,
                length,
            ),
            DesktopReservationEdge::Top => {
                rect(root.x() + i64::from(start), root.y(), length, distance)
            }
            DesktopReservationEdge::Bottom => rect(
                root.x() + i64::from(start),
                root.bottom() - i64::from(distance),
                length,
                distance,
            ),
        };
        result.push(DesktopReservation { bounds, edge });
    }
    result
}
