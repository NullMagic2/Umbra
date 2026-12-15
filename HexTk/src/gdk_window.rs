//! Module: hex_toolkit.gdk_window
//! Purpose: Route owned native windows through safe asynchronous X11 core operations.
//! Created: 2026-10-27
//! Architecture: A display owns its worker and weak window registry; queries read real server
//! replies and writes return their request identities or errors. WM hints, SHAPE, backgrounds
//! and window menus map onto X11 operations; there is no automatic event pumping. Test
//! utilities follow GTK3.24.52 gdktestutils-x11.c (Tim Janik/Imendio AB, LGPL-2.0-or-later);
//! RGBA clamping follows Cairo1.18.4; protocol provenance is X.Org X11R7.7, GTK3.24.52 gdkwindow.c.
//! No Xlib/XCB or retained native implementation.

use crate::color::GdkRgba;
use crate::gdk_cairo::GdkRasterError;
use crate::gdk_desktop::{GdkCursor, GdkNativeScreen};
use crate::gdk_device::{GdkDevice, GdkDeviceType, GdkDeviceWindow, GdkInputSource, WeakGdkDevice};
use crate::gdk_event::{GdkCrossingMode, GdkEventMask, GdkEventType};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::scaling::ScaleFactor;
use crate::signal::{HandlerId, Signal};
use crate::surface::{CpuSurface, RgbaPixel};
use crate::x11::{
    X11CoordinateObservation, X11CoreWindowOperation, X11CoreWindowResult, X11DesktopOperation,
    X11DesktopResult, X11Event, X11EventKind, X11EventMask, X11FocusDestination, X11FocusRevert,
    X11FocusTime, X11GeometryObservation, X11NativeDesktopOperation, X11NativeDesktopResult,
    X11PeerWindow, X11Request, X11ShapeKind, X11StackMode, X11TreeObservation, X11Window,
    X11WindowAttributes, X11WindowControl, X11WindowGeometry, X11WindowHintOperation,
    X11WindowMapState, X11WindowTitle, X11WmStateHint,
};
use crate::x11_worker::{X11Operation, X11OperationResult, X11Worker, X11WorkerError};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

const GDK_NATIVE_DEFAULT_BELL_PERCENT: i8 = 0;
const GDK_NATIVE_STRING_ATOM: u32 = 31;
const X11_MOTION_HINT_DETAIL: u8 = 1;
const X11_CONTEXT_MENU_MODIFIERS: u32 = 0;
pub const GDK_WINDOW_STATE_WITHDRAWN: u32 = 1 << 0;
pub const GDK_WINDOW_STATE_MAXIMIZED: u32 = 1 << 2;

#[derive(Debug)]
pub enum GdkWindowError {
    Worker(X11WorkerError),
    Native(crate::x11::X11Error),
    Destroyed,
    DuplicateWindow,
    WrongDisplay,
    WrongReply,
    CoordinateRange,
    CoordinateScaleMismatch {
        expected: ScaleFactor,
        actual: ScaleFactor,
    },
    UnsupportedVisual,
    UnsupportedCursor,
    CursorNative(Rc<crate::gdk_desktop::GdkCursorNativeError>),
    CursorRaster(Box<GdkRasterError>),
    InvalidMonitor,
    InvalidEvent,
    UnknownLogicalParent,
    UnboundNativeDisplay,
    UnknownInputShape,
    PassThroughActive,
    UnboundCorePointer,
    UnsupportedDevice,
    StaleDevice,
    WrongWindowType,
    NativeDesktop(Box<crate::gdk_desktop::GdkNativeDesktopError>),
    NotViewable,
    Device(crate::gdk_device::GdkDeviceError),
    DeviceQuery(Rc<crate::gdk_device::GdkDeviceQueryError>),
    Event(crate::gdk_event::GdkEventError),
    Keymap(Rc<crate::gdk_keymap::GdkKeymapError>),
    InvalidDrawingContext,
    InvalidColor,
    UnbalancedFreeze,
    Surface(crate::surface::SurfaceError),
    FrameClock(crate::frame_pacing::GdkFrameClockError),
    MotionHints(Rc<crate::gdk_event::GdkMotionHintError>),
    Display(crate::gdk_desktop::GdkDesktopError),
    DefaultGroup(Box<crate::gdk_desktop::GdkDefaultGroupError>),
    EffectiveTopology(Box<crate::gdk_offscreen::GdkOffscreenError>),
}

impl std::fmt::Display for GdkWindowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native window: {self:?}")
    }
}

impl std::error::Error for GdkWindowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::EffectiveTopology(error) => Some(error.as_ref()),
            Self::CursorNative(error) => Some(error.as_ref()),
            Self::CursorRaster(error) => Some(error.as_ref()),
            Self::DeviceQuery(error) => Some(error.as_ref()),
            Self::Keymap(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GdkWindowGeometry {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub native: X11GeometryObservation,
}

impl GdkWindowGeometry {
    fn from_native(native: X11GeometryObservation, scale: ScaleFactor) -> Self {
        let border = i64::from(native.border_width);
        Self {
            x: scale.physical_to_logical(i64::from(native.geometry.x) + border),
            y: scale.physical_to_logical(i64::from(native.geometry.y) + border),
            width: scale.physical_to_logical(i64::from(native.geometry.width)),
            height: scale.physical_to_logical(i64::from(native.geometry.height)),
            native,
        }
    }

    fn native_bounds(&self) -> Result<PixelRect, GdkWindowError> {
        native_bounds(&self.native)
    }
}

/// The physical client rectangle of a geometry reply, at the window origin.
fn native_bounds(native: &X11GeometryObservation) -> Result<PixelRect, GdkWindowError> {
    let size = native.geometry;
    PixelRect::new(0, 0, u32::from(size.width), u32::from(size.height))
        .map_err(|_| GdkWindowError::CoordinateRange)
}

#[derive(Clone, Copy, Debug)]
pub enum GdkInputSimulationDetail {
    Key(u32),
    Button(u32),
}

impl GdkWindow {
    pub async fn simulate_key(
        &self,
        x: i32,
        y: i32,
        keyval: u32,
        modifiers: u32,
        event_type: GdkEventType,
    ) -> Result<(), GdkWindowError> {
        let detail = GdkInputSimulationDetail::Key(keyval);
        self.simulate_input([x, y], detail, modifiers, event_type, None, false)
            .await
    }

    pub async fn sync_rendering(&self) -> Result<(), GdkWindowError> {
        match self.core(X11CoreWindowOperation::SyncRendering).await? {
            X11CoreWindowResult::Done => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn simulate_key_with_keymap(
        &self,
        x: i32,
        y: i32,
        keyval: u32,
        modifiers: u32,
        event_type: GdkEventType,
        keymap: &crate::gdk_keymap::GdkKeymap,
    ) -> Result<(), GdkWindowError> {
        let detail = GdkInputSimulationDetail::Key(keyval);
        self.simulate_input([x, y], detail, modifiers, event_type, Some(keymap), false)
            .await
    }

    pub async fn simulate_button(
        &self,
        x: i32,
        y: i32,
        button: u32,
        modifiers: u32,
        event_type: GdkEventType,
    ) -> Result<(), GdkWindowError> {
        let detail = GdkInputSimulationDetail::Button(button);
        self.simulate_input([x, y], detail, modifiers, event_type, None, false)
            .await
    }



    async fn simulation_keymap(
        &self,
        supplied: Option<&crate::gdk_keymap::GdkKeymap>,
    ) -> Result<crate::gdk_keymap::GdkKeymap, GdkWindowError> {
        if let Some(keymap) = supplied {
            return Ok(keymap.clone());
        }
        let desktop = self
            .0
            .display
            .native_desktop()
            .ok_or(GdkWindowError::UnboundNativeDisplay)?;
        if let Some(keymap) = desktop
            .get_prepared_keymap()
            .map_err(GdkWindowError::Keymap)?
        {
            return Ok(keymap);
        }
        desktop
            .prepare_keymap()
            .await
            .map_err(GdkWindowError::Keymap)
    }

    // Coordinates follow gdktestutils-x11.c's raw integer domain, including its key/button
    // negative asymmetry; both-negative coordinates center and warp even for keys.
    async fn simulate_input(
        &self,
        point: [i32; 2],
        detail: GdkInputSimulationDetail,
        modifiers: u32,
        event_type: GdkEventType,
        supplied_keymap: Option<&crate::gdk_keymap::GdkKeymap>,
        paired: bool,
    ) -> Result<(), GdkWindowError> {
        use crate::x11::{X11SimulatedInput, X11SimulatedInputKind};
        const CENTER_DIVISOR: f64 = 2.0;
        let kind = match (detail, event_type) {
            (GdkInputSimulationDetail::Key(_), GdkEventType::KeyPress) => {
                X11SimulatedInputKind::KeyPress
            }
            (GdkInputSimulationDetail::Key(_), GdkEventType::KeyRelease) => {
                X11SimulatedInputKind::KeyRelease
            }
            (GdkInputSimulationDetail::Button(_), GdkEventType::ButtonPress) => {
                X11SimulatedInputKind::ButtonPress
            }
            (GdkInputSimulationDetail::Button(_), GdkEventType::ButtonRelease) => {
                X11SimulatedInputKind::ButtonRelease
            }
            _ => return Err(GdkWindowError::InvalidEvent),
        };
        self.live()?;
        if !self.0.mapped.get() {
            return Ok(());
        }
        let mut state = modifiers;
        let wire_detail = match detail {
            GdkInputSimulationDetail::Button(button) => button as u8,
            GdkInputSimulationDetail::Key(keyval) => {
                let map = self.simulation_keymap(supplied_keymap).await?;
                if map.get_display() != self.get_display() {
                    return Err(GdkWindowError::WrongDisplay);
                }
                let keys = map.get_entries_for_keyval(keyval);
                let Some(key) = keys
                    .iter()
                    .find(|key| key.group == 0 && key.level <= 1)
                    .or_else(|| keys.first())
                    .copied()
                else {
                    return Ok(());
                };
                if key.group == 0 && key.level == 1 {
                    state |= crate::accelerator::ACCEL_SHIFT;
                }
                u8::try_from(key.keycode).map_err(|_| GdkWindowError::CoordinateRange)?
            }
        };
        let geometry = self.get_geometry().await?;
        let [mut x, mut y] = point;
        if x < 0 && y < 0 {
            x = (geometry.width / CENTER_DIVISOR) as i32;
            y = (geometry.height / CENTER_DIVISOR) as i32;
        }
        let key = matches!(detail, GdkInputSimulationDetail::Key(_));
        let warp = !key || x >= 0 && y >= 0;
        if key {
            x = x.max(0);
            y = y.max(0);
        }
        let input = X11SimulatedInput {
            kind,
            detail: wire_detail,
            modifiers: state as u16,
            x: i16::try_from(x).map_err(|_| GdkWindowError::CoordinateRange)?,
            y: i16::try_from(y).map_err(|_| GdkWindowError::CoordinateRange)?,
            warp,
        };
        let operation = if paired {
            X11CoreWindowOperation::SimulateInputPair(input)
        } else {
            X11CoreWindowOperation::SimulateInput(input)
        };
        match self.core(operation).await? {
            X11CoreWindowResult::Done => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }
}

/// A translated point in shared root logical coordinates, with the original physical root
/// coordinates retained for protocol callers. Input to get_root_coords is window-local.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GdkWindowPoint {
    pub native_x: i16,
    pub native_y: i16,
    pub x: f64,
    pub y: f64,
    pub child: Option<X11PeerWindow>,
    pub same_screen: bool,
    pub request: X11Request,
}

#[derive(Clone, Debug)]
pub struct GdkWindowPointer {
    pub x: f64,
    pub y: f64,
    pub root_x: f64,
    pub root_y: f64,
    pub device: crate::gdk_device::GdkDeviceWindowPointer,
}

/// Coordinates and modifiers come from the device's real replies; only a known immediate native
/// child is returned, never adopted implicitly. Motion hints use the shared display authority.
#[derive(Clone)]
pub struct GdkWindowDevicePosition {
    pub device: GdkDevice,
    pub pointer: crate::gdk_device::GdkDeviceWindowPointer,
    pub window: Option<GdkWindow>,
}

#[derive(Clone)]
pub struct GdkWindowDevicePositionInteger {
    pub observation: GdkWindowDevicePosition,
    pub x: i32,
    pub y: i32,
}

#[derive(Clone)]
pub struct GdkWindowFilterEvent {
    pub event: X11Event,
    pub user_data: Option<Rc<dyn Any>>,
}

#[derive(Clone)]
pub enum GdkWindowFilterResult {
    Continue,
    Remove,
    Translate(X11Event),
}

struct GdkWindowDisplayInner {
    worker: X11Worker,
    core_pointer: Option<GdkDevice>,
    core_keyboard: Option<GdkDevice>,
    native_display: Option<crate::gdk_desktop::WeakGdkNativeDisplay>,
    display: crate::gdk_desktop::GdkDisplay,
    windows: RefCell<BTreeMap<u32, Weak<GdkWindowInner>>>,
    // Logical stacking order, bottom to top.
    registration: RefCell<Vec<Weak<GdkWindowInner>>>,
    // Windows from the GDK constructor live until destroyed or the display closes, as in GDK.
    owned: RefCell<Vec<GdkWindow>>,
    move_resize: RefCell<Option<GdkMoveResizeEmulation>>,
    debug_updates: Cell<bool>,
    // Active XI2 touches (device, touch ID) and the event sequence identifying each.
    touches: RefCell<Vec<(WeakGdkDevice, u32, crate::gdk_event::GdkEventSequence)>>,
    pointers: RefCell<Vec<GdkPointerWindowInfo>>,
}

#[derive(Clone)]
pub struct GdkWindowDisplay(Rc<GdkWindowDisplayInner>);

#[derive(Clone)]
pub(crate) struct WeakGdkWindowDisplay(Weak<GdkWindowDisplayInner>);

impl WeakGdkWindowDisplay {
    pub(crate) fn upgrade(&self) -> Option<GdkWindowDisplay> {
        self.0.upgrade().map(GdkWindowDisplay)
    }
}

impl GdkWindowDisplay {
    pub(crate) fn native_desktop(&self) -> Option<crate::gdk_desktop::GdkNativeDisplay> {
        self.0
            .native_display
            .as_ref()
            .and_then(crate::gdk_desktop::WeakGdkNativeDisplay::upgrade)
    }

    fn open_native_desktop(&self) -> Result<crate::gdk_desktop::GdkNativeDisplay, GdkWindowError> {
        self.native_desktop()
            .filter(|display| !display.is_closed())
            .ok_or(GdkWindowError::UnboundNativeDisplay)
    }

    fn native_screen(&self, root: u32) -> Option<GdkNativeScreen> {
        let native = self.native_desktop().filter(|native| !native.is_closed())?;
        (0..native.get_n_screens())
            .filter_map(|index| native.get_screen(index))
            .find(|screen| screen.get_root_window().id() == root)
    }

    fn new_inner(
        worker: X11Worker,
        display: crate::gdk_desktop::GdkDisplay,
        native: Option<&crate::gdk_desktop::GdkNativeDisplay>,
    ) -> Self {
        Self(Rc::new(GdkWindowDisplayInner {
            worker,
            core_pointer: native.map(|native| native.native_core_pointer()),
            core_keyboard: native.map(|native| native.native_core_keyboard()),
            native_display: native.map(|native| native.downgrade()),
            display,
            windows: RefCell::new(BTreeMap::new()),
            registration: RefCell::new(Vec::new()),
            owned: RefCell::new(Vec::new()),
            move_resize: RefCell::new(None),
            debug_updates: Cell::new(false),
            touches: RefCell::new(Vec::new()),
            pointers: RefCell::new(Vec::new()),
        }))
    }

    // GDK names a touch sequence by its XI2 touch ID; the sequence ends with TouchEnd.
    fn touch_sequence(
        &self,
        device: &GdkDevice,
        touch: u32,
        end: bool,
    ) -> crate::gdk_event::GdkEventSequence {
        let mut touches = self.0.touches.borrow_mut();
        touches.retain(|(owner, _, _)| owner.upgrade().is_some());
        let index = touches
            .iter()
            .position(|(owner, id, _)| *id == touch && is_device(owner, device));
        let sequence = match index {
            Some(index) => touches[index].2,
            None => {
                let sequence = crate::gdk_event::GdkEventSequence::new();
                touches.push((device.downgrade(), touch, sequence));
                sequence
            }
        };
        if end {
            touches.retain(|(owner, id, _)| !(*id == touch && is_device(owner, device)));
        }
        sequence
    }

    pub fn new(
        worker: X11Worker,
        display: &crate::gdk_desktop::GdkDisplay,
    ) -> Result<Self, GdkWindowError> {
        display.ensure_open().map_err(GdkWindowError::Display)?;
        if let Some(native) = display.native_display() {
            if !worker.shares_connection_with(&native.worker()) {
                return Err(GdkWindowError::WrongDisplay);
            }
            return Self::from_native(&native);
        }
        Ok(Self::new_inner(worker, display.clone(), None))
    }

    /// Bind only the original core devices observed at native display setup.
    /// Mutable seat/client-pointer registries do not establish wire identity.
    pub fn from_native(
        display: &crate::gdk_desktop::GdkNativeDisplay,
    ) -> Result<Self, GdkWindowError> {
        let identity = display.identity();
        identity.ensure_open().map_err(GdkWindowError::Display)?;
        if let Some(registry) = display.native_window_registry() {
            return Ok(registry);
        }
        let registry = Self::new_inner(display.worker(), identity, Some(display));
        display.remember_native_window_registry(&registry);
        Ok(registry)
    }

    pub(crate) fn downgrade(&self) -> WeakGdkWindowDisplay {
        WeakGdkWindowDisplay(Rc::downgrade(&self.0))
    }

    fn ensure_open(&self) -> Result<(), GdkWindowError> {
        self.0
            .display
            .ensure_open()
            .map_err(GdkWindowError::Display)
    }

    /// Registered windows in logical stacking order, bottom to top.
    fn registered(&self) -> Vec<GdkWindow> {
        self.0
            .registration
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(GdkWindow)
            .collect()
    }

    pub(crate) fn known_toplevels(&self, root: u32) -> Result<Vec<GdkWindow>, GdkWindowError> {
        self.ensure_open()?;
        Ok(self
            .registered()
            .into_iter()
            .filter(|window| {
                !window.is_destroyed()
                    && window.0.logical_parent.get() == Some(root)
                    && window.0.window_type.get() != GdkNativeWindowType::Foreign
            })
            .collect())
    }

    pub(crate) fn lookup_native_window(&self, native_id: u32) -> Option<GdkWindow> {
        self.0
            .windows
            .borrow()
            .get(&native_id)
            .and_then(Weak::upgrade)
            .filter(|window| !window.destroyed.get())
            .map(GdkWindow)
    }

    /// Every live adopted window with its native identity.
    pub(crate) fn pointer_query_sources(&self) -> Vec<(WeakGdkWindow, u32)> {
        self.0
            .windows
            .borrow()
            .iter()
            .filter_map(|(id, weak)| {
                weak.upgrade()
                    .filter(|window| !window.destroyed.get())
                    .map(|window| (WeakGdkWindow(Rc::downgrade(&window)), *id))
            })
            .collect()
    }

    fn parent_from_peer(
        &self,
        peer: X11PeerWindow,
        root: u32,
        scale: ScaleFactor,
    ) -> Result<GdkWindowParent, GdkWindowError> {
        self.ensure_open()?;
        if let Some(window) = self.lookup_native_window(peer.id()) {
            return Ok(GdkWindowParent::Window(window));
        }
        if peer.id() == root {
            if let Some(screen) = self.native_screen(root) {
                return Ok(GdkWindowParent::Root(screen));
            }
        }
        Ok(GdkWindowParent::Peer(GdkWindowPeer {
            display: self.clone(),
            native: peer,
            root,
            scale,
        }))
    }

    async fn resolve_parent(
        &self,
        id: u32,
        root: u32,
        scale: ScaleFactor,
    ) -> Result<GdkWindowParent, GdkWindowError> {
        if let Some(window) = self.lookup_native_window(id) {
            return Ok(GdkWindowParent::Window(window));
        }
        if id == root {
            if let Some(screen) = self.native_screen(root) {
                return Ok(GdkWindowParent::Root(screen));
            }
        }
        let operation = X11DesktopOperation::PeerWindow { id };
        match self.submit(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::PeerWindow(peer)) => {
                self.parent_from_peer(peer, root, scale)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn submit(&self, operation: X11Operation) -> Result<X11OperationResult, GdkWindowError> {
        self.0
            .worker
            .submit(operation)
            .map_err(|error| GdkWindowError::Worker(error.error))?
            .await
            .map_err(GdkWindowError::Worker)
    }

    async fn peer_tree(&self, window: X11PeerWindow) -> Result<X11TreeObservation, GdkWindowError> {
        let operation = X11DesktopOperation::PeerTree { window };
        match self.submit(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::Tree(tree)) if tree.window == window => {
                Ok(tree)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn peer_geometry(
        &self,
        window: X11PeerWindow,
    ) -> Result<X11GeometryObservation, GdkWindowError> {
        let operation = X11DesktopOperation::PeerGeometry { window };
        match self.submit(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::Geometry(native))
                if native.window == window =>
            {
                Ok(native)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub fn worker(&self) -> X11Worker {
        self.0.worker.clone()
    }

    pub async fn adopt_typed(
        &self,
        window: X11Window,
        scale: ScaleFactor,
        kind: GdkNativeWindowType,
    ) -> Result<GdkWindow, GdkWindowError> {
        let window = self.adopt(window, scale).await?;
        window.0.window_type.set(kind);
        if window.is_toplevel_kind() {
            window.connect_toplevel_clock();
            if !window.0.mapped.get() {
                window.set_map_frozen(true)?;
            }
        }
        Ok(window)
    }

    pub(crate) async fn refresh_output_scales(&self) -> Result<(), GdkWindowError> {
        for window in self.registered() {
            if !window.is_destroyed() && window.follows_output_scale() {
                window.refresh_output_scale().await?;
            }
        }
        Ok(())
    }

    pub fn display(&self) -> crate::gdk_desktop::GdkDisplay {
        self.0.display.clone()
    }

    pub fn close(&self) {
        self.0.display.close();
        self.0.worker.request_shutdown();
        self.0.move_resize.borrow_mut().take();
        let owned = std::mem::take(&mut *self.0.owned.borrow_mut());
        drop(owned);
    }

    /// Adopt only after real attribute and tree queries on this worker.
    /// This does not create a native resource or transfer its destruction policy.
    pub async fn adopt(
        &self,
        window: X11Window,
        scale: ScaleFactor,
    ) -> Result<GdkWindow, GdkWindowError> {
        self.ensure_open()?;
        let core = |operation| X11Operation::WindowCore { window, operation };
        let X11OperationResult::WindowCore(X11CoreWindowResult::Attributes(attributes)) = self
            .submit(core(X11CoreWindowOperation::Attributes))
            .await?
        else {
            return Err(GdkWindowError::WrongReply);
        };
        let X11OperationResult::WindowCore(X11CoreWindowResult::Tree(tree)) =
            self.submit(core(X11CoreWindowOperation::Tree)).await?
        else {
            return Err(GdkWindowError::WrongReply);
        };
        self.ensure_open()?;
        let mut windows = self.0.windows.borrow_mut();
        windows.retain(|_, window| window.strong_count() != 0);
        if windows.contains_key(&window.id()) {
            return Err(GdkWindowError::DuplicateWindow);
        }
        if tree
            .parent
            .and_then(|parent| windows.get(&parent.id()).and_then(Weak::upgrade))
            .is_some_and(|parent| parent.destroyed.get())
        {
            return Err(GdkWindowError::Destroyed);
        }
        let mapped = attributes.map_state != X11WindowMapState::Unmapped;
        let parent = tree.parent.map(|parent| parent.id());
        let owner = GdkWindow(Rc::new(GdkWindowInner {
            display: self.clone(),
            native: window,
            native_visual: Cell::new(None),
            input_only: attributes.input_only,
            window_type: Cell::new(GdkNativeWindowType::Toplevel),
            scale: Cell::new(scale),
            scale_epoch: Cell::new(0),
            follow_output_scale: Cell::new(false),
            anchor_placements: Cell::new(0),
            scale_changed: Signal::new(),
            destroyed: Cell::new(false),
            mapped: Cell::new(mapped),
            state_flags: Cell::new(if mapped {
                0
            } else {
                GDK_WINDOW_STATE_WITHDRAWN
            }),
            old_state_flags: Cell::new(0),
            native_retirement_queued: Cell::new(false),
            raster: GdkWindowRaster::default(),
            embedding: crate::gdk_offscreen::GdkEmbeddingState::new(),
            composite: crate::x11::composite::X11CompositeStatus::new(window),
            frame_clock: crate::frame_pacing::GdkFrameClock::new(),
            map_frozen: Cell::new(false),
            events_paused: Cell::new(false),
            user_time_window: Cell::new(None),
            input_shape_specified: Cell::new(None),
            cursor: RefCell::new(None),
            inherited_cursor: RefCell::new(None),
            cursor_epoch: Cell::new(0),
            installed_cursor: RefCell::new(None),
            device_policies: WindowDevicePolicies::default(),
            pass_through: Cell::new(false),
            pass_through_restore: RefCell::new(None),
            fullscreen_mode: Cell::new(GdkFullscreenMode::CurrentMonitor),
            dnd_registered: Cell::new(false),
            focus_on_map: Cell::new(true),
            toplevel_hints: GdkToplevelHints::default(),
            event_compression: Cell::new(true),
            support_multidevice: Cell::new(false),
            queued_events: RefCell::new(std::collections::VecDeque::new()),
            user_data: RefCell::new(None),
            qdata: RefCell::new(Vec::new()),
            filters: Signal::new(),
            events: Signal::new(),
            placement: Signal::new(),
            cursor_notify: Signal::new(),
            event_mask: Cell::new(GdkEventMask::default()),
            applied_selection: Cell::new(None),
            native_parent: Cell::new(parent),
            logical_parent: Cell::new(parent),
            native_position: Cell::new(None),
            foreign_parent: Cell::new(None),
            screen_root: tree.root.id(),
            previous_toplevel_type: Cell::new(None),
            group_leader: RefCell::new(None),
            toplevel_focus: GdkToplevelFocus::default(),
            crossing_idle: Cell::new(false),
        }));
        windows.insert(window.id(), Rc::downgrade(&owner.0));
        let mut registrations = self.0.registration.borrow_mut();
        registrations.retain(|window| window.strong_count() != 0);
        registrations.push(Rc::downgrade(&owner.0));
        Ok(owner)
    }
}

// Nested/reentrant placements keep monitor following suspended until every active placement
// has completed or been canceled. Dropping a future releases its hold as well.
struct GdkWindowAnchorPlacement {
    window: GdkWindow,
}

impl GdkWindowAnchorPlacement {
    fn hold(window: &GdkWindow) -> Result<Self, GdkWindowError> {
        let count = window
            .0
            .anchor_placements
            .get()
            .checked_add(1)
            .ok_or(GdkWindowError::CoordinateRange)?;
        window.0.anchor_placements.set(count);
        Ok(Self {
            window: window.clone(),
        })
    }
}

impl Drop for GdkWindowAnchorPlacement {
    fn drop(&mut self) {
        let placements = &self.window.0.anchor_placements;
        placements.set(placements.get() - 1);
    }
}

struct GdkWindowInner {
    display: GdkWindowDisplay,
    native: X11Window,
    native_visual: Cell<Option<crate::x11::X11Visual>>,
    input_only: bool,
    group_leader: RefCell<Option<GdkWindowGroupLeader>>,
    window_type: Cell<GdkNativeWindowType>,
    scale: Cell<ScaleFactor>,
    scale_epoch: Cell<u64>,
    follow_output_scale: Cell<bool>,
    anchor_placements: Cell<usize>,
    scale_changed: Signal<GdkWindowScaleChange>,
    destroyed: Cell<bool>,
    mapped: Cell<bool>,
    state_flags: Cell<u32>,
    old_state_flags: Cell<u32>,
    native_retirement_queued: Cell<bool>,
    raster: GdkWindowRaster,
    embedding: crate::gdk_offscreen::GdkEmbeddingState,
    composite: crate::x11::composite::X11CompositeStatus,
    frame_clock: crate::frame_pacing::GdkFrameClock,
    // GDK X11 freezes a toplevel's clock from creation until mapped and again while unmapped.
    map_frozen: Cell<bool>,
    // This window's flush-events paused the display's event delivery until resume-events.
    events_paused: Cell<bool>,
    // GDK X11's toplevel focus window, named in _NET_WM_USER_TIME_WINDOW.
    user_time_window: Cell<Option<X11Window>>,
    // None until a SHAPE write establishes whether an explicit input region exists.
    input_shape_specified: Cell<Option<bool>>,
    cursor: RefCell<Option<GdkCursor>>,
    inherited_cursor: RefCell<Option<GdkCursor>>,
    cursor_epoch: Cell<u64>,
    // Keeps the installed native cursor resource alive while the server uses it.
    installed_cursor: RefCell<Option<Rc<crate::gdk_desktop::GdkNativeCursor>>>,
    device_policies: WindowDevicePolicies,
    pass_through: Cell<bool>,
    pass_through_restore: RefCell<Option<GdkWindowInputShape>>,
    fullscreen_mode: Cell<GdkFullscreenMode>,
    dnd_registered: Cell<bool>,
    focus_on_map: Cell<bool>,
    toplevel_hints: GdkToplevelHints,
    event_compression: Cell<bool>,
    support_multidevice: Cell<bool>,
    queued_events: RefCell<std::collections::VecDeque<X11Event>>,
    user_data: RefCell<Option<Rc<dyn Any>>>,
    qdata: RefCell<Vec<(&'static str, Rc<dyn Any>)>>,
    filters: Signal<GdkWindowFilterEvent, Option<GdkWindowFilterResult>>,
    events: Signal<X11Event>,
    placement: Signal<GdkWindowMovedToRect>,
    cursor_notify: Signal<GdkWindow>,
    event_mask: Cell<GdkEventMask>,
    applied_selection: Cell<Option<(X11EventMask, Option<GdkEventMask>)>>,
    native_parent: Cell<Option<u32>>,
    logical_parent: Cell<Option<u32>>,
    // GDK's window x and y: the native position last requested through this window (creation,
    // configure, move or reparent), in parent pixels; None until the toolkit positions it.
    native_position: Cell<Option<(i16, i16)>>,
    // A foreign window this one was reparented into; it is reported as the parent while the
    // logical hierarchy treats the window as a toplevel, as GDK does.
    foreign_parent: Cell<Option<u32>>,
    screen_root: u32,
    previous_toplevel_type: Cell<Option<GdkNativeWindowType>>,
    toplevel_focus: GdkToplevelFocus,
    // GDK's synthesized_crossing_event_id: a geometry-change crossing idle is pending.
    crossing_idle: Cell<bool>,
}

impl Drop for GdkWindowInner {
    fn drop(&mut self) {
        let mut windows = self.display.0.windows.borrow_mut();
        let own = std::ptr::from_ref::<GdkWindowInner>(self);
        if windows
            .get(&self.native.id())
            .is_some_and(|entry| entry.as_ptr() == own)
        {
            windows.remove(&self.native.id());
        }
        drop(windows);
        self.device_policies.cancel_source_task();
        let composited = self.composite.snapshot().enabled || self.composite.has_pending();
        if composited && !self.destroyed.get() {
            let command = self.composite.command(false);
            let operation = X11NativeDesktopOperation::Composite(command);
            let operation = X11DesktopOperation::Native(operation);
            if let Ok(pending) = self
                .display
                .0
                .worker
                .submit(X11Operation::Desktop(operation))
            {
                pending.detach();
            }
        }
        if let Some(context) = self.raster.graphics.take() {
            let _ = self
                .display
                .0
                .worker
                .submit(X11Operation::FreeGraphicsContext(context));
        }
    }
}

/// A committed backing-scale change. Native bounds remain physical pixels; callers that own
/// logical geometry resize separately. Every native descendant is updated before delivery.
#[derive(Clone)]
pub struct GdkWindowScaleChange {
    pub window: GdkWindow,
    pub previous: ScaleFactor,
    pub current: ScaleFactor,
}

#[derive(Clone)]
pub struct GdkWindow(Rc<GdkWindowInner>);

// A peer grants read-only, connection-qualified observations; its scale is the caller's policy.
// No owned-window token, mutation API or destruction policy is manufactured.
#[derive(Clone)]
pub struct GdkWindowPeer {
    display: GdkWindowDisplay,
    native: X11PeerWindow,
    root: u32,
    scale: ScaleFactor,
}

impl GdkWindowPeer {
    pub fn native_peer(&self) -> X11PeerWindow {
        self.native
    }

    pub fn get_display(&self) -> crate::gdk_desktop::GdkDisplay {
        self.display.display()
    }

    pub fn get_scale_factor(&self) -> ScaleFactor {
        self.scale
    }

    pub fn is_root(&self) -> bool {
        self.native.id() == self.root
    }

    pub(crate) fn native_display(&self) -> GdkWindowDisplay {
        self.display.clone()
    }

    /// Observe native geometry, retiring old backing access when the server reports a new size.
    pub async fn get_geometry(&self) -> Result<GdkWindowGeometry, GdkWindowError> {
        self.display.ensure_open()?;
        let native = self.display.peer_geometry(self.native).await?;
        Ok(GdkWindowGeometry::from_native(native, self.scale))
    }

    pub async fn tree(&self) -> Result<X11TreeObservation, GdkWindowError> {
        self.display.ensure_open()?;
        self.display.peer_tree(self.native).await
    }

    pub fn parent_from_tree(
        &self,
        tree: &X11TreeObservation,
    ) -> Result<Option<GdkWindowParent>, GdkWindowError> {
        if tree.window != self.native {
            return Err(GdkWindowError::WrongReply);
        }
        tree.parent
            .map(|parent| {
                self.display
                    .parent_from_peer(parent, tree.root.id(), self.scale)
            })
            .transpose()
    }

    pub async fn get_parent(&self) -> Result<Option<GdkWindowParent>, GdkWindowError> {
        let tree = self.tree().await?;
        self.parent_from_tree(&tree)
    }
}

// Root screens expose their real peer token without granting native resource
// ownership. Logical ancestry must never forge a destroyable root window.
#[derive(Clone)]
pub enum GdkWindowParent {
    Window(GdkWindow),
    Root(GdkNativeScreen),
    Peer(GdkWindowPeer),
}

impl GdkWindowParent {
    pub fn as_window(&self) -> Option<GdkWindow> {
        match self {
            Self::Window(window) => Some(window.clone()),
            Self::Root(_) | Self::Peer(_) => None,
        }
    }

    pub fn native_id(&self) -> u32 {
        match self {
            Self::Window(window) => window.native_window().id(),
            Self::Root(screen) => screen.get_root_window().id(),
            Self::Peer(peer) => peer.native_peer().id(),
        }
    }

    pub fn get_display(&self) -> crate::gdk_desktop::GdkDisplay {
        match self {
            Self::Window(window) => window.get_display(),
            Self::Root(screen) => screen.get_display(),
            Self::Peer(peer) => peer.get_display(),
        }
    }
}

/// One server hop on the path to an ancestor; offsets include borders. Separate replies are
/// not atomic, so the path describes the server as each query observed it.
pub struct GdkWindowAncestrySample {
    pub window: GdkWindowParent,
    pub geometry: Option<GdkWindowGeometry>,
    pub tree: Option<X11TreeObservation>,
    pub parent: Option<GdkWindowParent>,
}

/// The server path from a window toward an ancestor and the accumulated physical offset.
pub struct GdkWindowAncestry {
    pub samples: Vec<GdkWindowAncestrySample>,
    pub offset: [i64; 2],
    pub reached: bool,
}

impl GdkWindow {
    /// Walk server parents until the ancestor or the root; unregistered peers are followed.
    pub async fn observe_native_ancestry(
        &self,
        ancestor: &GdkWindow,
    ) -> Result<GdkWindowAncestry, GdkWindowError> {
        let mut ancestry = GdkWindowAncestry {
            samples: Vec::new(),
            offset: [0; 2],
            reached: false,
        };
        self.live()?;
        ancestor.live()?;
        let display = self.native_display();
        if self.get_display() != ancestor.get_display()
            || !display
                .worker()
                .shares_connection_with(&ancestor.native_display().worker())
        {
            return Ok(ancestry);
        }
        let expected = self.get_scale_factor();
        let mut node = GdkWindowParent::Window(self.clone());
        let mut visited = std::collections::BTreeSet::new();
        loop {
            if node.native_id() == ancestor.native_window().id() {
                ancestry.reached = true;
                return Ok(ancestry);
            }
            if !visited.insert(node.native_id()) {
                return Err(GdkWindowError::WrongReply);
            }
            let (geometry, tree) = match &node {
                GdkWindowParent::Window(window) => {
                    (window.get_geometry().await?, window.tree().await?)
                }
                GdkWindowParent::Peer(peer) if !peer.is_root() => {
                    (peer.get_geometry().await?, peer.tree().await?)
                }
                GdkWindowParent::Root(_) | GdkWindowParent::Peer(_) => return Ok(ancestry),
            };
            let scale = match &node {
                GdkWindowParent::Window(window) => window.get_scale_factor(),
                _ => expected,
            };
            if scale != expected {
                return Err(GdkWindowError::CoordinateScaleMismatch {
                    expected,
                    actual: scale,
                });
            }
            if tree.window != geometry.native.window || tree.root != geometry.native.root {
                return Err(GdkWindowError::WrongReply);
            }
            let parent = tree
                .parent
                .map(|parent| display.parent_from_peer(parent, tree.root.id(), expected))
                .transpose()?;
            ancestry.samples.push(GdkWindowAncestrySample {
                window: node,
                geometry: Some(geometry),
                tree: Some(tree),
                parent: parent.clone(),
            });
            let Some(parent) = parent else {
                return Ok(ancestry);
            };
            let border = i64::from(geometry.native.border_width);
            let native = geometry.native.geometry;
            for (axis, value) in [native.x, native.y].into_iter().enumerate() {
                ancestry.offset[axis] = ancestry.offset[axis]
                    .checked_add(i64::from(value) + border)
                    .ok_or(GdkWindowError::CoordinateRange)?;
            }
            node = parent;
        }
    }
}

#[derive(Clone)]
pub struct WeakGdkWindow(Weak<GdkWindowInner>);

impl WeakGdkWindow {
    pub fn upgrade(&self) -> Option<GdkWindow> {
        self.0.upgrade().map(GdkWindow)
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.0.strong_count() != 0
    }

    pub(crate) fn shares_state_with(&self, other: &Self) -> bool {
        self.0.ptr_eq(&other.0)
    }
}

impl GdkWindow {
    pub(crate) fn shares_object_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn downgrade(&self) -> WeakGdkWindow {
        WeakGdkWindow(Rc::downgrade(&self.0))
    }

    pub fn native_window(&self) -> X11Window {
        self.0.native
    }

    pub fn get_display(&self) -> crate::gdk_desktop::GdkDisplay {
        self.0.display.display()
    }

    pub fn native_display(&self) -> GdkWindowDisplay {
        self.0.display.clone()
    }

    pub fn get_scale_factor(&self) -> ScaleFactor {
        self.0.scale.get()
    }

    /// Screen coordinates share one root scale across monitors; local client pixels use this
    /// window's backing scale. Never derive a root coordinate from a monitor's UI scale.
    pub fn get_root_scale_factor(&self) -> ScaleFactor {
        self.0
            .display
            .native_screen(self.0.screen_root)
            .map_or_else(ScaleFactor::default, |screen| {
                screen.get_root_scale_factor()
            })
    }

    fn position_scale_factor(&self) -> ScaleFactor {
        self.logical_parent_window().map_or_else(
            || self.get_root_scale_factor(),
            |parent| parent.get_scale_factor(),
        )
    }

    // Native drag positions are physical root pixels; monitor geometry uses the shared root
    // scale. Screen-local discovery avoids selecting another X screen's overlapping output.
    pub(crate) fn scale_at_root_point(&self, x: i32, y: i32) -> ScaleFactor {
        let root = self.get_root_scale_factor();
        self.0
            .display
            .native_screen(self.0.screen_root)
            .and_then(|screen| {
                screen
                    .get_monitor_at_point(
                        root.physical_to_logical(i64::from(x)),
                        root.physical_to_logical(i64::from(y)),
                    )
                    .and_then(|index| screen.get_monitor(index))
            })
            .map_or_else(
                || self.get_scale_factor(),
                |monitor| monitor.get_scale_factor(),
            )
    }

    /// Pin this native subtree's backing scale without moving or resizing its resources.
    /// Old paint contexts become invalid and the next frame redraws all pixels. Native monitor
    /// following stops for this window; enable it again with set_follow_output_scale.
    pub fn set_scale_factor(&self, scale: ScaleFactor) -> Result<bool, GdkWindowError> {
        self.live()?;
        self.0.follow_output_scale.set(false);
        self.apply_scale_factor(scale)
    }

    fn apply_scale_factor(&self, scale: ScaleFactor) -> Result<bool, GdkWindowError> {
        self.live()?;
        let mut changes = Vec::new();
        for window in self.0.display.registered() {
            if window.is_destroyed() || window.logical_depth_from(self).is_none() {
                continue;
            }
            let previous = window.get_scale_factor();
            if previous == scale {
                continue;
            }
            window.0.scale.set(scale);
            let epoch = window.0.scale_epoch.get().wrapping_add(1);
            window.0.scale_epoch.set(epoch);
            window.invalidate_raster_backing();
            changes.push((
                GdkWindowScaleChange {
                    window: window.clone(),
                    previous,
                    current: scale,
                },
                epoch,
            ));
        }
        let changed = !changes.is_empty();
        for (change, epoch) in changes {
            if !change.window.is_destroyed() && change.window.0.scale_epoch.get() == epoch {
                let signal = &change.window.0.scale_changed;
                signal.emit_in(
                    &change,
                    &signal.snapshot_ids(),
                    |_, ()| false,
                    || change.window.is_destroyed() || change.window.0.scale_epoch.get() != epoch,
                );
            }
        }
        Ok(changed)
    }

    pub fn connect_scale_changed(
        &self,
        callback: impl Fn(&GdkWindowScaleChange) + 'static,
    ) -> HandlerId {
        self.0.scale_changed.connect(callback)
    }

    pub fn disconnect_scale_changed(&self, handler: HandlerId) -> bool {
        self.0.scale_changed.disconnect(handler)
    }

    /// Opt into native monitor scale selection. Explicitly adopted windows stay pinned by
    /// default; toolkit toplevels enable this after their layout and native adapter are bound.
    pub async fn set_follow_output_scale(&self, enabled: bool) -> Result<(), GdkWindowError> {
        self.live()?;
        self.0.follow_output_scale.set(enabled);
        if enabled {
            self.refresh_output_scale().await?;
        }
        Ok(())
    }

    pub fn follows_output_scale(&self) -> bool {
        self.0.follow_output_scale.get()
    }

    // Owner-selected output policy, such as a popup anchor; explicit scale pins still win.
    pub(crate) fn apply_output_scale(&self, scale: ScaleFactor) -> Result<bool, GdkWindowError> {
        self.live()?;
        if self.follows_output_scale() {
            self.apply_scale_factor(scale)
        } else {
            Ok(false)
        }
    }

    /// Select the monitor with greatest native overlap (nearest when offscreen) and adopt its
    /// scale. This keeps physical bounds fixed; the owning layout applies logical size policy.
    pub async fn refresh_output_scale(&self) -> Result<bool, GdkWindowError> {
        self.live()?;
        // Configure packets from a popup's intermediate resize still describe its old
        // output. Its anchor owns the scale until the final native placement completes.
        if self.0.anchor_placements.get() != 0 {
            return Ok(false);
        }
        let epoch = self.0.scale_epoch.get();
        let following = self.follows_output_scale();
        let Some(desktop) = self.0.display.native_desktop() else {
            return Ok(false);
        };
        let monitor = desktop
            .get_monitor_at_window(self)
            .await
            .map_err(|error| GdkWindowError::NativeDesktop(Box::new(error)))?;
        self.live()?;
        if self.0.scale_epoch.get() != epoch || self.follows_output_scale() != following {
            return Ok(false);
        }
        let Some(monitor) = monitor.filter(|monitor| monitor.is_valid()) else {
            return Ok(false);
        };
        self.0
            .frame_clock
            .set_output_refresh_millihz(monitor.get_refresh_rate())
            .map_err(GdkWindowError::FrameClock)?;
        self.apply_scale_factor(monitor.get_scale_factor())
    }

    pub fn is_destroyed(&self) -> bool {
        self.0.destroyed.get()
    }

    pub fn get_support_multidevice(&self) -> bool {
        !self.is_destroyed() && self.0.support_multidevice.get()
    }

    // The upstream setter changes only awareness; existing pointer positions and
    // event subscriptions stay intact. Destroyed windows ignore writes and read false.
    pub fn set_support_multidevice(&self, enabled: bool) {
        if !self.is_destroyed() {
            self.0.support_multidevice.set(enabled);
        }
    }

    /// Every GdkWindow here owns its native window, as GDK reports even after destruction.
    pub fn has_native(&self) -> bool {
        true
    }

    pub fn ensure_native(&self) -> Result<bool, GdkWindowError> {
        self.live()?;
        Ok(true)
    }

    fn live(&self) -> Result<(), GdkWindowError> {
        if self.is_destroyed() {
            return Err(GdkWindowError::Destroyed);
        }
        self.0.display.ensure_open()
    }

    // Child positions are already in device pixels. Leave foreign and reparented
    // windows to the server, which owns their actual placement.
    fn child_position(&self) -> Option<[i64; 2]> {
        if self.is_toplevel_kind()
            || self.0.foreign_parent.get().is_some()
            || self.0.native_parent.get() != self.0.logical_parent.get()
        {
            return None;
        }
        let (x, y) = self.0.native_position.get()?;
        Some([i64::from(x), i64::from(y)])
    }

    pub(crate) async fn damage_position(&self) -> Result<[i64; 2], GdkWindowError> {
        if let Some(position) = self.child_position() {
            return Ok(position);
        }
        let geometry = self.get_geometry().await?.native;
        let border = i64::from(geometry.border_width);
        Ok([
            i64::from(geometry.geometry.x) + border,
            i64::from(geometry.geometry.y) + border,
        ])
    }

    pub(crate) async fn drawing_offset_to(
        &self,
        ancestor: &Self,
    ) -> Result<Option<[i64; 2]>, GdkWindowError> {
        let mut node = self.clone();
        let mut offset = [0, 0];
        while !node.shares_object_with(ancestor) {
            let (Some([x, y]), Some(parent)) =
                (node.child_position(), node.logical_parent_window())
            else {
                let observed = self.observe_native_ancestry(ancestor).await?;
                return Ok(observed.reached.then_some(observed.offset));
            };
            if node.get_scale_factor() != ancestor.get_scale_factor() {
                return Err(GdkWindowError::CoordinateScaleMismatch {
                    expected: ancestor.get_scale_factor(),
                    actual: node.get_scale_factor(),
                });
            }
            offset[0] += x;
            offset[1] += y;
            node = parent;
        }
        Ok(Some(offset))
    }

    pub(crate) fn logical_parent_window(&self) -> Option<GdkWindow> {
        self.0
            .logical_parent
            .get()
            .and_then(|id| self.0.display.lookup_native_window(id))
    }

    async fn execute(&self, operation: X11Operation) -> Result<X11OperationResult, GdkWindowError> {
        self.live()?;
        let own = |window: &X11Window| window.id() == self.native_window().id();
        let mapping = match &operation {
            X11Operation::Map(window) if own(window) => Some(true),
            X11Operation::WindowCore {
                window,
                operation: X11CoreWindowOperation::Unmap,
            } if own(window) => Some(false),
            X11Operation::Desktop(X11DesktopOperation::Native(
                X11NativeDesktopOperation::Withdraw { window, .. },
            )) if own(window) => Some(false),
            _ => None,
        };
        let child_change = mapping.is_some()
            || matches!(&operation, X11Operation::Configure { window, .. } if own(window))
            || matches!(
                &operation,
                X11Operation::WindowCore {
                    window,
                    operation: X11CoreWindowOperation::Move { .. }
                        | X11CoreWindowOperation::Resize { .. }
                        | X11CoreWindowOperation::Reparent { .. },
                } if own(window)
            );
        let position = match &operation {
            X11Operation::Configure { window, geometry } if own(window) => {
                Some((geometry.x, geometry.y))
            }
            X11Operation::WindowCore {
                window,
                operation:
                    X11CoreWindowOperation::Move { x, y }
                    | X11CoreWindowOperation::Reparent { x, y, .. },
            } if own(window) => Some((*x, *y)),
            _ => None,
        };
        let size = match &operation {
            X11Operation::Configure { window, geometry } if own(window) => {
                Some((geometry.width, geometry.height))
            }
            X11Operation::WindowCore {
                window,
                operation: X11CoreWindowOperation::Resize { width, height },
            } if own(window) => Some((*width, *height)),
            _ => None,
        };
        let pending = self
            .0
            .display
            .0
            .worker
            .submit(operation)
            .map_err(|error| GdkWindowError::Worker(error.error))?;
        if let Some((width, height)) = size {
            let known = self.0.raster.backing_dimensions.get().or_else(|| {
                self.0
                    .raster
                    .surface
                    .borrow()
                    .as_ref()
                    .map(|surface| surface.borrow().dimensions())
            });
            let unchanged = known.is_some_and(|dimensions| {
                dimensions.width() == u32::from(width)
                    && dimensions.height() == u32::from(height)
            });
            if !unchanged {
                self.invalidate_raster_backing();
                if !self.is_toplevel_kind() {
                    if let Ok(dimensions) =
                        PixelDimensions::new(u32::from(width), u32::from(height))
                    {
                        self.0.raster.backing_dimensions.set(Some(dimensions));
                    }
                }
            }
        }
        if position.is_some() {
            self.0.native_position.set(position);
        }
        if child_change {
            Self::queue_parent_pass_through(self.logical_parent_window());
        }
        let Some(mapped) = mapping else {
            return pending.await.map_err(GdkWindowError::Worker);
        };
        self.0.mapped.set(mapped);
        // HexTk thaws when the map request commits: native events are not always translated.
        let clock = if self.is_toplevel_kind() {
            self.set_map_frozen(!mapped)
        } else {
            Ok(())
        };
        let state = self.0.state_flags.get();
        self.0.state_flags.set(if mapped {
            state & !GDK_WINDOW_STATE_WITHDRAWN
        } else {
            state | GDK_WINDOW_STATE_WITHDRAWN
        });
        // Once logical mapping commits, dropping the waiter must not cancel the native write.
        let result = pending.detach().await.map_err(GdkWindowError::Worker);
        clock.and(result)
    }

    async fn core(
        &self,
        operation: X11CoreWindowOperation,
    ) -> Result<X11CoreWindowResult, GdkWindowError> {
        let window = self.native_window();
        match self
            .execute(X11Operation::WindowCore { window, operation })
            .await?
        {
            X11OperationResult::WindowCore(reply) => Ok(reply),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn sent(&self, operation: X11CoreWindowOperation) -> Result<X11Request, GdkWindowError> {
        match self.core(operation).await? {
            X11CoreWindowResult::Sent(request) => Ok(request),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn show_unraised(&self) -> Result<X11Request, GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child && self.is_logically_mapped() {
            if let Some(request) = self.0.raster.last_map_request.get() {
                return Ok(request);
            }
        }
        let first_map = !self.is_logically_mapped() && self.is_toplevel_kind();
        if first_map {
            self.publish_initial_hints().await?;
        }
        self.synchronize_group_hint().await?;
        self.synchronize_focus_on_map().await?;
        if first_map {
            // GDK's show: WITHDRAWN clears at once, and a WM without _NET_WM_STATE_FOCUSED
            // leaves the focus to the client, which then counts as focused.
            let focused = if self
                .window_manager_supports(b"_NET_WM_STATE_FOCUSED")
                .await?
            {
                0
            } else {
                GDK_WINDOW_STATE_FOCUSED
            };
            self.synthesize_mapping_state(GDK_WINDOW_STATE_WITHDRAWN, focused)?;
        }
        let request = match self
            .execute(X11Operation::Map(self.native_window()))
            .await?
        {
            X11OperationResult::Mapped(request) => request,
            _ => return Err(GdkWindowError::WrongReply),
        };
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            self.0.raster.last_map_request.set(Some(request));
        }
        if self.get_fullscreen_mode() == GdkFullscreenMode::AllMonitors {
            self.apply_fullscreen_mode().await?;
        }
        Ok(request)
    }

    pub async fn show(&self) -> Result<(), GdkWindowError> {
        self.show_unraised().await?;
        self.raise().await?;
        Ok(())
    }

    pub async fn hide(&self) -> Result<X11Request, GdkWindowError> {
        if self.0.window_type.get() == GdkNativeWindowType::Child
            && !self.is_destroyed()
            && !self.is_logically_mapped()
        {
            if let Some(request) = self.0.raster.last_unmap_request.get() {
                return Ok(request);
            }
        }
        if !self.is_destroyed() {
            self.get_display()
                .end_window_grabs_on_hide(&self.downgrade());
        }
        self.synthesize_withdrawn()?;
        let request = self.sent(X11CoreWindowOperation::Unmap).await?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            self.0.raster.last_unmap_request.set(Some(request));
        }
        Ok(request)
    }

    fn is_toplevel_kind(&self) -> bool {
        matches!(
            self.0.window_type.get(),
            GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
        )
    }

    pub(crate) fn is_child_kind(&self) -> bool {
        self.0.window_type.get() == GdkNativeWindowType::Child
    }

    // GDK's hide and withdraw of a mapped toplevel set WITHDRAWN with one window-state event
    // before the unmap; children change their flag silently when the unmap is sent.
    fn synthesize_withdrawn(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.is_toplevel_kind() && self.is_logically_mapped() {
            self.synthesize_mapping_state(0, GDK_WINDOW_STATE_WITHDRAWN)?;
        }
        Ok(())
    }

    // As synthesize_client_state, for the window's own show or hide (children keep their map).
    fn synthesize_mapping_state(&self, unset: u32, set: u32) -> Result<(), GdkWindowError> {
        let queues = self
            .0
            .display
            .native_desktop()
            .and_then(|display| display.bound_event_queues());
        if let Some(queues) = queues {
            return queues.synthesize_mapping_state(self, unset, set);
        }
        let before = self.0.state_flags.get();
        let after = (before | set) & !unset;
        if after != before {
            self.commit_synthesized_state(after, before);
        }
        Ok(())
    }

    // Mapping ownership is narrower than window ownership; this does not destroy the window, and
    // the caller must serialize retirement before a replacement map/grab.
    pub(crate) fn hide_queued(
        &self,
    ) -> Result<Option<crate::x11_worker::X11DetachedOperation>, GdkWindowError> {
        if self.is_destroyed() {
            return Ok(None);
        }
        self.live()?;
        self.get_display()
            .end_window_grabs_on_hide(&self.downgrade());
        self.native_display()
            .worker()
            .retire_window_mapping(self.native_window())
            .map(Some)
            .map_err(GdkWindowError::Worker)
    }

    pub async fn withdraw(&self) -> Result<(), GdkWindowError> {
        self.synthesize_withdrawn()?;
        match self
            .shape_operation(X11NativeDesktopOperation::Withdraw {
                window: self.native_window(),
                notify_root: self.0.window_type.get() == GdkNativeWindowType::Toplevel,
            })
            .await?
        {
            X11NativeDesktopResult::Done => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn raise(&self) -> Result<X11Request, GdkWindowError> {
        self.restack(None, true).await
    }

    pub async fn lower(&self) -> Result<X11Request, GdkWindowError> {
        self.restack(None, false).await
    }

    pub async fn restack(
        &self,
        sibling: Option<&GdkWindow>,
        above: bool,
    ) -> Result<X11Request, GdkWindowError> {
        self.live()?;
        let native_sibling = match sibling {
            Some(sibling) => {
                if !Rc::ptr_eq(&self.0.display.0, &sibling.0.display.0) {
                    return Err(GdkWindowError::WrongDisplay);
                }
                if Rc::ptr_eq(&self.0, &sibling.0)
                    || self.0.logical_parent.get() != sibling.0.logical_parent.get()
                {
                    return Err(GdkWindowError::WrongWindowType);
                }
                Some(sibling.get_geometry().await?.native.window)
            }
            None => None,
        };
        self.live()?;
        self.order_logical_window(sibling, above);
        let mode = if above {
            X11StackMode::Above
        } else {
            X11StackMode::Below
        };
        self.sent(X11CoreWindowOperation::Stack {
            sibling: native_sibling,
            mode,
        })
        .await
    }

    /// Logical depth below the ancestor, or None when it is not a logical ancestor.
    fn logical_depth_from(&self, ancestor: &GdkWindow) -> Option<usize> {
        let mut current = self.clone();
        let mut depth = 0;
        loop {
            if Rc::ptr_eq(&current.0, &ancestor.0) {
                return Some(depth);
            }
            let parent = current.0.logical_parent.get()?;
            let parent = current
                .0
                .display
                .0
                .windows
                .borrow()
                .get(&parent)?
                .upgrade()?;
            current = GdkWindow(parent);
            depth += 1;
        }
    }

    // GDK's destroy hierarchy: the subtree becomes destroyed and withdrawn and drops filters,
    // cursors, paint, update area, background, clock work, grabs, device policies and groups.
    fn retire_logical_subtree(&self) {
        let retired: Vec<_> = self
            .0
            .display
            .registered()
            .into_iter()
            .filter(|window| window.logical_depth_from(self).is_some())
            .collect();
        for window in &retired {
            window.0.destroyed.set(true);
        }
        let retired_owned: Vec<_> = {
            let mut owned = self.0.display.0.owned.borrow_mut();
            let (gone, kept) = std::mem::take(&mut *owned)
                .into_iter()
                .partition(|window: &GdkWindow| window.is_destroyed());
            *owned = kept;
            gone
        };
        drop(retired_owned);
        for window in retired {
            window.0.logical_parent.set(None);
            window.0.mapped.set(false);
            let state = window.0.state_flags.get();
            window.0.old_state_flags.set(state);
            window.0.state_flags.set(state | GDK_WINDOW_STATE_WITHDRAWN);
            window.0.filters.disconnect_all();
            window.0.scale_changed.disconnect_all();
            window.0.frame_clock.dispose();
            let paint = window.0.raster.current.borrow_mut().take();
            if let Some(context) = paint.as_ref().and_then(WeakGdkDrawingContext::upgrade) {
                context.abort();
            }
            *window.0.raster.dirty.borrow_mut() = GdkWindowRegion::default();
            window.0.raster.full_damage.set(false);
            window.0.raster.background.borrow_mut().take();
            window.0.cursor.borrow_mut().take();
            window.0.inherited_cursor.borrow_mut().take();
            window.0.device_policies.cursors.borrow_mut().clear();
            window.0.device_policies.events.borrow_mut().clear();
            window.0.installed_cursor.borrow_mut().take();
            window
                .get_display()
                .retire_window_grabs(&window.downgrade());
            let policies = &window.0.device_policies;
            policies.cancel_source_task();
            policies.source_context.borrow_mut().take();
            policies.source_pending.borrow_mut().clear();
            policies.manager.borrow_mut().take();
            window.0.group_leader.borrow_mut().take();
        }
    }

    pub fn destroy_queued(
        &self,
    ) -> Result<Option<crate::x11_worker::X11DetachedOperation>, GdkWindowError> {
        if self.0.native_retirement_queued.get() {
            return Ok(None);
        }
        self.0.raster.gpu.borrow_mut().take();
        self.retire_logical_subtree();
        if let Some(focus) = self.0.user_time_window.take() {
            drop(self.0.display.0.worker.retire_window(focus));
        }
        let future = self
            .0
            .display
            .0
            .worker
            .retire_window(self.native_window())
            .map_err(GdkWindowError::Worker)?;
        self.0.native_retirement_queued.set(true);
        Ok(Some(future))
    }

    /// A mapped child first damages its rectangle in the parent. Foreign windows are unmapped,
    /// reparented to the root and sent WM_DELETE_WINDOW instead of being destroyed.
    pub async fn destroy(&self) -> Result<Option<X11Request>, GdkWindowError> {
        if self.0.native_retirement_queued.get() || self.is_destroyed() {
            return Ok(None);
        }
        // A failed observation of the vanishing child leaves the parent as it is.
        if self.0.mapped.get() {
            self.invalidate_in_parent().await.ok();
        }
        if self.0.window_type.get() == GdkNativeWindowType::Foreign {
            return self.destroy_foreign().await.map(Some);
        }
        let parent = self.logical_parent_window();
        let Some(operation) = self.destroy_queued()? else {
            return Ok(None);
        };
        Self::queue_parent_pass_through(parent);
        match operation.await.map_err(GdkWindowError::Worker)? {
            X11OperationResult::Destroyed(request) => Ok(Some(request)),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn destroy_foreign(&self) -> Result<X11Request, GdkWindowError> {
        let root = self.tree().await?.root;
        self.hide().await?;
        self.sent(X11CoreWindowOperation::Reparent {
            parent: root,
            x: 0,
            y: 0,
        })
        .await?;
        self.0.raster.gpu.borrow_mut().take();
        self.0.native_retirement_queued.set(true);
        self.retire_logical_subtree();
        self.0.native_parent.set(Some(root.id()));
        let window = self.native_window();
        let operation = X11Operation::DeleteWindowMessage(window);
        match self.0.display.submit(operation).await? {
            X11OperationResult::DeleteWindowSent(request) => Ok(request),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// GDK's invalidate_in_parent: damage the part of the parent this child covers.
    async fn invalidate_in_parent(&self) -> Result<(), GdkWindowError> {
        let Some(parent) = self.logical_parent_window() else {
            return Ok(());
        };
        if parent.is_destroyed() {
            return Ok(());
        }
        let child = self.get_geometry().await?.native;
        let border = i64::from(child.border_width);
        let area = PixelRect::new(
            i64::from(child.geometry.x) + border,
            i64::from(child.geometry.y) + border,
            u32::from(child.geometry.width),
            u32::from(child.geometry.height),
        )
        .map_err(|_| GdkWindowError::CoordinateRange)?;
        let bounds = parent.get_geometry().await?.native_bounds()?;
        if let Some(area) = bounds.intersection(area) {
            parent.invalidate_local_region(&GdkWindowRegion::new([area]))?;
        }
        Ok(())
    }

    pub async fn synchronize(&self) -> Result<crate::x11::X11SyncReport, GdkWindowError> {
        match self.execute(X11Operation::Synchronize).await? {
            X11OperationResult::Synchronized(report) => Ok(report),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// GTK3's deprecated window flush is intentionally a no-op; synchronize is
    /// the explicit stronger native barrier.
    pub fn flush(&self) {}

    /// gdk_window_focus: ask the window manager with _NET_ACTIVE_WINDOW when it supports it,
    /// otherwise raise the window and set the input focus directly.
    pub async fn focus(&self, time: X11FocusTime) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        if self.window_manager_supports(b"_NET_ACTIVE_WINDOW").await?
            && self.control(X11WindowControl::Activate { time }).await?
        {
            return Ok(());
        }
        self.raise().await?;
        self.set_input_focus(time).await
    }

    // XSetInputFocus with RevertToParent, as GDK answers WM_TAKE_FOCUS.
    async fn set_input_focus(&self, time: X11FocusTime) -> Result<(), GdkWindowError> {
        match self
            .execute(X11Operation::SetInputFocus {
                destination: X11FocusDestination::Owned(self.native_window()),
                revert_to: X11FocusRevert::Parent,
                time,
            })
            .await?
        {
            X11OperationResult::InputFocusSent(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn get_geometry(&self) -> Result<GdkWindowGeometry, GdkWindowError> {
        let backing_epoch = self.0.raster.backing_epoch.get();
        match self.core(X11CoreWindowOperation::Geometry).await? {
            X11CoreWindowResult::Geometry(native) => {
                if self.0.raster.backing_epoch.get() == backing_epoch {
                    self.observe_raster_size(native.geometry.width, native.geometry.height);
                }
                let mut geometry = GdkWindowGeometry::from_native(native, self.get_scale_factor());
                let border = i64::from(geometry.native.border_width);
                let scale = self.position_scale_factor();
                geometry.x =
                    scale.physical_to_logical(i64::from(geometry.native.geometry.x) + border);
                geometry.y =
                    scale.physical_to_logical(i64::from(geometry.native.geometry.y) + border);
                Ok(geometry)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn get_screen(&self) -> Result<crate::x11::X11Screen, GdkWindowError> {
        match self.core(X11CoreWindowOperation::Screen).await? {
            X11CoreWindowResult::Screen(screen) => Ok(screen),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub(crate) async fn gl_visual_config(
        &self,
    ) -> Result<crate::x11::X11GlxVisualConfig, GdkWindowError> {
        match self.core(X11CoreWindowOperation::GlxVisualConfig).await? {
            X11CoreWindowResult::GlxVisualConfig(config) => Ok(config),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn get_visual(&self) -> Result<crate::x11::X11Visual, GdkWindowError> {
        self.live()?;
        if let Some(visual) = self.0.native_visual.get() {
            return Ok(visual);
        }
        match self.core(X11CoreWindowOperation::Visual).await? {
            X11CoreWindowResult::Visual(visual) => {
                self.0.native_visual.set(Some(visual));
                Ok(visual)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// GDK keeps a toplevel's position in root coordinates (it translates configure events), so a
    /// toplevel inside a window-manager frame reports its client origin, not its frame offset.
    pub async fn get_position(&self) -> Result<(f64, f64), GdkWindowError> {
        let toplevel = matches!(
            self.0.window_type.get(),
            GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
        );
        if toplevel && self.embedding_at_root() {
            let origin = self.get_origin().await?;
            return Ok((origin.x, origin.y));
        }
        let geometry = self.get_geometry().await?;
        Ok((geometry.x, geometry.y))
    }

    pub async fn get_width(&self) -> Result<f64, GdkWindowError> {
        Ok(self.get_geometry().await?.width)
    }

    pub async fn get_height(&self) -> Result<f64, GdkWindowError> {
        Ok(self.get_geometry().await?.height)
    }

    pub async fn attributes(&self) -> Result<X11WindowAttributes, GdkWindowError> {
        match self.core(X11CoreWindowOperation::Attributes).await? {
            X11CoreWindowResult::Attributes(attributes) => Ok(attributes),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn is_input_only(&self) -> Result<bool, GdkWindowError> {
        Ok(self.attributes().await?.input_only)
    }

    pub async fn is_viewable(&self) -> Result<bool, GdkWindowError> {
        self.is_logically_viewable()
    }

    // GTK viewability stops at toolkit toplevels and treats foreign ancestors
    // as viewable. A WM frame's server map state is a different observation.
    pub fn is_logically_viewable(&self) -> Result<bool, GdkWindowError> {
        if self.0.display.0.display.is_closed() {
            return Ok(false);
        }
        let mut current = self.clone();
        loop {
            if current.is_destroyed() {
                return Ok(false);
            }
            let kind = current.0.window_type.get();
            if kind == GdkNativeWindowType::Foreign {
                return Ok(true);
            }
            if !current.0.mapped.get() {
                return Ok(false);
            }
            let Some(parent) = current.0.logical_parent.get() else {
                return if kind == GdkNativeWindowType::Child {
                    Err(GdkWindowError::UnknownLogicalParent)
                } else {
                    Ok(true)
                };
            };
            if parent == current.0.screen_root {
                return Ok(true);
            }
            match current.0.display.lookup_native_window(parent) {
                Some(parent) => current = parent,
                None if kind != GdkNativeWindowType::Child => return Ok(true),
                None => return Err(GdkWindowError::UnknownLogicalParent),
            }
        }
    }

    pub async fn is_visible(&self) -> Result<bool, GdkWindowError> {
        Ok(!self.is_destroyed() && !self.0.display.0.display.is_closed() && self.0.mapped.get())
    }

    // Newly adopted toolkit windows start with no logical selection. The raw
    // X11 mask can include routing interests and remains a separate observation.
    pub fn get_events(&self) -> GdkEventMask {
        if self.is_destroyed() {
            GdkEventMask::default()
        } else {
            self.0.event_mask.get()
        }
    }

    /// Store the logical mask and select its native core events with GDK's routing interests.
    pub async fn set_events(&self, events: GdkEventMask) -> Result<(), GdkWindowError> {
        self.apply_event_mask(events, false).await
    }

    pub(crate) async fn merge_event_mask(
        &self,
        events: GdkEventMask,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        let current = self.get_events();
        let merged = current.union(events);
        // X11 retains subscriptions on unmap. Remapping an unchanged child
        // needs neither a server mask query nor another XI2 selection.
        if self.0.window_type.get() == GdkNativeWindowType::Child
            && merged == current
            && !merged.contains(GdkEventMask::POINTER_MOTION_HINT)
            && self.0.applied_selection.get() == Some(self.native_selection(merged))
        {
            return Ok(());
        }
        self.apply_event_mask(merged, true).await
    }

    /// This client's raw server selection, including routing interests outside the logical mask.
    pub async fn get_native_events(&self) -> Result<X11EventMask, GdkWindowError> {
        X11EventMask::from_bits(self.attributes().await?.your_event_mask)
            .map_err(GdkWindowError::Native)
    }

    pub async fn set_native_events(
        &self,
        events: X11EventMask,
    ) -> Result<X11Request, GdkWindowError> {
        self.0.applied_selection.set(None);
        self.sent(X11CoreWindowOperation::SetEvents(events)).await
    }

    pub async fn tree(&self) -> Result<X11TreeObservation, GdkWindowError> {
        match self.core(X11CoreWindowOperation::Tree).await? {
            X11CoreWindowResult::Tree(tree) => {
                self.0
                    .native_parent
                    .set(tree.parent.map(|parent| parent.id()));
                Ok(tree)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Live logical children, topmost first.
    pub async fn get_children(&self) -> Result<Vec<GdkWindow>, GdkWindowError> {
        if self.is_destroyed() {
            return Ok(Vec::new());
        }
        self.live()?;
        let id = self.native_window().id();
        Ok(self
            .0
            .display
            .registered()
            .into_iter()
            .rev()
            .filter(|child| !child.is_destroyed() && child.0.logical_parent.get() == Some(id))
            .collect())
    }

    pub async fn get_children_with_user_data(
        &self,
        data: Option<&Rc<dyn Any>>,
    ) -> Result<Vec<GdkWindow>, GdkWindowError> {
        Ok(self
            .get_children()
            .await?
            .into_iter()
            .rev()
            .filter(|window| match (window.get_user_data().as_ref(), data) {
                (None, None) => true,
                (Some(a), Some(b)) => Rc::ptr_eq(a, b),
                _ => false,
            })
            .collect())
    }

    pub async fn get_parent(&self) -> Result<Option<GdkWindowParent>, GdkWindowError> {
        if self.is_destroyed() {
            return Ok(None);
        }
        self.live()?;
        let logical = self.0.logical_parent.get();
        let Some(parent) = self.0.foreign_parent.get().or(logical) else {
            return Ok(None);
        };
        self.0
            .display
            .resolve_parent(parent, self.0.screen_root, self.get_scale_factor())
            .await
            .map(Some)
    }

    pub async fn get_native_parent(&self) -> Result<Option<GdkWindow>, GdkWindowError> {
        let tree = self.tree().await?;
        Ok(tree
            .parent
            .and_then(|parent| self.0.display.lookup_native_window(parent.id())))
    }

    fn logical_toplevel(&self) -> Result<GdkWindow, GdkWindowError> {
        let mut current = self.clone();
        loop {
            if current.is_destroyed()
                || current.0.window_type.get() != GdkNativeWindowType::Child
                || current.0.logical_parent.get() == Some(current.0.screen_root)
            {
                return Ok(current);
            }
            let parent = current
                .0
                .logical_parent
                .get()
                .ok_or(GdkWindowError::UnknownLogicalParent)?;
            current = current
                .0
                .display
                .lookup_native_window(parent)
                .ok_or(GdkWindowError::UnknownLogicalParent)?;
        }
    }

    /// GDK's window x and y: the logical offset in the logical parent last requested here;
    /// None for a window this toolkit never positioned (adopted, foreign) or a destroyed one.
    pub(crate) fn logical_position(&self) -> Option<(f64, f64)> {
        if self.is_destroyed() {
            return None;
        }
        let (x, y) = self.0.native_position.get()?;
        let scale = self.position_scale_factor();
        let x = native_logical_float(scale, f64::from(x)).ok()?;
        let y = native_logical_float(scale, f64::from(y)).ok()?;
        Some((x, y))
    }

    /// The toolkit toplevel that receives native grabs for this window.
    pub(crate) fn native_grab_target(&self) -> Result<GdkWindow, GdkWindowError> {
        self.live()?;
        let target = self.logical_toplevel()?;
        target.live()?;
        Ok(target)
    }

    pub async fn get_toplevel(&self) -> Result<GdkWindow, GdkWindowError> {
        self.logical_toplevel()
    }

    pub async fn get_frame_clock(
        &self,
    ) -> Result<Option<crate::frame_pacing::GdkFrameClock>, GdkWindowError> {
        self.frame_clock_snapshot()
    }

    pub(crate) fn frame_clock_snapshot(
        &self,
    ) -> Result<Option<crate::frame_pacing::GdkFrameClock>, GdkWindowError> {
        let toplevel = self.logical_toplevel()?;
        if toplevel.is_destroyed() || toplevel.0.window_type.get() == GdkNativeWindowType::Foreign {
            return Ok(None);
        }
        toplevel.live()?;
        Ok(Some(toplevel.0.frame_clock.clone()))
    }

    /// True when a due frame ran.
    pub async fn drive_frame_clock(&self) -> Result<bool, GdkWindowError> {
        match self.get_frame_clock().await? {
            Some(clock) => clock.drive().map_err(GdkWindowError::FrameClock),
            None => Ok(false),
        }
    }

    pub async fn get_effective_toplevel(&self) -> Result<GdkWindow, GdkWindowError> {
        use crate::gdk_offscreen::{GdkEffectiveWindow, GdkEmbedder, GdkOffscreenError};

        match self.embedding().get_effective_toplevel().await {
            Ok(GdkEffectiveWindow::Window(GdkEmbedder::Native(window))) => Ok(window),
            Ok(_) => Err(GdkWindowError::WrongReply),
            Err(GdkOffscreenError::Native(error)) => Err(error),
            Err(error) => Err(GdkWindowError::EffectiveTopology(Box::new(error))),
        }
    }

    pub async fn get_effective_parent(&self) -> Result<Option<GdkWindowParent>, GdkWindowError> {
        self.get_parent().await
    }

    pub async fn get_pointer(&self) -> Result<GdkWindowPointer, GdkWindowError> {
        let display = self
            .native_display()
            .native_desktop()
            .ok_or(GdkWindowError::UnboundNativeDisplay)?;
        let pointer = display
            .get_default_seat()
            .and_then(|seat| seat.get_pointer())
            .ok_or(GdkWindowError::UnboundCorePointer)?;
        let device = self.get_device_position_double(&pointer).await?.pointer;
        Ok(GdkWindowPointer {
            x: device.x,
            y: device.y,
            root_x: device.root_x,
            root_y: device.root_y,
            device,
        })
    }

    pub(crate) fn event_device_manager(&self) -> Option<crate::gdk_device::GdkDeviceManager> {
        self.0
            .display
            .0
            .core_pointer
            .as_ref()
            .and_then(GdkDevice::get_device_manager)
    }

    /// Only the display's original core pointer drives core protocol pointer operations.
    fn validate_core_pointer(&self, device: &GdkDevice) -> Result<(), GdkWindowError> {
        self.live()?;
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        if device.is_retired() {
            return Err(GdkWindowError::Device(
                crate::gdk_device::GdkDeviceError::Retired,
            ));
        }
        let original = self
            .0
            .display
            .0
            .core_pointer
            .as_ref()
            .ok_or(GdkWindowError::UnboundCorePointer)?;
        if original != device || !device.core_pair_authority() {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        Ok(())
    }

    fn core_pointer(&self) -> Result<&GdkDevice, GdkWindowError> {
        self.0
            .display
            .0
            .core_pointer
            .as_ref()
            .ok_or(GdkWindowError::UnboundCorePointer)
    }

    pub async fn get_device_position_double(
        &self,
        device: &GdkDevice,
    ) -> Result<GdkWindowDevicePosition, GdkWindowError> {
        let display = self
            .native_display()
            .native_desktop()
            .ok_or(GdkWindowError::UnboundNativeDisplay)?;
        let hint_error = |error| GdkWindowError::MotionHints(Rc::new(error));
        let hints = display.motion_hints().map_err(hint_error)?;
        let _rearm = hints.begin_rearm(device).map_err(hint_error)?;
        let pointer = device
            .query_window_pointer(self)
            .await
            .map_err(|error| GdkWindowError::DeviceQuery(Rc::new(error)))?;
        hints
            .enable_for_window_after_query(self, device, pointer.request_sequence())
            .await
            .map_err(hint_error)?;
        let window = pointer
            .child
            .filter(|_| pointer.same_screen)
            .and_then(|child| self.0.display.lookup_native_window(child.id()))
            .filter(|window| window.0.logical_parent.get() == Some(self.native_window().id()));
        Ok(GdkWindowDevicePosition {
            device: device.clone(),
            pointer,
            window,
        })
    }

    pub async fn get_device_position(
        &self,
        device: &GdkDevice,
    ) -> Result<GdkWindowDevicePositionInteger, GdkWindowError> {
        let observation = self.get_device_position_double(device).await?;
        let integer = |value: f64| {
            let value = value.round();
            if value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX) {
                Ok(value as i32)
            } else {
                Err(GdkWindowError::CoordinateRange)
            }
        };
        Ok(GdkWindowDevicePositionInteger {
            x: integer(observation.pointer.x)?,
            y: integer(observation.pointer.y)?,
            observation,
        })
    }

    pub async fn begin_move_drag_for_device(
        &self,
        device: &GdkDevice,
        root_x: f64,
        root_y: f64,
        button: u8,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        self.validate_drag_device(device)?;
        if self.0.window_type.get() != GdkNativeWindowType::Toplevel {
            return Err(GdkWindowError::WrongWindowType);
        }
        self.move_drag(device, root_x, root_y, button, time).await
    }

    pub async fn begin_resize_drag_for_device(
        &self,
        device: &GdkDevice,
        direction: crate::x11::X11ResizeEdge,
        button: u8,
        root_x: f64,
        root_y: f64,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        self.validate_drag_device(device)?;
        if self.0.window_type.get() != GdkNativeWindowType::Toplevel {
            return Err(GdkWindowError::WrongWindowType);
        }
        self.resize_drag(device, direction, button, root_x, root_y, time)
            .await
    }

    // GDK takes any device: the drag ungrabs and grabs the device's seat, as GDK's
    // wmspec_moveresize and create_moveresize_window do.
    fn validate_drag_device(&self, device: &GdkDevice) -> Result<(), GdkWindowError> {
        self.live()?;
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        if device.is_retired() {
            return Err(GdkWindowError::Device(
                crate::gdk_device::GdkDeviceError::Retired,
            ));
        }
        Ok(())
    }

    async fn coordinates(&self, x: f64, y: f64) -> Result<GdkWindowPoint, GdkWindowError> {
        let scale = self.get_scale_factor();
        let x = native_coordinate(scale, x)?;
        let y = native_coordinate(scale, y)?;
        let destination = None;
        let result: X11CoordinateObservation = match self
            .core(X11CoreWindowOperation::Translate { destination, x, y })
            .await?
        {
            X11CoreWindowResult::Coordinates(point) => point,
            _ => return Err(GdkWindowError::WrongReply),
        };
        let root_scale = self.get_root_scale_factor();
        Ok(GdkWindowPoint {
            native_x: result.x,
            native_y: result.y,
            x: root_scale.physical_to_logical(i64::from(result.x)),
            y: root_scale.physical_to_logical(i64::from(result.y)),
            child: result.child,
            same_screen: result.same_screen,
            request: result.request,
        })
    }

    pub async fn get_origin(&self) -> Result<GdkWindowPoint, GdkWindowError> {
        self.coordinates(0.0, 0.0).await
    }

    pub async fn get_root_coords(&self, x: f64, y: f64) -> Result<GdkWindowPoint, GdkWindowError> {
        self.coordinates(x, y).await
    }

    pub async fn move_resize(
        &self,
        x: f64,
        y: f64,
        width: f64,
        height: f64,
    ) -> Result<X11Request, GdkWindowError> {
        let scale = self.get_scale_factor();
        let position_scale = self.position_scale_factor();
        let geometry = X11WindowGeometry {
            x: native_coordinate(position_scale, x)?,
            y: native_coordinate(position_scale, y)?,
            width: native_size(scale, width)?,
            height: native_size(scale, height)?,
        };
        self.configure(geometry).await
    }

    async fn configure(&self, geometry: X11WindowGeometry) -> Result<X11Request, GdkWindowError> {
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            if let Some((last, request)) = self.0.raster.last_configured.get() {
                if last == geometry {
                    self.live()?;
                    return Ok(request);
                }
            }
        }
        let window = self.native_window();
        match self
            .execute(X11Operation::Configure { window, geometry })
            .await?
        {
            X11OperationResult::Configured(request) => {
                if self.0.window_type.get() == GdkNativeWindowType::Child {
                    self.0.raster.last_configured.set(Some((geometry, request)));
                }
                Ok(request)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn move_window(&self, x: f64, y: f64) -> Result<X11Request, GdkWindowError> {
        self.0.raster.last_configured.set(None);
        let scale = self.position_scale_factor();
        let x = native_coordinate(scale, x)?;
        let y = native_coordinate(scale, y)?;
        self.sent(X11CoreWindowOperation::Move { x, y }).await
    }

    pub async fn resize(&self, width: f64, height: f64) -> Result<X11Request, GdkWindowError> {
        self.0.raster.last_configured.set(None);
        let width = native_size(self.get_scale_factor(), width)?;
        let height = native_size(self.get_scale_factor(), height)?;
        self.sent(X11CoreWindowOperation::Resize { width, height })
            .await
    }

    pub(crate) fn mark_foreign_registration(&self) {
        self.0.window_type.set(GdkNativeWindowType::Foreign);
    }

    fn validate_logical_parent(&self, parent: &GdkWindow) -> Result<(), GdkWindowError> {
        self.live()?;
        parent.live()?;
        if !Rc::ptr_eq(&self.0.display.0, &parent.0.display.0) {
            return Err(GdkWindowError::WrongDisplay);
        }
        if self.0.screen_root != parent.0.screen_root
            || (parent.0.input_only && !self.0.input_only)
            || parent.logical_depth_from(self).is_some()
        {
            return Err(GdkWindowError::WrongWindowType);
        }
        Ok(())
    }

    fn order_logical_window(&self, sibling: Option<&GdkWindow>, above: bool) {
        let mut registrations = self.0.display.0.registration.borrow_mut();
        let position = |window: &GdkWindow| {
            registrations
                .iter()
                .position(|entry| entry.as_ptr() == Rc::as_ptr(&window.0))
        };
        let Some(index) = position(self) else {
            return;
        };
        let source = registrations.remove(index);
        let index = sibling
            .and_then(|sibling| {
                registrations
                    .iter()
                    .position(|entry| entry.as_ptr() == Rc::as_ptr(&sibling.0))
            })
            .map(|index| index + usize::from(above))
            .unwrap_or(if above { registrations.len() } else { 0 });
        registrations.insert(index, source);
    }

    fn commit_logical_parent(&self, parent: u32, root_parent: bool) {
        self.0.foreign_parent.set(None);
        self.0.logical_parent.set(Some(if root_parent {
            self.0.screen_root
        } else {
            parent
        }));
        let type_ = self.0.window_type.get();
        if root_parent {
            if let Some(previous) = self.0.previous_toplevel_type.take() {
                self.0.window_type.set(previous);
            } else if type_ == GdkNativeWindowType::Child {
                self.0.window_type.set(GdkNativeWindowType::Toplevel);
            }
        } else if !matches!(
            type_,
            GdkNativeWindowType::Child | GdkNativeWindowType::Foreign
        ) {
            self.0.previous_toplevel_type.set(Some(type_));
            self.0.window_type.set(GdkNativeWindowType::Child);
        }
        self.order_logical_window(None, true);
    }

    async fn reparent_native(
        &self,
        parent: X11PeerWindow,
        root_parent: bool,
        x: i16,
        y: i16,
    ) -> Result<X11Request, GdkWindowError> {
        let previous = self.logical_parent_window();
        self.commit_logical_parent(parent.id(), root_parent);
        let kind = self.0.window_type.get();
        self.invalidate_raster_backing();
        let request = self
            .sent(X11CoreWindowOperation::Reparent { parent, x, y })
            .await;
        Self::queue_parent_pass_through(previous);
        let request = request?;
        if self.is_destroyed() {
            return Ok(request);
        }
        self.0.native_parent.set(Some(parent.id()));
        let changed = self.0.window_type.get();
        if changed != kind {
            self.adapt_reparented_type(changed).await?;
        }
        Ok(request)
    }

    // GDK frees the toplevel state of a window that becomes a child, sets up a child that
    // becomes a toplevel, and reselects the native event mask, which depends on the type.
    async fn adapt_reparented_type(&self, kind: GdkNativeWindowType) -> Result<(), GdkWindowError> {
        if kind == GdkNativeWindowType::Child {
            self.0.group_leader.borrow_mut().take();
        } else {
            let window = self.native_window();
            match self
                .execute(X11Operation::RegisterDeleteWindow(window))
                .await?
            {
                X11OperationResult::DeleteWindowRegistered(_) => {}
                _ => return Err(GdkWindowError::WrongReply),
            }
        }
        self.apply_event_mask(self.get_events(), true).await
    }

    pub async fn reparent(
        &self,
        parent: &GdkWindow,
        x: f64,
        y: f64,
    ) -> Result<X11Request, GdkWindowError> {
        self.validate_logical_parent(parent)?;
        let x = native_coordinate(parent.get_scale_factor(), x)?;
        let y = native_coordinate(parent.get_scale_factor(), y)?;
        let native_parent = parent.get_geometry().await?.native.window;
        self.validate_logical_parent(parent)?;
        let foreign = parent.0.window_type.get() == GdkNativeWindowType::Foreign;
        let request = self.reparent_native(native_parent, foreign, x, y).await?;
        if foreign && !self.is_destroyed() {
            self.0.foreign_parent.set(Some(native_parent.id()));
        }
        Ok(request)
    }

    pub async fn reparent_to_root(
        &self,
        screen: &GdkNativeScreen,
        x: f64,
        y: f64,
    ) -> Result<X11Request, GdkWindowError> {
        self.live()?;
        if screen.get_display() != self.get_display()
            || screen.get_root_window().id() != self.0.screen_root
        {
            return Err(GdkWindowError::WrongDisplay);
        }
        let x = native_coordinate(ScaleFactor::default(), x)?;
        let y = native_coordinate(ScaleFactor::default(), y)?;
        self.reparent_native(screen.get_root_window(), true, x, y)
            .await
    }

    pub async fn set_override_redirect(&self, value: bool) -> Result<X11Request, GdkWindowError> {
        self.sent(X11CoreWindowOperation::SetOverrideRedirect(value))
            .await
    }

    pub async fn beep(&self) -> Result<X11Request, GdkWindowError> {
        self.sent(X11CoreWindowOperation::Bell(
            GDK_NATIVE_DEFAULT_BELL_PERCENT,
        ))
        .await
    }

    /// _NET_WM_NAME and WM_NAME; until an icon name is set the title is the icon name too.
    pub async fn set_title(&self, title: &str) -> Result<(), GdkWindowError> {
        X11WindowTitle::new(title.to_owned()).map_err(GdkWindowError::Native)?;
        // The legacy name goes first, so whoever sees the new _NET_WM_NAME sees both.
        self.set_text_property(b"WM_NAME", title).await?;
        self.set_text_hint(b"_NET_WM_NAME", b"UTF8_STRING", Some(title))
            .await?;
        if self.0.toplevel_hints.icon_name_set.get() {
            return Ok(());
        }
        self.publish_icon_name(Some(title)).await
    }

    // GDK X11 set_text_property: Latin-1 text as STRING, other text as the locale's
    // COMPOUND_TEXT; a locale that cannot convert it (not UTF-8) leaves the property unchanged.
    async fn set_text_property(&self, name: &[u8], text: &str) -> Result<(), GdkWindowError> {
        let latin1 = text
            .chars()
            .all(|character| u8::try_from(u32::from(character)).is_ok());
        let (bytes, property_type) = if latin1 {
            let bytes = crate::selection_data::utf8_to_string_target(text);
            (bytes, b"STRING".as_slice())
        } else if crate::localization::environment_locale_is_utf8() {
            let bytes = crate::selection_data::utf8_to_locale_compound_text(text);
            (bytes, b"COMPOUND_TEXT".as_slice())
        } else {
            return self.live();
        };
        let data =
            crate::x11::X11PropertyData::from_bytes(bytes).map_err(GdkWindowError::Native)?;
        self.replace_hint(name, property_type, data).await
    }

    pub async fn set_window_class(
        &self,
        instance: &str,
        class: &str,
    ) -> Result<X11Request, GdkWindowError> {
        let class =
            crate::x11::X11WindowClass::new(instance, class).map_err(GdkWindowError::Native)?;
        let window = self.native_window();
        match self
            .execute(X11Operation::SetWindowClass { window, class })
            .await?
        {
            X11OperationResult::WindowClassSet(request) => Ok(request),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// UTF8 convenience read; the byte accessor retains arbitrary native names.
    pub async fn get_window_class(&self) -> Result<Option<(String, String)>, GdkWindowError> {
        let Some(class) = self.get_window_class_bytes().await? else {
            return Ok(None);
        };
        let (name, class) = class.components();
        let text = |bytes: &[u8]| {
            String::from_utf8(bytes.to_vec()).map_err(|_| GdkWindowError::WrongReply)
        };
        Ok(Some((text(name)?, text(class)?)))
    }

    pub async fn get_window_class_bytes(
        &self,
    ) -> Result<Option<crate::x11::X11WindowClass>, GdkWindowError> {
        let Some(bytes) = self
            .property_data(b"WM_CLASS", 8, Some(GDK_NATIVE_STRING_ATOM))
            .await?
        else {
            return Ok(None);
        };
        crate::x11::X11WindowClass::from_encoded(&bytes)
            .map(Some)
            .map_err(GdkWindowError::Native)
    }

    // Move, resize and window-menu advice release the core grabs, as the WM takes them over.
    // False when the WM lacks the EWMH capability; nothing was sent then.
    async fn control(&self, action: X11WindowControl) -> Result<bool, GdkWindowError> {
        let releases = matches!(
            action,
            X11WindowControl::Move { .. }
                | X11WindowControl::Resize { .. }
                | X11WindowControl::WindowMenu { .. }
        );
        let (pointer, keyboard) = if releases {
            let pointer = self.core_grab_change(true)?;
            match self.core_grab_change(false) {
                Ok(keyboard) => (pointer, keyboard),
                Err(error) => {
                    if let Some(pointer) = &pointer {
                        pointer.refused();
                    }
                    return Err(error);
                }
            }
        } else {
            (None, None)
        };
        let window = self.native_window();
        let sent = match self
            .execute(X11Operation::RequestWindowControl { window, action })
            .await
        {
            Ok(X11OperationResult::WindowControlSent(sent)) => Ok(sent),
            Ok(_) => Err(GdkWindowError::WrongReply),
            Err(error) => Err(error),
        };
        for change in [pointer.as_ref(), keyboard.as_ref()].into_iter().flatten() {
            if matches!(sent, Ok(true)) {
                change.release(None);
            } else {
                change.refused();
            }
        }
        sent
    }

    async fn advise(&self, action: X11WindowControl) -> Result<(), GdkWindowError> {
        self.control(action).await.map(drop)
    }

    /// Ask the WM with _NET_WM_MOVERESIZE, or emulate the move with the default seat's pointer
    /// when it lacks the action.
    pub async fn begin_move_drag(
        &self,
        root_x: f64,
        root_y: f64,
        button: u8,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        let pointer = self.core_pointer()?.clone();
        self.move_drag(&pointer, root_x, root_y, button, time).await
    }

    async fn move_drag(
        &self,
        device: &GdkDevice,
        root_x: f64,
        root_y: f64,
        button: u8,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        let scale = self.get_root_scale_factor();
        let action = X11WindowControl::Move {
            root_x: native_root_coordinate(scale, root_x)?,
            root_y: native_root_coordinate(scale, root_y)?,
            button,
            time,
        };
        if self.control(action).await? {
            return Ok(());
        }
        self.emulate_move_resize(device, None, button, root_x, root_y)
            .await
    }

    /// A mapped window asks the WM (WM_CHANGE_STATE); a hidden one is flagged iconified and
    /// maps iconic.
    pub async fn iconify(&self) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        if self.is_logically_mapped() {
            return self.advise(X11WindowControl::Minimize).await;
        }
        self.synthesize_client_state(0, GDK_WINDOW_STATE_ICONIFIED)
    }

    /// A mapped window is shown again; a hidden one only loses the iconified flag.
    pub async fn deiconify(&self) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        if self.is_logically_mapped() {
            return self.show().await;
        }
        self.synthesize_client_state(GDK_WINDOW_STATE_ICONIFIED, 0)
    }

    pub async fn maximize(&self) -> Result<(), GdkWindowError> {
        self.maximize_change(true).await
    }

    pub async fn unmaximize(&self) -> Result<(), GdkWindowError> {
        self.maximize_change(false).await
    }

    /// The server destroyed this window: an unexpected destruction retires the hierarchy and
    /// delivers the event; in every case the identity leaves the registry so the XID can be reused.
    pub fn destroy_notify(&self, event: &X11Event) -> Result<(), GdkWindowError> {
        let own = matches!(
            &event.kind,
            X11EventKind::Destroy { window, .. } if *window == self.native_window().id()
        );
        if event.synthetic || !own {
            return Err(GdkWindowError::WrongReply);
        }
        let result = if self.is_destroyed() {
            Ok(())
        } else {
            self.dispatch_event(event.clone())
        };
        self.0.native_retirement_queued.set(true);
        self.forget_native_identity();
        result
    }

    fn forget_native_identity(&self) {
        let display = &self.0.display.0;
        let id = self.native_window().id();
        let mut windows = display.windows.borrow_mut();
        if windows
            .get(&id)
            .is_some_and(|entry| entry.as_ptr() == Rc::as_ptr(&self.0))
        {
            windows.remove(&id);
        }
        drop(windows);
        display
            .registration
            .borrow_mut()
            .retain(|entry| entry.strong_count() != 0 && entry.as_ptr() != Rc::as_ptr(&self.0));
        display
            .owned
            .borrow_mut()
            .retain(|window| !Rc::ptr_eq(&window.0, &self.0));
    }

    pub fn get_user_data(&self) -> Option<Rc<dyn Any>> {
        self.0.user_data.borrow().clone()
    }

    pub fn set_user_data(&self, data: Option<Rc<dyn Any>>) {
        let retired = self.0.user_data.replace(data);
        drop(retired);
    }

    /// g_object_set_qdata on the window object: keyed data replaced or removed by None.
    pub(crate) fn set_qdata(&self, key: &'static str, data: Option<Rc<dyn Any>>) {
        let mut entries = self.0.qdata.borrow_mut();
        let retired = entries
            .iter()
            .position(|(entry, _)| *entry == key)
            .map(|index| entries.remove(index));
        entries.extend(data.map(|data| (key, data)));
        drop(entries);
        drop(retired);
    }

    pub(crate) fn get_qdata(&self, key: &'static str) -> Option<Rc<dyn Any>> {
        let entries = self.0.qdata.borrow();
        entries
            .iter()
            .find_map(|(entry, data)| (*entry == key).then(|| data.clone()))
    }

    pub fn add_filter(
        &self,
        callback: impl Fn(&GdkWindowFilterEvent) -> GdkWindowFilterResult + 'static,
    ) -> HandlerId {
        self.0.filters.connect(move |event| match callback(event) {
            GdkWindowFilterResult::Continue => None,
            result => Some(result),
        })
    }

    pub fn remove_filter(&self, id: HandlerId) -> bool {
        self.0.filters.disconnect(id)
    }

    pub fn connect_event(&self, callback: impl Fn(&X11Event) + 'static) -> HandlerId {
        self.0.events.connect(callback)
    }

    pub fn disconnect_event(&self, id: HandlerId) -> bool {
        self.0.events.disconnect(id)
    }

    /// Translate a core motion read by this display's worker with the actual scale per domain;
    /// no ambient display, pointer cache or XI2 identity is substituted, and nothing is dispatched.
    pub fn translate_motion_event(
        &self,
        event: &X11Event,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, GdkWindowError> {
        use crate::gdk_event::{GdkEvent, GdkEventPoint, GdkPointerEvent};
        let X11EventKind::Input(input) = &event.kind else {
            return Ok(None);
        };
        if input.kind != crate::x11::X11InputKind::Motion {
            return Ok(None);
        }
        self.live()?;
        if !self.accepts_event(event)
            || input.detail > X11_MOTION_HINT_DETAIL
            || input.same_screen && input.root != self.0.screen_root
        {
            return Err(GdkWindowError::WrongReply);
        }
        let root_screen = self
            .0
            .display
            .native_screen(input.root)
            .ok_or(GdkWindowError::WrongDisplay)?;
        let pointer = self.core_pointer()?;
        self.validate_core_pointer(pointer)?;
        let local_scale = self.get_scale_factor();
        let root_scale = root_screen.get_root_scale_factor();
        let translated = GdkEvent::native_motion(
            self,
            GdkPointerEvent {
                time: input.time_ms,
                position: GdkEventPoint {
                    x: local_scale.physical_to_logical(i64::from(input.x)),
                    y: local_scale.physical_to_logical(i64::from(input.y)),
                },
                root: GdkEventPoint {
                    x: root_scale.physical_to_logical(i64::from(input.root_x)),
                    y: root_scale.physical_to_logical(i64::from(input.root_y)),
                },
                state: u32::from(input.state),
                axes: None,
                device: Some(pointer.clone()),
            },
            input.detail == X11_MOTION_HINT_DETAIL,
            event.synthetic,
        )?;
        Ok(Some(translated))
    }

    pub fn translate_crossing_event(
        &self,
        event: &X11Event,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, GdkWindowError> {
        use crate::gdk_event::{
            GdkCrossingMode, GdkEvent, GdkEventPayload, GdkEventPoint, GdkEventWindow,
            GdkNotifyType, GdkPointerEvent,
        };
        let X11EventKind::Crossing(crossing) = &event.kind else {
            return Ok(None);
        };
        self.live()?;
        if !self.accepts_event(event)
            || u32::from(crossing.mode) > GdkCrossingMode::Ungrab as u32
            || u32::from(crossing.detail) > GdkNotifyType::NonlinearVirtual as u32
            || (crossing.same_screen && crossing.root != self.0.screen_root)
        {
            return Err(GdkWindowError::WrongReply);
        }
        let screen = self
            .0
            .display
            .native_screen(self.0.screen_root)
            .ok_or(GdkWindowError::WrongDisplay)?;
        let root_screen = self
            .0
            .display
            .native_screen(crossing.root)
            .ok_or(GdkWindowError::WrongDisplay)?;
        let pointer = self.core_pointer()?;
        self.validate_core_pointer(pointer)?;
        let device_window = |id: u32| {
            crate::gdk_device::GdkDeviceWindow::new(&self.get_display(), u64::from(id))
                .map_err(GdkWindowError::Device)
        };
        let subwindow = if crossing.child == 0 {
            None
        } else {
            Some(device_window(crossing.child)?)
        };
        let event_window = GdkEventWindow::new(
            device_window(crossing.window)?,
            screen.identity(),
            Some(pointer.clone()),
            self.0.display.0.core_keyboard.clone(),
            X11_CONTEXT_MENU_MODIFIERS,
        )
        .map_err(GdkWindowError::Event)?;
        let mut translated = GdkEvent::new(if crossing.entered {
            GdkEventType::EnterNotify
        } else {
            GdkEventType::LeaveNotify
        });
        translated
            .set_window(Some(event_window))
            .map_err(GdkWindowError::Event)?;
        let local_scale = self.get_scale_factor();
        let root_scale = root_screen.get_root_scale_factor();
        translated
            .set_payload(GdkEventPayload::Crossing {
                pointer: GdkPointerEvent {
                    time: crossing.time_ms,
                    position: GdkEventPoint {
                        x: local_scale.physical_to_logical(i64::from(crossing.x)),
                        y: local_scale.physical_to_logical(i64::from(crossing.y)),
                    },
                    root: GdkEventPoint {
                        x: root_scale.physical_to_logical(i64::from(crossing.root_x)),
                        y: root_scale.physical_to_logical(i64::from(crossing.root_y)),
                    },
                    state: u32::from(crossing.state),
                    axes: None,
                    device: Some(pointer.clone()),
                },
                subwindow,
                mode: u32::from(crossing.mode),
                detail: u32::from(crossing.detail),
                focus: crossing.focus,
            })
            .map_err(GdkWindowError::Event)?;
        translated
            .set_device(Some(pointer.clone()))
            .map_err(GdkWindowError::Event)?;
        translated.set_send_event(event.synthetic);
        Ok(Some(translated))
    }

    /// Events come from this display's worker; public fields are not authentication and synthetic
    /// Destroy cannot retire ownership. The caller routes extension events; core IDs must match.
    fn accepts_event(&self, event: &X11Event) -> bool {
        let id = self.native_window().id();
        match &event.kind {
            X11EventKind::Input(input) => input.window == id,
            X11EventKind::Crossing(crossing) => crossing.window == id,
            X11EventKind::PropertyChanged { window, .. }
            | X11EventKind::Destroy { window, .. }
            | X11EventKind::Map { window, .. }
            | X11EventKind::Unmap { window, .. }
            | X11EventKind::Configure { window, .. }
            | X11EventKind::Reparent { window, .. }
            | X11EventKind::Expose { window, .. }
            | X11EventKind::Focus { window, .. }
            | X11EventKind::ClientMessage { window, .. } => *window == id,
            X11EventKind::Damage(damage) => damage.drawable == id,
            X11EventKind::CloseRequested { window, .. }
            | X11EventKind::TakeFocusRequested { window, .. } => window.id() == id,
            X11EventKind::SelectionCleared { owner_window, .. } => *owner_window == id,
            X11EventKind::SelectionRequested(request) => request.owner_window == id,
            X11EventKind::SelectionNotified(reply) => reply.requestor_window == id,
            X11EventKind::SelectionOwnerChanged(change) => change.is_for(self.native_window()),
            _ => true,
        }
    }

    /// Apply the event's window-state effects, then run filters and event handlers.
    pub fn dispatch_event(&self, event: X11Event) -> Result<(), GdkWindowError> {
        self.filter_native_event(event).map(drop)
    }

    // The dispatch_event steps; returns the event filters left for translation, if any.
    pub(crate) fn filter_native_event(
        &self,
        event: X11Event,
    ) -> Result<Option<X11Event>, GdkWindowError> {
        self.live()?;
        if !self.accepts_event(&event) {
            return Err(GdkWindowError::WrongReply);
        }
        if let Some(pointer) = self.0.display.0.core_pointer.as_ref() {
            pointer
                .observe_x11_event(&event)
                .map_err(GdkWindowError::Device)?;
        }
        let structural = matches!(
            event.kind,
            X11EventKind::Map { .. }
                | X11EventKind::Unmap { .. }
                | X11EventKind::Configure { .. }
                | X11EventKind::Reparent { .. }
                | X11EventKind::Destroy { .. }
        );
        if !event.synthetic && structural {
            Self::queue_parent_pass_through(self.logical_parent_window());
        }
        let destroyed = !event.synthetic && matches!(event.kind, X11EventKind::Destroy { .. });
        // GDK runs window filters before translation, so a frozen window's exposes reach them.
        let mut swallowed = false;
        match &event.kind {
            X11EventKind::Expose {
                x,
                y,
                width,
                height,
                ..
            } => {
                let rectangle = PixelRect::new(
                    i64::from(*x),
                    i64::from(*y),
                    u32::from(*width),
                    u32::from(*height),
                )
                .map_err(|_| GdkWindowError::CoordinateRange)?;
                let region = GdkWindowRegion::new([rectangle]);
                swallowed = self.0.raster.freeze.get() != 0 || self.toplevel_updates_frozen()?;
                // The server lost pixels this window still holds: send them again. Only a
                // window without its finished picture has to render the exposed part. A frame
                // in progress answers when its pixels are uploaded.
                if !swallowed
                    && self.0.raster.active.get().is_some()
                    && self.accepts_invalidation(&region)?
                {
                    self.0.raster.exposed.borrow_mut().push(rectangle);
                } else if swallowed {
                    self.render_exposed(&region)?;
                } else {
                    self.answer_exposed(&region)?;
                }
            }
            X11EventKind::Damage(damage) => {
                let current = self.0.composite.snapshot();
                if current.enabled && current.damage == Some(damage.damage) {
                    self.invalidate_composite_parent()?;
                }
            }
            X11EventKind::Configure { geometry, .. } => {
                if !event.synthetic {
                    self.0.raster.last_configured.set(None);
                    self.observe_raster_size(geometry.width, geometry.height);
                }
                // A new size retired the pixels above; a move or an echo of the size they
                // already have loses none of them.
                if self.0.raster.surface.borrow().is_none()
                    && self.0.raster.backing_dimensions.get().is_none()
                {
                    self.0.raster.full_damage.set(true);
                }
            }
            X11EventKind::Map { .. } | X11EventKind::Unmap { .. }
                if !event.synthetic && self.is_toplevel_kind() =>
            {
                self.set_map_frozen(matches!(event.kind, X11EventKind::Unmap { .. }))?;
            }
            X11EventKind::Reparent { parent, .. } if !event.synthetic => {
                self.0.raster.last_configured.set(None);
                self.0.native_parent.set(Some(*parent));
                self.0.raster.full_damage.set(true);
            }
            _ => {}
        }
        let frame = GdkWindowFilterEvent {
            event,
            user_data: self.get_user_data(),
        };
        // Filters see the raw destruction before the hierarchy retires; handlers see it after.
        let filtered = self.0.filters.emit_first_some(&frame);
        if destroyed {
            self.0.native_retirement_queued.set(true);
            self.retire_logical_subtree();
        }
        let passed = match filtered {
            Some(GdkWindowFilterResult::Remove) => return Ok(None),
            _ if swallowed => return Ok(None),
            Some(GdkWindowFilterResult::Translate(event)) => event,
            _ => frame.event,
        };
        self.0.events.emit(&passed);
        Ok(Some(passed))
    }
}

/// gdk_x11_window_predict_presentation_time without frame sync: the refresh history's next
/// presentation, else the frame time plus one interval (and a half when the loop slept).
fn predict_presentation(clock: &crate::frame_pacing::GdkFrameClock) {
    let Some(timings) = clock.get_current_timings() else {
        return;
    };
    let frame_time = timings.get_frame_time();
    let info = clock.get_refresh_info(frame_time);
    let interval = info.refresh_interval_us;
    let slept = clock.slept_before_frame();
    let mut predicted = info.predicted_presentation_time_us;
    if predicted != 0 {
        if slept || predicted < frame_time.saturating_add(interval / 2) {
            predicted = predicted.saturating_add(interval);
        }
    } else {
        predicted = frame_time.saturating_add(interval);
        if slept {
            predicted = predicted.saturating_add(interval / 2);
        }
    }
    let _ = clock.set_prediction(&timings, predicted);
}

fn scaled_native(scale: ScaleFactor, logical: f64) -> f64 {
    logical * f64::from(scale.numerator()) / f64::from(scale.denominator())
}

fn native_coordinate(scale: ScaleFactor, logical: f64) -> Result<i16, GdkWindowError> {
    let value = scaled_native(scale, logical).round();
    if !value.is_finite() || value < f64::from(i16::MIN) || value > f64::from(i16::MAX) {
        Err(GdkWindowError::CoordinateRange)
    } else {
        Ok(value as i16)
    }
}

fn native_extent(scale: ScaleFactor, logical: f64) -> Result<u16, GdkWindowError> {
    let value = scaled_native(scale, logical).round();
    if !value.is_finite() || value < 1.0 || value > f64::from(u16::MAX) {
        Err(GdkWindowError::CoordinateRange)
    } else {
        Ok(value as u16)
    }
}

/// A requested window size: as GDK's move/resize, logical sizes below one become one.
fn native_size(scale: ScaleFactor, logical: f64) -> Result<u16, GdkWindowError> {
    native_extent(scale, if logical < 1.0 { 1.0 } else { logical })
}

fn native_root_coordinate(scale: ScaleFactor, logical: f64) -> Result<i32, GdkWindowError> {
    let value = scaled_native(scale, logical).round();
    if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        Err(GdkWindowError::CoordinateRange)
    } else {
        Ok(value as i32)
    }
}

const WINDOW_CARDINAL_ATOM: u32 = 6;
const WINDOW_ATOM_ATOM: u32 = 4;
const WINDOW_WM_HINTS_ATOM: u32 = 35;
const WINDOW_NATIVE_WINDOW_ATOM: u32 = 33;
const WINDOW_WM_SIZE_HINTS_ATOM: u32 = 41;
const WINDOW_HINT_WORD_BYTES: usize = 4;
const WINDOW_WM_HINTS_WORDS: usize = 9;
const WINDOW_MOTIF_HINTS_WORDS: usize = 5;
const WINDOW_WM_INPUT_FLAG: u32 = 1;
const WINDOW_WM_INITIAL_STATE_FLAG: u32 = 1 << 1;
const WINDOW_WM_GROUP_FLAG: u32 = 1 << 6;
const WINDOW_WM_URGENCY_FLAG: u32 = 1 << 8;
const WINDOW_WM_INPUT_INDEX: usize = 1;
const WINDOW_WM_INITIAL_STATE_INDEX: usize = 2;
const WINDOW_WM_GROUP_INDEX: usize = 8;
const WINDOW_WM_WITHDRAWN_STATE: u32 = 0;
const WINDOW_WM_NORMAL_STATE: u32 = 1;
const WINDOW_WM_ICONIC_STATE: u32 = 3;
const WINDOW_MOTIF_FUNCTIONS_FLAG: u32 = 1;
const WINDOW_MOTIF_DECORATIONS_FLAG: u32 = 1 << 1;
const WINDOW_MOTIF_FUNCTIONS_INDEX: usize = 1;
const WINDOW_MOTIF_DECORATIONS_INDEX: usize = 2;
const WINDOW_MOTIF_ALL_DECORATIONS: u32 = 1;
const WINDOW_MOTIF_ALL_FUNCTIONS: u32 = 1;
const WINDOW_MOTIF_CLOSE_FUNCTION: u32 = 1 << 5;
const WINDOW_OPACITY_MAXIMUM: f64 = u32::MAX as f64;
const WINDOW_ICON_ALPHA_SHIFT: u32 = 24;
const WINDOW_ICON_RED_SHIFT: u32 = 16;
const WINDOW_ICON_GREEN_SHIFT: u32 = 8;
const WINDOW_ALL_DESKTOPS: u32 = u32::MAX;
const WINDOW_FRAME_EXTENT_WORDS: usize = 4;
const WINDOW_ALPHA_SCALE: f64 = u8::MAX as f64;
const WINDOW_WM_STATE_WORDS: usize = 2;
const WINDOW_HIDDEN_STATE_ATOM: &[u8] = b"_NET_WM_STATE_HIDDEN";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkWindowTypeHint {
    Normal,
    Dialog,
    Menu,
    Toolbar,
    Splashscreen,
    Utility,
    Dock,
    Desktop,
    DropdownMenu,
    PopupMenu,
    Tooltip,
    Notification,
    Combo,
    Dnd,
}

impl GdkWindowTypeHint {
    const ALL: [Self; 14] = [
        Self::Normal,
        Self::Dialog,
        Self::Menu,
        Self::Toolbar,
        Self::Splashscreen,
        Self::Utility,
        Self::Dock,
        Self::Desktop,
        Self::DropdownMenu,
        Self::PopupMenu,
        Self::Tooltip,
        Self::Notification,
        Self::Combo,
        Self::Dnd,
    ];

    fn name(self) -> &'static [u8] {
        match self {
            Self::Normal => b"_NET_WM_WINDOW_TYPE_NORMAL",
            Self::Dialog => b"_NET_WM_WINDOW_TYPE_DIALOG",
            Self::Menu => b"_NET_WM_WINDOW_TYPE_MENU",
            Self::Toolbar => b"_NET_WM_WINDOW_TYPE_TOOLBAR",
            Self::Splashscreen => b"_NET_WM_WINDOW_TYPE_SPLASH",
            Self::Utility => b"_NET_WM_WINDOW_TYPE_UTILITY",
            Self::Dock => b"_NET_WM_WINDOW_TYPE_DOCK",
            Self::Desktop => b"_NET_WM_WINDOW_TYPE_DESKTOP",
            Self::DropdownMenu => b"_NET_WM_WINDOW_TYPE_DROPDOWN_MENU",
            Self::PopupMenu => b"_NET_WM_WINDOW_TYPE_POPUP_MENU",
            Self::Tooltip => b"_NET_WM_WINDOW_TYPE_TOOLTIP",
            Self::Notification => b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
            Self::Combo => b"_NET_WM_WINDOW_TYPE_COMBO",
            Self::Dnd => b"_NET_WM_WINDOW_TYPE_DND",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkFullscreenMode {
    #[default]
    CurrentMonitor,
    AllMonitors,
}

fn native_hint_name(name: &[u8]) -> Result<crate::x11::X11AtomName, GdkWindowError> {
    crate::x11::X11AtomName::new(name.to_vec()).map_err(GdkWindowError::Native)
}

/// Decode a property reply; a missing property is None, any other format or type is refused.
fn property_bytes(
    property: Option<crate::x11::X11PropertyReply>,
    format: u8,
    expected_type: Option<u32>,
) -> Result<Option<Vec<u8>>, GdkWindowError> {
    let Some(property) = property else {
        return Ok(None);
    };
    let Some(kind) = property.property_type else {
        return Ok(None);
    };
    if property.format != format
        || property.bytes_after != 0
        || expected_type.is_some_and(|expected| kind.id() != expected)
    {
        return Err(GdkWindowError::WrongReply);
    }
    let data = property.data.ok_or(GdkWindowError::WrongReply)?;
    Ok(Some(data.encoded().to_vec()))
}

fn property_words(bytes: &[u8]) -> Vec<u32> {
    bytes
        .chunks_exact(WINDOW_HINT_WORD_BYTES)
        .map(|word| u32::from_le_bytes([word[0], word[1], word[2], word[3]]))
        .collect()
}

impl GdkWindow {
    async fn atom(
        &self,
        name: &[u8],
        only_if_exists: bool,
    ) -> Result<Option<crate::x11::X11Atom>, GdkWindowError> {
        let name = native_hint_name(name)?;
        match self
            .execute(X11Operation::InternAtom {
                name,
                only_if_exists,
            })
            .await?
        {
            X11OperationResult::AtomInterned(atom) => Ok(atom),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Read a property of this window, or of the root window when window is None.
    async fn read_property(
        &self,
        window: Option<X11PeerWindow>,
        name: &[u8],
    ) -> Result<Option<crate::x11::X11PropertyReply>, GdkWindowError> {
        let name = native_hint_name(name)?;
        let operation = X11DesktopOperation::ReadProperty { window, name };
        match self.execute(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::Property(value)) => Ok(value),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn read_native_property(
        &self,
        name: &[u8],
    ) -> Result<Option<crate::x11::X11PropertyReply>, GdkWindowError> {
        let window = self.get_geometry().await?.native.window;
        self.read_property(Some(window), name).await
    }

    async fn property_data(
        &self,
        name: &[u8],
        format: u8,
        expected_type: Option<u32>,
    ) -> Result<Option<Vec<u8>>, GdkWindowError> {
        property_bytes(
            self.read_native_property(name).await?,
            format,
            expected_type,
        )
    }

    async fn words(
        &self,
        name: &[u8],
        expected_type: u32,
    ) -> Result<Option<Vec<u32>>, GdkWindowError> {
        let bytes = self.property_data(name, 32, Some(expected_type)).await?;
        Ok(bytes.as_deref().map(property_words))
    }

    /// The single 32-bit word of a root window property.
    async fn root_word(
        &self,
        name: &[u8],
        expected_type: u32,
    ) -> Result<Option<u32>, GdkWindowError> {
        let property = self.read_property(None, name).await?;
        match property_bytes(property, 32, Some(expected_type))? {
            None => Ok(None),
            Some(bytes) if bytes.len() == WINDOW_HINT_WORD_BYTES => {
                Ok(property_words(&bytes).first().copied())
            }
            Some(_) => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn text_property(&self, name: &[u8]) -> Result<Option<String>, GdkWindowError> {
        let Some(bytes) = self.property_data(name, 8, None).await? else {
            return Ok(None);
        };
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|_| GdkWindowError::WrongReply)
    }

    async fn hint(&self, operation: X11WindowHintOperation) -> Result<(), GdkWindowError> {
        let window = self.native_window();
        match self
            .execute(X11Operation::WindowHint { window, operation })
            .await?
        {
            X11OperationResult::WindowHintSet => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn replace_hint(
        &self,
        name: &[u8],
        property_type: &[u8],
        data: crate::x11::X11PropertyData,
    ) -> Result<(), GdkWindowError> {
        self.hint(X11WindowHintOperation::Replace {
            name: native_hint_name(name)?,
            property_type: native_hint_name(property_type)?,
            data,
        })
        .await
    }

    async fn delete_hint(&self, name: &[u8]) -> Result<(), GdkWindowError> {
        self.hint(X11WindowHintOperation::Delete {
            name: native_hint_name(name)?,
        })
        .await
    }

    async fn replace_words(
        &self,
        name: &[u8],
        property_type: &[u8],
        words: Vec<u32>,
    ) -> Result<(), GdkWindowError> {
        let data =
            crate::x11::X11PropertyData::from_words(words).map_err(GdkWindowError::Native)?;
        self.replace_hint(name, property_type, data).await
    }

    async fn set_text_hint(
        &self,
        name: &[u8],
        property_type: &[u8],
        value: Option<&str>,
    ) -> Result<(), GdkWindowError> {
        let Some(value) = value else {
            return self.delete_hint(name).await;
        };
        if value.contains('\0') {
            return Err(GdkWindowError::CoordinateRange);
        }
        let data = crate::x11::X11PropertyData::from_bytes(value.as_bytes().to_vec())
            .map_err(GdkWindowError::Native)?;
        self.replace_hint(name, property_type, data).await
    }

    /// Set word values and flags in a flagged hint property such as WM_HINTS.
    async fn edit_words(
        &self,
        name: &[u8],
        minimum_words: usize,
        edits: Vec<(usize, u32)>,
        flags: u32,
        clear_flags: u32,
    ) -> Result<(), GdkWindowError> {
        self.hint(X11WindowHintOperation::EditWords {
            name: native_hint_name(name)?,
            property_type: native_hint_name(name)?,
            minimum_words,
            edits,
            flags,
            clear_flags,
        })
        .await
    }

    async fn edit_wm_hints(
        &self,
        edits: Vec<(usize, u32)>,
        flags: u32,
        clear_flags: u32,
    ) -> Result<(), GdkWindowError> {
        self.edit_words(
            b"WM_HINTS",
            WINDOW_WM_HINTS_WORDS,
            edits,
            flags,
            clear_flags,
        )
        .await
    }

    async fn motif_hints(&self) -> Result<Option<Vec<u32>>, GdkWindowError> {
        let Some(property_type) = self.atom(b"_MOTIF_WM_HINTS", true).await? else {
            return Ok(None);
        };
        let words = self.words(b"_MOTIF_WM_HINTS", property_type.id()).await?;
        if words
            .as_ref()
            .is_some_and(|words| words.len() < WINDOW_MOTIF_HINTS_WORDS)
        {
            return Err(GdkWindowError::WrongReply);
        }
        Ok(words)
    }

    pub async fn set_accept_focus(&self, accept_focus: bool) -> Result<(), GdkWindowError> {
        let window = self.native_window();
        match self
            .execute(X11Operation::ConfigureAcceptFocus {
                window,
                accept_focus,
            })
            .await?
        {
            X11OperationResult::AcceptFocusSet(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn get_accept_focus(&self) -> Result<bool, GdkWindowError> {
        let Some(words) = self.words(b"WM_HINTS", WINDOW_WM_HINTS_ATOM).await? else {
            return Ok(true);
        };
        if words.len() < WINDOW_WM_HINTS_WORDS {
            return Err(GdkWindowError::WrongReply);
        }
        Ok(words[0] & WINDOW_WM_INPUT_FLAG == 0 || words[WINDOW_WM_INPUT_INDEX] != 0)
    }

    pub async fn set_decorations(&self, decorations: u32) -> Result<(), GdkWindowError> {
        let edits = vec![(WINDOW_MOTIF_DECORATIONS_INDEX, decorations)];
        let flag = WINDOW_MOTIF_DECORATIONS_FLAG;
        self.edit_words(b"_MOTIF_WM_HINTS", WINDOW_MOTIF_HINTS_WORDS, edits, flag, 0)
            .await
    }

    pub async fn get_decorations(&self) -> Result<Option<u32>, GdkWindowError> {
        Ok(self.motif_hints().await?.and_then(|words| {
            (words[0] & WINDOW_MOTIF_DECORATIONS_FLAG != 0)
                .then_some(words[WINDOW_MOTIF_DECORATIONS_INDEX])
        }))
    }

    pub async fn set_functions(&self, functions: u32) -> Result<(), GdkWindowError> {
        let edits = vec![(WINDOW_MOTIF_FUNCTIONS_INDEX, functions)];
        let flag = WINDOW_MOTIF_FUNCTIONS_FLAG;
        self.edit_words(b"_MOTIF_WM_HINTS", WINDOW_MOTIF_HINTS_WORDS, edits, flag, 0)
            .await
    }

    pub async fn set_type_hint(&self, hint: GdkWindowTypeHint) -> Result<(), GdkWindowError> {
        let atom = self
            .atom(hint.name(), false)
            .await?
            .ok_or(GdkWindowError::WrongReply)?;
        self.replace_words(b"_NET_WM_WINDOW_TYPE", b"ATOM", vec![atom.id()])
            .await
    }

    pub async fn get_type_hint(&self) -> Result<GdkWindowTypeHint, GdkWindowError> {
        let Some(words) = self.words(b"_NET_WM_WINDOW_TYPE", WINDOW_ATOM_ATOM).await? else {
            return Ok(GdkWindowTypeHint::Normal);
        };
        for word in words {
            for hint in GdkWindowTypeHint::ALL {
                if self
                    .atom(hint.name(), true)
                    .await?
                    .is_some_and(|atom| atom.id() == word)
                {
                    return Ok(hint);
                }
            }
        }
        Ok(GdkWindowTypeHint::Normal)
    }

    /// Whether every named atom is present in this window's _NET_WM_STATE.
    async fn has_state_atoms(&self, names: &[&[u8]]) -> Result<bool, GdkWindowError> {
        let Some(words) = self.words(b"_NET_WM_STATE", WINDOW_ATOM_ATOM).await? else {
            return Ok(false);
        };
        for name in names {
            if !self
                .atom(name, true)
                .await?
                .is_some_and(|atom| words.contains(&atom.id()))
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub async fn state_hint(&self, state: X11WmStateHint) -> Result<bool, GdkWindowError> {
        self.has_state_atoms(&[state.atom_name()]).await
    }

    /// GDK_WINDOW_IS_MAPPED: shown and not withdrawn, whether or not the WM iconified it.
    pub(crate) fn is_logically_mapped(&self) -> bool {
        self.0.state_flags.get() & GDK_WINDOW_STATE_WITHDRAWN == 0
    }

    // WINDOW_IS_TOPLEVEL_OR_FOREIGN: window-manager requests do not apply to child windows.
    fn wm_managed_type(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Err(GdkWindowError::WrongWindowType);
        }
        Ok(())
    }

    // gdk_synthesize_window_state outside native translation: the display's event queue gets
    // the window-state event; a display without a bound queue only updates the cached flags.
    fn synthesize_client_state(&self, unset: u32, set: u32) -> Result<(), GdkWindowError> {
        let queues = self
            .0
            .display
            .native_desktop()
            .and_then(|display| display.bound_event_queues());
        if let Some(queues) = queues {
            return queues.synthesize_window_state(self, unset, set);
        }
        let before = self.0.state_flags.get();
        let after = (before | set) & !unset;
        if after != before {
            self.commit_synthesized_state(after, before);
        }
        Ok(())
    }

    // GDK: a mapped window asks the WM; a hidden one only flips its client-side flag, published
    // by the initial hints on map. Returns whether the window was mapped.
    async fn change_state(
        &self,
        state: X11WmStateHint,
        enabled: bool,
        flag: u32,
    ) -> Result<bool, GdkWindowError> {
        self.wm_managed_type()?;
        if self.is_logically_mapped() {
            self.advise(X11WindowControl::State { state, enabled })
                .await?;
            return Ok(true);
        }
        let (unset, set) = if enabled { (0, flag) } else { (flag, 0) };
        self.synthesize_client_state(unset, set)?;
        Ok(false)
    }

    /// Request an EWMH state; hidden windows keep only the window-state flag or cached hint and
    /// publish it in _NET_WM_STATE when mapped.
    pub async fn set_state_hint(
        &self,
        state: X11WmStateHint,
        enabled: bool,
    ) -> Result<(), GdkWindowError> {
        let hints = &self.0.toplevel_hints;
        let (cached, flag) = match state {
            X11WmStateHint::Modal => (Some(&hints.modal), 0),
            X11WmStateHint::SkipTaskbar => (Some(&hints.skip_taskbar), 0),
            X11WmStateHint::SkipPager => (Some(&hints.skip_pager), 0),
            X11WmStateHint::Sticky => (None, GDK_WINDOW_STATE_STICKY),
            X11WmStateHint::Fullscreen => (None, GDK_WINDOW_STATE_FULLSCREEN),
            X11WmStateHint::Above => (None, GDK_WINDOW_STATE_ABOVE),
            X11WmStateHint::Below => (None, GDK_WINDOW_STATE_BELOW),
            X11WmStateHint::DemandsAttention
            | X11WmStateHint::MaximizedVertical
            | X11WmStateHint::MaximizedHorizontal => (None, 0),
        };
        self.wm_managed_type()?;
        match cached {
            Some(cached) => cached.set(enabled),
            // States GDK has no flag or hint for keep their property on hidden windows.
            None if flag == 0 && !self.is_logically_mapped() => {
                return self.edit_state_atom(state, enabled).await;
            }
            None => {}
        }
        self.change_state(state, enabled, flag).await.map(drop)
    }

    async fn edit_state_atom(
        &self,
        state: X11WmStateHint,
        enabled: bool,
    ) -> Result<(), GdkWindowError> {
        self.hint(X11WindowHintOperation::EditAtoms {
            name: native_hint_name(b"_NET_WM_STATE")?,
            atom: native_hint_name(state.atom_name())?,
            enabled,
        })
        .await
    }

    pub async fn get_modal_hint(&self) -> Result<bool, GdkWindowError> {
        self.live()?;
        Ok(self.0.toplevel_hints.modal.get())
    }

    pub async fn set_modal_hint(&self, value: bool) -> Result<(), GdkWindowError> {
        self.set_state_hint(X11WmStateHint::Modal, value).await
    }

    pub async fn set_keep_above(&self, value: bool) -> Result<(), GdkWindowError> {
        self.keep_layer(X11WmStateHint::Above, X11WmStateHint::Below, value)
            .await
    }

    pub async fn set_keep_below(&self, value: bool) -> Result<(), GdkWindowError> {
        self.keep_layer(X11WmStateHint::Below, X11WmStateHint::Above, value)
            .await
    }

    // GDK: keeping a window above drops "below" first, and the reverse.
    async fn keep_layer(
        &self,
        layer: X11WmStateHint,
        opposite: X11WmStateHint,
        value: bool,
    ) -> Result<(), GdkWindowError> {
        if value {
            self.set_state_hint(opposite, false).await?;
        }
        self.set_state_hint(layer, value).await
    }

    pub async fn set_skip_taskbar_hint(&self, value: bool) -> Result<(), GdkWindowError> {
        self.set_state_hint(X11WmStateHint::SkipTaskbar, value)
            .await
    }

    pub async fn set_skip_pager_hint(&self, value: bool) -> Result<(), GdkWindowError> {
        self.set_state_hint(X11WmStateHint::SkipPager, value).await
    }

    pub async fn fullscreen(&self) -> Result<(), GdkWindowError> {
        self.set_state_hint(X11WmStateHint::Fullscreen, true)
            .await?;
        if self.get_fullscreen_mode() == GdkFullscreenMode::AllMonitors
            && self.is_logically_mapped()
        {
            self.apply_fullscreen_mode().await?;
        }
        Ok(())
    }

    // GDK's set_initial_hints: before each map of a withdrawn toplevel the window-state flags
    // and cached hints become _NET_WM_STATE, _NET_WM_DESKTOP and the initial WM_HINTS state.
    async fn publish_initial_hints(&self) -> Result<(), GdkWindowError> {
        let flags = self.0.state_flags.get();
        let hints = &self.0.toplevel_hints;
        let mut names: Vec<&[u8]> = Vec::new();
        if flags & GDK_WINDOW_STATE_MAXIMIZED != 0 {
            names.push(X11WmStateHint::MaximizedVertical.atom_name());
            names.push(X11WmStateHint::MaximizedHorizontal.atom_name());
        }
        for (on, state) in [
            (flags & GDK_WINDOW_STATE_ABOVE != 0, X11WmStateHint::Above),
            (flags & GDK_WINDOW_STATE_BELOW != 0, X11WmStateHint::Below),
            (flags & GDK_WINDOW_STATE_STICKY != 0, X11WmStateHint::Sticky),
            (
                flags & GDK_WINDOW_STATE_FULLSCREEN != 0,
                X11WmStateHint::Fullscreen,
            ),
            (hints.modal.get(), X11WmStateHint::Modal),
            (hints.skip_taskbar.get(), X11WmStateHint::SkipTaskbar),
            (hints.skip_pager.get(), X11WmStateHint::SkipPager),
        ] {
            if on {
                names.push(state.atom_name());
            }
        }
        let iconified = flags & GDK_WINDOW_STATE_ICONIFIED != 0;
        if iconified {
            names.push(WINDOW_HIDDEN_STATE_ATOM);
        }
        self.set_initial_iconic(iconified).await?;
        // GDK's WM_HINTS always carry the input hint (accept-focus).
        let input = u32::from(self.get_accept_focus().await?);
        let edits = vec![(WINDOW_WM_INPUT_INDEX, input)];
        self.edit_wm_hints(edits, WINDOW_WM_INPUT_FLAG, 0).await?;
        if names.is_empty() {
            self.delete_hint(b"_NET_WM_STATE").await?;
        } else {
            let mut atoms = Vec::with_capacity(names.len());
            for name in names {
                let atom = self.atom(name, false).await?;
                atoms.push(atom.ok_or(GdkWindowError::WrongReply)?.id());
            }
            self.replace_words(b"_NET_WM_STATE", b"ATOM", atoms).await?;
        }
        if flags & GDK_WINDOW_STATE_STICKY != 0 {
            self.replace_words(b"_NET_WM_DESKTOP", b"CARDINAL", vec![WINDOW_ALL_DESKTOPS])
                .await
        } else {
            self.delete_hint(b"_NET_WM_DESKTOP").await
        }
    }

    pub fn get_fullscreen_mode(&self) -> GdkFullscreenMode {
        self.0.fullscreen_mode.get()
    }

    pub async fn set_fullscreen_mode(&self, mode: GdkFullscreenMode) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.fullscreen_mode.replace(mode) != mode {
            self.apply_fullscreen_mode().await?;
        }
        Ok(())
    }

    // Publish _NET_WM_FULLSCREEN_MONITORS for a mapped toplevel; unmapped ones apply it on map.
    async fn apply_fullscreen_mode(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() != GdkNativeWindowType::Toplevel {
            return Err(GdkWindowError::UnsupportedVisual);
        }
        if !self.is_logically_mapped() {
            return Ok(());
        }
        let edges = match self.get_fullscreen_mode() {
            // GTK's reset convention deliberately uses invalid indices; the
            // EWMH protocol has no defined remove-monitor-constraint message.
            GdkFullscreenMode::CurrentMonitor => [u32::MAX; 4],
            GdkFullscreenMode::AllMonitors => {
                let screens = match self
                    .shape_operation(X11NativeDesktopOperation::XineramaScreens {
                        window: self.native_window(),
                    })
                    .await?
                {
                    X11NativeDesktopResult::XineramaScreens(screens) => screens,
                    _ => return Err(GdkWindowError::WrongReply),
                };
                let edge = |key: fn(&PixelRect) -> i64, maximum: bool| {
                    // Ties keep the first monitor, as in GTK.
                    let best = if maximum {
                        screens.iter().enumerate().rev().max_by_key(|(_, r)| key(r))
                    } else {
                        screens.iter().enumerate().min_by_key(|(_, r)| key(r))
                    };
                    best.map(|(index, _)| index as u32)
                        .ok_or(GdkWindowError::InvalidMonitor)
                };
                [
                    edge(|r: &PixelRect| r.y(), false)?,
                    edge(|r: &PixelRect| r.bottom(), true)?,
                    edge(|r: &PixelRect| r.x(), false)?,
                    edge(|r: &PixelRect| r.right(), true)?,
                ]
            }
        };
        self.advise(X11WindowControl::FullscreenMonitors { edges })
            .await
    }

    /// Move to the monitor's native origin, select current-monitor mode and request fullscreen.
    pub async fn fullscreen_on_monitor(
        &self,
        screen: &GdkNativeScreen,
        index: usize,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        if screen.get_display() != self.0.display.display()
            || self.0.window_type.get() != GdkNativeWindowType::Toplevel
        {
            return Err(GdkWindowError::InvalidMonitor);
        }
        let monitor = screen
            .get_monitor(index)
            .filter(|monitor| monitor.is_valid())
            .ok_or(GdkWindowError::InvalidMonitor)?;
        let bounds = monitor.snapshot().native_bounds;
        if self.get_geometry().await?.native.root != screen.get_root_window() {
            return Err(GdkWindowError::InvalidMonitor);
        }
        let scale = self.get_scale_factor();
        self.move_window(
            scale.physical_to_logical(bounds.x()),
            scale.physical_to_logical(bounds.y()),
        )
        .await?;
        self.set_fullscreen_mode(GdkFullscreenMode::CurrentMonitor)
            .await?;
        self.set_state_hint(X11WmStateHint::Fullscreen, true).await
    }

    pub async fn unfullscreen(&self) -> Result<(), GdkWindowError> {
        self.set_state_hint(X11WmStateHint::Fullscreen, false).await
    }

    pub async fn stick(&self) -> Result<(), GdkWindowError> {
        self.sticky_change(true).await
    }

    pub async fn unstick(&self) -> Result<(), GdkWindowError> {
        self.sticky_change(false).await
    }

    // A mapped sticky change also moves the window to all desktops, or back to the current one
    // when the WM publishes it.
    async fn sticky_change(&self, enabled: bool) -> Result<(), GdkWindowError> {
        if !self
            .change_state(X11WmStateHint::Sticky, enabled, GDK_WINDOW_STATE_STICKY)
            .await?
        {
            return Ok(());
        }
        let desktop = if enabled {
            WINDOW_ALL_DESKTOPS
        } else {
            match self
                .root_word(b"_NET_CURRENT_DESKTOP", WINDOW_CARDINAL_ATOM)
                .await?
            {
                Some(desktop) => desktop,
                None => return Ok(()),
            }
        };
        self.advise(X11WindowControl::Desktop { desktop }).await
    }

    pub async fn set_role(&self, value: Option<&str>) -> Result<(), GdkWindowError> {
        self.set_text_hint(b"WM_WINDOW_ROLE", b"STRING", value)
            .await
    }

    /// gdk_x11_window_set_utf8_property: a UTF8_STRING value, or deletion for None.
    pub(crate) async fn set_utf8_property(
        &self,
        name: &[u8],
        value: Option<&str>,
    ) -> Result<(), GdkWindowError> {
        self.set_text_hint(name, b"UTF8_STRING", value).await
    }

    pub async fn set_startup_id(&self, value: Option<&str>) -> Result<(), GdkWindowError> {
        self.set_text_hint(b"_NET_STARTUP_ID", b"UTF8_STRING", value)
            .await
    }

    /// Publish the UTF8 name and the legacy name as GDK's set_text_property; None deletes
    /// both and lets later titles name the icon again.
    pub async fn set_icon_name(&self, value: Option<&str>) -> Result<(), GdkWindowError> {
        if value.is_some_and(|text| text.contains('\0')) {
            return Err(GdkWindowError::CoordinateRange);
        }
        self.live()?;
        self.0.toplevel_hints.icon_name_set.set(value.is_some());
        self.publish_icon_name(value).await
    }

    async fn publish_icon_name(&self, value: Option<&str>) -> Result<(), GdkWindowError> {
        self.set_text_hint(b"_NET_WM_ICON_NAME", b"UTF8_STRING", value)
            .await?;
        let Some(text) = value else {
            return self.delete_hint(b"WM_ICON_NAME").await;
        };
        self.set_text_property(b"WM_ICON_NAME", text).await
    }

    pub async fn set_opacity(&self, value: f64) -> Result<(), GdkWindowError> {
        if !value.is_finite() {
            return Err(GdkWindowError::CoordinateRange);
        }
        let value = value.clamp(0.0, 1.0);
        if value == 1.0 {
            return self.delete_hint(b"_NET_WM_WINDOW_OPACITY").await;
        }
        // GDK converts with a C cast, which truncates: 0.5 is 0x7fffffff.
        let word = (value * WINDOW_OPACITY_MAXIMUM) as u32;
        self.replace_words(b"_NET_WM_WINDOW_OPACITY", b"CARDINAL", vec![word])
            .await
    }

    pub async fn opacity(&self) -> Result<f64, GdkWindowError> {
        let value = self
            .words(b"_NET_WM_WINDOW_OPACITY", WINDOW_CARDINAL_ATOM)
            .await?;
        Ok(value
            .and_then(|words| words.first().copied())
            .map_or(1.0, |value| f64::from(value) / WINDOW_OPACITY_MAXIMUM))
    }

    pub async fn set_opaque_region(
        &self,
        rectangles: Option<&[PixelRect]>,
    ) -> Result<(), GdkWindowError> {
        // GDK X11 writes an empty CARDINAL list for no region, as for an empty one.
        let rectangles = rectangles.unwrap_or_default();
        let mut words = Vec::new();
        for rectangle in rectangles {
            let rectangle = self
                .get_scale_factor()
                .snap_rect(*rectangle)
                .map_err(|_| GdkWindowError::CoordinateRange)?;
            let signed = |value: i64| {
                i32::try_from(value)
                    .map(|value| value as u32)
                    .map_err(|_| GdkWindowError::CoordinateRange)
            };
            words.extend([
                signed(rectangle.x())?,
                signed(rectangle.y())?,
                rectangle.width(),
                rectangle.height(),
            ]);
        }
        self.replace_words(b"_NET_WM_OPAQUE_REGION", b"CARDINAL", words)
            .await
    }

    /// Publish _NET_WM_ICON as width, height and sRGB ARGB words for each image.
    pub async fn set_icon_list(
        &self,
        images: &[std::sync::Arc<crate::image::ImagePixels>],
    ) -> Result<(), GdkWindowError> {
        if images.is_empty() {
            return self.delete_hint(b"_NET_WM_ICON").await;
        }
        let mut words = Vec::new();
        for image in images {
            words.extend([image.dimensions().width(), image.dimensions().height()]);
            for pixel in image.surface().pixels() {
                let unit = |channel: u8| f64::from(channel) / WINDOW_ALPHA_SCALE;
                let color = crate::color::ProfiledColor::new(
                    [unit(pixel.red), unit(pixel.green), unit(pixel.blue)],
                    unit(pixel.alpha),
                    image.profile(),
                )
                .map_err(|_| GdkWindowError::CoordinateRange)?
                .convert(crate::color::RgbProfile::Srgb)
                .color
                .to_pixel();
                words.push(
                    (u32::from(color.alpha) << WINDOW_ICON_ALPHA_SHIFT)
                        | (u32::from(color.red) << WINDOW_ICON_RED_SHIFT)
                        | (u32::from(color.green) << WINDOW_ICON_GREEN_SHIFT)
                        | u32::from(color.blue),
                );
            }
        }
        self.replace_words(b"_NET_WM_ICON", b"CARDINAL", words)
            .await
    }

    pub async fn set_transient_for(
        &self,
        parent: Option<&GdkWindow>,
    ) -> Result<(), GdkWindowError> {
        match parent {
            Some(parent) => {
                self.same_display(parent)?;
                parent.live()?;
                let id = parent.native_window().id();
                self.replace_words(b"WM_TRANSIENT_FOR", b"WINDOW", vec![id])
                    .await
            }
            None => self.delete_hint(b"WM_TRANSIENT_FOR").await,
        }
    }

    pub async fn set_native_group(&self, group: &GdkWindow) -> Result<(), GdkWindowError> {
        self.same_display(group)?;
        group.live()?;
        let edits = vec![(WINDOW_WM_GROUP_INDEX, group.native_window().id())];
        self.edit_wm_hints(edits, WINDOW_WM_GROUP_FLAG, 0).await
    }

    pub async fn set_urgency_hint(&self, value: bool) -> Result<(), GdkWindowError> {
        let flags = if value { WINDOW_WM_URGENCY_FLAG } else { 0 };
        self.edit_wm_hints(Vec::new(), flags, WINDOW_WM_URGENCY_FLAG)
            .await
    }

    pub async fn urgency_hint(&self) -> Result<bool, GdkWindowError> {
        let words = self.words(b"WM_HINTS", WINDOW_WM_HINTS_ATOM).await?;
        Ok(words
            .and_then(|words| words.first().copied())
            .is_some_and(|flags| flags & WINDOW_WM_URGENCY_FLAG != 0))
    }

    pub async fn set_initial_iconic(&self, iconic: bool) -> Result<(), GdkWindowError> {
        let state = if iconic {
            WINDOW_WM_ICONIC_STATE
        } else {
            WINDOW_WM_NORMAL_STATE
        };
        let edits = vec![(WINDOW_WM_INITIAL_STATE_INDEX, state)];
        self.edit_wm_hints(edits, WINDOW_WM_INITIAL_STATE_FLAG, 0)
            .await
    }

    pub async fn set_focus_on_map(&self, value: bool) -> Result<(), GdkWindowError> {
        if self.0.focus_on_map.replace(value) != value {
            self.synchronize_focus_on_map().await?;
        }
        Ok(())
    }

    pub async fn get_focus_on_map(&self) -> Result<bool, GdkWindowError> {
        Ok(self.0.focus_on_map.get())
    }

    // As in GTK, a toplevel that must not take focus on map publishes user time zero.
    async fn synchronize_focus_on_map(&self) -> Result<(), GdkWindowError> {
        if self.0.focus_on_map.get()
            || self.is_destroyed()
            || !matches!(
                self.0.window_type.get(),
                GdkNativeWindowType::Toplevel | GdkNativeWindowType::Foreign
            )
        {
            return Ok(());
        }
        self.set_user_time(X11FocusTime::current_time()).await
    }

    /// The user time goes to the _NET_WM_USER_TIME_WINDOW when the window manager supports it,
    /// else to the window itself, as gdk_x11_window_set_user_time.
    pub async fn set_user_time(&self, time: X11FocusTime) -> Result<(), GdkWindowError> {
        let words = vec![time.value()];
        if let Some(window) = self.0.user_time_window.get() {
            if self
                .window_manager_supports(b"_NET_WM_USER_TIME_WINDOW")
                .await?
            {
                return self
                    .change_words_on(window, b"_NET_WM_USER_TIME", b"CARDINAL", words)
                    .await;
            }
        }
        self.replace_words(b"_NET_WM_USER_TIME", b"CARDINAL", words)
            .await
    }

    // GDK X11's focus window: an input-only pixel just outside the toplevel, mapped, and
    // published as the toplevel's _NET_WM_USER_TIME_WINDOW.
    async fn create_user_time_window(&self) -> Result<(), GdkWindowError> {
        let geometry = X11WindowGeometry {
            x: USER_TIME_WINDOW_ORIGIN,
            y: USER_TIME_WINDOW_ORIGIN,
            width: USER_TIME_WINDOW_EDGE,
            height: USER_TIME_WINDOW_EDGE,
        };
        let events = X11EventMask::from_bits(0).map_err(GdkWindowError::Native)?;
        let operation = X11Operation::CreateChildInput {
            parent: self.native_window(),
            geometry,
            events,
        };
        let window = match self.execute(operation).await? {
            X11OperationResult::ChildWindowCreated { window, .. }
            | X11OperationResult::InputWindowCreated { window, .. } => window,
            _ => return Err(GdkWindowError::WrongReply),
        };
        self.0.user_time_window.set(Some(window));
        match self.execute(X11Operation::Map(window)).await? {
            X11OperationResult::Mapped(_) => {}
            _ => return Err(GdkWindowError::WrongReply),
        }
        self.replace_words(b"_NET_WM_USER_TIME_WINDOW", b"WINDOW", vec![window.id()])
            .await
    }

    async fn change_words_on(
        &self,
        window: X11Window,
        name: &[u8],
        property_type: &[u8],
        words: Vec<u32>,
    ) -> Result<(), GdkWindowError> {
        let property = self.atom(name, false).await?;
        let property_type = self.atom(property_type, false).await?;
        let (Some(property), Some(property_type)) = (property, property_type) else {
            return Err(GdkWindowError::WrongReply);
        };
        let data =
            crate::x11::X11PropertyData::from_words(words).map_err(GdkWindowError::Native)?;
        match self
            .execute(X11Operation::ChangeProperty {
                window,
                property,
                property_type,
                data,
            })
            .await?
        {
            X11OperationResult::PropertyChanged(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn begin_resize_drag(
        &self,
        direction: crate::x11::X11ResizeEdge,
        button: u8,
        root_x: f64,
        root_y: f64,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        let pointer = self.core_pointer()?.clone();
        self.resize_drag(&pointer, direction, button, root_x, root_y, time)
            .await
    }

    async fn resize_drag(
        &self,
        device: &GdkDevice,
        direction: crate::x11::X11ResizeEdge,
        button: u8,
        root_x: f64,
        root_y: f64,
        time: X11FocusTime,
    ) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        let scale = self.get_root_scale_factor();
        let action = X11WindowControl::Resize {
            direction,
            button,
            root_x: native_root_coordinate(scale, root_x)?,
            root_y: native_root_coordinate(scale, root_y)?,
            time,
        };
        if self.control(action).await? {
            return Ok(());
        }
        self.emulate_move_resize(device, Some(direction), button, root_x, root_y)
            .await
    }

    /// Frame bounds from _NET_FRAME_EXTENTS, else from the outermost non-root ancestor.
    pub async fn get_frame_extents(&self) -> Result<crate::geometry::LogicalRect, GdkWindowError> {
        let geometry = self.get_geometry().await?;
        let scale = self.get_root_scale_factor();
        let words = self
            .words(b"_NET_FRAME_EXTENTS", WINDOW_CARDINAL_ATOM)
            .await?;
        let bounds = if let Some(words) = words {
            if words.len() != WINDOW_FRAME_EXTENT_WORDS {
                return Err(GdkWindowError::WrongReply);
            }
            let origin = self.get_origin().await?;
            let [left, right, top, bottom] = [words[0], words[1], words[2], words[3]];
            let extent = |base: u16, a: u32, b: u32| {
                u32::from(base)
                    .checked_add(a)
                    .and_then(|value| value.checked_add(b))
                    .ok_or(GdkWindowError::CoordinateRange)
            };
            PixelRect::new(
                i64::from(native_root_coordinate(scale, origin.x)?) - i64::from(left),
                i64::from(native_root_coordinate(scale, origin.y)?) - i64::from(top),
                extent(geometry.native.geometry.width, left, right)?,
                extent(geometry.native.geometry.height, top, bottom)?,
            )
        } else {
            let display = &self.0.display;
            let mut peer = geometry.native.window;
            let mut observation = geometry.native;
            let mut seen = std::collections::BTreeSet::new();
            loop {
                if !seen.insert(peer.id()) {
                    return Err(GdkWindowError::WrongReply);
                }
                let tree = display.peer_tree(peer).await?;
                match tree.parent {
                    Some(parent) if parent != tree.root => peer = parent,
                    _ => break,
                }
                observation = display.peer_geometry(peer).await?;
            }
            let border = u32::from(observation.border_width) * 2;
            PixelRect::new(
                i64::from(observation.geometry.x),
                i64::from(observation.geometry.y),
                u32::from(observation.geometry.width) + border,
                u32::from(observation.geometry.height) + border,
            )
        }
        .map_err(|_| GdkWindowError::CoordinateRange)?;
        Ok(crate::geometry::LogicalRect::from_native(bounds, scale))
    }

    pub async fn get_root_origin(&self) -> Result<(f64, f64), GdkWindowError> {
        let bounds = self.get_frame_extents().await?;
        Ok((bounds.x, bounds.y))
    }

    fn same_display(&self, other: &GdkWindow) -> Result<(), GdkWindowError> {
        if Rc::ptr_eq(&self.0.display.0, &other.0.display.0)
            || (self.get_display() == other.get_display()
                && self
                    .0
                    .display
                    .0
                    .worker
                    .shares_connection_with(&other.0.display.0.worker))
        {
            Ok(())
        } else {
            Err(GdkWindowError::WrongDisplay)
        }
    }

    /// False when the WM lacks _NET_ACTIVE_WINDOW; callers then focus the window directly.
    pub async fn request_activation(&self, time: X11FocusTime) -> Result<bool, GdkWindowError> {
        self.control(X11WindowControl::Activate { time }).await
    }

    pub async fn native_transient_for(&self) -> Result<Option<u32>, GdkWindowError> {
        Ok(self
            .words(b"WM_TRANSIENT_FOR", WINDOW_NATIVE_WINDOW_ATOM)
            .await?
            .and_then(|words| words.first().copied()))
    }

    pub async fn native_role(&self) -> Result<Option<String>, GdkWindowError> {
        self.text_property(b"WM_WINDOW_ROLE").await
    }

    pub async fn decorated(&self) -> Result<bool, GdkWindowError> {
        Ok(self
            .get_decorations()
            .await?
            .is_none_or(|decorations| decorations != 0))
    }

    pub async fn set_decorated(&self, decorated: bool) -> Result<(), GdkWindowError> {
        self.set_decorations(if decorated {
            WINDOW_MOTIF_ALL_DECORATIONS
        } else {
            0
        })
        .await
    }

    pub fn get_event_compression(&self) -> bool {
        self.0.event_compression.get()
    }

    pub fn set_event_compression(&self, compress: bool) -> Result<(), GdkWindowError> {
        self.live()?;
        self.0.event_compression.set(compress);
        Ok(())
    }

    /// Queue an event for this window; with compression, a motion replaces a queued motion of
    /// the same window, root, state and origin. A refused event is handed back.
    pub fn queue_event(&self, event: X11Event) -> Result<(), (GdkWindowError, X11Event)> {
        if let Err(error) = self.live() {
            return Err((error, event));
        }
        if !self.accepts_event(&event) {
            return Err((GdkWindowError::WrongReply, event));
        }
        let mut pending = self.0.queued_events.borrow_mut();
        if self.get_event_compression() {
            if let Some(previous) = pending.back_mut() {
                if let (X11EventKind::Input(old), X11EventKind::Input(new)) =
                    (&previous.kind, &event.kind)
                {
                    let motion = crate::x11::X11InputKind::Motion;
                    if old.kind == motion
                        && new.kind == motion
                        && old.window == new.window
                        && old.root == new.root
                        && old.state == new.state
                        && old.same_screen == new.same_screen
                        && previous.synthetic == event.synthetic
                    {
                        *previous = event;
                        return Ok(());
                    }
                }
            }
        }
        pending.push_back(event);
        Ok(())
    }

    /// Dispatch queued events in order; a failed event and its successors stay queued.
    pub fn process_queued_events(&self) -> Result<(), GdkWindowError> {
        let mut pending = std::mem::take(&mut *self.0.queued_events.borrow_mut());
        while let Some(event) = pending.pop_front() {
            if let Err(error) = self.dispatch_event(event.clone()) {
                pending.push_front(event);
                let mut queue = self.0.queued_events.borrow_mut();
                pending.append(&mut queue);
                *queue = pending;
                return Err(error);
            }
        }
        Ok(())
    }

    pub async fn set_shadow_width(
        &self,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
    ) -> Result<(), GdkWindowError> {
        let scale = self.get_scale_factor();
        let edge = |value| {
            scale
                .snap_edge(i64::from(value))
                .ok()
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(GdkWindowError::CoordinateRange)
        };
        let edges = vec![edge(left)?, edge(right)?, edge(top)?, edge(bottom)?];
        self.replace_words(b"_GTK_FRAME_EXTENTS", b"CARDINAL", edges)
            .await
    }

    pub async fn maximized(&self) -> Result<bool, GdkWindowError> {
        self.has_state_atoms(&[
            b"_NET_WM_STATE_MAXIMIZED_VERT",
            b"_NET_WM_STATE_MAXIMIZED_HORZ",
        ])
        .await
    }

    pub async fn active(&self) -> Result<bool, GdkWindowError> {
        let active = self
            .root_word(b"_NET_ACTIVE_WINDOW", WINDOW_NATIVE_WINDOW_ATOM)
            .await?;
        Ok(active == Some(self.native_window().id()))
    }

    pub async fn has_toplevel_focus(&self) -> Result<bool, GdkWindowError> {
        let focus = match self.execute(X11Operation::GetInputFocus).await? {
            X11OperationResult::InputFocusObserved(state) => state.focus,
            _ => return Err(GdkWindowError::WrongReply),
        };
        let crate::x11::X11ObservedFocus::Window(mut window) = focus else {
            return Ok(false);
        };
        let mut seen = std::collections::BTreeSet::new();
        loop {
            if window.id() == self.native_window().id() {
                return Ok(true);
            }
            if !seen.insert(window.id()) {
                return Err(GdkWindowError::WrongReply);
            }
            let tree = self.0.display.peer_tree(window).await?;
            match tree.parent {
                Some(parent) if parent != tree.root => window = parent,
                _ => return Ok(false),
            }
        }
    }

    pub async fn normal_size_hints(
        &self,
    ) -> Result<crate::x11::X11NormalSizeHints, GdkWindowError> {
        let Some(words) = self
            .words(b"WM_NORMAL_HINTS", WINDOW_WM_SIZE_HINTS_ATOM)
            .await?
        else {
            return Ok(crate::x11::X11NormalSizeHints::unconstrained());
        };
        if words.len() < crate::x11::X11_NORMAL_SIZE_HINT_WORDS {
            return Err(GdkWindowError::WrongReply);
        }
        let size = |flag: u32, pair: usize| {
            if words[0] & flag == 0 {
                return Ok(None);
            }
            PixelDimensions::new(words[pair], words[pair + 1])
                .map(Some)
                .map_err(|_| GdkWindowError::CoordinateRange)
        };
        let minimum = size(NORMAL_HINT_MIN_SIZE, NORMAL_HINT_MIN_PAIR)?;
        let maximum = size(NORMAL_HINT_MAX_SIZE, NORMAL_HINT_MAX_PAIR)?;
        crate::x11::X11NormalSizeHints::new(minimum, maximum).map_err(GdkWindowError::Native)
    }

    pub async fn apply_normal_size_hints(
        &self,
        hints: crate::x11::X11NormalSizeHints,
    ) -> Result<(), GdkWindowError> {
        let window = self.native_window();
        match self
            .execute(X11Operation::SetNormalSizeHints { window, hints })
            .await?
        {
            X11OperationResult::NormalSizeHintsSet(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn set_deletable(&self, value: bool) -> Result<(), GdkWindowError> {
        let policy = if value {
            crate::x11::X11CloseButtonPolicy::Enabled
        } else {
            crate::x11::X11CloseButtonPolicy::Disabled
        };
        let window = self.native_window();
        match self
            .execute(X11Operation::ConfigureCloseButton { window, policy })
            .await?
        {
            X11OperationResult::CloseButtonSet(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn deletable(&self) -> Result<bool, GdkWindowError> {
        let Some(words) = self.motif_hints().await? else {
            return Ok(true);
        };
        if words[0] & WINDOW_MOTIF_FUNCTIONS_FLAG == 0 {
            return Ok(true);
        }
        let functions = words[WINDOW_MOTIF_FUNCTIONS_INDEX];
        let close = functions & WINDOW_MOTIF_CLOSE_FUNCTION != 0;
        // MWM_FUNC_ALL inverts the meaning of the other function bits.
        Ok(close != (functions & WINDOW_MOTIF_ALL_FUNCTIONS != 0))
    }

    pub async fn set_hide_titlebar_when_maximized(
        &self,
        enabled: bool,
    ) -> Result<(), GdkWindowError> {
        let words = vec![u32::from(enabled)];
        self.replace_words(b"_GTK_HIDE_TITLEBAR_WHEN_MAXIMIZED", b"CARDINAL", words)
            .await
    }

    async fn maximize_change(&self, enabled: bool) -> Result<(), GdkWindowError> {
        self.wm_managed_type()?;
        if self.is_logically_mapped() {
            return self
                .advise(if enabled {
                    X11WindowControl::Maximize
                } else {
                    X11WindowControl::Restore
                })
                .await;
        }
        let flag = GDK_WINDOW_STATE_MAXIMIZED;
        let (unset, set) = if enabled { (0, flag) } else { (flag, 0) };
        self.synthesize_client_state(unset, set)
    }
}

impl GdkWindow {
    pub fn get_cursor(&self) -> Result<Option<GdkCursor>, GdkWindowError> {
        Ok(self.0.cursor.borrow().clone())
    }

    /// Handlers run after every set_cursor on a live window, as notify::cursor does.
    pub fn connect_cursor_notify(&self, callback: impl Fn(&GdkWindow) + 'static) -> HandlerId {
        self.0.cursor_notify.connect(callback)
    }

    pub fn disconnect_cursor_notify(&self, handler: HandlerId) -> bool {
        self.0.cursor_notify.disconnect(handler)
    }

    /// The requested cursor is stored and notified before native installation; a device cursor
    /// set for the core pointer overrides it on the server.
    pub async fn set_cursor(&self, cursor: Option<&GdkCursor>) -> Result<(), GdkWindowError> {
        self.live()?;
        if cursor.is_some_and(|cursor| cursor.get_display() != &self.get_display()) {
            return Err(GdkWindowError::WrongDisplay);
        }
        self.0.cursor.replace(cursor.cloned());
        self.0
            .cursor_epoch
            .set(self.0.cursor_epoch.get().wrapping_add(1));
        self.0.cursor_notify.emit(self);
        self.install_current_cursor().await
    }

    // The toolkit toplevel supplies a scale-aware default without changing the public cursor
    // request (None still means inherit). Explicit window and device cursors take precedence.
    pub(crate) async fn set_inherited_cursor(
        &self,
        cursor: &GdkCursor,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        if cursor.get_display() != &self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        self.0.inherited_cursor.replace(Some(cursor.clone()));
        self.0
            .cursor_epoch
            .set(self.0.cursor_epoch.get().wrapping_add(1));
        self.install_current_cursor().await
    }

    async fn install_current_cursor(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        let epoch = (self.0.scale_epoch.get(), self.0.cursor_epoch.get());
        let device_override = self
            .0
            .display
            .0
            .core_pointer
            .as_ref()
            .filter(|pointer| pointer.core_pair_authority())
            .map(|pointer| self.get_device_cursor(pointer))
            .transpose()?
            .flatten();
        let effective = device_override
            .or_else(|| self.0.cursor.borrow().clone())
            .or_else(|| self.0.inherited_cursor.borrow().clone());
        let native = match &effective {
            Some(cursor) => Some(
                cursor
                    .prepare_native_at_scale(&self.0.display, self.get_scale_factor())
                    .await
                    .map_err(|error| GdkWindowError::CursorNative(Rc::new(error)))?,
            ),
            None => None,
        };
        self.live()?;
        if epoch != (self.0.scale_epoch.get(), self.0.cursor_epoch.get()) {
            return Ok(());
        }
        let lease = native
            .as_ref()
            .map(|cursor| cursor.lease_for(&self.0.display))
            .transpose()
            .map_err(|error| GdkWindowError::CursorNative(Rc::new(error)))?;
        self.write_cursor_request(X11Operation::InstallOwnedCursor {
            window: self.0.native,
            cursor: lease,
        })
        .await?;
        if epoch == (self.0.scale_epoch.get(), self.0.cursor_epoch.get()) {
            self.0.installed_cursor.replace(native);
        }
        Ok(())
    }

    /// Reinstall requested window and device cursors throughout this native subtree at their
    /// current backing scales, without emitting cursor-property notifications. Low-level owners
    /// call this after changing scale; bound toolkit toplevels do so automatically.
    pub async fn refresh_scaled_cursors(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        for window in self.0.display.registered() {
            if window.is_destroyed() || window.logical_depth_from(self).is_none() {
                continue;
            }
            let policies: Vec<_> = window
                .0
                .device_policies
                .cursors
                .borrow()
                .iter()
                .filter_map(|(device, cursor)| {
                    device
                        .upgrade()
                        .filter(|device| !device.is_retired())
                        .map(|device| (device, cursor.clone()))
                })
                .collect();
            window.install_current_cursor().await?;
            for (device, cursor) in policies {
                if window.0.display.0.core_pointer.as_ref() != Some(&device) {
                    device
                        .set_window_cursor_backend(&window, Some(&cursor))
                        .map_err(GdkWindowError::Device)?;
                }
            }
        }
        Ok(())
    }

    fn cursor_image(
        &self,
        cursor: Option<&GdkCursor>,
    ) -> Result<Option<crate::x11::X11CursorImage>, GdkWindowError> {
        let Some(cursor) = cursor else {
            return Ok(None);
        };
        if cursor.get_display() != &self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        cursor
            .native_first_frame_at_scale(self.get_scale_factor())
            .map(Some)
    }

    async fn write_cursor_request(&self, operation: X11Operation) -> Result<(), GdkWindowError> {
        self.live()?;
        match self.0.display.submit(operation).await? {
            X11OperationResult::CursorInstalled
            | X11OperationResult::Desktop(X11DesktopResult::Native(X11NativeDesktopResult::Done)) => {
                Ok(())
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn shape_operation(
        &self,
        operation: X11NativeDesktopOperation,
    ) -> Result<X11NativeDesktopResult, GdkWindowError> {
        let operation = X11DesktopOperation::Native(operation);
        match self.execute(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::Native(result)) => Ok(result),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn shape_write(
        &self,
        operation: X11NativeDesktopOperation,
    ) -> Result<(), GdkWindowError> {
        match self.shape_operation(operation).await? {
            X11NativeDesktopResult::Done => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Native windows of every other live adopted window on this display.
    fn other_native_windows(&self) -> Vec<X11Window> {
        self.0
            .display
            .0
            .windows
            .borrow()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|window| !window.destroyed.get() && window.native != self.native_window())
            .map(|window| window.native)
            .collect()
    }

    // GDK remove_child_area skips composited children; the server skips input-only ones.
    fn shape_merge_children(&self) -> Vec<X11Window> {
        self.0
            .display
            .0
            .windows
            .borrow()
            .values()
            .filter_map(Weak::upgrade)
            .filter(|window| !window.destroyed.get() && window.native != self.native_window())
            .filter(|window| !window.composite.snapshot().enabled)
            .map(|window| window.native)
            .collect()
    }

    async fn set_shape(
        &self,
        kind: X11ShapeKind,
        rectangles: Option<&[PixelRect]>,
        x: f64,
        y: f64,
    ) -> Result<(), GdkWindowError> {
        let pending = self.queue_shape(kind, rectangles, x, y)?;
        match pending.await.map_err(GdkWindowError::Worker)? {
            X11OperationResult::Desktop(X11DesktopResult::Native(X11NativeDesktopResult::Done)) => {
                Ok(())
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Submit a SHAPE write that survives the caller. While pass-through is active, an input
    /// shape is retained for restoration and the empty pass-through region stays installed.
    pub(crate) fn queue_shape(
        &self,
        kind: X11ShapeKind,
        rectangles: Option<&[PixelRect]>,
        x: f64,
        y: f64,
    ) -> Result<crate::x11_worker::X11DetachedOperation, GdkWindowError> {
        self.live()?;
        let scale = self.get_scale_factor();
        let x = native_coordinate(scale, x)?;
        let y = native_coordinate(scale, y)?;
        let rectangles = rectangles
            .map(|rectangles| {
                rectangles
                    .iter()
                    .map(|rectangle| {
                        scale
                            .snap_rect(*rectangle)
                            .map_err(|_| GdkWindowError::CoordinateRange)
                    })
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;
        if kind == X11ShapeKind::Bounding && self.0.display.0.worker.is_wayland() {
            self.0.raster.rounded.set([0.0; 4]);
            *self.0.raster.bounding.borrow_mut() = rectangles.as_ref().map(|rects| {
                GdkWindowInputShape { rectangles: Some(rects.clone()), x, y }
            });
        }
        let input = kind == X11ShapeKind::Input;
        let operation = if input && self.0.pass_through.get() {
            *self.0.pass_through_restore.borrow_mut() =
                Some(GdkWindowInputShape { rectangles, x, y });
            self.0.input_shape_specified.set(Some(true));
            self.pass_through_input_operation()
        } else {
            if input {
                self.0.input_shape_specified.set(Some(rectangles.is_some()));
            }
            X11NativeDesktopOperation::ShapeSet {
                window: self.native_window(),
                kind,
                rectangles,
                x,
                y,
            }
        };
        let operation = X11DesktopOperation::Native(operation);
        Ok(self
            .0
            .display
            .0
            .worker
            .submit(X11Operation::Desktop(operation))
            .map_err(|error| GdkWindowError::Worker(error.error))?
            .detach())
    }

    /// Clip a native child window's bounding shape to a rounded rectangle at physical device
    /// resolution so transparent corners outside CSS `border-radius` reveal underlying siblings.
    pub(crate) fn queue_rounded_bounding_shape(
        &self,
        logical_width: u32,
        logical_height: u32,
        logical_radii: [f64; 4],
    ) -> Result<crate::x11_worker::X11DetachedOperation, GdkWindowError> {
        self.live()?;
        let scale = self.get_scale_factor();
        let factor = f64::from(scale.numerator()) / f64::from(scale.denominator());
        if self.0.display.0.worker.is_wayland() {
            self.0.raster.bounding.take();
            self.0.raster.rounded.set(logical_radii);
        }
        let has_radius = logical_radii
            .iter()
            .any(|radius| radius.is_finite() && *radius * factor > 0.5);
        let rectangles = if has_radius && logical_width > 0 && logical_height > 0 {
            let phys_w = u32::from(native_size(scale, f64::from(logical_width))?);
            let phys_h = u32::from(native_size(scale, f64::from(logical_height))?);
            let phys_radii = logical_radii.map(|radius| radius * factor);
            Some(rounded_rect_scanlines(phys_w, phys_h, phys_radii))
        } else {
            None
        };
        let operation = X11DesktopOperation::Native(X11NativeDesktopOperation::ShapeSet {
            window: self.native_window(),
            kind: X11ShapeKind::Bounding,
            rectangles,
            x: 0,
            y: 0,
        });
        Ok(self
            .0
            .display
            .0
            .worker
            .submit(X11Operation::Desktop(operation))
            .map_err(|error| GdkWindowError::Worker(error.error))?
            .detach())
    }

    pub async fn shape_combine_region(
        &self,
        rectangles: Option<&[PixelRect]>,
        x: f64,
        y: f64,
    ) -> Result<(), GdkWindowError> {
        self.set_shape(X11ShapeKind::Bounding, rectangles, x, y)
            .await
    }

    pub async fn input_shape_combine_region(
        &self,
        rectangles: Option<&[PixelRect]>,
        x: f64,
        y: f64,
    ) -> Result<(), GdkWindowError> {
        self.set_shape(X11ShapeKind::Input, rectangles, x, y).await
    }

    /// The server's rectangles of one shape kind (XShapeGetRectangles); an unshaped window
    /// answers its full extent, as X11 does.
    pub async fn shape_rectangles(
        &self,
        kind: X11ShapeKind,
    ) -> Result<Vec<PixelRect>, GdkWindowError> {
        let window = self.get_geometry().await?.native.window;
        match self
            .shape_operation(X11NativeDesktopOperation::ShapeRectangles { window, kind })
            .await?
        {
            X11NativeDesktopResult::ShapeRectangles(rectangles) => Ok(rectangles),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    pub async fn is_shaped(&self) -> Result<bool, GdkWindowError> {
        match self
            .shape_operation(X11NativeDesktopOperation::ShapeQuery {
                window: self.native_window(),
            })
            .await?
        {
            X11NativeDesktopResult::Shaped { bounding, .. } => Ok(bounding),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    // GDK merges with the input shape it recorded; a window without a recorded shape, including
    // an adopted one, merges only its bounding shape and children, as GDK's NULL input shape.
    async fn child_shapes(&self, kind: X11ShapeKind, merge: bool) -> Result<(), GdkWindowError> {
        let input = kind == X11ShapeKind::Input;
        if input && self.0.pass_through.get() {
            return self.pass_through_child_input_shapes(merge).await;
        }
        let parent_input_specified =
            input && merge && self.0.input_shape_specified.get().unwrap_or(false);
        self.shape_write(X11NativeDesktopOperation::ChildShapes {
            window: self.native_window(),
            children: self.shape_merge_children(),
            kind,
            merge,
            parent_input_specified,
        })
        .await?;
        if input {
            self.0.input_shape_specified.set(Some(true));
        }
        Ok(())
    }

    // While pass-through is active the combined region becomes the shape restored afterwards:
    // it is computed on the server from the saved shape, read back, then pass-through reapplied.
    async fn pass_through_child_input_shapes(&self, merge: bool) -> Result<(), GdkWindowError> {
        let saved = self
            .0
            .pass_through_restore
            .borrow()
            .clone()
            .unwrap_or(GdkWindowInputShape {
                rectangles: None,
                x: 0,
                y: 0,
            });
        let window = self.native_window();
        let kind = X11ShapeKind::Input;
        let parent_input_specified = merge && saved.rectangles.is_some();
        self.shape_write(X11NativeDesktopOperation::ShapeSet {
            window,
            kind,
            rectangles: saved.rectangles,
            x: saved.x,
            y: saved.y,
        })
        .await?;
        self.shape_write(X11NativeDesktopOperation::ChildShapes {
            window,
            children: self.shape_merge_children(),
            kind,
            merge,
            parent_input_specified,
        })
        .await?;
        let peer = self.get_geometry().await?.native.window;
        let rectangles = match self
            .shape_operation(X11NativeDesktopOperation::ShapeRectangles { window: peer, kind })
            .await?
        {
            X11NativeDesktopResult::ShapeRectangles(rectangles) => rectangles,
            _ => return Err(GdkWindowError::WrongReply),
        };
        *self.0.pass_through_restore.borrow_mut() = Some(GdkWindowInputShape {
            rectangles: Some(rectangles),
            x: 0,
            y: 0,
        });
        self.0.input_shape_specified.set(Some(true));
        self.shape_write(self.pass_through_input_operation()).await
    }

    pub async fn set_child_shapes(&self) -> Result<(), GdkWindowError> {
        self.child_shapes(X11ShapeKind::Bounding, false).await
    }

    pub async fn merge_child_shapes(&self) -> Result<(), GdkWindowError> {
        self.child_shapes(X11ShapeKind::Bounding, true).await
    }

    pub async fn set_child_input_shapes(&self) -> Result<(), GdkWindowError> {
        self.child_shapes(X11ShapeKind::Input, false).await
    }

    pub async fn merge_child_input_shapes(&self) -> Result<(), GdkWindowError> {
        self.child_shapes(X11ShapeKind::Input, true).await
    }
}

#[derive(Clone, Debug)]
pub struct GdkWindowState {
    pub withdrawn: bool,
    pub iconified: bool,
    pub maximized: bool,
    pub sticky: bool,
    pub fullscreen: bool,
    pub above: bool,
    pub below: bool,
    pub focused: bool,
    pub maximized_horizontally: bool,
    pub maximized_vertically: bool,
    pub edge_constraints: Option<u32>,
    pub native_atoms: Vec<u32>,
    pub icccm_state: Option<u32>,
    pub desktop: Option<u32>,
    pub attributes: X11WindowAttributes,
}

/// A logical child's viewability before a state change, compared after the commit.
pub(crate) struct GdkWindowViewabilityCapture {
    window: GdkWindow,
    was_viewable: bool,
}

impl GdkWindow {
    /// Toolkit-observed flags are independent of the asynchronous server query.
    /// State synthesis and admitted mapping requests update this same authority.
    pub fn get_cached_state_flags(&self) -> u32 {
        self.0.state_flags.get()
    }

    pub fn synthesize_window_state(
        &self,
        queues: &crate::gdk_event::GdkEventQueues,
        unset_flags: u32,
        set_flags: u32,
    ) -> Result<(), GdkWindowError> {
        queues.synthesize_window_state(self, unset_flags, set_flags)
    }

    pub(crate) fn state_synthesis_source(&self) -> Result<(u32, u32, bool), GdkWindowError> {
        self.live()?;
        Ok((
            self.0.state_flags.get(),
            self.0.old_state_flags.get(),
            matches!(
                self.0.window_type.get(),
                GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
            ),
        ))
    }

    pub(crate) fn commit_synthesized_state(&self, state: u32, old: u32) {
        self.0.old_state_flags.set(old);
        self.0.state_flags.set(state);
        self.0.mapped.set(state & GDK_WINDOW_STATE_WITHDRAWN == 0);
    }

    /// Capture logical child descendants, deepest and topmost first, when the withdrawn flag
    /// changes; their native mapping follows their new viewability.
    pub(crate) fn prepare_state_viewability(
        &self,
        after: u32,
    ) -> Result<Vec<GdkWindowViewabilityCapture>, GdkWindowError> {
        if (self.0.state_flags.get() ^ after) & GDK_WINDOW_STATE_WITHDRAWN == 0 {
            return Ok(Vec::new());
        }
        let mut candidates: Vec<_> = self
            .0
            .display
            .registered()
            .into_iter()
            .enumerate()
            .filter(|(_, window)| {
                !window.is_destroyed() && window.0.window_type.get() == GdkNativeWindowType::Child
            })
            .filter_map(|(order, window)| {
                let depth = window.logical_depth_from(self)?;
                Some((depth, order, window))
            })
            .collect();
        candidates.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        candidates
            .into_iter()
            .map(|(_, _, window)| {
                Ok(GdkWindowViewabilityCapture {
                    was_viewable: window.is_logically_viewable()?,
                    window,
                })
            })
            .collect()
    }

    pub(crate) fn reconcile_state_viewability(
        &self,
        candidates: Vec<GdkWindowViewabilityCapture>,
    ) -> Result<(), GdkWindowError> {
        for capture in candidates {
            let child = &capture.window;
            let after = child.is_logically_viewable()?;
            if capture.was_viewable == after {
                continue;
            }
            let operation = if after {
                X11Operation::Map(child.native_window())
            } else {
                X11Operation::WindowCore {
                    window: child.native_window(),
                    operation: X11CoreWindowOperation::Unmap,
                }
            };
            self.0
                .display
                .0
                .worker
                .submit(operation)
                .map_err(|error| GdkWindowError::Worker(error.error))?
                .detach();
        }
        Ok(())
    }

    pub(crate) fn state_event_window(
        &self,
    ) -> Result<crate::gdk_event::GdkEventWindow, GdkWindowError> {
        self.0.display.open_native_desktop()?;
        let screen = self
            .0
            .display
            .native_screen(self.0.screen_root)
            .ok_or(GdkWindowError::WrongDisplay)?;
        let window = crate::gdk_device::GdkDeviceWindow::new(
            &self.get_display(),
            u64::from(self.native_window().id()),
        )
        .map_err(GdkWindowError::Device)?;
        crate::gdk_event::GdkEventWindow::new(
            window,
            screen.identity(),
            self.0.display.0.core_pointer.clone(),
            self.0.display.0.core_keyboard.clone(),
            X11_CONTEXT_MENU_MODIFIERS,
        )
        .map_err(GdkWindowError::Event)
    }

    pub async fn get_state(&self) -> Result<GdkWindowState, GdkWindowError> {
        let attributes = self.attributes().await?;
        let atoms = self
            .words(b"_NET_WM_STATE", WINDOW_ATOM_ATOM)
            .await?
            .unwrap_or_default();
        let first = |words: Option<Vec<u32>>, required: usize| match words {
            None => Ok(None),
            Some(words) if words.len() == required => Ok(words.first().copied()),
            Some(_) => Err(GdkWindowError::WrongReply),
        };
        let wm_state = match self.atom(b"WM_STATE", true).await? {
            Some(atom) => first(
                self.words(b"WM_STATE", atom.id()).await?,
                WINDOW_WM_STATE_WORDS,
            )?,
            None => None,
        };
        let desktop = first(
            self.words(b"_NET_WM_DESKTOP", WINDOW_CARDINAL_ATOM).await?,
            1,
        )?;
        let edges = first(
            self.words(b"_GTK_EDGE_CONSTRAINTS", WINDOW_CARDINAL_ATOM)
                .await?,
            1,
        )?;
        let mut flags = [false; 8];
        for (flag, name) in flags.iter_mut().zip([
            b"_NET_WM_STATE_HIDDEN".as_slice(),
            b"_NET_WM_STATE_MAXIMIZED_HORZ",
            b"_NET_WM_STATE_MAXIMIZED_VERT",
            b"_NET_WM_STATE_STICKY",
            b"_NET_WM_STATE_FULLSCREEN",
            b"_NET_WM_STATE_ABOVE",
            b"_NET_WM_STATE_BELOW",
            b"_NET_WM_STATE_FOCUSED",
        ]) {
            *flag = self
                .atom(name, true)
                .await?
                .is_some_and(|atom| atoms.contains(&atom.id()));
        }
        let [
            hidden,
            horizontal,
            vertical,
            sticky,
            fullscreen,
            above,
            below,
            focused,
        ] = flags;
        let focused = focused || self.has_toplevel_focus().await?;
        Ok(GdkWindowState {
            withdrawn: wm_state == Some(WINDOW_WM_WITHDRAWN_STATE)
                || wm_state.is_none() && attributes.map_state == X11WindowMapState::Unmapped,
            iconified: wm_state == Some(WINDOW_WM_ICONIC_STATE) || hidden,
            maximized: horizontal && vertical,
            sticky: sticky && desktop == Some(WINDOW_ALL_DESKTOPS),
            fullscreen,
            above,
            below,
            focused,
            maximized_horizontally: horizontal,
            maximized_vertically: vertical,
            edge_constraints: edges,
            native_atoms: atoms,
            icccm_state: wm_state,
            desktop,
            attributes,
        })
    }
}

/// GDK X11's focus window: one pixel at (-1, -1) inside its toplevel.
const USER_TIME_WINDOW_ORIGIN: i16 = -1;
const USER_TIME_WINDOW_EDGE: u16 = 1;
const NORMAL_HINT_MIN_SIZE: u32 = 1 << 4;
const NORMAL_HINT_MAX_SIZE: u32 = 1 << 5;
const NORMAL_HINT_RESIZE_INC: u32 = 1 << 6;
const NORMAL_HINT_ASPECT: u32 = 1 << 7;
const NORMAL_HINT_BASE_SIZE: u32 = 1 << 8;
const NORMAL_HINT_GRAVITY: u32 = 1 << 9;
const NORMAL_HINT_USER_POSITION: u32 = 1;
const NORMAL_HINT_USER_SIZE: u32 = 1 << 1;
const NORMAL_HINT_PROGRAM_POSITION: u32 = 1 << 2;
const NORMAL_HINT_MIN_PAIR: usize = 5;
const NORMAL_HINT_MAX_PAIR: usize = 7;
const NORMAL_HINT_INC_PAIR: usize = 9;
const NORMAL_HINT_ASPECT_PAIR: usize = 11;
const NORMAL_HINT_BASE_PAIR: usize = 15;
const NORMAL_HINT_GRAVITY_INDEX: usize = 17;
const NORMAL_HINT_ASPECT_DENOMINATOR: f64 = 65536.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum GdkGravity {
    NorthWest = 1,
    North = 2,
    NorthEast = 3,
    West = 4,
    Center = 5,
    East = 6,
    SouthWest = 7,
    South = 8,
    SouthEast = 9,
    Static = 10,
}

/// Logical client units; publication snaps sizes/increments at this window's scale and writes
/// ICCCM aspect fractions. validate checks a consistent set; publication writes any set as GDK.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GdkGeometryHints {
    pub minimum: Option<(i32, i32)>,
    pub maximum: Option<(i32, i32)>,
    pub base: Option<(i32, i32)>,
    pub increments: Option<(i32, i32)>,
    pub aspect: Option<(f64, f64)>,
    pub gravity: Option<GdkGravity>,
    pub user_position: bool,
    pub user_size: bool,
    pub program_position: bool,
}

fn i32_value(value: i64) -> Result<i32, GdkWindowError> {
    i32::try_from(value).map_err(|_| GdkWindowError::CoordinateRange)
}

impl GdkGeometryHints {
    pub fn validate(self) -> Result<Self, GdkWindowError> {
        let negative = [self.minimum, self.maximum, self.base]
            .into_iter()
            .flatten()
            .any(|pair| pair.0 < 0 || pair.1 < 0);
        let inverted = self
            .minimum
            .zip(self.maximum)
            .is_some_and(|(min, max)| min.0 > max.0 || min.1 > max.1);
        let bad_aspect = self.aspect.is_some_and(|(min, max)| {
            !min.is_finite() || !max.is_finite() || min <= 0.0 || max < min
        });
        if negative || inverted || bad_aspect {
            return Err(GdkWindowError::CoordinateRange);
        }
        Ok(self)
    }

    fn resolved(self) -> ((i64, i64), (i64, i64), (i64, i64), (i64, i64)) {
        let pair = |pair: (i32, i32)| (i64::from(pair.0), i64::from(pair.1));
        (
            pair(self.minimum.or(self.base).unwrap_or((0, 0))),
            pair(self.maximum.unwrap_or((i32::MAX, i32::MAX))),
            pair(self.base.or(self.minimum).unwrap_or((0, 0))),
            pair(
                self.increments
                    .map(|value| (value.0.max(1), value.1.max(1)))
                    .unwrap_or((1, 1)),
            ),
        )
    }

    // GTK3.24 gdkwindow.c order (fvwm/uwm, Copyright 1993 Robert Nation, attribution kept); any
    // input: CLAMP lets the maximum beat a larger minimum, non-positive aspect bounds are ignored.
    pub fn constrain_size(self, width: i32, height: i32) -> Result<(i32, i32), GdkWindowError> {
        let (min, max, base, inc) = self.resolved();
        let clamp = |value: i64, low: i64, high: i64| {
            if value > high {
                high
            } else if value < low {
                low
            } else {
                value
            }
        };
        let mut width = base.0 + (clamp(i64::from(width), min.0, max.0) - base.0) / inc.0 * inc.0;
        let mut height = base.1 + (clamp(i64::from(height), min.1, max.1) - base.1) / inc.1 * inc.1;
        let integral_delta = |value: f64, increment: i64| -> Result<i64, GdkWindowError> {
            if !value.is_finite() || value.abs() > i64::MAX as f64 {
                return Err(GdkWindowError::CoordinateRange);
            }
            ((value / increment as f64).trunc() as i64)
                .checked_mul(increment)
                .ok_or(GdkWindowError::CoordinateRange)
        };
        let aspect = self
            .aspect
            .filter(|(minimum, maximum)| *minimum > 0.0 && *maximum > 0.0);
        if let Some((minimum, maximum)) = aspect {
            if minimum * height as f64 > width as f64 {
                let delta = integral_delta(height as f64 - width as f64 / minimum, inc.1)?;
                if height - delta >= min.1 {
                    height -= delta;
                } else {
                    let delta = integral_delta(height as f64 * minimum - width as f64, inc.0)?;
                    if width + delta <= max.0 {
                        width += delta;
                    }
                }
            }
            if maximum * (height as f64) < width as f64 {
                let delta = integral_delta(width as f64 - height as f64 * maximum, inc.0)?;
                if width - delta >= min.0 {
                    width -= delta;
                } else {
                    let delta = integral_delta(width as f64 / maximum - height as f64, inc.1)?;
                    if height + delta <= max.1 {
                        height += delta;
                    }
                }
            }
        }
        Ok((i32_value(width)?, i32_value(height)?))
    }

    pub fn geometry_units(self, width: i32, height: i32) -> Result<(i32, i32), GdkWindowError> {
        self.validate()?;
        let (_, _, base, inc) = self.resolved();
        let unit = |base: i64, value: i32, increment: i64| {
            i64::from(value)
                .checked_mul(increment)
                .and_then(|value| value.checked_add(base))
                .ok_or(GdkWindowError::CoordinateRange)
                .and_then(i32_value)
        };
        Ok((unit(base.0, width, inc.0)?, unit(base.1, height, inc.1)?))
    }
}

impl GdkWindow {
    /// GDK X11 writes the values unchecked, only the maximum at least one pixel; non-finite
    /// aspect ratios, which a C cast would leave undefined, are refused.
    pub async fn set_geometry_hints(&self, hints: GdkGeometryHints) -> Result<(), GdkWindowError> {
        if hints
            .aspect
            .is_some_and(|(min, max)| !min.is_finite() || !max.is_finite())
        {
            return Err(GdkWindowError::CoordinateRange);
        }
        let scale = self.get_scale_factor();
        let snap = |value: i32| {
            scale
                .snap_edge(i64::from(value))
                .map_err(|_| GdkWindowError::CoordinateRange)
                .and_then(i32_value)
        };
        let mut edits = Vec::new();
        let mut flags = 0;
        let maximum = hints.maximum.map(|value| (value.0.max(1), value.1.max(1)));
        for (pair, index, flag) in [
            (hints.minimum, NORMAL_HINT_MIN_PAIR, NORMAL_HINT_MIN_SIZE),
            (maximum, NORMAL_HINT_MAX_PAIR, NORMAL_HINT_MAX_SIZE),
            (
                hints.increments,
                NORMAL_HINT_INC_PAIR,
                NORMAL_HINT_RESIZE_INC,
            ),
            (hints.base, NORMAL_HINT_BASE_PAIR, NORMAL_HINT_BASE_SIZE),
        ] {
            if let Some((width, height)) = pair {
                let (width, height) = (snap(width)?, snap(height)?);
                edits.extend([(index, width as u32), (index + 1, height as u32)]);
                flags |= flag;
            }
        }
        // As GDK X11, the larger term of each fraction is 65536: ratio/1 up to one, else 1/ratio.
        if let Some((min, max)) = hints.aspect {
            for (offset, ratio) in [min, max].into_iter().enumerate() {
                let (numerator, denominator) = if ratio <= 1.0 {
                    (
                        ratio * NORMAL_HINT_ASPECT_DENOMINATOR,
                        NORMAL_HINT_ASPECT_DENOMINATOR,
                    )
                } else {
                    (
                        NORMAL_HINT_ASPECT_DENOMINATOR,
                        NORMAL_HINT_ASPECT_DENOMINATOR / ratio,
                    )
                };
                // Signed words, as GDK's int fields: non-positive ratios are written too.
                let (numerator, denominator) = (numerator as i32, denominator as i32);
                let index = NORMAL_HINT_ASPECT_PAIR + offset * 2;
                edits.extend([(index, numerator as u32), (index + 1, denominator as u32)]);
            }
            flags |= NORMAL_HINT_ASPECT;
        }
        if let Some(gravity) = hints.gravity {
            edits.push((NORMAL_HINT_GRAVITY_INDEX, gravity as u32));
            flags |= NORMAL_HINT_GRAVITY;
        }
        for (enabled, flag) in [
            (hints.user_position, NORMAL_HINT_USER_POSITION),
            (hints.user_size, NORMAL_HINT_USER_SIZE),
            (hints.program_position, NORMAL_HINT_PROGRAM_POSITION),
        ] {
            if enabled {
                flags |= flag;
            }
        }
        // GDK writes a fresh XSizeHints: every field it does not set is zero.
        let mut words = vec![0; crate::x11::X11_NORMAL_SIZE_HINT_WORDS];
        words[0] = flags;
        for (index, value) in edits {
            words[index] = value;
        }
        self.replace_words(b"WM_NORMAL_HINTS", b"WM_SIZE_HINTS", words)
            .await
    }

    pub async fn keyboard_grab(
        &self,
        owner_events: bool,
        time: X11FocusTime,
    ) -> Result<crate::x11::X11CoreGrabObservation, GdkWindowError> {
        self.live()?;
        let change = self.core_grab_change(false)?;
        let operation = X11NativeDesktopOperation::KeyboardGrab {
            window: self.native_window(),
            owner_events,
            time,
        };
        match self.shape_operation(operation).await? {
            X11NativeDesktopResult::Grab(observation) => {
                self.complete_core_grab(change.as_ref(), observation, owner_events, time);
                Ok(observation)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Grab the core pointer, optionally with a cursor image installed by the same worker job.
    pub async fn pointer_grab(
        &self,
        owner_events: bool,
        events: u16,
        confine_to: Option<&GdkWindow>,
        cursor: Option<&GdkCursor>,
        time: X11FocusTime,
    ) -> Result<crate::x11::X11CoreGrabObservation, GdkWindowError> {
        self.live()?;
        if let Some(confine) = confine_to {
            if confine.get_display() != self.get_display() {
                return Err(GdkWindowError::WrongDisplay);
            }
            confine.live()?;
        }
        let window = self.native_window();
        let operation = match (self.cursor_image(cursor)?, confine_to) {
            (Some(image), Some(confine)) => X11Operation::GrabPointerWithCursorConfined {
                window,
                owner_events,
                events,
                confine_to: confine.native_window(),
                time,
                image,
            },
            (Some(image), None) => X11Operation::GrabPointerWithCursor {
                window,
                owner_events,
                events,
                time,
                image,
            },
            (None, _) => X11Operation::Desktop(X11DesktopOperation::Native(
                X11NativeDesktopOperation::PointerGrab {
                    window,
                    owner_events,
                    events,
                    confine_to: confine_to.map(GdkWindow::native_window),
                    time,
                },
            )),
        };
        let change = self.core_grab_change(true)?;
        let observation = match self.0.display.submit(operation).await {
            Ok(X11OperationResult::PointerCursorGrab(observation)) => Some(observation),
            Ok(X11OperationResult::Desktop(X11DesktopResult::Native(
                X11NativeDesktopResult::Grab(observation),
            ))) => Some(observation),
            Ok(_) => None,
            Err(error) => {
                if let Some(change) = change.as_ref() {
                    change.refused();
                }
                return Err(error);
            }
        };
        match observation.filter(|grab| grab.pointer && grab.window == window) {
            Some(observation) => {
                self.complete_core_grab(change.as_ref(), observation, owner_events, time);
                Ok(observation)
            }
            None => {
                if let Some(change) = change.as_ref() {
                    change.refused();
                }
                Err(GdkWindowError::WrongReply)
            }
        }
    }

    fn core_grab_change(
        &self,
        pointer: bool,
    ) -> Result<Option<crate::gdk_desktop::GdkGrabChange>, GdkWindowError> {
        self.live()?;
        let device = if pointer {
            &self.0.display.0.core_pointer
        } else {
            &self.0.display.0.core_keyboard
        };
        let Some(device) = device.as_ref().filter(|device| !device.is_retired()) else {
            return Ok(None);
        };
        if !device.core_pair_authority() {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        self.get_display()
            .begin_grab_change(device)
            .map(Some)
            .map_err(GdkWindowError::Display)
    }

    fn complete_core_grab(
        &self,
        change: Option<&crate::gdk_desktop::GdkGrabChange>,
        observation: crate::x11::X11CoreGrabObservation,
        owner_events: bool,
        time: X11FocusTime,
    ) {
        let Some(change) = change else {
            return;
        };
        if self.is_destroyed() {
            change.release(None);
        } else if observation.status == crate::x11::X11CoreGrabStatus::Success {
            change.grab(
                u64::from(self.native_window().id()),
                owner_events,
                time.value(),
                Some(observation.request),
                Some(self.downgrade()),
            );
        } else {
            change.refused();
        }
    }
}

/// A union of disjoint physical pixel rectangles.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct GdkWindowRegion {
    rectangles: Vec<PixelRect>,
}

impl GdkWindowRegion {
    pub fn new(rectangles: impl IntoIterator<Item = PixelRect>) -> Self {
        let mut region = Self::default();
        for rectangle in rectangles {
            region.union_rectangle(rectangle);
        }
        region
    }

    pub fn rectangles(&self) -> &[PixelRect] {
        &self.rectangles
    }

    pub fn is_empty(&self) -> bool {
        self.rectangles.is_empty()
    }

    /// Add the parts of the rectangle not already covered, keeping rectangles disjoint.
    pub fn union_rectangle(&mut self, rectangle: PixelRect) {
        if rectangle.is_empty() {
            return;
        }
        // Parent damage often arrives after the individual child clips.
        if self
            .rectangles
            .iter()
            .all(|r| r.intersection(rectangle) == Some(*r))
        {
            self.rectangles.clear();
            self.rectangles.push(rectangle);
            return;
        }
        let mut additions = vec![rectangle];
        for existing in &self.rectangles {
            additions = additions
                .into_iter()
                .flat_map(|addition| subtract_rectangle(addition, *existing))
                .collect();
            if additions.is_empty() {
                return;
            }
        }
        self.rectangles.extend(additions);
    }

    pub fn intersection(&self, bounds: PixelRect) -> Self {
        Self {
            rectangles: self
                .rectangles
                .iter()
                .filter_map(|rectangle| rectangle.intersection(bounds))
                .collect(),
        }
    }

    // Both inputs are disjoint, so their pairwise intersections stay disjoint.
    pub fn intersect_region(&self, other: &Self) -> Self {
        Self {
            rectangles: self
                .rectangles
                .iter()
                .flat_map(|first| {
                    other
                        .rectangles
                        .iter()
                        .filter_map(|second| first.intersection(*second))
                })
                .collect(),
        }
    }

    pub fn intersection_region(&self, other: &Self) -> Self {
        self.intersect_region(other)
    }

    pub fn translated(&self, dx: i64, dy: i64) -> Result<Self, GdkWindowError> {
        let rectangles = self
            .rectangles
            .iter()
            .map(|rectangle| {
                rectangle
                    .translated(dx, dy)
                    .map_err(|_| GdkWindowError::CoordinateRange)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Ok(Self { rectangles })
    }
}

/// The parts of source outside remove: up to four bands above, below, left and right.
fn subtract_rectangle(source: PixelRect, remove: PixelRect) -> Vec<PixelRect> {
    let Some(overlap) = source.intersection(remove) else {
        return vec![source];
    };
    // Every band lies inside the validated source rectangle, so construction cannot fail.
    [
        (source.x(), source.y(), source.right(), overlap.y()),
        (
            source.x(),
            overlap.bottom(),
            source.right(),
            source.bottom(),
        ),
        (source.x(), overlap.y(), overlap.x(), overlap.bottom()),
        (
            overlap.right(),
            overlap.y(),
            source.right(),
            overlap.bottom(),
        ),
    ]
    .into_iter()
    .filter(|(left, top, right, bottom)| left < right && top < bottom)
    .filter_map(|(left, top, right, bottom)| {
        PixelRect::new(left, top, (right - left) as u32, (bottom - top) as u32).ok()
    })
    .collect()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkPatternExtend {
    None,
    Pad,
    Repeat,
    Reflect,
}

enum GdkBackgroundSource {
    Solid(RgbaPixel),
    Rgb16([u16; 3]),
    Rgba(GdkRgba),
    Surface {
        surface: CpuSurface,
        window_to_pattern: crate::vector_transform::VectorTransform,
        extend: GdkPatternExtend,
    },
}

/// Immutable encoded background in physical pixels; RGB16 solids keep precision, quantizing only
/// for CPU pixels. Surface patterns use nearest sampling; no profile conversion or Cairo filtering.
#[derive(Clone)]
pub struct GdkBackgroundPattern(Rc<GdkBackgroundSource>);

const GDK_PATTERN_PIXEL_CENTER: f64 = 0.5;
const GDK_PATTERN_REFLECTION_PERIOD: f64 = 2.0;

impl GdkBackgroundPattern {
    pub fn solid(color: RgbaPixel) -> Self {
        Self(Rc::new(GdkBackgroundSource::Solid(color)))
    }

    pub fn rgb16(red: u16, green: u16, blue: u16) -> Self {
        Self(Rc::new(GdkBackgroundSource::Rgb16([red, green, blue])))
    }

    /// Clamp ordered components (infinities included) keeping signed zero and sub-byte precision.
    /// NaN is refused before any pattern is built (NaN-to-integer is undefined in the cache).
    pub fn rgba(color: GdkRgba) -> Result<Self, GdkWindowError> {
        if [color.red, color.green, color.blue, color.alpha]
            .into_iter()
            .any(f64::is_nan)
        {
            return Err(GdkWindowError::InvalidColor);
        }
        // Comparisons rather than clamp keep a negative zero unchanged.
        let restrict = |value| {
            if value < 0.0 {
                0.0
            } else if value > 1.0 {
                1.0
            } else {
                value
            }
        };
        Ok(Self(Rc::new(GdkBackgroundSource::Rgba(GdkRgba::new(
            restrict(color.red),
            restrict(color.green),
            restrict(color.blue),
            restrict(color.alpha),
        )))))
    }

    pub fn surface(
        surface: CpuSurface,
        pattern_to_window: crate::vector_transform::VectorTransform,
        extend: GdkPatternExtend,
    ) -> Result<Self, GdkWindowError> {
        let window_to_pattern = pattern_to_window
            .inverse()
            .map_err(|_| GdkWindowError::CoordinateRange)?;
        Ok(Self(Rc::new(GdkBackgroundSource::Surface {
            surface,
            window_to_pattern,
            extend,
        })))
    }

    pub fn same_pattern(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// A surface pattern's pixels, pattern-to-window transform and extend; None for solids.
    pub fn surface_source(
        &self,
    ) -> Option<(
        &CpuSurface,
        crate::vector_transform::VectorTransform,
        GdkPatternExtend,
    )> {
        match &*self.0 {
            GdkBackgroundSource::Surface {
                surface,
                window_to_pattern,
                extend,
            } => window_to_pattern
                .inverse()
                .ok()
                .map(|pattern_to_window| (surface, pattern_to_window, *extend)),
            _ => None,
        }
    }

    pub fn solid_color(&self) -> Option<RgbaPixel> {
        match &*self.0 {
            GdkBackgroundSource::Solid(color) => Some(*color),
            GdkBackgroundSource::Rgb16(channels) => {
                let [red, green, blue] = channels.map(|channel| {
                    ((u32::from(channel) * u32::from(u8::MAX) + u32::from(u16::MAX) / 2)
                        / u32::from(u16::MAX)) as u8
                });
                Some(RgbaPixel::new(red, green, blue, u8::MAX))
            }
            GdkBackgroundSource::Rgba(color) => {
                let byte = |channel: f64| (channel * f64::from(u8::MAX)).round() as u8;
                Some(RgbaPixel::new(
                    byte(color.red),
                    byte(color.green),
                    byte(color.blue),
                    byte(color.alpha),
                ))
            }
            GdkBackgroundSource::Surface { .. } => None,
        }
    }

    pub fn rgba_color(&self) -> Option<GdkRgba> {
        match &*self.0 {
            GdkBackgroundSource::Solid(color) => Some(pixel_rgba(*color)),
            GdkBackgroundSource::Rgb16(channels) => {
                let [red, green, blue] =
                    channels.map(|channel| f64::from(channel) / f64::from(u16::MAX));
                Some(GdkRgba::new(red, green, blue, 1.0))
            }
            GdkBackgroundSource::Rgba(color) => Some(*color),
            GdkBackgroundSource::Surface { .. } => None,
        }
    }

    fn sample(&self, x: i64, y: i64) -> Result<RgbaPixel, GdkWindowError> {
        let GdkBackgroundSource::Surface {
            surface,
            window_to_pattern,
            extend,
        } = &*self.0
        else {
            return Ok(self.solid_color().expect("solid background"));
        };
        let point = crate::vector_path::PathPoint::new(
            x as f64 + GDK_PATTERN_PIXEL_CENTER,
            y as f64 + GDK_PATTERN_PIXEL_CENTER,
        )
        .map_err(|_| GdkWindowError::CoordinateRange)?;
        let point = window_to_pattern
            .apply(point)
            .map_err(|_| GdkWindowError::CoordinateRange)?;
        let dimensions = surface.dimensions();
        let coordinate = |value: f64, length: u32| -> Option<u32> {
            let value = value.floor();
            let end = f64::from(length);
            match extend {
                GdkPatternExtend::None => (value >= 0.0 && value < end).then_some(value as u32),
                GdkPatternExtend::Pad => Some(value.clamp(0.0, end - 1.0) as u32),
                GdkPatternExtend::Repeat => Some(value.rem_euclid(end) as u32),
                GdkPatternExtend::Reflect => {
                    let period = end * GDK_PATTERN_REFLECTION_PERIOD;
                    let value = value.rem_euclid(period);
                    Some(if value < end {
                        value
                    } else {
                        period - 1.0 - value
                    } as u32)
                }
            }
        };
        match (
            coordinate(point.x(), dimensions.width()),
            coordinate(point.y(), dimensions.height()),
        ) {
            (Some(x), Some(y)) => surface.pixel(x, y).ok_or(GdkWindowError::CoordinateRange),
            _ => Ok(RgbaPixel::TRANSPARENT),
        }
    }
}

fn pixel_rgba(color: RgbaPixel) -> GdkRgba {
    let unit = |channel| f64::from(channel) / f64::from(u8::MAX);
    GdkRgba::new(
        unit(color.red),
        unit(color.green),
        unit(color.blue),
        unit(color.alpha),
    )
}

// Backing identity outlives individual frames; resizing, reparenting or changing scale retires
// both direct and buffered access. Generation separately identifies the paint/upload owner.
const MAX_RASTER_BACKING_READS: usize = 3;

type NativeDrawFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()>>>;

enum GpuWindowSlot {
    Active(crate::gpu::GpuPresenter),
    Disabled,
}

#[derive(Default)]
struct GdkWindowRaster {
    rounded: Cell<[f64; 4]>,
    bounding: RefCell<Option<GdkWindowInputShape>>,
    backing_epoch: Cell<u64>,
    backing_dimensions: Cell<Option<PixelDimensions>>,
    last_configured: Cell<Option<(X11WindowGeometry, X11Request)>>,
    last_map_request: Cell<Option<X11Request>>,
    last_unmap_request: Cell<Option<X11Request>>,
    generation: Cell<u64>,
    active: Cell<Option<u64>>,
    active_clip: RefCell<Option<GdkWindowRegion>>,
    freeze: Cell<u32>,
    dirty: RefCell<GdkWindowRegion>,
    full_damage: Cell<bool>,
    surface: RefCell<Option<Rc<RefCell<CpuSurface>>>>,
    // Set, with the surface's alpha, once a frame covering the whole surface was uploaded:
    // from then on the surface holds the window's picture.
    whole: Cell<Option<bool>>,
    // Rectangles the server exposed while a frame was in progress, answered when it ends.
    exposed: RefCell<Vec<PixelRect>>,
    graphics: Cell<Option<crate::x11::X11GraphicsContext>>,
    gpu: RefCell<Option<GpuWindowSlot>>,
    gpu_preference: Cell<Option<crate::gpu::GpuPreference>>,
    gpu_applied: Cell<Option<crate::gpu::GpuPreference>>,
    gpu_epoch: Cell<u64>,
    background: RefCell<Option<GdkBackgroundPattern>>,
    invalidate: RefCell<Option<Rc<dyn Fn(&mut GdkWindowRegion)>>>,
    draw: Signal<GdkWindowDraw, Option<NativeDrawFuture>>,
    current: RefCell<Option<WeakGdkDrawingContext>>,
}

struct GdkDrawingContextInner {
    window: GdkWindow,
    backing_epoch: u64,
    generation: u64,
    alpha: bool,
    surface: Rc<RefCell<CpuSurface>>,
    clip: GdkWindowRegion,
    // The region as the frame was begun, which GDK's clip property keeps unclipped.
    requested_clip: GdkWindowRegion,
    valid: Cell<bool>,
    cairo: RefCell<Option<crate::gdk_cairo::GdkRasterContext>>,
    gpu_draw_list: RefCell<Option<crate::gpu::GpuDrawList>>,
}

impl GdkDrawingContextInner {
    fn end_frame(&self) {
        let raster = &self.window.0.raster;
        if raster.active.get() == Some(self.generation) {
            raster.active.set(None);
            raster.active_clip.borrow_mut().take();
        }
    }
}

// Ending a paint revokes caller access before awaiting native work, retaining its upload claim.
// Cancellation must release that claim even when external context clones still exist.
struct GdkFrameUpload {
    context: GdkDrawingContext,
    complete: bool,
}

// Keep the last pass for each Wayland surface until all its virtual children
// have drawn. Earlier passes update only the persistent GPU image. Keeping
// passes separate preserves their scissors, clears and per-pass atlas limits.
#[derive(Default)]
struct GpuFrameBatch(BTreeMap<u32, (GdkWindow, crate::gpu::GpuDrawList)>);

impl GpuFrameBatch {
    fn record(&mut self, window: &GdkWindow, list: crate::gpu::GpuDrawList) {
        let key = window.native_window().id();
        if let Some((previous, pass)) = self.0.insert(key, (window.clone(), list)) {
            previous.render_gpu_pass(&pass, false);
        }
    }

    fn present(self) {
        for (_, (window, pass)) in self.0 {
            window.render_gpu_pass(&pass, true);
        }
    }
}

impl GdkFrameUpload {
    async fn submit(mut self, batch: Option<&mut GpuFrameBatch>) -> Result<(), GdkWindowError> {
        let window = &self.context.0.window;
        let result = window.upload_frame(&self.context, batch).await;
        self.complete = result.is_ok();
        let bounds = self.context.0.surface.borrow().dimensions().bounds();
        if self.complete && self.context.0.clip.rectangles() == [bounds] {
            window.0.raster.whole.set(Some(self.context.0.alpha));
        }
        let exposed = std::mem::take(&mut *window.0.raster.exposed.borrow_mut());
        if self.complete && !exposed.is_empty() {
            self.context.0.end_frame();
            window.answer_exposed(&GdkWindowRegion::new(exposed))?;
        }
        result
    }
}

impl Drop for GdkFrameUpload {
    fn drop(&mut self) {
        self.context.0.end_frame();
        // An incomplete upload repaints everything; a complete one answered these.
        self.context.0.window.0.raster.exposed.borrow_mut().clear();
        if !self.complete && !self.context.0.window.is_destroyed() {
            self.context.0.window.0.raster.full_damage.set(true);
        }
    }
}

struct GdkRasterBacking {
    epoch: u64,
    dimensions: PixelDimensions,
    alpha: bool,
}

/// Physical-pixel clipping belongs to the context. Ending or abandoning a frame
/// invalidates every cloned handle; no caller can obtain an unclipped mutable surface.
#[derive(Clone)]
pub struct GdkDrawingContext(Rc<GdkDrawingContextInner>);

#[derive(Clone)]
pub(crate) struct WeakGdkDrawingContext(Weak<GdkDrawingContextInner>);

impl WeakGdkDrawingContext {
    pub(crate) fn upgrade(&self) -> Option<GdkDrawingContext> {
        self.0.upgrade().map(GdkDrawingContext)
    }
}

impl GdkDrawingContext {
    pub(crate) fn set_gpu_draw_list(&self, list: crate::gpu::GpuDrawList) {
        self.0.gpu_draw_list.replace(Some(list));
    }

    pub(crate) fn take_gpu_draw_list(&self) -> Option<crate::gpu::GpuDrawList> {
        self.0.gpu_draw_list.borrow_mut().take()
    }

    pub fn get_cairo_context(&self) -> Result<crate::gdk_cairo::GdkRasterContext, GdkRasterError> {
        use crate::gdk_cairo::GdkRasterContext;
        if !self.is_valid() {
            return Err(GdkRasterError::InvalidContext);
        }
        if let Some(context) = self.0.cairo.borrow().clone() {
            return Ok(context);
        }
        let context = GdkRasterContext::for_frame(self)?;
        if !self.is_valid() {
            return Err(GdkRasterError::InvalidContext);
        }
        Ok(self.0.cairo.borrow_mut().get_or_insert(context).clone())
    }

    // Raster clipping combines the window's paint region with the context clip.
    pub(crate) fn raster_clip(&self) -> Result<GdkWindowRegion, GdkRasterError> {
        if !self.is_valid() {
            return Err(GdkRasterError::InvalidContext);
        }
        let paint = self.0.window.0.raster.active_clip.borrow();
        let mut clip = paint.clone().ok_or(GdkRasterError::InvalidContext)?;
        for rectangle in self.0.clip.rectangles() {
            clip.union_rectangle(*rectangle);
        }
        Ok(clip)
    }

    pub(crate) fn downgrade(&self) -> WeakGdkDrawingContext {
        WeakGdkDrawingContext(Rc::downgrade(&self.0))
    }

    fn valid_raster(&self) -> Result<(), GdkRasterError> {
        if self.is_valid() {
            Ok(())
        } else {
            Err(GdkRasterError::InvalidContext)
        }
    }

    pub(crate) fn raster_has_alpha(&self) -> Result<bool, GdkRasterError> {
        self.valid_raster()?;
        Ok(self.0.alpha)
    }

    pub(crate) fn raster_dimensions(&self) -> Result<PixelDimensions, GdkRasterError> {
        self.valid_raster()?;
        Ok(self.0.surface.borrow().dimensions())
    }

    pub(crate) fn with_raster_surface<T>(
        &self,
        operation: impl FnOnce(&mut CpuSurface, &GdkWindowRegion) -> Result<T, GdkRasterError>,
    ) -> Result<T, GdkRasterError> {
        self.valid_raster()?;
        let result = operation(&mut self.0.surface.borrow_mut(), &self.0.clip)?;
        self.valid_raster()?;
        Ok(result)
    }

    pub fn get_window(&self) -> GdkWindow {
        self.0.window.clone()
    }

    pub fn get_clip(&self) -> GdkWindowRegion {
        self.0.requested_clip.clone()
    }

    /// The frame's drawable region: the requested clip within the window's pixels.
    pub(crate) fn drawable_clip(&self) -> GdkWindowRegion {
        self.0.clip.clone()
    }

    pub(crate) fn abort(&self) {
        self.0.valid.set(false);
        self.0.end_frame();
        self.0.window.0.raster.full_damage.set(true);
    }

    pub fn is_valid(&self) -> bool {
        self.0.valid.get()
            && self.0.window.live().is_ok()
            && self.0.window.0.raster.backing_epoch.get() == self.0.backing_epoch
            && self.0.window.0.raster.active.get() == Some(self.0.generation)
    }

    fn valid(&self) -> Result<(), GdkWindowError> {
        if self.is_valid() {
            Ok(())
        } else {
            Err(GdkWindowError::InvalidDrawingContext)
        }
    }

    pub fn fill(&self, rectangle: PixelRect, color: RgbaPixel) -> Result<usize, GdkWindowError> {
        self.valid()?;
        let mut surface = self.0.surface.borrow_mut();
        Ok(self
            .0
            .clip
            .rectangles
            .iter()
            .filter_map(|clip| clip.intersection(rectangle))
            .map(|clip| surface.fill_rect(clip, color))
            .sum())
    }

    pub fn paint_pattern(&self, pattern: &GdkBackgroundPattern) -> Result<usize, GdkWindowError> {
        self.valid()?;
        if let Some(color) = pattern.solid_color() {
            let dimensions = self.0.surface.borrow().dimensions();
            return self.fill(dimensions.bounds(), color);
        }
        let mut surface = self.0.surface.borrow_mut();
        let mut count = 0;
        for clip in &self.0.clip.rectangles {
            for y in clip.y()..clip.bottom() {
                for x in clip.x()..clip.right() {
                    surface
                        .set_pixel(x as u32, y as u32, pattern.sample(x, y)?)
                        .map_err(GdkWindowError::Surface)?;
                    count += 1;
                }
            }
        }
        Ok(count)
    }

    pub fn composite(
        &self,
        rectangle: PixelRect,
        color: RgbaPixel,
    ) -> Result<usize, GdkWindowError> {
        self.valid()?;
        let mut surface = self.0.surface.borrow_mut();
        Ok(self
            .0
            .clip
            .rectangles
            .iter()
            .filter_map(|clip| clip.intersection(rectangle))
            .map(|clip| surface.composite_rect(clip, color))
            .sum())
    }

    pub fn blit(
        &self,
        source: &CpuSurface,
        source_rectangle: PixelRect,
        x: i64,
        y: i64,
    ) -> Result<usize, GdkWindowError> {
        self.valid()?;
        let original = source_rectangle;
        let Some(source_rectangle) = source_rectangle.intersection(source.dimensions().bounds())
        else {
            return Ok(0);
        };
        let range = |_| GdkWindowError::CoordinateRange;
        let destination = x
            .checked_add(source_rectangle.x() - original.x())
            .zip(y.checked_add(source_rectangle.y() - original.y()))
            .and_then(|(x, y)| {
                let (width, height) = (source_rectangle.width(), source_rectangle.height());
                PixelRect::new(x, y, width, height).ok()
            })
            .ok_or(GdkWindowError::CoordinateRange)?;
        let mut surface = self.0.surface.borrow_mut();
        let mut count = 0;
        for clip in &self.0.clip.rectangles {
            let Some(clip) = destination.intersection(*clip) else {
                continue;
            };
            let source_clip = PixelRect::new(
                source_rectangle.x() + (clip.x() - destination.x()),
                source_rectangle.y() + (clip.y() - destination.y()),
                clip.width(),
                clip.height(),
            )
            .map_err(range)?;
            count += surface
                .blit(source, source_clip, clip.x(), clip.y())
                .map_err(GdkWindowError::Surface)?;
        }
        Ok(count)
    }
}

impl Drop for GdkDrawingContextInner {
    fn drop(&mut self) {
        self.valid.set(false);
        if self.window.0.raster.active.get() == Some(self.generation) {
            self.end_frame();
            self.window.0.raster.full_damage.set(true);
        }
    }
}

#[derive(Clone)]
pub struct GdkWindowDraw {
    pub window: GdkWindow,
    pub context: GdkDrawingContext,
}

impl GdkWindow {
    /// Explicit physical server readback, independent of the CPU paint cache.
    pub async fn read_image(
        &self,
        rectangle: X11WindowGeometry,
    ) -> Result<crate::surface::CpuSurface, GdkWindowError> {
        self.live()?;
        if self.0.input_only {
            return Err(GdkWindowError::WrongWindowType);
        }
        let window = self.get_geometry().await?.native.window;
        if !self.is_viewable().await? {
            return Err(GdkWindowError::NotViewable);
        }
        match self
            .execute(X11Operation::ReadImage { window, rectangle })
            .await?
        {
            X11OperationResult::ImageReadback(readback) => match *readback {
                Ok(surface) => Ok(surface),
                Err(crate::x11::X11ImageReadbackError::Protocol(error)) => {
                    Err(GdkWindowError::Native(error))
                }
                Err(crate::x11::X11ImageReadbackError::Surface(error)) => {
                    Err(GdkWindowError::Surface(error))
                }
            },
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Allocate an owned CPU image at this window's device scale and frame profile; extents are
    /// logical and fractional scales round outward. Every rendering mode yields the same pixels.
    pub fn create_similar_surface(
        &self,
        content: crate::gdk_cairo::GdkRasterContent,
        width: i32,
        height: i32,
    ) -> Result<crate::gdk_cairo::GdkRasterSurface, GdkRasterError> {
        use crate::gdk_cairo::GdkRasterSurface;
        self.live()?;
        if self.0.input_only {
            return Err(GdkWindowError::WrongWindowType.into());
        }
        if width <= 0 || height <= 0 {
            return Err(GdkRasterError::InvalidSize);
        }
        let scale = self.get_scale_factor();
        let logical = PixelRect::new(0, 0, width as u32, height as u32)?;
        let pixels = scale
            .damage_rect(logical)
            .map_err(|_| GdkRasterError::InvalidSize)?;
        let dimensions = PixelDimensions::new(pixels.width(), pixels.height())?;
        GdkRasterSurface::allocate(dimensions, scale, self.raster_profile(), content)
    }

    /// The native CPU upload/raster path treats untagged device channels as sRGB, shared by frame
    /// vector conversion and factories; not monitor ICC discovery or Cairo font options.
    pub(crate) fn raster_profile(&self) -> crate::color::RgbProfile {
        crate::color::RgbProfile::Srgb
    }

    /// Allocate a CPU image of exactly width x height device pixels in the given content format
    /// (RGB24, A8 or ARGB32); scale zero takes this window's scale as the device scale.
    pub fn create_similar_image_surface(
        &self,
        format: crate::gdk_cairo::GdkRasterContent,
        width: i32,
        height: i32,
        scale: i32,
    ) -> Result<crate::gdk_cairo::GdkRasterSurface, GdkRasterError> {
        self.live()?;
        let scale = match scale {
            0 => self.get_scale_factor(),
            1.. => ScaleFactor::new(scale as u32, 1).map_err(|_| GdkRasterError::InvalidScale)?,
            _ => return Err(GdkRasterError::InvalidScale),
        };
        if width <= 0 || height <= 0 {
            return Err(GdkRasterError::InvalidSize);
        }
        let dimensions = PixelDimensions::new(width as u32, height as u32)?;
        crate::gdk_cairo::GdkRasterSurface::allocate(
            dimensions,
            scale,
            self.raster_profile(),
            format,
        )
    }

    fn invalidate_raster_backing(&self) {
        let raster = &self.0.raster;
        raster
            .backing_epoch
            .set(raster.backing_epoch.get().wrapping_add(1));
        raster.backing_dimensions.set(None);
        let paint = raster.current.borrow_mut().take();
        if let Some(paint) = paint.and_then(|paint| paint.upgrade()) {
            paint.abort();
        }
        raster.active.set(None);
        raster.active_clip.borrow_mut().take();
        raster.surface.borrow_mut().take();
        raster.whole.set(None);
        *raster.dirty.borrow_mut() = GdkWindowRegion::default();
        raster.full_damage.set(true);
    }

    fn observe_raster_size(&self, width: u16, height: u16) {
        let known = self.0.raster.backing_dimensions.get().or_else(|| {
            self.0
                .raster
                .surface
                .borrow()
                .as_ref()
                .map(|surface| surface.borrow().dimensions())
        });
        let changed = known.is_some_and(|dimensions| {
            dimensions.width() != u32::from(width) || dimensions.height() != u32::from(height)
        });
        if changed {
            self.invalidate_raster_backing();
        }
        if let Ok(dimensions) = PixelDimensions::new(u32::from(width), u32::from(height)) {
            self.0.raster.backing_dimensions.set(Some(dimensions));
        }
    }

    // Native queries can yield to a scale/size change. Never allocate from a superseded read.
    async fn raster_backing(&self) -> Result<GdkRasterBacking, GdkWindowError> {
        let cached_dimensions = self.0.raster.backing_dimensions.get().or_else(|| {
            self.0
                .raster
                .surface
                .borrow()
                .as_ref()
                .map(|surface| surface.borrow().dimensions())
        });
        if let (Some(dimensions), Some(visual)) = (cached_dimensions, self.0.native_visual.get()) {
            self.live()?;
            return Ok(GdkRasterBacking {
                epoch: self.0.raster.backing_epoch.get(),
                dimensions,
                alpha: visual.is_rgba_8888(),
            });
        }
        for _ in 0..MAX_RASTER_BACKING_READS {
            let epoch = self.0.raster.backing_epoch.get();
            let geometry = self.get_geometry().await?;
            let visual = self.get_visual().await?;
            self.live()?;
            if epoch != self.0.raster.backing_epoch.get() {
                continue;
            }
            let dimensions = PixelDimensions::new(
                u32::from(geometry.native.geometry.width),
                u32::from(geometry.native.geometry.height),
            )
            .map_err(|_| GdkWindowError::CoordinateRange)?;
            self.0.raster.backing_dimensions.set(Some(dimensions));
            return Ok(GdkRasterBacking {
                epoch,
                dimensions,
                alpha: visual.is_rgba_8888(),
            });
        }
        Err(GdkWindowError::InvalidDrawingContext)
    }

    /// Start the window's single paint frame: the clipped region is cleared and the background
    /// painted; pixels outside the clip keep the previous frame.
    pub async fn begin_draw_frame(
        &self,
        region: &GdkWindowRegion,
    ) -> Result<GdkDrawingContext, GdkWindowError> {
        self.live()?;
        if self.0.input_only {
            return Err(GdkWindowError::WrongWindowType);
        }
        if self.0.raster.active.get().is_some() {
            return Err(GdkWindowError::InvalidDrawingContext);
        }
        let backing = self.raster_backing().await?;
        self.begin_frame_with_backing(region, backing)
    }

    fn begin_frame_with_backing(
        &self,
        region: &GdkWindowRegion,
        backing: GdkRasterBacking,
    ) -> Result<GdkDrawingContext, GdkWindowError> {
        if self.0.raster.active.get().is_some() {
            return Err(GdkWindowError::InvalidDrawingContext);
        }
        let alpha = backing.alpha;
        let clear = if alpha {
            RgbaPixel::TRANSPARENT
        } else {
            self.opaque_clear_pixel()
        };
        let dimensions = backing.dimensions;
        let previous = self.0.raster.surface.borrow().clone();
        let surface = match previous.filter(|surface| surface.borrow().dimensions() == dimensions) {
            Some(surface) => surface,
            None => {
                let surface =
                    CpuSurface::new(dimensions, clear).map_err(GdkWindowError::Surface)?;
                let surface = Rc::new(RefCell::new(surface));
                *self.0.raster.surface.borrow_mut() = Some(surface.clone());
                self.0.raster.whole.set(None);
                surface
            }
        };
        let clip = region.intersection(dimensions.bounds());
        // Each damaged region starts fresh, so translucent redraws cannot build
        // opacity over the previous frame.
        for rectangle in clip.rectangles() {
            surface.borrow_mut().fill_rect(*rectangle, clear);
        }
        let generation = self.0.raster.generation.get() + 1;
        self.0.raster.generation.set(generation);
        self.0.raster.active.set(Some(generation));
        *self.0.raster.active_clip.borrow_mut() = Some(clip.clone());
        let context = GdkDrawingContext(Rc::new(GdkDrawingContextInner {
            window: self.clone(),
            backing_epoch: backing.epoch,
            generation,
            alpha,
            surface,
            clip,
            requested_clip: region.clone(),
            valid: Cell::new(true),
            cairo: RefCell::new(None),
            gpu_draw_list: RefCell::new(None),
        }));
        *self.0.raster.current.borrow_mut() = Some(context.downgrade());
        let background = self.0.raster.background.borrow().clone();
        if let Some(background) = background {
            context.paint_pattern(&background)?;
        }
        Ok(context)
    }

    /// The returned handle is the sole paint session to pass to end_paint.
    pub async fn begin_paint_rect(
        &self,
        rectangle: PixelRect,
    ) -> Result<GdkDrawingContext, GdkWindowError> {
        self.begin_draw_frame(&GdkWindowRegion::new([rectangle]))
            .await
    }

    pub async fn begin_paint_region(
        &self,
        region: &GdkWindowRegion,
    ) -> Result<GdkDrawingContext, GdkWindowError> {
        self.begin_draw_frame(region).await
    }

    pub async fn end_paint(&self, context: GdkDrawingContext) -> Result<(), GdkWindowError> {
        self.end_draw_frame(context).await
    }

    /// Revoke paint access, then upload while retaining the backing claim. Failed or canceled
    /// uploads leave full damage; superseded backing identities cannot submit later rectangles.
    pub async fn end_draw_frame(&self, context: GdkDrawingContext) -> Result<(), GdkWindowError> {
        self.finish_drawing(context)?.submit(None).await
    }

    fn finish_drawing(&self, context: GdkDrawingContext) -> Result<GdkFrameUpload, GdkWindowError> {
        self.live()?;
        if !context.is_valid() || !Rc::ptr_eq(&context.0.window.0, &self.0) {
            return Err(GdkWindowError::InvalidDrawingContext);
        }
        context.0.valid.set(false);
        Ok(GdkFrameUpload {
            context,
            complete: false,
        })
    }

    async fn graphics_context(&self) -> Result<crate::x11::X11GraphicsContext, GdkWindowError> {
        if let Some(graphics) = self.0.raster.graphics.get() {
            return Ok(graphics);
        }
        match self
            .execute(X11Operation::CreateGraphicsContext(self.native_window()))
            .await?
        {
            X11OperationResult::GraphicsContextCreated { context, .. } => {
                self.0.raster.graphics.set(Some(context));
                Ok(context)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    fn check_upload_backing(&self, context: &GdkDrawingContext) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.raster.backing_epoch.get() != context.0.backing_epoch
            || self.0.raster.active.get() != Some(context.0.generation)
        {
            return Err(GdkWindowError::InvalidDrawingContext);
        }
        Ok(())
    }

    /// Returns the effective hardware acceleration preference for this window
    /// (per-window override if set, otherwise the global [`crate::gpu::gpu_preference`]).
    pub fn gpu_preference(&self) -> crate::gpu::GpuPreference {
        self.0
            .raster
            .gpu_preference
            .get()
            .unwrap_or_else(crate::gpu::gpu_preference)
    }

    /// Returns this window's explicit per-window hardware acceleration override, if any.
    pub fn gpu_preference_override(&self) -> Option<crate::gpu::GpuPreference> {
        self.0.raster.gpu_preference.get()
    }

    /// Overrides the hardware acceleration backend for this window (`Some(Auto | Vulkan | OpenGl | Cpu)`),
    /// or clears the override (`None`) to follow the global [`crate::gpu::set_gpu_preference`] setting.
    /// Any active GPU surface is cleanly released so the next frame switches immediately.
    pub fn set_gpu_preference(&self, preference: Option<crate::gpu::GpuPreference>) {
        self.0.raster.gpu_preference.set(preference);
        self.reset_gpu_presenter();
    }

    pub(crate) fn reset_gpu_presenter(&self) {
        self.0.raster.gpu.borrow_mut().take();
        self.0.raster.gpu_applied.set(None);
        self.0.raster.gpu_epoch.set(0);
        self.0.raster.full_damage.set(true);
        self.0.raster.whole.set(None);
    }

    /// Returns the active GPU presentation backend for this window, if initialized.
    pub fn active_gpu_backend(&self) -> Option<crate::gpu::GpuBackendKind> {
        match self.0.raster.gpu.borrow().as_ref() {
            Some(GpuWindowSlot::Active(presenter)) => Some(presenter.backend()),
            _ => None,
        }
    }

    /// Returns full device/driver info for this window's active GPU backend, if accelerated.
    pub fn gpu_device_info(&self) -> Option<crate::gpu::GpuDeviceInfo> {
        match self.0.raster.gpu.borrow().as_ref() {
            Some(GpuWindowSlot::Active(presenter)) => Some(presenter.device_info().clone()),
            _ => None,
        }
    }

    pub(crate) fn opaque_clear_pixel(&self) -> RgbaPixel {
        self.0
            .raster
            .background
            .borrow()
            .as_ref()
            .and_then(GdkBackgroundPattern::rgba_color)
            .map(|color| {
                let channel = |v: f64| (v.clamp(0.0, 1.0) * f64::from(u8::MAX)).round() as u8;
                RgbaPixel::new(
                    channel(color.red),
                    channel(color.green),
                    channel(color.blue),
                    u8::MAX,
                )
            })
            .unwrap_or(RgbaPixel::BLACK)
    }

    pub(crate) fn mark_tree_full_damage(&self) {
        self.0.raster.full_damage.set(true);
        let registered = self.0.display.registered();
        let mut pending = vec![self.native_window().id()];
        while let Some(parent_id) = pending.pop() {
            for child in &registered {
                if child.0.logical_parent.get() == Some(parent_id) && !child.is_destroyed() {
                    if !child.0.input_only {
                        child.0.raster.full_damage.set(true);
                    }
                    pending.push(child.native_window().id());
                }
            }
        }
    }

    fn ensure_gpu_presenter(&self, width: u32, height: u32, alpha: bool) -> bool {
        if self.0.input_only
            || alpha
            || width < 64
            || height < 64
            || self.0.window_type.get() != GdkNativeWindowType::Toplevel
        {
            return false;
        }
        let pref = self.gpu_preference();
        let epoch = crate::gpu::gpu_preference_epoch();
        let mut slot = self.0.raster.gpu.borrow_mut();
        if slot.is_some()
            && (self.0.raster.gpu_applied.get() != Some(pref)
                || self.0.raster.gpu_epoch.get() != epoch)
        {
            // Cleanly drop the previous Vulkan/OpenGL presenter before creating the new backend.
            *slot = None;
            self.0.raster.full_damage.set(true);
            self.0.raster.whole.set(None);
        }
        if slot.is_none() {
            self.0.raster.gpu_applied.set(Some(pref));
            self.0.raster.gpu_epoch.set(epoch);
            if pref == crate::gpu::GpuPreference::Cpu {
                *slot = Some(GpuWindowSlot::Disabled);
                return false;
            }
            #[cfg(target_os = "linux")]
            let (presenter_result, wayland_win_id) = if let Some(handles) = self
                .0
                .display
                .0
                .worker
                .wayland_surface(self.native_window().id())
            {
                (
                    crate::gpu::GpuPresenter::for_wayland_surface(handles, width, height, pref),
                    Some(self.native_window().id()),
                )
            } else {
                let display_name = self.0.display.0.display.name();
                let display_opt = (!display_name.is_empty()).then_some(display_name);
                (
                    crate::gpu::GpuPresenter::for_x11_window(
                        display_opt,
                        self.native_window().id(),
                        width,
                        height,
                        pref,
                    ),
                    None,
                )
            };
            #[cfg(not(target_os = "linux"))]
            let (presenter_result, wayland_win_id) = {
                let display_name = self.0.display.0.display.name();
                let display_opt = (!display_name.is_empty()).then_some(display_name);
                (
                    crate::gpu::GpuPresenter::for_x11_window(
                        display_opt,
                        self.native_window().id(),
                        width,
                        height,
                        pref,
                    ),
                    None::<u32>,
                )
            };
            match presenter_result {
                Ok(presenter) => {
                    #[cfg(target_os = "linux")]
                    if let Some(wl_id) = wayland_win_id {
                        self.0.display.0.worker.mark_wayland_gpu_bound(wl_id);
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = wayland_win_id;
                    *slot = Some(GpuWindowSlot::Active(presenter));
                }
                Err(_) => {
                    *slot = Some(GpuWindowSlot::Disabled);
                    return false;
                }
            }
        }
        matches!(slot.as_ref(), Some(GpuWindowSlot::Active(_)))
    }

    /// Prepares GPU 2D widget rendering for this window when a hardware 2D shader backend
    /// is available. Returns `Some(needs_full_redraw)` when GPU 2D should record the frame,
    /// or `None` to fall back cleanly to smooth CPU rendering.
    pub(crate) fn begin_gpu_2d_frame(
        &self,
        width: u32,
        height: u32,
        alpha: bool,
    ) -> Option<bool> {
        if !self.ensure_gpu_presenter(width, height, alpha) {
            return None;
        }
        let slot = self.0.raster.gpu.borrow();
        match slot.as_ref() {
            Some(GpuWindowSlot::Active(presenter)) if presenter.supports_draw_list() => {
                Some(presenter.needs_full_redraw(width, height))
            }
            _ => None,
        }
    }

    fn render_gpu_pass(&self, list: &crate::gpu::GpuDrawList, present: bool) -> bool {
        let mut slot = self.0.raster.gpu.borrow_mut();
        let rendered = match slot.as_mut() {
            Some(GpuWindowSlot::Active(presenter)) if presenter.supports_draw_list() => {
                presenter.render_pass(list, present).is_ok()
            }
            _ => return false,
        };
        if !rendered {
            self.0.raster.full_damage.set(true);
            *slot = Some(GpuWindowSlot::Disabled);
        }
        rendered
    }

    fn try_gpu_present(
        &self,
        source: &CpuSurface,
        alpha: bool,
        dirty: Option<PixelRect>,
    ) -> bool {
        let dims = source.dimensions();
        if !self.ensure_gpu_presenter(dims.width(), dims.height(), alpha) {
            return false;
        }
        let mut slot = self.0.raster.gpu.borrow_mut();
        let presented = match slot.as_mut() {
            Some(GpuWindowSlot::Active(presenter)) => presenter
                .present_rgba_region(source.pixels(), dims.width(), dims.height(), alpha, dirty)
                .is_ok(),
            _ => return false,
        };
        if !presented {
            *slot = Some(GpuWindowSlot::Disabled);
        }
        presented
    }

    fn cached_physical_bounds(&self) -> Option<(i32, i32, i32, i32)> {
        let (x, y) = self
            .0
            .native_position
            .get()
            .map(|(x, y)| (i32::from(x), i32::from(y)))
            .or_else(|| {
                self.0
                    .raster
                    .last_configured
                    .get()
                    .map(|(g, _)| (i32::from(g.x), i32::from(g.y)))
            })
            .unwrap_or((0, 0));
        let (w, h) = self
            .0
            .raster
            .backing_dimensions
            .get()
            .map(|d| (d.width() as i32, d.height() as i32))
            .or_else(|| {
                self.0
                    .raster
                    .last_configured
                    .get()
                    .map(|(g, _)| (i32::from(g.width), i32::from(g.height)))
            })
            .or_else(|| {
                self.0
                    .raster
                    .surface
                    .borrow()
                    .as_ref()
                    .map(|s| {
                        let d = s.borrow().dimensions();
                        (d.width() as i32, d.height() as i32)
                    })
            })?;
        Some((x, y, w.max(0), h.max(0)))
    }

    /// On Wayland, child `GdkWindow`s share their ancestor toplevel's `wl_surface`. When that
    /// toplevel is GPU-accelerated (Vulkan/EGL), attaching a `wl_shm` CPU buffer to the same
    /// `wl_surface` violates explicit sync (`wp_linux_drm_syncobj_surface_v1`). Instead, composite
    /// the child's clipped damage rects directly into the toplevel's persistent GPU framebuffer.
    fn try_wayland_child_gpu_present(
        &self,
        context: &GdkDrawingContext,
        batch: Option<&mut GpuFrameBatch>,
    ) -> bool {
        if !self.0.display.0.worker.is_wayland()
            || self.0.window_type.get() == GdkNativeWindowType::Toplevel
        {
            return false;
        }
        let mut chain = Vec::new();
        let mut cur = self.clone();
        let mut toplevel = None;
        for _ in 0..64 {
            let Some(parent_id) = cur.0.native_parent.get() else {
                return false;
            };
            let parent = self
                .0
                .display
                .0
                .windows
                .borrow()
                .get(&parent_id)
                .and_then(Weak::upgrade)
                .map(GdkWindow);
            let Some(parent) = parent else {
                return false;
            };
            chain.push(cur);
            if parent.0.window_type.get() == GdkNativeWindowType::Toplevel {
                toplevel = Some(parent);
                break;
            }
            cur = parent;
        }
        let Some(toplevel) = toplevel else {
            return false;
        };
        let Some((_, _, top_w_i, top_h_i)) = toplevel.cached_physical_bounds() else {
            return false;
        };
        let (top_w, top_h) = (top_w_i as u32, top_h_i as u32);
        if top_w == 0 || top_h == 0 {
            return false;
        }
        // Ensure the toplevel GPU presenter is initialized if eligible; if not GPU-accelerated
        // (e.g. HEXTK_GPU=cpu or alpha popup), let child fall through to wl_shm CPU presentation.
        if toplevel.0.raster.gpu.borrow().is_none() {
            let top_alpha = toplevel.0.raster.whole.get().unwrap_or(false);
            let _ = toplevel.ensure_gpu_presenter(top_w, top_h, top_alpha);
        }
        let mut slot = toplevel.0.raster.gpu.borrow_mut();
        let Some(GpuWindowSlot::Active(presenter)) = slot.as_mut() else {
            return false;
        };
        if !presenter.supports_draw_list() {
            return true;
        }
        // The initial parent pass may be queued in this very frame. Recording
        // the first child will execute it before any child pixels are drawn.
        let parent_queued = batch.as_ref()
            .is_some_and(|b| b.0.contains_key(&toplevel.native_window().id()));
        if presenter.needs_full_redraw(top_w, top_h) && !parent_queued
        {
            // Toplevel hasn't painted its initial GPU frame yet; never touch wl_shm on its surface.
            toplevel.0.raster.full_damage.set(true);
            return true;
        }
        // Accumulate child offset and ancestor clip intersection in toplevel physical pixels.
        let mut ox = 0i32;
        let mut oy = 0i32;
        let mut cx0 = 0i32;
        let mut cy0 = 0i32;
        let mut cx1 = top_w_i;
        let mut cy1 = top_h_i;
        for win in chain.iter().rev() {
            let Some((wx, wy, ww, wh)) = win.cached_physical_bounds() else {
                return true;
            };
            ox += wx;
            oy += wy;
            cx0 = cx0.max(ox);
            cy0 = cy0.max(oy);
            cx1 = cx1.min(ox + ww);
            cy1 = cy1.min(oy + wh);
        }
        if cx1 <= cx0 || cy1 <= cy0 {
            return true;
        }
        let Ok(visible_clip) = PixelRect::new(
            i64::from(cx0),
            i64::from(cy0),
            (cx1 - cx0) as u32,
            (cy1 - cy0) as u32,
        ) else {
            return true;
        };
        let source = context.0.surface.borrow();
        let src_w = source.dimensions().width() as usize;
        let src_h = source.dimensions().height() as usize;
        let clear_bg = self.opaque_clear_pixel();
        let alpha = context.0.alpha;
        let mut list = crate::gpu::GpuDrawList::new(top_w, top_h, visible_clip);
        list.clear_clip = false;
        let mut union_x0 = i32::MAX;
        let mut union_y0 = i32::MAX;
        let mut union_x1 = i32::MIN;
        let mut union_y1 = i32::MIN;
        for clip in context.0.clip.rectangles() {
            let dx0 = (ox + clip.x() as i32).max(cx0);
            let dy0 = (oy + clip.y() as i32).max(cy0);
            let dx1 = (ox + clip.right() as i32).min(cx1);
            let dy1 = (oy + clip.bottom() as i32).min(cy1);
            if dx1 <= dx0 || dy1 <= dy0 {
                continue;
            }
            let sx0 = (dx0 - ox).max(0) as usize;
            let sy0 = (dy0 - oy).max(0) as usize;
            let cw = (dx1 - dx0) as usize;
            let ch = (dy1 - dy0) as usize;
            if sx0 + cw > src_w || sy0 + ch > src_h {
                continue;
            }
            let mut pixels = Vec::with_capacity(cw * ch);
            for row in 0..ch {
                let start = (sy0 + row) * src_w + sx0;
                let slice = &source.pixels()[start..start + cw];
                if alpha || RgbaPixel::all_opaque(slice) {
                    pixels.extend_from_slice(slice);
                } else {
                    pixels.extend(slice.iter().map(|p| p.source_over(clear_bg)));
                }
            }
            if let Ok(dst_rect) =
                PixelRect::new(i64::from(dx0), i64::from(dy0), cw as u32, ch as u32)
            {
                self.clip_wayland_pixels(&mut pixels, sx0 as i64, sy0 as i64, cw);
                union_x0 = union_x0.min(dx0);
                union_y0 = union_y0.min(dy0);
                union_x1 = union_x1.max(dx1);
                union_y1 = union_y1.max(dy1);
                list.ops.push(crate::gpu::GpuDrawOp::ImageQuad {
                    rect: dst_rect,
                    clip: dst_rect,
                    src_w: cw as u32,
                    src_h: ch as u32,
                    pixels,
                });
            }
        }
        if list.ops.is_empty() {
            return true;
        }
        if let Ok(damage_clip) = PixelRect::new(
            i64::from(union_x0),
            i64::from(union_y0),
            (union_x1 - union_x0) as u32,
            (union_y1 - union_y0) as u32,
        ) {
            list.clip = damage_clip;
        }
        drop(slot);
        if let Some(batch) = batch {
            batch.record(&toplevel, list);
        } else {
            toplevel.render_gpu_pass(&list, true);
        }
        true
    }

    async fn upload_frame(
        &self,
        context: &GdkDrawingContext,
        batch: Option<&mut GpuFrameBatch>,
    ) -> Result<(), GdkWindowError> {
        self.check_upload_backing(context)?;
        if let Some(mut list) = context.take_gpu_draw_list() {
            // Recording uses the bounding box of disjoint damage. Clearing
            // that entire box would erase clean child windows between e.g.
            // the tab bar and status line. Use one scissor per dirty rect,
            // keeping all but the final pass offscreen. A fresh framebuffer
            // still needs the full pass requested by the renderer.
            let damage = context.0.clip.rectangles();
            if damage.len() > 1
                && self.begin_gpu_2d_frame(list.width, list.height, context.0.alpha) == Some(false)
            {
                if let Some((last, earlier)) = damage.split_last() {
                    for &rect in earlier {
                        list.clip = rect;
                        if !self.render_gpu_pass(&list, false) {
                            return Ok(());
                        }
                    }
                    list.clip = *last;
                }
            }
            if let Some(batch) = batch {
                batch.record(self, list);
                return Ok(());
            }
            if self.render_gpu_pass(&list, true) {
                return Ok(());
            }
            // GPU rendering failed mid-frame: mark full damage so the next frame repaints
            // cleanly on CPU without visual artifacts.
            self.0.raster.full_damage.set(true);
        }
        let dimensions = context.0.surface.borrow().dimensions();
        let backing_matches = self
            .0
            .raster
            .surface
            .borrow()
            .as_ref()
            .is_some_and(|s| s.borrow().dimensions() == dimensions);
        if !backing_matches {
            let geometry = self.get_geometry().await?;
            self.check_upload_backing(context)?;
            if dimensions.width() != u32::from(geometry.native.geometry.width)
                || dimensions.height() != u32::from(geometry.native.geometry.height)
            {
                return Err(GdkWindowError::InvalidDrawingContext);
            }
        }
        // Prefer direct Vulkan -> OpenGL/EGL hardware presentation; fall back to X11 PutImage.
        let dirty = context.0.clip.rectangles().iter().fold(None, |acc: Option<PixelRect>, r| {
            Some(match acc {
                None => *r,
                Some(a) => {
                    let x0 = a.x().min(r.x());
                    let y0 = a.y().min(r.y());
                    let x1 = (a.x() + i64::from(a.width())).max(r.x() + i64::from(r.width()));
                    let y1 = (a.y() + i64::from(a.height())).max(r.y() + i64::from(r.height()));
                    PixelRect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
                        .unwrap_or(a)
                }
            })
        });
        if self.try_gpu_present(&context.0.surface.borrow(), context.0.alpha, dirty) {
            return Ok(());
        }
        if self.try_wayland_child_gpu_present(context, batch) {
            return Ok(());
        }
        let graphics = self.graphics_context().await?;
        self.check_upload_backing(context)?;
        for clip in context.0.clip.rectangles() {
            let operation = self.surface_upload(
                graphics,
                &context.0.surface.borrow(),
                *clip,
                context.0.alpha,
            )?;
            if !matches!(
                self.execute(operation).await?,
                X11OperationResult::SurfaceUploaded(_)
            ) {
                return Err(GdkWindowError::WrongReply);
            }
            self.check_upload_backing(context)?;
        }
        Ok(())
    }

    // The popup, viewport and scrolling bin all paint into one Wayland surface.
    // Apply ancestor shapes in window coordinates, including on partial redraws.
    fn clip_wayland_pixels(&self, pixels: &mut [RgbaPixel], mut x: i64, mut y: i64, stride: usize) {
        let mut window = self.clone();
        for _ in 0..64 {
            let Some((dx, dy, w, h)) = window.cached_physical_bounds() else { break };
            let radii = window.0.raster.rounded.get();
            if radii.iter().any(|&r| r > 0.0) {
                let scale = window.get_scale_factor();
                let factor = f64::from(scale.numerator()) / f64::from(scale.denominator());
                clip_rounded_pixels(pixels, stride, x, y, w, h, radii.map(|r| r * factor));
            }
            if let Some(GdkWindowInputShape { rectangles: Some(rects), x: sx, y: sy }) =
                window.0.raster.bounding.borrow().as_ref()
            {
                for (row, line) in pixels.chunks_mut(stride).enumerate() {
                    let py = y + row as i64 - i64::from(*sy);
                    let spans = rects.iter().filter(|r| r.y() <= py && py < r.bottom())
                        .map(|r| (r.x(), r.right())).collect::<Vec<_>>();
                    let mut start = x - i64::from(*sx);
                    for px in line {
                        if !spans.iter().any(|&(l, r)| l <= start && start < r) {
                            *px = RgbaPixel::TRANSPARENT;
                        }
                        start += 1;
                    }
                }
            }
            let Some(id) = window.0.native_parent.get() else { break };
            let Some(parent) = self.0.display.0.windows.borrow().get(&id).and_then(Weak::upgrade)
                else { break };
            x += i64::from(dx);
            y += i64::from(dy);
            window = GdkWindow(parent);
        }
    }

    fn surface_upload(
        &self,
        context: crate::x11::X11GraphicsContext,
        source: &CpuSurface,
        clip: PixelRect,
        alpha: bool,
    ) -> Result<X11Operation, GdkWindowError> {
        // Copy only the damaged pixels. RGB windows flatten translucent colors over black.
        let dimensions = PixelDimensions::new(clip.width(), clip.height())
            .map_err(|_| GdkWindowError::CoordinateRange)?;
        let width = source.dimensions().width() as usize;
        if clip.x() < 0
            || clip.y() < 0
            || clip.right() > width as i64
            || clip.bottom() > i64::from(source.dimensions().height())
        {
            return Err(GdkWindowError::WrongReply);
        }
        let clear_bg = self.opaque_clear_pixel();
        let mut pixels = Vec::with_capacity(dimensions.pixel_count() as usize);
        for y in clip.y()..clip.bottom() {
            let start = y as usize * width + clip.x() as usize;
            let row = &source.pixels()[start..start + clip.width() as usize];
            if alpha || RgbaPixel::all_opaque(row) {
                pixels.extend_from_slice(row);
            } else {
                pixels.extend(row.iter().map(|pixel| pixel.source_over(clear_bg)));
            }
        }
        if self.0.display.0.worker.is_wayland() {
            self.clip_wayland_pixels(&mut pixels, clip.x(), clip.y(), clip.width() as usize);
        }
        Ok(X11Operation::UploadSurface {
            window: self.native_window(),
            context,
            surface: CpuSurface::from_pixels(dimensions, pixels)
                .map_err(GdkWindowError::Surface)?,
            position: crate::x11::X11ImagePosition {
                x: i16::try_from(clip.x()).map_err(|_| GdkWindowError::CoordinateRange)?,
                y: i16::try_from(clip.y()).map_err(|_| GdkWindowError::CoordinateRange)?,
            },
        })
    }

    pub fn connect_draw(&self, callback: impl Fn(&GdkWindowDraw) + 'static) -> HandlerId {
        self.0.raster.draw.connect(move |draw| {
            callback(draw);
            None
        })
    }

    pub(crate) fn connect_native_draw<F: std::future::Future<Output = ()> + 'static>(
        &self,
        callback: impl Fn(GdkWindowDraw) -> F + 'static,
    ) -> HandlerId {
        self.0
            .raster
            .draw
            .connect(move |draw| Some(Box::pin(callback(draw.clone()))))
    }

    pub fn disconnect_draw(&self, handler: HandlerId) -> bool {
        self.0.raster.draw.disconnect(handler)
    }

    pub fn set_background_rgba(&self, color: Option<GdkRgba>) -> Result<(), GdkWindowError> {
        let previous = self
            .0
            .raster
            .background
            .borrow()
            .as_ref()
            .and_then(GdkBackgroundPattern::rgba_color);
        if color.is_some() && color == previous {
            return Ok(());
        }
        let pattern = color.map(GdkBackgroundPattern::rgba).transpose()?;
        self.set_background_pattern(pattern.as_ref())
    }

    pub fn set_background_pixel(&self, color: Option<RgbaPixel>) -> Result<(), GdkWindowError> {
        self.set_background_rgba(color.map(pixel_rgba))
    }

    /// Store the clearing pattern; as GDK X11, no pattern is ParentRelative, an opaque solid its
    /// pixel and others None (no Xlib surfaces). Nothing is invalidated; the write is detached.
    pub fn set_background_pattern(
        &self,
        pattern: Option<&GdkBackgroundPattern>,
    ) -> Result<(), GdkWindowError> {
        if self.0.input_only || self.is_destroyed() {
            return Ok(());
        }
        *self.0.raster.background.borrow_mut() = pattern.cloned();
        if self.get_display().is_closed() {
            return Ok(());
        }
        let native = match pattern {
            None => crate::x11::X11WindowBackground::ParentRelative,
            Some(pattern) => pattern.rgba_color().map_or(
                crate::x11::X11WindowBackground::None,
                crate::x11::X11WindowBackground::Solid,
            ),
        };
        let operation = X11Operation::WindowCore {
            window: self.native_window(),
            operation: X11CoreWindowOperation::SetBackground(native),
        };
        self.0
            .display
            .0
            .worker
            .submit(operation)
            .map_err(|error| GdkWindowError::Worker(error.error))?
            .detach();
        Ok(())
    }

    pub fn get_background_pattern(&self) -> Option<GdkBackgroundPattern> {
        self.0.raster.background.borrow().clone()
    }

    pub fn set_background(
        &self,
        color: Option<crate::gdk_values::GdkColor>,
    ) -> Result<(), GdkWindowError> {
        let pattern =
            color.map(|color| GdkBackgroundPattern::rgb16(color.red, color.green, color.blue));
        self.set_background_pattern(pattern.as_ref())
    }

    pub fn set_invalidate_handler(
        &self,
        callback: Option<Rc<dyn Fn(&mut GdkWindowRegion)>>,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        self.0.raster.invalidate.replace(callback);
        Ok(())
    }

    pub async fn invalidate_region(
        &self,
        region: &GdkWindowRegion,
        invalidate_children: bool,
    ) -> Result<(), GdkWindowError> {
        if invalidate_children {
            self.invalidate_maybe_recurse(region, |_| true).await
        } else {
            self.invalidate_observed_region(region).await
        }
    }

    fn accepts_invalidation(&self, region: &GdkWindowRegion) -> Result<bool, GdkWindowError> {
        self.live()?;
        Ok(!self.0.input_only
            && self.native_window().id() != self.0.screen_root
            && !region.is_empty()
            && self.is_logically_viewable()?)
    }

    /// Run the invalidate handler, which may edit the region, then add it to the dirty area.
    fn prepare_invalidation(
        &self,
        region: &GdkWindowRegion,
    ) -> Result<GdkWindowRegion, GdkWindowError> {
        let mut region = region.clone();
        let handler = self.0.raster.invalidate.borrow().clone();
        if let Some(handler) = handler {
            handler(&mut region);
            self.live()?;
        }
        Ok(region)
    }

    fn commit_invalidation(&self, region: GdkWindowRegion) {
        // Ancestor damage is translated into every child, including windows it
        // misses entirely. A resize retires the backing and requests full damage.
        let bounds = self.backing_bounds();
        let mut dirty = self.0.raster.dirty.borrow_mut();
        for rectangle in region.rectangles {
            if let Some(bounds) = bounds {
                if let Some(clip) = rectangle.intersection(bounds) {
                    dirty.union_rectangle(clip);
                }
            } else {
                dirty.union_rectangle(rectangle);
            }
        }
    }

    fn backing_bounds(&self) -> Option<PixelRect> {
        self.0.raster.surface.borrow().as_ref().and_then(|surface| {
            surface
                .try_borrow()
                .ok()
                .map(|pixels| pixels.dimensions().bounds())
        })
    }

    pub(crate) fn invalidate_backing(&self) -> Result<bool, GdkWindowError> {
        let Some(bounds) = self.backing_bounds() else {
            return Ok(false);
        };
        self.invalidate_local_region(&GdkWindowRegion::new([bounds]))?;
        Ok(true)
    }

    // Damage only some pixel rows of the backing surface, across its width.
    pub(crate) fn invalidate_backing_rows(
        &self,
        top: u32,
        rows: u32,
    ) -> Result<bool, GdkWindowError> {
        let Some(bounds) = self.backing_bounds() else {
            return Ok(false);
        };
        let band = PixelRect::new(bounds.x(), i64::from(top), bounds.width(), rows)
            .ok()
            .and_then(|band| band.intersection(bounds));
        if let Some(band) = band {
            self.invalidate_local_region(&GdkWindowRegion::new([band]))?;
        }
        Ok(true)
    }

    // An exposure is answered from the retained pixels or, without a finished picture, rendered.
    fn answer_exposed(&self, region: &GdkWindowRegion) -> Result<(), GdkWindowError> {
        if self.resend_retained(region)? {
            return Ok(());
        }
        self.render_exposed(region)
    }

    fn render_exposed(&self, region: &GdkWindowRegion) -> Result<(), GdkWindowError> {
        self.invalidate_local_region(region)?;
        // An uncovered window may have no widget changes to schedule a paint.
        if let Some(clock) = self.frame_clock_snapshot()? {
            clock
                .request_phase(crate::frame_pacing::GdkFramePhases::phase(
                    crate::frame_pacing::GdkFramePhase::Paint,
                ))
                .map_err(GdkWindowError::FrameClock)?;
        }
        Ok(())
    }

    // Uploads the retained pixels of `region` again; false when the window has no finished
    // picture to send. A frame being drawn owns the surface, one being uploaded no longer
    // changes it. Pending damage stays pending and paints over this later.
    fn resend_retained(&self, region: &GdkWindowRegion) -> Result<bool, GdkWindowError> {
        let raster = &self.0.raster;
        let (Some(alpha), Some(graphics)) = (raster.whole.get(), raster.graphics.get()) else {
            return Ok(false);
        };
        if raster.full_damage.get()
            || raster.invalidate.borrow().is_some()
            || self.current_paint().is_some()
            || self.0.display.0.debug_updates.get()
            || !self.accepts_invalidation(region)?
        {
            return Ok(false);
        }
        let Some(surface) = raster.surface.borrow().clone() else {
            return Ok(false);
        };
        let source = surface.borrow();
        for clip in region
            .intersection(source.dimensions().bounds())
            .rectangles()
        {
            let operation = self.surface_upload(graphics, &source, *clip, alpha)?;
            self.0
                .display
                .0
                .worker
                .submit(operation)
                .map_err(|error| GdkWindowError::Worker(error.error))?
                .detach();
        }
        Ok(true)
    }

    fn invalidate_local_region(&self, region: &GdkWindowRegion) -> Result<(), GdkWindowError> {
        if !self.accepts_invalidation(region)? {
            return Ok(());
        }
        let region = self.prepare_invalidation(region)?;
        self.commit_invalidation(region);
        Ok(())
    }

    // Only the debug flash needs immediate clipping. Normal painting clips
    // accumulated damage once against the frame's backing dimensions.
    async fn invalidate_observed_region(
        &self,
        region: &GdkWindowRegion,
    ) -> Result<(), GdkWindowError> {
        if !self.0.display.0.debug_updates.get() {
            return self.invalidate_local_region(region);
        }
        if !self.accepts_invalidation(region)? {
            return Ok(());
        }
        let region = self.prepare_invalidation(region)?;
        if region.is_empty() {
            return Ok(());
        }
        let bounds = self.get_geometry().await?.native_bounds()?;
        let region = region.intersection(bounds);
        self.commit_invalidation(region.clone());
        self.flash_debug_update(&region).await
    }

    pub async fn invalidate_rect(
        &self,
        rectangle: Option<PixelRect>,
        invalidate_children: bool,
    ) -> Result<(), GdkWindowError> {
        let rectangle = match rectangle {
            Some(rectangle) => rectangle,
            None => self.get_geometry().await?.native_bounds()?,
        };
        self.invalidate_region(&GdkWindowRegion::new([rectangle]), invalidate_children)
            .await
    }

    // All Rust GdkWindow objects are native; descendant invalidation precedes the parent's handler
    // and the predicate, called with the parent, selects which children receive the region.
    pub async fn invalidate_maybe_recurse(
        &self,
        region: &GdkWindowRegion,
        predicate: impl Fn(&GdkWindow) -> bool,
    ) -> Result<(), GdkWindowError> {
        struct Work {
            window: GdkWindow,
            region: GdkWindowRegion,
            children: std::vec::IntoIter<GdkWindow>,
        }
        let mut pending = Vec::new();
        if self.accepts_invalidation(region)? {
            pending.push(Work {
                window: self.clone(),
                region: region.clone(),
                children: self.get_children().await?.into_iter(),
            });
        }
        while let Some(mut work) = pending.pop() {
            let Some(child) = work.children.next() else {
                if !work.window.is_destroyed() {
                    work.window.invalidate_observed_region(&work.region).await?;
                }
                continue;
            };
            let window = work.window.clone();
            let parent_region = work.region.clone();
            pending.push(work);
            if child.is_destroyed()
                || child.0.input_only
                || !child.is_logically_viewable()?
                || !predicate(&window)
            {
                continue;
            }
            let [x, y] = child.damage_position().await?;
            let region = parent_region.translated(-x, -y)?;
            if child.accepts_invalidation(&region)? {
                pending.push(Work {
                    children: child.get_children().await?.into_iter(),
                    window: child,
                    region,
                });
            }
        }
        Ok(())
    }

    /// Take the dirty area clipped to the window, or the whole window after full damage.
    pub async fn get_update_area(&self) -> Result<GdkWindowRegion, GdkWindowError> {
        let bounds = self.get_geometry().await?.native_bounds()?;
        Ok(self.take_damage(bounds))
    }

    fn take_damage(&self, bounds: PixelRect) -> GdkWindowRegion {
        let dirty = std::mem::take(&mut *self.0.raster.dirty.borrow_mut());
        if self.0.raster.full_damage.replace(false) {
            GdkWindowRegion::new([bounds])
        } else {
            dirty.intersection(bounds)
        }
    }

    pub fn freeze_updates(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        self.0.raster.freeze.set(self.0.raster.freeze.get() + 1);
        Ok(())
    }

    pub fn thaw_updates(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        let freeze = self.0.raster.freeze.get();
        let freeze = freeze
            .checked_sub(1)
            .ok_or(GdkWindowError::UnbalancedFreeze)?;
        self.0.raster.freeze.set(freeze);
        Ok(())
    }

    /// Paint the update area of this window, and of its descendants when requested.
    pub async fn process_updates(&self, update_children: bool) -> Result<(), GdkWindowError> {
        self.live()?;
        // Paint the window tree before publishing any part of it. Repainting a
        // scrollable child can take much longer than uploading the parent.
        // Each guard retains the existing backing and restores damage on cancellation.
        // Collect the affected windows before any native query yields. A tab
        // mapped while painting a hover frame belongs to the next frame.
        // Snapshot the registry once, keeping the existing child paint order.
        let registered = update_children
            .then(|| self.0.display.registered())
            .unwrap_or_default();
        let shared_surface = self.0.display.0.worker.is_wayland();
        let mut affected = Vec::new();
        let mut pending = vec![self.clone()];
        while let Some(window) = pending.pop() {
            let id = window.native_window().id();
            pending.extend(
                registered
                    .iter()
                    .rev()
                    .filter(|child| {
                        child.0.logical_parent.get() == Some(id) && !child.is_destroyed()
                    })
                    .cloned(),
            );
            affected.push(window);
        }
        let mut uploads = Vec::with_capacity(affected.len());
        for window in affected {
            if !window.0.raster.full_damage.get() && window.0.raster.dirty.borrow().is_empty() {
                continue;
            }
            if window.is_destroyed()
                || window.0.input_only
                || window.0.raster.freeze.get() != 0
                || window.toplevel_updates_frozen()?
                || window.0.raster.active.get().is_some()
            {
                continue;
            }
            if window.0.display.0.debug_updates.get() {
                window.synchronize().await?;
                std::thread::sleep(DEBUG_UPDATES_PAUSE);
            }
            let backing = window.raster_backing().await?;
            let region = window.take_damage(backing.dimensions.bounds());
            if region.is_empty() {
                continue;
            }
            let context = match window.begin_frame_with_backing(&region, backing) {
                Ok(context) => context,
                Err(error) => {
                    window.0.raster.full_damage.set(true);
                    return Err(error);
                }
            };
            let draw = GdkWindowDraw {
                window: window.clone(),
                context: context.clone(),
            };
            // Keep handler order while native geometry and opacity queries yield.
            let handlers = &window.0.raster.draw;
            for id in handlers.snapshot_ids() {
                if let Some(pending) = handlers.invoke(id, &draw).flatten() {
                    pending.await;
                }
            }
            if shared_surface {
                // Virtual children have no independent compositor layer. When the
                // parent clears its backing (including a new GPU framebuffer),
                // repaint the intersecting child pixels within this same frame.
                let full = context.0.gpu_draw_list.borrow().as_ref().is_some_and(|list| {
                    window.begin_gpu_2d_frame(list.width, list.height, context.0.alpha) == Some(true)
                });
                let damage = if full {
                    GdkWindowRegion::new([context.0.surface.borrow().dimensions().bounds()])
                } else {
                    region
                };
                for child in &registered {
                    if child.0.native_parent.get() != Some(window.native_window().id())
                        || child.0.input_only || !child.0.mapped.get() || child.is_destroyed()
                    {
                        continue;
                    }
                    if let Some((x, y, _, _)) = child.cached_physical_bounds() {
                        child.commit_invalidation(damage.translated(-i64::from(x), -i64::from(y))?);
                    }
                }
            }
            uploads.push(window.finish_drawing(context)?);
        }
        #[cfg(target_os = "linux")]
        let batch = if uploads.len() > 1 {
            self.0.display.0.worker.begin_wayland_frame()
        } else {
            None
        };
        let mut gpu = (uploads.len() > 1 && self.0.display.0.worker.is_wayland())
            .then(GpuFrameBatch::default);
        for upload in uploads {
            upload.submit(gpu.as_mut()).await?;
        }
        if let Some(gpu) = gpu {
            gpu.present();
        }
        #[cfg(target_os = "linux")]
        if let Some(batch) = batch {
            drop(batch);
            self.execute(X11Operation::Desktop(X11DesktopOperation::Flush)).await?;
        }
        Ok(())
    }
}

fn normalized_corner_radii(w: f64, h: f64, radii: [f64; 4]) -> [f64; 4] {
    let mut r = radii.map(|v| if v.is_finite() { v.max(0.0) } else { 0.0 });
    let ratio = |extent: f64, sum: f64| {
        if sum > extent && sum > 0.0 {
            extent / sum
        } else {
            1.0
        }
    };
    let factor = ratio(w, r[0] + r[1])
        .min(ratio(w, r[3] + r[2]))
        .min(ratio(h, r[0] + r[3]))
        .min(ratio(h, r[1] + r[2]));
    for value in &mut r {
        *value *= factor;
    }
    r
}

// CSS order is top left, top right, bottom right, bottom left. Cap coverage
// instead of multiplying it twice when the outer window and bin share an edge.
fn clip_rounded_pixels(
    pixels: &mut [RgbaPixel], stride: usize, x: i64, y: i64, w: i32, h: i32, radii: [f64; 4],
) {
    let radii = normalized_corner_radii(f64::from(w), f64::from(h), radii);
    for (corner, r) in radii.into_iter().enumerate() {
        if r <= 0.0 { continue; }
        let right = matches!(corner, 1 | 2);
        let bottom = corner >= 2;
        let cx = if right { f64::from(w) - r } else { r };
        let cy = if bottom { f64::from(h) - r } else { r };
        let cols = if right { (cx.floor() as i64 - x).max(0) as usize..stride }
            else { 0..stride.min((cx.ceil() as i64 - x).max(0) as usize) };
        for (row, line) in pixels.chunks_exact_mut(stride).enumerate() {
            let dy = (y + row as i64) as f64 + 0.5 - cy;
            if (dy > 0.0) != bottom { continue; }
            for col in cols.clone() {
                let dx = (x + col as i64) as f64 + 0.5 - cx;
                let coverage = (r + 0.5 - dx.hypot(dy)).clamp(0.0, 1.0);
                line[col].alpha = line[col].alpha.min((255.0 * coverage).round() as u8);
            }
        }
    }
}

/// Debug updates paint invalidated areas this colour and pause before repainting them.
const DEBUG_UPDATES_COLOR: RgbaPixel = RgbaPixel::new(u8::MAX, 0, 0, u8::MAX);
const DEBUG_UPDATES_PAUSE: std::time::Duration = std::time::Duration::from_millis(70);

/// Unbuffered drawing writes retained frame pixels and submits each touched rectangle at once,
/// unawaited, like a native surface. Scale/size changes retire access; a buffered upload blocks
/// direct writes until it completes or abandons the backing.
#[derive(Clone)]
pub(crate) struct GdkDirectDrawing {
    window: WeakGdkWindow,
    backing_epoch: u64,
    surface: Rc<RefCell<CpuSurface>>,
    graphics: crate::x11::X11GraphicsContext,
    alpha: bool,
}

impl GdkDirectDrawing {
    pub(crate) fn window(&self) -> Option<GdkWindow> {
        self.window.upgrade().filter(|window| {
            window.live().is_ok()
                && window.0.raster.backing_epoch.get() == self.backing_epoch
                && (window.0.raster.active.get().is_none() || window.current_paint().is_some())
        })
    }

    pub(crate) fn dimensions(&self) -> PixelDimensions {
        self.surface.borrow().dimensions()
    }

    pub(crate) fn with_surface<T, E: From<GdkWindowError>>(
        &self,
        touched: &GdkWindowRegion,
        operation: impl FnOnce(&mut CpuSurface) -> Result<T, E>,
    ) -> Result<T, E> {
        let window = self.window().ok_or(GdkWindowError::InvalidDrawingContext)?;
        let result = operation(&mut self.surface.borrow_mut())?;
        let source = self.surface.borrow();
        for clip in touched
            .intersection(source.dimensions().bounds())
            .rectangles()
        {
            let operation = window.surface_upload(self.graphics, &source, *clip, self.alpha)?;
            window
                .0
                .display
                .0
                .worker
                .submit(operation)
                .map_err(|error| GdkWindowError::Worker(error.error))?
                .detach();
        }
        Ok(result)
    }
}

impl GdkWindow {
    /// GTK keeps one process-wide flag; here the window display that owns the windows holds it.
    pub fn set_debug_updates(display: &GdkWindowDisplay, setting: bool) {
        display.0.debug_updates.set(setting);
    }

    pub fn get_debug_updates(display: &GdkWindowDisplay) -> bool {
        display.0.debug_updates.get()
    }

    async fn flash_debug_update(&self, region: &GdkWindowRegion) -> Result<(), GdkWindowError> {
        if !self.0.display.0.debug_updates.get() || region.is_empty() {
            return Ok(());
        }
        let direct = self.begin_direct_drawing().await?;
        direct.with_surface(region, |surface| {
            for rectangle in region.rectangles() {
                surface.fill_rect(*rectangle, DEBUG_UPDATES_COLOR);
            }
            Ok::<_, GdkWindowError>(())
        })
    }

    /// The paint begun by begin_draw_frame and not yet ended or abandoned.
    pub(crate) fn current_paint(&self) -> Option<GdkDrawingContext> {
        let current = self.0.raster.current.borrow().clone();
        current
            .and_then(|context| context.upgrade())
            .filter(GdkDrawingContext::is_valid)
    }

    /// Start unbuffered drawing over the window's current pixel extent; the retained pixels are
    /// reused when the extent is unchanged and otherwise start cleared like a new frame.
    pub(crate) async fn begin_direct_drawing(&self) -> Result<GdkDirectDrawing, GdkWindowError> {
        self.live()?;
        if self.0.input_only {
            return Err(GdkWindowError::WrongWindowType);
        }
        let graphics = self.graphics_context().await?;
        let backing = self.raster_backing().await?;
        if self.0.raster.active.get().is_some() && self.current_paint().is_none() {
            return Err(GdkWindowError::InvalidDrawingContext);
        }
        let alpha = backing.alpha;
        let dimensions = backing.dimensions;
        let previous = self.0.raster.surface.borrow().clone();
        let surface = match previous.filter(|surface| surface.borrow().dimensions() == dimensions) {
            Some(surface) => surface,
            None => {
                let clear = if alpha {
                    RgbaPixel::TRANSPARENT
                } else {
                    self.opaque_clear_pixel()
                };
                let surface =
                    CpuSurface::new(dimensions, clear).map_err(GdkWindowError::Surface)?;
                let surface = Rc::new(RefCell::new(surface));
                *self.0.raster.surface.borrow_mut() = Some(surface.clone());
                self.0.raster.whole.set(None);
                surface
            }
        };
        Ok(GdkDirectDrawing {
            window: self.downgrade(),
            backing_epoch: backing.epoch,
            surface,
            graphics,
            alpha,
        })
    }

    /// GDK marks a clip only inside the GL-flushed part of a paint the context targets. Rust paints
    /// are CPU frames and GL content is composited in software, so that region is always empty.
    pub fn mark_paint_from_clip(&self, _context: &crate::gdk_cairo::GdkRasterContext) {}

    /// Server pixels of the part of this window inside its screen at window positions; the rest of
    /// the window extent, including descendants' areas off screen, stays transparent.
    pub(crate) async fn read_visible_contents(&self) -> Result<CpuSurface, GdkWindowError> {
        let bounds = self.get_geometry().await?.native_bounds()?;
        let origin = self.get_origin().await?;
        let root = self
            .0
            .display
            .native_screen(self.0.screen_root)
            .ok_or(GdkWindowError::UnboundNativeDisplay)?
            .root_geometry();
        let screen = PixelRect::new(
            -i64::from(origin.native_x),
            -i64::from(origin.native_y),
            u32::from(root.width),
            u32::from(root.height),
        )
        .map_err(|_| GdkWindowError::CoordinateRange)?;
        let dimensions = PixelDimensions::new(bounds.width(), bounds.height())
            .map_err(|_| GdkWindowError::CoordinateRange)?;
        let mut contents =
            CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT).map_err(GdkWindowError::Surface)?;
        let Some(visible) = screen.intersection(bounds) else {
            return Ok(contents);
        };
        let range = |_| GdkWindowError::CoordinateRange;
        let rectangle = X11WindowGeometry {
            x: i16::try_from(visible.x()).map_err(range)?,
            y: i16::try_from(visible.y()).map_err(range)?,
            width: u16::try_from(visible.width()).map_err(range)?,
            height: u16::try_from(visible.height()).map_err(range)?,
        };
        let pixels = self.read_image(rectangle).await?;
        contents
            .blit(
                &pixels,
                pixels.dimensions().bounds(),
                visible.x(),
                visible.y(),
            )
            .map_err(GdkWindowError::Surface)?;
        Ok(contents)
    }

    /// The frame pixels of the current paint as a shared raster source at this window's scale.
    pub(crate) fn current_paint_source(&self) -> Option<crate::gdk_cairo::GdkRasterSurface> {
        let paint = self.current_paint()?;
        crate::gdk_cairo::GdkRasterSurface::from_shared_pixels(
            paint.0.surface.clone(),
            self.get_scale_factor(),
            [0.0; 2],
            self.raster_profile(),
        )
        .ok()
    }
}

impl GdkWindowDisplay {
    pub async fn process_all_updates(&self) -> Result<(), GdkWindowError> {
        let windows: Vec<_> = self
            .0
            .windows
            .borrow()
            .values()
            .filter_map(Weak::upgrade)
            .map(GdkWindow)
            .collect();
        for window in windows {
            if !window.is_destroyed() {
                window.process_updates(false).await?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkNativeWindowType {
    Toplevel,
    Child,
    Temporary,
    Foreign,
}

const MOVE_RESIZE_GRAB_OFFSET: i32 = -100;
const MOVE_RESIZE_GRAB_EDGE: i32 = 10;
const MOVE_RESIZE_BUTTON_STATE: u16 = 0x1f << 8;

// GDK's MoveResizeData without _NET_WM_MOVERESIZE: a root input-only window grabs the pointer
// and its events move or resize the window; logical root positions, WM_NORMAL_HINTS sizes.
struct GdkMoveResizeEmulation {
    window: GdkWindow,
    grab_window: GdkWindow,
    edge: Option<crate::x11::X11ResizeEdge>,
    button: u8,
    pointer: (f64, f64),
    origin: (f64, f64),
    size: (f64, f64),
    hints: Option<GdkGeometryHints>,
}

impl GdkMoveResizeEmulation {
    // GDK's update_pos: move by the pointer delta, or grow the dragged edges, clamp at the
    // root origin and one pixel, then constrain the size by the hints.
    fn geometry(&self, root_x: f64, root_y: f64) -> Result<X11WindowGeometry, GdkWindowError> {
        use crate::x11::X11ResizeEdge::*;
        let (root_dx, root_dy) = (root_x - self.pointer.0, root_y - self.pointer.1);
        let root_scale = self.window.get_root_scale_factor();
        let local_scale = self.window.get_scale_factor();
        let local_delta = |value| {
            scaled_native(root_scale, value) * f64::from(local_scale.denominator())
                / f64::from(local_scale.numerator())
        };
        let (dx, dy) = (local_delta(root_dx), local_delta(root_dy));
        let (mut x, mut y) = self.origin;
        let (mut width, mut height) = self.size;
        match self.edge {
            None => {
                x += root_dx;
                y += root_dy;
            }
            Some(edge) => {
                if matches!(edge, NorthWest | West | SouthWest) {
                    x += root_dx;
                    width -= dx;
                }
                if matches!(edge, NorthEast | East | SouthEast) {
                    width += dx;
                }
                if matches!(edge, NorthWest | North | NorthEast) {
                    y += root_dy;
                    height -= dy;
                }
                if matches!(edge, SouthWest | South | SouthEast) {
                    height += dy;
                }
                x = x.max(0.0);
                y = y.max(0.0);
                width = width.max(1.0);
                height = height.max(1.0);
                if let Some(hints) = self.hints {
                    let (w, h) = hints.constrain_size(width as i32, height as i32)?;
                    width = f64::from(w);
                    height = f64::from(h);
                }
            }
        }
        let scale = self.window.get_scale_factor();
        Ok(X11WindowGeometry {
            x: native_coordinate(root_scale, x)?,
            y: native_coordinate(root_scale, y)?,
            width: native_size(scale, width)?,
            height: native_size(scale, height)?,
        })
    }
}

impl GdkWindow {
    /// Start GDK's emulated move or resize; a drag already in progress on this display wins.
    async fn emulate_move_resize(
        &self,
        device: &GdkDevice,
        edge: Option<crate::x11::X11ResizeEdge>,
        button: u8,
        root_x: f64,
        root_y: f64,
    ) -> Result<(), GdkWindowError> {
        let display = self.0.display.clone();
        if display.0.move_resize.borrow().is_some() {
            return Ok(());
        }
        let geometry = self.get_geometry().await?;
        let hints = self.native_geometry_hints().await?;
        let gravity = hints.and_then(|hints| hints.gravity);
        let origin = if gravity == Some(GdkGravity::Static) {
            let origin = self.get_origin().await?;
            (origin.x, origin.y)
        } else {
            let frame = self.get_frame_extents().await?;
            let scale = self.get_root_scale_factor();
            unmoving_origin(
                gravity,
                &frame,
                scale.physical_to_logical(i64::from(geometry.native.geometry.width)),
                scale.physical_to_logical(i64::from(geometry.native.geometry.height)),
            )
        };
        let root = self.tree().await?.root;
        let grab = X11WindowGeometry {
            x: native_coordinate(ScaleFactor::default(), f64::from(MOVE_RESIZE_GRAB_OFFSET))?,
            y: native_coordinate(ScaleFactor::default(), f64::from(MOVE_RESIZE_GRAB_OFFSET))?,
            width: native_extent(ScaleFactor::default(), f64::from(MOVE_RESIZE_GRAB_EDGE))?,
            height: native_extent(ScaleFactor::default(), f64::from(MOVE_RESIZE_GRAB_EDGE))?,
        };
        let events = X11EventMask::from_bits(0).map_err(GdkWindowError::Native)?;
        let grab_window = display
            .create_input_only_with_policy(root, grab, events, self.get_scale_factor(), true)
            .await?;
        if display.0.move_resize.borrow().is_some() {
            drop(grab_window.destroy_queued()?);
            return Ok(());
        }
        let weak = display.downgrade();
        grab_window.connect_event(move |event| {
            if let Some(display) = weak.upgrade() {
                display.move_resize_event(event);
            }
        });
        display.0.move_resize.replace(Some(GdkMoveResizeEmulation {
            window: self.clone(),
            grab_window: grab_window.clone(),
            edge,
            button,
            pointer: (root_x, root_y),
            origin,
            size: (geometry.width, geometry.height),
            hints,
        }));
        // GDK grabs the device's seat pointer (an XI2 device grab with XI2 masters); any
        // refusal, or a device without a seat, ends the drag.
        if let Err(error) = grab_window.show_unraised().await {
            display.finish_move_resize();
            return Err(error);
        }
        let granted = match device.get_seat() {
            Some(seat) => matches!(
                seat.grab(
                    &grab_window,
                    crate::gdk_device::GdkSeatCapabilities::POINTER,
                    false,
                    None,
                    None,
                    None,
                )
                .await,
                Ok(crate::gdk_device::GdkGrabStatus::Success)
            ),
            None => false,
        };
        if !granted {
            display.finish_move_resize();
        }
        Ok(())
    }

    /// GDK's _gdk_x11_moveresize_handle_event for XI2 events of the emulation's grab window:
    /// motion follows the pointer and ends once the drag button is up; its release ends it.
    pub(crate) fn move_resize_input_event(&self, generic: &crate::x11::X11GenericEvent) {
        let display = &self.0.display;
        let button = match display.0.move_resize.borrow().as_ref() {
            Some(state) if Rc::ptr_eq(&state.grab_window.0, &self.0) => state.button,
            _ => return,
        };
        let (header, body) = (generic.header(), generic.additional());
        let evtype = generic.event_type();
        if !matches!(evtype, XI_MOTION | XI_BUTTON_RELEASE) {
            return;
        }
        let Some(buttons_len) = xi_u16(body, XI_DEVICE_BUTTONS_LEN) else {
            return;
        };
        let buttons_end = XI_DEVICE_MASKS + usize::from(buttons_len) * 4;
        let decoded = (
            xi_fixed16(body, XI_ROOT_X),
            xi_fixed16(body, XI_ROOT_Y),
            xi_u32(header, XI_HEADER_DETAIL),
            xi_u32(body, XI_DEVICE_EFFECTIVE_MODS),
            body.get(XI_DEVICE_MASKS..buttons_end),
            body.get(XI_DEVICE_EFFECTIVE_GROUP),
        );
        let (Some(x), Some(y), Some(detail), Some(mods), Some(buttons), Some(group)) = decoded
        else {
            return;
        };
        let finish = if evtype == XI_MOTION {
            let button_mask = match button {
                0 => 0,
                button => crate::gdk_event::GDK_BUTTON1_MASK << (button - 1),
            };
            xi_state(mods, buttons, *group) & button_mask == 0
        } else {
            detail == u32::from(button)
        };
        // update_pos takes integer root coordinates.
        display.move_resize_to(x.trunc() as i64, y.trunc() as i64, finish);
    }

    /// WM_NORMAL_HINTS decoded into logical geometry hints; None when the property is absent.
    async fn native_geometry_hints(&self) -> Result<Option<GdkGeometryHints>, GdkWindowError> {
        let Some(words) = self
            .words(b"WM_NORMAL_HINTS", WINDOW_WM_SIZE_HINTS_ATOM)
            .await?
        else {
            return Ok(None);
        };
        if words.len() < crate::x11::X11_NORMAL_SIZE_HINT_WORDS {
            return Err(GdkWindowError::WrongReply);
        }
        let scale = self.get_scale_factor();
        let flags = words[0];
        let pair = |flag: u32, index: usize| -> Result<Option<(i32, i32)>, GdkWindowError> {
            if flags & flag == 0 {
                return Ok(None);
            }
            let logical = |word: u32| {
                i32_value(scale.physical_to_logical(i64::from(word as i32)).round() as i64)
            };
            Ok(Some((logical(words[index])?, logical(words[index + 1])?)))
        };
        let aspect = if flags & NORMAL_HINT_ASPECT != 0 {
            let ratio = |index: usize| {
                let denominator = words[index + 1] as i32;
                if denominator == 0 {
                    return Err(GdkWindowError::WrongReply);
                }
                Ok(f64::from(words[index] as i32) / f64::from(denominator))
            };
            Some((
                ratio(NORMAL_HINT_ASPECT_PAIR)?,
                ratio(NORMAL_HINT_ASPECT_PAIR + 2)?,
            ))
        } else {
            None
        };
        let gravity = if flags & NORMAL_HINT_GRAVITY != 0 {
            gravity_from_word(words[NORMAL_HINT_GRAVITY_INDEX])
        } else {
            None
        };
        Ok(Some(GdkGeometryHints {
            minimum: pair(NORMAL_HINT_MIN_SIZE, NORMAL_HINT_MIN_PAIR)?,
            maximum: pair(NORMAL_HINT_MAX_SIZE, NORMAL_HINT_MAX_PAIR)?,
            base: pair(NORMAL_HINT_BASE_SIZE, NORMAL_HINT_BASE_PAIR)?,
            increments: pair(NORMAL_HINT_RESIZE_INC, NORMAL_HINT_INC_PAIR)?,
            aspect,
            gravity,
            user_position: flags & NORMAL_HINT_USER_POSITION != 0,
            user_size: flags & NORMAL_HINT_USER_SIZE != 0,
            program_position: flags & NORMAL_HINT_PROGRAM_POSITION != 0,
        }))
    }
}

fn gravity_from_word(word: u32) -> Option<GdkGravity> {
    use GdkGravity::*;
    [
        NorthWest, North, NorthEast, West, Center, East, SouthWest, South, SouthEast, Static,
    ]
    .into_iter()
    .find(|gravity| *gravity as u32 == word)
}

// GDK's calculate_unmoving_origin: the frame point that stays put for the window gravity.
fn unmoving_origin(
    gravity: Option<GdkGravity>,
    frame: &crate::geometry::LogicalRect,
    width: f64,
    height: f64,
) -> (f64, f64) {
    use GdkGravity::*;
    let half = |value: f64| (value / 2.0).trunc();
    let center_x = frame.x + half(frame.width) - half(width);
    let center_y = frame.y + half(frame.height) - half(height);
    let right = frame.x + frame.width - width;
    let bottom = frame.y + frame.height - height;
    match gravity {
        Some(North) => (center_x, frame.y),
        Some(NorthEast) => (right, frame.y),
        Some(West) => (frame.x, center_y),
        Some(Center) => (center_x, center_y),
        Some(East) => (right, center_y),
        Some(SouthWest) => (frame.x, bottom),
        Some(South) => (center_x, bottom),
        Some(SouthEast) => (right, bottom),
        _ => (frame.x, frame.y),
    }
}

impl GdkWindowDisplay {
    // GDK's _gdk_x11_moveresize_handle_event: motion updates the geometry and ends the drag once
    // no button is held; release of the drag button updates and ends it.
    fn move_resize_event(&self, event: &X11Event) {
        let X11EventKind::Input(input) = &event.kind else {
            return;
        };
        let finish = match input.kind {
            crate::x11::X11InputKind::Motion => input.state & MOVE_RESIZE_BUTTON_STATE == 0,
            crate::x11::X11InputKind::ButtonRelease => {
                let button = self
                    .0
                    .move_resize
                    .borrow()
                    .as_ref()
                    .map(|state| state.button);
                Some(input.detail) == button
            }
            _ => return,
        };
        self.move_resize_to(i64::from(input.root_x), i64::from(input.root_y), finish);
    }

    // Moves or resizes the dragged window to a physical root position, then ends the drag
    // when asked.
    fn move_resize_to(&self, root_x: i64, root_y: i64, finish: bool) {
        if let Some(state) = self.0.move_resize.borrow().as_ref() {
            let scale = state.window.get_root_scale_factor();
            let root_x = scale.physical_to_logical(root_x);
            let root_y = scale.physical_to_logical(root_y);
            if let Ok(geometry) = state.geometry(root_x, root_y) {
                let window = state.window.native_window();
                let operation = if state.edge.is_some() {
                    X11Operation::Configure { window, geometry }
                } else {
                    let (x, y) = (geometry.x, geometry.y);
                    let operation = X11CoreWindowOperation::Move { x, y };
                    X11Operation::WindowCore { window, operation }
                };
                if !state.window.is_destroyed() {
                    if let Ok(pending) = self.0.worker.submit(operation) {
                        drop(pending.detach());
                    }
                }
            }
        }
        if finish {
            self.finish_move_resize();
        }
    }

    // GDK's finish_drag: destroying the grab window ends the server grab.
    fn finish_move_resize(&self) {
        let state = self.0.move_resize.borrow_mut().take();
        if let Some(state) = state {
            if let Ok(Some(retire)) = state.grab_window.destroy_queued() {
                drop(retire);
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkWindowWindowClass {
    #[default]
    InputOutput,
    InputOnly,
}

/// GdkWindowAttr with its attributes mask folded into the optional fields: None is an unset
/// GDK_WA_* bit. Position and size are logical units of the parent; sizes below one become one.
#[derive(Clone)]
pub struct GdkWindowAttr {
    pub title: Option<String>,
    pub event_mask: GdkEventMask,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub width: i32,
    pub height: i32,
    pub wclass: GdkWindowWindowClass,
    pub visual: Option<crate::gdk_desktop::GdkVisual>,
    pub window_type: GdkNativeWindowType,
    pub cursor: Option<GdkCursor>,
    pub wmclass: Option<(String, String)>,
    pub override_redirect: Option<bool>,
    pub type_hint: Option<GdkWindowTypeHint>,
}

impl Default for GdkWindowAttr {
    fn default() -> Self {
        Self {
            title: None,
            event_mask: GdkEventMask::default(),
            x: None,
            y: None,
            width: 1,
            height: 1,
            wclass: GdkWindowWindowClass::InputOutput,
            visual: None,
            window_type: GdkNativeWindowType::Toplevel,
            cursor: None,
            wmclass: None,
            override_redirect: None,
            type_hint: None,
        }
    }
}

// The creation site of a new window: its screen root, the native parent it is created in and
// whether its logical parent is the root (true for root and foreign parents).
struct GdkWindowCreationParent {
    screen: Option<GdkNativeScreen>,
    root: X11PeerWindow,
    native: X11PeerWindow,
    logical: Option<GdkWindow>,
    scale: ScaleFactor,
}

impl GdkWindow {
    /// GDK's gdk_window_new: no parent is the default root, foreign parents are logically the
    /// root; the display owns the window until destroy or close (see GdkWindowAttr).
    pub async fn new(
        display: &GdkWindowDisplay,
        parent: Option<&GdkWindowParent>,
        attributes: &GdkWindowAttr,
    ) -> Result<GdkWindow, GdkWindowError> {
        display.ensure_open()?;
        let site = display.creation_parent(parent).await?;
        let input_only = attributes.wclass == GdkWindowWindowClass::InputOnly;
        let root_parent = site.logical.is_none();
        // Input-only windows are temporary or child windows; toplevels need a root parent. The
        // window is created on the root, then reparented, so any screen visual works.
        let kind = match (input_only, attributes.window_type) {
            (true, _) if root_parent => GdkNativeWindowType::Temporary,
            (true, _) => GdkNativeWindowType::Child,
            (false, GdkNativeWindowType::Foreign) => return Err(GdkWindowError::WrongWindowType),
            (false, GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary)
                if !root_parent =>
            {
                return Err(GdkWindowError::WrongWindowType);
            }
            (false, kind) => kind,
        };
        let visual = match &attributes.visual {
            _ if input_only => None,
            Some(visual) => {
                let screen = site
                    .screen
                    .as_ref()
                    .ok_or(GdkWindowError::UnsupportedVisual)?;
                if visual.get_screen() != screen.identity() {
                    return Err(GdkWindowError::WrongDisplay);
                }
                Some(visual.native_description())
            }
            None => None,
        };
        let scale = site.scale;
        let geometry = X11WindowGeometry {
            x: native_coordinate(scale, f64::from(attributes.x.unwrap_or(0)))?,
            y: native_coordinate(scale, f64::from(attributes.y.unwrap_or(0)))?,
            width: native_extent(scale, f64::from(attributes.width.max(1)))?,
            height: native_extent(scale, f64::from(attributes.height.max(1)))?,
        };
        let override_redirect =
            kind == GdkNativeWindowType::Temporary || attributes.override_redirect == Some(true);
        let events = X11EventMask::from_bits(0).map_err(GdkWindowError::Native)?;
        let operation = match visual {
            None if input_only => X11Operation::CreateInput {
                parent: site.root,
                geometry,
                events,
                override_redirect,
            },
            Some(visual) => X11Operation::CreateOutputWithVisual {
                parent: site.root,
                geometry,
                events,
                visual,
                override_redirect,
            },
            None => X11Operation::CreateOutput {
                parent: site.root,
                geometry,
                events,
                override_redirect,
            },
        };
        let window = display
            .create_and_adopt(operation, scale, kind, None)
            .await?
            .window;
        if let Err(error) = window.initialize(&site, attributes, geometry).await {
            if let Ok(Some(retire)) = window.destroy_queued() {
                drop(retire);
            }
            return Err(error);
        }
        display.0.owned.borrow_mut().push(window.clone());
        Ok(window)
    }

    /// Advertise managed close requests before an automatically realized toplevel is mapped.
    pub(crate) async fn register_delete_protocol(&self) -> Result<(), GdkWindowError> {
        match self
            .execute(X11Operation::RegisterDeleteWindow(self.native_window()))
            .await?
        {
            X11OperationResult::DeleteWindowRegistered(_) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn initialize(
        &self,
        site: &GdkWindowCreationParent,
        attributes: &GdkWindowAttr,
        geometry: X11WindowGeometry,
    ) -> Result<(), GdkWindowError> {
        let kind = self.0.window_type.get();
        if self.is_toplevel_kind() {
            self.create_user_time_window().await?;
        }
        if site.native != site.root {
            let (parent, x, y) = (site.native, geometry.x, geometry.y);
            self.sent(X11CoreWindowOperation::Reparent { parent, x, y })
                .await?;
            self.0.native_parent.set(Some(parent.id()));
            let logical = site.logical.as_ref().map(GdkWindow::native_window);
            self.0.logical_parent.set(Some(
                logical.map_or(self.0.screen_root, |parent| parent.id()),
            ));
        }
        self.0.input_shape_specified.set(Some(false));
        if !self.0.input_only {
            let transparent = GdkBackgroundPattern::rgba(GdkRgba::new(0.0, 0.0, 0.0, 0.0))?;
            self.0.raster.background.replace(Some(transparent));
        }
        self.set_events(attributes.event_mask).await?;
        if matches!(
            kind,
            GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
        ) {
            let title = match &attributes.title {
                Some(title) => title.clone(),
                None => self.default_title(),
            };
            self.set_title(&title).await?;
            if let Some((name, class)) = &attributes.wmclass {
                self.set_window_class(name, class).await?;
            }
            let window = self.native_window();
            match self
                .execute(X11Operation::RegisterDeleteWindow(window))
                .await?
            {
                X11OperationResult::DeleteWindowRegistered(_) => {}
                _ => return Err(GdkWindowError::WrongReply),
            }
        }
        if let Some(cursor) = &attributes.cursor {
            self.set_cursor(Some(cursor)).await?;
        }
        if let Some(hint) = attributes.type_hint {
            self.set_type_hint(hint).await?;
        }
        Ok(())
    }

    // GDK's get_default_title: the application name, else the program name, else empty.
    fn default_title(&self) -> String {
        self.0
            .display
            .native_desktop()
            .and_then(|display| display.program().get_application_name())
            .unwrap_or_default()
    }
}

impl GdkWindowDisplay {
    async fn creation_parent(
        &self,
        parent: Option<&GdkWindowParent>,
    ) -> Result<GdkWindowCreationParent, GdkWindowError> {
        let root_site = |screen: GdkNativeScreen| {
            if screen.get_display() != self.display() {
                return Err(GdkWindowError::WrongDisplay);
            }
            let root = screen.get_root_window();
            Ok(GdkWindowCreationParent {
                root,
                native: root,
                logical: None,
                scale: screen.get_root_scale_factor(),
                screen: Some(screen),
            })
        };
        match parent {
            None => root_site(self.open_native_desktop()?.get_default_screen()),
            Some(GdkWindowParent::Root(screen)) => root_site(screen.clone()),
            Some(GdkWindowParent::Window(window)) => {
                window.live()?;
                if !Rc::ptr_eq(&self.0, &window.0.display.0) {
                    return Err(GdkWindowError::WrongDisplay);
                }
                let root = window.tree().await?.root;
                let native = window.get_geometry().await?.native.window;
                let foreign = window.0.window_type.get() == GdkNativeWindowType::Foreign;
                Ok(GdkWindowCreationParent {
                    screen: self.native_screen(root.id()),
                    root,
                    native,
                    logical: (!foreign).then(|| window.clone()),
                    scale: window.get_scale_factor(),
                })
            }
            Some(GdkWindowParent::Peer(peer)) => {
                if !Rc::ptr_eq(&self.0, &peer.display.0) {
                    return Err(GdkWindowError::WrongDisplay);
                }
                let root = peer.tree().await?.root;
                Ok(GdkWindowCreationParent {
                    screen: self.native_screen(root.id()),
                    root,
                    native: peer.native_peer(),
                    logical: None,
                    scale: peer.get_scale_factor(),
                })
            }
        }
    }
}

impl GdkWindowDisplay {
    pub async fn create(
        &self,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
    ) -> Result<GdkWindow, GdkWindowError> {
        let operation = X11Operation::Create { geometry, events };
        let logical = raw_logical_mask(events);
        self.create_and_adopt(operation, scale, GdkNativeWindowType::Toplevel, logical)
            .await
            .map(|created| created.window)
    }
}

impl GdkWindow {
    fn native_parent_scale(&self, tree: &X11TreeObservation) -> ScaleFactor {
        if tree.parent == Some(tree.root) {
            return self.get_root_scale_factor();
        }
        tree.parent
            .and_then(|parent| self.0.display.lookup_native_window(parent.id()))
            .map_or(self.get_scale_factor(), |parent| parent.get_scale_factor())
    }

    pub async fn coords_to_parent(&self, x: f64, y: f64) -> Result<(f64, f64), GdkWindowError> {
        let tree = self.tree().await?;
        let geometry = self.get_geometry().await?;
        let parent_scale = self.native_parent_scale(&tree);
        let scale = self.get_scale_factor();
        let border = f64::from(geometry.native.border_width);
        let point_x = logical_native_float(scale, x)? + f64::from(geometry.native.geometry.x);
        let point_y = logical_native_float(scale, y)? + f64::from(geometry.native.geometry.y);
        Ok((
            native_logical_float(parent_scale, point_x + border)?,
            native_logical_float(parent_scale, point_y + border)?,
        ))
    }

    pub async fn coords_from_parent(&self, x: f64, y: f64) -> Result<(f64, f64), GdkWindowError> {
        let tree = self.tree().await?;
        let geometry = self.get_geometry().await?;
        let parent_scale = self.native_parent_scale(&tree);
        let scale = self.get_scale_factor();
        let border = f64::from(geometry.native.border_width);
        let x = logical_native_float(parent_scale, x)? - f64::from(geometry.native.geometry.x);
        let y = logical_native_float(parent_scale, y)? - f64::from(geometry.native.geometry.y);
        Ok((
            native_logical_float(scale, x - border)?,
            native_logical_float(scale, y - border)?,
        ))
    }

    pub async fn get_window_type(&self) -> Result<GdkNativeWindowType, GdkWindowError> {
        self.live()?;
        Ok(self.0.window_type.get())
    }

    pub async fn peek_children(&self) -> Result<Vec<GdkWindow>, GdkWindowError> {
        self.get_children().await
    }

    // GTK3 retains these deprecated entry points as inert compatibility operations.
    pub fn configure_finished(&self) {}

    pub fn enable_synchronized_configure(&self) {}

    pub fn set_static_gravities(&self, _use_static: bool) -> bool {
        false
    }

    pub async fn get_native_group(&self) -> Result<Option<X11PeerWindow>, GdkWindowError> {
        let Some(words) = self.words(b"WM_HINTS", WINDOW_WM_HINTS_ATOM).await? else {
            return Ok(None);
        };
        if words
            .first()
            .is_none_or(|flags| flags & WINDOW_WM_GROUP_FLAG == 0)
        {
            return Ok(None);
        }
        let id = *words
            .get(WINDOW_WM_GROUP_INDEX)
            .ok_or(GdkWindowError::WrongReply)?;
        if id == 0 {
            return Ok(None);
        }
        let operation = X11DesktopOperation::PeerWindow { id };
        match self.execute(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::PeerWindow(window)) => Ok(Some(window)),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// Publish XdndAware once per window.
    pub async fn register_dnd(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.dnd_registered.replace(true) {
            return Ok(());
        }
        self.replace_words(b"XdndAware", b"ATOM", vec![GDK_NATIVE_XDND_VERSION])
            .await
    }

    pub(crate) fn drag_registration(&self) -> (GdkNativeWindowType, bool) {
        (self.0.window_type.get(), self.0.dnd_registered.get())
    }

    pub async fn get_drag_protocol(
        &self,
    ) -> Result<crate::gdk_drag::GdkDragProtocolInfo, crate::gdk_drag::GdkDragError> {
        self.live().map_err(crate::gdk_drag::GdkDragError::Window)?;
        let worker = self.0.display.worker();
        let target = crate::gdk_drag::drag_peer(&worker, self.native_window().id()).await?;
        self.live().map_err(crate::gdk_drag::GdkDragError::Window)?;
        self.0.display.get_drag_protocol(target).await
    }
}

impl GdkWindowDisplay {
    pub async fn get_drag_protocol(
        &self,
        target: X11PeerWindow,
    ) -> Result<crate::gdk_drag::GdkDragProtocolInfo, crate::gdk_drag::GdkDragError> {
        crate::gdk_drag::resolve_drag_protocol(self, target).await
    }
}

const GDK_NATIVE_XDND_VERSION: u32 = 5;

fn logical_native_float(scale: ScaleFactor, value: f64) -> Result<f64, GdkWindowError> {
    let converted = scaled_native(scale, value);
    if value.is_finite() && converted.is_finite() {
        Ok(converted)
    } else {
        Err(GdkWindowError::CoordinateRange)
    }
}

fn native_logical_float(scale: ScaleFactor, value: f64) -> Result<f64, GdkWindowError> {
    let converted = value * f64::from(scale.denominator()) / f64::from(scale.numerator());
    if value.is_finite() && converted.is_finite() {
        Ok(converted)
    } else {
        Err(GdkWindowError::CoordinateRange)
    }
}

impl GdkWindow {
    /// GTK3.24 no longer copies backing pixels here; it invalidates the union of
    /// the old and translated region, leaving child windows in their positions.
    pub async fn move_region(
        &self,
        region: &GdkWindowRegion,
        dx: i32,
        dy: i32,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        let mut damage = region.clone();
        for rectangle in region
            .translated(i64::from(dx), i64::from(dy))?
            .rectangles()
        {
            damage.union_rectangle(*rectangle);
        }
        self.invalidate_local_region(&damage)
    }

    /// Move every child by the physical offset, then invalidate this window and its children.
    pub async fn scroll(&self, dx: i32, dy: i32) -> Result<(), GdkWindowError> {
        if dx == 0 && dy == 0 {
            return Ok(());
        }
        self.live()?;
        let scale = self.get_scale_factor();
        let native_dx = native_root_coordinate(scale, f64::from(dx))?;
        let native_dy = native_root_coordinate(scale, f64::from(dy))?;
        let mut changes = Vec::new();
        for child in self.get_children().await? {
            let native = child.get_geometry().await?.native.geometry;
            let shifted = |position: i16, delta: i32| {
                i32::from(position)
                    .checked_add(delta)
                    .and_then(|value| i16::try_from(value).ok())
                    .ok_or(GdkWindowError::CoordinateRange)
            };
            changes.push((
                child,
                shifted(native.x, native_dx)?,
                shifted(native.y, native_dy)?,
            ));
        }
        for (child, x, y) in changes {
            child.sent(X11CoreWindowOperation::Move { x, y }).await?;
        }
        self.invalidate_rect(None, true).await
    }

    async fn shape_region(
        &self,
        window: X11PeerWindow,
        kind: X11ShapeKind,
        bounds: PixelRect,
    ) -> Result<GdkWindowRegion, GdkWindowError> {
        match self
            .shape_operation(X11NativeDesktopOperation::ShapeRectangles { window, kind })
            .await?
        {
            X11NativeDesktopResult::ShapeRectangles(rectangles) => {
                Ok(GdkWindowRegion::new(rectangles).intersection(bounds))
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    async fn native_shape_region(
        &self,
        kind: X11ShapeKind,
    ) -> Result<GdkWindowRegion, GdkWindowError> {
        let geometry = self.get_geometry().await?;
        self.shape_region(geometry.native.window, kind, geometry.native_bounds()?)
            .await
    }

    /// The bounding shape clipped by every server ancestor's bounding shape below the root: as
    /// GDK's clip region, a toplevel keeps its whole area even where it leaves the screen.
    pub async fn get_visible_region(&self) -> Result<GdkWindowRegion, GdkWindowError> {
        if !self.is_viewable().await? {
            return Ok(GdkWindowRegion::default());
        }
        let display = &self.0.display;
        let geometry = self.get_geometry().await?;
        let mut region = self.native_shape_region(X11ShapeKind::Bounding).await?;
        let mut current = geometry.native.window;
        let mut origin = (0i64, 0i64);
        let mut visited = std::collections::BTreeSet::new();
        loop {
            if !visited.insert(current.id()) {
                return Err(GdkWindowError::WrongReply);
            }
            let tree = display.peer_tree(current).await?;
            let Some(parent) = tree.parent.filter(|parent| *parent != tree.root) else {
                return Ok(region);
            };
            let geometry = display.peer_geometry(current).await?;
            let border = i64::from(geometry.border_width);
            origin.0 = origin
                .0
                .checked_add(i64::from(geometry.geometry.x) + border)
                .ok_or(GdkWindowError::CoordinateRange)?;
            origin.1 = origin
                .1
                .checked_add(i64::from(geometry.geometry.y) + border)
                .ok_or(GdkWindowError::CoordinateRange)?;
            let parent_bounds = native_bounds(&display.peer_geometry(parent).await?)?;
            let parent_region = self
                .shape_region(parent, X11ShapeKind::Bounding, parent_bounds)
                .await?
                .translated(-origin.0, -origin.1)?;
            region = region.intersect_region(&parent_region);
            current = parent;
        }
    }

    /// The visible region within the server clip shape and the active paint; empty, without a
    /// server query, for a window that is not viewable (destroyed included).
    pub async fn get_clip_region(&self) -> Result<GdkWindowRegion, GdkWindowError> {
        let visible = self.get_visible_region().await?;
        if visible.is_empty() {
            return Ok(visible);
        }
        let native_clip = self.native_shape_region(X11ShapeKind::Clip).await?;
        let region = visible.intersect_region(&native_clip);
        Ok(match self.0.raster.active_clip.borrow().as_ref() {
            Some(active) => region.intersect_region(active),
            None => region,
        })
    }
}

const WINDOW_PLACEMENT_ANCHOR_DIVISOR: i64 = 2;
const WINDOW_PLACEMENT_EDGE_COUNT: usize = 4;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkAnchorHints(u8);

impl GdkAnchorHints {
    pub const FLIP_X: Self = Self(1 << 0);
    pub const FLIP_Y: Self = Self(1 << 1);
    pub const SLIDE_X: Self = Self(1 << 2);
    pub const SLIDE_Y: Self = Self(1 << 3);
    pub const RESIZE_X: Self = Self(1 << 4);
    pub const RESIZE_Y: Self = Self(1 << 5);
    pub const FLIP: Self = Self(Self::FLIP_X.0 | Self::FLIP_Y.0);
    pub const SLIDE: Self = Self(Self::SLIDE_X.0 | Self::SLIDE_Y.0);
    pub const RESIZE: Self = Self(Self::RESIZE_X.0 | Self::RESIZE_Y.0);

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// Physical root-space placement after restoring client shadows; the request is the submitted
/// move/configure and the window manager keeps final placement. Flip, slide, then resize.
#[derive(Clone)]
pub struct GdkWindowMovedToRect {
    pub window: GdkWindow,
    pub anchor: PixelRect,
    pub flipped_rect: PixelRect,
    pub final_rect: PixelRect,
    pub flipped_x: bool,
    pub flipped_y: bool,
    pub request: X11Request,
}

impl GdkGravity {
    /// Reflect an anchor horizontally. Static follows its northwest anchor
    /// interpretation and becomes northeast, matching GTK menu placement.
    pub const fn flipped_horizontal(self) -> Self {
        use GdkGravity::*;
        match self {
            NorthWest | Static => NorthEast,
            NorthEast => NorthWest,
            West => East,
            East => West,
            SouthWest => SouthEast,
            SouthEast => SouthWest,
            North | Center | South => self,
        }
    }

    fn anchor_signs(self) -> (i64, i64) {
        use GdkGravity::*;
        let horizontal = match self {
            NorthWest | West | SouthWest | Static => -1,
            North | Center | South => 0,
            NorthEast | East | SouthEast => 1,
        };
        let vertical = match self {
            NorthWest | North | NorthEast | Static => -1,
            West | Center | East => 0,
            SouthWest | South | SouthEast => 1,
        };
        (horizontal, vertical)
    }
}

/// Place one axis at the primary anchor, or flipped to the opposite anchor when only that fits.
fn placement_axis(
    bounds: (i64, i64),
    anchor: (i64, i64),
    extent: i64,
    signs: (i64, i64),
    offset: i64,
    flip: bool,
) -> (i64, bool) {
    let (bounds_position, bounds_extent) = bounds;
    let (anchor_position, anchor_extent) = anchor;
    let primary =
        anchor_position + (1 + signs.0) * anchor_extent / WINDOW_PLACEMENT_ANCHOR_DIVISOR + offset
            - (1 + signs.1) * extent / WINDOW_PLACEMENT_ANCHOR_DIVISOR;
    let fits = |position: i64| {
        position >= bounds_position && position + extent <= bounds_position + bounds_extent
    };
    if !flip || fits(primary) {
        return (primary, false);
    }
    let secondary = anchor_position
        + (1 - signs.0) * anchor_extent / WINDOW_PLACEMENT_ANCHOR_DIVISOR
        - offset
        - (1 - signs.1) * extent / WINDOW_PLACEMENT_ANCHOR_DIVISOR;
    if fits(secondary) {
        (secondary, true)
    } else {
        (primary, false)
    }
}

fn constrain_placement_axis(
    position: &mut i64,
    extent: &mut i64,
    bounds: (i64, i64),
    slide: bool,
    resize: bool,
) {
    let (minimum, size) = bounds;
    let maximum = minimum + size;
    if slide {
        if *position + *extent > maximum {
            *position = maximum - *extent;
        }
        *position = (*position).max(minimum);
    }
    if resize {
        if *position < minimum {
            *extent -= minimum - *position;
            *position = minimum;
        }
        if *position + *extent > maximum {
            *extent = maximum - *position;
        }
    }
}

fn placement_rectangle(
    x: i64,
    y: i64,
    width: i64,
    height: i64,
) -> Result<PixelRect, GdkWindowError> {
    PixelRect::new(
        x,
        y,
        u32::try_from(width).map_err(|_| GdkWindowError::CoordinateRange)?,
        u32::try_from(height).map_err(|_| GdkWindowError::CoordinateRange)?,
    )
    .map_err(|_| GdkWindowError::CoordinateRange)
}

fn placement_workarea(
    monitor: &crate::gdk_desktop::GdkMonitor,
) -> Result<PixelRect, GdkWindowError> {
    if !monitor.is_valid() {
        return Err(GdkWindowError::InvalidMonitor);
    }
    Ok(monitor.get_native_workarea())
}

fn placement_monitor_geometry(
    monitor: &crate::gdk_desktop::GdkMonitor,
) -> Result<PixelRect, GdkWindowError> {
    if !monitor.is_valid() {
        return Err(GdkWindowError::InvalidMonitor);
    }
    Ok(monitor.get_native_geometry())
}

fn nearest_monitor_native(
    screen: &crate::gdk_desktop::GdkNativeScreen,
    point: (i64, i64),
) -> Option<crate::gdk_desktop::GdkMonitor> {
    let mut nearest = None;
    let mut best_distance = i128::MAX;
    for index in 0..screen.get_n_monitors() {
        let Some(monitor) = screen.get_monitor(index) else {
            continue;
        };
        if !monitor.is_valid() {
            continue;
        }
        let geom = monitor.get_native_geometry();
        let x0 = i128::from(geom.x());
        let y0 = i128::from(geom.y());
        let x1 = x0 + i128::from(geom.width());
        let y1 = y0 + i128::from(geom.height());
        let px = i128::from(point.0);
        let py = i128::from(point.1);
        let dx = if px < x0 {
            x0 - px
        } else if px > x1 {
            px - x1
        } else {
            0
        };
        let dy = if py < y0 {
            y0 - py
        } else if py > y1 {
            py - y1
        } else {
            0
        };
        let distance = dx * dx + dy * dy;
        if distance < best_distance {
            best_distance = distance;
            nearest = Some(monitor);
        }
    }
    nearest
}

impl GdkWindow {
    pub fn connect_moved_to_rect(
        &self,
        callback: impl Fn(&GdkWindowMovedToRect) + 'static,
    ) -> HandlerId {
        self.0.placement.connect(callback)
    }

    pub fn disconnect_moved_to_rect(&self, handler: HandlerId) -> bool {
        self.0.placement.disconnect(handler)
    }

    /// The rectangle is in transient-parent logical units, offsets in this popup's; as in GDK
    /// the monitor overlapping the anchor most is chosen and its workarea bounds the popup.
    pub async fn move_to_rect(
        &self,
        rect: crate::geometry::GdkRectangle,
        rect_anchor: GdkGravity,
        window_anchor: GdkGravity,
        hints: GdkAnchorHints,
        offset_x: i32,
        offset_y: i32,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Err(GdkWindowError::WrongWindowType);
        }
        if rect.width < 0 || rect.height < 0 {
            return Err(GdkWindowError::CoordinateRange);
        }
        let _placement = GdkWindowAnchorPlacement::hold(self)?;
        let screen = self
            .0
            .display
            .native_screen(self.0.screen_root)
            .ok_or(GdkWindowError::UnboundNativeDisplay)?;
        let parent = self
            .native_transient_for()
            .await?
            .and_then(|id| self.0.display.lookup_native_window(id))
            .filter(|parent| !Rc::ptr_eq(&self.0, &parent.0))
            .ok_or(GdkWindowError::WrongWindowType)?;
        self.same_display(&parent)?;
        let root = screen.get_root_window();
        let mut geometry = self.get_geometry().await?;
        if geometry.native.root != root || parent.get_geometry().await?.native.root != root {
            return Err(GdkWindowError::WrongDisplay);
        }
        let origin = parent.get_origin().await?;
        if !origin.same_screen {
            return Err(GdkWindowError::WrongDisplay);
        }
        let snap = |scale: ScaleFactor, value: i64| {
            scale
                .snap_edge(value)
                .map_err(|_| GdkWindowError::CoordinateRange)
                .and_then(i32_value)
                .map(i64::from)
        };
        let parent_scale = parent.get_scale_factor();
        let left_edge = snap(parent_scale, i64::from(rect.x))?;
        let top_edge = snap(parent_scale, i64::from(rect.y))?;
        let anchor = placement_rectangle(
            i64::from(origin.native_x) + left_edge,
            i64::from(origin.native_y) + top_edge,
            snap(parent_scale, i64::from(rect.x) + i64::from(rect.width))? - left_edge,
            snap(parent_scale, i64::from(rect.y) + i64::from(rect.height))? - top_edge,
        )?;
        // The monitor whose geometry overlaps the anchor most, else the one at its center.
        let mut best = None;
        let mut largest = 0_u64;
        for index in 0..screen.get_n_monitors() {
            let monitor = screen
                .get_monitor(index)
                .ok_or(GdkWindowError::InvalidMonitor)?;
            let geometry = placement_monitor_geometry(&monitor)?;
            if let Some(overlap) = geometry.intersection(anchor) {
                let area = u64::from(overlap.width()) * u64::from(overlap.height());
                if area > largest {
                    largest = area;
                    best = Some(monitor);
                }
            }
        }
        let center = (
            anchor.x() + i64::from(anchor.width()) / WINDOW_PLACEMENT_ANCHOR_DIVISOR,
            anchor.y() + i64::from(anchor.height()) / WINDOW_PLACEMENT_ANCHOR_DIVISOR,
        );
        let monitor = best
            .or_else(|| nearest_monitor_native(&screen, center))
            .ok_or(GdkWindowError::InvalidMonitor)?;
        if self.follows_output_scale() && self.get_scale_factor() != monitor.get_scale_factor() {
            let old_scale = self.get_scale_factor();
            let width = old_scale
                .unscale_edge(i64::from(geometry.native.geometry.width))
                .map_err(|_| GdkWindowError::CoordinateRange)?
                .max(1);
            let height = old_scale
                .unscale_edge(i64::from(geometry.native.geometry.height))
                .map_err(|_| GdkWindowError::CoordinateRange)?
                .max(1);
            self.apply_scale_factor(monitor.get_scale_factor())?;
            self.resize(width as f64, height as f64).await?;
            self.refresh_scaled_cursors().await?;
            geometry = self.get_geometry().await?;
        }
        let bounds = placement_workarea(&monitor)?;
        let shadows: [i64; WINDOW_PLACEMENT_EDGE_COUNT] = match self
            .words(b"_GTK_FRAME_EXTENTS", WINDOW_CARDINAL_ATOM)
            .await?
        {
            None => [0; WINDOW_PLACEMENT_EDGE_COUNT],
            Some(edges) if edges.len() == WINDOW_PLACEMENT_EDGE_COUNT => {
                std::array::from_fn(|index| i64::from(edges[index]))
            }
            _ => return Err(GdkWindowError::WrongReply),
        };
        let [left, right, top, bottom] = shadows;
        let width = i64::from(geometry.native.geometry.width) - left - right;
        let height = i64::from(geometry.native.geometry.height) - top - bottom;
        if width < 0 || height < 0 {
            return Err(GdkWindowError::CoordinateRange);
        }
        let rect_signs = rect_anchor.anchor_signs();
        let window_signs = window_anchor.anchor_signs();
        let scale = self.get_scale_factor();
        let (x, flipped_x) = placement_axis(
            (bounds.x(), i64::from(bounds.width())),
            (anchor.x(), i64::from(anchor.width())),
            width,
            (rect_signs.0, window_signs.0),
            snap(scale, i64::from(offset_x))?,
            hints.contains(GdkAnchorHints::FLIP_X),
        );
        let (y, flipped_y) = placement_axis(
            (bounds.y(), i64::from(bounds.height())),
            (anchor.y(), i64::from(anchor.height())),
            height,
            (rect_signs.1, window_signs.1),
            snap(scale, i64::from(offset_y))?,
            hints.contains(GdkAnchorHints::FLIP_Y),
        );
        let with_shadows = |x: i64, y: i64, width: i64, height: i64| {
            placement_rectangle(
                x - left,
                y - top,
                width + left + right,
                height + top + bottom,
            )
        };
        let flipped_rect = with_shadows(x, y, width, height)?;
        let (mut x, mut y, mut width, mut height) = (x, y, width, height);
        constrain_placement_axis(
            &mut x,
            &mut width,
            (bounds.x(), i64::from(bounds.width())),
            hints.contains(GdkAnchorHints::SLIDE_X),
            hints.contains(GdkAnchorHints::RESIZE_X),
        );
        constrain_placement_axis(
            &mut y,
            &mut height,
            (bounds.y(), i64::from(bounds.height())),
            hints.contains(GdkAnchorHints::SLIDE_Y),
            hints.contains(GdkAnchorHints::RESIZE_Y),
        );
        let final_rect = with_shadows(x, y, width, height)?;
        let range = |_| GdkWindowError::CoordinateRange;
        let native = X11WindowGeometry {
            x: i16::try_from(final_rect.x()).map_err(range)?,
            y: i16::try_from(final_rect.y()).map_err(range)?,
            width: u16::try_from(final_rect.width().max(1)).map_err(range)?,
            height: u16::try_from(final_rect.height().max(1)).map_err(range)?,
        };
        let request = if native.width != geometry.native.geometry.width
            || native.height != geometry.native.geometry.height
        {
            self.configure(native).await?
        } else {
            self.sent(X11CoreWindowOperation::Move {
                x: native.x,
                y: native.y,
            })
            .await?
        };
        self.0.placement.emit(&GdkWindowMovedToRect {
            window: self.clone(),
            anchor,
            flipped_rect,
            final_rect,
            flipped_x,
            flipped_y,
            request,
        });
        Ok(())
    }

    /// Ask the WM to show its window menu for a button event, after releasing the seat grabs.
    /// Returns false when the event is not a button event or the WM lacks the capability.
    pub async fn show_window_menu(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, GdkWindowError> {
        self.live()?;
        if !matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress | GdkEventType::ButtonRelease
        ) {
            return Ok(false);
        }
        if event
            .get_screen()
            .is_some_and(|screen| screen.display() != &self.get_display())
        {
            return Err(GdkWindowError::WrongDisplay);
        }
        let device = event
            .get_device()
            .ok_or(GdkWindowError::UnsupportedDevice)?;
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        if device.get_source() == GdkInputSource::Keyboard {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        let native_display = self.0.display.open_native_desktop()?;
        let worker = &self.0.display.0.worker;
        if !native_display.worker().shares_connection_with(worker) {
            return Err(GdkWindowError::UnboundNativeDisplay);
        }
        let source = device
            .window_menu_source(worker)
            .map_err(GdkWindowError::Device)?;
        if source.is_none() {
            self.validate_core_pointer(&device)?;
        }
        let seat = device.get_seat().ok_or(GdkWindowError::UnsupportedDevice)?;
        let point = event
            .get_root_coords()
            .ok_or(GdkWindowError::CoordinateRange)?;
        let scale = self.get_root_scale_factor();
        // The WM payload follows the source's integer conversion toward zero,
        // including negative roots; invalid inputs refuse before any release.
        let truncated = |logical: f64| -> Result<i32, GdkWindowError> {
            let value = scaled_native(scale, logical).trunc();
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                Err(GdkWindowError::CoordinateRange)
            } else {
                Ok(value as i32)
            }
        };
        let (root_x, root_y) = (truncated(point.x)?, truncated(point.y)?);
        let root = self.get_geometry().await?.native.root;
        if !self
            .control(X11WindowControl::WindowMenuSupport { root })
            .await?
        {
            return Ok(false);
        }
        drop(seat.ungrab().await);
        self.advise(X11WindowControl::WindowMenuForDevice {
            root,
            device: source.map(|source| source.id),
            root_x,
            root_y,
        })
        .await?;
        Ok(true)
    }
}

#[derive(Clone)]
struct GdkWindowInputShape {
    rectangles: Option<Vec<PixelRect>>,
    x: i16,
    y: i16,
}

impl GdkWindow {
    // Pass-through gives this window the union of the other windows' input shapes.
    fn pass_through_input_operation(&self) -> X11NativeDesktopOperation {
        X11NativeDesktopOperation::ChildShapes {
            window: self.native_window(),
            children: self.other_native_windows(),
            kind: X11ShapeKind::Input,
            merge: false,
            parent_input_specified: false,
        }
    }

    // Queued after the child's own request, so the server computes the region after the change.
    fn queue_parent_pass_through(parent: Option<GdkWindow>) {
        let Some(parent) =
            parent.filter(|parent| parent.get_pass_through() && !parent.is_destroyed())
        else {
            return;
        };
        let operation = X11DesktopOperation::Native(parent.pass_through_input_operation());
        if let Ok(pending) = parent
            .0
            .display
            .0
            .worker
            .submit(X11Operation::Desktop(operation))
        {
            drop(pending.detach());
        }
    }

    pub async fn refresh_pass_through_input(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if !self.get_pass_through() {
            return Ok(());
        }
        self.shape_write(self.pass_through_input_operation())
            .await?;
        self.0.input_shape_specified.set(Some(true));
        Ok(())
    }

    pub fn get_pass_through(&self) -> bool {
        self.0.pass_through.get()
    }

    /// Pass-through admits mapped child input regions, kept current on child structure changes,
    /// and restores the latest explicit or default shape when disabled.
    pub async fn set_pass_through(&self, pass_through: bool) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.pass_through.get() == pass_through {
            return self.refresh_pass_through_input().await;
        }
        if pass_through {
            let specified = self.0.input_shape_specified.get().unwrap_or(false);
            let rectangles = if specified {
                let window = self.get_geometry().await?.native.window;
                let kind = X11ShapeKind::Input;
                match self
                    .shape_operation(X11NativeDesktopOperation::ShapeRectangles { window, kind })
                    .await?
                {
                    X11NativeDesktopResult::ShapeRectangles(rectangles) => Some(rectangles),
                    _ => return Err(GdkWindowError::WrongReply),
                }
            } else {
                None
            };
            *self.0.pass_through_restore.borrow_mut() = Some(GdkWindowInputShape {
                rectangles,
                x: 0,
                y: 0,
            });
            self.0.pass_through.set(true);
            self.shape_write(self.pass_through_input_operation())
                .await?;
            self.0.input_shape_specified.set(Some(true));
        } else {
            let saved =
                self.0
                    .pass_through_restore
                    .borrow()
                    .clone()
                    .unwrap_or(GdkWindowInputShape {
                        rectangles: None,
                        x: 0,
                        y: 0,
                    });
            let specified = saved.rectangles.is_some();
            self.0.pass_through.set(false);
            self.shape_write(X11NativeDesktopOperation::ShapeSet {
                window: self.native_window(),
                kind: X11ShapeKind::Input,
                rectangles: saved.rectangles,
                x: saved.x,
                y: saved.y,
            })
            .await?;
            self.0.input_shape_specified.set(Some(specified));
            self.0.pass_through_restore.borrow_mut().take();
        }
        Ok(())
    }

    fn toplevel_updates_frozen(&self) -> Result<bool, GdkWindowError> {
        let mut window = self.clone();
        loop {
            if window.0.frame_clock.is_frozen() {
                return Ok(true);
            }
            let Some(parent) = window.0.logical_parent.get() else {
                return Ok(false);
            };
            if parent == window.0.screen_root {
                return Ok(false);
            }
            window = window
                .0
                .display
                .lookup_native_window(parent)
                .ok_or(GdkWindowError::UnknownLogicalParent)?;
        }
    }

    pub fn freeze_toplevel_updates_libgtk_only(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Err(GdkWindowError::WrongWindowType);
        }
        self.0
            .frame_clock
            .freeze()
            .map_err(GdkWindowError::FrameClock)
    }

    /// Thaw the frame clock and request a paint phase when a descendant has pending damage.
    pub fn thaw_toplevel_updates_libgtk_only(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Err(GdkWindowError::WrongWindowType);
        }
        // The unmapped window's own freeze is not the caller's to release.
        if self.0.frame_clock.freeze_count() <= u32::from(self.0.map_frozen.get()) {
            return Err(GdkWindowError::FrameClock(
                crate::frame_pacing::GdkFrameClockError::FreezeUnderflow,
            ));
        }
        self.thaw_frame_clock()
    }

    // GDK's thaw schedules an update: a paint phase when a descendant has pending damage.
    fn thaw_frame_clock(&self) -> Result<(), GdkWindowError> {
        self.0
            .frame_clock
            .thaw()
            .map_err(GdkWindowError::FrameClock)?;
        let damaged = self.0.display.registered().into_iter().any(|window| {
            !window.is_destroyed()
                && (window.0.raster.full_damage.get() || !window.0.raster.dirty.borrow().is_empty())
                && window.logical_depth_from(self).is_some()
        });
        if !damaged {
            return Ok(());
        }
        let paint = crate::frame_pacing::GdkFramePhase::Paint;
        self.0
            .frame_clock
            .request_phase(crate::frame_pacing::GdkFramePhases::phase(paint))
            .map_err(GdkWindowError::FrameClock)
    }

    /// Adds or removes the one freeze that stands for the toplevel being unmapped.
    fn set_map_frozen(&self, frozen: bool) -> Result<(), GdkWindowError> {
        if self.0.map_frozen.replace(frozen) == frozen {
            return Ok(());
        }
        if frozen {
            self.0
                .frame_clock
                .freeze()
                .map_err(GdkWindowError::FrameClock)
        } else {
            self.thaw_frame_clock()
        }
    }

    // GDK X11's toplevel clock wiring, before any user handler: predict at before-paint, complete
    // at after-paint (no frame sync), flush-events pauses events until the resume-events it asks.
    fn connect_toplevel_clock(&self) {
        use crate::frame_pacing::GdkFramePhase as Phase;
        let clock = &self.0.frame_clock;
        let live = |weak: &std::rc::Weak<GdkWindowInner>| {
            weak.upgrade()
                .map(GdkWindow)
                .filter(|window| !window.is_destroyed())
        };
        let weak = Rc::downgrade(&self.0);
        clock.connect_phase(Phase::BeforePaint, move |clock| {
            if live(&weak).is_some() {
                predict_presentation(clock);
            }
        });
        let weak = Rc::downgrade(&self.0);
        clock.connect_phase(Phase::AfterPaint, move |clock| {
            if let (Some(_), Some(timings)) = (live(&weak), clock.get_current_timings()) {
                clock.complete_timings(&timings);
            }
        });
        let weak = Rc::downgrade(&self.0);
        clock.connect_phase(Phase::FlushEvents, move |clock| {
            if let Some(window) = live(&weak) {
                window.pause_frame_events();
                let resume = crate::frame_pacing::GdkFramePhases::phase(Phase::ResumeEvents);
                let _ = clock.request_phase(resume);
            }
        });
        let weak = Rc::downgrade(&self.0);
        clock.connect_phase(Phase::ResumeEvents, move |_| {
            if let Some(window) = weak.upgrade().map(GdkWindow) {
                window.resume_frame_events();
            }
        });
    }

    fn frame_event_queues(&self) -> Option<crate::gdk_event::GdkEventQueues> {
        self.0
            .display
            .native_desktop()
            .and_then(|display| display.bound_event_queues())
    }

    fn pause_frame_events(&self) {
        let Some(queues) = self.frame_event_queues() else {
            return;
        };
        let display = self.get_display();
        queues.flush_display(&display);
        if !self.0.events_paused.get() && queues.pause_display(&display) {
            self.0.events_paused.set(true);
        }
    }

    fn resume_frame_events(&self) {
        if !self.0.events_paused.replace(false) {
            return;
        }
        if let Some(queues) = self.frame_event_queues() {
            queues.unpause_display(&self.get_display());
        }
    }

    /// GDK get_native_device_event_mask: foreign windows keep the mask; others drop hints, add
    /// child-emulation interests, and pointer/button interests for toplevels and button presses.
    fn native_logical_mask(&self, events: GdkEventMask) -> GdkEventMask {
        let kind = self.0.window_type.get();
        if kind == GdkNativeWindowType::Foreign {
            return events;
        }
        // As in GDK, owned windows build every native selection from the window's own mask.
        let mut selected = self
            .get_events()
            .difference(GdkEventMask::POINTER_MOTION_HINT)
            .union(NATIVE_ROUTING_EVENTS);
        if matches!(
            kind,
            GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
        ) || selected.contains(GdkEventMask::BUTTON_PRESS)
        {
            selected = selected.union(NATIVE_TOPLEVEL_EVENTS);
        }
        selected
    }

    /// True when the display delivers master-device input through XI2, GDK's default.
    fn delivers_master_input(&self) -> bool {
        self.0
            .display
            .native_desktop()
            .is_some_and(|display| display.delivers_master_input())
    }

    /// GDK's X11 set_events: with XI2 master delivery the device manager's events go to
    /// XISelectEvents for all masters, the core mask keeps the rest plus structure/property.
    fn native_selection(&self, events: GdkEventMask) -> (X11EventMask, Option<GdkEventMask>) {
        let foreign = self.0.window_type.get() == GdkNativeWindowType::Foreign;
        let backend = GdkEventMask::STRUCTURE.union(GdkEventMask::PROPERTY_CHANGE);
        let selected = self.native_logical_mask(events);
        if !self.delivers_master_input() {
            let core = selected.union(backend).core_selection_for_window(foreign).0;
            return (core, None);
        }
        let core = selected
            .difference(XI2_HANDLED_EVENTS)
            .union(backend)
            .core_selection_for_window(foreign)
            .0;
        (core, Some(selected.intersection(XI2_HANDLED_EVENTS)))
    }

    fn begin_motion_hint_rearm(
        &self,
        device: &GdkDevice,
    ) -> Result<crate::gdk_event::GdkMotionRearm, GdkWindowError> {
        let hint_error = |error| GdkWindowError::MotionHints(Rc::new(error));
        self.0
            .display
            .open_native_desktop()?
            .motion_hints()
            .map_err(hint_error)?
            .begin_rearm(device)
            .map_err(hint_error)
    }

    /// Commit the logical mask, select its core events and rearm motion hints when needed.
    async fn apply_event_mask(
        &self,
        events: GdkEventMask,
        merge_native: bool,
    ) -> Result<(), GdkWindowError> {
        let hint = GdkEventMask::POINTER_MOTION_HINT;
        self.live()?;
        let rearm = if self.get_events().contains(hint) || events.contains(hint) {
            let device = self.core_pointer()?;
            self.validate_policy_device(device)?;
            Some(self.begin_motion_hint_rearm(device)?)
        } else {
            None
        };
        self.commit_event_mask(events, merge_native).await?;
        if let Some(rearm) = &rearm {
            rearm
                .finish_for_window(self)
                .await
                .map_err(|error| GdkWindowError::MotionHints(Rc::new(error)))?;
        }
        Ok(())
    }

    /// Store the logical mask and select it natively: with XI2 master delivery the handled
    /// events go to all masters and the core mask keeps the rest, as GDK's event source does.
    async fn commit_event_mask(
        &self,
        events: GdkEventMask,
        merge_native: bool,
    ) -> Result<(), GdkWindowError> {
        self.0.event_mask.set(events);
        self.0.applied_selection.set(None);
        let selection = self.native_selection(events);
        let (mut native, masters) = selection;
        if merge_native {
            let mut merged = native.bits() | self.get_native_events().await?.bits();
            if self.0.window_type.get() != GdkNativeWindowType::Foreign {
                merged &= !X11EventMask::POINTER_MOTION_HINT.bits();
            }
            if masters.is_some() {
                merged &= !XI2_HANDLED_CORE_BITS;
            }
            native = X11EventMask::from_bits(merged).map_err(GdkWindowError::Native)?;
        }
        if let Some(masters) = masters {
            self.select_input_device_events(XI_ALL_MASTER_DEVICES, masters)
                .await?;
        }
        self.sent(X11CoreWindowOperation::SetEvents(native)).await?;
        self.0.applied_selection.set(Some(selection));
        Ok(())
    }

    /// Replace the pointer or keyboard core event bits of the server mask for a core device.
    pub(crate) async fn select_core_device_events(
        &self,
        device: &GdkDevice,
        events: X11EventMask,
    ) -> Result<X11Request, GdkWindowError> {
        const POINTER_BITS: u32 = (1 << 2)
            | (1 << 3)
            | (1 << 6)
            | X11EventMask::POINTER_MOTION_HINT.bits()
            | (1 << 8)
            | (1 << 9)
            | (1 << 10)
            | (1 << 11)
            | (1 << 12)
            | (1 << 13);
        const KEYBOARD_BITS: u32 = (1 << 0) | (1 << 1) | (1 << 21);
        self.live()?;
        if device.is_retired() {
            return Err(GdkWindowError::StaleDevice);
        }
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        let core = &self.0.display.0;
        let pointer = core.core_pointer.as_ref() == Some(device);
        let keyboard = core.core_keyboard.as_ref() == Some(device);
        if !device.core_pair_authority() || !pointer && !keyboard {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        let previous = self.get_native_events().await?;
        let mask = if pointer { POINTER_BITS } else { KEYBOARD_BITS };
        let merged = X11EventMask::from_bits((previous.bits() & !mask) | (events.bits() & mask))
            .map_err(GdkWindowError::Native)?;
        self.set_native_events(merged).await
    }

    pub async fn get_motion_history(
        &self,
        start: u32,
        stop: u32,
    ) -> Result<crate::x11::X11MotionHistoryObservation, GdkWindowError> {
        match self
            .core(X11CoreWindowOperation::MotionHistory { start, stop })
            .await?
        {
            X11CoreWindowResult::MotionHistory(history) => Ok(history),
            _ => Err(GdkWindowError::WrongReply),
        }
    }
}

pub struct GdkNativeWindowCreated {
    pub window: GdkWindow,
    pub request: X11Request,
}

impl GdkWindowDisplay {
    /// Child geometry is in physical parent coordinates with the parent's scale; drawing children
    /// inherit visual, depth and colormap.
    pub async fn create_child_output(
        &self,
        parent: &GdkWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let logical = raw_logical_mask(events);
        self.create_child(parent, geometry, events, false, logical)
            .await
    }

    pub async fn create_child_input(
        &self,
        parent: &GdkWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let logical = raw_logical_mask(events);
        self.create_child(parent, geometry, events, true, logical)
            .await
    }

    async fn create_child(
        &self,
        parent: &GdkWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        input_only: bool,
        logical: Option<GdkEventMask>,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        parent.live()?;
        if !Rc::ptr_eq(&self.0, &parent.0.display.0) {
            return Err(GdkWindowError::WrongDisplay);
        }
        if !input_only && parent.0.input_only {
            return Err(GdkWindowError::WrongWindowType);
        }
        let parent_window = parent.native_window();
        let operation = if input_only {
            X11Operation::CreateChildInput {
                parent: parent_window,
                geometry,
                events,
            }
        } else {
            X11Operation::CreateChildOutput {
                parent: parent_window,
                geometry,
                events,
            }
        };
        let scale = parent.get_scale_factor();
        let created = self
            .create_and_adopt(operation, scale, GdkNativeWindowType::Child, logical)
            .await?;
        let position = Some((geometry.x, geometry.y));
        created.window.0.native_position.set(position);
        Ok(created)
    }

    pub async fn create_input_only(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
    ) -> Result<GdkWindow, GdkWindowError> {
        self.create_input_only_with_policy(parent, geometry, events, scale, true)
            .await
    }

    /// gdk_window_new for an override-redirect input-only root child: the logical mask is
    /// exactly events, so touch and other XI2-only interests survive creation.
    pub(crate) async fn create_input_only_with_events(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: GdkEventMask,
        scale: ScaleFactor,
    ) -> Result<GdkWindow, GdkWindowError> {
        let operation = X11Operation::CreateInput {
            parent,
            geometry,
            events: events.core_selection().0,
            override_redirect: true,
        };
        let kind = root_child_type(true);
        let logical = (events.bits() != 0).then_some(events);
        self.create_and_adopt(operation, scale, kind, logical)
            .await
            .map(|created| created.window)
    }

    /// gdk_window_new for a child at logical geometry: the logical mask is exactly the events
    /// asked for (ButtonPress implies no scroll), selected natively with GDK's interests.
    pub(crate) async fn create_child_logical(
        &self,
        parent: &GdkWindow,
        geometry: crate::geometry::GdkRectangle,
        events: GdkEventMask,
        input_only: bool,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let native = logical_child_geometry(parent, geometry)?;
        let raw = events.core_selection().0;
        let logical = (events.bits() != 0).then_some(events);
        self.create_child(parent, native, raw, input_only, logical)
            .await
    }

    pub(crate) async fn create_input_only_with_policy(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
        override_redirect: bool,
    ) -> Result<GdkWindow, GdkWindowError> {
        self.create_input_only_observed(parent, geometry, events, scale, override_redirect)
            .await
            .map(|created| created.window)
    }

    pub(crate) async fn create_input_only_observed(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
        override_redirect: bool,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let operation = X11Operation::CreateInput {
            parent,
            geometry,
            events,
            override_redirect,
        };
        let kind = root_child_type(override_redirect);
        self.create_and_adopt(operation, scale, kind, raw_logical_mask(events))
            .await
    }

    /// Unmapped system-visual InputOutput root child; the caller owns its destruction.
    pub async fn create_temporary_output(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let operation = X11Operation::CreateOutput {
            parent,
            geometry,
            events,
            override_redirect: true,
        };
        let logical = raw_logical_mask(events);
        self.create_and_adopt(operation, scale, GdkNativeWindowType::Temporary, logical)
            .await
    }

    /// Create an unmapped root child with an exact visual from the screen's catalog.
    pub async fn create_output_with_visual(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: X11EventMask,
        scale: ScaleFactor,
        visual: crate::x11::X11Visual,
        override_redirect: bool,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let operation = X11Operation::CreateOutputWithVisual {
            parent,
            geometry,
            events,
            visual,
            override_redirect,
        };
        let kind = root_child_type(override_redirect);
        self.create_and_adopt(operation, scale, kind, raw_logical_mask(events))
            .await
    }

    /// gdk_window_new for a root child with an exact visual: the logical mask is exactly events.
    pub(crate) async fn create_output_with_events(
        &self,
        parent: X11PeerWindow,
        geometry: X11WindowGeometry,
        events: GdkEventMask,
        scale: ScaleFactor,
        visual: crate::x11::X11Visual,
        override_redirect: bool,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        let operation = X11Operation::CreateOutputWithVisual {
            parent,
            geometry,
            events: events.core_selection().0,
            visual,
            override_redirect,
        };
        let kind = root_child_type(override_redirect);
        self.create_and_adopt(operation, scale, kind, Some(events))
            .await
    }

    /// Create a native window and adopt it with its logical mask, as gdk_window_new records the
    /// attributes' mask; if adoption fails or is abandoned, the window is destroyed again.
    async fn create_and_adopt(
        &self,
        operation: X11Operation,
        scale: ScaleFactor,
        kind: GdkNativeWindowType,
        logical: Option<GdkEventMask>,
    ) -> Result<GdkNativeWindowCreated, GdkWindowError> {
        self.ensure_open()?;
        let (window, request) = match self.submit(operation).await? {
            X11OperationResult::InputWindowCreated { window, request }
            | X11OperationResult::ChildWindowCreated { window, request }
            | X11OperationResult::Created {
                window, request, ..
            } => (window, request),
            _ => return Err(GdkWindowError::WrongReply),
        };
        let mut lease = NativeCreateLease {
            worker: self.0.worker.clone(),
            window: Some(window),
        };
        let window = self.adopt_typed(window, scale, kind).await?;
        window.0.input_shape_specified.set(Some(false));
        lease.window = None;
        if let Some(events) = logical {
            if let Err(error) = window.commit_event_mask(events, false).await {
                if let Ok(Some(retire)) = window.destroy_queued() {
                    drop(retire);
                }
                return Err(error);
            }
        }
        Ok(GdkNativeWindowCreated { window, request })
    }
}

// The logical mask a raw creation selection stands for; an empty selection records none.
fn raw_logical_mask(events: X11EventMask) -> Option<GdkEventMask> {
    (events.bits() != 0).then(|| GdkEventMask::from_core_selection(events))
}

fn logical_child_geometry(
    parent: &GdkWindow,
    geometry: crate::geometry::GdkRectangle,
) -> Result<X11WindowGeometry, GdkWindowError> {
    let scale = parent.get_scale_factor();
    Ok(X11WindowGeometry {
        x: native_coordinate(scale, f64::from(geometry.x))?,
        y: native_coordinate(scale, f64::from(geometry.y))?,
        width: native_extent(scale, f64::from(geometry.width))?,
        height: native_extent(scale, f64::from(geometry.height))?,
    })
}

fn root_child_type(override_redirect: bool) -> GdkNativeWindowType {
    if override_redirect {
        GdkNativeWindowType::Temporary
    } else {
        GdkNativeWindowType::Toplevel
    }
}

// Destroys a created native window that was not adopted, including when the future is dropped.
struct NativeCreateLease {
    worker: X11Worker,
    window: Option<X11Window>,
}

impl Drop for NativeCreateLease {
    fn drop(&mut self) {
        if let Some(window) = self.window.take() {
            let _ = self.worker.retire_window(window);
        }
    }
}

// Self leadership is a sentinel so the window does not own itself; a leader link that closes a
// cycle is weak, so mutually grouped windows do not keep each other alive.
enum GdkWindowGroupLeader {
    ThisWindow,
    Other(GdkWindow),
    Cyclic(WeakGdkWindow),
}

impl GdkWindowGroupLeader {
    fn leader(&self) -> Option<GdkWindow> {
        match self {
            Self::ThisWindow => None,
            Self::Other(leader) => Some(leader.clone()),
            Self::Cyclic(leader) => leader.upgrade(),
        }
    }
}

impl GdkWindow {
    pub fn get_group(&self) -> Option<GdkWindow> {
        if self.is_destroyed()
            || self.get_display().is_closed()
            || self.0.window_type.get() == GdkNativeWindowType::Child
        {
            return None;
        }
        match self.0.group_leader.borrow().as_ref()? {
            GdkWindowGroupLeader::ThisWindow => Some(self.clone()),
            group => group.leader(),
        }
    }

    async fn default_group(&self) -> Result<Option<GdkWindow>, GdkWindowError> {
        let Some(display) = self.0.display.native_desktop() else {
            return Ok(None);
        };
        if display.identity() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        let group = display
            .get_default_group()
            .await
            .map_err(|error| GdkWindowError::DefaultGroup(Box::new(error)))?;
        self.live()?;
        self.same_display(&group)?;
        Ok(Some(group))
    }

    // Explicit None stores the display default, while an untouched window has no explicit group;
    // mapping still writes the ICCCM fallback. Leader chains may loop back, as in GDK.
    pub async fn set_group(&self, group: Option<&GdkWindow>) -> Result<(), GdkWindowError> {
        self.live()?;
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Err(GdkWindowError::WrongWindowType);
        }
        let selected = match group {
            Some(group) => {
                self.same_display(group)?;
                group.live()?;
                group.clone()
            }
            None => self
                .default_group()
                .await?
                .ok_or(GdkWindowError::WrongDisplay)?,
        };
        let leader = if self.shares_object_with(&selected) {
            GdkWindowGroupLeader::ThisWindow
        } else if selected.group_chain_reaches(self) {
            GdkWindowGroupLeader::Cyclic(selected.downgrade())
        } else {
            GdkWindowGroupLeader::Other(selected.clone())
        };
        self.0.group_leader.replace(Some(leader));
        self.set_native_group(&selected).await
    }

    fn group_chain_reaches(&self, target: &GdkWindow) -> bool {
        let mut visited: Vec<GdkWindow> = Vec::new();
        let mut next = Some(self.clone());
        while let Some(group) = next {
            if group.shares_object_with(target) {
                return true;
            }
            if visited.iter().any(|known| known.shares_object_with(&group)) {
                return false;
            }
            next = group
                .0
                .group_leader
                .borrow()
                .as_ref()
                .and_then(|link| link.leader());
            visited.push(group);
        }
        false
    }

    async fn synchronize_group_hint(&self) -> Result<(), GdkWindowError> {
        if self.0.window_type.get() == GdkNativeWindowType::Child {
            return Ok(());
        }
        let selected = match self.get_group().filter(|group| !group.is_destroyed()) {
            Some(group) => Some(group),
            None => self.default_group().await?,
        };
        match selected {
            Some(selected) => self.set_native_group(&selected).await,
            None => Ok(()),
        }
    }
}

// Per-device event masks and cursors, per-source masks applied to floating devices as they
// appear, and the main-context task that applies queued source devices.
#[derive(Default)]
struct WindowDevicePolicies {
    events: RefCell<Vec<(WeakGdkDevice, GdkEventMask)>>,
    cursors: RefCell<Vec<(WeakGdkDevice, GdkCursor)>>,
    sources: RefCell<Vec<(GdkInputSource, GdkEventMask)>>,
    manager: RefCell<Option<WindowSourceManagerBinding>>,
    source_pending: RefCell<std::collections::VecDeque<WeakGdkDevice>>,
    source_context: RefCell<Option<crate::context::WeakMainContext>>,
    source_task: Cell<Option<crate::context::TaskId>>,
}

impl WindowDevicePolicies {
    fn cancel_source_task(&self) {
        let context = self
            .source_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        if let (Some(context), Some(task)) = (context, self.source_task.take()) {
            context.cancel(task);
        }
    }
}

struct WindowSourceManagerBinding {
    manager: crate::gdk_device::WeakGdkDeviceManager,
    handlers: [HandlerId; 3],
}

impl Drop for WindowSourceManagerBinding {
    fn drop(&mut self) {
        if let Some(manager) = self.manager.upgrade() {
            for handler in self.handlers {
                manager.disconnect(handler);
            }
        }
    }
}

fn is_device(source: &WeakGdkDevice, device: &GdkDevice) -> bool {
    source.upgrade().as_ref() == Some(device)
}

impl GdkWindow {
    fn validate_policy_device(&self, device: &GdkDevice) -> Result<(), GdkWindowError> {
        self.live()?;
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        if device.is_retired() {
            return Err(GdkWindowError::StaleDevice);
        }
        if !device.core_input_authority() && device.get_native_input_id().is_none() {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        Ok(())
    }

    pub fn get_device_events(&self, device: &GdkDevice) -> Result<GdkEventMask, GdkWindowError> {
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        if self.is_destroyed() || device.is_retired() {
            return Ok(GdkEventMask::default());
        }
        Ok(self
            .0
            .device_policies
            .events
            .borrow()
            .iter()
            .find(|(source, _)| is_device(source, device))
            .map_or_else(GdkEventMask::default, |(_, mask)| *mask))
    }

    /// Core devices select core events on the server, XI2 devices select their XI2 events
    /// (XISelectEvents) on this window; other devices use their backend.
    pub async fn set_device_events(
        &self,
        device: &GdkDevice,
        events: GdkEventMask,
    ) -> Result<(), GdkWindowError> {
        self.validate_policy_device(device)?;
        let previous = self.get_device_events(device)?;
        let hint = GdkEventMask::POINTER_MOTION_HINT;
        let core = &self.0.display.0;
        let core_pointer =
            core.core_pointer.as_ref() == Some(device) && device.core_pair_authority();
        let rearm = if core_pointer
            && (self.get_events().contains(hint)
                || previous.contains(hint)
                || events.contains(hint))
        {
            Some(self.begin_motion_hint_rearm(device)?)
        } else {
            None
        };
        {
            let mut policies = self.0.device_policies.events.borrow_mut();
            policies
                .retain(|(source, _)| source.upgrade().is_some_and(|source| !source.is_retired()));
            policies.retain(|(source, _)| !is_device(source, device));
            if events.bits() != 0 {
                policies.push((device.downgrade(), events));
            }
        }
        let core_keyboard =
            core.core_keyboard.as_ref() == Some(device) && device.core_pair_authority();
        let client_master = self
            .event_device_manager()
            .filter(|_| self.delivers_master_input())
            .and_then(|manager| manager.client_master_id(device));
        if let Some(id) = client_master {
            let selection = self.native_logical_mask(events);
            self.select_input_device_events(id, selection).await?;
        } else if core_pointer || core_keyboard {
            let foreign = self.0.window_type.get() == GdkNativeWindowType::Foreign;
            let backend = GdkEventMask::STRUCTURE.union(GdkEventMask::PROPERTY_CHANGE);
            let selection = self.native_logical_mask(events).union(backend);
            let selection = selection.core_selection_for_window(foreign).0;
            self.select_core_device_events(device, selection).await?;
        } else if let Some(id) = device.get_native_input_id() {
            let selection = self.native_logical_mask(events);
            self.select_input_device_events(id.value(), selection)
                .await?;
        } else {
            device
                .select_window_events_backend(self, events)
                .map_err(GdkWindowError::Device)?;
        }
        if let Some(rearm) = &rearm {
            rearm
                .finish_for_window(self)
                .await
                .map_err(|error| GdkWindowError::MotionHints(Rc::new(error)))?;
        }
        Ok(())
    }

    fn validate_cursor_device(&self, device: &GdkDevice) -> Result<(), GdkWindowError> {
        if device.get_device_type() != GdkDeviceType::Master
            || device.get_source() == GdkInputSource::Keyboard
        {
            return Err(GdkWindowError::UnsupportedDevice);
        }
        Ok(())
    }

    pub fn get_device_cursor(
        &self,
        device: &GdkDevice,
    ) -> Result<Option<GdkCursor>, GdkWindowError> {
        if device.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        self.validate_cursor_device(device)?;
        if device.is_retired() {
            return Ok(None);
        }
        Ok(self
            .0
            .device_policies
            .cursors
            .borrow()
            .iter()
            .find(|(source, _)| is_device(source, device))
            .map(|(_, cursor)| cursor.clone()))
    }

    /// The core pointer's cursor is installed on the server, falling back to the window cursor.
    pub async fn set_device_cursor(
        &self,
        device: &GdkDevice,
        cursor: Option<&GdkCursor>,
    ) -> Result<(), GdkWindowError> {
        self.validate_policy_device(device)?;
        self.validate_cursor_device(device)?;
        if cursor.is_some_and(|cursor| cursor.get_display() != &self.get_display()) {
            return Err(GdkWindowError::WrongDisplay);
        }
        self.0
            .cursor_epoch
            .set(self.0.cursor_epoch.get().wrapping_add(1));
        {
            let mut policies = self.0.device_policies.cursors.borrow_mut();
            policies.retain(|(source, _)| !is_device(source, device));
            if let Some(cursor) = cursor {
                policies.push((device.downgrade(), cursor.clone()));
            }
        }
        if self.0.display.0.core_pointer.as_ref() == Some(device) {
            self.install_current_cursor().await
        } else {
            device
                .set_window_cursor_backend(self, cursor)
                .map_err(GdkWindowError::Device)
        }
    }

    pub fn get_source_events(&self, source: GdkInputSource) -> GdkEventMask {
        self.0
            .device_policies
            .sources
            .borrow()
            .iter()
            .find(|(kind, _)| *kind == source)
            .map_or_else(GdkEventMask::default, |(_, events)| *events)
    }

    /// Select the main context that applies source masks to devices as they appear.
    pub fn bind_device_policy_context(&self, context: Option<&crate::context::MainContext>) {
        let policies = &self.0.device_policies;
        policies.cancel_source_task();
        policies
            .source_context
            .replace(context.map(crate::context::MainContext::downgrade));
        self.schedule_source_events();
    }

    fn queue_source_device(&self, device: &GdkDevice) {
        if self.is_destroyed()
            || device.is_retired()
            || self.get_source_events(device.get_source()).bits() == 0
        {
            return;
        }
        {
            let mut pending = self.0.device_policies.source_pending.borrow_mut();
            if pending.iter().any(|source| is_device(source, device)) {
                return;
            }
            pending.push_back(device.downgrade());
        }
        self.schedule_source_events();
    }

    // One task at a time drains the queue; it reschedules itself for devices queued meanwhile.
    fn schedule_source_events(&self) {
        let policies = &self.0.device_policies;
        if self.is_destroyed()
            || policies.source_task.get().is_some()
            || policies.source_pending.borrow().is_empty()
        {
            return;
        }
        let context = policies
            .source_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        let Some(context) = context else {
            return;
        };
        let weak = self.downgrade();
        let task = context.spawn_local(async move {
            if let Some(window) = weak.upgrade() {
                let result = window.reconcile_source_events().await;
                window.0.device_policies.source_task.set(None);
                if result.is_ok() {
                    window.schedule_source_events();
                }
            }
        });
        policies.source_task.set(Some(task));
    }

    /// Track devices of the manager: added or changed devices receive their source mask and
    /// removed devices lose their policies.
    pub fn bind_source_event_manager(
        &self,
        manager: &crate::gdk_device::GdkDeviceManager,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        if manager.get_display() != self.get_display() {
            return Err(GdkWindowError::WrongDisplay);
        }
        // Rebinding, even to the same manager, replaces the previous binding and its handlers.
        let weak = self.downgrade();
        let added = manager.on_device_added(move |device| {
            if device.get_device_type() == GdkDeviceType::Floating {
                if let Some(window) = weak.upgrade() {
                    window.queue_source_device(device);
                }
            }
        });
        let weak = self.downgrade();
        let changed = manager.on_device_changed(move |device| {
            if matches!(
                device.get_device_type(),
                GdkDeviceType::Floating | GdkDeviceType::Slave
            ) {
                if let Some(window) = weak.upgrade() {
                    window.queue_source_device(device);
                }
            }
        });
        let weak = self.downgrade();
        let removed = manager.on_device_removed(move |device| {
            if let Some(window) = weak.upgrade() {
                let policies = &window.0.device_policies;
                policies
                    .cursors
                    .borrow_mut()
                    .retain(|(source, _)| !is_device(source, device));
                policies
                    .events
                    .borrow_mut()
                    .retain(|(source, _)| !is_device(source, device));
            }
        });
        self.0
            .device_policies
            .manager
            .replace(Some(WindowSourceManagerBinding {
                manager: manager.downgrade(),
                handlers: [added, changed, removed],
            }));
        for device in manager.list_devices(GdkDeviceType::Floating) {
            self.queue_source_device(&device);
        }
        Ok(())
    }

    /// Remember the mask for the source, then apply it to its current floating devices; the
    /// accounting comes first so a device task running between the writes applies the new mask.
    pub async fn set_source_events(
        &self,
        source: GdkInputSource,
        events: GdkEventMask,
    ) -> Result<(), GdkWindowError> {
        self.live()?;
        let manager = self
            .0
            .device_policies
            .manager
            .borrow()
            .as_ref()
            .and_then(|binding| binding.manager.upgrade())
            .or_else(|| {
                self.0
                    .display
                    .native_desktop()
                    .map(|display| display.get_device_manager())
            })
            .ok_or(GdkWindowError::UnsupportedDevice)?;
        {
            let mut sources = self.0.device_policies.sources.borrow_mut();
            sources.retain(|(kind, _)| *kind != source);
            if events.bits() != 0 {
                sources.push((source, events));
            }
        }
        self.bind_source_event_manager(&manager)?;
        let devices = manager.list_devices(GdkDeviceType::Floating);
        for device in devices
            .iter()
            .filter(|device| device.get_source() == source)
        {
            self.set_device_events(device, events).await?;
        }
        Ok(())
    }

    /// Apply source masks to queued devices of the bound manager; slaves lose the mask.
    pub async fn reconcile_source_events(&self) -> Result<(), GdkWindowError> {
        self.live()?;
        loop {
            let device = self
                .0
                .device_policies
                .source_pending
                .borrow_mut()
                .pop_front();
            let Some(device) = device else {
                return Ok(());
            };
            let Some(device) = device.upgrade().filter(|device| !device.is_retired()) else {
                continue;
            };
            let active_manager = self
                .0
                .device_policies
                .manager
                .borrow()
                .as_ref()
                .and_then(|binding| binding.manager.upgrade());
            let owned = active_manager.is_some_and(|active| {
                active
                    .list_devices(device.get_device_type())
                    .contains(&device)
            });
            if !owned {
                continue;
            }
            let mask = self.get_source_events(device.get_source());
            let desired = match device.get_device_type() {
                GdkDeviceType::Floating => mask,
                GdkDeviceType::Slave if mask.bits() != 0 => GdkEventMask::default(),
                _ => continue,
            };
            self.set_device_events(&device, desired).await?;
            self.live()?;
        }
    }

    pub fn get_composited(&self) -> bool {
        self.0.composite.snapshot().enabled
    }

    /// Redirect the window with Composite; a change of a mapped window damages the area it
    /// covers in its logical parent, as GDK's invalidate_in_parent does.
    pub async fn set_composited(&self, enabled: bool) -> Result<(), GdkWindowError> {
        self.live()?;
        let before = self.0.composite.snapshot().enabled;
        if before == enabled && !self.0.composite.has_pending() {
            return Ok(());
        }
        if self.0.input_only {
            return Err(GdkWindowError::WrongWindowType);
        }
        let command = self.0.composite.command(enabled);
        match self
            .shape_operation(X11NativeDesktopOperation::Composite(command))
            .await?
        {
            X11NativeDesktopResult::Done => {}
            _ => return Err(GdkWindowError::WrongReply),
        }
        if before != enabled
            && self.0.composite.snapshot().enabled == enabled
            && self.0.mapped.get()
        {
            self.invalidate_in_parent().await?;
        }
        Ok(())
    }

    fn invalidate_composite_parent(&self) -> Result<(), GdkWindowError> {
        if let Some(parent) = self.logical_parent_window() {
            parent.live()?;
            parent.0.raster.full_damage.set(true);
        }
        Ok(())
    }

    pub(crate) fn same_embedding_window(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn embedding_at_root(&self) -> bool {
        self.0.logical_parent.get().is_none()
            || self.0.logical_parent.get() == Some(self.0.screen_root)
    }

    pub(crate) fn embedding_live(&self) -> Result<(), GdkWindowError> {
        self.live()
    }

    pub(crate) fn embedding_state(&self) -> &crate::gdk_offscreen::GdkEmbeddingState {
        &self.0.embedding
    }

    pub fn embedding(&self) -> crate::gdk_offscreen::GdkEmbedder {
        crate::gdk_offscreen::GdkEmbedder::Native(self.clone())
    }
}

const X11_NOTIFY_ANCESTOR: u8 = 0;
const X11_NOTIFY_VIRTUAL: u8 = 1;
const X11_NOTIFY_INFERIOR: u8 = 2;
const X11_NOTIFY_NONLINEAR: u8 = 3;
const X11_NOTIFY_NONLINEAR_VIRTUAL: u8 = 4;
const X11_NOTIFY_POINTER: u8 = 5;
const X11_NOTIFY_GRAB: u8 = 1;
const X11_NOTIFY_UNGRAB: u8 = 2;
const X11_NOTIFY_WHILE_GRABBED: u8 = 3;
const X11_NOTIFY_PASSIVE_GRAB: u8 = 4;
const X11_NOTIFY_PASSIVE_UNGRAB: u8 = 5;
const X11_SCROLL_UP_BUTTON: u8 = 4;
const X11_SCROLL_DOWN_BUTTON: u8 = 5;
const X11_SCROLL_LEFT_BUTTON: u8 = 6;
const X11_SCROLL_RIGHT_BUTTON: u8 = 7;
const X11_VISIBILITY_NOTIFY: u8 = 15;
const X11_VISIBILITY_WINDOW_OFFSET: usize = 4;
const X11_VISIBILITY_STATE_OFFSET: usize = 8;
const GDK_KEY_VOID_SYMBOL: u32 = 0x00ff_ffff;
const GDK_KEY_ESCAPE: u32 = 0xff1b;
const GDK_KEY_RETURN: u32 = 0xff0d;
const GDK_KEY_KP_ENTER: u32 = 0xff8d;
const GDK_CONTROL_MASK: u32 = 1 << 2;
const GDK_PROPERTY_NEW_VALUE: u32 = 0;
const GDK_PROPERTY_DELETE: u32 = 1;
const CONTROL_CHARACTER_MASK: u32 = 0x1f;
const ASCII_DELETE: u32 = 0x7f;
pub const GDK_WINDOW_STATE_ICONIFIED: u32 = 1 << 1;
pub const GDK_WINDOW_STATE_STICKY: u32 = 1 << 3;
pub const GDK_WINDOW_STATE_FULLSCREEN: u32 = 1 << 4;
pub const GDK_WINDOW_STATE_ABOVE: u32 = 1 << 5;
pub const GDK_WINDOW_STATE_BELOW: u32 = 1 << 6;
pub const GDK_WINDOW_STATE_FOCUSED: u32 = 1 << 7;

/// GDK's cached toplevel hints: the _NET_WM_STATE ones beside the state flags, published again
/// on every map as window managers drop _NET_WM_STATE on withdrawal, and the icon-name mark.
#[derive(Default)]
struct GdkToplevelHints {
    modal: Cell<bool>,
    skip_taskbar: Cell<bool>,
    skip_pager: Cell<bool>,
    // GDK's "gdk-icon-name-set": an explicit icon name stops titles from naming the icon.
    icon_name_set: Cell<bool>,
}

/// GDK's X11 toplevel focus bookkeeping: keyboard focus is the window's own focus or, without
/// an EWMH window manager, pointer focus while the pointer is inside it.
#[derive(Default)]
struct GdkToplevelFocus {
    has_focus: Cell<bool>,
    has_focus_window: Cell<bool>,
    has_pointer_focus: Cell<bool>,
    has_pointer: Cell<bool>,
}

impl GdkToplevelFocus {
    fn has(&self) -> bool {
        self.has_focus.get() || self.has_pointer_focus.get()
    }
}

fn grab_notify_mode(mode: u8) -> bool {
    matches!(
        mode,
        X11_NOTIFY_GRAB | X11_NOTIFY_UNGRAB | X11_NOTIFY_PASSIVE_GRAB | X11_NOTIFY_PASSIVE_UNGRAB
    )
}

/// Display facts for one native translation: the queue receiving synthesized window states,
/// the current keymap, whether the next queued packet repeats a key release, and EWMH support.
pub(crate) struct GdkNativeTranslation<'a> {
    pub(crate) queues: &'a crate::gdk_event::GdkEventQueues,
    pub(crate) keymap: Option<crate::gdk_keymap::GdkKeymap>,
    pub(crate) release_repeats: bool,
    pub(crate) window_manager: bool,
}

// _gdk_x11_event_translate_keyboard_string: the keyval's character after Xlib's control-key
// mapping, or ESC/CR for Escape and Return; the text is UTF-8.
fn key_text(keyval: u32, state: u32) -> Vec<u8> {
    let character = (keyval != GDK_KEY_VOID_SYMBOL)
        .then(|| crate::keysym::keyval_to_unicode(keyval))
        .flatten();
    let Some(character) = character else {
        return match keyval {
            GDK_KEY_ESCAPE => b"\x1b".to_vec(),
            GDK_KEY_RETURN | GDK_KEY_KP_ENTER => b"\r".to_vec(),
            _ => Vec::new(),
        };
    };
    let mut code = u32::from(character);
    if state & GDK_CONTROL_MASK != 0 {
        code = match character {
            '@'..='~' | ' ' => code & CONTROL_CHARACTER_MASK,
            '2' => return vec![0],
            '3'..='7' => code - (u32::from('3') - 0x1b),
            '8' => ASCII_DELETE,
            '/' => u32::from('_') & CONTROL_CHARACTER_MASK,
            _ => code,
        };
    }
    char::from_u32(code)
        .map(|character| character.to_string().into_bytes())
        .unwrap_or_default()
}

impl GdkWindow {
    // GDK 3 client-side children get GDK_MAP and GDK_UNMAP only with their STRUCTURE mask or
    // their parent's SUBSTRUCTURE mask; native toplevels always report them.
    fn reports_structure(&self) -> bool {
        if self.0.window_type.get() != GdkNativeWindowType::Child
            || self.get_events().contains(GdkEventMask::STRUCTURE)
        {
            return true;
        }
        self.logical_parent_window()
            .is_some_and(|parent| parent.get_events().contains(GdkEventMask::SUBSTRUCTURE))
    }

    /// gdk_x11_display_translate_event and the core translator for this window's event: filters,
    /// then side effects (destroy, grabs, state, focus); returns the GdkEvents GDK queues.
    pub(crate) async fn translate_native_event(
        &self,
        event: &X11Event,
        context: &GdkNativeTranslation<'_>,
    ) -> Result<Vec<crate::gdk_event::GdkEvent>, GdkWindowError> {
        use crate::gdk_event::{GdkEvent, GdkEventPayload};
        let destroy = matches!(event.kind, X11EventKind::Destroy { .. });
        let was_destroyed = self.is_destroyed();
        if was_destroyed && !destroy {
            return Ok(Vec::new());
        }
        let event = if was_destroyed {
            event.clone()
        } else {
            match self.filter_native_event(event.clone())? {
                Some(event) => event,
                None => return Ok(Vec::new()),
            }
        };
        let own = |id: u32| id == self.native_window().id();
        let any = |kind| GdkEvent::native(self, kind, GdkEventPayload::Any, None, event.synthetic);
        let mut events = Vec::new();
        match &event.kind {
            X11EventKind::Input(input) => {
                if let Some(translated) = self.translate_input(&event, input, context)? {
                    events.push(translated);
                }
            }
            X11EventKind::Crossing(crossing) => {
                if let Some(translated) = self.translate_crossing_event(&event)? {
                    if !context.window_manager && crossing.detail != X11_NOTIFY_INFERIOR {
                        self.crossing_focus(crossing.entered, crossing.focus, &mut events)?;
                    }
                    events.push(translated);
                }
            }
            X11EventKind::Focus {
                focused,
                detail,
                mode,
                ..
            } => self.handle_focus(*focused, *detail, *mode, context, &mut events)?,
            X11EventKind::Destroy { .. } => {
                if !was_destroyed {
                    events.push(any(GdkEventType::Destroy)?);
                }
                if !event.synthetic {
                    self.0.native_retirement_queued.set(true);
                    self.forget_native_identity();
                }
            }
            X11EventKind::Unmap { event_window, .. } => {
                if own(*event_window) {
                    self.unmapped(context).await?;
                }
                if self.reports_structure() {
                    events.push(any(GdkEventType::Unmap)?);
                }
            }
            X11EventKind::Map { event_window, .. } => {
                if own(*event_window) && self.0.state_flags.get() & GDK_WINDOW_STATE_ICONIFIED != 0
                {
                    context
                        .queues
                        .synthesize_window_state(self, GDK_WINDOW_STATE_ICONIFIED, 0)?;
                }
                if self.reports_structure() {
                    events.push(any(GdkEventType::Map)?);
                }
            }
            X11EventKind::Configure {
                event_window,
                geometry,
                override_redirect,
                ..
            } => {
                if own(*event_window) && self.0.window_type.get() != GdkNativeWindowType::Child {
                    if self.follows_output_scale() && self.refresh_output_scale().await? {
                        // The scale observer queues a new logical-size request; this packet
                        // belongs to the old backing size and must not resize the owner again.
                        return Ok(events);
                    }
                    let area = self
                        .configure_area(*geometry, event.synthetic || *override_redirect)
                        .await?;
                    let payload = GdkEventPayload::Configure(area);
                    let kind = GdkEventType::Configure;
                    events.push(GdkEvent::native(
                        self,
                        kind,
                        payload,
                        None,
                        event.synthetic,
                    )?);
                }
            }
            X11EventKind::PropertyChanged {
                atom,
                time_ms,
                state,
                ..
            } => {
                let name = self.atom_name(*atom).await?;
                if matches!(
                    self.0.window_type.get(),
                    GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
                ) && matches!(name.as_str(), "_NET_WM_STATE" | "_NET_WM_DESKTOP")
                {
                    self.refresh_wm_state(context).await?;
                }
                if self.get_events().contains(GdkEventMask::PROPERTY_CHANGE) {
                    let payload = GdkEventPayload::Property {
                        atom: Some(self.gdk_atom(&name)?),
                        time: *time_ms,
                        state: match state {
                            crate::x11::X11PropertyState::NewValue => GDK_PROPERTY_NEW_VALUE,
                            crate::x11::X11PropertyState::Deleted => GDK_PROPERTY_DELETE,
                        },
                    };
                    let kind = GdkEventType::PropertyNotify;
                    events.push(GdkEvent::native(
                        self,
                        kind,
                        payload,
                        None,
                        event.synthetic,
                    )?);
                }
            }
            X11EventKind::SelectionCleared {
                time_ms, selection, ..
            } => {
                let display = self.native_desktop_display()?;
                if display.release_selection_owner(*selection, self.native_window().id()) {
                    let payload = self.selection_payload(*selection, None, None, *time_ms, None);
                    let kind = GdkEventType::SelectionClear;
                    events.push(self.selection_event(kind, payload.await?, event.synthetic)?);
                }
            }
            X11EventKind::SelectionRequested(request) => {
                let property = request.property.unwrap_or(request.target);
                let payload = self.selection_payload(
                    request.selection,
                    Some(request.target),
                    Some(property),
                    request.time_ms,
                    Some(request.requestor_window),
                );
                let kind = GdkEventType::SelectionRequest;
                events.push(self.selection_event(kind, payload.await?, event.synthetic)?);
            }
            X11EventKind::SelectionNotified(reply) => {
                let payload = self.selection_payload(
                    reply.selection,
                    Some(reply.target),
                    reply.property,
                    reply.time_ms,
                    None,
                );
                let kind = GdkEventType::SelectionNotify;
                events.push(self.selection_event(kind, payload.await?, event.synthetic)?);
            }
            X11EventKind::SelectionOwnerChanged(change) => {
                let name = self.atom_name(change.selection.id()).await?;
                let selection = self.gdk_atom(&name)?;
                events.push(GdkEvent::native_owner_change(
                    self,
                    *change,
                    selection,
                    event.synthetic,
                )?);
            }
            X11EventKind::CloseRequested { .. } => events.push(any(GdkEventType::Delete)?),
            X11EventKind::TakeFocusRequested { time_ms, .. } => {
                if self.get_accept_focus().await? {
                    let time = X11FocusTime::timestamp(*time_ms).map_err(GdkWindowError::Native)?;
                    self.set_input_focus(time).await?;
                }
            }
            X11EventKind::Opaque { event_type, bytes } if *event_type == X11_VISIBILITY_NOTIFY => {
                let window = u32::from_le_bytes(
                    bytes[X11_VISIBILITY_WINDOW_OFFSET..X11_VISIBILITY_WINDOW_OFFSET + 4]
                        .try_into()
                        .expect("four-byte window field"),
                );
                if own(window) {
                    let state = u32::from(bytes[X11_VISIBILITY_STATE_OFFSET]);
                    let payload = GdkEventPayload::Visibility { state };
                    let kind = GdkEventType::VisibilityNotify;
                    events.push(GdkEvent::native(
                        self,
                        kind,
                        payload,
                        None,
                        event.synthetic,
                    )?);
                }
            }
            _ => {}
        }
        Ok(events)
    }

    fn native_desktop_display(
        &self,
    ) -> Result<crate::gdk_desktop::GdkNativeDisplay, GdkWindowError> {
        self.0
            .display
            .native_desktop()
            .ok_or(GdkWindowError::UnboundNativeDisplay)
    }

    async fn atom_name(&self, atom: u32) -> Result<String, GdkWindowError> {
        match self.execute(X11Operation::AtomNameId(atom)).await? {
            X11OperationResult::AtomName(name) => {
                String::from_utf8(name.as_bytes().to_vec()).map_err(|_| GdkWindowError::WrongReply)
            }
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    fn gdk_atom(&self, name: &str) -> Result<crate::gdk_values::GdkAtom, GdkWindowError> {
        self.native_desktop_display()?
            .intern_device_atom(name)
            .ok_or(GdkWindowError::WrongReply)
    }

    async fn selection_payload(
        &self,
        selection: u32,
        target: Option<u32>,
        property: Option<u32>,
        time: u32,
        requestor: Option<u32>,
    ) -> Result<crate::gdk_event::GdkEventPayload, GdkWindowError> {
        let mut atoms = Vec::new();
        for atom in [Some(selection), target, property] {
            atoms.push(match atom {
                Some(atom) => Some(self.gdk_atom(&self.atom_name(atom).await?)?),
                None => None,
            });
        }
        let requestor = requestor
            .map(|id| crate::gdk_device::GdkDeviceWindow::new(&self.get_display(), u64::from(id)))
            .transpose()
            .map_err(GdkWindowError::Device)?;
        let property = atoms.pop().flatten();
        let target = atoms.pop().flatten();
        Ok(crate::gdk_event::GdkEventPayload::Selection {
            selection: atoms.pop().flatten(),
            target,
            property,
            time,
            requestor,
        })
    }

    fn selection_event(
        &self,
        kind: GdkEventType,
        payload: crate::gdk_event::GdkEventPayload,
        synthetic: bool,
    ) -> Result<crate::gdk_event::GdkEvent, GdkWindowError> {
        crate::gdk_event::GdkEvent::native(self, kind, payload, None, synthetic)
    }

    // Core key, button, scroll and motion translation (gdkdevicemanager-core-x11.c).
    fn translate_input(
        &self,
        event: &X11Event,
        input: &crate::x11::X11InputEvent,
        context: &GdkNativeTranslation<'_>,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, GdkWindowError> {
        use crate::gdk_event::{
            GdkEvent, GdkEventPayload, GdkEventPoint, GdkPointerEvent, GdkScrollDirection,
        };
        use crate::x11::X11InputKind as K;
        let pointer = || -> Result<GdkPointerEvent, GdkWindowError> {
            let local = self.get_scale_factor();
            let root = self
                .0
                .display
                .native_screen(input.root)
                .map_or(local, |screen| screen.get_root_scale_factor());
            Ok(GdkPointerEvent {
                time: input.time_ms,
                position: GdkEventPoint {
                    x: local.physical_to_logical(i64::from(input.x)),
                    y: local.physical_to_logical(i64::from(input.y)),
                },
                root: GdkEventPoint {
                    x: root.physical_to_logical(i64::from(input.root_x)),
                    y: root.physical_to_logical(i64::from(input.root_y)),
                },
                state: u32::from(input.state),
                axes: None,
                device: Some(self.core_pointer()?.clone()),
            })
        };
        let device = self.core_pointer()?.clone();
        let (kind, payload, device) = match input.kind {
            K::Motion => return self.translate_motion_event(event),
            K::KeyPress | K::KeyRelease => {
                if input.kind == K::KeyRelease && context.release_repeats {
                    return Ok(None);
                }
                let kind = if input.kind == K::KeyPress {
                    GdkEventType::KeyPress
                } else {
                    GdkEventType::KeyRelease
                };
                let keyboard = self.0.display.0.core_keyboard.clone();
                (kind, key_payload(context.keymap.as_ref(), input), keyboard)
            }
            K::ButtonPress => match input.detail {
                X11_SCROLL_UP_BUTTON..=X11_SCROLL_RIGHT_BUTTON => {
                    let direction = match input.detail {
                        X11_SCROLL_UP_BUTTON => GdkScrollDirection::Up,
                        X11_SCROLL_DOWN_BUTTON => GdkScrollDirection::Down,
                        X11_SCROLL_LEFT_BUTTON => GdkScrollDirection::Left,
                        _ => GdkScrollDirection::Right,
                    };
                    let payload = GdkEventPayload::Scroll {
                        pointer: pointer()?,
                        direction,
                        delta: GdkEventPoint::default(),
                        is_stop: false,
                    };
                    (GdkEventType::Scroll, payload, Some(device))
                }
                button => {
                    let payload = GdkEventPayload::Button {
                        pointer: pointer()?,
                        button: u32::from(button),
                    };
                    (GdkEventType::ButtonPress, payload, Some(device))
                }
            },
            K::ButtonRelease => match input.detail {
                X11_SCROLL_UP_BUTTON..=X11_SCROLL_RIGHT_BUTTON => return Ok(None),
                button => {
                    let payload = GdkEventPayload::Button {
                        pointer: pointer()?,
                        button: u32::from(button),
                    };
                    (GdkEventType::ButtonRelease, payload, Some(device))
                }
            },
        };
        let mut translated =
            GdkEvent::native(self, kind, payload, device.clone(), event.synthetic)?;
        if let Some(device) = &device {
            translated
                .set_source_device(device)
                .map_err(GdkWindowError::Event)?;
        }
        if matches!(input.kind, K::KeyPress | K::KeyRelease) {
            translated.set_scancode(u16::from(input.detail));
        }
        Ok(Some(translated))
    }

    // handle_focus_change: without a window manager, a crossing with the focus flag moves
    // pointer focus of a toplevel that does not hold the focus window.
    fn crossing_focus(
        &self,
        entered: bool,
        focus: bool,
        events: &mut Vec<crate::gdk_event::GdkEvent>,
    ) -> Result<(), GdkWindowError> {
        if !self.is_toplevel_type() {
            return Ok(());
        }
        let state = &self.0.toplevel_focus;
        state.has_pointer.set(entered);
        if !focus || state.has_focus_window.get() {
            return Ok(());
        }
        let had = state.has();
        state.has_pointer_focus.set(entered);
        if state.has() != had {
            let keyboard = self.0.display.0.core_keyboard.clone();
            events.push(crate::gdk_event::GdkEvent::native_focus(
                self, keyboard, entered,
            )?);
        }
        Ok(())
    }

    // _gdk_device_manager_core_handle_focus: grab modes move only the real focus, and pointer
    // focus is tracked only without an EWMH window manager.
    fn handle_focus(
        &self,
        focus_in: bool,
        detail: u8,
        mode: u8,
        context: &GdkNativeTranslation<'_>,
        events: &mut Vec<crate::gdk_event::GdkEvent>,
    ) -> Result<(), GdkWindowError> {
        if !self.is_toplevel_type() {
            return Ok(());
        }
        let state = &self.0.toplevel_focus;
        let had = state.has();
        let grab = grab_notify_mode(mode);
        match detail {
            X11_NOTIFY_ANCESTOR
            | X11_NOTIFY_VIRTUAL
            | X11_NOTIFY_NONLINEAR
            | X11_NOTIFY_NONLINEAR_VIRTUAL => {
                if matches!(detail, X11_NOTIFY_ANCESTOR | X11_NOTIFY_VIRTUAL)
                    && state.has_pointer.get()
                    && !context.window_manager
                    && !grab
                {
                    state.has_pointer_focus.set(!focus_in);
                }
                if !grab {
                    state.has_focus_window.set(focus_in);
                }
                if mode != X11_NOTIFY_WHILE_GRABBED {
                    state.has_focus.set(focus_in);
                }
            }
            X11_NOTIFY_POINTER if !context.window_manager && !grab => {
                state.has_pointer_focus.set(focus_in);
            }
            _ => {}
        }
        if state.has() != had {
            let keyboard = self.0.display.0.core_keyboard.clone();
            events.push(crate::gdk_event::GdkEvent::native_focus(
                self,
                keyboard,
                state.has(),
            )?);
        }
        Ok(())
    }

    pub(crate) fn has_toplevel_focus_window(&self) -> bool {
        self.0.toplevel_focus.has_focus_window.get()
    }

    pub(crate) fn mapped_focus_state(&self) -> (bool, bool) {
        (
            self.is_logically_mapped(),
            self.0.toplevel_focus.has_focus_window.get()
                || (self.0.state_flags.get() & GDK_WINDOW_STATE_FOCUSED != 0),
        )
    }

    fn is_toplevel_type(&self) -> bool {
        matches!(
            self.0.window_type.get(),
            GdkNativeWindowType::Toplevel | GdkNativeWindowType::Temporary
        )
    }

    // Unmap of the window itself: iconified when mapped and the WM lacks _NET_WM_STATE_HIDDEN,
    // and grabs on the window end.
    async fn unmapped(&self, context: &GdkNativeTranslation<'_>) -> Result<(), GdkWindowError> {
        if self.0.state_flags.get() & GDK_WINDOW_STATE_WITHDRAWN == 0
            && !self
                .window_manager_supports(b"_NET_WM_STATE_HIDDEN")
                .await?
        {
            context
                .queues
                .synthesize_window_state(self, 0, GDK_WINDOW_STATE_ICONIFIED)?;
        }
        self.get_display()
            .end_window_grabs_on_hide(&self.downgrade());
        Ok(())
    }

    // gdk_x11_screen_supports_net_wm_hint: a _NET_SUPPORTING_WM_CHECK window that names itself
    // and the hint atom in the root _NET_SUPPORTED list.
    pub(crate) async fn window_manager_supports(
        &self,
        hint: &[u8],
    ) -> Result<bool, GdkWindowError> {
        if !self.window_manager_running().await? {
            return Ok(false);
        }
        let Some(atom) = self.atom(hint, true).await? else {
            return Ok(false);
        };
        let property = self.read_property(None, b"_NET_SUPPORTED").await?;
        let supported = property_bytes(property, 32, Some(WINDOW_ATOM_ATOM))?;
        Ok(supported.is_some_and(|bytes| property_words(&bytes).contains(&atom.id())))
    }

    pub(crate) async fn window_manager_running(&self) -> Result<bool, GdkWindowError> {
        let name = b"_NET_SUPPORTING_WM_CHECK";
        let Some(check) = self.root_word(name, WINDOW_NATIVE_WINDOW_ATOM).await? else {
            return Ok(false);
        };
        let operation = X11DesktopOperation::PeerWindow { id: check };
        let peer = match self.execute(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::PeerWindow(peer)) => peer,
            _ => return Err(GdkWindowError::WrongReply),
        };
        // A stale check window id (destroyed WM) reads as no window manager, as GDK's trap.
        let Ok(property) = self.read_property(Some(peer), name).await else {
            return Ok(false);
        };
        let own = property_bytes(property, 32, Some(WINDOW_NATIVE_WINDOW_ATOM))?;
        Ok(own.is_some_and(|bytes| property_words(&bytes).first() == Some(&check)))
    }

    // GDK's do_net_wm_state_changes: above/below stay client flags; sticky starts with the state or
    // the all-desktops desktop and lasts with both; no WM FOCUSED support means focused.
    async fn refresh_wm_state(
        &self,
        context: &GdkNativeTranslation<'_>,
    ) -> Result<(), GdkWindowError> {
        if self.0.window_type.get() != GdkNativeWindowType::Toplevel {
            return Ok(());
        }
        let atoms = self
            .words(b"_NET_WM_STATE", WINDOW_ATOM_ATOM)
            .await
            .ok()
            .flatten()
            .unwrap_or_default();
        let mut present = [false; 6];
        for (slot, name) in present.iter_mut().zip([
            X11WmStateHint::Sticky.atom_name(),
            X11WmStateHint::MaximizedVertical.atom_name(),
            X11WmStateHint::MaximizedHorizontal.atom_name(),
            X11WmStateHint::Fullscreen.atom_name(),
            WINDOW_HIDDEN_STATE_ATOM,
            b"_NET_WM_STATE_FOCUSED",
        ]) {
            *slot = self
                .atom(name, true)
                .await?
                .is_some_and(|atom| atoms.contains(&atom.id()));
        }
        let [sticky, vertical, horizontal, fullscreen, hidden, focused] = present;
        let focused = focused
            || !self
                .window_manager_supports(b"_NET_WM_STATE_FOCUSED")
                .await?;
        let all_desktops = self
            .words(b"_NET_WM_DESKTOP", WINDOW_CARDINAL_ATOM)
            .await
            .ok()
            .flatten()
            .and_then(|words| words.first().copied())
            == Some(WINDOW_ALL_DESKTOPS);
        let was_sticky = self.0.state_flags.get() & GDK_WINDOW_STATE_STICKY != 0;
        let sticky = if was_sticky {
            sticky && all_desktops
        } else {
            sticky || all_desktops
        };
        let (mut set, mut unset) = (0, 0);
        for (on, flag) in [
            (sticky, GDK_WINDOW_STATE_STICKY),
            (fullscreen, GDK_WINDOW_STATE_FULLSCREEN),
            (vertical && horizontal, GDK_WINDOW_STATE_MAXIMIZED),
            (focused, GDK_WINDOW_STATE_FOCUSED),
            (hidden, GDK_WINDOW_STATE_ICONIFIED),
        ] {
            if on {
                set |= flag;
            } else {
                unset |= flag;
            }
        }
        context.queues.synthesize_window_state(self, unset, set)
    }

    // GDK configure: a real toplevel configure reports the root position (XTranslateCoordinates);
    // synthetic or override-redirect ones keep the event position. Sizes round up to logical.
    async fn configure_area(
        &self,
        geometry: X11WindowGeometry,
        event_position: bool,
    ) -> Result<crate::geometry::GdkRectangle, GdkWindowError> {
        let scale = self.get_scale_factor();
        let logical = |value: i64| scale.physical_to_logical(value);
        let root_scale = self.get_root_scale_factor();
        let (x, y) = if event_position {
            (
                root_scale.physical_to_logical(i64::from(geometry.x)),
                root_scale.physical_to_logical(i64::from(geometry.y)),
            )
        } else {
            let origin = self.get_origin().await?;
            (origin.x, origin.y)
        };
        let extent = |value: u16| logical(i64::from(value)).ceil() as i32;
        Ok(crate::geometry::GdkRectangle {
            x: x.trunc() as i32,
            y: y.trunc() as i32,
            width: extent(geometry.width),
            height: extent(geometry.height),
        })
    }
}

// translate_key_event: keyval from the keymap for the state's group, consumed modifiers
// removed and virtual modifiers added, modifier-key flag and the keyboard string.
fn key_payload(
    keymap: Option<&crate::gdk_keymap::GdkKeymap>,
    input: &crate::x11::X11InputEvent,
) -> crate::gdk_event::GdkEventPayload {
    let mut state = u32::from(input.state);
    let keycode = u32::from(input.detail);
    let mut keyval = GDK_KEY_VOID_SYMBOL;
    let mut group = 0;
    let mut is_modifier = false;
    if let Some(keymap) = keymap {
        group = keymap.group_for_state(state);
        let mut extra = state;
        if let Some(translation) = keymap.translate_keyboard_state(keycode, state, group) {
            keyval = translation.keyval;
            extra &= !translation.consumed_modifiers;
        }
        keymap.add_virtual_modifiers(&mut extra);
        state |= extra;
        is_modifier = keymap.key_is_modifier(keycode);
    }
    crate::gdk_event::GdkEventPayload::Key {
        time: input.time_ms,
        state,
        keyval,
        hardware_keycode: u16::from(input.detail),
        group,
        is_modifier,
        text: key_text(keyval, state),
    }
}

const XI_ALL_MASTER_DEVICES: u16 = 1;
// Events the XI2 device manager handles (get_handled_events); the core mask keeps the others.
const XI2_HANDLED_EVENTS: GdkEventMask = GdkEventMask::KEY_PRESS
    .union(GdkEventMask::KEY_RELEASE)
    .union(GdkEventMask::BUTTON_PRESS)
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::SCROLL)
    .union(GdkEventMask::SMOOTH_SCROLL)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::POINTER_MOTION)
    .union(GdkEventMask::POINTER_MOTION_HINT)
    .union(GdkEventMask::BUTTON1_MOTION)
    .union(GdkEventMask::BUTTON2_MOTION)
    .union(GdkEventMask::BUTTON3_MOTION)
    .union(GdkEventMask::BUTTON_MOTION)
    .union(GdkEventMask::FOCUS_CHANGE)
    .union(GdkEventMask::TOUCH);
// Core KeyPress..ButtonMotion (bits 0-13) and FocusChange (bit 21) carry the handled events.
const XI2_HANDLED_CORE_BITS: u32 = 0x3fff | (1 << 21);
const NATIVE_ROUTING_EVENTS: GdkEventMask = GdkEventMask::EXPOSURE
    .union(GdkEventMask::VISIBILITY_NOTIFY)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY);
const NATIVE_TOPLEVEL_EVENTS: GdkEventMask = GdkEventMask::TOUCH
    .union(GdkEventMask::TOUCHPAD_GESTURE)
    .union(GdkEventMask::POINTER_MOTION)
    .union(GdkEventMask::BUTTON_PRESS)
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::SCROLL);
const XI_KEY_PRESS: u16 = 2;
const XI_KEY_RELEASE: u16 = 3;
const XI_BUTTON_PRESS: u16 = 4;
const XI_BUTTON_RELEASE: u16 = 5;
const XI_MOTION: u16 = 6;
const XI_ENTER: u16 = 7;
const XI_LEAVE: u16 = 8;
const XI_FOCUS_IN: u16 = 9;
const XI_FOCUS_OUT: u16 = 10;
const XI_TOUCH_BEGIN: u16 = 18;
const XI_TOUCH_UPDATE: u16 = 19;
const XI_TOUCH_END: u16 = 20;
const XI_HEADER_DEVICE: usize = 10;
const XI_HEADER_TIME: usize = 12;
const XI_HEADER_DETAIL: usize = 16;
const XI_HEADER_ROOT: usize = 20;
const XI_HEADER_EVENT: usize = 24;
const XI_HEADER_CHILD: usize = 28;
const XI_CROSSING_MODE: usize = 18;
const XI_CROSSING_DETAIL: usize = 19;
const XI_ROOT_X: usize = 0;
const XI_ROOT_Y: usize = 4;
const XI_EVENT_X: usize = 8;
const XI_EVENT_Y: usize = 12;
const XI_DEVICE_BUTTONS_LEN: usize = 16;
const XI_DEVICE_VALUATORS_LEN: usize = 18;
const XI_DEVICE_SOURCE: usize = 20;
const XI_DEVICE_FLAGS: usize = 24;
const XI_DEVICE_EFFECTIVE_MODS: usize = 40;
const XI_DEVICE_EFFECTIVE_GROUP: usize = 47;
const XI_DEVICE_MASKS: usize = 48;
const XI_CROSSING_SAME_SCREEN: usize = 16;
const XI_CROSSING_FOCUS: usize = 17;
const XI_CROSSING_BUTTONS_LEN: usize = 18;
const XI_CROSSING_EFFECTIVE_MODS: usize = 32;
const XI_CROSSING_EFFECTIVE_GROUP: usize = 39;
const XI_CROSSING_BUTTONS: usize = 40;
const XI_POINTER_EMULATED: u32 = 1 << 16;
const XI_TOUCH_EMULATING_POINTER: u32 = 1 << 17;
const XI_FIXED16_DENOMINATOR: f64 = 65_536.0;
const XI_FIXED32_DENOMINATOR: f64 = 4_294_967_296.0;
const XI_VALUATOR_BYTES: usize = 8;
const XI_STATE_BUTTONS: usize = 3;
const XI_GROUP_SHIFT: u32 = 13;

fn xi_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_le_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn xi_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn xi_fixed16(bytes: &[u8], offset: usize) -> Option<f64> {
    Some(f64::from(xi_u32(bytes, offset)? as i32) / XI_FIXED16_DENOMINATOR)
}

fn xi_mask_bit(mask: &[u8], bit: usize) -> bool {
    mask.get(bit / 8)
        .is_some_and(|byte| byte & (1 << (bit % 8)) != 0)
}

// _gdk_x11_device_xi2_translate_state: effective modifiers, buttons 1-3 and the group.
fn xi_state(modifiers: u32, buttons: &[u8], group: u8) -> u32 {
    use crate::gdk_event::{GDK_BUTTON1_MASK, GDK_BUTTON2_MASK, GDK_BUTTON3_MASK};
    let mut state = modifiers;
    for (button, mask) in [GDK_BUTTON1_MASK, GDK_BUTTON2_MASK, GDK_BUTTON3_MASK]
        .into_iter()
        .enumerate()
        .take(XI_STATE_BUTTONS)
    {
        if xi_mask_bit(buttons, button + 1) {
            state |= mask;
        }
    }
    state | (u32::from(group) << XI_GROUP_SHIFT)
}

// _gdk_x11_device_xi2_translate_event_mask (XInput 2.2 multitouch included).
fn input_event_bits(events: GdkEventMask) -> u32 {
    let bit = |event: u16| 1_u32 << event;
    let mut bits = 0;
    let has = |mask: GdkEventMask| events.contains(mask);
    // Smooth scrolling arrives as motion carrying scroll valuators. GDK's client-side children
    // get it through their toplevel's motion; a native child window must select it itself.
    if has(GdkEventMask::POINTER_MOTION)
        || has(GdkEventMask::POINTER_MOTION_HINT)
        || has(GdkEventMask::SMOOTH_SCROLL)
    {
        bits |= bit(XI_MOTION);
    }
    if has(GdkEventMask::BUTTON_MOTION)
        || has(GdkEventMask::BUTTON1_MOTION)
        || has(GdkEventMask::BUTTON2_MOTION)
        || has(GdkEventMask::BUTTON3_MOTION)
    {
        bits |= bit(XI_BUTTON_PRESS) | bit(XI_BUTTON_RELEASE) | bit(XI_MOTION);
    }
    if has(GdkEventMask::SCROLL) {
        bits |= bit(XI_BUTTON_PRESS) | bit(XI_BUTTON_RELEASE);
    }
    for (mask, event) in [
        (GdkEventMask::BUTTON_PRESS, XI_BUTTON_PRESS),
        (GdkEventMask::BUTTON_RELEASE, XI_BUTTON_RELEASE),
        (GdkEventMask::KEY_PRESS, XI_KEY_PRESS),
        (GdkEventMask::KEY_RELEASE, XI_KEY_RELEASE),
        (GdkEventMask::ENTER_NOTIFY, XI_ENTER),
        (GdkEventMask::LEAVE_NOTIFY, XI_LEAVE),
    ] {
        if has(mask) {
            bits |= bit(event);
        }
    }
    if has(GdkEventMask::FOCUS_CHANGE) {
        bits |= bit(XI_FOCUS_IN) | bit(XI_FOCUS_OUT);
    }
    if has(GdkEventMask::TOUCH) {
        bits |= bit(XI_TOUCH_BEGIN) | bit(XI_TOUCH_UPDATE) | bit(XI_TOUCH_END);
    }
    bits
}

/// GDK's GdkPointerWindowInfo: the native window last reporting the pointer, position and state
/// there (native coordinates), and the offscreen window under the pointer (None: the native one).
struct GdkPointerWindowInfo {
    device: WeakGdkDevice,
    source: Option<WeakGdkDevice>,
    native: WeakGdkWindow,
    position: [f64; 2],
    root: [f64; 2],
    state: u32,
    under: Option<crate::gdk_offscreen::WeakGdkOffscreenWindow>,
    // False while a non-owner grab elsewhere leaves no window under the pointer (GDK's NULL).
    picked: bool,
}

// One window of a pointer crossing path: the native window or an offscreen window inside it.
#[derive(Clone)]
enum GdkCrossingNode {
    Native,
    Offscreen(crate::gdk_offscreen::GdkOffscreenWindow),
}

impl GdkCrossingNode {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Native, Self::Native) => true,
            (Self::Offscreen(left), Self::Offscreen(right)) => left.same_window(right),
            _ => false,
        }
    }

    fn offscreen(&self) -> Option<crate::gdk_offscreen::GdkOffscreenWindow> {
        match self {
            Self::Native => None,
            Self::Offscreen(window) => Some(window.clone()),
        }
    }
}

// The device, position (native window coordinates), state, time and mode of synthesized
// crossings.
struct GdkCrossingContext {
    device: GdkDevice,
    source: Option<GdkDevice>,
    point: [f64; 2],
    root: [f64; 2],
    state: u32,
    time: u32,
    mode: u32,
}

fn non_linear_detail(detail: u32) -> bool {
    [
        X11_NOTIFY_NONLINEAR,
        X11_NOTIFY_NONLINEAR_VIRTUAL,
        X11_NOTIFY_INFERIOR,
    ]
    .contains(&u8::try_from(detail).unwrap_or(u8::MAX))
}

impl GdkWindow {
    /// The path from this native window to the window under a point of it, outermost first, as
    /// _gdk_window_find_descendant_at walks ordinary and embedded offscreen children.
    fn pointer_path(&self, point: [f64; 2]) -> Vec<GdkCrossingNode> {
        let mut path = vec![GdkCrossingNode::Native];
        let owner = crate::gdk_offscreen::GdkEmbedder::Native(self.clone());
        if let Ok(found) = owner.find_descendant_path(point) {
            path.extend(
                found
                    .into_iter()
                    .map(|location| GdkCrossingNode::Offscreen(location.window)),
            );
        }
        path
    }

    // The current event ancestry of a previously entered offscreen window inside this window.
    fn entered_path(
        &self,
        under: Option<&crate::gdk_offscreen::GdkOffscreenWindow>,
    ) -> Vec<GdkCrossingNode> {
        let mut path = vec![GdkCrossingNode::Native];
        if let Some((native, chain)) = under.and_then(|window| window.event_ancestry()) {
            if Rc::ptr_eq(&native.0, &self.0) {
                path.extend(chain.into_iter().map(GdkCrossingNode::Offscreen));
            }
        }
        path
    }

    fn crossing_identity(&self, node: &GdkCrossingNode) -> Option<GdkDeviceWindow> {
        match node {
            GdkCrossingNode::Native => {
                GdkDeviceWindow::new(&self.get_display(), u64::from(self.native_window().id())).ok()
            }
            GdkCrossingNode::Offscreen(window) => window.get_device_window().ok(),
        }
    }

    /// GDK's send_crossing_event: a crossing of one path window with coordinates converted
    /// from the native point; subwindow names the path child toward the other end.
    fn crossing_event(
        &self,
        node: &GdkCrossingNode,
        kind: GdkEventType,
        detail: u8,
        subwindow: Option<&GdkCrossingNode>,
        context: &GdkCrossingContext,
    ) -> Option<crate::gdk_event::GdkEvent> {
        use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventPoint, GdkPointerEvent};
        let position = match node {
            GdkCrossingNode::Native => context.point,
            GdkCrossingNode::Offscreen(window) => window.point_from_native(context.point)?,
        };
        let payload = GdkEventPayload::Crossing {
            pointer: GdkPointerEvent {
                time: context.time,
                position: GdkEventPoint {
                    x: position[0],
                    y: position[1],
                },
                root: GdkEventPoint {
                    x: context.root[0],
                    y: context.root[1],
                },
                state: context.state,
                axes: None,
                device: Some(context.device.clone()),
            },
            subwindow: subwindow.and_then(|child| self.crossing_identity(child)),
            mode: context.mode,
            detail: u32::from(detail),
            focus: false,
        };
        let device = Some(context.device.clone());
        let mut event = match node {
            GdkCrossingNode::Native => GdkEvent::native(self, kind, payload, device, false).ok()?,
            GdkCrossingNode::Offscreen(_) => {
                let target = self
                    .state_event_window()
                    .ok()?
                    .for_window(self.crossing_identity(node)?)
                    .ok()?;
                let mut event = GdkEvent::new(kind);
                event.set_window(Some(target)).ok()?;
                event.set_payload(payload).ok()?;
                event.set_device(device).ok()?;
                event
            }
        };
        if let Some(source) = &context.source {
            event.set_source_device(source).ok()?;
        }
        Some(event)
    }

    /// GDK's _gdk_synthesize_crossing_events between two paths of this native window, leaving up
    /// to the common ancestor and entering down; an empty path is GDK's NULL window.
    fn path_crossings(
        &self,
        from: &[GdkCrossingNode],
        to: &[GdkCrossingNode],
        context: &GdkCrossingContext,
    ) -> Vec<crate::gdk_event::GdkEvent> {
        let same = match (from.last(), to.last()) {
            (Some(old), Some(new)) => old.same(new),
            (old, new) => old.is_none() && new.is_none(),
        };
        if same {
            return Vec::new();
        }
        let common = from
            .iter()
            .zip(to)
            .take_while(|(left, right)| left.same(right))
            .count();
        let old_is_common = common == from.len();
        let new_is_common = common == to.len();
        let non_linear = !old_is_common && !new_is_common;
        let virtual_detail = if non_linear {
            X11_NOTIFY_NONLINEAR_VIRTUAL
        } else {
            X11_NOTIFY_VIRTUAL
        };
        let (leave_detail, enter_detail) = match (non_linear, old_is_common) {
            (true, _) => (X11_NOTIFY_NONLINEAR, X11_NOTIFY_NONLINEAR),
            (false, true) => (X11_NOTIFY_INFERIOR, X11_NOTIFY_ANCESTOR),
            (false, false) => (X11_NOTIFY_ANCESTOR, X11_NOTIFY_INFERIOR),
        };
        let leave = GdkEventType::LeaveNotify;
        let enter = GdkEventType::EnterNotify;
        let mut events = Vec::new();
        if let Some(old) = from.last() {
            events.extend(self.crossing_event(old, leave, leave_detail, None, context));
        }
        if !old_is_common {
            for index in (common..from.len() - 1).rev() {
                let child = Some(&from[index + 1]);
                events.extend(self.crossing_event(
                    &from[index],
                    leave,
                    virtual_detail,
                    child,
                    context,
                ));
            }
        }
        if !new_is_common {
            for index in common..to.len() - 1 {
                let child = Some(&to[index + 1]);
                events.extend(self.crossing_event(
                    &to[index],
                    enter,
                    virtual_detail,
                    child,
                    context,
                ));
            }
        }
        if let Some(new) = to.last() {
            events.extend(self.crossing_event(new, enter, enter_detail, None, context));
        }
        events
    }

    // A native crossing stands for the native window itself; GDK's synthesis then crosses the
    // offscreen windows below it (leaves deepest first, enters outermost first).
    fn below_native_crossings(
        &self,
        path: &[GdkCrossingNode],
        kind: GdkEventType,
        non_linear: bool,
        context: &GdkCrossingContext,
    ) -> Vec<crate::gdk_event::GdkEvent> {
        let Some(last) = path.len().checked_sub(1).filter(|last| *last > 0) else {
            return Vec::new();
        };
        let (virtual_detail, detail) = if non_linear {
            (X11_NOTIFY_NONLINEAR_VIRTUAL, X11_NOTIFY_NONLINEAR)
        } else {
            (X11_NOTIFY_VIRTUAL, X11_NOTIFY_ANCESTOR)
        };
        let mut events: Vec<_> = (1..last)
            .filter_map(|index| {
                let child = Some(&path[index + 1]);
                self.crossing_event(&path[index], kind, virtual_detail, child, context)
            })
            .collect();
        events.extend(self.crossing_event(&path[last], kind, detail, None, context));
        if kind == GdkEventType::LeaveNotify {
            events.reverse();
        }
        events
    }

    // Replaces the device's pointer record; an unknown native window records the pointer leaving.
    fn record_pointer(&self, context: &GdkCrossingContext, under: Option<&GdkCrossingNode>) {
        let mut pointers = self.0.display.0.pointers.borrow_mut();
        pointers.retain(|info| {
            info.device
                .upgrade()
                .is_some_and(|device| !device.is_retired() && device != context.device)
        });
        pointers.push(GdkPointerWindowInfo {
            device: context.device.downgrade(),
            source: context.source.as_ref().map(GdkDevice::downgrade),
            native: under.map_or_else(|| WeakGdkWindow(Weak::new()), |_| self.downgrade()),
            position: context.point,
            root: context.root,
            state: context.state,
            under: under
                .and_then(GdkCrossingNode::offscreen)
                .map(|window| window.downgrade()),
            picked: true,
        });
    }

    // Keeps the pointer in this window with no window under it, as GDK's get_pointer_window
    // returns NULL outside the window of a non-owner grab.
    fn record_unpicked(&self, context: &GdkCrossingContext) {
        self.record_pointer(context, Some(&GdkCrossingNode::Native));
        let mut pointers = self.0.display.0.pointers.borrow_mut();
        if let Some(info) = pointers.last_mut() {
            info.picked = false;
        }
    }

    // The recorded path under the device's pointer; empty while nothing was picked.
    fn recorded_path(&self, device: &GdkDevice) -> Vec<GdkCrossingNode> {
        let picked = self
            .0
            .display
            .0
            .pointers
            .borrow()
            .iter()
            .find(|info| info.device.upgrade().as_ref() == Some(device))
            .is_none_or(|info| info.picked);
        if !picked {
            return Vec::new();
        }
        let (_, under) = self.recorded_under(device);
        self.entered_path(under.as_ref())
    }

    // The offscreen window recorded under the device's pointer when it is inside this window.
    fn recorded_under(
        &self,
        device: &GdkDevice,
    ) -> (bool, Option<crate::gdk_offscreen::GdkOffscreenWindow>) {
        let pointers = self.0.display.0.pointers.borrow();
        let Some(info) = pointers
            .iter()
            .find(|info| info.device.upgrade().as_ref() == Some(device))
        else {
            return (false, None);
        };
        let inside = info
            .native
            .upgrade()
            .is_some_and(|native| Rc::ptr_eq(&native.0, &self.0));
        let under = info
            .under
            .as_ref()
            .and_then(crate::gdk_offscreen::WeakGdkOffscreenWindow::upgrade);
        (inside, under.filter(|_| inside))
    }

    /// GDK's pointer bookkeeping and proxy crossing synthesis for a translated pointer event:
    /// crossings of offscreen windows below this one, to queue before and after the event.
    pub(crate) fn track_pointer_event(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> (
        Vec<crate::gdk_event::GdkEvent>,
        Vec<crate::gdk_event::GdkEvent>,
    ) {
        use crate::gdk_event::GdkEventPayload;
        let kind = event.get_event_type();
        let tracked = matches!(
            kind,
            GdkEventType::MotionNotify
                | GdkEventType::ButtonPress
                | GdkEventType::ButtonRelease
                | GdkEventType::Scroll
                | GdkEventType::EnterNotify
                | GdkEventType::LeaveNotify
        );
        let (Some(pointer), Some(device)) = (event.payload().pointer(), event.get_device()) else {
            return (Vec::new(), Vec::new());
        };
        if !tracked || self.is_destroyed() {
            return (Vec::new(), Vec::new());
        }
        let mut context = GdkCrossingContext {
            device: device.clone(),
            source: event.get_source_device(),
            point: [pointer.position.x, pointer.position.y],
            root: [pointer.root.x, pointer.root.y],
            state: pointer.state,
            time: pointer.time,
            mode: GdkCrossingMode::Normal as u32,
        };
        let (inside, under) = self.recorded_under(&device);
        match event.payload() {
            GdkEventPayload::Crossing {
                subwindow,
                mode,
                detail,
                ..
            } if kind == GdkEventType::EnterNotify => {
                context.mode = *mode;
                let path = if subwindow.is_none() {
                    self.pointer_path(context.point)
                } else {
                    vec![GdkCrossingNode::Native]
                };
                self.record_pointer(&context, path.last());
                let after =
                    self.below_native_crossings(&path, kind, non_linear_detail(*detail), &context);
                (Vec::new(), after)
            }
            GdkEventPayload::Crossing { mode, detail, .. } => {
                if !inside {
                    return (Vec::new(), Vec::new());
                }
                context.mode = *mode;
                let path = self.entered_path(under.as_ref());
                self.record_pointer(&context, None);
                let before =
                    self.below_native_crossings(&path, kind, non_linear_detail(*detail), &context);
                (before, Vec::new())
            }
            _ => {
                let from = self.entered_path(under.as_ref());
                let to = self.pointer_path(context.point);
                self.record_pointer(&context, to.last());
                (self.path_crossings(&from, &to, &context), Vec::new())
            }
        }
    }

    /// gdk_window_geometry_changed: one deferred re-pick per event toplevel, posted on the main
    /// context bound to the toplevel (GDK's idle); with no bound context it runs at once.
    pub fn geometry_changed(&self) {
        let Ok(toplevel) = self.logical_toplevel() else {
            return;
        };
        if toplevel.0.crossing_idle.get() {
            return;
        }
        let context = toplevel
            .0
            .device_policies
            .source_context
            .borrow()
            .as_ref()
            .and_then(crate::context::WeakMainContext::upgrade);
        let Some(context) = context else {
            toplevel.synthesize_geometry_crossings();
            return;
        };
        toplevel.0.crossing_idle.set(true);
        let weak = toplevel.downgrade();
        context.post(move || {
            if let Some(toplevel) = weak.upgrade() {
                toplevel.0.crossing_idle.set(false);
                if !toplevel.is_destroyed() {
                    toplevel.synthesize_geometry_crossings();
                }
            }
        });
    }

    /// GDK's do_synthesize_crossing_event: pointers in this toplevel pick again and queue normal
    /// crossings (time 0); a non-owner grab confines picking and crossings to the grab window.
    fn synthesize_geometry_crossings(&self) {
        let Some(display) = self.0.display.native_desktop() else {
            return;
        };
        let pointers: Vec<_> = self
            .0
            .display
            .0
            .pointers
            .borrow()
            .iter()
            .filter_map(|info| {
                let native = info
                    .native
                    .upgrade()
                    .filter(|native| !native.is_destroyed())?;
                let device = info
                    .device
                    .upgrade()
                    .filter(|device| !device.is_retired())?;
                let context = GdkCrossingContext {
                    device,
                    source: info.source.as_ref().and_then(WeakGdkDevice::upgrade),
                    point: info.position,
                    root: info.root,
                    state: info.state,
                    time: 0,
                    mode: GdkCrossingMode::Normal as u32,
                };
                Some((native, context))
            })
            .collect();
        for (native, context) in pointers {
            let same_toplevel = native
                .logical_toplevel()
                .is_ok_and(|top| Rc::ptr_eq(&top.0, &self.0));
            if !same_toplevel {
                continue;
            }
            let grab = native.non_owner_grab(&context.device);
            let from = native.recorded_path(&context.device);
            let mut to = native.pointer_path(context.point);
            if let Some(grab) = grab {
                if !native.path_within_grab(&to, grab) {
                    to.clear();
                }
            }
            let crossings = native.path_crossings(&from, &to, &context);
            if to.is_empty() {
                native.record_unpicked(&context);
            } else {
                native.record_pointer(&context, to.last());
            }
            for crossing in crossings {
                let delivered = grab.is_none_or(|grab| {
                    crossing
                        .get_window()
                        .is_some_and(|window| window.native_id() == grab)
                });
                if delivered {
                    display.queue_synthesized_event(crossing);
                }
            }
        }
    }

    // The window identity of the device's active grab when it does not report owner events.
    fn non_owner_grab(&self, device: &GdkDevice) -> Option<u64> {
        let grab = self.get_display().device_grab_snapshot(device).ok()?;
        if grab.released || grab.owner_events {
            return None;
        }
        grab.window
    }

    // True when the picked path ends in the grab window or one of its descendants.
    fn path_within_grab(&self, path: &[GdkCrossingNode], grab: u64) -> bool {
        if path.iter().any(|node| {
            self.crossing_identity(node)
                .is_some_and(|window| window.native_id() == grab)
        }) {
            return true;
        }
        let grab = u32::try_from(grab)
            .ok()
            .and_then(|id| self.0.display.lookup_native_window(id));
        !path.is_empty() && grab.is_some_and(|grab| self.logical_depth_from(&grab).is_some())
    }
}

// GDK resets the source's scroll valuators on toplevel entry; a master resets its slaves.
fn reset_scroll_sources(source: &GdkDevice) {
    if source.get_device_type() == GdkDeviceType::Master {
        for slave in source.list_slave_devices() {
            slave.reset_scroll_valuators();
        }
    } else {
        source.reset_scroll_valuators();
    }
}

/// The XI2 event window of a generic XInput device, crossing or focus event.
pub(crate) fn input_event_window(generic: &crate::x11::X11GenericEvent) -> Option<u32> {
    matches!(
        generic.event_type(),
        XI_KEY_PRESS..=XI_FOCUS_OUT | XI_TOUCH_BEGIN..=XI_TOUCH_END
    )
    .then(|| xi_u32(generic.header(), XI_HEADER_EVENT))
    .flatten()
}

impl GdkWindow {
    async fn select_input_device_events(
        &self,
        device: u16,
        events: GdkEventMask,
    ) -> Result<(), GdkWindowError> {
        let operation = X11DesktopOperation::PeerWindow {
            id: self.native_window().id(),
        };
        let window = match self.execute(X11Operation::Desktop(operation)).await? {
            X11OperationResult::Desktop(X11DesktopResult::PeerWindow(peer)) => peer,
            _ => return Err(GdkWindowError::WrongReply),
        };
        let mask = crate::x11::input::X11InputEventMask {
            device,
            events: input_event_bits(events),
        };
        let operation = X11NativeDesktopOperation::InputSelectEvents {
            window,
            masks: vec![mask],
        };
        match self
            .execute(X11Operation::Desktop(X11DesktopOperation::Native(
                operation,
            )))
            .await?
        {
            X11OperationResult::Desktop(X11DesktopResult::Native(
                X11NativeDesktopResult::InputEventsSelected(_),
            )) => Ok(()),
            _ => Err(GdkWindowError::WrongReply),
        }
    }

    /// gdk_x11_device_manager_xi2_translate_event for an admitted device or the client master
    /// pair: keys, buttons, wheel and smooth scroll, motion/touch axes, crossings and focus.
    pub(crate) async fn translate_input_device_event(
        &self,
        generic: &crate::x11::X11GenericEvent,
        context: &GdkNativeTranslation<'_>,
    ) -> Result<Vec<crate::gdk_event::GdkEvent>, GdkWindowError> {
        use crate::gdk_event::{
            GdkEvent, GdkEventPayload, GdkEventPoint, GdkPointerEvent, GdkScrollDirection,
        };
        if self.is_destroyed() {
            return Ok(Vec::new());
        }
        let header = generic.header();
        let body = generic.additional();
        let invalid = || GdkWindowError::InvalidEvent;
        let evtype = generic.event_type();
        let manager = self
            .event_device_manager()
            .ok_or(GdkWindowError::UnsupportedDevice)?;
        let lookup = |offset: usize, bytes: &[u8]| {
            xi_u16(bytes, offset).and_then(|id| manager.event_device_by_value(id))
        };
        let Some(device) = lookup(XI_HEADER_DEVICE, header) else {
            return Ok(Vec::new());
        };
        let time = xi_u32(header, XI_HEADER_TIME).ok_or_else(invalid)?;
        let detail = xi_u32(header, XI_HEADER_DETAIL).ok_or_else(invalid)?;
        let scale = self.get_scale_factor();
        let root = xi_u32(header, XI_HEADER_ROOT).ok_or_else(invalid)?;
        let root_scale = self
            .0
            .display
            .native_screen(root)
            .map_or(scale, |screen| screen.get_root_scale_factor());
        let point = |x: usize, y: usize, factor: ScaleFactor| -> Result<GdkEventPoint, _> {
            let x = xi_fixed16(body, x).ok_or_else(invalid)?;
            let y = xi_fixed16(body, y).ok_or_else(invalid)?;
            Ok(GdkEventPoint {
                x: x * f64::from(factor.denominator()) / f64::from(factor.numerator()),
                y: y * f64::from(factor.denominator()) / f64::from(factor.numerator()),
            })
        };
        let position = point(XI_EVENT_X, XI_EVENT_Y, scale)?;
        let root_position = point(XI_ROOT_X, XI_ROOT_Y, root_scale)?;
        let mut events = Vec::new();
        if matches!(evtype, XI_ENTER | XI_LEAVE | XI_FOCUS_IN | XI_FOCUS_OUT) {
            let source = lookup(XI_HEADER_DETAIL, header).unwrap_or_else(|| device.clone());
            let mode = *header.get(XI_CROSSING_MODE).ok_or_else(invalid)?;
            let notify = *header.get(XI_CROSSING_DETAIL).ok_or_else(invalid)?;
            if matches!(evtype, XI_FOCUS_IN | XI_FOCUS_OUT) {
                self.handle_focus(evtype == XI_FOCUS_IN, notify, mode, context, &mut events)?;
                return Ok(events);
            }
            if evtype == XI_ENTER
                && notify != X11_NOTIFY_INFERIOR
                && mode != X11_NOTIFY_PASSIVE_UNGRAB
                && self.0.window_type.get() == GdkNativeWindowType::Toplevel
            {
                reset_scroll_sources(&source);
            }
            let buttons_len =
                usize::from(xi_u16(body, XI_CROSSING_BUTTONS_LEN).ok_or_else(invalid)?);
            let buttons = body
                .get(XI_CROSSING_BUTTONS..XI_CROSSING_BUTTONS + buttons_len * 4)
                .ok_or_else(invalid)?;
            let state = xi_state(
                xi_u32(body, XI_CROSSING_EFFECTIVE_MODS).ok_or_else(invalid)?,
                buttons,
                *body.get(XI_CROSSING_EFFECTIVE_GROUP).ok_or_else(invalid)?,
            );
            let child = xi_u32(header, XI_HEADER_CHILD).ok_or_else(invalid)?;
            let subwindow = (child != 0)
                .then(|| {
                    crate::gdk_device::GdkDeviceWindow::new(&self.get_display(), u64::from(child))
                })
                .transpose()
                .map_err(GdkWindowError::Device)?;
            let crossing_mode = match mode {
                X11_NOTIFY_GRAB | X11_NOTIFY_PASSIVE_GRAB => X11_NOTIFY_GRAB,
                X11_NOTIFY_UNGRAB | X11_NOTIFY_PASSIVE_UNGRAB => X11_NOTIFY_UNGRAB,
                _ => 0,
            };
            // GDK tracks the window under each master from its real crossings; the core pair
            // records them as for core crossings.
            if device.get_device_type() == GdkDeviceType::Master {
                let same_screen = body
                    .get(XI_CROSSING_SAME_SCREEN)
                    .is_some_and(|value| *value != 0);
                let _ = device.observe_crossing(
                    evtype == XI_ENTER,
                    u64::from(self.native_window().id()),
                    u32::from(crossing_mode),
                    u32::from(notify),
                    same_screen,
                );
            }
            let payload = GdkEventPayload::Crossing {
                pointer: GdkPointerEvent {
                    time,
                    position,
                    root: root_position,
                    state,
                    axes: None,
                    device: Some(device.clone()),
                },
                subwindow,
                mode: u32::from(crossing_mode),
                detail: u32::from(notify),
                focus: body.get(XI_CROSSING_FOCUS).is_some_and(|focus| *focus != 0),
            };
            let kind = if evtype == XI_ENTER {
                GdkEventType::EnterNotify
            } else {
                GdkEventType::LeaveNotify
            };
            let mut event = GdkEvent::native(self, kind, payload, Some(device), false)?;
            event
                .set_source_device(&source)
                .map_err(GdkWindowError::Event)?;
            events.push(event);
            return Ok(events);
        }
        let source = lookup(XI_DEVICE_SOURCE, body).unwrap_or_else(|| device.clone());
        let flags = xi_u32(body, XI_DEVICE_FLAGS).ok_or_else(invalid)?;
        let buttons_len = usize::from(xi_u16(body, XI_DEVICE_BUTTONS_LEN).ok_or_else(invalid)?) * 4;
        let valuators_len =
            usize::from(xi_u16(body, XI_DEVICE_VALUATORS_LEN).ok_or_else(invalid)?) * 4;
        let buttons = body
            .get(XI_DEVICE_MASKS..XI_DEVICE_MASKS + buttons_len)
            .ok_or_else(invalid)?;
        let valuator_mask = body
            .get(XI_DEVICE_MASKS + buttons_len..XI_DEVICE_MASKS + buttons_len + valuators_len)
            .ok_or_else(invalid)?;
        let mut values = body[XI_DEVICE_MASKS + buttons_len + valuators_len..]
            .chunks_exact(XI_VALUATOR_BYTES)
            .map(|value| {
                let integral = xi_u32(value, 0).unwrap_or(0) as i32;
                let fraction = xi_u32(value, 4).unwrap_or(0);
                f64::from(integral) + f64::from(fraction) / XI_FIXED32_DENOMINATOR
            });
        let valuators: Vec<Option<f64>> = (0..valuators_len * 8)
            .map(|bit| {
                xi_mask_bit(valuator_mask, bit)
                    .then(|| values.next())
                    .flatten()
            })
            .collect();
        let mut state = xi_state(
            xi_u32(body, XI_DEVICE_EFFECTIVE_MODS).ok_or_else(invalid)?,
            buttons,
            *body.get(XI_DEVICE_EFFECTIVE_GROUP).ok_or_else(invalid)?,
        );
        let window_size = if matches!(evtype, XI_BUTTON_PRESS..=XI_MOTION | XI_TOUCH_BEGIN..=XI_TOUCH_END)
        {
            let geometry = self.get_geometry().await?;
            [geometry.width, geometry.height]
        } else {
            [0.0, 0.0]
        };
        let screen_size = self
            .0
            .display
            .native_screen(self.0.screen_root)
            .map_or([0.0, 0.0], |screen| {
                [screen.get_width(), screen.get_height()]
            });
        let axes = || -> Result<Vec<f64>, GdkWindowError> {
            Ok(device.translate_event_axes(
                &valuators,
                [position.x, position.y],
                window_size,
                screen_size,
            ))
        };
        let pointer = |state: u32, axes: Option<Vec<f64>>| GdkPointerEvent {
            time,
            position,
            root: root_position,
            state,
            axes,
            device: Some(device.clone()),
        };
        let button = u8::try_from(detail).unwrap_or(0);
        // Master and floating motion carrying scroll valuators is smooth scrolling, as in GDK;
        // the source's valuator cache supplies the deltas.
        let smooth = if evtype == XI_MOTION && device.get_device_type() != GdkDeviceType::Slave {
            source.scroll_valuators_changed(&valuators)
        } else {
            None
        };
        let (kind, payload) = match evtype {
            XI_KEY_PRESS | XI_KEY_RELEASE => {
                let group = *body.get(XI_DEVICE_EFFECTIVE_GROUP).ok_or_else(invalid)?;
                let input = crate::x11::X11InputEvent {
                    kind: crate::x11::X11InputKind::KeyPress,
                    detail: button,
                    time_ms: time,
                    root,
                    window: self.native_window().id(),
                    child: 0,
                    root_x: 0,
                    root_y: 0,
                    x: 0,
                    y: 0,
                    state: (state & u32::from(u16::MAX)) as u16,
                    same_screen: true,
                };
                let mut payload = key_payload(context.keymap.as_ref(), &input);
                if let GdkEventPayload::Key { group: slot, .. } = &mut payload {
                    *slot = group;
                }
                let kind = if evtype == XI_KEY_PRESS {
                    GdkEventType::KeyPress
                } else {
                    GdkEventType::KeyRelease
                };
                (kind, payload)
            }
            XI_BUTTON_PRESS | XI_BUTTON_RELEASE
                if (X11_SCROLL_UP_BUTTON..=X11_SCROLL_RIGHT_BUTTON).contains(&button) =>
            {
                if evtype == XI_BUTTON_RELEASE {
                    return Ok(events);
                }
                let direction = match button {
                    X11_SCROLL_UP_BUTTON => GdkScrollDirection::Up,
                    X11_SCROLL_DOWN_BUTTON => GdkScrollDirection::Down,
                    X11_SCROLL_LEFT_BUTTON => GdkScrollDirection::Left,
                    _ => GdkScrollDirection::Right,
                };
                let payload = GdkEventPayload::Scroll {
                    pointer: pointer(state, None),
                    direction,
                    delta: GdkEventPoint::default(),
                    is_stop: false,
                };
                (GdkEventType::Scroll, payload)
            }
            XI_BUTTON_PRESS | XI_BUTTON_RELEASE => {
                let kind = if evtype == XI_BUTTON_PRESS {
                    GdkEventType::ButtonPress
                } else {
                    GdkEventType::ButtonRelease
                };
                let payload = GdkEventPayload::Button {
                    pointer: pointer(state, Some(axes()?)),
                    button: detail,
                };
                (kind, payload)
            }
            XI_MOTION if smooth.is_some() => {
                let [x, y] = smooth.unwrap_or([0.0; 2]);
                let payload = GdkEventPayload::Scroll {
                    pointer: pointer(state, None),
                    direction: GdkScrollDirection::Smooth,
                    delta: GdkEventPoint { x, y },
                    is_stop: x == 0.0 && y == 0.0,
                };
                (GdkEventType::Scroll, payload)
            }
            XI_MOTION => {
                let payload = GdkEventPayload::Motion {
                    pointer: pointer(state, Some(axes()?)),
                    is_hint: false,
                };
                (GdkEventType::MotionNotify, payload)
            }
            XI_TOUCH_BEGIN | XI_TOUCH_UPDATE | XI_TOUCH_END => {
                if evtype != XI_TOUCH_END {
                    state |= crate::gdk_event::GDK_BUTTON1_MASK;
                }
                let kind = match evtype {
                    XI_TOUCH_BEGIN => GdkEventType::TouchBegin,
                    XI_TOUCH_UPDATE => GdkEventType::TouchUpdate,
                    _ => GdkEventType::TouchEnd,
                };
                let sequence =
                    self.0
                        .display
                        .touch_sequence(&device, detail, evtype == XI_TOUCH_END);
                let payload = GdkEventPayload::Touch {
                    pointer: pointer(state, Some(axes()?)),
                    sequence: Some(sequence),
                    emulating_pointer: flags & XI_TOUCH_EMULATING_POINTER != 0,
                };
                (kind, payload)
            }
            _ => return Ok(events),
        };
        let mut event = GdkEvent::native(self, kind, payload, Some(device), false)?;
        event
            .set_source_device(&source)
            .map_err(GdkWindowError::Event)?;
        // GDK's translate_event hands button and motion events the source's tablet tool.
        if matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress | GdkEventType::ButtonRelease | GdkEventType::MotionNotify
        ) {
            event.set_device_tool(source.get_tool());
        }
        if matches!(evtype, XI_KEY_PRESS | XI_KEY_RELEASE) {
            event.set_scancode(u16::from(button));
        }
        if flags & XI_POINTER_EMULATED != 0 && matches!(evtype, XI_BUTTON_PRESS..=XI_MOTION) {
            event.set_pointer_emulated(true);
        }
        events.push(event);
        Ok(events)
    }
}

/// Build 1-pixel scanline rectangles covering a rounded rectangle in physical pixels.
/// Corner radii are `[top_left, top_right, bottom_right, bottom_left]` in physical pixels.
pub(crate) fn rounded_rect_scanlines(width: u32, height: u32, radii: [f64; 4]) -> Vec<PixelRect> {
    if width == 0 || height == 0 {
        return Vec::new();
    }
    let w = f64::from(width);
    let h = f64::from(height);
    let r = normalized_corner_radii(w, h, radii);
    let [tl, tr, br, bl] = r;
    let mut rects: Vec<PixelRect> = Vec::new();
    let corner_inset = |dy_from_edge: f64, radius: f64| -> u32 {
        if radius <= 0.5 || dy_from_edge >= radius {
            return 0;
        }
        let dy = radius - dy_from_edge;
        let dx = (radius * radius - dy * dy).max(0.0).sqrt();
        (radius - dx).round().max(0.0) as u32
    };
    for y in 0..height {
        let cy = f64::from(y) + 0.5;
        let top_dy = cy;
        let bot_dy = h - cy;
        let left_inset = corner_inset(top_dy, tl).max(corner_inset(bot_dy, bl));
        let right_inset = corner_inset(top_dy, tr).max(corner_inset(bot_dy, br));
        let x0 = left_inset.min(width);
        let x1 = width.saturating_sub(right_inset);
        if x1 <= x0 {
            continue;
        }
        let run_w = x1 - x0;
        let x0_i = i64::from(x0);
        let y_i = i64::from(y);
        if let Some(last) = rects.last_mut() {
            if last.x() == x0_i
                && last.width() == run_w
                && last.y() + i64::from(last.height()) == y_i
            {
                if let Ok(merged) =
                    PixelRect::new(last.x(), last.y(), last.width(), last.height() + 1)
                {
                    *last = merged;
                    continue;
                }
            }
        }
        if let Ok(rect) = PixelRect::new(x0_i, y_i, run_w, 1) {
            rects.push(rect);
        }
    }
    rects
}

#[cfg(test)]
mod popup_clip_tests {
    use super::*;

    #[test]
    fn popup_shape_survives_partial_and_nested_child_updates() {
        let radii = [6.0, 5.0, 4.0, 3.0];
        let mut frame = vec![RgbaPixel::BLACK; 20 * 16];
        clip_rounded_pixels(&mut frame, 20, 0, 0, 20, 16, radii);
        for corner in [0, 19, 300, 319] {
            assert_eq!(frame[corner].alpha, 0);
        }
        assert_eq!(frame[170].alpha, 255);
        assert!(frame.iter().any(|p| p.alpha > 0 && p.alpha < 255));
        let mut child = vec![RgbaPixel::BLACK; 8 * 6];
        for _ in 0..2 {
            clip_rounded_pixels(&mut child, 8, 12, 10, 20, 16, radii);
        }
        for (row, expected) in frame.chunks_exact(20).skip(10).enumerate() {
            assert_eq!(&child[row * 8..row * 8 + 8], &expected[12..]);
        }
    }
}
