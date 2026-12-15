//! Module: hex_toolkit::wayland
//! Purpose: Native Linux Wayland client backend implementing xdg-shell toplevels & popups,
//! server-side decorations (`zxdg_decoration_manager_v1`), pointer/scroll/keyboard (`libxkbcommon`),
//! HiDPI outputs, theme & custom cursors (`libwayland-cursor`), `wl_data_device` clipboard,
//! `wl_shm` CPU presentation fallback, and raw `(wl_display, wl_surface)` handles for direct
//! Vulkan (`VK_KHR_wayland_surface`) and OpenGL (`libwayland-egl`) GPU rendering.

#![allow(unsafe_code)]

mod ffi;
mod shm;

use crate::geometry::{PixelDimensions, PixelRect};
use crate::identity::OwnerId;
use crate::scaling::ScaleFactor;
use crate::surface::{CpuSurface, RgbaPixel};
use crate::x11::outputs::{
    X11DesktopSettings, X11Output, X11OutputIcc, X11OutputIccState, X11OutputId,
    X11OutputProfileSource, X11OutputScaleSource, X11OutputSnapshot, X11OutputWatch,
    X11RandrMonitor,
};
use crate::x11::{
    X11Atom, X11AtomName, X11CoordinateObservation, X11CoreGrabObservation, X11CoreGrabStatus,
    X11CoreWindowOperation, X11CoreWindowResult, X11CrossingEvent, X11CursorCapabilities,
    X11CursorLease, X11CursorPolicy, X11DesktopOperation, X11DesktopResult,
    X11Error, X11Event, X11EventKind, X11EventMask, X11FocusDestination, X11FocusRevert,
    X11FocusState, X11GeometryObservation, X11GraphicsContext, X11InputEvent, X11InputKind,
    X11NativeDesktopOperation, X11NativeDesktopResult, X11ObservedFocus, X11ObservedMessage,
    X11PeerWindow, X11PixmapFormat, X11PointerObservation, X11PropertyData, X11PropertyReply,
    X11PropertyState, X11Request, X11RequestSerial, X11ResizeEdge, X11Screen, X11ScreenMetadata,
    X11ServerMessage, X11Setup, X11SyncReport, X11TreeObservation, X11Visual, X11Window,
    X11WindowAttributes, X11WindowControl, X11WindowGeometry, X11WindowMapState, X11WmStateHint,
};
use crate::x11_keyboard::{
    X11CoreKeymap, X11CoreModifierMap, X11KeyboardMappingRequest, X11KeyboardRange,
    X11ModifierMappingRequest,
};
use crate::x11_worker::{
    MAX_X11_WORKER_POLL_MESSAGES, X11MessagePollReport, X11MessagePollStop, X11Operation,
    X11OperationResult, X11WorkerError,
};
use ffi::{
    F_GETFL, F_SETFL, MAP_FAILED, MAP_PRIVATE, O_CLOEXEC, O_NONBLOCK, POLLIN, PROT_READ, PollFd,
    WL_KEYBOARD_KEY_STATE_PRESSED, WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1, WL_OUTPUT_MODE_CURRENT,
    WL_POINTER_AXIS_HORIZONTAL_SCROLL, WL_POINTER_AXIS_VERTICAL_SCROLL,
    WL_POINTER_BUTTON_STATE_PRESSED, WL_SEAT_CAPABILITY_KEYBOARD, WL_SEAT_CAPABILITY_POINTER,
    WaylandClientLib, WaylandCursorLib, WlArgument, WlCursorTheme, WlDisplay, WlMessage, WlProxy,
    XDG_POSITIONER_ANCHOR_TOP_LEFT, XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_X,
    XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_Y, XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_X,
    XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_Y, XDG_POSITIONER_GRAVITY_BOTTOM_RIGHT,
    XDG_POSITIONER_INTERFACE, XDG_POPUP_INTERFACE, XDG_SURFACE_INTERFACE, XDG_TOPLEVEL_INTERFACE,
    XDG_TOPLEVEL_STATE_ACTIVATED, XDG_TOPLEVEL_STATE_FULLSCREEN, XDG_TOPLEVEL_STATE_MAXIMIZED,
    XDG_WM_BASE_INTERFACE, XKB_KEYMAP_FORMAT_TEXT_V1, XKB_STATE_MODS_EFFECTIVE, XkbLib,
    ZXDG_DECORATION_MANAGER_V1_INTERFACE, ZXDG_TOPLEVEL_DECORATION_V1_INTERFACE,
    ZXDG_TOPLEVEL_DECORATION_V1_MODE_SERVER_SIDE, close, fcntl, mmap, munmap, pipe2, poll, read,
    wl_fixed_to_f64, write,
};
use shm::{ShmSlot, ShmSurface};
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{CStr, CString, c_int, c_void};
use std::ptr;
use std::sync::{Arc, Mutex};

const ROOT_WINDOW_ID: u32 = 1;
const VISUAL_RGB24_ID: u32 = 0x21;
const VISUAL_ARGB32_ID: u32 = 0x22;
const FIRST_WINDOW_ID: u32 = 0x0020_0001;
const FIRST_ATOM_ID: u32 = 0x0100;

/// Raw native Wayland display/surface pointer pair for GPU presentation (Vulkan/EGL).
#[derive(Clone, Copy, Debug)]
pub(crate) struct WaylandSurfaceHandles {
    pub display: *mut c_void,
    pub surface: *mut c_void,
}

unsafe impl Send for WaylandSurfaceHandles {}
unsafe impl Sync for WaylandSurfaceHandles {}

#[derive(Default)]
struct WaylandSurfaceRegistryInner {
    handles: HashMap<u32, WaylandSurfaceHandles>,
    gpu_bound: HashSet<u32>,
    server_decorations: bool,
    frame_depth: usize,
}

/// Thread-safe registry mapping synthetic HexTk window IDs to live `(wl_display, wl_surface)`
/// pointers while their Wayland toplevel/popup surface is alive.
#[derive(Clone, Default)]
pub(crate) struct WaylandSurfaceRegistry {
    inner: Arc<Mutex<WaylandSurfaceRegistryInner>>,
}

// Virtual children share a wl_surface. Never attach the partially painted
// parent while a tree of child uploads is in flight, even on buffer release.
pub(crate) struct WaylandFrameBatch(WaylandSurfaceRegistry);

impl Drop for WaylandFrameBatch {
    fn drop(&mut self) {
        if let Ok(mut state) = self.0.inner.lock() {
            state.frame_depth -= 1;
        }
    }
}

impl WaylandSurfaceRegistry {
    pub(crate) fn begin_frame(&self) -> Option<WaylandFrameBatch> {
        self.inner.lock().ok()?.frame_depth += 1;
        Some(WaylandFrameBatch(self.clone()))
    }

    fn in_frame(&self) -> bool {
        self.inner.lock().is_ok_and(|s| s.frame_depth != 0)
    }

    fn insert(&self, id: u32, display: *mut WlDisplay, surface: *mut WlProxy) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.handles.insert(
                id,
                WaylandSurfaceHandles {
                    display: display.cast(),
                    surface: surface.cast(),
                },
            );
            guard.gpu_bound.remove(&id);
        }
    }

    pub fn remove(&self, id: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.handles.remove(&id);
            guard.gpu_bound.remove(&id);
        }
    }

    pub fn get(&self, id: u32) -> Option<WaylandSurfaceHandles> {
        self.inner.lock().ok()?.handles.get(&id).copied()
    }

    pub fn mark_gpu_bound(&self, id: u32) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.gpu_bound.insert(id);
        }
    }

    pub fn is_gpu_bound(&self, id: u32) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.gpu_bound.contains(&id))
            .unwrap_or(false)
    }

    pub fn set_server_decorations(&self, supported: bool) {
        if let Ok(mut guard) = self.inner.lock() {
            guard.server_decorations = supported;
        }
    }

    pub fn supports_server_decorations(&self) -> bool {
        self.inner
            .lock()
            .map(|guard| guard.server_decorations)
            .unwrap_or(false)
    }
}

/// Resolves the next physical surface size `(width, height)` after an `xdg_surface.configure`.
/// Compositor sizes in `xdg_toplevel.configure` / `xdg_popup.configure` are in logical surface
/// coordinates (`0` means "client chooses its own size"), whereas `current` is already in
/// physical backing pixels and must never be scaled a second time.
fn resolve_configured_physical_size(
    current: (u16, u16),
    pending_logical: (i32, i32),
    scale: i32,
) -> (u16, u16) {
    let factor = scale.max(1);
    let w = if pending_logical.0 > 0 {
        (pending_logical.0.saturating_mul(factor)).clamp(1, i32::from(u16::MAX)) as u16
    } else {
        current.0.max(1)
    };
    let h = if pending_logical.1 > 0 {
        (pending_logical.1.saturating_mul(factor)).clamp(1, i32::from(u16::MAX)) as u16
    } else {
        current.1.max(1)
    };
    (w, h)
}

/// Shared Wayland clipboard bridge between the Wayland worker thread and `WaylandClipboardBackend`.
#[derive(Clone, Default)]
pub(crate) struct WaylandClipboardBridge {
    inner: Arc<Mutex<WaylandClipboardShared>>,
}

#[derive(Default)]
struct WaylandClipboardShared {
    /// Current compositor selection offer MIME types (from `wl_data_device.selection`).
    offer_mimes: Vec<String>,
    /// Generation incremented whenever the selection offer changes.
    offer_generation: u64,
    /// Pending read request from UI thread: `(mime, reply_sender)`.
    pending_read: Option<(String, std::sync::mpsc::SyncSender<Option<Vec<u8>>>)>,
    /// Local clipboard data we own (MIME -> raw bytes), served via `wl_data_source.send`.
    local_data: HashMap<String, Vec<u8>>,
    /// True while our `wl_data_source` is the active compositor selection.
    owns_selection: bool,
    /// Pending claim request from UI thread: `(mimes, data)` to advertise on next worker tick.
    pending_claim: Option<HashMap<String, Vec<u8>>>,
    /// Pending release request from UI thread.
    pending_release: bool,
}

impl WaylandClipboardBridge {
    pub fn available_mimes(&self) -> Vec<String> {
        let Ok(s) = self.inner.lock() else {
            return Vec::new();
        };
        if s.owns_selection {
            return s.local_data.keys().cloned().collect();
        }
        s.offer_mimes.clone()
    }

    pub fn owns_selection(&self) -> bool {
        self.inner
            .lock()
            .map(|s| s.owns_selection)
            .unwrap_or(false)
    }

    pub fn set_local_selection(&self, entries: HashMap<String, Vec<u8>>) {
        if let Ok(mut s) = self.inner.lock() {
            s.local_data = entries.clone();
            s.pending_claim = Some(entries);
            s.pending_release = false;
            s.owns_selection = true;
        }
    }

    pub fn release_local_selection(&self) {
        if let Ok(mut s) = self.inner.lock() {
            s.local_data.clear();
            s.owns_selection = false;
            s.pending_claim = None;
            s.pending_release = true;
        }
    }

    pub fn request_read(
        &self,
        mime: String,
    ) -> Result<Vec<u8>, std::sync::mpsc::Receiver<Option<Vec<u8>>>> {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if let Ok(mut s) = self.inner.lock() {
            if s.owns_selection {
                if let Some(bytes) = s.local_data.get(&mime) {
                    return Ok(bytes.clone());
                }
            }
            s.pending_read = Some((mime, tx));
        }
        Err(rx)
    }
}

/// Tests whether a Wayland compositor socket can be reached for the given optional display name
/// (or `$WAYLAND_DISPLAY` when `None`).
pub fn probe_wayland_display(name: Option<&str>) -> bool {
    let Ok(wl) = WaylandClientLib::load() else {
        return false;
    };
    let cname = match name.map(CString::new).transpose() { Ok(value) => value, Err(_) => return false };
    let ptr = unsafe { (wl.display_connect)(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr())) };
    if ptr.is_null() {
        return false;
    }
    unsafe { (wl.display_disconnect)(ptr) };
    true
}

// ---------------------------------------------------------------------------
// Internal Wayland state (owned by a pinned Box on the worker thread)
// ---------------------------------------------------------------------------

struct WlOutputInfo {
    global_name: u32,
    proxy: *mut WlProxy,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    width_mm: i32,
    height_mm: i32,
    refresh_mhz: i32,
    scale: i32,
    subpixel: u8,
    make: Option<String>,
    model: Option<String>,
    name: Option<String>,
}

struct WlSurfaceRole {
    wl_surface: *mut WlProxy,
    xdg_surface: *mut WlProxy,
    xdg_toplevel: *mut WlProxy,
    xdg_popup: *mut WlProxy,
    decoration: *mut WlProxy,
    configured: bool,
    pending_w: i32,
    pending_h: i32,
    activated: bool,
    maximized: bool,
    fullscreen: bool,
    shm: ShmSurface,
    scale: i32,
    title: String,
    app_id: String,
    min_size: (i32, i32),
    max_size: (i32, i32),
}

struct WindowEntry {
    transient_for: Option<u32>,
    _id: u32,
    parent: u32,
    geometry: X11WindowGeometry,
    events: X11EventMask,
    input_only: bool,
    override_redirect: bool,
    alpha: bool,
    mapped: bool,
    cursor: Option<u32>,
    children: Vec<u32>,
    role: Option<WlSurfaceRole>,
}

enum CursorKind {
    Named(String),
    Custom {
        width: u32,
        height: u32,
        hot_x: i32,
        hot_y: i32,
        pixels: Vec<RgbaPixel>,
        slot: Option<ShmSlot>,
    },
}

struct ActiveOffer {
    proxy: *mut WlProxy,
    mimes: Vec<String>,
}

struct WaylandState {
    wl: WaylandClientLib,
    cursor_lib: Option<WaylandCursorLib>,
    xkb_lib: Option<XkbLib>,
    xkb_ctx: *mut c_void,
    xkb_keymap: *mut c_void,
    xkb_state: *mut c_void,
    xkb_mod_indices: [Option<u32>; 8],

    display: *mut WlDisplay,
    registry: *mut WlProxy,
    compositor: *mut WlProxy,
    shm: *mut WlProxy,
    seat: *mut WlProxy,
    pointer: *mut WlProxy,
    keyboard: *mut WlProxy,
    xdg_wm_base: *mut WlProxy,
    decoration_mgr: *mut WlProxy,
    data_device_mgr: *mut WlProxy,
    data_device: *mut WlProxy,
    active_data_source: *mut WlProxy,
    cursor_surface: *mut WlProxy,
    cursor_theme: *mut WlCursorTheme,
    cursor_theme_scale: i32,

    owner: OwnerId,
    next_window_id: u32,
    next_gc_id: u32,
    next_cursor_id: u32,
    next_seq: u64,
    closed: bool,

    outputs: Vec<WlOutputInfo>,
    windows: HashMap<u32, WindowEntry>,
    surface_to_win: HashMap<usize, u32>,
    xdg_surface_to_win: HashMap<usize, u32>,
    xdg_toplevel_to_win: HashMap<usize, u32>,
    xdg_popup_to_win: HashMap<usize, u32>,
    cursors: HashMap<u32, CursorKind>,
    cursor_policy: X11CursorPolicy,
    gcs: HashMap<u32, u32>, // gc_id -> window_id

    atoms_by_name: HashMap<Vec<u8>, u32>,
    atoms_by_id: HashMap<u32, Vec<u8>>,
    next_atom_id: u32,

    // Pointer & keyboard live state
    pointer_surface_win: Option<u32>,
    pointer_hover_win: Option<u32>,
    pointer_x: f64,
    pointer_y: f64,
    pointer_enter_serial: u32,
    // Button -> (surface window, press time, compositor serial). Keyboard
    // events may change last_input_serial before the UI submits a drag.
    pointer_presses: HashMap<u8, (u32, u32, u32)>,
    last_input_serial: u32,
    last_time_ms: u32,
    pointer_drag_target: Option<u32>,
    pointer_buttons_mask: u16,
    keyboard_mods_mask: u16,
    keyboard_focus_win: Option<u32>,
    pointer_grab_win: Option<u32>,
    active_cursor_id: Option<u32>,
    axis_accum_v: f64,
    axis_accum_h: f64,

    // Data offers / clipboard
    offers: HashMap<usize, ActiveOffer>,
    selection_offer: Option<usize>,

    // Outbound X11-format events delivered to GDK's event pump
    pending_events: VecDeque<X11Event>,
    surfaces: WaylandSurfaceRegistry,
    clipboard: WaylandClipboardBridge,
    output_watch: Option<X11OutputWatch>,
}

impl WaylandState {
    fn next_request(&mut self, opcode: u8) -> X11Request {
        self.next_seq = self.next_seq.saturating_add(1);
        X11Request {
            sequence: self.next_seq,
            opcode,
        }
    }

    fn pointer_pixels(&self) -> (i32, i32) {
        let scale = self.pointer_surface_win
            .and_then(|id| self.windows.get(&id))
            .and_then(|entry| entry.role.as_ref())
            .map_or(1, |role| role.scale.max(1));
        ((self.pointer_x * f64::from(scale)).round() as i32,
         (self.pointer_y * f64::from(scale)).round() as i32)
    }

    fn current_modifiers(&self) -> u16 {
        self.keyboard_mods_mask | self.pointer_buttons_mask
    }

    fn push_event(&mut self, kind: X11EventKind) {
        let seq = (self.next_seq & 0xffff) as u16;
        self.pending_events.push_back(X11Event {
            sequence: Some(seq),
            synthetic: false,
            kind,
        });
    }

    fn screen_dimensions(&self) -> (u16, u16, u16, u16) {
        if let Some(out) = self.outputs.first() {
            let w = out.width.clamp(640, i32::from(u16::MAX)) as u16;
            let h = out.height.clamp(480, i32::from(u16::MAX)) as u16;
            let wm = out.width_mm.clamp(100, i32::from(u16::MAX)) as u16;
            let hm = out.height_mm.clamp(100, i32::from(u16::MAX)) as u16;
            (w, h, wm, hm)
        } else {
            (1920, 1080, 508, 286)
        }
    }

    fn primary_scale(&self) -> i32 {
        self.outputs
            .first()
            .map(|o| o.scale.max(1))
            .unwrap_or(1)
    }

    fn intern_atom_bytes(&mut self, bytes: &[u8]) -> u32 {
        if let Some(&id) = self.atoms_by_name.get(bytes) {
            return id;
        }
        let id = self.next_atom_id;
        self.next_atom_id = self.next_atom_id.saturating_add(1);
        self.atoms_by_name.insert(bytes.to_vec(), id);
        self.atoms_by_id.insert(id, bytes.to_vec());
        id
    }

    fn seed_predefined_atoms(&mut self) {
        let predefined: &[(u32, &[u8])] = &[
            (1, b"PRIMARY"),
            (2, b"SECONDARY"),
            (4, b"ATOM"),
            (6, b"CARDINAL"),
            (31, b"STRING"),
            (33, b"WINDOW"),
            (39, b"WM_NAME"),
            (67, b"WM_CLASS"),
            (40, b"WM_NORMAL_HINTS"),
        ];
        for &(id, name) in predefined {
            self.atoms_by_name.insert(name.to_vec(), id);
            self.atoms_by_id.insert(id, name.to_vec());
        }
        for name in [
            b"UTF8_STRING".as_slice(),
            b"WM_PROTOCOLS",
            b"WM_DELETE_WINDOW",
            b"WM_TAKE_FOCUS",
            b"_NET_WM_NAME",
            b"_NET_WM_STATE",
            b"_NET_WM_STATE_FOCUSED",
            b"_NET_WM_STATE_MAXIMIZED_HORZ",
            b"_NET_WM_STATE_MAXIMIZED_VERT",
            b"_NET_WM_STATE_FULLSCREEN",
            b"_NET_WM_WINDOW_TYPE",
            b"_NET_WM_WINDOW_TYPE_NORMAL",
            b"_NET_WM_WINDOW_TYPE_DIALOG",
            b"_NET_WM_WINDOW_TYPE_POPUP_MENU",
            b"_NET_WM_WINDOW_TYPE_TOOLTIP",
            b"_NET_SUPPORTED",
            b"CLIPBOARD",
            b"TARGETS",
        ] {
            self.intern_atom_bytes(name);
        }
    }

    /// Walks up from `win_id` to find its owning toplevel/popup window ID and accumulated `(x, y)`
    /// offset relative to that surface.
    fn surface_ancestor_and_offset(&self, mut win_id: u32) -> Option<(u32, i32, i32)> {
        let mut ox = 0i32;
        let mut oy = 0i32;
        for _ in 0..64 {
            let entry = self.windows.get(&win_id)?;
            if entry.role.is_some() {
                return Some((win_id, ox, oy));
            }
            ox += i32::from(entry.geometry.x);
            oy += i32::from(entry.geometry.y);
            if entry.parent == ROOT_WINDOW_ID || entry.parent == 0 {
                return None;
            }
            win_id = entry.parent;
        }
        None
    }

    /// Resolves `(ancestor_surface_id, offset_x, offset_y, clip_x0, clip_y0, clip_x1, clip_y1)`
    /// in ancestor surface physical pixels, intersecting every ancestor window's bounds so child
    /// windows (e.g. scrolled viewports) are clipped identically to X11.
    fn surface_ancestor_clip_rect(
        &self,
        win_id: u32,
    ) -> Option<(u32, i32, i32, i32, i32, i32, i32)> {
        let mut chain = Vec::new();
        let mut cur = win_id;
        let mut anc_id = None;
        for _ in 0..64 {
            let entry = self.windows.get(&cur)?;
            // Child windows share a single wl_surface. A queued frame can
            // finish after its overlay (or an ancestor) has been hidden.
            // Treat that subtree as fully clipped until it is mapped again.
            if !entry.mapped {
                return Some((cur, 0, 0, 0, 0, 0, 0));
            }
            chain.push((cur, entry.geometry));
            if entry.role.is_some() {
                anc_id = Some(cur);
                break;
            }
            if entry.parent == ROOT_WINDOW_ID || entry.parent == 0 {
                return None;
            }
            cur = entry.parent;
        }
        let anc_id = anc_id?;
        let (_, anc_geom) = *chain.last()?;
        let mut ox = 0i32;
        let mut oy = 0i32;
        let mut cx0 = 0i32;
        let mut cy0 = 0i32;
        let mut cx1 = i32::from(anc_geom.width);
        let mut cy1 = i32::from(anc_geom.height);
        for &(_, geom) in chain.iter().rev().skip(1) {
            ox += i32::from(geom.x);
            oy += i32::from(geom.y);
            cx0 = cx0.max(ox);
            cy0 = cy0.max(oy);
            cx1 = cx1.min(ox + i32::from(geom.width));
            cy1 = cy1.min(oy + i32::from(geom.height));
        }
        Some((anc_id, ox, oy, cx0, cy0, cx1, cy1))
    }

    // Wayland grabs the surface, but HexTk also has virtual child windows.
    // Keep the pressed child as the recipient even outside its allocation.
    fn pointer_target(&self, surface: u32, x: i32, y: i32) -> (u32, i32, i32) {
        if let Some(id) = self.pointer_drag_target {
            if let Some((ancestor, dx, dy)) = self.surface_ancestor_and_offset(id) {
                if ancestor == surface {
                    return (id, x - dx, y - dy);
                }
            }
        }
        self.hit_test(surface, x, y)
    }

    /// Hit-tests the mapped window tree rooted at `surface_win` at surface-local physical coords
    /// `(px, py)` and returns `(deepest_window_id, local_x, local_y)`.
    fn hit_test(&self, surface_win: u32, px: i32, py: i32) -> (u32, i32, i32) {
        let mut cur = surface_win;
        let mut lx = px;
        let mut ly = py;
        for _ in 0..64 {
            let Some(entry) = self.windows.get(&cur) else {
                break;
            };
            // Topmost child is last in `children` (X11 stacking order).
            let mut next = None;
            for &cid in entry.children.iter().rev() {
                if let Some(child) = self.windows.get(&cid) {
                    if !child.mapped {
                        continue;
                    }
                    let cx = i32::from(child.geometry.x);
                    let cy = i32::from(child.geometry.y);
                    let cw = i32::from(child.geometry.width);
                    let ch = i32::from(child.geometry.height);
                    if lx >= cx && ly >= cy && lx < cx + cw && ly < cy + ch {
                        next = Some((cid, lx - cx, ly - cy));
                        break;
                    }
                }
            }
            match next {
                Some((cid, nx, ny)) => {
                    cur = cid;
                    lx = nx;
                    ly = ny;
                }
                None => break,
            }
        }
        (cur, lx, ly)
    }

    /// Finds the effective installed cursor by walking up from `win_id` to its toplevel.
    fn effective_cursor_for(&self, mut win_id: u32) -> Option<u32> {
        for _ in 0..64 {
            let entry = self.windows.get(&win_id)?;
            if entry.cursor.is_some() {
                return entry.cursor;
            }
            if entry.parent == ROOT_WINDOW_ID || entry.parent == 0 {
                return None;
            }
            win_id = entry.parent;
        }
        None
    }

    fn apply_wayland_cursor(&mut self, cursor_id: Option<u32>) {
        if self.pointer.is_null() || self.compositor.is_null() || self.shm.is_null() {
            return;
        }
        if self.active_cursor_id == cursor_id && cursor_id.is_some() {
            return;
        }
        self.active_cursor_id = cursor_id;

        if self.cursor_surface.is_null() {
            let mut args = [WlArgument::new_id()];
            self.cursor_surface = unsafe {
                self.wl.create(
                    self.compositor,
                    0,
                    self.wl.wl_surface_interface,
                    &mut args,
                )
            };
            if self.cursor_surface.is_null() {
                return;
            }
        }

        let scale = self
            .pointer_surface_win
            .and_then(|id| self.windows.get(&id))
            .and_then(|w| w.role.as_ref())
            .map(|r| r.scale.max(1))
            .unwrap_or_else(|| self.primary_scale());

        let scale = if unsafe { (self.wl.proxy_get_version)(self.cursor_surface) } >= 3 {
            scale
        } else {
            1
        };

        // The toolkit already rasterized RGBA cursors at output resolution.
        // Wayland requires a multiple of the buffer scale on both axes.
        if let Some(CursorKind::Custom { width, height, hot_x, hot_y, pixels, slot }) =
            cursor_id.and_then(|id| self.cursors.get_mut(&id))
        {
            let w = width.next_multiple_of(scale as u32);
            let h = height.next_multiple_of(scale as u32);
            if slot.as_ref().is_some_and(|s| (s.width, s.height) != (w, h)) {
                if let Some(mut old) = slot.take() {
                    old.destroy(&self.wl);
                }
            }
            if slot.is_none() {
                let Ok(mut image) = ShmSlot::create(&self.wl, self.shm, w, h, true) else {
                    return;
                };
                if (w, h) == (*width, *height) {
                    image.write_rgba(pixels, true);
                } else {
                    let mut padded = vec![RgbaPixel::TRANSPARENT; (w * h) as usize];
                    for (row, dest) in pixels.chunks(*width as usize).zip(padded.chunks_mut(w as usize)) {
                        dest[..row.len()].copy_from_slice(row);
                    }
                    image.write_rgba(&padded, true);
                }
                *slot = Some(image);
            }
            if let Some(image) = slot {
                let buffer = image.buffer;
                let hotspot = [*hot_x, *hot_y];
                self.present_cursor(buffer, scale, hotspot);
            }
            return;
        }

        // Named cursor via libwayland-cursor.
        let cursor_name = cursor_id
            .and_then(|cid| self.cursors.get(&cid))
            .and_then(|kind| match kind {
                CursorKind::Named(name) => Some(name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| "left_ptr".to_owned());

        let Some(clib) = self.cursor_lib.as_ref() else {
            return;
        };
        if self.cursor_theme.is_null() || self.cursor_theme_scale != scale {
            if !self.cursor_theme.is_null() {
                unsafe { (clib.theme_destroy)(self.cursor_theme) };
            }
            let (logical, _) = crate::gdk_desktop::wayland_cursor_size(
                std::env::var_os("XCURSOR_SIZE").as_deref(),
            );
            let size = logical * scale;
            self.cursor_theme = unsafe { (clib.theme_load)(ptr::null(), size, self.shm) };
            self.cursor_theme_scale = scale;
        }
        if self.cursor_theme.is_null() {
            return;
        }

        let candidates: Vec<&str> = match cursor_name.as_str() {
            "col-resize" | "ew-resize" | "sb_h_double_arrow" => {
                vec!["col-resize", "ew-resize", "sb_h_double_arrow", "left_ptr"]
            }
            "row-resize" | "ns-resize" | "sb_v_double_arrow" => {
                vec!["row-resize", "ns-resize", "sb_v_double_arrow", "left_ptr"]
            }
            "text" | "xterm" => vec!["text", "xterm", "left_ptr"],
            "pointer" | "hand2" => vec!["pointer", "hand2", "left_ptr"],
            other => vec![other, "left_ptr"],
        };
        for cand in candidates {
            let Ok(cname) = CString::new(cand) else {
                continue;
            };
            let cursor = unsafe { (clib.theme_get_cursor)(self.cursor_theme, cname.as_ptr()) };
            if cursor.is_null() {
                continue;
            }
            unsafe {
                if (*cursor).image_count == 0 || (*cursor).images.is_null() {
                    continue;
                }
                let img = *(*cursor).images;
                if img.is_null() {
                    continue;
                }
                let buf = (clib.image_get_buffer)(img);
                if buf.is_null() {
                    continue;
                }
                let hotspot = [(*img).hotspot_x as i32, (*img).hotspot_y as i32];
                // Some themes return only a nearest-size image.
                let divisible = (*img).width % scale as u32 == 0 && (*img).height % scale as u32 == 0;
                self.present_cursor(buf.cast(), if divisible { scale } else { 1 }, hotspot);
                return;
            }
        }
    }

    // Buffer coordinates are physical. The hotspot and damage use surface units.
    fn present_cursor(&self, buffer: *mut WlProxy, scale: i32, [x, y]: [i32; 2]) {
        unsafe {
            if (self.wl.proxy_get_version)(self.cursor_surface) >= 3 {
                self.wl.call(self.cursor_surface, 8, &mut [WlArgument::int(scale)]);
            }
            self.wl.call(self.cursor_surface, 1, &mut [
                WlArgument::obj(buffer.cast()), WlArgument::int(0), WlArgument::int(0),
            ]);
            self.wl.call(self.cursor_surface, 2, &mut [
                WlArgument::int(0), WlArgument::int(0), WlArgument::int(i32::MAX), WlArgument::int(i32::MAX),
            ]);
            self.wl.call(self.cursor_surface, 6, &mut []);
            self.wl.call(self.pointer, 0, &mut [
                WlArgument::uint(self.pointer_enter_serial), WlArgument::obj(self.cursor_surface.cast()),
                WlArgument::int(x / scale), WlArgument::int(y / scale),
            ]);
        }
    }

    fn update_pointer_hover(&mut self, surface_win: u32, sx: f64, sy: f64) {
        let scale = self
            .windows
            .get(&surface_win)
            .and_then(|w| w.role.as_ref())
            .map(|r| r.scale.max(1))
            .unwrap_or(1);
        let px = (sx * f64::from(scale)).round() as i32;
        let py = (sy * f64::from(scale)).round() as i32;
        let (target_win, lx, ly) = self.hit_test(surface_win, px, py);
        let mods = self.current_modifiers();
        let time_ms = self.last_time_ms;

        if self.pointer_hover_win != Some(target_win) {
            if let Some(prev) = self.pointer_hover_win {
                self.push_event(X11EventKind::Crossing(X11CrossingEvent {
                    entered: false,
                    detail: 0,
                    time_ms,
                    root: ROOT_WINDOW_ID,
                    window: prev,
                    child: 0,
                    root_x: px as i16,
                    root_y: py as i16,
                    x: lx as i16,
                    y: ly as i16,
                    state: mods,
                    mode: 0,
                    focus: self.keyboard_focus_win == Some(surface_win),
                    same_screen: true,
                }));
            }
            self.pointer_hover_win = Some(target_win);
            self.push_event(X11EventKind::Crossing(X11CrossingEvent {
                entered: true,
                detail: 0,
                time_ms,
                root: ROOT_WINDOW_ID,
                window: target_win,
                child: 0,
                root_x: px as i16,
                root_y: py as i16,
                x: lx as i16,
                y: ly as i16,
                state: mods,
                mode: 0,
                focus: self.keyboard_focus_win == Some(surface_win),
                same_screen: true,
            }));
            let cursor = self.effective_cursor_for(target_win);
            self.apply_wayland_cursor(cursor);
        }
    }

    fn create_surface_role(
        &mut self,
        win_id: u32,
        is_popup: bool,
        geom: X11WindowGeometry,
        self_ptr: *mut WaylandState,
    ) -> Result<(), X11Error> {
        if self.compositor.is_null() || self.xdg_wm_base.is_null() {
            return Err(X11Error::Unsupported(
                "Wayland compositor lacks wl_compositor or xdg_wm_base",
            ));
        }
        let scale = self.primary_scale();
        let wl_surface = unsafe {
            let mut args = [WlArgument::new_id()];
            self.wl
                .create(self.compositor, 0, self.wl.wl_surface_interface, &mut args)
        };
        if wl_surface.is_null() {
            return Err(X11Error::Unsupported("wl_compositor.create_surface failed"));
        }
        unsafe {
            (self.wl.proxy_add_dispatcher)(
                wl_surface,
                wl_surface_dispatcher,
                self_ptr.cast(),
                ptr::null_mut(),
            );
        }
        let xdg_surface = unsafe {
            let mut args = [WlArgument::new_id(), WlArgument::obj(wl_surface.cast())];
            self.wl
                .create(self.xdg_wm_base, 2, &XDG_SURFACE_INTERFACE, &mut args)
        };
        if xdg_surface.is_null() {
            unsafe { self.wl.call_destroy(wl_surface, 0) };
            return Err(X11Error::Unsupported("xdg_wm_base.get_xdg_surface failed"));
        }
        unsafe {
            (self.wl.proxy_add_dispatcher)(
                xdg_surface,
                xdg_surface_dispatcher,
                self_ptr.cast(),
                ptr::null_mut(),
            );
        }

        let mut xdg_toplevel = ptr::null_mut();
        let mut xdg_popup = ptr::null_mut();
        let mut decoration = ptr::null_mut();

        if is_popup {
            // Find an active parent xdg_surface (focused window, pointer window, or any toplevel).
            let parent_xdg = self.windows.get(&win_id).and_then(|entry| entry.transient_for)
                .or(self.keyboard_focus_win)
                .or(self.pointer_surface_win)
                .and_then(|pid| self.windows.get(&pid))
                .and_then(|w| w.role.as_ref())
                .map(|r| r.xdg_surface)
                .filter(|p| !p.is_null())
                .or_else(|| {
                    self.windows
                        .values()
                        .find_map(|w| w.role.as_ref().filter(|r| !r.xdg_toplevel.is_null()).map(|r| r.xdg_surface))
                });
            if let Some(parent_xdg) = parent_xdg {
                let pos = unsafe {
                    let mut args = [WlArgument::new_id()];
                    self.wl
                        .create(self.xdg_wm_base, 1, &XDG_POSITIONER_INTERFACE, &mut args)
                };
                if !pos.is_null() {
                    let logical_w = (i32::from(geom.width) / scale.max(1)).max(1);
                    let logical_h = (i32::from(geom.height) / scale.max(1)).max(1);
                    let logical_x = i32::from(geom.x) / scale.max(1);
                    let logical_y = i32::from(geom.y) / scale.max(1);
                    unsafe {
                        // set_size (opcode 1)
                        let mut sz = [WlArgument::int(logical_w), WlArgument::int(logical_h)];
                        self.wl.call(pos, 1, &mut sz);
                        // set_anchor_rect (opcode 2)
                        let mut ar = [
                            WlArgument::int(logical_x),
                            WlArgument::int(logical_y),
                            WlArgument::int(1),
                            WlArgument::int(1),
                        ];
                        self.wl.call(pos, 2, &mut ar);
                        // set_anchor (opcode 3)
                        let mut an = [WlArgument::uint(XDG_POSITIONER_ANCHOR_TOP_LEFT)];
                        self.wl.call(pos, 3, &mut an);
                        // set_gravity (opcode 4)
                        let mut gr = [WlArgument::uint(XDG_POSITIONER_GRAVITY_BOTTOM_RIGHT)];
                        self.wl.call(pos, 4, &mut gr);
                        // set_constraint_adjustment (opcode 5)
                        let mut ca = [WlArgument::uint(
                            XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_X
                                | XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_SLIDE_Y
                                | XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_X
                                | XDG_POSITIONER_CONSTRAINT_ADJUSTMENT_FLIP_Y,
                        )];
                        self.wl.call(pos, 5, &mut ca);

                        let mut pop_args = [
                            WlArgument::new_id(),
                            WlArgument::obj(parent_xdg.cast()),
                            WlArgument::obj(pos.cast()),
                        ];
                        xdg_popup = self
                            .wl
                            .create(xdg_surface, 2, &XDG_POPUP_INTERFACE, &mut pop_args);
                        self.wl.call_destroy(pos, 0);
                    }
                    if !xdg_popup.is_null() {
                        unsafe {
                            (self.wl.proxy_add_dispatcher)(
                                xdg_popup,
                                xdg_popup_dispatcher,
                                self_ptr.cast(),
                                ptr::null_mut(),
                            );
                        }
                    }
                }
            }
        }

        if xdg_popup.is_null() {
            // Create standard xdg_toplevel.
            xdg_toplevel = unsafe {
                let mut args = [WlArgument::new_id()];
                self.wl
                    .create(xdg_surface, 1, &XDG_TOPLEVEL_INTERFACE, &mut args)
            };
            if xdg_toplevel.is_null() {
                unsafe {
                    self.wl.call_destroy(xdg_surface, 0);
                    self.wl.call_destroy(wl_surface, 0);
                }
                return Err(X11Error::Unsupported("xdg_surface.get_toplevel failed"));
            }
            unsafe {
                (self.wl.proxy_add_dispatcher)(
                    xdg_toplevel,
                    xdg_toplevel_dispatcher,
                    self_ptr.cast(),
                    ptr::null_mut(),
                );
            }
            if !self.decoration_mgr.is_null() {
                decoration = unsafe {
                    let mut args = [
                        WlArgument::new_id(),
                        WlArgument::obj(xdg_toplevel.cast()),
                    ];
                    self.wl.create(
                        self.decoration_mgr,
                        1,
                        &ZXDG_TOPLEVEL_DECORATION_V1_INTERFACE,
                        &mut args,
                    )
                };
                if !decoration.is_null() {
                    unsafe {
                        let mut mode = [WlArgument::uint(
                            ZXDG_TOPLEVEL_DECORATION_V1_MODE_SERVER_SIDE,
                        )];
                        self.wl.call(decoration, 1, &mut mode);
                    }
                }
            }
        }

        self.surface_to_win.insert(wl_surface as usize, win_id);
        self.xdg_surface_to_win.insert(xdg_surface as usize, win_id);
        if !xdg_toplevel.is_null() {
            self.xdg_toplevel_to_win
                .insert(xdg_toplevel as usize, win_id);
        }
        if !xdg_popup.is_null() {
            self.xdg_popup_to_win.insert(xdg_popup as usize, win_id);
        }
        self.surfaces.insert(win_id, self.display, wl_surface);

        if let Some(entry) = self.windows.get_mut(&win_id) {
            entry.role = Some(WlSurfaceRole {
                wl_surface,
                xdg_surface,
                xdg_toplevel,
                xdg_popup,
                decoration,
                configured: false,
                pending_w: 0,
                pending_h: 0,
                activated: false,
                maximized: false,
                fullscreen: false,
                shm: ShmSurface::default(),
                scale,
                title: String::new(),
                app_id: String::new(),
                min_size: (0, 0),
                max_size: (0, 0),
            });
        }
        // Apply buffer scale upfront so both GPU (Vulkan/EGL) and wl_shm buffers present at 1:1
        // logical size on HiDPI outputs instead of rendering 2x/3x oversized.
        self.apply_surface_scale_and_geometry(win_id, false);
        Ok(())
    }

    // xdg activation and wl_keyboard enter/leave can describe the same
    // transition. Deliver each change once and ignore late leaves.
    fn update_keyboard_focus(&mut self, window: u32, focused: bool) {
        if (self.keyboard_focus_win == Some(window)) == focused {
            return;
        }
        if let Some(previous) = self.keyboard_focus_win.take() {
            self.push_event(X11EventKind::Focus {
                window: previous, focused: false, detail: 3, mode: 0,
            });
        }
        if focused {
            self.keyboard_focus_win = Some(window);
            self.push_event(X11EventKind::Focus {
                window, focused: true, detail: 3, mode: 0,
            });
        }
    }

    fn apply_surface_scale_and_geometry(&self, win_id: u32, set_window_geometry: bool) {
        let Some(entry) = self.windows.get(&win_id) else {
            return;
        };
        let Some(role) = entry.role.as_ref() else {
            return;
        };
        let scale = role.scale.max(1);
        unsafe {
            if !role.wl_surface.is_null() && (self.wl.proxy_get_version)(role.wl_surface) >= 3 {
                let mut scale_args = [WlArgument::int(scale)];
                self.wl.call(role.wl_surface, 8, &mut scale_args);
            }
            if set_window_geometry && !role.xdg_surface.is_null() {
                let logical_w = (i32::from(entry.geometry.width) / scale).max(1);
                let logical_h = (i32::from(entry.geometry.height) / scale).max(1);
                let mut geom_args = [
                    WlArgument::int(0),
                    WlArgument::int(0),
                    WlArgument::int(logical_w),
                    WlArgument::int(logical_h),
                ];
                self.wl.call(role.xdg_surface, 3, &mut geom_args);
            }
        }
    }

    fn synthesize_property_reply(
        &mut self,
        win_id: u32,
        prop_name: &[u8],
    ) -> Option<X11PropertyReply> {
        let owner = self.owner;
        let atom_type = X11Atom::from_parts(owner, 4); // ATOM
        match prop_name {
            b"WM_TRANSIENT_FOR" | b"_NET_ACTIVE_WINDOW" => {
                let id = if prop_name == b"WM_TRANSIENT_FOR" {
                    self.windows.get(&win_id)?.transient_for?
                } else {
                    self.keyboard_focus_win?
                };
                Some(X11PropertyReply {
                    property_type: Some(X11Atom::from_parts(owner, 33)),
                    format: 32,
                    data: Some(X11PropertyData::from_words(vec![id]).ok()?),
                    bytes_after: 0,
                    deleted: false,
                    request: self.next_request(20),
                })
            }
            b"_NET_WM_STATE" => {
                let (maximized, fullscreen, activated) = self
                    .windows
                    .get(&win_id)
                    .and_then(|e| e.role.as_ref())
                    .map(|r| (r.maximized, r.fullscreen, r.activated))?;
                let mut words = Vec::new();
                if maximized {
                    words.push(self.intern_atom_bytes(b"_NET_WM_STATE_MAXIMIZED_HORZ"));
                    words.push(self.intern_atom_bytes(b"_NET_WM_STATE_MAXIMIZED_VERT"));
                }
                if fullscreen {
                    words.push(self.intern_atom_bytes(b"_NET_WM_STATE_FULLSCREEN"));
                }
                if activated {
                    words.push(self.intern_atom_bytes(b"_NET_WM_STATE_FOCUSED"));
                }
                let data = X11PropertyData::from_words(words).ok()?;
                Some(X11PropertyReply {
                    property_type: Some(atom_type),
                    format: 32,
                    data: Some(data),
                    bytes_after: 0,
                    deleted: false,
                    request: self.next_request(20),
                })
            }
            b"_NET_SUPPORTED" if win_id == ROOT_WINDOW_ID => {
                let words = vec![
                    self.intern_atom_bytes(b"_NET_ACTIVE_WINDOW"),
                    self.intern_atom_bytes(b"_NET_WM_STATE"),
                    self.intern_atom_bytes(b"_NET_WM_STATE_MAXIMIZED_HORZ"),
                    self.intern_atom_bytes(b"_NET_WM_STATE_MAXIMIZED_VERT"),
                    self.intern_atom_bytes(b"_NET_WM_STATE_FULLSCREEN"),
                    self.intern_atom_bytes(b"_NET_WM_STATE_FOCUSED"),
                ];
                let data = X11PropertyData::from_words(words).ok()?;
                Some(X11PropertyReply {
                    property_type: Some(atom_type),
                    format: 32,
                    data: Some(data),
                    bytes_after: 0,
                    deleted: false,
                    request: self.next_request(20),
                })
            }
            _ => None,
        }
    }

    fn destroy_surface_role(&mut self, win_id: u32) {
        self.surfaces.remove(win_id);
        if let Some(entry) = self.windows.get_mut(&win_id) {
            if let Some(mut role) = entry.role.take() {
                role.shm.destroy_slots(&self.wl);
                self.surface_to_win.remove(&(role.wl_surface as usize));
                self.xdg_surface_to_win.remove(&(role.xdg_surface as usize));
                if !role.xdg_toplevel.is_null() {
                    self.xdg_toplevel_to_win
                        .remove(&(role.xdg_toplevel as usize));
                }
                if !role.xdg_popup.is_null() {
                    self.xdg_popup_to_win.remove(&(role.xdg_popup as usize));
                }
                unsafe {
                    if !role.decoration.is_null() {
                        self.wl.call_destroy(role.decoration, 0);
                    }
                    if !role.xdg_popup.is_null() {
                        self.wl.call_destroy(role.xdg_popup, 0);
                    }
                    if !role.xdg_toplevel.is_null() {
                        self.wl.call_destroy(role.xdg_toplevel, 0);
                    }
                    if !role.xdg_surface.is_null() {
                        self.wl.call_destroy(role.xdg_surface, 0);
                    }
                    if !role.wl_surface.is_null() {
                        self.wl.call_destroy(role.wl_surface, 0);
                    }
                }
            }
        }
        if self.pointer_surface_win == Some(win_id) {
            self.pointer_surface_win = None;
            self.pointer_hover_win = None;
        }
        if self.keyboard_focus_win == Some(win_id) {
            self.keyboard_focus_win = None;
        }
        if self.pointer_grab_win == Some(win_id) {
            self.pointer_grab_win = None;
        }
    }

    fn process_clipboard_bridge(&mut self, self_ptr: *mut WaylandState) {
        // 1. Check pending selection claim or release from UI thread.
        let (pending_claim, pending_release, pending_read) = {
            let Ok(mut s) = self.clipboard.inner.lock() else {
                return;
            };
            (
                s.pending_claim.take(),
                std::mem::replace(&mut s.pending_release, false),
                s.pending_read.take(),
            )
        };

        if pending_release && !self.data_device.is_null() {
            unsafe {
                let mut args = [
                    WlArgument::obj(ptr::null_mut()),
                    WlArgument::uint(self.last_input_serial),
                ];
                self.wl.call(self.data_device, 1, &mut args);
                if !self.active_data_source.is_null() {
                    self.wl.call_destroy(self.active_data_source, 1);
                    self.active_data_source = ptr::null_mut();
                }
            }
        }

        if let Some(entries) = pending_claim {
            if !self.data_device_mgr.is_null() && !self.data_device.is_null() {
                unsafe {
                    if !self.active_data_source.is_null() {
                        self.wl.call_destroy(self.active_data_source, 1);
                        self.active_data_source = ptr::null_mut();
                    }
                    let mut args = [WlArgument::new_id()];
                    let src = self.wl.create(
                        self.data_device_mgr,
                        0,
                        self.wl.wl_data_source_interface,
                        &mut args,
                    );
                    if !src.is_null() {
                        (self.wl.proxy_add_dispatcher)(
                            src,
                            wl_data_source_dispatcher,
                            self_ptr.cast(),
                            ptr::null_mut(),
                        );
                        for mime in entries.keys() {
                            if let Ok(cmime) = CString::new(mime.as_str()) {
                                let mut offer_args = [WlArgument::str_ptr(cmime.as_ptr())];
                                self.wl.call(src, 0, &mut offer_args);
                            }
                        }
                        let mut sel_args = [
                            WlArgument::obj(src.cast()),
                            WlArgument::uint(self.last_input_serial),
                        ];
                        self.wl.call(self.data_device, 1, &mut sel_args);
                        self.active_data_source = src;
                        (self.wl.display_flush)(self.display);
                    }
                }
            }
        }

        // 2. Process pending clipboard read request via pipe + wl_data_offer.receive.
        if let Some((mime, reply_tx)) = pending_read {
            let data = self.read_selection_offer(&mime);
            let _ = reply_tx.send(data);
        }
    }

    fn read_selection_offer(&mut self, mime: &str) -> Option<Vec<u8>> {
        let offer_key = self.selection_offer?;
        let offer = self.offers.get(&offer_key)?;
        let cmime = CString::new(mime).ok()?;
        let mut fds = [0 as c_int; 2];
        if unsafe { pipe2(fds.as_mut_ptr(), O_CLOEXEC) } != 0 {
            return None;
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        unsafe {
            // wl_data_offer.receive (opcode 1: mime, fd)
            let mut args = [WlArgument::str_ptr(cmime.as_ptr()), WlArgument::fd(write_fd)];
            self.wl.call(offer.proxy, 1, &mut args);
            (self.wl.display_flush)(self.display);
            close(write_fd);
            // Non-blocking bounded read with poll so a stalled peer can never hang the worker.
            let flags = fcntl(read_fd, F_GETFL, 0);
            if flags >= 0 {
                fcntl(read_fd, F_SETFL, flags | O_NONBLOCK);
            }
        }
        let mut out = Vec::new();
        let mut buf = [0u8; 8192];
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
        const MAX_CLIPBOARD_BYTES: usize = 32 * 1024 * 1024;
        loop {
            let rem = deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis() as c_int;
            if rem <= 0 {
                break;
            }
            let mut pfd = PollFd {
                fd: read_fd,
                events: POLLIN,
                revents: 0,
            };
            let pr = unsafe { poll(&mut pfd, 1, rem.min(200)) };
            if pr <= 0 {
                break;
            }
            let n = unsafe { read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            let take = (n as usize).min(MAX_CLIPBOARD_BYTES.saturating_sub(out.len()));
            out.extend_from_slice(&buf[..take]);
            if out.len() >= MAX_CLIPBOARD_BYTES {
                break;
            }
        }
        unsafe { close(read_fd) };
        Some(out)
    }

    fn build_x11_setup(&self) -> X11Setup {
        let (width, height, width_mm, height_mm) = self.screen_dimensions();
        let visual_24 = X11Visual {
            id: VISUAL_RGB24_ID,
            class: 4, // TrueColor
            depth: 24,
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        };
        let visual_32 = X11Visual {
            id: VISUAL_ARGB32_ID,
            class: 4, // TrueColor
            depth: 32,
            bits_per_rgb: 8,
            colormap_entries: 256,
            red_mask: 0x00ff_0000,
            green_mask: 0x0000_ff00,
            blue_mask: 0x0000_00ff,
        };
        X11Setup {
            release: 1,
            resource_id_base: FIRST_WINDOW_ID,
            resource_id_mask: 0x001f_ffff,
            maximum_request_words: u16::MAX,
            vendor: b"HexTk Wayland".to_vec(),
            image_little_endian: true,
            bitmap_least_significant_first: true,
            bitmap_scanline_unit: 32,
            bitmap_scanline_pad: 32,
            minimum_keycode: 8,
            maximum_keycode: 255,
            formats: vec![
                X11PixmapFormat {
                    depth: 24,
                    bits_per_pixel: 32,
                    scanline_pad: 32,
                },
                X11PixmapFormat {
                    depth: 32,
                    bits_per_pixel: 32,
                    scanline_pad: 32,
                },
            ],
            screens: vec![X11Screen {
                root: ROOT_WINDOW_ID,
                default_colormap: 1,
                white_pixel: 0x00ff_ffff,
                black_pixel: 0,
                width,
                height,
                visual: visual_24,
            }],
            screen_metadata: vec![X11ScreenMetadata {
                width_mm,
                height_mm,
                visuals: vec![visual_24, visual_32],
            }],
        }
    }

    fn empty_icc() -> X11OutputIcc {
        X11OutputIcc {
            source: X11OutputProfileSource::SingleOutputRoot,
            atom: None,
            property_type: 0,
            format: 0,
            bytes_after: 0,
            bytes: Arc::from([]),
            state: X11OutputIccState::Absent,
        }
    }

    fn build_desktop_settings(&self) -> X11DesktopSettings {
        X11DesktopSettings {
            selection: None,
            property: None,
            manager: None,
            final_manager: None,
            serial: None,
            window_scale: ScaleFactor::new(self.primary_scale().max(1) as u32, 1).ok(),
            stable_owner: true,
            bytes: Arc::from([]),
            error: None,
            requests: Vec::new(),
            entries: Vec::new(),
        }
    }

    fn build_output_snapshot(&self) -> X11OutputSnapshot {
        let root = X11PeerWindow::from_parts(self.owner, ROOT_WINDOW_ID);
        let (sw, sh, smw, smh) = self.screen_dimensions();
        let mut outputs = Vec::new();
        let mut monitors = Vec::new();
        if self.outputs.is_empty() {
            let bounds = PixelRect::new(0, 0, u32::from(sw), u32::from(sh))
                .expect("positive fallback output bounds");
            let id = X11OutputId::from_parts(self.owner, ROOT_WINDOW_ID, 1);
            outputs.push(X11Output {
                id,
                name: "wayland-0".to_owned(),
                crtc: 1,
                primary: true,
                bounds,
                millimeters: (u32::from(smw), u32::from(smh)),
                refresh_rate_millihz: 60_000,
                subpixel: 0,
                manufacturer: None,
                model: Some("Wayland Display".to_owned()),
                rotation: 1,
                current_transform: [65_536, 0, 0, 0, 65_536, 0, 0, 0, 65_536],
                scale: ScaleFactor::default(),
                scale_source: X11OutputScaleSource::DefaultPolicy,
                desktop_default: None,
                icc: Self::empty_icc(),
            });
            monitors.push(X11RandrMonitor {
                name: "wayland-0".to_owned(),
                primary: true,
                automatic: true,
                bounds,
                millimeters: (u32::from(smw), u32::from(smh)),
                outputs: vec![1],
            });
        } else {
            for (idx, out) in self.outputs.iter().enumerate() {
                let w = out.width.max(1) as u32;
                let h = out.height.max(1) as u32;
                let bounds = PixelRect::new(i64::from(out.x), i64::from(out.y), w, h)
                    .unwrap_or_else(|_| PixelRect::new(0, 0, 1920, 1080).unwrap());
                let scale = ScaleFactor::new(out.scale.max(1) as u32, 1).unwrap_or_default();
                let id = X11OutputId::from_parts(self.owner, ROOT_WINDOW_ID, out.global_name);
                let name = out
                    .name
                    .clone()
                    .unwrap_or_else(|| format!("wayland-{}", idx));
                let mm = (out.width_mm.max(0) as u32, out.height_mm.max(0) as u32);
                outputs.push(X11Output {
                    id,
                    name: name.clone(),
                    crtc: out.global_name,
                    primary: idx == 0,
                    bounds,
                    millimeters: mm,
                    refresh_rate_millihz: out.refresh_mhz.max(0),
                    subpixel: out.subpixel,
                    manufacturer: out.make.clone(),
                    model: out.model.clone(),
                    rotation: 1,
                    current_transform: [65_536, 0, 0, 0, 65_536, 0, 0, 0, 65_536],
                    scale,
                    scale_source: if out.scale > 1 {
                        X11OutputScaleSource::DesktopDefault
                    } else {
                        X11OutputScaleSource::DefaultPolicy
                    },
                    desktop_default: None,
                    icc: Self::empty_icc(),
                });
                monitors.push(X11RandrMonitor {
                    name,
                    primary: idx == 0,
                    automatic: true,
                    bounds,
                    millimeters: mm,
                    outputs: vec![out.global_name],
                });
            }
        }
        X11OutputSnapshot {
            root,
            version: (1, 5),
            first_event: 0,
            timestamp: self.last_time_ms,
            config_timestamp: self.last_time_ms,
            stable_topology: true,
            screen_millimeters: Some((smw, smh)),
            desktop: Some(self.build_desktop_settings()),
            outputs,
            monitors: Some(monitors),
        }
    }

    fn build_core_keymap(&self, req: X11KeyboardMappingRequest) -> X11CoreKeymap {
        let first = req.first_keycode();
        let count = req.keycode_count() as usize;
        let columns: u8 = 4;
        let mut symbols = vec![0u32; count * usize::from(columns)];
        if let (Some(xkb), true) = (self.xkb_lib.as_ref(), !self.xkb_keymap.is_null()) {
            for offset in 0..count {
                let kc = u32::from(first) + offset as u32;
                for level in 0..usize::from(columns) {
                    let mut syms: *const u32 = ptr::null();
                    let n = unsafe {
                        (xkb.keymap_key_get_syms_by_level)(
                            self.xkb_keymap,
                            kc,
                            0,
                            level as u32,
                            &mut syms,
                        )
                    };
                    if n > 0 && !syms.is_null() {
                        symbols[offset * usize::from(columns) + level] = unsafe { *syms };
                    }
                }
            }
        } else {
            // Minimal US-QWERTY evdev+8 fallback if compositor hasn't sent an XKB keymap yet.
            for offset in 0..count {
                let kc = first + offset as u8;
                let (lo, hi) = fallback_evdev_keysym(kc);
                symbols[offset * usize::from(columns)] = lo;
                symbols[offset * usize::from(columns) + 1] = hi;
            }
        }
        X11CoreKeymap::from_parts(req, columns, symbols)
    }

    fn build_modifier_map(&self, req: X11ModifierMappingRequest) -> X11CoreModifierMap {
        // Standard Linux evdev+8 modifier keycodes for the 8 core X11 modifier slots:
        // Shift, Lock, Control, Mod1 (Alt), Mod2 (NumLock), Mod3, Mod4 (Super), Mod5 (AltGr)
        let per_modifier: u8 = 2;
        let keycodes = vec![
            50, 62, // Shift_L, Shift_R
            66, 0,  // Caps_Lock
            37, 105, // Control_L, Control_R
            64, 0,  // Alt_L
            77, 0,  // Num_Lock
            0, 0,   // Mod3
            133, 134, // Super_L, Super_R
            108, 0, // ISO_Level3_Shift
        ];
        X11CoreModifierMap::from_parts(req.range(), per_modifier, keycodes)
    }
}

// ---------------------------------------------------------------------------
// Wayland C dispatchers (all safely borrow pinned `&mut WaylandState`)
// ---------------------------------------------------------------------------

unsafe extern "C" fn wl_registry_dispatcher(
    _impl: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    let state = unsafe { &mut *(_impl.cast::<WaylandState>() as *mut WaylandState) };
    let registry = target.cast::<WlProxy>();
    if opcode == 0 {
        // global(name: u32, interface: string, version: u32)
        let name = unsafe { (*args.add(0)).u };
        let iface_ptr = unsafe { (*args.add(1)).s };
        let version = unsafe { (*args.add(2)).u };
        if iface_ptr.is_null() {
            return 0;
        }
        let iface_name = unsafe { CStr::from_ptr(iface_ptr) }.to_string_lossy();
        match iface_name.as_ref() {
            "wl_compositor" if state.compositor.is_null() => {
                state.compositor = unsafe {
                    state.wl.bind(
                        registry,
                        name,
                        state.wl.wl_compositor_interface,
                        version.min(5),
                    )
                };
            }
            "wl_shm" if state.shm.is_null() => {
                state.shm = unsafe {
                    state
                        .wl
                        .bind(registry, name, state.wl.wl_shm_interface, version.min(1))
                };
            }
            "wl_seat" if state.seat.is_null() => {
                state.seat = unsafe {
                    state
                        .wl
                        .bind(registry, name, state.wl.wl_seat_interface, version.min(7))
                };
                if !state.seat.is_null() {
                    unsafe {
                        (state.wl.proxy_add_dispatcher)(
                            state.seat,
                            wl_seat_dispatcher,
                            (state as *mut WaylandState).cast(),
                            ptr::null_mut(),
                        );
                    }
                }
            }
            "xdg_wm_base" if state.xdg_wm_base.is_null() => {
                state.xdg_wm_base = unsafe {
                    state
                        .wl
                        .bind(registry, name, &XDG_WM_BASE_INTERFACE, version.min(5))
                };
                if !state.xdg_wm_base.is_null() {
                    unsafe {
                        (state.wl.proxy_add_dispatcher)(
                            state.xdg_wm_base,
                            xdg_wm_base_ping_dispatcher,
                            (state as *mut WaylandState).cast(),
                            ptr::null_mut(),
                        );
                    }
                }
            }
            "zxdg_decoration_manager_v1" if state.decoration_mgr.is_null() => {
                state.decoration_mgr = unsafe {
                    state.wl.bind(
                        registry,
                        name,
                        &ZXDG_DECORATION_MANAGER_V1_INTERFACE,
                        version.min(1),
                    )
                };
            }
            "wl_data_device_manager" if state.data_device_mgr.is_null() => {
                state.data_device_mgr = unsafe {
                    state.wl.bind(
                        registry,
                        name,
                        state.wl.wl_data_device_manager_interface,
                        version.min(3),
                    )
                };
            }
            "wl_output" => {
                let proxy = unsafe {
                    state
                        .wl
                        .bind(registry, name, state.wl.wl_output_interface, version.min(4))
                };
                if !proxy.is_null() {
                    state.outputs.push(WlOutputInfo {
                        global_name: name,
                        proxy,
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        width_mm: 508,
                        height_mm: 286,
                        refresh_mhz: 60_000,
                        scale: 1,
                        subpixel: 0,
                        make: None,
                        model: None,
                        name: None,
                    });
                    unsafe {
                        (state.wl.proxy_add_dispatcher)(
                            proxy,
                            wl_output_dispatcher,
                            (state as *mut WaylandState).cast(),
                            ptr::null_mut(),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    0
}

unsafe extern "C" fn xdg_wm_base_ping_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if opcode == 0 && !implementation.is_null() {
        let state = unsafe { &mut *(implementation as *mut WaylandState) };
        let serial = unsafe { (*args.add(0)).u };
        let mut pong_args = [WlArgument::uint(serial)];
        unsafe { state.wl.call(target.cast(), 3, &mut pong_args) };
    }
    0
}

unsafe extern "C" fn wl_output_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let Some(out) = state.outputs.iter_mut().find(|o| o.proxy == target.cast()) else {
        return 0;
    };
    match opcode {
        0 => {
            // geometry(x, y, phys_w, phys_h, subpixel, make, model, transform)
            out.x = unsafe { (*args.add(0)).i };
            out.y = unsafe { (*args.add(1)).i };
            out.width_mm = unsafe { (*args.add(2)).i };
            out.height_mm = unsafe { (*args.add(3)).i };
            out.subpixel = (unsafe { (*args.add(4)).i }).clamp(0, 255) as u8;
            let make = unsafe { (*args.add(5)).s };
            let model = unsafe { (*args.add(6)).s };
            if !make.is_null() {
                out.make = Some(unsafe { CStr::from_ptr(make) }.to_string_lossy().into_owned());
            }
            if !model.is_null() {
                out.model = Some(unsafe { CStr::from_ptr(model) }.to_string_lossy().into_owned());
            }
        }
        1 => {
            // mode(flags, width, height, refresh)
            let flags = unsafe { (*args.add(0)).u };
            if (flags & WL_OUTPUT_MODE_CURRENT) != 0 || out.width <= 0 {
                out.width = unsafe { (*args.add(1)).i };
                out.height = unsafe { (*args.add(2)).i };
                out.refresh_mhz = unsafe { (*args.add(3)).i };
            }
        }
        3 => {
            // scale(factor)
            out.scale = unsafe { (*args.add(0)).i }.max(1);
        }
        4 => {
            // name(string)
            let n = unsafe { (*args.add(0)).s };
            if !n.is_null() {
                out.name = Some(unsafe { CStr::from_ptr(n) }.to_string_lossy().into_owned());
            }
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn wl_surface_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let Some(&win_id) = state.surface_to_win.get(&(target as usize)) else {
        return 0;
    };
    if opcode == 2 {
        // preferred_buffer_scale(factor)
        let factor = unsafe { (*args.add(0)).i }.max(1);
        let mut changed = false;
        let mut configured = false;
        if let Some(entry) = state.windows.get_mut(&win_id) {
            if let Some(role) = entry.role.as_mut() {
                if role.scale != factor {
                    role.scale = factor;
                    changed = true;
                    configured = role.configured;
                }
            }
        }
        if changed {
            state.apply_surface_scale_and_geometry(win_id, configured);
            if state.pointer_surface_win == Some(win_id) {
                let cursor = state.active_cursor_id.take();
                state.apply_wayland_cursor(cursor);
            }
        }
    }
    0
}

unsafe extern "C" fn xdg_surface_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if opcode != 0 || implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let serial = unsafe { (*args.add(0)).u };
    // Always acknowledge configure promptly (required by xdg-shell protocol!).
    unsafe {
        let mut ack = [WlArgument::uint(serial)];
        state.wl.call(target.cast(), 4, &mut ack);
    }
    let Some(&win_id) = state.xdg_surface_to_win.get(&(target as usize)) else {
        return 0;
    };
    let (geom, override_redirect, expose_dims) = {
        let Some(entry) = state.windows.get_mut(&win_id) else {
            return 0;
        };
        let Some(role) = entry.role.as_mut() else {
            return 0;
        };
        let scale = role.scale.max(1);
        let pending = (role.pending_w, role.pending_h);
        role.pending_w = 0;
        role.pending_h = 0;
        let previous = (entry.geometry.width, entry.geometry.height);
        let (nw, nh) = resolve_configured_physical_size(
            (entry.geometry.width, entry.geometry.height),
            pending,
            scale,
        );
        entry.geometry.width = nw;
        entry.geometry.height = nh;
        let first = !role.configured;
        role.configured = true;
        (
            entry.geometry,
            entry.override_redirect,
            (first || previous != (nw, nh)).then_some((nw, nh)),
        )
    };
    // A focus-only xdg configure has already been acknowledged. Sending
    // a synthetic resize here invalidates the live backing surface on Alt-Tab.
    if expose_dims.is_none() && !override_redirect {
        return 0;
    }
    state.apply_surface_scale_and_geometry(win_id, true);
    state.push_event(X11EventKind::Configure {
        event_window: win_id,
        window: win_id,
        above_sibling: 0,
        geometry: geom,
        border_width: 0,
        override_redirect,
    });
    if let Some((w, h)) = expose_dims {
        state.push_event(X11EventKind::Expose {
            window: win_id,
            x: 0,
            y: 0,
            width: w,
            height: h,
            remaining: 0,
        });
    }
    0
}

unsafe extern "C" fn xdg_toplevel_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let Some(&win_id) = state.xdg_toplevel_to_win.get(&(target as usize)) else {
        return 0;
    };
    match opcode {
        0 => {
            // configure(width, height, states_array)
            let w = unsafe { (*args.add(0)).i };
            let h = unsafe { (*args.add(1)).i };
            let arr = unsafe { (*args.add(2)).a };
            let mut activated = false;
            let mut maximized = false;
            let mut fullscreen = false;
            if !arr.is_null() && !unsafe { (*arr).data }.is_null() {
                let count = unsafe { (*arr).size } / std::mem::size_of::<u32>();
                let slice = unsafe { std::slice::from_raw_parts((*arr).data.cast::<u32>(), count) };
                for &st in slice {
                    match st {
                        XDG_TOPLEVEL_STATE_ACTIVATED => activated = true,
                        XDG_TOPLEVEL_STATE_MAXIMIZED => maximized = true,
                        XDG_TOPLEVEL_STATE_FULLSCREEN => fullscreen = true,
                        _ => {}
                    }
                }
            }
            let mut focus_changed = None;
            let mut wm_state_changed = false;
            if let Some(entry) = state.windows.get_mut(&win_id) {
                if let Some(role) = entry.role.as_mut() {
                    role.pending_w = w;
                    role.pending_h = h;
                    if role.activated != activated {
                        role.activated = activated;
                        focus_changed = Some(activated);
                        wm_state_changed = true;
                    }
                    if role.maximized != maximized {
                        role.maximized = maximized;
                        wm_state_changed = true;
                    }
                    if role.fullscreen != fullscreen {
                        role.fullscreen = fullscreen;
                        wm_state_changed = true;
                    }
                }
            }
            if wm_state_changed {
                let atom = state.intern_atom_bytes(b"_NET_WM_STATE");
                let time_ms = state.last_time_ms;
                state.push_event(X11EventKind::PropertyChanged {
                    window: win_id,
                    atom,
                    time_ms,
                    state: X11PropertyState::NewValue,
                });
            }
            if let Some(focused) = focus_changed {
                state.update_keyboard_focus(win_id, focused);
            }
        }
        1 => {
            // close()
            let owner = state.owner;
            let time_ms = state.last_time_ms;
            state.push_event(X11EventKind::CloseRequested {
                window: X11Window::from_parts(owner, win_id),
                time_ms,
            });
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn xdg_popup_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let Some(&win_id) = state.xdg_popup_to_win.get(&(target as usize)) else {
        return 0;
    };
    match opcode {
        0 => {
            // configure(x, y, width, height)
            let x = unsafe { (*args.add(0)).i };
            let y = unsafe { (*args.add(1)).i };
            let w = unsafe { (*args.add(2)).i };
            let h = unsafe { (*args.add(3)).i };
            if let Some(entry) = state.windows.get_mut(&win_id) {
                if let Some(role) = entry.role.as_mut() {
                    let scale = role.scale.max(1);
                    entry.geometry.x = (x * scale).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                    entry.geometry.y = (y * scale).clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
                    role.pending_w = w;
                    role.pending_h = h;
                }
            }
        }
        1 => {
            // popup_done() -> compositor dismissed the popup (outside click / Escape).
            if let Some(entry) = state.windows.get_mut(&win_id) {
                entry.mapped = false;
            }
            if state.pointer_grab_win == Some(win_id) {
                state.pointer_grab_win = None;
            }
            state.push_event(X11EventKind::Unmap {
                event_window: win_id,
                window: win_id,
                from_configure: false,
            });
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn wl_seat_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if opcode != 0 || implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let caps = unsafe { (*args.add(0)).u };
    if (caps & WL_SEAT_CAPABILITY_POINTER) != 0 && state.pointer.is_null() {
        let mut p_args = [WlArgument::new_id()];
        state.pointer = unsafe {
            state
                .wl
                .create(target.cast(), 0, state.wl.wl_pointer_interface, &mut p_args)
        };
        if !state.pointer.is_null() {
            unsafe {
                (state.wl.proxy_add_dispatcher)(
                    state.pointer,
                    wl_pointer_dispatcher,
                    implementation,
                    ptr::null_mut(),
                );
            }
        }
    }
    if (caps & WL_SEAT_CAPABILITY_KEYBOARD) != 0 && state.keyboard.is_null() {
        let mut k_args = [WlArgument::new_id()];
        state.keyboard = unsafe {
            state.wl.create(
                target.cast(),
                1,
                state.wl.wl_keyboard_interface,
                &mut k_args,
            )
        };
        if !state.keyboard.is_null() {
            unsafe {
                (state.wl.proxy_add_dispatcher)(
                    state.keyboard,
                    wl_keyboard_dispatcher,
                    implementation,
                    ptr::null_mut(),
                );
            }
        }
    }
    0
}

unsafe extern "C" fn wl_pointer_dispatcher(
    implementation: *const c_void,
    _target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    match opcode {
        0 => {
            // enter(serial, surface, sx, sy)
            let serial = unsafe { (*args.add(0)).u };
            let surface = unsafe { (*args.add(1)).o };
            let sx = wl_fixed_to_f64(unsafe { (*args.add(2)).f });
            let sy = wl_fixed_to_f64(unsafe { (*args.add(3)).f });
            state.pointer_enter_serial = serial;
            state.last_input_serial = serial;
            state.pointer_x = sx;
            state.pointer_y = sy;
            if let Some(&win_id) = state.surface_to_win.get(&(surface as usize)) {
                state.pointer_surface_win = Some(win_id);
                state.active_cursor_id = None;
                state.update_pointer_hover(win_id, sx, sy);
            }
        }
        1 => {
            // leave(serial, surface)
            let serial = unsafe { (*args.add(0)).u };
            state.last_input_serial = serial;
            let (px, py) = state.pointer_pixels();
            let (px, py) = (px as i16, py as i16);
            let mods = state.current_modifiers();
            let time_ms = state.last_time_ms;
            if let Some(prev) = state.pointer_hover_win.take() {
                state.push_event(X11EventKind::Crossing(X11CrossingEvent {
                    entered: false,
                    detail: 0,
                    time_ms,
                    root: ROOT_WINDOW_ID,
                    window: prev,
                    child: 0,
                    root_x: px,
                    root_y: py,
                    x: px,
                    y: py,
                    state: mods,
                    mode: 0,
                    focus: false,
                    same_screen: true,
                }));
            }
            state.pointer_surface_win = None;
            state.pointer_presses.clear();
            state.pointer_drag_target = None;
            state.pointer_buttons_mask = 0;
        }
        2 => {
            // motion(time, sx, sy)
            let time_ms = unsafe { (*args.add(0)).u };
            let sx = wl_fixed_to_f64(unsafe { (*args.add(1)).f });
            let sy = wl_fixed_to_f64(unsafe { (*args.add(2)).f });
            state.last_time_ms = time_ms;
            state.pointer_x = sx;
            state.pointer_y = sy;
            if let Some(surface_win) = state.pointer_surface_win {
                if state.pointer_drag_target.is_none() {
                    state.update_pointer_hover(surface_win, sx, sy);
                }
                let scale = state
                    .windows
                    .get(&surface_win)
                    .and_then(|w| w.role.as_ref())
                    .map(|r| r.scale.max(1))
                    .unwrap_or(1);
                let px = (sx * f64::from(scale)).round() as i32;
                let py = (sy * f64::from(scale)).round() as i32;
                let (target_win, lx, ly) = state.pointer_target(surface_win, px, py);
                let mods = state.current_modifiers();
                state.push_event(X11EventKind::Input(X11InputEvent {
                    kind: X11InputKind::Motion,
                    detail: 0,
                    time_ms,
                    root: ROOT_WINDOW_ID,
                    window: target_win,
                    child: 0,
                    root_x: px as i16,
                    root_y: py as i16,
                    x: lx as i16,
                    y: ly as i16,
                    state: mods,
                    same_screen: true,
                }));
            }
        }
        3 => {
            // button(serial, time, button, state)
            let serial = unsafe { (*args.add(0)).u };
            let time_ms = unsafe { (*args.add(1)).u };
            let linux_btn = unsafe { (*args.add(2)).u };
            let pressed = unsafe { (*args.add(3)).u } == WL_POINTER_BUTTON_STATE_PRESSED;
            state.last_input_serial = serial;
            state.last_time_ms = time_ms;
            let x_btn: u8 = match linux_btn {
                0x110 => 1, // BTN_LEFT
                0x112 => 2, // BTN_MIDDLE
                0x111 => 3, // BTN_RIGHT
                0x113 => 8, // BTN_SIDE
                0x114 => 9, // BTN_EXTRA
                _ => return 0,
            };
            let mods_before = state.current_modifiers();
            let bit: u16 = match x_btn {
                1 => 1 << 8,
                2 => 1 << 9,
                3 => 1 << 10,
                _ => 0,
            };
            if pressed {
                state.pointer_buttons_mask |= bit;
                if let Some(id) = state.pointer_surface_win {
                    state.pointer_presses.insert(x_btn, (id, time_ms, serial));
                }
            } else {
                state.pointer_buttons_mask &= !bit;
                state.pointer_presses.remove(&x_btn);
            }
            if let Some(surface_win) = state.pointer_surface_win {
                let scale = state
                    .windows
                    .get(&surface_win)
                    .and_then(|w| w.role.as_ref())
                    .map(|r| r.scale.max(1))
                    .unwrap_or(1);
                let px = (state.pointer_x * f64::from(scale)).round() as i32;
                let py = (state.pointer_y * f64::from(scale)).round() as i32;
                let (target_win, lx, ly) = state.pointer_target(surface_win, px, py);
                state.pointer_drag_target = (state.pointer_buttons_mask != 0).then_some(target_win);
                state.push_event(X11EventKind::Input(X11InputEvent {
                    kind: if pressed {
                        X11InputKind::ButtonPress
                    } else {
                        X11InputKind::ButtonRelease
                    },
                    detail: x_btn,
                    time_ms,
                    root: ROOT_WINDOW_ID,
                    window: target_win,
                    child: 0,
                    root_x: px as i16,
                    root_y: py as i16,
                    x: lx as i16,
                    y: ly as i16,
                    state: mods_before,
                    same_screen: true,
                }));
                if !pressed && state.pointer_buttons_mask == 0 {
                    state.update_pointer_hover(surface_win, state.pointer_x, state.pointer_y);
                }
            }
        }
        4 => {
            // axis(time, axis, value) -> emit X11 scroll button 4/5/6/7 clicks cleanly.
            let time_ms = unsafe { (*args.add(0)).u };
            let axis = unsafe { (*args.add(1)).u };
            let value = wl_fixed_to_f64(unsafe { (*args.add(2)).f });
            state.last_time_ms = time_ms;
            let (btn, steps) = match axis {
                WL_POINTER_AXIS_VERTICAL_SCROLL => {
                    state.axis_accum_v += value;
                    let step = 10.0;
                    let n = (state.axis_accum_v / step).trunc() as i32;
                    if n != 0 {
                        state.axis_accum_v -= f64::from(n) * step;
                        (if n < 0 { 4u8 } else { 5u8 }, n.unsigned_abs().min(8))
                    } else {
                        (0, 0)
                    }
                }
                WL_POINTER_AXIS_HORIZONTAL_SCROLL => {
                    state.axis_accum_h += value;
                    let step = 10.0;
                    let n = (state.axis_accum_h / step).trunc() as i32;
                    if n != 0 {
                        state.axis_accum_h -= f64::from(n) * step;
                        (if n < 0 { 6u8 } else { 7u8 }, n.unsigned_abs().min(8))
                    } else {
                        (0, 0)
                    }
                }
                _ => (0, 0),
            };
            if btn != 0 && steps > 0 {
                if let Some(surface_win) = state.pointer_surface_win {
                    let scale = state
                        .windows
                        .get(&surface_win)
                        .and_then(|w| w.role.as_ref())
                        .map(|r| r.scale.max(1))
                        .unwrap_or(1);
                    let px = (state.pointer_x * f64::from(scale)).round() as i32;
                    let py = (state.pointer_y * f64::from(scale)).round() as i32;
                    let (target_win, lx, ly) = state.hit_test(surface_win, px, py);
                    let mods = state.current_modifiers();
                    for _ in 0..steps {
                        for kind in [X11InputKind::ButtonPress, X11InputKind::ButtonRelease] {
                            state.push_event(X11EventKind::Input(X11InputEvent {
                                kind,
                                detail: btn,
                                time_ms,
                                root: ROOT_WINDOW_ID,
                                window: target_win,
                                child: 0,
                                root_x: px as i16,
                                root_y: py as i16,
                                x: lx as i16,
                                y: ly as i16,
                                state: mods,
                                same_screen: true,
                            }));
                        }
                    }
                }
            }
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn wl_keyboard_dispatcher(
    implementation: *const c_void,
    _target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    match opcode {
        0 => {
            // keymap(format, fd, size)
            let format = unsafe { (*args.add(0)).u };
            let fd = unsafe { (*args.add(1)).h };
            let size = unsafe { (*args.add(2)).u } as usize;
            if format == WL_KEYBOARD_KEYMAP_FORMAT_XKB_V1 && size > 0 && fd >= 0 {
                let mapped = unsafe { mmap(ptr::null_mut(), size, PROT_READ, MAP_PRIVATE, fd, 0) };
                if !mapped.is_null() && mapped != MAP_FAILED {
                    if let (Some(xkb), true) = (state.xkb_lib.as_ref(), !state.xkb_ctx.is_null()) {
                        let km = unsafe {
                            (xkb.keymap_new_from_string)(
                                state.xkb_ctx,
                                mapped.cast(),
                                XKB_KEYMAP_FORMAT_TEXT_V1,
                                0,
                            )
                        };
                        if !km.is_null() {
                            if !state.xkb_state.is_null() {
                                unsafe { (xkb.state_unref)(state.xkb_state) };
                            }
                            if !state.xkb_keymap.is_null() {
                                unsafe { (xkb.keymap_unref)(state.xkb_keymap) };
                            }
                            state.xkb_keymap = km;
                            state.xkb_state = unsafe { (xkb.state_new)(km) };
                            let mod_names: [&CStr; 8] = [
                                c"Shift",
                                c"Lock",
                                c"Control",
                                c"Mod1",
                                c"Mod2",
                                c"Mod3",
                                c"Mod4",
                                c"Mod5",
                            ];
                            for (i, name) in mod_names.iter().enumerate() {
                                let idx = unsafe { (xkb.keymap_mod_get_index)(km, name.as_ptr()) };
                                state.xkb_mod_indices[i] = (idx != u32::MAX).then_some(idx);
                            }
                        }
                    }
                    unsafe { munmap(mapped, size) };
                }
            }
            if fd >= 0 {
                unsafe { close(fd) };
            }
        }
        1 => {
            // enter(serial, surface, keys)
            let serial = unsafe { (*args.add(0)).u };
            let surface = unsafe { (*args.add(1)).o };
            state.last_input_serial = serial;
            if let Some(&win_id) = state.surface_to_win.get(&(surface as usize)) {
                state.update_keyboard_focus(win_id, true);
            }
        }
        2 => {
            // leave(serial, surface)
            let serial = unsafe { (*args.add(0)).u };
            let surface = unsafe { (*args.add(1)).o };
            state.last_input_serial = serial;
            if let Some(&win_id) = state.surface_to_win.get(&(surface as usize)) {
                state.update_keyboard_focus(win_id, false);
            }
        }
        3 => {
            // key(serial, time, key, state)
            let serial = unsafe { (*args.add(0)).u };
            let time_ms = unsafe { (*args.add(1)).u };
            let evdev_key = unsafe { (*args.add(2)).u };
            let pressed = unsafe { (*args.add(3)).u } == WL_KEYBOARD_KEY_STATE_PRESSED;
            state.last_input_serial = serial;
            state.last_time_ms = time_ms;
            let x11_keycode = (evdev_key.saturating_add(8)).min(255) as u8;
            if let Some(focus_win) = state.keyboard_focus_win.or(state.pointer_surface_win) {
                let mods = state.current_modifiers();
                state.push_event(X11EventKind::Input(X11InputEvent {
                    kind: if pressed {
                        X11InputKind::KeyPress
                    } else {
                        X11InputKind::KeyRelease
                    },
                    detail: x11_keycode,
                    time_ms,
                    root: ROOT_WINDOW_ID,
                    window: focus_win,
                    child: 0,
                    root_x: state.pointer_x.round() as i16,
                    root_y: state.pointer_y.round() as i16,
                    x: state.pointer_x.round() as i16,
                    y: state.pointer_y.round() as i16,
                    state: mods,
                    same_screen: true,
                }));
            }
        }
        4 => {
            // modifiers(serial, depressed, latched, locked, group)
            let serial = unsafe { (*args.add(0)).u };
            let depressed = unsafe { (*args.add(1)).u };
            let latched = unsafe { (*args.add(2)).u };
            let locked = unsafe { (*args.add(3)).u };
            let group = unsafe { (*args.add(4)).u };
            state.last_input_serial = serial;
            if let (Some(xkb), true) = (state.xkb_lib.as_ref(), !state.xkb_state.is_null()) {
                unsafe {
                    (xkb.state_update_mask)(
                        state.xkb_state,
                        depressed,
                        latched,
                        locked,
                        0,
                        0,
                        group,
                    );
                }
                let mut mask = 0u16;
                for (bit, idx_opt) in state.xkb_mod_indices.iter().enumerate() {
                    if let Some(idx) = *idx_opt {
                        let active = unsafe {
                            (xkb.state_mod_index_is_active)(
                                state.xkb_state,
                                idx,
                                XKB_STATE_MODS_EFFECTIVE,
                            )
                        };
                        if active > 0 {
                            mask |= 1u16 << bit;
                        }
                    }
                }
                state.keyboard_mods_mask = mask;
            } else {
                state.keyboard_mods_mask = ((depressed | latched | locked) & 0xff) as u16;
            }
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn wl_data_device_dispatcher(
    implementation: *const c_void,
    _target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    match opcode {
        0 => {
            // data_offer(new_id)
            let offer = unsafe { (*args.add(0)).o }.cast::<WlProxy>();
            if !offer.is_null() {
                state.offers.insert(
                    offer as usize,
                    ActiveOffer {
                        proxy: offer,
                        mimes: Vec::new(),
                    },
                );
                unsafe {
                    (state.wl.proxy_add_dispatcher)(
                        offer,
                        wl_data_offer_dispatcher,
                        implementation,
                        ptr::null_mut(),
                    );
                }
            }
        }
        5 => {
            // selection(id)
            let offer = unsafe { (*args.add(0)).o }.cast::<WlProxy>();
            if let Some(old_key) = state.selection_offer.take() {
                if old_key != (offer as usize) {
                    if let Some(old) = state.offers.remove(&old_key) {
                        unsafe { state.wl.call_destroy(old.proxy, 2) };
                    }
                }
            }
            if offer.is_null() {
                if let Ok(mut cb) = state.clipboard.inner.lock() {
                    cb.offer_mimes.clear();
                    cb.offer_generation = cb.offer_generation.saturating_add(1);
                }
            } else {
                let key = offer as usize;
                state.selection_offer = Some(key);
                let mimes = state
                    .offers
                    .get(&key)
                    .map(|o| o.mimes.clone())
                    .unwrap_or_default();
                if let Ok(mut cb) = state.clipboard.inner.lock() {
                    cb.offer_mimes = mimes;
                    cb.offer_generation = cb.offer_generation.saturating_add(1);
                }
            }
        }
        _ => {}
    }
    0
}

unsafe extern "C" fn wl_data_offer_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if opcode != 0 || implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    let mime_ptr = unsafe { (*args.add(0)).s };
    if mime_ptr.is_null() {
        return 0;
    }
    let mime = unsafe { CStr::from_ptr(mime_ptr) }
        .to_string_lossy()
        .into_owned();
    let key = target as usize;
    if let Some(offer) = state.offers.get_mut(&key) {
        if !offer.mimes.contains(&mime) {
            offer.mimes.push(mime.clone());
        }
    }
    if state.selection_offer == Some(key) {
        if let Ok(mut cb) = state.clipboard.inner.lock() {
            if !cb.offer_mimes.contains(&mime) {
                cb.offer_mimes.push(mime);
            }
        }
    }
    0
}

unsafe extern "C" fn wl_data_source_dispatcher(
    implementation: *const c_void,
    target: *mut c_void,
    opcode: u32,
    _msg: *const WlMessage,
    args: *mut WlArgument,
) -> c_int {
    if implementation.is_null() {
        return 0;
    }
    let state = unsafe { &mut *(implementation as *mut WaylandState) };
    match opcode {
        1 => {
            // send(mime_type, fd)
            let mime_ptr = unsafe { (*args.add(0)).s };
            let fd = unsafe { (*args.add(1)).h };
            if !mime_ptr.is_null() && fd >= 0 {
                let mime = unsafe { CStr::from_ptr(mime_ptr) }.to_string_lossy();
                let payload = state
                    .clipboard
                    .inner
                    .lock()
                    .ok()
                    .and_then(|cb| cb.local_data.get(mime.as_ref()).cloned());
                if let Some(bytes) = payload {
                    let mut written = 0usize;
                    while written < bytes.len() {
                        let n = unsafe {
                            write(
                                fd,
                                bytes.as_ptr().add(written).cast(),
                                bytes.len() - written,
                            )
                        };
                        if n <= 0 {
                            break;
                        }
                        written += n as usize;
                    }
                }
            }
            if fd >= 0 {
                unsafe { close(fd) };
            }
        }
        2 => {
            // cancelled()
            if state.active_data_source == target.cast() {
                unsafe { state.wl.call_destroy(state.active_data_source, 1) };
                state.active_data_source = ptr::null_mut();
            }
            if let Ok(mut cb) = state.clipboard.inner.lock() {
                cb.owns_selection = false;
            }
        }
        _ => {}
    }
    0
}

// ---------------------------------------------------------------------------
// Owned WaylandConnection (runs on the native worker thread)
// ---------------------------------------------------------------------------

pub(crate) struct WaylandConnection {
    state: Box<WaylandState>,
}

unsafe impl Send for WaylandConnection {}

impl Drop for WaylandConnection {
    fn drop(&mut self) {
        let ids: Vec<u32> = self.state.windows.keys().copied().collect();
        for id in ids {
            self.state.destroy_surface_role(id);
        }
        let s = &mut *self.state;
        for cursor in s.cursors.values_mut() {
            if let CursorKind::Custom { slot, .. } = cursor {
                if let Some(mut sl) = slot.take() {
                    sl.destroy(&s.wl);
                }
            }
        }
        unsafe {
            if !s.cursor_surface.is_null() {
                s.wl.call_destroy(s.cursor_surface, 0);
            }
            if let Some(clib) = s.cursor_lib.as_ref() {
                if !s.cursor_theme.is_null() {
                    (clib.theme_destroy)(s.cursor_theme);
                }
            }
            if let Some(xkb) = s.xkb_lib.as_ref() {
                if !s.xkb_state.is_null() {
                    (xkb.state_unref)(s.xkb_state);
                }
                if !s.xkb_keymap.is_null() {
                    (xkb.keymap_unref)(s.xkb_keymap);
                }
                if !s.xkb_ctx.is_null() {
                    (xkb.context_unref)(s.xkb_ctx);
                }
            }
            if !s.active_data_source.is_null() {
                s.wl.call_destroy(s.active_data_source, 1);
            }
            if !s.data_device.is_null() {
                s.wl.call_destroy(s.data_device, 2);
            }
            if !s.pointer.is_null() {
                s.wl.call_destroy(s.pointer, 1);
            }
            if !s.keyboard.is_null() {
                s.wl.call_destroy(s.keyboard, 0);
            }
            if !s.decoration_mgr.is_null() {
                s.wl.call_destroy(s.decoration_mgr, 0);
            }
            if !s.xdg_wm_base.is_null() {
                s.wl.call_destroy(s.xdg_wm_base, 0);
            }
            if !s.display.is_null() {
                (s.wl.display_disconnect)(s.display);
                s.display = ptr::null_mut();
            }
        }
    }
}

impl WaylandConnection {
    pub fn connect(
        display_name: Option<&str>,
        surfaces: WaylandSurfaceRegistry,
        clipboard: WaylandClipboardBridge,
    ) -> Result<Self, X11Error> {
        let wl = WaylandClientLib::load()
            .map_err(|_| X11Error::Unsupported("libwayland-client.so.0 unavailable"))?;
        let cname = display_name
            .and_then(|s| (!s.is_empty()).then(|| CString::new(s).ok()).flatten());
        let display = unsafe {
            (wl.display_connect)(cname.as_ref().map_or(ptr::null(), |s| s.as_ptr()))
        };
        if display.is_null() {
            return Err(X11Error::Unsupported("wl_display_connect failed"));
        }

        let xkb_lib = XkbLib::load();
        let xkb_ctx = xkb_lib
            .as_ref()
            .map(|lib| unsafe { (lib.context_new)(0) })
            .unwrap_or(ptr::null_mut());

        let mut state = Box::new(WaylandState {
            wl,
            cursor_lib: WaylandCursorLib::load(),
            xkb_lib,
            xkb_ctx,
            xkb_keymap: ptr::null_mut(),
            xkb_state: ptr::null_mut(),
            xkb_mod_indices: [None; 8],
            display,
            registry: ptr::null_mut(),
            compositor: ptr::null_mut(),
            shm: ptr::null_mut(),
            seat: ptr::null_mut(),
            pointer: ptr::null_mut(),
            keyboard: ptr::null_mut(),
            xdg_wm_base: ptr::null_mut(),
            decoration_mgr: ptr::null_mut(),
            data_device_mgr: ptr::null_mut(),
            data_device: ptr::null_mut(),
            active_data_source: ptr::null_mut(),
            cursor_surface: ptr::null_mut(),
            cursor_theme: ptr::null_mut(),
            cursor_theme_scale: 1,
            owner: OwnerId::new(),
            next_window_id: FIRST_WINDOW_ID,
            next_gc_id: 1,
            next_cursor_id: 1,
            next_seq: 1,
            closed: false,
            outputs: Vec::new(),
            windows: HashMap::new(),
            surface_to_win: HashMap::new(),
            xdg_surface_to_win: HashMap::new(),
            xdg_toplevel_to_win: HashMap::new(),
            xdg_popup_to_win: HashMap::new(),
            cursors: HashMap::new(),
            cursor_policy: X11CursorPolicy::default(),
            gcs: HashMap::new(),
            atoms_by_name: HashMap::new(),
            atoms_by_id: HashMap::new(),
            next_atom_id: FIRST_ATOM_ID,
            pointer_surface_win: None,
            pointer_hover_win: None,
            pointer_x: 0.0,
            pointer_y: 0.0,
            pointer_enter_serial: 0,
            pointer_presses: HashMap::new(),
            last_input_serial: 0,
            last_time_ms: 1,
            pointer_drag_target: None,
            pointer_buttons_mask: 0,
            keyboard_mods_mask: 0,
            keyboard_focus_win: None,
            pointer_grab_win: None,
            active_cursor_id: None,
            axis_accum_v: 0.0,
            axis_accum_h: 0.0,
            offers: HashMap::new(),
            selection_offer: None,
            pending_events: VecDeque::new(),
            surfaces,
            clipboard,
            output_watch: None,
        });
        state.seed_predefined_atoms();

        // Install synthetic root window entry.
        state.windows.insert(
            ROOT_WINDOW_ID,
            WindowEntry {
                transient_for: None,
                _id: ROOT_WINDOW_ID,
                parent: 0,
                geometry: X11WindowGeometry {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                events: X11EventMask::from_bits(0).expect("empty event mask"),
                input_only: false,
                override_redirect: false,
                alpha: false,
                mapped: true,
                cursor: None,
                children: Vec::new(),
                role: None,
            },
        );

        let state_ptr: *mut WaylandState = &mut *state;
        unsafe {
            // wl_display.get_registry (opcode 1)
            let mut args = [WlArgument::new_id()];
            state.registry = state.wl.create(
                display.cast(),
                1,
                state.wl.wl_registry_interface,
                &mut args,
            );
            if state.registry.is_null() {
                return Err(X11Error::Unsupported("wl_display.get_registry failed"));
            }
            (state.wl.proxy_add_dispatcher)(
                state.registry,
                wl_registry_dispatcher,
                state_ptr.cast(),
                ptr::null_mut(),
            );
            // Roundtrip 1: discover globals.
            (state.wl.display_roundtrip)(display);

            // Create wl_data_device for native Wayland clipboard if seat + manager exist.
            if !state.data_device_mgr.is_null() && !state.seat.is_null() {
                let mut d_args = [WlArgument::new_id(), WlArgument::obj(state.seat.cast())];
                state.data_device = state.wl.create(
                    state.data_device_mgr,
                    1,
                    state.wl.wl_data_device_interface,
                    &mut d_args,
                );
                if !state.data_device.is_null() {
                    (state.wl.proxy_add_dispatcher)(
                        state.data_device,
                        wl_data_device_dispatcher,
                        state_ptr.cast(),
                        ptr::null_mut(),
                    );
                }
            }

            // Roundtrip 2: receive wl_output geometry/mode/scale & wl_seat capabilities & keymap.
            (state.wl.display_roundtrip)(display);
            // Roundtrip 3: receive wl_keyboard.keymap from seat.
            (state.wl.display_roundtrip)(display);
        }

        let (sw, sh, _, _) = state.screen_dimensions();
        if let Some(root) = state.windows.get_mut(&ROOT_WINDOW_ID) {
            root.geometry.width = sw;
            root.geometry.height = sh;
        }
        state
            .surfaces
            .set_server_decorations(!state.decoration_mgr.is_null());

        if state.compositor.is_null() || state.xdg_wm_base.is_null() {
            return Err(X11Error::Unsupported(
                "Wayland compositor missing wl_compositor or xdg_wm_base",
            ));
        }

        Ok(Self { state })
    }

    pub fn setup(&self) -> X11Setup {
        self.state.build_x11_setup()
    }

    pub fn is_closed(&self) -> bool {
        if self.state.closed || self.state.display.is_null() {
            return true;
        }
        unsafe { (self.state.wl.display_get_error)(self.state.display) != 0 }
    }

    pub fn pump_wayland_nonblocking(&mut self) {
        if self.is_closed() {
            self.state.closed = true;
            return;
        }
        let state_ptr: *mut WaylandState = &mut *self.state;
        self.state.process_clipboard_bridge(state_ptr);
        unsafe {
            let wl = &self.state.wl;
            let disp = self.state.display;
            let _ = (wl.display_flush)(disp);
            while (wl.display_prepare_read)(disp) != 0 {
                if (wl.display_dispatch_pending)(disp) < 0 {
                    self.state.closed = true;
                    return;
                }
            }
            let fd = (wl.display_get_fd)(disp);
            let mut pfd = PollFd {
                fd,
                events: POLLIN,
                revents: 0,
            };
            if poll(&mut pfd, 1, 0) > 0 && (pfd.revents & POLLIN) != 0 {
                if (wl.display_read_events)(disp) < 0 {
                    self.state.closed = true;
                    return;
                }
            } else {
                (wl.display_cancel_read)(disp);
            }
            if (wl.display_dispatch_pending)(disp) < 0 {
                self.state.closed = true;
            }
        }
        if self.state.surfaces.in_frame() {
            return;
        }
        // A release may arrive after the last application repaint.
        let state = &mut *self.state;
        for (&id, entry) in &mut state.windows {
            if let Some(role) = &mut entry.role {
                if entry.mapped && role.configured && !state.surfaces.is_gpu_bound(id) {
                    let _ = role.shm.retry_pending(&state.wl, state.shm, role.wl_surface, role.scale);
                }
            }
        }
    }

    pub fn has_pending_input(&mut self) -> bool {
        self.pump_wayland_nonblocking();
        !self.state.pending_events.is_empty()
    }

    pub fn execute(
        &mut self,
        operation: X11Operation,
    ) -> (Result<X11OperationResult, X11WorkerError>, bool) {
        self.pump_wayland_nonblocking();
        let res = self.run_op(operation);
        unsafe {
            if !self.state.display.is_null() {
                let _ = (self.state.wl.display_flush)(self.state.display);
            }
        }
        let terminal = self.is_closed();
        (
            res.map_err(|e| X11WorkerError::Connection(Arc::new(e))),
            terminal,
        )
    }

    fn alloc_window(
        &mut self,
        parent: u32,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        input_only: bool,
        override_redirect: bool,
        alpha: bool,
    ) -> Result<(X11Window, X11Request), X11Error> {
        let id = self.state.next_window_id;
        self.state.next_window_id = self.state.next_window_id.saturating_add(1);
        let entry = WindowEntry {
            transient_for: None,
            _id: id,
            parent,
            geometry,
            events,
            input_only,
            override_redirect,
            alpha,
            mapped: false,
            cursor: None,
            children: Vec::new(),
            role: None,
        };
        self.state.windows.insert(id, entry);
        if let Some(p) = self.state.windows.get_mut(&parent) {
            p.children.push(id);
        }
        if parent == ROOT_WINDOW_ID && !input_only && !override_redirect {
            let state_ptr: *mut WaylandState = &mut *self.state;
            self.state
                .create_surface_role(id, override_redirect, geometry, state_ptr)?;
        }
        let req = self.state.next_request(1);
        Ok((X11Window::from_parts(self.state.owner, id), req))
    }

    fn run_op(&mut self, op: X11Operation) -> Result<X11OperationResult, X11Error> {
        use X11OperationResult as R;
        let owner = self.state.owner;
        match op {
            X11Operation::ConfigureCursorPolicy(current) => {
                let previous = std::mem::replace(&mut self.state.cursor_policy, current);
                Ok(R::CursorPolicyChanged { previous, current })
            }
            X11Operation::QueryCursorCapabilities => Ok(R::CursorCapabilities(
                X11CursorCapabilities {
                    policy: self.state.cursor_policy,
                    argb: true,
                    animation: false,
                },
            )),
            X11Operation::CreateCursor(image) => {
                let id = self.state.next_cursor_id;
                self.state.next_cursor_id += 1;
                let [w, h] = image.dimensions();
                let [hx, hy] = image.hotspot();
                self.state.cursors.insert(
                    id,
                    CursorKind::Custom {
                        width: u32::from(w),
                        height: u32::from(h),
                        hot_x: i32::from(hx),
                        hot_y: i32::from(hy),
                        pixels: image.pixels().to_vec(),
                        slot: None,
                    },
                );
                Ok(R::CursorCreated(X11CursorLease::from_parts(owner, id)))
            }
            X11Operation::CreateGlyphCursor(glyph) => {
                let id = self.state.next_cursor_id;
                self.state.next_cursor_id += 1;
                self.state
                    .cursors
                    .insert(id, CursorKind::Named(x11_glyph_to_cursor_name(glyph).to_owned()));
                Ok(R::CursorCreated(X11CursorLease::from_parts(owner, id)))
            }
            X11Operation::CreateAnimatedCursor(frames) => {
                let id = self.state.next_cursor_id;
                self.state.next_cursor_id += 1;
                if let Some(first) = frames.first() {
                    let [w, h] = first.image.dimensions();
                    let [hx, hy] = first.image.hotspot();
                    self.state.cursors.insert(
                        id,
                        CursorKind::Custom {
                            width: u32::from(w),
                            height: u32::from(h),
                            hot_x: i32::from(hx),
                            hot_y: i32::from(hy),
                            pixels: first.image.pixels().to_vec(),
                            slot: None,
                        },
                    );
                } else {
                    self.state
                        .cursors
                        .insert(id, CursorKind::Named("left_ptr".to_owned()));
                }
                Ok(R::CursorCreated(X11CursorLease::from_parts(owner, id)))
            }
            X11Operation::RetireCursor(lease) => {
                if let Some(CursorKind::Custom { mut slot, .. }) =
                    self.state.cursors.remove(&lease.id())
                {
                    if let Some(mut s) = slot.take() {
                        s.destroy(&self.state.wl);
                    }
                }
                Ok(R::CursorRetired)
            }
            X11Operation::ReplaceCursor { .. } => Ok(R::CursorReplaced(false)),
            X11Operation::InstallOwnedCursor { window, cursor } => {
                let cid = cursor.map(X11CursorLease::id);
                if let Some(entry) = self.state.windows.get_mut(&window.id()) {
                    entry.cursor = cid;
                }
                if self.state.pointer_hover_win == Some(window.id()) {
                    self.state.apply_wayland_cursor(cid);
                }
                Ok(R::CursorInstalled)
            }
            X11Operation::QueryInputDevices
            | X11Operation::GrabInputDevice { .. }
            | X11Operation::UngrabCurrentInputDevice { .. }
            | X11Operation::QueryInputDetails(_)
            | X11Operation::QueryInputTool { .. }
            | X11Operation::QueryInputPointer { .. }
            | X11Operation::WarpInputPointer { .. }
            | X11Operation::AcquireDragGrab { .. }
            | X11Operation::RetireDragGrab(_)
            | X11Operation::ChangeDragCursor { .. } => Err(X11Error::Unsupported(
                "XInput2/X11 drag-grab not applicable on Wayland",
            )),
            X11Operation::GrabPointerWithCursor { window, .. }
            | X11Operation::GrabPointerWithCursorConfined { window, .. } => {
                self.state.pointer_grab_win = Some(window.id());
                // If this is a Wayland xdg_popup, issue xdg_popup.grab(seat, serial).
                if !self.state.seat.is_null() {
                    if let Some(role) = self
                        .state
                        .windows
                        .get(&window.id())
                        .and_then(|w| w.role.as_ref())
                    {
                        if !role.configured && !role.xdg_popup.is_null() && self.state.last_input_serial != 0 {
                            unsafe {
                                let mut g = [
                                    WlArgument::obj(self.state.seat.cast()),
                                    WlArgument::uint(self.state.last_input_serial),
                                ];
                                self.state.wl.call(role.xdg_popup, 1, &mut g);
                            }
                        }
                    }
                }
                let req = self.state.next_request(26);
                Ok(R::PointerCursorGrab(X11CoreGrabObservation {
                    window,
                    pointer: true,
                    status: X11CoreGrabStatus::Success,
                    request: req,
                }))
            }
            X11Operation::WindowHint { window, operation } => {
                use crate::x11::X11WindowHintOperation::{Replace, Delete};
                if let Some(entry) = self.state.windows.get_mut(&window.id()) {
                    match operation {
                        Replace { name, data, .. } if name.as_bytes() == b"WM_TRANSIENT_FOR" => {
                            entry.transient_for = data.encoded().try_into().ok().map(u32::from_le_bytes);
                        }
                        Delete { name } if name.as_bytes() == b"WM_TRANSIENT_FOR" => {
                            entry.transient_for = None;
                        }
                        _ => {}
                    }
                }
                Ok(R::WindowHintSet)
            }
            X11Operation::Desktop(d_op) => self.run_desktop_op(d_op).map(R::Desktop),
            X11Operation::WindowCore { window, operation } => {
                self.run_window_core(window, operation).map(R::WindowCore)
            }
            X11Operation::Create { geometry, events } => {
                let (window, request) =
                    self.alloc_window(ROOT_WINDOW_ID, geometry, events, false, false, false)?;
                let screen = self.state.build_x11_setup().screens[0];
                Ok(R::Created {
                    window,
                    request,
                    screen,
                })
            }
            X11Operation::CreateOutput {
                parent,
                geometry,
                events,
                override_redirect,
            } => {
                let (window, request) = self.alloc_window(
                    parent.id(),
                    geometry,
                    events,
                    false,
                    override_redirect,
                    false,
                )?;
                let screen = self.state.build_x11_setup().screens[0];
                Ok(R::Created {
                    window,
                    request,
                    screen,
                })
            }
            X11Operation::CreateOutputWithVisual {
                parent,
                geometry,
                events,
                visual,
                override_redirect,
            } => {
                let (window, request) = self.alloc_window(
                    parent.id(),
                    geometry,
                    events,
                    false,
                    override_redirect,
                    visual.depth == 32,
                )?;
                let screen = self.state.build_x11_setup().screens[0];
                Ok(R::Created {
                    window,
                    request,
                    screen,
                })
            }
            X11Operation::CreateChildOutput {
                parent,
                geometry,
                events,
            } => {
                let (window, request) =
                    self.alloc_window(parent.id(), geometry, events, false, false, false)?;
                Ok(R::ChildWindowCreated { window, request })
            }
            X11Operation::CreateChildInput {
                parent,
                geometry,
                events,
            } => {
                let (window, request) =
                    self.alloc_window(parent.id(), geometry, events, true, false, false)?;
                Ok(R::ChildWindowCreated { window, request })
            }
            X11Operation::CreateInput {
                parent,
                geometry,
                events,
                override_redirect,
            } => {
                let (window, request) = self.alloc_window(
                    parent.id(),
                    geometry,
                    events,
                    true,
                    override_redirect,
                    false,
                )?;
                Ok(R::InputWindowCreated { window, request })
            }
            X11Operation::Map(window) => {
                let id = window.id();
                // xdg_positioner captures the geometry at get_popup. Menus
                // acquire their final size and anchor only just before Map.
                if let Some(geometry) = self.state.windows.get(&id)
                    .filter(|e| e.parent == ROOT_WINDOW_ID && e.override_redirect
                        && !e.input_only && e.role.is_none())
                    .map(|e| e.geometry)
                {
                    let state_ptr: *mut WaylandState = &mut *self.state;
                    self.state.create_surface_role(id, true, geometry, state_ptr)?;
                }
                let mut needs_commit = ptr::null_mut();
                let mut override_redirect = false;
                let mut was_configured = false;
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.mapped = true;
                    override_redirect = entry.override_redirect;
                    if let Some(role) = entry.role.as_ref() {
                        needs_commit = role.wl_surface;
                        was_configured = role.configured;
                    }
                }
                if !needs_commit.is_null() {
                    self.state.apply_surface_scale_and_geometry(id, was_configured);
                    unsafe {
                        // Initial empty commit triggers compositor's xdg_surface.configure!
                        self.state.wl.call(needs_commit, 6, &mut []);
                        let _ = (self.state.wl.display_roundtrip)(self.state.display);
                    }
                }
                let (geom, now_configured) = self
                    .state
                    .windows
                    .get(&id)
                    .map(|e| (e.geometry, e.role.as_ref().is_some_and(|r| r.configured)))
                    .unwrap_or((
                        X11WindowGeometry {
                            x: 0,
                            y: 0,
                            width: 1,
                            height: 1,
                        },
                        false,
                    ));
                self.state.push_event(X11EventKind::Map {
                    event_window: id,
                    window: id,
                    override_redirect,
                });
                // If xdg_surface_dispatcher didn't already enqueue the initial Expose, queue one now.
                if !needs_commit.is_null() && (was_configured || !now_configured) {
                    self.state.push_event(X11EventKind::Expose {
                        window: id,
                        x: 0,
                        y: 0,
                        width: geom.width,
                        height: geom.height,
                        remaining: 0,
                    });
                }
                Ok(R::Mapped(self.state.next_request(8)))
            }
            X11Operation::Configure { window, geometry } => {
                let id = window.id();
                let mut sync_surface = false;
                let mut set_geom = false;
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.geometry = geometry;
                    if let Some(role) = entry.role.as_ref() {
                        sync_surface = true;
                        set_geom = role.configured;
                    }
                }
                if sync_surface {
                    self.state.apply_surface_scale_and_geometry(id, set_geom);
                }
                Ok(R::Configured(self.state.next_request(12)))
            }
            X11Operation::Destroy(window) => {
                let id = window.id();
                self.state.destroy_surface_role(id);
                if let Some(entry) = self.state.windows.remove(&id) {
                    if let Some(parent) = self.state.windows.get_mut(&entry.parent) {
                        parent.children.retain(|&c| c != id);
                    }
                }
                Ok(R::Destroyed(self.state.next_request(4)))
            }
            X11Operation::Synchronize => {
                unsafe {
                    let _ = (self.state.wl.display_roundtrip)(self.state.display);
                }
                Ok(R::Synchronized(X11SyncReport {
                    request: self.state.next_request(43),
                    errors: Vec::new(),
                    omitted: 0,
                }))
            }
            X11Operation::RequestSerialSnapshot => Ok(R::RequestSerial(
                X11RequestSerial::from_parts(owner, self.state.next_seq),
            )),
            X11Operation::ReadImage { window, rectangle } => {
                let w = u32::from(rectangle.width).max(1);
                let h = u32::from(rectangle.height).max(1);
                let dims = PixelDimensions::new(w, h)
                    .map_err(|_| X11Error::Invalid("readback dimensions"))?;
                let mut surf = CpuSurface::new(dims, RgbaPixel::BLACK)
                    .map_err(|_| X11Error::Invalid("readback surface"))?;
                if let Some((anc_id, ox, oy)) = self.state.surface_ancestor_and_offset(window.id()) {
                    if let Some(role) = self
                        .state
                        .windows
                        .get(&anc_id)
                        .and_then(|e| e.role.as_ref())
                    {
                        let (bw, bh, pixels) = role.shm.backing_pixels();
                        if bw > 0 && bh > 0 && !pixels.is_empty() {
                            for row in 0..h {
                                let sy = oy + i32::from(rectangle.y) + row as i32;
                                if sy < 0 || sy >= bh as i32 {
                                    continue;
                                }
                                for col in 0..w {
                                    let sx = ox + i32::from(rectangle.x) + col as i32;
                                    if sx < 0 || sx >= bw as i32 {
                                        continue;
                                    }
                                    if let Some(&px) =
                                        pixels.get((sy as usize) * (bw as usize) + sx as usize)
                                    {
                                        let _ = surf.set_pixel(col, row, px);
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(R::ImageReadback(Box::new(Ok(surf))))
            }
            X11Operation::SetInputFocus { destination, .. } => {
                match destination {
                    X11FocusDestination::Owned(w) => {
                        self.state.keyboard_focus_win = Some(w.id());
                    }
                    X11FocusDestination::Peer(w) => {
                        self.state.keyboard_focus_win = Some(w.id());
                    }
                    X11FocusDestination::None | X11FocusDestination::PointerRoot => {
                        self.state.keyboard_focus_win = None;
                    }
                }
                Ok(R::InputFocusSent(self.state.next_request(42)))
            }
            X11Operation::GetInputFocus => {
                let focus = match self.state.keyboard_focus_win {
                    Some(id) => X11ObservedFocus::Window(X11PeerWindow::from_parts(owner, id)),
                    None => X11ObservedFocus::PointerRoot,
                };
                Ok(R::InputFocusObserved(X11FocusState {
                    focus,
                    revert_to: X11FocusRevert::Parent,
                }))
            }
            X11Operation::ReadNextMessage => {
                if let Some(ev) = self.state.pending_events.pop_front() {
                    Ok(R::Message(X11ServerMessage::Event(ev)))
                } else {
                    Err(X11Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "no pending Wayland event",
                    )))
                }
            }
            X11Operation::ReadObservedMessage => {
                if let Some(ev) = self.state.pending_events.pop_front() {
                    Ok(R::ObservedMessage(X11ObservedMessage::unqualified_event(ev)))
                } else {
                    Err(X11Error::Io(std::io::Error::new(
                        std::io::ErrorKind::WouldBlock,
                        "no pending Wayland event",
                    )))
                }
            }
            X11Operation::PollMessages { maximum } => {
                if maximum == 0 || maximum > MAX_X11_WORKER_POLL_MESSAGES {
                    return Err(X11Error::Limit("worker message poll count"));
                }
                let mut messages = Vec::with_capacity(maximum);
                let mut polls = 0;
                for _ in 0..maximum {
                    polls += 1;
                    if let Some(ev) = self.state.pending_events.pop_front() {
                        messages.push(X11ServerMessage::Event(ev));
                    } else {
                        break;
                    }
                }
                let stop = if messages.len() == maximum {
                    X11MessagePollStop::MessageLimit
                } else {
                    X11MessagePollStop::NoCompleteMessage
                };
                Ok(R::MessagesPolled(X11MessagePollReport {
                    maximum,
                    polls,
                    messages,
                    stop,
                    failure: None,
                }))
            }
            X11Operation::PollObservedMessages { maximum } => {
                if maximum == 0 || maximum > MAX_X11_WORKER_POLL_MESSAGES {
                    return Err(X11Error::Limit("worker message poll count"));
                }
                let mut messages = Vec::with_capacity(maximum);
                let mut polls = 0;
                for _ in 0..maximum {
                    polls += 1;
                    if let Some(ev) = self.state.pending_events.pop_front() {
                        messages.push(X11ObservedMessage::unqualified_event(ev));
                    } else {
                        break;
                    }
                }
                let stop = if messages.len() == maximum {
                    X11MessagePollStop::MessageLimit
                } else {
                    X11MessagePollStop::NoCompleteMessage
                };
                Ok(R::ObservedMessagesPolled(X11MessagePollReport {
                    maximum,
                    polls,
                    messages,
                    stop,
                    failure: None,
                }))
            }
            X11Operation::KeyboardMapping => {
                let range = X11KeyboardRange::from_setup(&self.state.build_x11_setup())
                    .map_err(|_| X11Error::Invalid("keyboard range"))?;
                let req = X11KeyboardMappingRequest::all(range)
                    .map_err(|_| X11Error::Invalid("keyboard request"))?;
                Ok(R::KeyboardMapped(self.state.build_core_keymap(req)))
            }
            X11Operation::GetKeyboardMapping(req) => {
                Ok(R::KeyboardMapped(self.state.build_core_keymap(req)))
            }
            X11Operation::ModifierMapping => {
                let range = X11KeyboardRange::from_setup(&self.state.build_x11_setup())
                    .map_err(|_| X11Error::Invalid("modifier range"))?;
                let req = X11ModifierMappingRequest::new(range);
                Ok(R::ModifiersMapped(self.state.build_modifier_map(req)))
            }
            X11Operation::GetModifierMapping(req) => {
                Ok(R::ModifiersMapped(self.state.build_modifier_map(req)))
            }
            X11Operation::QueryGpuProtocol { .. }
            | X11Operation::QueryDri3Modifiers { .. }
            | X11Operation::SelectPresentEvents { .. }
            | X11Operation::DeselectPresentEvents(_)
            | X11Operation::QueryPresentCapabilities(_)
            | X11Operation::NotifyPresentMsc { .. } => Err(X11Error::Unsupported(
                "X11 DRI3/Present extensions not applicable on Wayland",
            )),
            X11Operation::DiscoverOutputs(_) | X11Operation::DiscoverOutputsOnScreen { .. } => {
                Ok(R::OutputsDiscovered(self.state.build_output_snapshot()))
            }
            X11Operation::SetOutputScale { .. } | X11Operation::ClearOutputScale(_) => {
                Ok(R::OutputScaleSet)
            }
            X11Operation::ObserveDesktopSettings { .. } => {
                Ok(R::DesktopSettings(self.state.build_desktop_settings()))
            }
            X11Operation::WatchOutputs => {
                let watch = X11OutputWatch::from_parts(owner, ROOT_WINDOW_ID, 0);
                self.state.output_watch = Some(watch);
                Ok(R::OutputWatchInstalled(watch))
            }
            X11Operation::UnwatchOutputs(_) => {
                self.state.output_watch = None;
                Ok(R::OutputWatchRemoved)
            }
            X11Operation::CurrentOutputWatch => {
                Ok(R::OutputWatchCurrent(self.state.output_watch))
            }
            X11Operation::ObserveOutputEvent { event, .. } => Ok(R::OutputEventObserved {
                event,
                current: false,
            }),
            X11Operation::ReadScreenIccProfile => Ok(R::ScreenIccProfileRead(
                crate::x11::X11ScreenIccState::Absent,
            )),
            X11Operation::SubscribeScreenIccProfile
            | X11Operation::UnsubscribeScreenIccProfile(_)
            | X11Operation::ObserveScreenIccEvent { .. } => {
                Err(X11Error::Unsupported("X11 ICC property watch not used on Wayland"))
            }
            X11Operation::CurrentScreenIccSubscription => {
                Ok(R::ScreenIccSubscriptionCurrent(None))
            }
            X11Operation::InternAtom {
                name,
                only_if_exists,
            } => {
                if only_if_exists {
                    let atom = self
                        .state
                        .atoms_by_name
                        .get(name.as_bytes())
                        .map(|&id| X11Atom::from_parts(owner, id));
                    Ok(R::AtomInterned(atom))
                } else {
                    let id = self.state.intern_atom_bytes(name.as_bytes());
                    Ok(R::AtomInterned(Some(X11Atom::from_parts(owner, id))))
                }
            }
            X11Operation::AtomNameId(id) => {
                let name = self
                    .state
                    .atoms_by_id
                    .get(&id)
                    .and_then(|b| X11AtomName::new(b.clone()).ok())
                    .unwrap_or_else(|| X11AtomName::new(b"UNKNOWN".to_vec()).unwrap());
                Ok(R::AtomName(name))
            }
            X11Operation::ChangeProperty { .. } => Ok(R::PropertyChanged(self.state.next_request(18))),
            X11Operation::SetTitle { window, title } => {
                if let Some(role) = self
                    .state
                    .windows
                    .get_mut(&window.id())
                    .and_then(|e| e.role.as_mut())
                {
                    role.title = title.as_str().to_owned();
                    if !role.xdg_toplevel.is_null() {
                        if let Ok(ctitle) = CString::new(role.title.as_str()) {
                            unsafe {
                                let mut a = [WlArgument::str_ptr(ctitle.as_ptr())];
                                self.state.wl.call(role.xdg_toplevel, 2, &mut a);
                            }
                        }
                    }
                }
                Ok(R::TitleSet)
            }
            X11Operation::SetWindowClass { window, class } => {
                if let Some(role) = self
                    .state
                    .windows
                    .get_mut(&window.id())
                    .and_then(|e| e.role.as_mut())
                {
                    let (inst, cls) = class.components();
                    role.app_id = if !cls.is_empty() {
                        String::from_utf8_lossy(cls).into_owned()
                    } else {
                        String::from_utf8_lossy(inst).into_owned()
                    };
                    if !role.xdg_toplevel.is_null() {
                        if let Ok(capp) = CString::new(role.app_id.as_str()) {
                            unsafe {
                                let mut a = [WlArgument::str_ptr(capp.as_ptr())];
                                self.state.wl.call(role.xdg_toplevel, 3, &mut a);
                            }
                        }
                    }
                }
                Ok(R::WindowClassSet(self.state.next_request(18)))
            }
            X11Operation::RegisterDeleteWindow(_) => {
                Ok(R::DeleteWindowRegistered(self.state.next_request(18)))
            }
            X11Operation::DeleteWindowMessage(window) => {
                self.state.push_event(X11EventKind::CloseRequested {
                    window,
                    time_ms: self.state.last_time_ms,
                });
                Ok(R::DeleteWindowSent(self.state.next_request(25)))
            }
            X11Operation::ConfigureWmInputModel { .. } => Ok(R::WmInputModelSet),
            X11Operation::ConfigureClientDecoration { .. } => {
                Ok(R::ClientDecorationSet(self.state.next_request(18)))
            }
            X11Operation::ConfigureCloseButton { .. } => {
                Ok(R::CloseButtonSet(self.state.next_request(18)))
            }
            X11Operation::ConfigureAcceptFocus { .. } => {
                Ok(R::AcceptFocusSet(self.state.next_request(18)))
            }
            X11Operation::SetNormalSizeHints { window, hints } => {
                if let Some(role) = self
                    .state
                    .windows
                    .get_mut(&window.id())
                    .and_then(|e| e.role.as_mut())
                {
                    let scale = role.scale.max(1);
                    if !role.xdg_toplevel.is_null() {
                        if let Some(min) = hints.minimum() {
                            let mw = (min.width() as i32 / scale).max(0);
                            let mh = (min.height() as i32 / scale).max(0);
                            role.min_size = (mw, mh);
                            unsafe {
                                let mut a = [WlArgument::int(mw), WlArgument::int(mh)];
                                self.state.wl.call(role.xdg_toplevel, 8, &mut a);
                            }
                        }
                        if let Some(max) = hints.maximum() {
                            let mw = (max.width() as i32 / scale).max(0);
                            let mh = (max.height() as i32 / scale).max(0);
                            role.max_size = (mw, mh);
                            unsafe {
                                let mut a = [WlArgument::int(mw), WlArgument::int(mh)];
                                self.state.wl.call(role.xdg_toplevel, 7, &mut a);
                            }
                        }
                    }
                }
                Ok(R::NormalSizeHintsSet(self.state.next_request(18)))
            }
            X11Operation::RequestWindowControl { window, action } => {
                if let Some(role) = self
                    .state
                    .windows
                    .get(&window.id())
                    .and_then(|e| e.role.as_ref())
                {
                    if !role.xdg_toplevel.is_null() {
                        unsafe {
                            match action {
                                X11WindowControl::State { state, enabled } => match state {
                                    X11WmStateHint::MaximizedHorizontal
                                    | X11WmStateHint::MaximizedVertical => {
                                        self.state.wl.call(
                                            role.xdg_toplevel,
                                            if enabled { 9 } else { 10 },
                                            &mut [],
                                        );
                                    }
                                    X11WmStateHint::Fullscreen => {
                                        if enabled {
                                            let mut a = [WlArgument::obj(ptr::null_mut())];
                                            self.state.wl.call(role.xdg_toplevel, 11, &mut a);
                                        } else {
                                            self.state.wl.call(role.xdg_toplevel, 12, &mut []);
                                        }
                                    }
                                    _ => {}
                                },
                                X11WindowControl::Maximize => {
                                    self.state.wl.call(role.xdg_toplevel, 9, &mut []);
                                }
                                X11WindowControl::Restore => {
                                    self.state.wl.call(role.xdg_toplevel, 10, &mut []);
                                }
                                X11WindowControl::Minimize => {
                                    self.state.wl.call(role.xdg_toplevel, 13, &mut []);
                                }
                                X11WindowControl::Move { button, time, .. }
                                | X11WindowControl::Resize { button, time, .. } => {
                                    if let Some(&(id, press_time, serial)) = self.state.pointer_presses.get(&button) {
                                        if id == window.id() && !self.state.seat.is_null()
                                            && (time.value() == 0 || time.value() == press_time)
                                        {
                                            let mut args = [
                                                WlArgument::obj(self.state.seat.cast()),
                                                WlArgument::uint(serial),
                                                WlArgument::uint(0),
                                            ];
                                            if let X11WindowControl::Resize { direction, .. } = action {
                                                args[2] = WlArgument::uint(resize_edge_to_xdg(direction));
                                                self.state.wl.call(role.xdg_toplevel, 6, &mut args);
                                            } else {
                                                self.state.wl.call(role.xdg_toplevel, 5, &mut args[..2]);
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Ok(R::WindowControlSent(true))
            }
            X11Operation::CreateGraphicsContext(window) => {
                let id = self.state.next_gc_id;
                self.state.next_gc_id += 1;
                self.state.gcs.insert(id, window.id());
                let depth = self
                    .state
                    .windows
                    .get(&window.id())
                    .map(|w| if w.alpha { 32 } else { 24 })
                    .unwrap_or(24);
                Ok(R::GraphicsContextCreated {
                    context: X11GraphicsContext::from_parts(owner, id, ROOT_WINDOW_ID, depth),
                    request: self.state.next_request(55),
                })
            }
            X11Operation::FreeGraphicsContext(gc) => {
                self.state.gcs.remove(&gc.id());
                Ok(R::GraphicsContextFreed(self.state.next_request(60)))
            }
            X11Operation::UploadSurface {
                window,
                surface,
                position,
                ..
            } => {
                if self.state.shm.is_null() {
                    return Err(X11Error::Unsupported("Wayland wl_shm unavailable"));
                }
                let (anc_id, ox, oy, cx0, cy0, cx1, cy1) = self
                    .state
                    .surface_ancestor_clip_rect(window.id())
                    .ok_or(X11Error::Invalid("unknown Wayland window"))?;
                // Protocol invariant: never attach a wl_shm buffer to a wl_surface owned by a
                // Vulkan/EGL dmabuf swapchain (triggers wp_linux_drm_syncobj explicit-sync error).
                if self.state.surfaces.is_gpu_bound(anc_id) {
                    return Ok(R::SurfaceUploaded(None));
                }
                let src_dims = surface.dimensions();
                let dst_x = ox + i32::from(position.x);
                let dst_y = oy + i32::from(position.y);
                let src_w = src_dims.width() as i32;
                let src_h = src_dims.height() as i32;
                let ix0 = dst_x.max(cx0);
                let iy0 = dst_y.max(cy0);
                let ix1 = (dst_x + src_w).min(cx1);
                let iy1 = (dst_y + src_h).min(cy1);
                if ix1 <= ix0 || iy1 <= iy0 {
                    return Ok(R::SurfaceUploaded(None));
                }
                let clipped_w = (ix1 - ix0) as u32;
                let clipped_h = (iy1 - iy0) as u32;
                let full_src = surface.pixels();
                let clipped_buf;
                let (upload_pixels, upload_w, upload_h, upload_x, upload_y) =
                    if ix0 == dst_x && iy0 == dst_y && clipped_w == src_dims.width() && clipped_h == src_dims.height() {
                        (full_src, src_dims.width(), src_dims.height(), dst_x, dst_y)
                    } else {
                        let sx0 = (ix0 - dst_x) as usize;
                        let sy0 = (iy0 - dst_y) as usize;
                        let stride = src_dims.width() as usize;
                        let mut cropped = Vec::with_capacity((clipped_w * clipped_h) as usize);
                        for row in 0..(clipped_h as usize) {
                            let start = (sy0 + row) * stride + sx0;
                            cropped.extend_from_slice(&full_src[start..start + clipped_w as usize]);
                        }
                        clipped_buf = cropped;
                        (clipped_buf.as_slice(), clipped_w, clipped_h, ix0, iy0)
                    };
                let shm_proxy = self.state.shm;
                let s = &mut *self.state;
                let entry = s
                    .windows
                    .get_mut(&anc_id)
                    .ok_or(X11Error::Invalid("unknown Wayland ancestor"))?;
                let win_w = u32::from(entry.geometry.width).max(1);
                let win_h = u32::from(entry.geometry.height).max(1);
                let alpha = entry.alpha || entry.override_redirect;
                let role = entry
                    .role
                    .as_mut()
                    .ok_or(X11Error::Invalid("Wayland window has no surface role"))?;
                role.shm
                    .present_rect(
                        &s.wl,
                        shm_proxy,
                        role.wl_surface,
                        win_w,
                        win_h,
                        role.scale,
                        alpha,
                        s.surfaces.in_frame(),
                        window.id() != anc_id && !entry.override_redirect,
                        upload_pixels,
                        upload_w,
                        upload_h,
                        upload_x,
                        upload_y,
                    )
                    .map_err(|_| X11Error::Unsupported("wl_shm surface presentation failed"))?;
                Ok(R::SurfaceUploaded(Some(self.state.next_request(72))))
            }
        }
    }

    fn run_desktop_op(&mut self, op: X11DesktopOperation) -> Result<X11DesktopResult, X11Error> {
        use X11DesktopResult as D;
        let owner = self.state.owner;
        match op {
            X11DesktopOperation::Setup => {
                let setup = self.state.build_x11_setup();
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                Ok(D::Setup {
                    setup,
                    selected_screen: 0,
                    roots: vec![root],
                })
            }
            X11DesktopOperation::Flush => {
                unsafe {
                    let _ = (self.state.wl.display_flush)(self.state.display);
                }
                Ok(D::Flushed)
            }
            X11DesktopOperation::PeerWindow { id } => {
                Ok(D::PeerWindow(X11PeerWindow::from_parts(owner, id)))
            }
            X11DesktopOperation::RootGeometry { .. } => {
                let (w, h, _, _) = self.state.screen_dimensions();
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                Ok(D::Geometry(X11GeometryObservation {
                    window: root,
                    request: self.state.next_request(14),
                    root,
                    depth: 24,
                    geometry: X11WindowGeometry {
                        x: 0,
                        y: 0,
                        width: w,
                        height: h,
                    },
                    border_width: 0,
                }))
            }
            X11DesktopOperation::PeerGeometry { window } => {
                let geom = self
                    .state
                    .windows
                    .get(&window.id())
                    .map(|w| w.geometry)
                    .unwrap_or(X11WindowGeometry {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    });
                let depth = self
                    .state
                    .windows
                    .get(&window.id())
                    .map(|w| if w.alpha { 32 } else { 24 })
                    .unwrap_or(24);
                Ok(D::Geometry(X11GeometryObservation {
                    window,
                    request: self.state.next_request(14),
                    root: X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID),
                    depth,
                    geometry: geom,
                    border_width: 0,
                }))
            }
            X11DesktopOperation::RootTree { .. } => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let children = self
                    .state
                    .windows
                    .get(&ROOT_WINDOW_ID)
                    .map(|w| {
                        w.children
                            .iter()
                            .map(|&c| X11PeerWindow::from_parts(owner, c))
                            .collect()
                    })
                    .unwrap_or_default();
                Ok(D::Tree(X11TreeObservation {
                    window: root,
                    request: self.state.next_request(15),
                    root,
                    parent: None,
                    children,
                }))
            }
            X11DesktopOperation::PeerTree { window } => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let (parent, children) = self
                    .state
                    .windows
                    .get(&window.id())
                    .map(|w| {
                        let p = (w.parent != 0).then(|| X11PeerWindow::from_parts(owner, w.parent));
                        let ch = w
                            .children
                            .iter()
                            .map(|&c| X11PeerWindow::from_parts(owner, c))
                            .collect();
                        (p, ch)
                    })
                    .unwrap_or((None, Vec::new()));
                Ok(D::Tree(X11TreeObservation {
                    window,
                    request: self.state.next_request(15),
                    root,
                    parent,
                    children,
                }))
            }
            X11DesktopOperation::PeerAttributes { window } => {
                let request = self.state.next_request(3);
                let entry = self.state.windows.get(&window.id());
                Ok(D::Attributes(X11WindowAttributes {
                    window,
                    request,
                    visual_id: if entry.is_some_and(|e| e.alpha) {
                        VISUAL_ARGB32_ID
                    } else {
                        VISUAL_RGB24_ID
                    },
                    input_only: entry.is_some_and(|e| e.input_only),
                    bit_gravity: 0,
                    window_gravity: 1,
                    backing_store: 0,
                    backing_planes: 0,
                    backing_pixel: 0,
                    save_under: false,
                    map_is_installed: true,
                    map_state: if entry.is_some_and(|e| e.mapped) {
                        X11WindowMapState::Viewable
                    } else {
                        X11WindowMapState::Unmapped
                    },
                    override_redirect: entry.is_some_and(|e| e.override_redirect),
                    colormap: 1,
                    all_event_masks: entry.map_or(0, |e| e.events.bits()),
                    your_event_mask: entry.map_or(0, |e| e.events.bits()),
                    do_not_propagate_mask: 0,
                }))
            }
            X11DesktopOperation::RootPointer { .. } | X11DesktopOperation::PeerPointer { .. } => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let (px, py) = self.state.pointer_pixels();
                let (px, py) = (px as i16, py as i16);
                Ok(D::Pointer(X11PointerObservation {
                    window: root,
                    request: self.state.next_request(38),
                    root,
                    child: self
                        .state
                        .pointer_surface_win
                        .map(|id| X11PeerWindow::from_parts(owner, id)),
                    same_screen: true,
                    root_x: px,
                    root_y: py,
                    x: px,
                    y: py,
                    modifiers: self.state.current_modifiers(),
                }))
            }
            X11DesktopOperation::PointerWindowSnapshot { .. } => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let (px, py) = self.state.pointer_pixels();
                let (px, py) = (px as i16, py as i16);
                Ok(D::PointerWindowSnapshot(vec![X11PointerObservation {
                    window: root,
                    request: self.state.next_request(38),
                    root,
                    child: self
                        .state
                        .pointer_hover_win
                        .map(|id| X11PeerWindow::from_parts(owner, id)),
                    same_screen: true,
                    root_x: px,
                    root_y: py,
                    x: px,
                    y: py,
                    modifiers: self.state.current_modifiers(),
                }]))
            }
            X11DesktopOperation::ReadProperty { window, name } => {
                let win_id = window.map_or(ROOT_WINDOW_ID, |w| w.id());
                let reply = self
                    .state
                    .synthesize_property_reply(win_id, name.as_bytes());
                Ok(D::Property(reply))
            }
            X11DesktopOperation::SelectionOwner { .. } => Ok(D::SelectionOwner(None)),
            X11DesktopOperation::Extension { .. } => Ok(D::Extension {
                present: false,
                opcode: 0,
                first_event: 0,
                first_error: 0,
            }),
            X11DesktopOperation::UngrabPointer { .. } => {
                self.state.pointer_grab_win = None;
                Ok(D::Sent(self.state.next_request(27)))
            }
            X11DesktopOperation::UngrabKeyboard { .. }
            | X11DesktopOperation::Bell
            | X11DesktopOperation::Warp { .. }
            | X11DesktopOperation::ClientMessage { .. }
            | X11DesktopOperation::SelectedClientMessage { .. } => {
                Ok(D::Sent(self.state.next_request(25)))
            }
            X11DesktopOperation::Native(native_op) => {
                self.run_native_desktop_op(native_op).map(D::Native)
            }
        }
    }

    fn run_native_desktop_op(
        &mut self,
        op: X11NativeDesktopOperation,
    ) -> Result<X11NativeDesktopResult, X11Error> {
        use X11NativeDesktopResult as N;
        let owner = self.state.owner;
        match op {
            X11NativeDesktopOperation::ErrorTrap { .. } => Ok(N::ErrorTrap(0)),
            X11NativeDesktopOperation::Withdraw { window, .. } => {
                if let Some(entry) = self.state.windows.get_mut(&window.id()) {
                    entry.mapped = false;
                }
                Ok(N::Done)
            }
            X11NativeDesktopOperation::XineramaScreens { .. } => {
                let snap = self.state.build_output_snapshot();
                Ok(N::XineramaScreens(
                    snap.outputs.into_iter().map(|o| o.bounds).collect(),
                ))
            }
            X11NativeDesktopOperation::WindowCursor { window, image } => {
                let cid = image.map(|img| {
                    let id = self.state.next_cursor_id;
                    self.state.next_cursor_id += 1;
                    let [w, h] = img.dimensions();
                    let [hx, hy] = img.hotspot();
                    self.state.cursors.insert(
                        id,
                        CursorKind::Custom {
                            width: u32::from(w),
                            height: u32::from(h),
                            hot_x: i32::from(hx),
                            hot_y: i32::from(hy),
                            pixels: img.pixels().to_vec(),
                            slot: None,
                        },
                    );
                    id
                });
                if let Some(entry) = self.state.windows.get_mut(&window.id()) {
                    entry.cursor = cid;
                }
                if self.state.pointer_hover_win == Some(window.id()) {
                    self.state.apply_wayland_cursor(cid);
                }
                Ok(N::Done)
            }
            X11NativeDesktopOperation::ShapeRectangles { .. } => {
                Ok(N::ShapeRectangles(Vec::new()))
            }
            X11NativeDesktopOperation::AtomFromId { id } => {
                Ok(N::Atom(X11Atom::from_parts(owner, id)))
            }
            X11NativeDesktopOperation::KeyboardGrab { window, .. } => {
                Ok(N::Grab(X11CoreGrabObservation {
                    window,
                    pointer: false,
                    status: X11CoreGrabStatus::Success,
                    request: self.state.next_request(31),
                }))
            }
            X11NativeDesktopOperation::PointerGrab { window, .. } => {
                self.state.pointer_grab_win = Some(window.id());
                Ok(N::Grab(X11CoreGrabObservation {
                    window,
                    pointer: true,
                    status: X11CoreGrabStatus::Success,
                    request: self.state.next_request(26),
                }))
            }
            X11NativeDesktopOperation::CursorLimit { .. } => Ok(N::CursorLimit {
                width: 64,
                height: 64,
            }),
            X11NativeDesktopOperation::XkbMap => Ok(N::XkbMap(None)),
            X11NativeDesktopOperation::XkbSelectEvents => Ok(N::XkbEvents(false)),
            X11NativeDesktopOperation::XkbDetectableAutorepeat => Ok(N::XkbAutorepeat(false)),
            X11NativeDesktopOperation::ShapeQuery { .. } => Ok(N::Shaped {
                bounding: false,
                clip: false,
            }),
            X11NativeDesktopOperation::PropertyGet {
                window, property, ..
            } => {
                let name = self.state.atoms_by_id.get(&property.id()).cloned();
                let reply = name
                    .as_deref()
                    .and_then(|bytes| self.state.synthesize_property_reply(window.id(), bytes))
                    .unwrap_or_else(|| X11PropertyReply {
                        property_type: None,
                        format: 0,
                        data: None,
                        bytes_after: 0,
                        deleted: false,
                        request: self.state.next_request(20),
                    });
                Ok(N::Property(reply))
            }
            X11NativeDesktopOperation::Version(_) => Ok(N::Version(None)),
            X11NativeDesktopOperation::StoreClipboard { .. } => Ok(N::ClipboardStore(false)),
            _ => Ok(N::Done),
        }
    }

    fn run_window_core(
        &mut self,
        window: X11Window,
        op: X11CoreWindowOperation,
    ) -> Result<X11CoreWindowResult, X11Error> {
        use X11CoreWindowResult as C;
        let owner = self.state.owner;
        let id = window.id();
        match op {
            X11CoreWindowOperation::SyncRendering => {
                unsafe {
                    let _ = (self.state.wl.display_roundtrip)(self.state.display);
                }
                Ok(C::Done)
            }
            X11CoreWindowOperation::Unmap => {
                // A dismissed xdg_popup cannot be mapped again.
                if self.state.windows.get(&id).and_then(|e| e.role.as_ref())
                    .is_some_and(|role| !role.xdg_popup.is_null())
                {
                    self.state.destroy_surface_role(id);
                }
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.mapped = false;
                    if let Some(role) = entry.role.as_ref() {
                        if !role.wl_surface.is_null() {
                            unsafe {
                                // Detach buffer + commit hides the Wayland surface.
                                let mut a = [
                                    WlArgument::obj(ptr::null_mut()),
                                    WlArgument::int(0),
                                    WlArgument::int(0),
                                ];
                                self.state.wl.call(role.wl_surface, 1, &mut a);
                                self.state.wl.call(role.wl_surface, 6, &mut []);
                            }
                        }
                    }
                }
                Ok(C::Sent(self.state.next_request(10)))
            }
            X11CoreWindowOperation::Move { x, y } => {
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.geometry.x = x;
                    entry.geometry.y = y;
                }
                Ok(C::Sent(self.state.next_request(12)))
            }
            X11CoreWindowOperation::Resize { width, height } => {
                let mut sync_surface = false;
                let mut set_geom = false;
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.geometry.width = width.max(1);
                    entry.geometry.height = height.max(1);
                    if let Some(role) = entry.role.as_ref() {
                        sync_surface = true;
                        set_geom = role.configured;
                    }
                }
                if sync_surface {
                    self.state.apply_surface_scale_and_geometry(id, set_geom);
                }
                Ok(C::Sent(self.state.next_request(12)))
            }
            X11CoreWindowOperation::Reparent { parent, x, y } => {
                let old_parent = self.state.windows.get(&id).map(|e| e.parent);
                if let Some(op) = old_parent {
                    if let Some(p) = self.state.windows.get_mut(&op) {
                        p.children.retain(|&c| c != id);
                    }
                }
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.parent = parent.id();
                    entry.geometry.x = x;
                    entry.geometry.y = y;
                }
                if let Some(p) = self.state.windows.get_mut(&parent.id()) {
                    if !p.children.contains(&id) {
                        p.children.push(id);
                    }
                }
                Ok(C::Sent(self.state.next_request(7)))
            }
            X11CoreWindowOperation::Geometry => {
                let geom = self
                    .state
                    .windows
                    .get(&id)
                    .map(|w| w.geometry)
                    .unwrap_or(X11WindowGeometry {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    });
                let depth = self
                    .state
                    .windows
                    .get(&id)
                    .map(|w| if w.alpha { 32 } else { 24 })
                    .unwrap_or(24);
                Ok(C::Geometry(X11GeometryObservation {
                    window: X11PeerWindow::from_parts(owner, id),
                    request: self.state.next_request(14),
                    root: X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID),
                    depth,
                    geometry: geom,
                    border_width: 0,
                }))
            }
            X11CoreWindowOperation::Screen => Ok(C::Screen(self.state.build_x11_setup().screens[0])),
            X11CoreWindowOperation::Visual => {
                let alpha = self.state.windows.get(&id).is_some_and(|w| w.alpha);
                let visuals = &self.state.build_x11_setup().screen_metadata[0].visuals;
                Ok(C::Visual(if alpha { visuals[1] } else { visuals[0] }))
            }
            X11CoreWindowOperation::Tree => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let (parent, children) = self
                    .state
                    .windows
                    .get(&id)
                    .map(|w| {
                        let p = (w.parent != 0).then(|| X11PeerWindow::from_parts(owner, w.parent));
                        let ch = w
                            .children
                            .iter()
                            .map(|&c| X11PeerWindow::from_parts(owner, c))
                            .collect();
                        (p, ch)
                    })
                    .unwrap_or((None, Vec::new()));
                Ok(C::Tree(X11TreeObservation {
                    window: X11PeerWindow::from_parts(owner, id),
                    request: self.state.next_request(15),
                    root,
                    parent,
                    children,
                }))
            }
            X11CoreWindowOperation::Attributes => {
                let peer = X11PeerWindow::from_parts(owner, id);
                let request = self.state.next_request(3);
                let entry = self.state.windows.get(&id);
                Ok(C::Attributes(X11WindowAttributes {
                    window: peer,
                    request,
                    visual_id: if entry.is_some_and(|e| e.alpha) {
                        VISUAL_ARGB32_ID
                    } else {
                        VISUAL_RGB24_ID
                    },
                    input_only: entry.is_some_and(|e| e.input_only),
                    bit_gravity: 0,
                    window_gravity: 1,
                    backing_store: 0,
                    backing_planes: 0,
                    backing_pixel: 0,
                    save_under: false,
                    map_is_installed: true,
                    map_state: if entry.is_some_and(|e| e.mapped) {
                        X11WindowMapState::Viewable
                    } else {
                        X11WindowMapState::Unmapped
                    },
                    override_redirect: entry.is_some_and(|e| e.override_redirect),
                    colormap: 1,
                    all_event_masks: entry.map_or(0, |e| e.events.bits()),
                    your_event_mask: entry.map_or(0, |e| e.events.bits()),
                    do_not_propagate_mask: 0,
                }))
            }
            X11CoreWindowOperation::Pointer => {
                let root = X11PeerWindow::from_parts(owner, ROOT_WINDOW_ID);
                let (_, ox, oy) = self
                    .state
                    .surface_ancestor_and_offset(id)
                    .unwrap_or((id, 0, 0));
                let (rx, ry) = self.state.pointer_pixels();
                Ok(C::Pointer(X11PointerObservation {
                    window: X11PeerWindow::from_parts(owner, id),
                    request: self.state.next_request(38),
                    root,
                    child: self
                        .state
                        .pointer_hover_win
                        .map(|cid| X11PeerWindow::from_parts(owner, cid)),
                    same_screen: true,
                    root_x: rx as i16,
                    root_y: ry as i16,
                    x: (rx - ox) as i16,
                    y: (ry - oy) as i16,
                    modifiers: self.state.current_modifiers(),
                }))
            }
            X11CoreWindowOperation::Translate { destination, x, y } => {
                let dst_id = destination.map_or(ROOT_WINDOW_ID, X11PeerWindow::id);
                let (_, sx, sy) = self
                    .state
                    .surface_ancestor_and_offset(id)
                    .unwrap_or((id, 0, 0));
                let (_, dx, dy) = if dst_id == ROOT_WINDOW_ID {
                    (ROOT_WINDOW_ID, 0, 0)
                } else {
                    self.state
                        .surface_ancestor_and_offset(dst_id)
                        .unwrap_or((dst_id, 0, 0))
                };
                Ok(C::Coordinates(X11CoordinateObservation {
                    source: X11PeerWindow::from_parts(owner, id),
                    destination: X11PeerWindow::from_parts(owner, dst_id),
                    request: self.state.next_request(40),
                    child: None,
                    same_screen: true,
                    x: (i32::from(x) + sx - dx) as i16,
                    y: (i32::from(y) + sy - dy) as i16,
                }))
            }
            X11CoreWindowOperation::SetOverrideRedirect(v) => {
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.override_redirect = v;
                }
                Ok(C::Sent(self.state.next_request(2)))
            }
            X11CoreWindowOperation::SetEvents(mask) => {
                if let Some(entry) = self.state.windows.get_mut(&id) {
                    entry.events = mask;
                }
                Ok(C::Sent(self.state.next_request(2)))
            }
            _ => Ok(C::Sent(self.state.next_request(12))),
        }
    }
}

fn resize_edge_to_xdg(edge: X11ResizeEdge) -> u32 {
    match edge {
        X11ResizeEdge::North => 1,
        X11ResizeEdge::South => 2,
        X11ResizeEdge::West => 4,
        X11ResizeEdge::NorthWest => 5,
        X11ResizeEdge::SouthWest => 6,
        X11ResizeEdge::East => 8,
        X11ResizeEdge::NorthEast => 9,
        X11ResizeEdge::SouthEast => 10,
    }
}

fn x11_glyph_to_cursor_name(glyph: u16) -> &'static str {
    match glyph {
        68 => "left_ptr",
        152 => "text",
        60 => "pointer",
        108 => "col-resize",
        116 => "row-resize",
        34 => "crosshair",
        52 => "move",
        150 => "wait",
        _ => "left_ptr",
    }
}

fn fallback_evdev_keysym(x11_kc: u8) -> (u32, u32) {
    match x11_kc {
        9 => (0xff1b, 0xff1b),  // Escape
        19 => (0x30, 0x29),     // 0 / )
        20 => (0x2d, 0x5f),     // - / _
        21 => (0x3d, 0x2b),     // = / +
        82 => (0xffad, 0xffad), // KP_Subtract
        86 => (0xffab, 0xffab), // KP_Add
        22 => (0xff08, 0xff08), // BackSpace
        23 => (0xff09, 0xfe20), // Tab / ISO_Left_Tab
        36 => (0xff0d, 0xff0d), // Return
        65 => (0x0020, 0x0020), // Space
        111 => (0xff52, 0xff52), // Up
        113 => (0xff51, 0xff51), // Left
        114 => (0xff53, 0xff53), // Right
        116 => (0xff54, 0xff54), // Down
        119 => (0xffff, 0xffff), // Delete
        110 => (0xff50, 0xff50), // Home
        115 => (0xff57, 0xff57), // End
        112 => (0xff55, 0xff55), // Page_Up
        117 => (0xff56, 0xff56), // Page_Down
        24 => (b'q' as u32, b'Q' as u32),
        25 => (b'w' as u32, b'W' as u32),
        26 => (b'e' as u32, b'E' as u32),
        27 => (b'r' as u32, b'R' as u32),
        28 => (b't' as u32, b'T' as u32),
        29 => (b'y' as u32, b'Y' as u32),
        30 => (b'u' as u32, b'U' as u32),
        31 => (b'i' as u32, b'I' as u32),
        32 => (b'o' as u32, b'O' as u32),
        33 => (b'p' as u32, b'P' as u32),
        38 => (b'a' as u32, b'A' as u32),
        39 => (b's' as u32, b'S' as u32),
        40 => (b'd' as u32, b'D' as u32),
        41 => (b'f' as u32, b'F' as u32),
        42 => (b'g' as u32, b'G' as u32),
        43 => (b'h' as u32, b'H' as u32),
        44 => (b'j' as u32, b'J' as u32),
        45 => (b'k' as u32, b'K' as u32),
        46 => (b'l' as u32, b'L' as u32),
        52 => (b'z' as u32, b'Z' as u32),
        53 => (b'x' as u32, b'X' as u32),
        54 => (b'c' as u32, b'C' as u32),
        55 => (b'v' as u32, b'V' as u32),
        56 => (b'b' as u32, b'B' as u32),
        57 => (b'n' as u32, b'N' as u32),
        58 => (b'm' as u32, b'M' as u32),
        _ => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::ffi::WaylandClientLib;
    use super::probe_wayland_display;
    use std::ffi::CStr;

    #[test]
    fn wayland_client_interfaces_resolve_to_valid_structs() {
        let Ok(wl) = WaylandClientLib::load() else {
            return;
        };
        unsafe {
            let check = |ptr: *const super::ffi::WlInterface, expected: &str| {
                assert!(!ptr.is_null(), "interface {expected} pointer was null");
                let name = CStr::from_ptr((*ptr).name).to_str().expect("utf8 iface name");
                assert_eq!(name, expected);
            };
            check(wl.wl_registry_interface, "wl_registry");
            check(wl.wl_compositor_interface, "wl_compositor");
            check(wl.wl_shm_interface, "wl_shm");
            check(wl.wl_shm_pool_interface, "wl_shm_pool");
            check(wl.wl_buffer_interface, "wl_buffer");
            check(wl.wl_surface_interface, "wl_surface");
            check(wl.wl_seat_interface, "wl_seat");
            check(wl.wl_pointer_interface, "wl_pointer");
            check(wl.wl_keyboard_interface, "wl_keyboard");
            check(wl.wl_output_interface, "wl_output");
            check(
                wl.wl_data_device_manager_interface,
                "wl_data_device_manager",
            );
            check(wl.wl_data_device_interface, "wl_data_device");
            check(wl.wl_data_source_interface, "wl_data_source");
            check(wl.wl_data_offer_interface, "wl_data_offer");
        }
        // Non-existent socket cleanly returns false without crashing.
        assert!(!probe_wayland_display(Some("hextk-nonexistent-wayland-socket-999")));
    }

    #[test]
    fn wayland_configure_never_double_scales_physical_geometry() {
        // 1420x860 logical at scale 2 => 2840x1720 physical.
        // Compositor sends (0, 0) ("client chooses size"): must stay 2840x1720, NOT 5680x3440!
        assert_eq!(
            super::resolve_configured_physical_size((2840, 1720), (0, 0), 2),
            (2840, 1720)
        );
        // Compositor sends explicit logical size 1200x700 at scale 2 => 2400x1400 physical.
        assert_eq!(
            super::resolve_configured_physical_size((2840, 1720), (1200, 700), 2),
            (2400, 1400)
        );
        // Subsequent unmaximize configure with (0, 0) keeps current physical size untouched.
        assert_eq!(
            super::resolve_configured_physical_size((2400, 1400), (0, 0), 2),
            (2400, 1400)
        );
        // Scale 1x preserves exact logical dimensions.
        assert_eq!(
            super::resolve_configured_physical_size((1420, 860), (1024, 768), 1),
            (1024, 768)
        );
    }

    #[test]
    fn wayland_surface_registry_tracks_server_decorations() {
        let reg = super::WaylandSurfaceRegistry::default();
        assert!(!reg.supports_server_decorations());
        reg.set_server_decorations(true);
        assert!(reg.supports_server_decorations());
        reg.set_server_decorations(false);
        assert!(!reg.supports_server_decorations());
    }
}

#[cfg(test)]
mod frame_batch_tests {
    use super::*;

    #[test]
    fn nested_frames_defer_release_until_outer_drop() {
        let surfaces = WaylandSurfaceRegistry::default();
        let outer = surfaces.begin_frame().unwrap();
        let inner = surfaces.begin_frame().unwrap();
        drop(inner);
        assert!(surfaces.in_frame());
        drop(outer);
        assert!(!surfaces.in_frame());
    }
}
