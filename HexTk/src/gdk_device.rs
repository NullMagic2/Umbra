//! Module: hex_toolkit::gdk_device
//! Purpose: Own device hierarchies, axis/key mappings, tablet tools and pad groups.
//! Created: 2026-10-24
//! Architecture: A supplied backend owns synchronous queries and mutations; native core devices
//! use a bound X11 worker for async queries, seat grabs and cursor upload, with XI2 adoption,
//! imports and warps. Grab outcomes are recorded in the Display grab ledger.
//! Provenance: GTK3.24.52 gdkdevice.c and GDK3 device/pad/tool API (GTK authors,
//! LGPL-2.0-or-later).

use crate::gdk_desktop::{
    GdkCursor, GdkDesktopError, GdkDisplay, GdkNativeDesktopError, GdkNativeDisplay,
    GdkNativeInputPointer, GdkNativeScreen, GdkScreen, WeakGdkNativeDisplay,
};
use crate::gdk_values::GdkAtom;
use crate::gdk_window::{GdkWindow, GdkWindowDisplay, GdkWindowError};
use crate::signal::{HandlerId, Signal};
use crate::x11::input::{X11InputDetails, X11InputDeviceId, X11InputDeviceUse};
use crate::x11::{X11PeerWindow, X11Request};
use crate::x11_worker::{X11Operation, X11OperationResult, X11WorkerError};
use std::cell::{Cell, Ref, RefCell};
use std::fmt;
use std::io::Write;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const AXIS_FLAG_BITS: u32 = 10;
// X11 core requests use major opcodes below 128; extensions are assigned the rest.
const X11_FIRST_EXTENSION_OPCODE: u8 = 128;
const GDK_SEAT_CURRENT_TIME: u32 = 0;
const WINDOW_AT_POSITION_ATTEMPTS: usize = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDeviceError {
    Desktop(GdkDesktopError),
    Atom(crate::gdk_values::GdkValueError),
    InvalidName,
    InvalidAxes,
    InvalidIndex,
    InvalidHierarchy,
    ForeignDevice,
    Retired,
    StaleObservation,
    Unsupported,
    KeyboardDevice,
    SlaveNotGrabbed,
    InvalidBackendObservation,
    InvalidPad,
    ConstructOnly,
    WrongPropertyValue,
    /// The XI2 device is the client pointer pair; adopt_native_core_pair must admit it.
    CoreAdoptionRequired,
}

impl fmt::Display for GdkDeviceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GDK device: {self:?}")
    }
}

impl std::error::Error for GdkDeviceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Desktop(error) => Some(error),
            Self::Atom(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GdkDesktopError> for GdkDeviceError {
    fn from(error: GdkDesktopError) -> Self {
        Self::Desktop(error)
    }
}

impl From<GdkDeviceQueryError> for GdkDeviceError {
    fn from(error: GdkDeviceQueryError) -> Self {
        match error {
            GdkDeviceQueryError::Device(error) => error,
            GdkDeviceQueryError::Unbound | GdkDeviceQueryError::UnsupportedDevice => {
                Self::Unsupported
            }
            GdkDeviceQueryError::Stale => Self::StaleObservation,
            _ => Self::InvalidBackendObservation,
        }
    }
}

fn native_device_error(error: GdkNativeDesktopError) -> GdkDeviceError {
    match error {
        GdkNativeDesktopError::Device(error) => error,
        GdkNativeDesktopError::Desktop(error) => error.into(),
        GdkNativeDesktopError::Stale => GdkDeviceError::StaleObservation,
        _ => GdkDeviceError::InvalidBackendObservation,
    }
}

// GDK window-mode translation: the device area keeps its resolution aspect inside the window and
// is centered on the other axis; a degenerate device range falls back to the logical screen size.
fn window_axis_coordinate(
    axes: &[GdkDeviceAxis],
    index: usize,
    value: f64,
    window: [f64; 2],
    screen: [f64; 2],
) -> Option<f64> {
    let axis = &axes[index];
    if !matches!(axis.use_, GdkAxisUse::X | GdkAxisUse::Y) {
        return None;
    }
    let find = |use_| axes.iter().find(|candidate| candidate.use_ == use_);
    let (x_axis, y_axis) = (find(GdkAxisUse::X)?, find(GdkAxisUse::Y)?);
    let mut device_width = x_axis.maximum - x_axis.minimum;
    let mut device_height = y_axis.maximum - y_axis.minimum;
    let mut x_min = x_axis.minimum;
    let mut y_min = y_axis.minimum;
    if device_width <= 0.0 {
        device_width = screen[0];
        x_min = 0.0;
    }
    if device_height <= 0.0 {
        device_height = screen[1];
        y_min = 0.0;
    }
    let (mut x_resolution, mut y_resolution) = (x_axis.resolution, y_axis.resolution);
    if x_resolution == 0.0 || y_resolution == 0.0 {
        x_resolution = 1.0;
        y_resolution = 1.0;
    }
    let device_aspect = (device_height * y_resolution) / (device_width * x_resolution);
    let (x_scale, y_scale, x_offset, y_offset);
    if device_aspect * window[0] >= window[1] {
        x_scale = window[0] / device_width;
        y_scale = (x_scale * x_resolution) / y_resolution;
        x_offset = 0.0;
        y_offset = -(device_height * y_scale - window[1]) / 2.0;
    } else {
        y_scale = window[1] / device_height;
        x_scale = (y_scale * y_resolution) / x_resolution;
        y_offset = 0.0;
        x_offset = -(device_width * x_scale - window[0]) / 2.0;
    }
    Some(if axis.use_ == GdkAxisUse::X {
        x_offset + x_scale * (value - x_min)
    } else {
        y_offset + y_scale * (value - y_min)
    })
}

// GDK screen-mode translation: the axis range spans the physical screen, relative to the window
// origin in root coordinates; a degenerate range keeps unit scale.
fn screen_axis_coordinate(
    axis: &GdkDeviceAxis,
    value: f64,
    origin: [f64; 2],
    screen: [f64; 2],
) -> Option<f64> {
    let dimension = match axis.use_ {
        GdkAxisUse::X => 0,
        GdkAxisUse::Y => 1,
        _ => return None,
    };
    let width = axis.maximum - axis.minimum;
    let scale = if width > 0.0 {
        screen[dimension] / width
    } else {
        1.0
    };
    Some(-origin[dimension] + scale * (value - axis.minimum))
}

// Blocks the caller on the bound worker; an unrunnable job is an invalid observation.
fn wait_device<T, E: Into<GdkDeviceError>>(
    display: &GdkNativeDisplay,
    future: impl std::future::Future<Output = Result<T, E>>,
) -> Result<T, GdkDeviceError> {
    display
        .worker()
        .wait_native(future)
        .map_err(|_| GdkDeviceError::InvalidBackendObservation)?
        .map_err(Into::into)
}

// The live toolkit window behind a display-qualified identity on its native display.
fn native_window_target(
    display: &GdkNativeDisplay,
    window: &GdkDeviceWindow,
) -> Result<GdkWindow, GdkDeviceError> {
    let native_id = u32::try_from(window.native_id()).map_err(|_| GdkDeviceError::ForeignDevice)?;
    display
        .native_window_registry()
        .and_then(|registry| registry.lookup_native_window(native_id))
        .ok_or(GdkDeviceError::ForeignDevice)
}

/// Failure of an asynchronous device query.
#[derive(Debug)]
pub enum GdkDeviceQueryError {
    Device(GdkDeviceError),
    Native(GdkNativeDesktopError),
    Window(GdkWindowError),
    Unbound,
    UnsupportedDevice,
    UnknownWindow,
    InvalidObservation,
    Stale,
}

impl fmt::Display for GdkDeviceQueryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "device query: {self:?}")
    }
}

impl std::error::Error for GdkDeviceQueryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            Self::Native(error) => Some(error),
            Self::Window(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GdkDeviceError> for GdkDeviceQueryError {
    fn from(error: GdkDeviceError) -> Self {
        Self::Device(error)
    }
}

impl From<GdkNativeDesktopError> for GdkDeviceQueryError {
    fn from(error: GdkNativeDesktopError) -> Self {
        Self::Native(error)
    }
}

impl From<GdkWindowError> for GdkDeviceQueryError {
    fn from(error: GdkWindowError) -> Self {
        Self::Window(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDeviceType {
    Master,
    Slave,
    Floating,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkInputSource {
    Mouse,
    Pen,
    Eraser,
    Cursor,
    Keyboard,
    Touchscreen,
    Touchpad,
    Trackpoint,
    TabletPad,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkInputMode {
    #[default]
    Disabled,
    Screen,
    Window,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum GdkAxisUse {
    Ignore,
    X,
    Y,
    Pressure,
    XTilt,
    YTilt,
    Wheel,
    Distance,
    Rotation,
    Slider,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkAxisFlags(u32);

impl GdkAxisFlags {
    pub fn from_bits(bits: u32) -> Result<Self, GdkDeviceError> {
        if bits < (1 << AXIS_FLAG_BITS) {
            Ok(Self(bits))
        } else {
            Err(GdkDeviceError::InvalidAxes)
        }
    }

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn contains(self, use_: GdkAxisUse) -> bool {
        self.0 & (1 << use_ as u8) != 0
    }
}

/// Axis labels keep GDK_NONE as None, independent of Ignore. Label lookup finds the first match,
/// including None.
#[derive(Clone, Debug, PartialEq)]
pub struct GdkDeviceAxis {
    pub label: Option<GdkAtom>,
    pub use_: GdkAxisUse,
    pub minimum: f64,
    pub maximum: f64,
    pub resolution: f64,
}

impl GdkDeviceAxis {
    pub fn normalized_range(&self) -> [f64; 2] {
        match self.use_ {
            GdkAxisUse::X | GdkAxisUse::Y => [0.0, 0.0],
            GdkAxisUse::XTilt | GdkAxisUse::YTilt => [-1.0, 1.0],
            _ => [0.0, 1.0],
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkDeviceKey {
    pub keyval: u32,
    pub modifiers: u32,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkDeviceToolType {
    #[default]
    Unknown,
    Pen,
    Eraser,
    Brush,
    Pencil,
    Airbrush,
    Mouse,
    Lens,
}

/// Construct-only tool properties share one immutable object. Zero serial and
/// hardware ID remain unknown; IDs are supplied observations, not device probes.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkDeviceTool(Rc<GdkDeviceToolProperties>);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkDeviceToolProperties {
    pub serial: u64,
    pub hardware_id: u64,
    pub tool_type: GdkDeviceToolType,
    pub axes: GdkAxisFlags,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDeviceToolProperty {
    Axes,
    HardwareId,
    Serial,
    ToolType,
}

impl GdkDeviceToolProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Axes => "axes",
            Self::HardwareId => "hardware-id",
            Self::Serial => "serial",
            Self::ToolType => "tool-type",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDeviceToolPropertyValue {
    Axes(GdkAxisFlags),
    Id(u64),
    ToolType(GdkDeviceToolType),
}

impl GdkDeviceTool {
    pub fn new(properties: GdkDeviceToolProperties) -> Self {
        Self(Rc::new(properties))
    }

    pub fn get_serial(&self) -> u64 {
        self.0.serial
    }

    pub fn get_hardware_id(&self) -> u64 {
        self.0.hardware_id
    }

    pub fn get_tool_type(&self) -> GdkDeviceToolType {
        self.0.tool_type
    }

    pub fn property(&self, property: GdkDeviceToolProperty) -> GdkDeviceToolPropertyValue {
        match property {
            GdkDeviceToolProperty::Axes => GdkDeviceToolPropertyValue::Axes(self.0.axes),
            GdkDeviceToolProperty::HardwareId => GdkDeviceToolPropertyValue::Id(self.0.hardware_id),
            GdkDeviceToolProperty::Serial => GdkDeviceToolPropertyValue::Id(self.0.serial),
            GdkDeviceToolProperty::ToolType => {
                GdkDeviceToolPropertyValue::ToolType(self.0.tool_type)
            }
        }
    }

    pub fn set_property(
        &self,
        _property: GdkDeviceToolProperty,
        _value: GdkDeviceToolPropertyValue,
    ) -> Result<(), GdkDeviceError> {
        Err(GdkDeviceError::ConstructOnly)
    }

    pub fn properties(&self) -> GdkDeviceToolProperties {
        *self.0
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkPadFeature {
    Button,
    Ring,
    Strip,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkPadLayout {
    group_modes: Vec<u32>,
    buttons: Vec<Option<usize>>,
    rings: Vec<Option<usize>>,
    strips: Vec<Option<usize>>,
}

impl GdkPadLayout {
    pub fn new(
        group_modes: Vec<u32>,
        buttons: Vec<Option<usize>>,
        rings: Vec<Option<usize>>,
        strips: Vec<Option<usize>>,
    ) -> Result<Self, GdkDeviceError> {
        if group_modes.is_empty()
            || group_modes.contains(&0)
            || buttons
                .iter()
                .chain(&rings)
                .chain(&strips)
                .flatten()
                .any(|group| *group >= group_modes.len())
        {
            return Err(GdkDeviceError::InvalidPad);
        }
        Ok(Self {
            group_modes,
            buttons,
            rings,
            strips,
        })
    }

    fn features(&self, feature: GdkPadFeature) -> &[Option<usize>] {
        match feature {
            GdkPadFeature::Button => &self.buttons,
            GdkPadFeature::Ring => &self.rings,
            GdkPadFeature::Strip => &self.strips,
        }
    }
}

#[derive(Clone)]
pub struct GdkDevicePad {
    device: GdkDevice,
    layout: Rc<GdkPadLayout>,
}

impl GdkDevicePad {
    pub fn device(&self) -> GdkDevice {
        self.device.clone()
    }

    pub fn get_n_groups(&self) -> usize {
        self.layout.group_modes.len()
    }

    pub fn get_group_n_modes(&self, group: usize) -> Option<u32> {
        self.layout.group_modes.get(group).copied()
    }

    pub fn get_n_features(&self, feature: GdkPadFeature) -> usize {
        self.layout.features(feature).len()
    }

    pub fn get_feature_group(&self, feature: GdkPadFeature, index: usize) -> Option<usize> {
        self.layout.features(feature).get(index).copied().flatten()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkDeviceWindow {
    display: GdkDisplay,
    native_id: u64,
}

impl GdkDeviceWindow {
    pub fn new(display: &GdkDisplay, native_id: u64) -> Result<Self, GdkDeviceError> {
        display.ensure_open()?;
        if native_id == 0 {
            return Err(GdkDeviceError::InvalidBackendObservation);
        }
        Ok(Self {
            display: display.clone(),
            native_id,
        })
    }

    pub fn display(&self) -> &GdkDisplay {
        &self.display
    }

    pub fn native_id(&self) -> u64 {
        self.native_id
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct GdkDevicePosition {
    pub screen: GdkScreen,
    pub x: f64,
    pub y: f64,
}

pub(crate) struct GdkDeviceCrossingPosition {
    pub x: f64,
    pub y: f64,
    pub root_x: f64,
    pub root_y: f64,
}

/// Window coordinates use that window's logical scale; root coordinates stay in the units of the
/// answering source (native root pixels or the supplied backend's screen space).
#[derive(Clone, Debug)]
pub struct GdkDeviceWindowPointer {
    pub x: f64,
    pub y: f64,
    pub root_x: f64,
    pub root_y: f64,
    pub root: Option<X11PeerWindow>,
    pub child: Option<X11PeerWindow>,
    pub same_screen: bool,
    pub modifiers: u32,
    request_sequence: Option<u64>,
}

impl GdkDeviceWindowPointer {
    /// Sequence of the native pointer query, used to rearm motion hints.
    pub fn request_sequence(&self) -> Option<u64> {
        self.request_sequence
    }
}

/// One native pointer reply: a core QueryPointer or an XI2 XIQueryPointer.
enum NativePointer {
    Core(crate::x11::X11PointerObservation),
    Xi2(GdkNativeInputPointer),
}

impl NativePointer {
    fn child(&self) -> Option<X11PeerWindow> {
        match self {
            Self::Core(value) => value.child,
            Self::Xi2(report) => report.observation.child,
        }
    }

    // Physical window-relative position of the reply.
    fn window_position(&self) -> (f64, f64) {
        match self {
            Self::Core(value) => (f64::from(value.x), f64::from(value.y)),
            Self::Xi2(report) => (
                report.observation.window_x.to_f64(),
                report.observation.window_y.to_f64(),
            ),
        }
    }

    fn root_position(&self) -> Option<(X11PeerWindow, bool, f64, f64)> {
        match self {
            Self::Core(value) => Some((
                value.root,
                value.same_screen,
                f64::from(value.root_x),
                f64::from(value.root_y),
            )),
            Self::Xi2(report) => {
                let value = &report.observation;
                Some((
                    value.root,
                    value.same_screen,
                    value.root_x.to_f64(),
                    value.root_y.to_f64(),
                ))
            }
        }
    }
}

/// gdk_device_get_window_at_position: the window under the pointer and the pointer in it; an
/// offscreen window is named by its event identity (GdkDisplay::lookup_offscreen_window).
#[derive(Clone)]
pub struct GdkDeviceWindowAt<T> {
    pub window: GdkDeviceWindow,
    pub x: T,
    pub y: T,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GdkDeviceWindowPosition {
    pub window: GdkDeviceWindow,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GdkDeviceState {
    pub axes: Vec<f64>,
    pub modifiers: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct GdkDeviceTimeCoord {
    pub time: u32,
    pub axes: Vec<f64>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGrabOwnership {
    None,
    Window,
    Application,
}

#[derive(Clone)]
pub struct GdkDeviceGrabRequest {
    pub window: GdkDeviceWindow,
    pub ownership: GdkGrabOwnership,
    pub owner_events: bool,
    pub event_mask: u32,
    pub cursor: Option<GdkCursor>,
    pub time: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkGrabStatus {
    Success,
    AlreadyGrabbed,
    InvalidTime,
    NotViewable,
    Frozen,
    Failed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GdkDeviceGrabInfo {
    pub window: GdkDeviceWindow,
    pub owner_events: bool,
}

/// Supplied device implementation; observations must describe the device passed in.
pub trait GdkDeviceBackend {
    fn select_window_events(
        &self,
        _device: &GdkDevice,
        _window: &GdkWindow,
        _events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), GdkDeviceError> {
        Err(GdkDeviceError::Unsupported)
    }

    fn set_window_cursor(
        &self,
        _device: &GdkDevice,
        _window: &GdkWindow,
        _cursor: Option<&GdkCursor>,
    ) -> Result<(), GdkDeviceError> {
        Err(GdkDeviceError::Unsupported)
    }

    fn position(&self, device: &GdkDevice) -> Result<GdkDevicePosition, GdkDeviceError>;

    fn state(
        &self,
        device: &GdkDevice,
        window: &GdkDeviceWindow,
    ) -> Result<GdkDeviceState, GdkDeviceError>;

    // A motion hint requests neither axes nor modifiers. Backends may perform
    // just the state-query side effect; the default discards its state outputs.
    fn state_for_motion_hint(
        &self,
        device: &GdkDevice,
        window: &GdkDeviceWindow,
    ) -> Result<(), GdkDeviceError> {
        self.state(device, window).map(|_| ())
    }

    fn window_at_position(
        &self,
        device: &GdkDevice,
    ) -> Result<Option<GdkDeviceWindowPosition>, GdkDeviceError>;

    fn history(
        &self,
        device: &GdkDevice,
        window: &GdkDeviceWindow,
        start: u32,
        stop: u32,
    ) -> Result<Vec<GdkDeviceTimeCoord>, GdkDeviceError>;

    fn grab(
        &self,
        device: &GdkDevice,
        request: &GdkDeviceGrabRequest,
    ) -> Result<GdkGrabStatus, GdkDeviceError>;

    fn grab_info(&self, device: &GdkDevice) -> Result<Option<GdkDeviceGrabInfo>, GdkDeviceError>;

    fn ungrab(&self, device: &GdkDevice, time: u32) -> Result<(), GdkDeviceError>;

    fn warp(
        &self,
        device: &GdkDevice,
        screen: &GdkScreen,
        x: i32,
        y: i32,
    ) -> Result<(), GdkDeviceError>;
}

/// Pad input source and the optional pad-interface capability are distinct; a TabletPad can lack a
/// layout, and feature groups are not fabricated.
#[derive(Clone, Debug)]
pub struct GdkDeviceDescriptor {
    pub name: String,
    pub device_type: GdkDeviceType,
    pub source: GdkInputSource,
    pub mode: GdkInputMode,
    pub has_cursor: bool,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub num_touches: u32,
    pub axes: Vec<GdkDeviceAxis>,
    pub keys: Vec<GdkDeviceKey>,
    pub pad: Option<GdkPadLayout>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkDeviceProperty {
    AssociatedDevice,
    Axes,
    DeviceManager,
    Display,
    HasCursor,
    InputMode,
    InputSource,
    NAxes,
    Name,
    NumTouches,
    ProductId,
    Seat,
    Tool,
    Type,
    VendorId,
}

#[derive(Clone)]
pub enum GdkDeviceValue {
    Device(Option<GdkDevice>),
    Axes(GdkAxisFlags),
    Manager(Option<GdkDeviceManager>),
    Display(GdkDisplay),
    Boolean(bool),
    InputMode(GdkInputMode),
    InputSource(GdkInputSource),
    Count(usize),
    Text(Option<String>),
    Seat(Option<GdkSeat>),
    Tool(Option<GdkDeviceTool>),
    DeviceType(GdkDeviceType),
}

#[derive(Clone)]
pub struct GdkDeviceNotification {
    pub device: GdkDevice,
    pub property: GdkDeviceProperty,
}

#[derive(Clone)]
pub struct GdkDeviceToolChanged {
    pub device: GdkDevice,
    pub tool: Option<GdkDeviceTool>,
}

struct DeviceState {
    descriptor: GdkDeviceDescriptor,
    axis_flags: GdkAxisFlags,
    associated: Option<Weak<DeviceInner>>,
    seat_owner: Option<Weak<SeatInner>>,
    tool: Option<GdkDeviceTool>,
    last_event_window: Option<GdkDeviceWindow>,
    native: Option<Arc<X11InputDetails>>,
    // The display's core pair after it took the XI2 identity of the ClientPointer masters.
    adopted_core: bool,
    retired: bool,
    // gdk_x11_device_xi2_store_axes: axis values of the last translated XI2 event.
    last_axes: Vec<f64>,
    // Last value of each XI2 scroll valuator (number, value); absent means not yet valid.
    scroll_last: Vec<(u16, f64)>,
}

struct DeviceInner {
    display: GdkDisplay,
    manager: Weak<ManagerInner>,
    state: RefCell<DeviceState>,
    backend: Option<Rc<dyn GdkDeviceBackend>>,
    native_queries: RefCell<Option<WeakGdkNativeDisplay>>,
    changed: Signal<GdkDevice>,
    tool_changed: Signal<GdkDeviceToolChanged>,
    notify: Signal<GdkDeviceNotification>,
}

#[derive(Clone)]
pub struct GdkDevice(Rc<DeviceInner>);

#[derive(Clone)]
pub struct WeakGdkDevice(Weak<DeviceInner>);

impl WeakGdkDevice {
    pub(crate) fn is_alive(&self) -> bool {
        self.0.strong_count() != 0
    }

    pub(crate) fn matches(&self, device: &GdkDevice) -> bool {
        self.0.as_ptr() == Rc::as_ptr(&device.0)
    }

    pub fn upgrade(&self) -> Option<GdkDevice> {
        self.0.upgrade().map(GdkDevice)
    }
}

impl PartialEq for GdkDevice {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for GdkDevice {}

impl GdkDevice {
    pub fn downgrade(&self) -> WeakGdkDevice {
        WeakGdkDevice(Rc::downgrade(&self.0))
    }

    fn state(&self) -> Ref<'_, DeviceState> {
        self.0.state.borrow()
    }

    pub fn is_retired(&self) -> bool {
        self.state().retired
    }

    pub fn property(&self, property: GdkDeviceProperty) -> GdkDeviceValue {
        match property {
            GdkDeviceProperty::AssociatedDevice => {
                GdkDeviceValue::Device(self.get_associated_device())
            }
            GdkDeviceProperty::Axes => GdkDeviceValue::Axes(self.get_axes()),
            GdkDeviceProperty::DeviceManager => GdkDeviceValue::Manager(self.get_device_manager()),
            GdkDeviceProperty::Display => GdkDeviceValue::Display(self.get_display()),
            GdkDeviceProperty::HasCursor => GdkDeviceValue::Boolean(self.get_has_cursor()),
            GdkDeviceProperty::InputMode => GdkDeviceValue::InputMode(self.get_mode()),
            GdkDeviceProperty::InputSource => GdkDeviceValue::InputSource(self.get_source()),
            GdkDeviceProperty::NAxes => GdkDeviceValue::Count(self.get_n_axes()),
            GdkDeviceProperty::Name => GdkDeviceValue::Text(Some(self.get_name())),
            GdkDeviceProperty::NumTouches => GdkDeviceValue::Count(self.get_num_touches() as usize),
            GdkDeviceProperty::ProductId => GdkDeviceValue::Text(self.get_product_id()),
            GdkDeviceProperty::Seat => GdkDeviceValue::Seat(self.get_seat()),
            GdkDeviceProperty::Tool => GdkDeviceValue::Tool(self.get_tool()),
            GdkDeviceProperty::Type => GdkDeviceValue::DeviceType(self.get_device_type()),
            GdkDeviceProperty::VendorId => GdkDeviceValue::Text(self.get_vendor_id()),
        }
    }

    pub fn set_property(
        &self,
        property: GdkDeviceProperty,
        value: GdkDeviceValue,
    ) -> Result<bool, GdkDeviceError> {
        self.ensure_live()?;
        match (property, value) {
            (GdkDeviceProperty::InputMode, GdkDeviceValue::InputMode(mode)) => self.set_mode(mode),
            (GdkDeviceProperty::Seat, GdkDeviceValue::Seat(seat)) => {
                self.set_seat_inner(seat.as_ref(), true)
            }
            (GdkDeviceProperty::Seat | GdkDeviceProperty::InputMode, _) => {
                Err(GdkDeviceError::WrongPropertyValue)
            }
            _ => Err(GdkDeviceError::ConstructOnly),
        }
    }

    /// Consume terminal core window crossings in the caller native namespace; synthetic, virtual
    /// and grab crossings do not move the pointer window.
    pub fn observe_x11_event(&self, event: &crate::x11::X11Event) -> Result<bool, GdkDeviceError> {
        if event.synthetic {
            return Ok(false);
        }
        let left = match &event.kind {
            crate::x11::X11EventKind::Destroy { window, .. } => u64::from(*window),
            crate::x11::X11EventKind::Crossing(crossing) => {
                return self.observe_crossing(
                    crossing.entered,
                    u64::from(crossing.window),
                    u32::from(crossing.mode),
                    u32::from(crossing.detail),
                    crossing.same_screen,
                );
            }
            _ => return Ok(false),
        };
        self.forget_event_window(left)
    }

    // One terminal core or XI2 master crossing: only normal or ungrab crossings outside virtual
    // paths count.
    pub(crate) fn observe_crossing(
        &self,
        entered: bool,
        window: u64,
        mode: u32,
        detail: u32,
        same_screen: bool,
    ) -> Result<bool, GdkDeviceError> {
        use crate::gdk_event::{GdkCrossingMode as Mode, GdkNotifyType as Notify};
        if (mode != Mode::Normal as u32 && mode != Mode::Ungrab as u32)
            || detail == Notify::Virtual as u32
            || detail >= Notify::NonlinearVirtual as u32
        {
            return Ok(false);
        }
        if !entered {
            return self.forget_event_window(window);
        }
        self.ensure_core_pointer()?;
        let window = same_screen
            .then(|| GdkDeviceWindow::new(&self.0.display, window))
            .transpose()?;
        self.record_event_window(window)?;
        Ok(true)
    }

    fn forget_event_window(&self, left: u64) -> Result<bool, GdkDeviceError> {
        self.ensure_core_pointer()?;
        let recorded = self
            .get_last_event_window()?
            .is_some_and(|window| window.native_id() == left);
        if recorded {
            self.record_event_window(None)?;
        }
        Ok(recorded)
    }

    fn ensure_core_pointer(&self) -> Result<(), GdkDeviceError> {
        self.ensure_pointer()?;
        if self.core_pair_authority() {
            Ok(())
        } else {
            Err(GdkDeviceError::Unsupported)
        }
    }

    pub fn get_name(&self) -> String {
        self.state().descriptor.name.clone()
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    pub fn get_device_manager(&self) -> Option<GdkDeviceManager> {
        self.0.manager.upgrade().map(GdkDeviceManager)
    }

    pub fn get_device_type(&self) -> GdkDeviceType {
        self.state().descriptor.device_type
    }

    pub fn get_source(&self) -> GdkInputSource {
        self.state().descriptor.source
    }

    pub fn get_mode(&self) -> GdkInputMode {
        self.state().descriptor.mode
    }

    pub fn get_has_cursor(&self) -> bool {
        self.state().descriptor.has_cursor
    }

    pub fn get_vendor_id(&self) -> Option<String> {
        let state = self.state();
        (state.descriptor.device_type != GdkDeviceType::Master)
            .then(|| state.descriptor.vendor_id.clone())
            .flatten()
    }

    pub fn get_product_id(&self) -> Option<String> {
        let state = self.state();
        (state.descriptor.device_type != GdkDeviceType::Master)
            .then(|| state.descriptor.product_id.clone())
            .flatten()
    }

    pub fn get_num_touches(&self) -> u32 {
        self.state().descriptor.num_touches
    }

    pub fn get_seat(&self) -> Option<GdkSeat> {
        self.state()
            .seat_owner
            .as_ref()
            .and_then(Weak::upgrade)
            .map(GdkSeat)
    }

    pub fn get_seat_id(&self) -> Option<u64> {
        self.get_seat().map(|seat| seat.id())
    }

    pub fn get_tool(&self) -> Option<GdkDeviceTool> {
        self.state().tool.clone()
    }

    pub fn get_associated_device(&self) -> Option<GdkDevice> {
        self.state()
            .associated
            .as_ref()
            .and_then(Weak::upgrade)
            .map(GdkDevice)
    }

    pub fn list_slave_devices(&self) -> Vec<GdkDevice> {
        if self.get_device_type() != GdkDeviceType::Master {
            return Vec::new();
        }
        self.get_device_manager().map_or_else(Vec::new, |manager| {
            manager
                .list_devices(GdkDeviceType::Slave)
                .into_iter()
                .filter(|device| device.get_associated_device().as_ref() == Some(self))
                .collect()
        })
    }

    pub fn get_n_axes(&self) -> usize {
        let state = self.state();
        if state.descriptor.source == GdkInputSource::Keyboard {
            0
        } else {
            state.descriptor.axes.len()
        }
    }

    pub fn get_n_keys(&self) -> usize {
        self.state().descriptor.keys.len()
    }

    pub fn get_axes(&self) -> GdkAxisFlags {
        self.state().axis_flags
    }

    pub fn list_axes(&self) -> Result<Vec<Option<GdkAtom>>, GdkDeviceError> {
        self.ensure_pointer()?;
        Ok(self
            .state()
            .descriptor
            .axes
            .iter()
            .map(|axis| axis.label.clone())
            .collect())
    }

    pub fn get_axis_use(&self, index: usize) -> Result<GdkAxisUse, GdkDeviceError> {
        self.ensure_pointer()?;
        self.state()
            .descriptor
            .axes
            .get(index)
            .map(|axis| axis.use_)
            .ok_or(GdkDeviceError::InvalidIndex)
    }

    pub fn get_axis(
        &self,
        values: &[f64],
        use_: GdkAxisUse,
    ) -> Result<Option<f64>, GdkDeviceError> {
        self.axis_value(values, |axis| axis.use_ == use_)
    }

    pub fn get_axis_value(
        &self,
        values: &[f64],
        label: Option<&GdkAtom>,
    ) -> Result<Option<f64>, GdkDeviceError> {
        self.axis_value(values, |axis| axis.label.as_ref() == label)
    }

    fn axis_value(
        &self,
        values: &[f64],
        matches: impl Fn(&GdkDeviceAxis) -> bool,
    ) -> Result<Option<f64>, GdkDeviceError> {
        self.ensure_pointer()?;
        let state = self.state();
        if values.len() < state.descriptor.axes.len() {
            return Err(GdkDeviceError::InvalidAxes);
        }
        Ok(state
            .descriptor
            .axes
            .iter()
            .position(matches)
            .map(|index| values[index]))
    }

    pub fn set_axis_use(&self, index: usize, use_: GdkAxisUse) -> Result<(), GdkDeviceError> {
        self.ensure_pointer()?;
        let mut state = self.0.state.borrow_mut();
        let axis = state
            .descriptor
            .axes
            .get_mut(index)
            .ok_or(GdkDeviceError::InvalidIndex)?;
        axis.use_ = use_;
        Ok(())
    }

    pub fn get_key(&self, index: usize) -> Result<Option<GdkDeviceKey>, GdkDeviceError> {
        let key = self
            .state()
            .descriptor
            .keys
            .get(index)
            .copied()
            .ok_or(GdkDeviceError::InvalidIndex)?;
        Ok((key.keyval != 0 || key.modifiers != 0).then_some(key))
    }

    pub fn set_key(&self, index: usize, key: GdkDeviceKey) -> Result<(), GdkDeviceError> {
        self.ensure_live()?;
        let mut state = self.0.state.borrow_mut();
        *state
            .descriptor
            .keys
            .get_mut(index)
            .ok_or(GdkDeviceError::InvalidIndex)? = key;
        Ok(())
    }

    /// Returns false when a master device refuses Disabled.
    pub fn set_mode(&self, mode: GdkInputMode) -> Result<bool, GdkDeviceError> {
        self.ensure_live()?;
        let mut state = self.0.state.borrow_mut();
        if state.descriptor.mode == mode {
            return Ok(true);
        }
        if mode == GdkInputMode::Disabled && state.descriptor.device_type == GdkDeviceType::Master {
            return Ok(false);
        }
        state.descriptor.mode = mode;
        drop(state);
        self.notify_property(GdkDeviceProperty::InputMode);
        Ok(true)
    }

    pub fn set_seat(&self, seat: Option<&GdkSeat>) -> Result<(), GdkDeviceError> {
        self.set_seat_inner(seat, false).map(|_| ())
    }

    fn set_seat_inner(
        &self,
        seat: Option<&GdkSeat>,
        notify_equal: bool,
    ) -> Result<bool, GdkDeviceError> {
        self.ensure_live()?;
        if seat.is_some_and(|seat| seat.get_display() != self.get_display()) {
            return Err(GdkDesktopError::DisplayMismatch.into());
        }
        let changed = self.set_seat_owner(seat.map(|seat| &seat.0));
        if changed || notify_equal {
            self.notify_property(GdkDeviceProperty::Seat);
        }
        Ok(changed)
    }

    fn seat_owner_is(&self, seat: *const SeatInner) -> bool {
        self.state()
            .seat_owner
            .as_ref()
            .is_some_and(|owner| owner.as_ptr() == seat)
    }

    fn set_seat_owner(&self, owner: Option<&Rc<SeatInner>>) -> bool {
        let unchanged = match owner {
            Some(owner) => self.seat_owner_is(Rc::as_ptr(owner)),
            None => self.state().seat_owner.is_none(),
        };
        if !unchanged {
            self.0.state.borrow_mut().seat_owner = owner.map(Rc::downgrade);
        }
        !unchanged
    }

    pub fn update_tool(&self, tool: Option<GdkDeviceTool>) -> Result<(), GdkDeviceError> {
        self.ensure_live()?;
        let mut state = self.0.state.borrow_mut();
        if state.descriptor.device_type == GdkDeviceType::Master {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        let unchanged = match (&state.tool, &tool) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_object(b),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        state.tool = tool.clone();
        drop(state);
        self.notify_property(GdkDeviceProperty::Tool);
        self.0.tool_changed.emit(&GdkDeviceToolChanged {
            device: self.clone(),
            tool,
        });
        Ok(())
    }

    pub fn pad(&self) -> Option<GdkDevicePad> {
        self.state()
            .descriptor
            .pad
            .clone()
            .map(|layout| GdkDevicePad {
                device: self.clone(),
                layout: Rc::new(layout),
            })
    }

    pub fn get_last_event_window(&self) -> Result<Option<GdkDeviceWindow>, GdkDeviceError> {
        self.ensure_pointer()?;
        Ok(self.state().last_event_window.clone())
    }

    /// Publish a producer physical event window, qualified by this display. The caller owns
    /// provenance; never publish effective-pointer crossings.
    pub fn record_event_window(
        &self,
        window: Option<GdkDeviceWindow>,
    ) -> Result<(), GdkDeviceError> {
        self.ensure_pointer()?;
        if !self.core_pair_authority() && self.0.backend.is_none() {
            return Err(GdkDeviceError::Unsupported);
        }
        if let Some(window) = &window {
            self.validate_window(window)?;
        }
        self.0.state.borrow_mut().last_event_window = window;
        Ok(())
    }

    /// Native devices block on the bound worker; no MainContext loop runs meanwhile.
    pub fn get_position_double(&self) -> Result<GdkDevicePosition, GdkDeviceError> {
        self.ensure_pointer()?;
        if self.0.backend.is_some() {
            return self.backend_position();
        }
        let source = self
            .seat_native_source()?
            .ok_or(GdkDeviceError::Unsupported)?;
        let position = source
            .display
            .worker()
            .wait_native(self.query_position_double())
            .map_err(|_| GdkDeviceError::InvalidBackendObservation)??;
        Ok(position)
    }

    fn backend_position(&self) -> Result<GdkDevicePosition, GdkDeviceError> {
        let position = self.pointer_backend()?.position(self)?;
        if position.screen.display() != &self.0.display || !finite_pair(position.x, position.y) {
            return Err(GdkDeviceError::InvalidBackendObservation);
        }
        Ok(position)
    }

    pub fn get_position(&self) -> Result<(GdkScreen, i32, i32), GdkDeviceError> {
        let position = self.get_position_double()?;
        Ok((
            position.screen,
            rounded_coordinate(position.x)?,
            rounded_coordinate(position.y)?,
        ))
    }

    /// Native devices walk the server pointer chain (blocking); a non-toolkit leaf is None. The
    /// deepest offscreen descendant below the leaf (_gdk_window_find_descendant_at) wins.
    pub fn get_window_at_position_double(
        &self,
    ) -> Result<Option<GdkDeviceWindowAt<f64>>, GdkDeviceError> {
        let position = if let Some(display) = self.native_sync_display()? {
            self.ensure_pointer()?;
            self.ensure_slave_grabbed()?;
            let windows = display
                .native_window_registry()
                .ok_or(GdkDeviceError::Unsupported)?;
            wait_device(&display, self.query_window_at_position_double(&windows))?
        } else {
            let position = self.pointer_backend()?.window_at_position(self)?;
            if let Some(position) = &position {
                self.validate_window(&position.window)?;
                if !finite_pair(position.x, position.y) {
                    return Err(GdkDeviceError::InvalidBackendObservation);
                }
            }
            position
        };
        position
            .map(|position| self.descendant_at(position))
            .transpose()
    }

    // _gdk_window_find_descendant_at below the toolkit leaf: ordinary and embedded offscreen
    // descendants replace it, with the pointer converted into their coordinates.
    fn descendant_at(
        &self,
        position: GdkDeviceWindowPosition,
    ) -> Result<GdkDeviceWindowAt<f64>, GdkDeviceError> {
        let native = u32::try_from(position.window.native_id())
            .ok()
            .and_then(|id| {
                self.get_display()
                    .native_display()
                    .and_then(|display| display.native_window_registry())
                    .and_then(|windows| windows.lookup_native_window(id))
            });
        let found = match native {
            Some(native) => crate::gdk_offscreen::GdkEmbedder::Native(native)
                .find_descendant_at([position.x, position.y])
                .map_err(|_| GdkDeviceError::InvalidBackendObservation)?,
            None => None,
        };
        let Some(found) = found else {
            return Ok(GdkDeviceWindowAt {
                window: position.window,
                x: position.x,
                y: position.y,
            });
        };
        Ok(GdkDeviceWindowAt {
            window: found
                .window
                .get_device_window()
                .map_err(|_| GdkDeviceError::InvalidBackendObservation)?,
            x: found.point[0],
            y: found.point[1],
        })
    }

    pub fn get_window_at_position(&self) -> Result<Option<GdkDeviceWindowAt<i32>>, GdkDeviceError> {
        self.get_window_at_position_double()?
            .map(|found| {
                Ok(GdkDeviceWindowAt {
                    window: found.window,
                    x: rounded_coordinate(found.x)?,
                    y: rounded_coordinate(found.y)?,
                })
            })
            .transpose()
    }

    /// Native devices query the bound worker, blocking the caller (see query_state).
    pub fn get_state(&self, window: &GdkDeviceWindow) -> Result<GdkDeviceState, GdkDeviceError> {
        self.validate_window(window)?;
        if let Some(display) = self.native_sync_display()? {
            self.ensure_pointer()?;
            self.ensure_slave_grabbed()?;
            let target = native_window_target(&display, window)?;
            return wait_device(&display, self.query_state(&target));
        }
        let state = self.pointer_backend()?.state(self, window)?;
        self.validate_values(&state.axes)?;
        Ok(state)
    }

    // GTK hint request passes no axis/modifier outputs: XI2 performs no query, core still queries
    // pointer state. Generic preconditions come first.
    pub(crate) fn motion_hint_needs_query(
        &self,
        window: &GdkDeviceWindow,
    ) -> Result<bool, GdkDeviceError> {
        self.validate_window(window)?;
        self.ensure_pointer()?;
        self.ensure_slave_grabbed()?;
        Ok(self.get_native_input_id().is_none())
    }

    pub fn get_history(
        &self,
        window: &GdkDeviceWindow,
        start: u32,
        stop: u32,
    ) -> Result<Vec<GdkDeviceTimeCoord>, GdkDeviceError> {
        self.validate_window(window)?;
        self.ensure_pointer()?;
        if let Some(display) = self.native_sync_display()? {
            // A destroyed window and XI2 devices, whose class has no history, report none.
            let Ok(target) = native_window_target(&display, window) else {
                return Ok(Vec::new());
            };
            if !self.core_input_authority() {
                return Ok(Vec::new());
            }
            return wait_device(&display, self.query_history(&target, start, stop));
        }
        let history = self.backend()?.history(self, window, start, stop)?;
        for event in &history {
            self.validate_values(&event.axes)?;
        }
        Ok(history)
    }

    pub fn free_history(history: Vec<GdkDeviceTimeCoord>) {
        drop(history);
    }

    /// Native devices block on the bound worker for the grab_async path; a destroyed or unknown
    /// window reports NotViewable. Supplied backends grab directly.
    pub fn grab(&self, request: &GdkDeviceGrabRequest) -> Result<GdkGrabStatus, GdkDeviceError> {
        let Some(display) = self.native_sync_display()? else {
            return self.backend_grab(request, None);
        };
        self.validate_window(&request.window)?;
        let Ok(window) = native_window_target(&display, &request.window) else {
            return Ok(GdkGrabStatus::NotViewable);
        };
        wait_device(&display, self.grab_async(&window, request.clone()))
    }

    // A grant targets the toolkit toplevel when one is given; refusals restore the ledger.
    fn backend_grab(
        &self,
        request: &GdkDeviceGrabRequest,
        target: Option<&GdkWindow>,
    ) -> Result<GdkGrabStatus, GdkDeviceError> {
        self.ensure_live()?;
        self.validate_window(&request.window)?;
        if request
            .cursor
            .as_ref()
            .is_some_and(|cursor| cursor.get_display() != &self.0.display)
        {
            return Err(GdkDesktopError::DisplayMismatch.into());
        }
        let backend = self.backend()?;
        let mut native = request.clone();
        native.event_mask = device_native_interests(request.event_mask);
        if let Some(target) = target {
            native.window =
                GdkDeviceWindow::new(&self.0.display, u64::from(target.native_window().id()))?;
        }
        let change = self.0.display.begin_grab_change(self)?;
        let status = backend.grab(self, &native)?;
        if status != GdkGrabStatus::Success {
            change.refused();
        } else if !change.grab(
            request.window.native_id(),
            request.owner_events,
            request.time,
            None,
            target.map(GdkWindow::downgrade),
        ) {
            return Err(GdkDeviceError::StaleObservation);
        }
        Ok(status)
    }

    pub fn grab_info_libgtk_only(&self) -> Result<Option<GdkDeviceGrabInfo>, GdkDeviceError> {
        self.ensure_live()?;
        self.0.display.last_device_grab_info(self)
    }

    pub fn ungrab(&self, time: u32) -> Result<(), GdkDeviceError> {
        if let Some(display) = self.native_sync_display()? {
            return wait_device(&display, self.ungrab_async(time));
        }
        let backend = self.backend()?;
        let change = self.0.display.begin_grab_change(self)?;
        backend.ungrab(self, time)?;
        if !change.release_at(time, None) {
            return Err(GdkDeviceError::StaleObservation);
        }
        Ok(())
    }

    pub fn warp(&self, screen: &GdkScreen, x: i32, y: i32) -> Result<(), GdkDeviceError> {
        self.ensure_pointer()?;
        if screen.display() != &self.0.display {
            return Err(GdkDesktopError::DisplayMismatch.into());
        }
        if let Some(backend) = &self.0.backend {
            return backend.warp(self, screen, x, y);
        }
        let display = self.native_display()?;
        let native_screen = (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .find(|candidate| candidate.identity() == *screen)
            .ok_or(GdkDeviceError::ForeignDevice)?;
        let worker = display.worker();
        let warped = if self.core_input_authority() {
            worker
                .wait_native(self.warp_native(&native_screen, x, y))
                .map(|result| result.map(|_| ()))
        } else {
            worker.wait_native(self.warp_adopted_pointer(&native_screen, x, y))
        };
        warped.map_err(|_| GdkDeviceError::InvalidBackendObservation)??;
        Ok(())
    }

    pub fn on_changed(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn on_tool_changed(&self, callback: impl Fn(&GdkDeviceToolChanged) + 'static) -> HandlerId {
        self.0.tool_changed.connect(callback)
    }

    pub fn on_notify(&self, callback: impl Fn(&GdkDeviceNotification) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
            || self.0.tool_changed.disconnect(id)
            || self.0.notify.disconnect(id)
    }

    fn backend(&self) -> Result<Rc<dyn GdkDeviceBackend>, GdkDeviceError> {
        self.0.backend.clone().ok_or(GdkDeviceError::Unsupported)
    }

    // The bound native display of a live device without a supplied backend.
    fn native_sync_display(&self) -> Result<Option<GdkNativeDisplay>, GdkDeviceError> {
        self.ensure_live()?;
        if self.0.backend.is_some() || self.0.native_queries.borrow().is_none() {
            return Ok(None);
        }
        self.native_display().map(Some)
    }

    fn pointer_backend(&self) -> Result<Rc<dyn GdkDeviceBackend>, GdkDeviceError> {
        self.ensure_pointer()?;
        let backend = self.backend()?;
        self.ensure_slave_grabbed()?;
        Ok(backend)
    }

    // A slave device answers pointer queries only while it holds a grab on this display.
    fn ensure_slave_grabbed(&self) -> Result<(), GdkDeviceError> {
        if self.get_device_type() == GdkDeviceType::Slave {
            let grab = self
                .grab_info_libgtk_only()?
                .ok_or(GdkDeviceError::SlaveNotGrabbed)?;
            self.validate_window(&grab.window)?;
        }
        Ok(())
    }

    fn ensure_live(&self) -> Result<(), GdkDeviceError> {
        self.0.display.ensure_open()?;
        if self.is_retired() {
            Err(GdkDeviceError::Retired)
        } else {
            Ok(())
        }
    }

    fn ensure_pointer(&self) -> Result<(), GdkDeviceError> {
        self.ensure_live()?;
        if self.get_source() == GdkInputSource::Keyboard {
            Err(GdkDeviceError::KeyboardDevice)
        } else {
            Ok(())
        }
    }

    fn validate_window(&self, window: &GdkDeviceWindow) -> Result<(), GdkDeviceError> {
        if window.display != self.0.display {
            Err(GdkDesktopError::DisplayMismatch.into())
        } else {
            Ok(())
        }
    }

    fn validate_values(&self, values: &[f64]) -> Result<(), GdkDeviceError> {
        if values.len() != self.get_n_axes() || values.iter().any(|value| !value.is_finite()) {
            Err(GdkDeviceError::InvalidBackendObservation)
        } else {
            Ok(())
        }
    }

    fn notify_property(&self, property: GdkDeviceProperty) {
        self.0.notify.emit(&GdkDeviceNotification {
            device: self.clone(),
            property,
        });
    }
}

struct ManagerInner {
    display: GdkDisplay,
    native_queries: RefCell<Option<WeakGdkNativeDisplay>>,
    devices: RefCell<Vec<GdkDevice>>,
    client_pointer: RefCell<Option<Weak<DeviceInner>>>,
    // XI2 IDs of the ClientPointer master pair that the core pair stands for.
    client_masters: Cell<Option<[X11InputDeviceId; 2]>>,
    added: Signal<GdkDevice>,
    changed: Signal<GdkDevice>,
    removed: Signal<GdkDevice>,
}

#[derive(Clone)]
pub struct GdkDeviceManager(Rc<ManagerInner>);

#[derive(Clone)]
pub(crate) struct WeakGdkDeviceManager(Weak<ManagerInner>);

impl WeakGdkDeviceManager {
    pub(crate) fn upgrade(&self) -> Option<GdkDeviceManager> {
        self.0.upgrade().map(GdkDeviceManager)
    }
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        for device in self.devices.get_mut().iter() {
            let mut state = device.0.state.borrow_mut();
            state.retired = true;
            state.associated = None;
        }
    }
}

impl GdkDeviceManager {
    pub(crate) fn downgrade(&self) -> WeakGdkDeviceManager {
        WeakGdkDeviceManager(Rc::downgrade(&self.0))
    }

    pub fn new(display: &GdkDisplay) -> Result<Self, GdkDeviceError> {
        display.ensure_open()?;
        Ok(Self(Rc::new(ManagerInner {
            display: display.clone(),
            native_queries: RefCell::new(None),
            devices: RefCell::new(Vec::new()),
            client_pointer: RefCell::new(None),
            client_masters: Cell::new(None),
            added: Signal::new(),
            changed: Signal::new(),
            removed: Signal::new(),
        })))
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.display.clone()
    }

    pub(crate) fn bind_native_queries(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<(), GdkDeviceError> {
        self.0.display.ensure_open()?;
        if display.identity() != self.0.display || display.is_closed() {
            return Err(GdkDeviceError::ForeignDevice);
        }
        let previous = self
            .0
            .native_queries
            .borrow()
            .as_ref()
            .and_then(|source| source.upgrade());
        match previous {
            Some(previous) if previous.worker().shares_connection_with(&display.worker()) => Ok(()),
            Some(_) => Err(GdkDeviceError::ForeignDevice),
            None => {
                self.0.native_queries.replace(Some(display.downgrade()));
                Ok(())
            }
        }
    }

    fn native_display(&self) -> Result<GdkNativeDisplay, GdkDeviceError> {
        let display = self
            .0
            .native_queries
            .borrow()
            .as_ref()
            .and_then(|source| source.upgrade())
            .ok_or(GdkDeviceError::Unsupported)?;
        if display.is_closed() || display.identity() != self.0.display {
            return Err(GdkDeviceError::StaleObservation);
        }
        Ok(display)
    }

    pub fn list_devices(&self, device_type: GdkDeviceType) -> Vec<GdkDevice> {
        self.0
            .devices
            .borrow()
            .iter()
            .filter(|device| device.get_device_type() == device_type)
            .cloned()
            .collect()
    }

    pub fn get_client_pointer(&self) -> Option<GdkDevice> {
        self.0
            .client_pointer
            .borrow()
            .as_ref()
            .and_then(Weak::upgrade)
            .map(GdkDevice)
            .filter(|device| !device.is_retired())
    }

    pub fn set_client_pointer(&self, device: Option<&GdkDevice>) -> Result<(), GdkDeviceError> {
        self.0.display.ensure_open()?;
        if let Some(device) = device {
            self.validate_member(device)?;
            if device.get_device_type() != GdkDeviceType::Master
                || device.get_source() == GdkInputSource::Keyboard
            {
                return Err(GdkDeviceError::InvalidHierarchy);
            }
        }
        *self.0.client_pointer.borrow_mut() = device.map(|device| Rc::downgrade(&device.0));
        Ok(())
    }

    fn make_device(
        &self,
        descriptor: GdkDeviceDescriptor,
        backend: Option<Rc<dyn GdkDeviceBackend>>,
        native: Option<Arc<X11InputDetails>>,
        binding: Option<WeakGdkNativeDisplay>,
    ) -> GdkDevice {
        GdkDevice(Rc::new(DeviceInner {
            display: self.0.display.clone(),
            manager: Rc::downgrade(&self.0),
            state: RefCell::new(DeviceState {
                axis_flags: flags_for_axes(&descriptor.axes),
                descriptor,
                associated: None,
                seat_owner: None,
                tool: None,
                last_event_window: None,
                native,
                adopted_core: false,
                retired: false,
                last_axes: Vec::new(),
                scroll_last: Vec::new(),
            }),
            backend,
            native_queries: RefCell::new(binding),
            changed: Signal::new(),
            tool_changed: Signal::new(),
            notify: Signal::new(),
        }))
    }

    pub fn add_device(
        &self,
        descriptor: GdkDeviceDescriptor,
        backend: Option<Rc<dyn GdkDeviceBackend>>,
    ) -> Result<GdkDevice, GdkDeviceError> {
        self.0.display.ensure_open()?;
        validate_descriptor(&descriptor)?;
        if descriptor.device_type == GdkDeviceType::Slave {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        let device = self.make_device(descriptor, backend, None, None);
        self.0.devices.borrow_mut().push(device.clone());
        self.0.added.emit(&device);
        Ok(device)
    }

    pub fn attach_slave(
        &self,
        device: &GdkDevice,
        master: Option<&GdkDevice>,
    ) -> Result<(), GdkDeviceError> {
        self.validate_member(device)?;
        if device.get_device_type() == GdkDeviceType::Master {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        if let Some(master) = master {
            self.validate_member(master)?;
            if master.get_device_type() != GdkDeviceType::Master
                || (master.get_source() == GdkInputSource::Keyboard)
                    != (device.get_source() == GdkInputSource::Keyboard)
            {
                return Err(GdkDeviceError::InvalidHierarchy);
            }
        }
        self.move_slave(device, master);
        Ok(())
    }

    pub fn pair_masters(
        &self,
        pointer: &GdkDevice,
        keyboard: &GdkDevice,
    ) -> Result<(), GdkDeviceError> {
        self.validate_member(pointer)?;
        self.validate_member(keyboard)?;
        if pointer == keyboard
            || pointer.get_device_type() != GdkDeviceType::Master
            || keyboard.get_device_type() != GdkDeviceType::Master
            || pointer.get_source() == GdkInputSource::Keyboard
            || keyboard.get_source() != GdkInputSource::Keyboard
            || pointer.get_associated_device().is_some()
            || keyboard.get_associated_device().is_some()
        {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        pointer.0.state.borrow_mut().associated = Some(Rc::downgrade(&keyboard.0));
        keyboard.0.state.borrow_mut().associated = Some(Rc::downgrade(&pointer.0));
        self.emit_hierarchy_changed(pointer);
        self.emit_hierarchy_changed(keyboard);
        Ok(())
    }

    pub fn replace_axes(
        &self,
        device: &GdkDevice,
        axes: Vec<GdkDeviceAxis>,
    ) -> Result<(), GdkDeviceError> {
        self.validate_member(device)?;
        validate_axes(&axes)?;
        if device.get_source() == GdkInputSource::Keyboard && !axes.is_empty() {
            return Err(GdkDeviceError::InvalidAxes);
        }
        let mut state = device.0.state.borrow_mut();
        state.axis_flags = flags_for_axes(&axes);
        state.descriptor.axes = axes;
        drop(state);
        device.notify_property(GdkDeviceProperty::NAxes);
        device.notify_property(GdkDeviceProperty::Axes);
        device.0.changed.emit(device);
        Ok(())
    }

    /// Retire the device; its paired master loses the pair and its slaves float. As GDK's
    /// remove_device, a seat member leaves its seat before device-removed is emitted.
    pub fn remove_device(&self, device: &GdkDevice) -> Result<(), GdkDeviceError> {
        self.remove_device_sparing(device, |_| false)
    }

    // Peers that leave in the same hierarchy change are not floated first, as in GDK.
    fn remove_device_sparing(
        &self,
        device: &GdkDevice,
        leaving: impl Fn(&GdkDevice) -> bool,
    ) -> Result<(), GdkDeviceError> {
        self.validate_member(device)?;
        let seat = device.get_seat();
        {
            let mut state = device.0.state.borrow_mut();
            state.retired = true;
            state.associated = None;
        }
        self.0.devices.borrow_mut().retain(|peer| peer != device);
        let mut client_pointer = self.0.client_pointer.borrow_mut();
        if client_pointer
            .as_ref()
            .is_some_and(|pointer| pointer.as_ptr() == Rc::as_ptr(&device.0))
        {
            *client_pointer = None;
        }
        drop(client_pointer);
        if let Some(seat) = seat {
            seat.reconcile();
        }
        let peers: Vec<(GdkDevice, bool)> = self
            .0
            .devices
            .borrow()
            .iter()
            .filter(|peer| peer.get_associated_device().as_ref() == Some(device) && !leaving(peer))
            .map(|peer| {
                let mut state = peer.0.state.borrow_mut();
                state.associated = None;
                let slave = state.descriptor.device_type == GdkDeviceType::Slave;
                if slave {
                    state.descriptor.device_type = GdkDeviceType::Floating;
                }
                (peer.clone(), slave)
            })
            .collect();
        for (peer, type_changed) in peers {
            if type_changed {
                peer.notify_property(GdkDeviceProperty::Type);
            }
            self.emit_hierarchy_changed(&peer);
        }
        self.0.removed.emit(device);
        Ok(())
    }

    pub fn on_device_added(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.added.connect(callback)
    }

    pub fn on_device_changed(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn on_device_removed(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.removed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.added.disconnect(id)
            || self.0.changed.disconnect(id)
            || self.0.removed.disconnect(id)
    }

    fn validate_member(&self, device: &GdkDevice) -> Result<(), GdkDeviceError> {
        device.ensure_live()?;
        if device.0.manager.as_ptr() != Rc::as_ptr(&self.0) {
            return Err(GdkDeviceError::ForeignDevice);
        }
        Ok(())
    }

    // GDK handle_hierarchy_changed order: old master changed, then seat removal; new seat admits,
    // then new master changed; the slave last. Only "type" is notified, as in GDK.
    fn move_slave(&self, device: &GdkDevice, master: Option<&GdkDevice>) {
        if let Some(old) = device.get_associated_device() {
            self.set_association(device, None);
            self.emit_hierarchy_changed(&old);
            if let Some(seat) = old.get_seat() {
                seat.reconcile();
            }
        }
        if let Some(master) = master {
            self.set_association(device, Some(master));
            if let Some(seat) = master.get_seat() {
                seat.reconcile();
            }
            self.emit_hierarchy_changed(master);
        }
        self.emit_hierarchy_changed(device);
    }

    fn set_association(&self, device: &GdkDevice, associated: Option<&GdkDevice>) {
        let mut state = device.0.state.borrow_mut();
        let old_type = state.descriptor.device_type;
        state.associated = associated.map(|device| Rc::downgrade(&device.0));
        state.descriptor.device_type = if associated.is_some() {
            GdkDeviceType::Slave
        } else {
            GdkDeviceType::Floating
        };
        let type_changed = old_type != state.descriptor.device_type;
        drop(state);
        if type_changed {
            device.notify_property(GdkDeviceProperty::Type);
        }
    }

    // GDK's device-manager device-changed: the hierarchy around the device changed.
    fn emit_hierarchy_changed(&self, device: &GdkDevice) {
        self.0.changed.emit(device);
    }
}

fn validate_descriptor(descriptor: &GdkDeviceDescriptor) -> Result<(), GdkDeviceError> {
    if descriptor.name.is_empty() || descriptor.name.contains('\0') {
        return Err(GdkDeviceError::InvalidName);
    }
    if descriptor.source == GdkInputSource::Keyboard && !descriptor.axes.is_empty() {
        return Err(GdkDeviceError::InvalidAxes);
    }
    if descriptor.pad.is_some() && descriptor.source != GdkInputSource::TabletPad {
        return Err(GdkDeviceError::InvalidPad);
    }
    validate_axes(&descriptor.axes)
}

fn validate_axes(axes: &[GdkDeviceAxis]) -> Result<(), GdkDeviceError> {
    let invalid = |axis: &GdkDeviceAxis| {
        !axis.minimum.is_finite()
            || !axis.maximum.is_finite()
            || !axis.resolution.is_finite()
            || axis.maximum < axis.minimum
            || axis.resolution < 0.0
    };
    if axes.iter().any(invalid) {
        Err(GdkDeviceError::InvalidAxes)
    } else {
        Ok(())
    }
}

fn flags_for_axes(axes: &[GdkDeviceAxis]) -> GdkAxisFlags {
    GdkAxisFlags(
        axes.iter()
            .fold(0, |flags, axis| flags | (1 << axis.use_ as u8)),
    )
}

fn finite_pair(x: f64, y: f64) -> bool {
    x.is_finite() && y.is_finite()
}

fn rounded_coordinate(value: f64) -> Result<i32, GdkDeviceError> {
    let rounded = value.round();
    if !rounded.is_finite() || rounded < f64::from(i32::MIN) || rounded > f64::from(i32::MAX) {
        Err(GdkDeviceError::InvalidBackendObservation)
    } else {
        Ok(rounded as i32)
    }
}

// Converts physical root-pixel units to logical units at the given scale.
fn unscaled(value: f64, scale: crate::scaling::ScaleFactor) -> f64 {
    value * f64::from(scale.denominator()) / f64::from(scale.numerator())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkSeatCapabilities(u32);

impl GdkSeatCapabilities {
    pub const NONE: Self = Self(0);
    pub const POINTER: Self = Self(1 << 0);
    pub const TOUCH: Self = Self(1 << 1);
    pub const TABLET_STYLUS: Self = Self(1 << 2);
    pub const KEYBOARD: Self = Self(1 << 3);
    pub const ALL_POINTING: Self = Self(Self::POINTER.0 | Self::TOUCH.0 | Self::TABLET_STYLUS.0);
    pub const ALL: Self = Self(Self::ALL_POINTING.0 | Self::KEYBOARD.0);

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn from_bits(bits: u32) -> Result<Self, GdkDeviceError> {
        if bits & !Self::ALL.0 != 0 {
            Err(GdkDeviceError::InvalidBackendObservation)
        } else {
            Ok(Self(bits))
        }
    }
}

#[derive(Debug)]
pub enum GdkSeatGrabError {
    Device(GdkDeviceError),
    Window(GdkWindowError),
    Worker(X11WorkerError),
    Protocol(crate::x11::X11Error),
    WrongReply,
    InvalidCapabilities,
    Stale,
}

impl fmt::Display for GdkSeatGrabError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "seat operation: {self:?}")
    }
}

impl std::error::Error for GdkSeatGrabError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            Self::Window(error) => Some(error),
            Self::Worker(error) => Some(error),
            Self::Protocol(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GdkSeatGrabError> for GdkDeviceError {
    fn from(error: GdkSeatGrabError) -> Self {
        match error {
            GdkSeatGrabError::Device(error) => error,
            GdkSeatGrabError::Window(_) | GdkSeatGrabError::Stale => Self::StaleObservation,
            _ => Self::InvalidBackendObservation,
        }
    }
}

impl From<GdkDeviceError> for GdkSeatGrabError {
    fn from(error: GdkDeviceError) -> Self {
        Self::Device(error)
    }
}

impl From<GdkDesktopError> for GdkSeatGrabError {
    fn from(error: GdkDesktopError) -> Self {
        Self::Device(error.into())
    }
}

impl From<GdkWindowError> for GdkSeatGrabError {
    fn from(error: GdkWindowError) -> Self {
        Self::Window(error)
    }
}

pub type GdkSeatPrepareFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), GdkSeatGrabError>>>>;
pub type GdkSeatGrabPrepare = dyn Fn(&GdkSeat, &GdkWindow) -> GdkSeatPrepareFuture;

fn seat_pointer_events(capabilities: GdkSeatCapabilities) -> u32 {
    use crate::gdk_event::GdkEventMask as Mask;
    let mut events = 0;
    if capabilities.bits()
        & (GdkSeatCapabilities::POINTER.bits() | GdkSeatCapabilities::TABLET_STYLUS.bits())
        != 0
    {
        events = Mask::POINTER_MOTION.bits()
            | Mask::BUTTON_PRESS.bits()
            | Mask::BUTTON_RELEASE.bits()
            | Mask::SCROLL.bits()
            | Mask::SMOOTH_SCROLL.bits()
            | Mask::ENTER_NOTIFY.bits()
            | Mask::LEAVE_NOTIFY.bits()
            | Mask::PROXIMITY_IN.bits()
            | Mask::PROXIMITY_OUT.bits()
            | Mask::TOUCHPAD_GESTURE.bits();
    }
    if capabilities.contains(GdkSeatCapabilities::TOUCH) {
        events |= Mask::TOUCH.bits();
    }
    events
}

fn seat_keyboard_events() -> u32 {
    use crate::gdk_event::GdkEventMask as Mask;
    Mask::KEY_PRESS.bits() | Mask::KEY_RELEASE.bits() | Mask::FOCUS_CHANGE.bits()
}

fn seat_core_pointer_events(logical: u32) -> u16 {
    use crate::gdk_event::GdkEventMask as Mask;
    // Pointer subset of the pinned X11 event table used by SeatDefault: scroll uses button4/5, and
    // the core backend does not enable motion hints.
    const MAPPINGS: [(Mask, u16); 10] = [
        (Mask::POINTER_MOTION, 1 << 6),
        (Mask::BUTTON_MOTION, 1 << 13),
        (Mask::BUTTON1_MOTION, 1 << 8),
        (Mask::BUTTON2_MOTION, 1 << 9),
        (Mask::BUTTON3_MOTION, 1 << 10),
        (Mask::BUTTON_PRESS, 1 << 2),
        (Mask::BUTTON_RELEASE, 1 << 3),
        (Mask::ENTER_NOTIFY, 1 << 4),
        (Mask::LEAVE_NOTIFY, 1 << 5),
        (Mask::SCROLL, (1 << 2) | (1 << 3)),
    ];
    MAPPINGS.iter().fold(0, |native, (mask, wire)| {
        native | if logical & mask.bits() != 0 { *wire } else { 0 }
    })
}

fn device_native_interests(logical: u32) -> u32 {
    use crate::gdk_event::GdkEventMask as M;
    let always = M::POINTER_MOTION.bits()
        | M::BUTTON_PRESS.bits()
        | M::BUTTON_RELEASE.bits()
        | M::ENTER_NOTIFY.bits()
        | M::LEAVE_NOTIFY.bits()
        | M::SCROLL.bits();
    let conditional = M::POINTER_MOTION_HINT.bits()
        | M::BUTTON_MOTION.bits()
        | M::BUTTON1_MOTION.bits()
        | M::BUTTON2_MOTION.bits()
        | M::BUTTON3_MOTION.bits();
    always | (logical & !conditional)
}

fn seat_input_events(
    logical: u32,
) -> Result<crate::x11::input::X11InputGrabEvents, GdkDeviceError> {
    use crate::gdk_event::GdkEventMask as G;
    use crate::x11::input::X11InputGrabEvents as X;
    G::from_bits(logical).ok_or(GdkDeviceError::InvalidBackendObservation)?;
    let mut events = X::from_bits(0).expect("empty XI2 interests");
    let mappings = [
        (G::POINTER_MOTION.union(G::POINTER_MOTION_HINT), X::MOTION),
        (G::BUTTON_PRESS, X::BUTTON_PRESS),
        (G::BUTTON_RELEASE, X::BUTTON_RELEASE),
        (G::KEY_PRESS, X::KEY_PRESS),
        (G::KEY_RELEASE, X::KEY_RELEASE),
        (G::ENTER_NOTIFY, X::ENTER),
        (G::LEAVE_NOTIFY, X::LEAVE),
        (G::FOCUS_CHANGE, X::FOCUS_IN.union(X::FOCUS_OUT)),
        (G::SCROLL, X::BUTTON_PRESS.union(X::BUTTON_RELEASE)),
        (
            G::BUTTON_MOTION
                .union(G::BUTTON1_MOTION)
                .union(G::BUTTON2_MOTION)
                .union(G::BUTTON3_MOTION),
            X::BUTTON_PRESS.union(X::BUTTON_RELEASE).union(X::MOTION),
        ),
        (
            G::TOUCH,
            X::TOUCH_BEGIN.union(X::TOUCH_UPDATE).union(X::TOUCH_END),
        ),
    ];
    for (selected, native) in mappings {
        if logical & selected.bits() != 0 {
            events = events.union(native);
        }
    }
    Ok(events)
}

fn seat_native_status(status: crate::x11::X11CoreGrabStatus) -> GdkGrabStatus {
    match status {
        crate::x11::X11CoreGrabStatus::Success => GdkGrabStatus::Success,
        crate::x11::X11CoreGrabStatus::AlreadyGrabbed => GdkGrabStatus::AlreadyGrabbed,
        crate::x11::X11CoreGrabStatus::InvalidTime => GdkGrabStatus::InvalidTime,
        crate::x11::X11CoreGrabStatus::NotViewable => GdkGrabStatus::NotViewable,
        crate::x11::X11CoreGrabStatus::Frozen => GdkGrabStatus::Frozen,
    }
}

fn seat_native_time(time: u32) -> Result<crate::x11::X11FocusTime, GdkSeatGrabError> {
    if time == GDK_SEAT_CURRENT_TIME {
        Ok(crate::x11::X11FocusTime::current_time())
    } else {
        crate::x11::X11FocusTime::timestamp(time).map_err(GdkSeatGrabError::Protocol)
    }
}

/// Native seat routing of a device: its display, pointer class and admitted XI2 details.
struct SeatNativeSource {
    display: GdkNativeDisplay,
    pointer: bool,
    input: Option<Arc<X11InputDetails>>,
}

impl GdkDevice {
    fn native_display(&self) -> Result<GdkNativeDisplay, GdkDeviceError> {
        let display = self
            .0
            .native_queries
            .borrow()
            .as_ref()
            .and_then(|source| source.upgrade())
            .ok_or(GdkDeviceError::Unsupported)?;
        if display.is_closed() || display.identity() != self.0.display {
            return Err(GdkDeviceError::StaleObservation);
        }
        Ok(display)
    }

    // None means the device has a supplied backend or no native binding.
    fn seat_native_source(&self) -> Result<Option<SeatNativeSource>, GdkDeviceError> {
        self.ensure_live()?;
        if self.0.backend.is_some() || self.0.native_queries.borrow().is_none() {
            return Ok(None);
        }
        let display = self.native_display()?;
        let input = self.state().native.clone();
        let pointer = match &input {
            Some(details) => match details.device().map(|device| device.use_) {
                Some(X11InputDeviceUse::MasterKeyboard | X11InputDeviceUse::SlaveKeyboard) => false,
                Some(X11InputDeviceUse::Floating) => self.get_source() != GdkInputSource::Keyboard,
                Some(_) => true,
                None => return Err(GdkDeviceError::InvalidBackendObservation),
            },
            None if display.native_core_pointer() == *self => true,
            None if display.native_core_keyboard() == *self => false,
            None => return Err(GdkDeviceError::Unsupported),
        };
        Ok(Some(SeatNativeSource {
            display,
            pointer,
            input,
        }))
    }

    // GDK grabs XI2 masters (XIGrabDevice); a core grab of the core pointer standing for the
    // ClientPointer master conflicts with a press's XI2 implicit grab (AlreadyGrabbed).
    async fn native_grab_input(
        &self,
        source: &SeatNativeSource,
    ) -> Result<Option<Arc<X11InputDetails>>, GdkSeatGrabError> {
        if source.input.is_some() || !source.pointer {
            return Ok(source.input.clone());
        }
        let Some(master) = source.display.client_master_device(self) else {
            return Ok(None);
        };
        let pending = source
            .display
            .worker()
            .submit(X11Operation::QueryInputDetails(master))
            .map_err(|error| GdkSeatGrabError::Worker(error.error))?;
        match pending.await.map_err(GdkSeatGrabError::Worker)? {
            X11OperationResult::InputDetails(details) if details.id == master => Ok(Some(details)),
            _ => Err(GdkSeatGrabError::WrongReply),
        }
    }

    /// Grab through the native worker, or synchronously through a supplied backend. The grant
    /// targets the window's toolkit toplevel and is recorded in the display grab ledger.
    pub async fn grab_async(
        &self,
        window: &GdkWindow,
        request: GdkDeviceGrabRequest,
    ) -> Result<GdkGrabStatus, GdkSeatGrabError> {
        self.grab_native(window, request, None).await
    }

    // A core pointer grab may be confined; XI2 device grabs ignore confinement, as GDK does.
    // GDK_DEBUG=nograbs records the grant without a native grab.
    async fn grab_native(
        &self,
        window: &GdkWindow,
        request: GdkDeviceGrabRequest,
        confine_to: Option<&GdkWindow>,
    ) -> Result<GdkGrabStatus, GdkSeatGrabError> {
        self.validate_window(&request.window)?;
        if window.get_display() != self.0.display
            || request.window.native_id() != u64::from(window.native_window().id())
            || request
                .cursor
                .as_ref()
                .is_some_and(|cursor| cursor.get_display() != &self.0.display)
        {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        if window.is_destroyed() {
            return Ok(GdkGrabStatus::NotViewable);
        }
        let target = match window.native_grab_target() {
            Ok(target) => target,
            Err(GdkWindowError::Destroyed | GdkWindowError::NotViewable) => {
                return Ok(GdkGrabStatus::NotViewable);
            }
            Err(error) => return Err(error.into()),
        };
        let Some(mut source) = self.seat_native_source()? else {
            return Ok(self.backend_grab(&request, Some(&target))?);
        };
        source.input = self.native_grab_input(&source).await?;
        if !window
            .native_display()
            .worker()
            .shares_connection_with(&source.display.worker())
        {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        let no_grabs = source
            .display
            .program()
            .debug_flags()
            .contains(&crate::gdk_program::GdkDebugFlag::NoGrabs);
        if no_grabs {
            let change = self.0.display.begin_grab_change(self)?;
            if !change.grab(
                request.window.native_id(),
                request.owner_events,
                request.time,
                None,
                Some(target.downgrade()),
            ) {
                return Err(GdkSeatGrabError::Stale);
            }
            return Ok(GdkGrabStatus::Success);
        }
        let native_window = target.native_window();
        let confine = confine_to
            .filter(|_| source.pointer)
            .map(GdkWindow::native_window);
        let image = if source.pointer || source.input.is_some() {
            let scale = window.get_scale_factor();
            request
                .cursor
                .as_ref()
                .map(|cursor| cursor.native_first_frame_at_scale(scale))
                .transpose()?
        } else {
            None
        };
        let cursor_requested = image.is_some();
        let time = seat_native_time(request.time)?;
        let interests = device_native_interests(request.event_mask);
        let operation = match &source.input {
            Some(details) => X11Operation::GrabInputDevice {
                request: crate::x11::input::X11InputGrabRequest {
                    expected: details.clone(),
                    window: native_window,
                    owner_events: request.owner_events,
                    events: seat_input_events(interests)?,
                    time,
                },
                image,
            },
            None => {
                let events = seat_core_pointer_events(interests);
                match (image, confine) {
                    (Some(image), Some(confine_to)) => {
                        X11Operation::GrabPointerWithCursorConfined {
                            window: native_window,
                            owner_events: request.owner_events,
                            events,
                            confine_to,
                            time,
                            image,
                        }
                    }
                    (Some(image), None) => X11Operation::GrabPointerWithCursor {
                        window: native_window,
                        owner_events: request.owner_events,
                        events,
                        time,
                        image,
                    },
                    (None, _) => {
                        use crate::x11::X11NativeDesktopOperation as Native;
                        let native = if source.pointer {
                            Native::PointerGrab {
                                window: native_window,
                                owner_events: request.owner_events,
                                events,
                                confine_to: confine,
                                time,
                            }
                        } else {
                            Native::KeyboardGrab {
                                window: native_window,
                                owner_events: request.owner_events,
                                time,
                            }
                        };
                        X11Operation::Desktop(crate::x11::X11DesktopOperation::Native(native))
                    }
                }
            }
        };
        let change = self.0.display.begin_grab_change(self)?;
        let result = submit_native(&source.display, operation, &change).await?;
        let expected = source.input.as_ref().map(|details| details.id);
        let (status, grab_request) = match result {
            X11OperationResult::InputGrab(native)
                if expected == Some(native.device) && native.window == native_window =>
            {
                (native.status, native.request)
            }
            X11OperationResult::PointerCursorGrab(native)
                if expected.is_none()
                    && cursor_requested
                    && native.window == native_window
                    && native.pointer =>
            {
                (native.status, native.request)
            }
            X11OperationResult::Desktop(crate::x11::X11DesktopResult::Native(
                crate::x11::X11NativeDesktopResult::Grab(native),
            )) if expected.is_none()
                && !cursor_requested
                && native.window == native_window
                && native.pointer == source.pointer =>
            {
                (native.status, native.request)
            }
            _ => return Err(GdkSeatGrabError::WrongReply),
        };
        let status = seat_native_status(status);
        if status != GdkGrabStatus::Success {
            change.refused();
        } else if !change.grab(
            request.window.native_id(),
            request.owner_events,
            request.time,
            Some(grab_request),
            Some(target.downgrade()),
        ) {
            return Err(GdkSeatGrabError::Stale);
        }
        Ok(status)
    }

    pub async fn ungrab_async(&self, time: u32) -> Result<(), GdkSeatGrabError> {
        let Some(mut source) = self.seat_native_source()? else {
            return Ok(self.ungrab(time)?);
        };
        // The core pair also takes core grabs (GdkWindow::pointer_grab/keyboard_grab); an XI2
        // ungrab leaves those in place, so the recorded core grab gets a core ungrab.
        let core_grab = self.core_pair_authority()
            && self
                .0
                .display
                .device_grab_snapshot(self)
                .ok()
                .filter(|snapshot| !snapshot.released)
                .and_then(|snapshot| snapshot.grab_request)
                .is_some_and(|request| request.opcode < X11_FIRST_EXTENSION_OPCODE);
        source.input = if core_grab {
            None
        } else {
            self.native_grab_input(&source).await?
        };
        let operation = match &source.input {
            Some(details) => X11Operation::UngrabCurrentInputDevice {
                expected: details.clone(),
                time: seat_native_time(time)?,
            },
            None if source.pointer => {
                X11Operation::Desktop(crate::x11::X11DesktopOperation::UngrabPointer { time })
            }
            None => X11Operation::Desktop(crate::x11::X11DesktopOperation::UngrabKeyboard { time }),
        };
        let change = self.0.display.begin_grab_change(self)?;
        let request = match submit_native(&source.display, operation, &change).await? {
            X11OperationResult::InputUngrab(request) if source.input.is_some() => request,
            X11OperationResult::Desktop(crate::x11::X11DesktopResult::Sent(request))
                if source.input.is_none() =>
            {
                request
            }
            _ => return Err(GdkSeatGrabError::WrongReply),
        };
        if !change.release_at(time, Some(request)) {
            return Err(GdkSeatGrabError::Stale);
        }
        Ok(())
    }
}

/// gdk_pointer_grab: every seat pointer grabs the toplevel (a destroyed confine window is dropped
/// with a warning); the last seat's status is returned, Success without seats, as in GDK.
pub async fn pointer_grab(
    window: &GdkWindow,
    owner_events: bool,
    event_mask: u32,
    confine_to: Option<&GdkWindow>,
    cursor: Option<&GdkCursor>,
    time: u32,
) -> Result<GdkGrabStatus, GdkSeatGrabError> {
    let display = window
        .native_display()
        .native_desktop()
        .ok_or(GdkDeviceError::Unsupported)?;
    let confine_to = match confine_to {
        Some(confine) if confine.is_destroyed() => {
            let _ = writeln!(
                std::io::stderr().lock(),
                "Gdk-WARNING **: Can't confine to grabbed window, not native"
            );
            None
        }
        Some(confine) if confine.get_display() != window.get_display() => {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        confine => confine,
    };
    let identity = GdkDeviceWindow::new(
        &window.get_display(),
        u64::from(window.native_window().id()),
    )?;
    let mut status = GdkGrabStatus::Success;
    for seat in display.list_seats() {
        let Some(pointer) = seat.get_pointer() else {
            continue;
        };
        let request = GdkDeviceGrabRequest {
            window: identity.clone(),
            ownership: GdkGrabOwnership::None,
            owner_events,
            event_mask,
            cursor: cursor.cloned(),
            time,
        };
        status = pointer.grab_native(window, request, confine_to).await?;
    }
    Ok(status)
}

// Submits one grab-ledger operation; a rejected or cancelled submission restores the ledger.
async fn submit_native(
    display: &GdkNativeDisplay,
    operation: X11Operation,
    change: &crate::gdk_desktop::GdkGrabChange,
) -> Result<X11OperationResult, GdkSeatGrabError> {
    let pending = display.worker().submit(operation).map_err(|error| {
        change.refused();
        GdkSeatGrabError::Worker(error.error)
    })?;
    // A connection error means the server granted nothing (or the connection closed).
    pending.await.map_err(|error| {
        if matches!(
            error,
            X11WorkerError::Cancelled | X11WorkerError::Connection(_)
        ) {
            change.refused();
        }
        GdkSeatGrabError::Worker(error)
    })
}

impl GdkSeat {
    // Exclusive-window owners retire native grants by destroying the window; supplied backends have
    // no such contract, so callers must verify the X11 worker.
    pub(crate) fn ensure_native_grab_window(
        &self,
        window: &GdkWindow,
    ) -> Result<(), GdkDeviceError> {
        if window.is_destroyed() || window.get_display() != self.get_display() {
            return Err(GdkDeviceError::ForeignDevice);
        }
        let pointer = self.get_pointer().ok_or(GdkDeviceError::StaleObservation)?;
        let keyboard = self
            .get_keyboard()
            .ok_or(GdkDeviceError::StaleObservation)?;
        for (device, pointing) in [(pointer, true), (keyboard, false)] {
            let source = device
                .seat_native_source()?
                .ok_or(GdkDeviceError::Unsupported)?;
            if source.pointer != pointing
                || !window
                    .native_display()
                    .worker()
                    .shares_connection_with(&source.display.worker())
            {
                return Err(GdkDeviceError::ForeignDevice);
            }
        }
        Ok(())
    }

    /// GTK default-seat grab: prepare may map the window; a failed grab releases the pointer and
    /// hides a window that was not visible before.
    pub async fn grab(
        &self,
        window: &GdkWindow,
        capabilities: GdkSeatCapabilities,
        owner_events: bool,
        cursor: Option<&GdkCursor>,
        event: Option<&crate::gdk_event::GdkEvent>,
        prepare: Option<Rc<GdkSeatGrabPrepare>>,
    ) -> Result<GdkGrabStatus, GdkSeatGrabError> {
        let capabilities =
            GdkSeatCapabilities(capabilities.bits() & GdkSeatCapabilities::ALL.bits());
        if capabilities == GdkSeatCapabilities::NONE {
            return Err(GdkSeatGrabError::InvalidCapabilities);
        }
        if window.get_display() != self.get_display()
            || cursor.is_some_and(|cursor| cursor.get_display() != &self.get_display())
        {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        let pointer = self.get_pointer().ok_or(GdkSeatGrabError::Stale)?;
        let keyboard = self.get_keyboard().ok_or(GdkSeatGrabError::Stale)?;
        let time = event.map_or(GDK_SEAT_CURRENT_TIME, crate::gdk_event::GdkEvent::get_time);
        let was_visible = window.is_visible().await?;
        if let Some(prepare) = prepare {
            prepare(self, window).await?;
        }
        if window.is_destroyed() {
            return Err(GdkSeatGrabError::Stale);
        }
        if !window.is_visible().await? {
            return Ok(GdkGrabStatus::NotViewable);
        }
        let device_window =
            GdkDeviceWindow::new(&self.get_display(), u64::from(window.native_window().id()))?;
        let request = |event_mask| GdkDeviceGrabRequest {
            window: device_window.clone(),
            ownership: GdkGrabOwnership::None,
            owner_events,
            event_mask,
            cursor: cursor.cloned(),
            time,
        };
        let mut pointer_granted = false;
        let result = async {
            let mut status = GdkGrabStatus::Success;
            if capabilities.bits() & GdkSeatCapabilities::ALL_POINTING.bits() != 0 {
                status = pointer
                    .grab_async(window, request(seat_pointer_events(capabilities)))
                    .await?;
                pointer_granted = status == GdkGrabStatus::Success;
            }
            if status == GdkGrabStatus::Success
                && capabilities.contains(GdkSeatCapabilities::KEYBOARD)
            {
                status = keyboard
                    .grab_async(window, request(seat_keyboard_events()))
                    .await?;
            }
            Ok(status)
        }
        .await;
        if matches!(result, Ok(GdkGrabStatus::Success)) {
            return result;
        }
        let mut cleanup = Ok(());
        if pointer_granted {
            cleanup = pointer.ungrab_async(time).await;
        }
        if !was_visible {
            cleanup = cleanup.and(window.hide().await.map(drop).map_err(Into::into));
        }
        let status = result?;
        cleanup.map(|()| status)
    }

    pub async fn ungrab(&self) -> Result<(), GdkSeatGrabError> {
        let pointer = self.get_pointer().ok_or(GdkSeatGrabError::Stale)?;
        let keyboard = self.get_keyboard().ok_or(GdkSeatGrabError::Stale)?;
        let pointer_result = pointer.ungrab_async(GDK_SEAT_CURRENT_TIME).await;
        let keyboard_result = keyboard.ungrab_async(GDK_SEAT_CURRENT_TIME).await;
        pointer_result.and(keyboard_result)
    }
}

struct SeatMember {
    device: GdkDevice,
    capability: Option<GdkSeatCapabilities>,
    tool_handler: HandlerId,
}

struct SeatInner {
    id: u64,
    manager: GdkDeviceManager,
    pointer: Weak<DeviceInner>,
    keyboard: Weak<DeviceInner>,
    manager_handlers: RefCell<Vec<HandlerId>>,
    members: RefCell<Vec<SeatMember>>,
    tools: RefCell<Vec<GdkDeviceTool>>,
    reconciling: Cell<bool>,
    pending: Cell<bool>,
    device_added: Signal<GdkDevice>,
    device_removed: Signal<GdkDevice>,
    tool_added: Signal<GdkDeviceTool>,
    tool_removed: Signal<GdkDeviceTool>,
}

/// A seat owns its manager and observes its real paired-master hierarchy. Device
/// backends remain explicit; capability enumeration does not claim native discovery.
#[derive(Clone)]
pub struct GdkSeat(Rc<SeatInner>);

#[derive(Clone)]
pub struct WeakGdkSeat(Weak<SeatInner>);

impl WeakGdkSeat {
    pub fn upgrade(&self) -> Option<GdkSeat> {
        self.0.upgrade().map(GdkSeat)
    }
}

impl PartialEq for GdkSeat {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for GdkSeat {}

// Handler that re-reconciles the seat while it is alive.
fn seat_reconciler<T>(weak: Weak<SeatInner>) -> impl Fn(&T) {
    move |_| {
        if let Some(seat) = weak.upgrade() {
            GdkSeat(seat).reconcile();
        }
    }
}

impl GdkSeat {
    pub fn downgrade(&self) -> WeakGdkSeat {
        WeakGdkSeat(Rc::downgrade(&self.0))
    }

    pub fn new(
        manager: &GdkDeviceManager,
        id: u64,
        pointer: &GdkDevice,
        keyboard: &GdkDevice,
    ) -> Result<Self, GdkDeviceError> {
        manager.validate_member(pointer)?;
        manager.validate_member(keyboard)?;
        if id == 0
            || pointer.get_device_type() != GdkDeviceType::Master
            || keyboard.get_device_type() != GdkDeviceType::Master
            || pointer.get_source() == GdkInputSource::Keyboard
            || keyboard.get_source() != GdkInputSource::Keyboard
            || pointer.get_associated_device().as_ref() != Some(keyboard)
            || keyboard.get_associated_device().as_ref() != Some(pointer)
            || pointer.get_seat().is_some()
            || keyboard.get_seat().is_some()
        {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        let seat = Self(Rc::new(SeatInner {
            id,
            manager: manager.clone(),
            pointer: Rc::downgrade(&pointer.0),
            keyboard: Rc::downgrade(&keyboard.0),
            manager_handlers: RefCell::new(Vec::new()),
            members: RefCell::new(Vec::new()),
            tools: RefCell::new(Vec::new()),
            reconciling: Cell::new(false),
            pending: Cell::new(false),
            device_added: Signal::new(),
            device_removed: Signal::new(),
            tool_added: Signal::new(),
            tool_removed: Signal::new(),
        }));
        *seat.0.manager_handlers.borrow_mut() = vec![
            manager
                .0
                .added
                .connect_after(seat_reconciler(seat.downgrade().0)),
            manager
                .0
                .changed
                .connect_after(seat_reconciler(seat.downgrade().0)),
            manager
                .0
                .removed
                .connect_after(seat_reconciler(seat.downgrade().0)),
        ];
        seat.reconcile();
        Ok(seat)
    }

    pub fn id(&self) -> u64 {
        self.0.id
    }

    pub fn get_display(&self) -> GdkDisplay {
        self.0.manager.get_display()
    }

    pub fn get_pointer(&self) -> Option<GdkDevice> {
        self.0
            .pointer
            .upgrade()
            .map(GdkDevice)
            .filter(|device| !device.is_retired())
    }

    pub fn get_keyboard(&self) -> Option<GdkDevice> {
        self.0
            .keyboard
            .upgrade()
            .map(GdkDevice)
            .filter(|device| !device.is_retired())
    }

    // The default seat derives capabilities from slave admissions only; paired masters exist
    // without a slave.
    pub fn get_capabilities(&self) -> GdkSeatCapabilities {
        self.0
            .members
            .borrow()
            .iter()
            .filter_map(|member| member.capability)
            .fold(GdkSeatCapabilities::NONE, GdkSeatCapabilities::union)
    }

    pub fn get_slaves(&self, capabilities: GdkSeatCapabilities) -> Vec<GdkDevice> {
        let members = self.0.members.borrow();
        let matching = |keyboard: bool| {
            members
                .iter()
                .filter(move |member| {
                    member
                        .capability
                        .is_some_and(|capability| capabilities.contains(capability))
                        && (member.device.get_source() == GdkInputSource::Keyboard) == keyboard
                })
                .map(|member| member.device.clone())
        };
        // Pinned SeatDefault lists keyboards before pointers, each oldest-admitted first.
        matching(true).chain(matching(false)).collect()
    }

    /// Hex extension for source-specific pad enumeration. Pads remain POINTER
    /// in the GTK default-seat capability API; this does not add a fifth flag.
    pub fn get_tablet_pads(&self) -> Vec<GdkDevice> {
        self.0
            .members
            .borrow()
            .iter()
            .filter(|member| {
                member.capability.is_some()
                    && member.device.get_source() == GdkInputSource::TabletPad
            })
            .map(|member| member.device.clone())
            .collect()
    }

    pub fn connect_device_added(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.device_added.connect(callback)
    }

    pub fn connect_device_removed(&self, callback: impl Fn(&GdkDevice) + 'static) -> HandlerId {
        self.0.device_removed.connect(callback)
    }

    pub fn connect_tool_added(&self, callback: impl Fn(&GdkDeviceTool) + 'static) -> HandlerId {
        self.0.tool_added.connect(callback)
    }

    pub fn connect_tool_removed(&self, callback: impl Fn(&GdkDeviceTool) + 'static) -> HandlerId {
        self.0.tool_removed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.device_added.disconnect(handler)
            || self.0.device_removed.disconnect(handler)
            || self.0.tool_added.disconnect(handler)
            || self.0.tool_removed.disconnect(handler)
    }

    /// GDK's private gdk_seat_get_tool: the seat's tool with this serial and hardware ID.
    pub(crate) fn get_tool(&self, serial: u64, hardware_id: u64) -> Option<GdkDeviceTool> {
        self.0
            .tools
            .borrow()
            .iter()
            .find(|tool| tool.get_serial() == serial && tool.get_hardware_id() == hardware_id)
            .cloned()
    }

    /// Returns false when the tool is already known.
    pub fn add_tool(&self, tool: GdkDeviceTool) -> bool {
        let mut tools = self.0.tools.borrow_mut();
        if tools.iter().any(|current| current.same_object(&tool)) {
            return false;
        }
        tools.push(tool.clone());
        drop(tools);
        self.0.tool_added.emit(&tool);
        true
    }

    pub fn remove_tool(&self, tool: &GdkDeviceTool) -> Result<bool, GdkDeviceError> {
        let devices: Vec<_> = self
            .0
            .members
            .borrow()
            .iter()
            .filter(|member| {
                member
                    .device
                    .get_tool()
                    .is_some_and(|current| current.same_object(tool))
            })
            .map(|member| member.device.clone())
            .collect();
        for device in devices {
            device.update_tool(None)?;
        }
        let removed = {
            let mut tools = self.0.tools.borrow_mut();
            tools
                .iter()
                .position(|current| current.same_object(tool))
                .map(|index| tools.remove(index))
        };
        if let Some(tool) = &removed {
            self.0.tool_removed.emit(tool);
        }
        Ok(removed.is_some())
    }

    // Reentrant hierarchy changes during emission queue one more pass instead of nesting.
    fn reconcile(&self) {
        self.0.pending.set(true);
        if self.0.reconciling.replace(true) {
            return;
        }
        while self.0.pending.replace(false) {
            self.reconcile_once();
        }
        self.0.reconciling.set(false);
    }

    fn reconcile_once(&self) {
        let pointer = self.get_pointer();
        let keyboard = self.get_keyboard();
        let is_master = |device: &GdkDevice| {
            Some(device) == pointer.as_ref() || Some(device) == keyboard.as_ref()
        };
        let devices: Vec<GdkDevice> = self
            .0
            .manager
            .0
            .devices
            .borrow()
            .iter()
            .filter(|device| {
                !device.is_retired()
                    && (is_master(device)
                        || device
                            .get_associated_device()
                            .is_some_and(|master| is_master(&master)))
            })
            .cloned()
            .collect();
        let this = Rc::as_ptr(&self.0);
        let old = std::mem::take(&mut *self.0.members.borrow_mut());
        let mut members = Vec::new();
        let mut removed = Vec::new();
        let mut owner_changed = Vec::new();
        for member in old {
            if devices.contains(&member.device) {
                members.push(member);
                continue;
            }
            member.device.disconnect(member.tool_handler);
            if member.device.seat_owner_is(this) && member.device.set_seat_owner(None) {
                owner_changed.push(member.device.clone());
            }
            removed.push(member.device);
        }
        let added: Vec<GdkDevice> = devices
            .iter()
            .filter(|device| !members.iter().any(|member| &member.device == *device))
            .cloned()
            .collect();
        for device in &added {
            if device.set_seat_owner(Some(&self.0)) {
                owner_changed.push(device.clone());
            }
            members.push(SeatMember {
                device: device.clone(),
                capability: (device.get_device_type() == GdkDeviceType::Slave)
                    .then(|| seat_default_capability(device.get_source())),
                tool_handler: device.on_tool_changed(seat_reconciler(self.downgrade().0)),
            });
        }
        *self.0.members.borrow_mut() = members;
        for device in owner_changed {
            device.notify_property(GdkDeviceProperty::Seat);
        }
        let mut tools: Vec<GdkDeviceTool> = Vec::new();
        for tool in devices.iter().filter_map(GdkDevice::get_tool) {
            if !tools.iter().any(|existing| existing.same_object(&tool)) {
                tools.push(tool);
            }
        }
        for device in removed {
            self.0.device_removed.emit(&device);
        }
        for device in added {
            self.0.device_added.emit(&device);
        }
        for tool in tools {
            self.add_tool(tool);
        }
    }
}

impl Drop for SeatInner {
    fn drop(&mut self) {
        let this: *const SeatInner = self;
        for handler in self.manager_handlers.get_mut().drain(..) {
            self.manager.disconnect(handler);
        }
        for member in self.members.get_mut().drain(..) {
            member.device.disconnect(member.tool_handler);
            if member.device.seat_owner_is(this) {
                member.device.0.state.borrow_mut().seat_owner = None;
                member.device.notify_property(GdkDeviceProperty::Seat);
            }
            // GdkSeatDefault dispose announces every member, masters included.
            self.device_removed.emit(&member.device);
        }
    }
}

// The pinned GdkSeatDefault source classification, not a tablet capability inference; other
// non-keyboard/non-touchscreen sources (pen, eraser, cursor, pad) use POINTER.
fn seat_default_capability(source: GdkInputSource) -> GdkSeatCapabilities {
    match source {
        GdkInputSource::Keyboard => GdkSeatCapabilities::KEYBOARD,
        GdkInputSource::Touchscreen => GdkSeatCapabilities::TOUCH,
        _ => GdkSeatCapabilities::POINTER,
    }
}

impl GdkDevice {
    pub(crate) fn bind_native_queries(
        &self,
        display: &GdkNativeDisplay,
    ) -> Result<(), GdkDeviceError> {
        self.ensure_live()?;
        if self.get_display() != display.identity()
            || *self != display.native_core_pointer() && *self != display.native_core_keyboard()
        {
            return Err(GdkDeviceError::ForeignDevice);
        }
        *self.0.native_queries.borrow_mut() = Some(display.downgrade());
        Ok(())
    }

    /// Integer root position of this pointer for a drag started from the window.
    pub(crate) async fn query_drag_position(
        &self,
        window: &GdkWindow,
    ) -> Result<(i32, i32), GdkDeviceQueryError> {
        window.ensure_native()?;
        if window.get_display() != self.get_display() {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        let position = self
            .query_position_on(Some(window.native_display()))
            .await?;
        Ok((
            rounded_coordinate(position.x)?,
            rounded_coordinate(position.y)?,
        ))
    }

    // Native slaves query their master while grabbed; supplied backends answer for themselves.
    fn query_master(&self) -> Result<GdkDevice, GdkDeviceQueryError> {
        self.ensure_pointer()?;
        if self.get_device_type() != GdkDeviceType::Slave {
            return Ok(self.clone());
        }
        if !self
            .0
            .display
            .device_is_grabbed(self)
            .map_err(GdkDeviceError::from)?
        {
            return Err(GdkDeviceError::SlaveNotGrabbed.into());
        }
        if self.0.backend.is_some() {
            return Ok(self.clone());
        }
        let master = self
            .get_associated_device()
            .filter(|master| {
                master.get_device_type() == GdkDeviceType::Master
                    && master.get_display() == self.get_display()
            })
            .ok_or(GdkDeviceError::InvalidHierarchy)?;
        master.ensure_pointer()?;
        Ok(master)
    }

    async fn query_position_on(
        &self,
        windows: Option<GdkWindowDisplay>,
    ) -> Result<GdkDevicePosition, GdkDeviceQueryError> {
        let queried = self.query_master()?;
        if queried.0.backend.is_some() {
            return Ok(queried.backend_position()?);
        }
        let source = queried
            .seat_native_source()?
            .ok_or(GdkDeviceQueryError::Unbound)?;
        let windows = match windows {
            Some(windows) => windows,
            None => GdkWindowDisplay::from_native(&source.display)?,
        };
        if !source.pointer
            || windows.display() != source.display.identity()
            || !source
                .display
                .worker()
                .shares_connection_with(&windows.worker())
        {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        for index in 0..source.display.get_n_screens() {
            let screen = source
                .display
                .get_screen(index)
                .ok_or(GdkDeviceQueryError::Stale)?;
            let root = screen.get_root_window();
            let pointer = queried.query_screen_pointer(&windows, root).await?;
            let (observed_root, same_screen, x, y) = pointer
                .root_position()
                .ok_or(GdkDeviceQueryError::InvalidObservation)?;
            if same_screen && observed_root == root {
                let scale = screen.get_root_scale_factor();
                let (x, y) = (unscaled(x, scale), unscaled(y, scale));
                if !finite_pair(x, y) {
                    return Err(GdkDeviceQueryError::InvalidObservation);
                }
                return Ok(GdkDevicePosition {
                    screen: screen.identity(),
                    x,
                    y,
                });
            }
        }
        Err(GdkDeviceQueryError::InvalidObservation)
    }

    // GTK's untrusted-client fallback: when the pointer is not on this root's screen, query
    // through a temporary 1x1 InputOnly child of that root.
    async fn query_screen_pointer(
        &self,
        windows: &GdkWindowDisplay,
        root: X11PeerWindow,
    ) -> Result<NativePointer, GdkDeviceQueryError> {
        let pointer = self.query_pointer_once(root).await?;
        if pointer
            .root_position()
            .is_some_and(|(_, same_screen, _, _)| same_screen)
        {
            return Ok(pointer);
        }
        let geometry = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let events = crate::x11::X11EventMask::from_bits(0).expect("empty pointer query mask");
        let window = windows
            .create_input_only_with_policy(root, geometry, events, Default::default(), false)
            .await?;
        let pointer = match window.get_geometry().await {
            Ok(geometry) => self.query_pointer_once(geometry.native.window).await,
            Err(error) => Err(error.into()),
        };
        drop(window.destroy_queued());
        let pointer = pointer?;
        if pointer.root_position().is_none() {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        Ok(pointer)
    }

    async fn query_pointer_once(
        &self,
        window: X11PeerWindow,
    ) -> Result<NativePointer, GdkDeviceQueryError> {
        if self.core_input_authority() {
            let display = self.native_query_source()?;
            Ok(NativePointer::Core(
                display.query_peer_pointer(window).await?,
            ))
        } else {
            Ok(NativePointer::Xi2(
                self.query_adopted_pointer(window).await?,
            ))
        }
    }

    /// The bound native display of this original core pointer.
    pub(crate) fn native_query_source(&self) -> Result<GdkNativeDisplay, GdkDeviceQueryError> {
        self.ensure_pointer()?;
        if !self.core_pair_authority() {
            return Err(GdkDeviceQueryError::UnsupportedDevice);
        }
        let display = self
            .0
            .native_queries
            .borrow()
            .as_ref()
            .and_then(|display| display.upgrade())
            .ok_or(GdkDeviceQueryError::Unbound)?;
        if display.is_closed() || display.identity() != self.get_display() {
            return Err(GdkDeviceQueryError::Stale);
        }
        if display.native_core_pointer() != *self {
            return Err(GdkDeviceQueryError::UnsupportedDevice);
        }
        Ok(display)
    }

    /// Backend positions use the screen root logical space; X/Y axes the window space; core
    /// coordinates convert from physical units here. No cached position stands in.
    pub(crate) async fn query_crossing_position(
        &self,
        window: &GdkWindow,
        screen: &GdkScreen,
        root: &GdkDeviceWindow,
        root_scale: crate::scaling::ScaleFactor,
    ) -> Result<GdkDeviceCrossingPosition, GdkDeviceQueryError> {
        self.ensure_pointer()?;
        if window.get_display() != self.get_display()
            || screen.display() != &self.0.display
            || root.display() != &self.0.display
            || window.is_destroyed()
        {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        if self.0.backend.is_some() {
            let position = self.get_position_double()?;
            if &position.screen != screen {
                return Err(GdkDeviceQueryError::InvalidObservation);
            }
            let identity =
                GdkDeviceWindow::new(&self.0.display, u64::from(window.native_window().id()))?;
            let state = self.get_state(&identity)?;
            let axis = |use_| {
                self.get_axis(&state.axes, use_)?
                    .ok_or(GdkDeviceQueryError::InvalidObservation)
            };
            return Ok(GdkDeviceCrossingPosition {
                x: axis(GdkAxisUse::X)?,
                y: axis(GdkAxisUse::Y)?,
                root_x: position.x,
                root_y: position.y,
            });
        }
        let display = self.native_query_source()?;
        let native_screen = (0..display.get_n_screens())
            .filter_map(|index| display.get_screen(index))
            .find(|candidate| candidate.identity() == *screen)
            .ok_or(GdkDeviceQueryError::InvalidObservation)?;
        if u64::from(native_screen.get_root_window().id()) != root.native_id()
            || native_screen.get_root_scale_factor() != root_scale
        {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        let pointer = window.get_device_position_double(self).await?.pointer;
        if !pointer.same_screen
            || pointer
                .root
                .is_none_or(|observed| u64::from(observed.id()) != root.native_id())
        {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        let position = GdkDeviceCrossingPosition {
            x: pointer.x,
            y: pointer.y,
            root_x: unscaled(pointer.root_x, root_scale),
            root_y: unscaled(pointer.root_y, root_scale),
        };
        if !finite_pair(position.x, position.y) || !finite_pair(position.root_x, position.root_y) {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        Ok(position)
    }

    pub async fn query_position_double(&self) -> Result<GdkDevicePosition, GdkDeviceQueryError> {
        self.query_position_on(None).await
    }

    pub async fn query_position(&self) -> Result<(GdkScreen, i32, i32), GdkDeviceQueryError> {
        let position = self.query_position_double().await?;
        Ok((
            position.screen,
            rounded_coordinate(position.x)?,
            rounded_coordinate(position.y)?,
        ))
    }

    pub async fn query_window_pointer(
        &self,
        window: &GdkWindow,
    ) -> Result<GdkDeviceWindowPointer, GdkDeviceQueryError> {
        self.ensure_pointer()?;
        if window.get_display() != self.get_display() {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        window.ensure_native()?;
        let scale = window.get_scale_factor();
        let master = self.query_master()?;
        let pointer = if master.0.backend.is_some() {
            let identity =
                GdkDeviceWindow::new(&self.0.display, u64::from(window.native_window().id()))?;
            let state = master.get_state(&identity)?;
            let position = master.backend_position()?;
            let axis = |use_| {
                master
                    .get_axis(&state.axes, use_)?
                    .ok_or(GdkDeviceQueryError::InvalidObservation)
            };
            let (x, y) = (axis(GdkAxisUse::X)?, axis(GdkAxisUse::Y)?);
            let screen = window.get_screen().await?;
            let desktop = window
                .native_display()
                .native_desktop()
                .ok_or(GdkDeviceQueryError::Unbound)?;
            let same_screen = desktop
                .screen_numbered(position.screen.number())
                .is_some_and(|candidate| candidate.get_root_window().id() == screen.root);
            GdkDeviceWindowPointer {
                x,
                y,
                root_x: position.x,
                root_y: position.y,
                root: None,
                child: None,
                same_screen,
                modifiers: state.modifiers,
                request_sequence: None,
            }
        } else {
            let source = master
                .seat_native_source()?
                .ok_or(GdkDeviceQueryError::Unbound)?;
            if !source.pointer
                || !source
                    .display
                    .worker()
                    .shares_connection_with(&window.native_display().worker())
            {
                return Err(GdkDeviceError::ForeignDevice.into());
            }
            let geometry = window.get_geometry().await?;
            match master.query_pointer_once(geometry.native.window).await? {
                NativePointer::Core(pointer) => GdkDeviceWindowPointer {
                    x: scale.physical_to_logical(i64::from(pointer.x)),
                    y: scale.physical_to_logical(i64::from(pointer.y)),
                    root_x: f64::from(pointer.root_x),
                    root_y: f64::from(pointer.root_y),
                    root: Some(pointer.root),
                    child: pointer.child,
                    same_screen: pointer.same_screen,
                    modifiers: u32::from(pointer.modifiers),
                    request_sequence: Some(pointer.request.sequence),
                },
                NativePointer::Xi2(report) => {
                    let value = &report.observation;
                    GdkDeviceWindowPointer {
                        x: unscaled(value.window_x.to_f64(), scale),
                        y: unscaled(value.window_y.to_f64(), scale),
                        root_x: value.root_x.to_f64(),
                        root_y: value.root_y.to_f64(),
                        root: Some(value.root),
                        child: value.child,
                        same_screen: value.same_screen,
                        modifiers: report.modifiers,
                        request_sequence: None,
                    }
                }
            }
        };
        if !finite_pair(pointer.x, pointer.y) || !finite_pair(pointer.root_x, pointer.root_y) {
            return Err(GdkDeviceQueryError::InvalidObservation);
        }
        Ok(pointer)
    }

    /// Core axes are window x/y; XI2 devices translate current valuators as GDK does (zero-width
    /// non-positional ranges, a GDK division by zero, are refused). Modifiers: pointer query.
    pub async fn query_state(
        &self,
        window: &GdkWindow,
    ) -> Result<GdkDeviceState, GdkDeviceQueryError> {
        self.ensure_pointer()?;
        let display = self.native_display()?;
        if window.get_display() != display.identity() {
            return Err(GdkDeviceQueryError::UnsupportedDevice);
        }
        let pointer = window.get_device_position_double(self).await?.pointer;
        let native = self.state().native.clone();
        let axes = match native {
            None => vec![pointer.x, pointer.y],
            Some(details) => {
                self.translated_valuators(&display, &details, window)
                    .await?
            }
        };
        self.validate_values(&axes)?;
        Ok(GdkDeviceState {
            axes,
            modifiers: pointer.modifiers,
        })
    }

    // GDK XI2 get_state: X, Y and ignored axes use window translation in window mode, otherwise
    // screen translation against the logical screen size; others map onto the normalized range.
    async fn translated_valuators(
        &self,
        display: &GdkNativeDisplay,
        details: &X11InputDetails,
        window: &GdkWindow,
    ) -> Result<Vec<f64>, GdkDeviceQueryError> {
        let description = display.query_input_description(details.id).await?;
        let device = description
            .observation
            .device()
            .ok_or(GdkDeviceQueryError::InvalidObservation)?;
        let values: Vec<f64> = device
            .classes
            .iter()
            .filter_map(|class| match class {
                crate::x11::input::X11InputClass::Valuator { value, .. } => Some(value.to_f64()),
                _ => None,
            })
            .collect();
        let axes = self.state().descriptor.axes.clone();
        let mode = self.get_mode();
        let geometry = window.get_geometry().await?;
        let screen = window.get_screen().await?;
        let scale = window.get_scale_factor();
        let screen_logical = [
            scale.physical_to_logical(i64::from(screen.width)),
            scale.physical_to_logical(i64::from(screen.height)),
        ];
        let origin = if mode != GdkInputMode::Window {
            let origin = window.get_origin().await?;
            [
                scale
                    .physical_to_logical(i64::from(origin.native_x))
                    .trunc(),
                scale
                    .physical_to_logical(i64::from(origin.native_y))
                    .trunc(),
            ]
        } else {
            [0.0, 0.0]
        };
        let mut translated = vec![0.0; axes.len()];
        for (index, value) in values.into_iter().enumerate().take(axes.len()) {
            let axis = &axes[index];
            let result = match axis.use_ {
                GdkAxisUse::X | GdkAxisUse::Y | GdkAxisUse::Ignore => match mode {
                    GdkInputMode::Window => window_axis_coordinate(
                        &axes,
                        index,
                        value,
                        [geometry.width, geometry.height],
                        screen_logical,
                    ),
                    GdkInputMode::Screen | GdkInputMode::Disabled => {
                        screen_axis_coordinate(axis, value, origin, screen_logical)
                    }
                },
                _ => {
                    let [low, high] = axis.normalized_range();
                    let width = axis.maximum - axis.minimum;
                    Some((high * (value - axis.minimum) + low * (axis.maximum - value)) / width)
                }
            };
            if let Some(result) = result {
                translated[index] = result;
            }
        }
        Ok(translated)
    }

    /// GDK window_at_position: walk the child chain from the default (or pointer's) root to a
    /// toolkit leaf; without a server grab a moved pointer, seen by a root re-query, repeats it.
    pub async fn query_window_at_position_double(
        &self,
        windows: &GdkWindowDisplay,
    ) -> Result<Option<GdkDeviceWindowPosition>, GdkDeviceQueryError> {
        let queried = self.query_master()?;
        let display = queried.native_display()?;
        if windows.display() != display.identity() {
            return Err(GdkDeviceQueryError::UnsupportedDevice);
        }
        let default_root = display.get_default_screen().get_root_window();
        for _ in 0..WINDOW_AT_POSITION_ATTEMPTS {
            if let Some(found) = queried
                .walk_pointer_chain(&display, windows, default_root)
                .await?
            {
                return Ok(found);
            }
        }
        Err(GdkDeviceQueryError::Stale)
    }

    // One walk; None when the pointer moved during it.
    async fn walk_pointer_chain(
        &self,
        display: &GdkNativeDisplay,
        windows: &GdkWindowDisplay,
        default_root: X11PeerWindow,
    ) -> Result<Option<Option<GdkDeviceWindowPosition>>, GdkDeviceQueryError> {
        let root = self.query_pointer_once(default_root).await?;
        let observed = root
            .root_position()
            .ok_or(GdkDeviceQueryError::InvalidObservation)?;
        let first = if observed.0 == default_root {
            root.child()
        } else {
            Some(observed.0)
        };
        let Some(mut current) = first else {
            return Ok(Some(None));
        };
        let mut seen = Vec::new();
        let leaf = loop {
            if seen.contains(&current.id()) {
                return Err(GdkDeviceQueryError::InvalidObservation);
            }
            seen.push(current.id());
            let pointer = self.query_pointer_once(current).await?;
            match pointer.child() {
                Some(next) => current = next,
                None => break pointer,
            }
        };
        let confirmation = self.query_pointer_once(default_root).await?;
        if confirmation.root_position() != Some(observed) || confirmation.child() != root.child() {
            return Ok(None);
        }
        let Some(window) = windows.lookup_native_window(current.id()) else {
            return Ok(Some(None));
        };
        let scale = window.get_scale_factor();
        let (x, y) = leaf.window_position();
        Ok(Some(Some(GdkDeviceWindowPosition {
            window: GdkDeviceWindow::new(
                &display.identity(),
                u64::from(window.native_window().id()),
            )?,
            x: unscaled(x, scale),
            y: unscaled(y, scale),
        })))
    }

    pub async fn query_window_at_position(
        &self,
        windows: &GdkWindowDisplay,
    ) -> Result<Option<(GdkDeviceWindow, i32, i32)>, GdkDeviceQueryError> {
        let Some(position) = self.query_window_at_position_double(windows).await? else {
            return Ok(None);
        };
        Ok(Some((
            position.window,
            rounded_coordinate(position.x)?,
            rounded_coordinate(position.y)?,
        )))
    }

    pub async fn query_history(
        &self,
        window: &GdkWindow,
        start: u32,
        stop: u32,
    ) -> Result<Vec<GdkDeviceTimeCoord>, GdkDeviceQueryError> {
        let display = self.native_query_source()?;
        if window.get_display() != display.identity() {
            return Err(GdkDeviceQueryError::UnsupportedDevice);
        }
        let scale = window.get_scale_factor();
        let geometry = window.get_geometry().await?;
        let history = window.get_motion_history(start, stop).await?;
        // GDK keeps only samples whose truncated logical position lies inside the window.
        let inside = |physical: i16, extent: f64| {
            let logical = scale.physical_to_logical(i64::from(physical)).trunc();
            logical >= 0.0 && logical < extent
        };
        history
            .events
            .into_iter()
            .filter(|event| inside(event.x, geometry.width) && inside(event.y, geometry.height))
            .map(|event| {
                let axes = vec![
                    scale.physical_to_logical(i64::from(event.x)),
                    scale.physical_to_logical(i64::from(event.y)),
                ];
                self.validate_values(&axes)?;
                Ok(GdkDeviceTimeCoord {
                    time: event.time,
                    axes,
                })
            })
            .collect()
    }

    /// Core WarpPointer of the original core pointer; returns the sent request.
    pub async fn warp_native(
        &self,
        screen: &GdkNativeScreen,
        x: i32,
        y: i32,
    ) -> Result<X11Request, GdkDeviceQueryError> {
        let display = self.native_query_source()?;
        let index = (0..display.get_n_screens())
            .find(|index| {
                display.get_screen(*index).is_some_and(|candidate| {
                    candidate.identity() == screen.identity()
                        && candidate.get_root_window() == screen.get_root_window()
                })
            })
            .ok_or(GdkDeviceQueryError::UnsupportedDevice)?;
        let scale = screen.get_root_scale_factor();
        // The scaled position is rounded, then truncated to the 16-bit wire field as in Xlib.
        let physical = |value: i32| {
            (f64::from(value) * f64::from(scale.numerator()) / f64::from(scale.denominator()))
                .round() as i64 as i16
        };
        Ok(display
            .warp_pointer(index, physical(x), physical(y))
            .await?)
    }

    fn window_backend(
        &self,
        window: &GdkWindow,
    ) -> Result<Rc<dyn GdkDeviceBackend>, GdkDeviceError> {
        self.ensure_live()?;
        if window.get_display() != self.get_display() {
            return Err(GdkDeviceError::ForeignDevice);
        }
        if window.is_destroyed() {
            return Err(GdkDeviceError::StaleObservation);
        }
        self.backend()
    }

    pub(crate) fn select_window_events_backend(
        &self,
        window: &GdkWindow,
        events: crate::gdk_event::GdkEventMask,
    ) -> Result<(), GdkDeviceError> {
        self.window_backend(window)?
            .select_window_events(self, window, events)
    }

    pub(crate) fn set_window_cursor_backend(
        &self,
        window: &GdkWindow,
        cursor: Option<&GdkCursor>,
    ) -> Result<(), GdkDeviceError> {
        self.window_backend(window)?
            .set_window_cursor(self, window, cursor)
    }
}

impl GdkDevice {
    /// GDK XI2 translate_axes over logical window/screen sizes: set valuators translate by use and
    /// mode, unset ones repeat the stored last values; the result becomes the new last values.
    pub(crate) fn translate_event_axes(
        &self,
        valuators: &[Option<f64>],
        position: [f64; 2],
        window: [f64; 2],
        screen: [f64; 2],
    ) -> Vec<f64> {
        let axes = self.state().descriptor.axes.clone();
        let mode = self.get_mode();
        let last = self.state().last_axes.clone();
        let mut values = vec![0.0; axes.len()];
        for (index, value) in values.iter_mut().enumerate() {
            let Some(raw) = valuators.get(index).copied().flatten() else {
                *value = last.get(index).copied().unwrap_or(0.0);
                continue;
            };
            let axis = &axes[index];
            *value = match axis.use_ {
                GdkAxisUse::X | GdkAxisUse::Y if mode == GdkInputMode::Window => {
                    window_axis_coordinate(&axes, index, raw, window, screen).unwrap_or(0.0)
                }
                GdkAxisUse::X => position[0],
                GdkAxisUse::Y => position[1],
                _ => {
                    let [low, high] = axis.normalized_range();
                    let width = axis.maximum - axis.minimum;
                    if width == 0.0 {
                        0.0
                    } else {
                        (high * (raw - axis.minimum) + low * (axis.maximum - raw)) / width
                    }
                }
            };
        }
        self.0.state.borrow_mut().last_axes = values.clone();
        values
    }

    /// _gdk_x11_device_xi2_get_scroll_delta: the direction and increment-scaled delta of an XI2
    /// scroll valuator; the first value after a reset only records the position (delta 0).
    fn scroll_valuator_delta(&self, number: u16, value: f64) -> Option<(bool, f64)> {
        use crate::x11::input::X11InputClass;
        let (horizontal, increment) = {
            let state = self.state();
            state
                .native
                .as_ref()?
                .device()?
                .classes
                .iter()
                .find_map(|class| match class {
                    X11InputClass::Scroll {
                        number: scroll,
                        horizontal,
                        increment,
                        ..
                    } if *scroll == number => Some((*horizontal, increment.to_f64())),
                    _ => None,
                })?
        };
        let mut state = self.0.state.borrow_mut();
        let delta = match state
            .scroll_last
            .iter_mut()
            .find(|(scroll, _)| *scroll == number)
        {
            Some((_, last)) => {
                let delta = if increment == 0.0 {
                    0.0
                } else {
                    (value - *last) / increment
                };
                *last = value;
                delta
            }
            None => {
                state.scroll_last.push((number, value));
                0.0
            }
        };
        Some((horizontal, delta))
    }

    /// GDK scroll_valuators_changed over this source device's XI2 valuators (indexed by number):
    /// the smooth deltas when at least one set valuator is a scroll valuator.
    pub(crate) fn scroll_valuators_changed(&self, valuators: &[Option<f64>]) -> Option<[f64; 2]> {
        use crate::x11::input::X11InputClass;
        let count = self.state().native.as_ref().map_or(0, |native| {
            native.device().map_or(0, |device| {
                device
                    .classes
                    .iter()
                    .filter(|class| matches!(class, X11InputClass::Valuator { .. }))
                    .count()
            })
        });
        let mut deltas = None;
        for (number, value) in valuators.iter().enumerate().take(count) {
            let (Some(value), Ok(number)) = (value, u16::try_from(number)) else {
                continue;
            };
            if let Some((horizontal, delta)) = self.scroll_valuator_delta(number, *value) {
                let slot = deltas.get_or_insert([0.0; 2]);
                slot[usize::from(!horizontal)] = delta;
            }
        }
        deltas
    }

    /// _gdk_device_xi2_reset_scroll_valuators: the next scroll valuator values are new origins.
    pub(crate) fn reset_scroll_valuators(&self) {
        self.0.state.borrow_mut().scroll_last.clear();
    }
}

/// Classification of one native XI2 description: axes name only native number/use; ranges and
/// labels stay in the details.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkNativeAxisUse {
    pub number: u16,
    pub use_: GdkAxisUse,
}

#[derive(Debug)]
pub struct GdkNativeInputClassification {
    pub source: GdkInputSource,
    pub device_type: GdkDeviceType,
    pub mode: GdkInputMode,
    pub has_cursor: bool,
    pub num_touches: u32,
    pub vendor_id: Option<String>,
    pub product_id: Option<String>,
    pub axes: Vec<GdkNativeAxisUse>,
}

const NATIVE_TAPPING_ITEMS: u32 = 1;
const NATIVE_PRODUCT_ITEMS: u32 = 2;
const NATIVE_PRODUCT_UNIT_BYTES: usize = std::mem::size_of::<u32>();
const NATIVE_AXIS_LABELS: &[(&[u8], GdkAxisUse)] = &[
    (b"Abs X", GdkAxisUse::X),
    (b"Abs Y", GdkAxisUse::Y),
    (b"Abs Pressure", GdkAxisUse::Pressure),
    (b"Abs Tilt X", GdkAxisUse::XTilt),
    (b"Abs Tilt Y", GdkAxisUse::YTilt),
    (b"Abs Wheel", GdkAxisUse::Wheel),
];

// Native device names end at the first NUL byte.
fn native_device_name(device: &crate::x11::input::X11InputDevice) -> &[u8] {
    device
        .name
        .split(|byte| *byte == 0)
        .next()
        .unwrap_or_default()
}

pub(crate) fn classify_native_input(
    details: &X11InputDetails,
) -> Result<GdkNativeInputClassification, GdkDeviceError> {
    use crate::x11::input::X11InputClass;
    let device = details
        .device()
        .ok_or(GdkDeviceError::InvalidBackendObservation)?;
    let mut axes = Vec::new();
    let mut absolute_x = false;
    let mut absolute_y = false;
    for class in &device.classes {
        if let X11InputClass::Valuator {
            number,
            label,
            absolute,
            ..
        } = class
        {
            let name = if *label == 0 {
                None
            } else {
                Some(
                    details
                        .labels
                        .iter()
                        .find(|known| known.atom == *label)
                        .ok_or(GdkDeviceError::InvalidBackendObservation)?
                        .name
                        .as_bytes(),
                )
            };
            let use_ = NATIVE_AXIS_LABELS
                .iter()
                .find(|(known, _)| name == Some(*known))
                .map_or(GdkAxisUse::Ignore, |(_, use_)| *use_);
            absolute_x |= *absolute && use_ == GdkAxisUse::X;
            absolute_y |= *absolute && use_ == GdkAxisUse::Y;
            axes.push(GdkNativeAxisUse {
                number: *number,
                use_,
            });
        }
    }
    let keyboard = matches!(
        device.use_,
        X11InputDeviceUse::MasterKeyboard | X11InputDeviceUse::SlaveKeyboard
    );
    let touch = (device.use_ == X11InputDeviceUse::SlavePointer)
        .then(|| {
            device.classes.iter().find_map(|class| match class {
                X11InputClass::Touch {
                    direct, touches, ..
                } if *touches > 0 => Some((
                    if *direct {
                        GdkInputSource::Touchscreen
                    } else {
                        GdkInputSource::Touchpad
                    },
                    u32::from(*touches),
                )),
                _ => None,
            })
        })
        .flatten();
    let mut num_touches = 0;
    let source = if keyboard {
        GdkInputSource::Keyboard
    } else if details
        .tapping
        .integer_data(u8::BITS as u8, NATIVE_TAPPING_ITEMS)
        .is_some()
    {
        // GTK tests property type/length, not the tapping property's value.
        GdkInputSource::Touchpad
    } else if let Some((source, touches)) = touch {
        num_touches = touches;
        source
    } else {
        let name = native_device_name(device);
        let contains = |needle: &[u8]| {
            name.windows(needle.len())
                .any(|part| part.eq_ignore_ascii_case(needle))
        };
        if contains(b"eraser") {
            GdkInputSource::Eraser
        } else if contains(b"cursor") {
            GdkInputSource::Cursor
        } else if contains(b" pad") {
            GdkInputSource::TabletPad
        } else if contains(b"wacom") || contains(b"pen") || contains(b"stylus") {
            GdkInputSource::Pen
        } else if !contains(b"mouse")
            && !contains(b"pointer")
            && !contains(b"qemu usb tablet")
            && !contains(b"spice vdagent tablet")
            && !contains(b"virtualbox usb tablet")
            && absolute_x
            && absolute_y
        {
            GdkInputSource::Touchscreen
        } else if contains(b"trackpoint") || contains(b"dualpoint stick") {
            GdkInputSource::Trackpoint
        } else {
            GdkInputSource::Mouse
        }
    };
    let (device_type, mode) = match device.use_ {
        X11InputDeviceUse::MasterPointer | X11InputDeviceUse::MasterKeyboard => {
            (GdkDeviceType::Master, GdkInputMode::Screen)
        }
        X11InputDeviceUse::SlavePointer | X11InputDeviceUse::SlaveKeyboard => {
            (GdkDeviceType::Slave, GdkInputMode::Disabled)
        }
        X11InputDeviceUse::Floating => (GdkDeviceType::Floating, GdkInputMode::Disabled),
    };
    let ids = (device_type != GdkDeviceType::Master)
        .then(|| {
            details
                .product
                .integer_data(u32::BITS as u8, NATIVE_PRODUCT_ITEMS)
        })
        .flatten()
        .map(|data| {
            let word = |bytes: &[u8]| {
                let value = u32::from_le_bytes(bytes.try_into().expect("validated product word"));
                format!("{value:04x}")
            };
            (
                word(&data[..NATIVE_PRODUCT_UNIT_BYTES]),
                word(&data[NATIVE_PRODUCT_UNIT_BYTES..]),
            )
        });
    let (vendor_id, product_id) = ids.unzip();
    Ok(GdkNativeInputClassification {
        source,
        device_type,
        mode,
        has_cursor: device.use_ == X11InputDeviceUse::MasterPointer,
        num_touches,
        vendor_id,
        product_id,
        axes,
    })
}

const NATIVE_INPUT_GROUP_SHIFT: u32 = 13;

// GTK's XI2 state: effective mods and group (libXi computes both as base | latched | locked,
// the server leaves them unset) and buttons 1-3; raw masks stay in the observation.
pub(crate) fn native_input_modifier_state(pointer: &crate::x11::input::X11InputPointer) -> u32 {
    let (mods, group) = (&pointer.modifiers, &pointer.group);
    let mut state = mods.base | mods.latched | mods.locked;
    for (index, mask) in [
        crate::gdk_event::GDK_BUTTON1_MASK,
        crate::gdk_event::GDK_BUTTON2_MASK,
        crate::gdk_event::GDK_BUTTON3_MASK,
    ]
    .into_iter()
    .enumerate()
    {
        let button = index + 1;
        let byte = button / u8::BITS as usize;
        let bit = button % u8::BITS as usize;
        if pointer
            .buttons
            .get(byte)
            .is_some_and(|value| value & (1 << bit) != 0)
        {
            state |= mask;
        }
    }
    let group = group.base | group.latched | group.locked;
    state | (u32::from(group) << NATIVE_INPUT_GROUP_SHIFT)
}

// Convert native class order into the canonical descriptor using the display core-label atom table;
// imports may append names but never replace it.
pub(crate) fn native_device_descriptor(
    details: &X11InputDetails,
    classification: &GdkNativeInputClassification,
    atoms: &mut crate::gdk_values::GdkAtomTable,
) -> Result<GdkDeviceDescriptor, GdkDeviceError> {
    use crate::x11::input::X11InputClass;
    let device = details
        .device()
        .ok_or(GdkDeviceError::InvalidBackendObservation)?;
    let name =
        std::str::from_utf8(native_device_name(device)).map_err(|_| GdkDeviceError::InvalidName)?;
    let mut descriptor = GdkDeviceDescriptor {
        name: name.to_owned(),
        device_type: classification.device_type,
        source: classification.source,
        mode: classification.mode,
        has_cursor: classification.has_cursor,
        vendor_id: classification.vendor_id.clone(),
        product_id: classification.product_id.clone(),
        num_touches: classification.num_touches,
        axes: Vec::new(),
        keys: Vec::new(),
        pad: None,
    };
    let mut classified = classification.axes.iter();
    for class in &device.classes {
        match class {
            X11InputClass::Keys { keycodes, .. } => {
                descriptor.keys = keycodes
                    .iter()
                    .map(|keycode| GdkDeviceKey {
                        keyval: *keycode,
                        modifiers: 0,
                    })
                    .collect();
            }
            X11InputClass::Valuator {
                number,
                label,
                minimum,
                maximum,
                resolution,
                ..
            } => {
                let axis = classified
                    .next()
                    .filter(|axis| axis.number == *number)
                    .ok_or(GdkDeviceError::InvalidBackendObservation)?;
                let label = if *label == 0 {
                    None
                } else {
                    let observed = details
                        .labels
                        .iter()
                        .find(|observed| observed.atom == *label)
                        .ok_or(GdkDeviceError::InvalidBackendObservation)?;
                    let name = std::str::from_utf8(observed.name.as_bytes())
                        .map_err(|_| GdkDeviceError::InvalidName)?;
                    Some(atoms.intern(name, false).map_err(GdkDeviceError::Atom)?)
                };
                descriptor.axes.push(GdkDeviceAxis {
                    label,
                    use_: axis.use_,
                    minimum: minimum.to_f64(),
                    maximum: maximum.to_f64(),
                    resolution: f64::from(*resolution),
                });
            }
            _ => {}
        }
    }
    if classified.next().is_some() {
        return Err(GdkDeviceError::InvalidBackendObservation);
    }
    validate_descriptor(&descriptor)?;
    Ok(descriptor)
}

// The client pointer and its paired keyboard from one native inventory.
fn native_client_pair(
    inventory: &crate::x11::input::X11InputDiscovery,
) -> Result<
    (
        &crate::x11::input::X11InputDevice,
        &crate::x11::input::X11InputDevice,
    ),
    GdkDeviceError,
> {
    let find = |id| {
        inventory
            .devices
            .iter()
            .find(|device| Some(device.id) == id)
            .ok_or(GdkDeviceError::InvalidHierarchy)
    };
    let pointer = find(inventory.client_pointer)?;
    let keyboard = find(pointer.attachment)?;
    if pointer.use_ != X11InputDeviceUse::MasterPointer
        || keyboard.use_ != X11InputDeviceUse::MasterKeyboard
        || keyboard.attachment != Some(pointer.id)
        || !pointer.enabled
        || !keyboard.enabled
    {
        return Err(GdkDeviceError::InvalidHierarchy);
    }
    Ok((pointer, keyboard))
}

const NATIVE_SLAVE_ATTACHED: u32 = 1 << 4;
const NATIVE_SLAVE_DETACHED: u32 = 1 << 5;
const NATIVE_DEVICE_ENABLED: u32 = 1 << 6;
const NATIVE_DEVICE_DISABLED: u32 = 1 << 7;

/// One XI_HierarchyChanged info entry: the raw device ID and its XI hierarchy change flags.
#[derive(Clone, Copy, Debug)]
pub struct GdkNativeHierarchyChange {
    pub device: u16,
    pub flags: u32,
}

const NATIVE_CORE_PROPERTIES: [GdkDeviceProperty; 10] = [
    GdkDeviceProperty::Name,
    GdkDeviceProperty::Type,
    GdkDeviceProperty::InputSource,
    GdkDeviceProperty::InputMode,
    GdkDeviceProperty::HasCursor,
    GdkDeviceProperty::VendorId,
    GdkDeviceProperty::ProductId,
    GdkDeviceProperty::NumTouches,
    GdkDeviceProperty::NAxes,
    GdkDeviceProperty::Axes,
];

impl GdkDeviceManager {
    // After disable_multidevice the program keeps the core pointer and keyboard only, so no
    // XI2 device is admitted or adopted.
    fn multidevice_display(&self) -> Result<GdkNativeDisplay, GdkDeviceError> {
        let display = self.native_display()?;
        if display.program().snapshot().core_devices_only {
            return Err(GdkDeviceError::Unsupported);
        }
        Ok(display)
    }

    pub(crate) fn native_device_by_value(&self, id: u16) -> Option<GdkDevice> {
        self.0
            .devices
            .borrow()
            .iter()
            .find(|device| {
                !device.is_retired()
                    && device
                        .get_native_input_id()
                        .is_some_and(|native| native.value() == id)
            })
            .cloned()
    }

    /// The device of an XI2 event: an admitted device, or the core pair for the ClientPointer
    /// master pair it stands for (GDK's client pointer is that master pair).
    pub(crate) fn event_device_by_value(&self, id: u16) -> Option<GdkDevice> {
        if let Some(device) = self.native_device_by_value(id) {
            return Some(device);
        }
        let masters = self.0.client_masters.get()?;
        let display = self.native_display().ok()?;
        let core = if id == masters[0].value() {
            display.native_core_pointer()
        } else if id == masters[1].value() {
            display.native_core_keyboard()
        } else {
            return None;
        };
        core.core_input_authority().then_some(core)
    }

    /// The XI2 ID of the ClientPointer master device the core pointer or keyboard stands for.
    pub(crate) fn client_master_id(&self, device: &GdkDevice) -> Option<u16> {
        self.client_master(device).map(X11InputDeviceId::value)
    }

    pub(crate) fn client_master(&self, device: &GdkDevice) -> Option<X11InputDeviceId> {
        let display = self.native_display().ok()?;
        let core =
            *device == display.native_core_pointer() || *device == display.native_core_keyboard();
        if core && device.state().adopted_core {
            return device.get_native_input_id();
        }
        let masters = self.0.client_masters.get()?;
        if !device.core_input_authority() {
            return None;
        }
        if *device == display.native_core_pointer() {
            Some(masters[0])
        } else if *device == display.native_core_keyboard() {
            Some(masters[1])
        } else {
            None
        }
    }

    pub fn native_device(&self, id: X11InputDeviceId) -> Option<GdkDevice> {
        self.0
            .devices
            .borrow()
            .iter()
            .find(|device| !device.is_retired() && device.get_native_input_id() == Some(id))
            .cloned()
    }

    /// Admit an XI2 device, its master pair or its missing master, and return the requested
    /// device. Already admitted devices with the same description are reused.
    pub async fn import_native_device(
        &self,
        id: X11InputDeviceId,
    ) -> Result<GdkDevice, GdkDeviceError> {
        self.import_native(id, true).await
    }

    async fn import_native(
        &self,
        id: X11InputDeviceId,
        allow_parent: bool,
    ) -> Result<GdkDevice, GdkDeviceError> {
        use X11InputDeviceUse as U;
        self.0.display.ensure_open()?;
        let display = self.multidevice_display()?;
        let first = display
            .query_input_description(id)
            .await
            .map_err(native_device_error)?;
        let raw = first
            .observation
            .device()
            .ok_or(GdkDeviceError::InvalidBackendObservation)?;
        let (use_, partner) = (raw.use_, raw.attachment);
        let client = first.observation.discovery.client_pointer;
        let pair = matches!(use_, U::MasterPointer | U::MasterKeyboard);
        let slave = matches!(use_, U::SlavePointer | U::SlaveKeyboard);
        let mut descriptions = vec![first];
        if pair {
            let partner = partner.ok_or(GdkDeviceError::InvalidHierarchy)?;
            let paired = descriptions[0]
                .observation
                .discovery
                .devices
                .iter()
                .any(|peer| {
                    peer.id == partner
                        && peer.attachment == Some(id)
                        && matches!(
                            (use_, peer.use_),
                            (U::MasterPointer, U::MasterKeyboard)
                                | (U::MasterKeyboard, U::MasterPointer)
                        )
                });
            if !paired {
                return Err(GdkDeviceError::InvalidHierarchy);
            }
            let description = display
                .query_input_description(partner)
                .await
                .map_err(native_device_error)?;
            descriptions.push(description);
        } else if slave {
            let partner = partner.ok_or(GdkDeviceError::InvalidHierarchy)?;
            let discovery = &descriptions[0].observation.discovery;
            if self.native_device(partner).is_none()
                && self
                    .client_core_master(&display, discovery, partner)
                    .is_none()
            {
                let expected = if use_ == U::SlavePointer {
                    U::MasterPointer
                } else {
                    U::MasterKeyboard
                };
                let listed = descriptions[0]
                    .observation
                    .discovery
                    .devices
                    .iter()
                    .any(|device| device.id == partner && device.use_ == expected);
                if !allow_parent || !listed {
                    return Err(GdkDeviceError::InvalidHierarchy);
                }
                Box::pin(self.import_native(partner, false)).await?;
            }
        }
        let mut admitted = Vec::new();
        for description in &descriptions {
            let raw = description
                .observation
                .device()
                .ok_or(GdkDeviceError::InvalidBackendObservation)?;
            if !raw.enabled {
                return Err(GdkDeviceError::InvalidBackendObservation);
            }
            admitted.push((
                description.descriptor.clone()?,
                description.observation.clone(),
            ));
        }
        let existing: Vec<GdkDevice> = admitted
            .iter()
            .filter_map(|(_, details)| self.native_device(details.id))
            .collect();
        if !existing.is_empty() {
            return self.reuse_native(id, partner, pair, slave, &existing, &admitted);
        }
        if display.native_core_pointer().core_input_authority()
            && pair
            && (client == Some(id) || client == partner)
        {
            return Err(GdkDeviceError::CoreAdoptionRequired);
        }
        let master = if slave {
            let master = partner
                .and_then(|partner| {
                    self.native_device(partner).or_else(|| {
                        let discovery = &descriptions[0].observation.discovery;
                        self.client_core_master(&display, discovery, partner)
                    })
                })
                .ok_or(GdkDeviceError::InvalidHierarchy)?;
            if master.get_device_type() != GdkDeviceType::Master
                || (master.get_source() == GdkInputSource::Keyboard) != (use_ == U::SlaveKeyboard)
            {
                return Err(GdkDeviceError::InvalidHierarchy);
            }
            Some(master)
        } else {
            None
        };
        let devices: Vec<GdkDevice> = admitted
            .into_iter()
            .map(|(descriptor, details)| {
                self.make_device(descriptor, None, Some(details), Some(display.downgrade()))
            })
            .collect();
        if pair {
            devices[0].0.state.borrow_mut().associated = Some(Rc::downgrade(&devices[1].0));
            devices[1].0.state.borrow_mut().associated = Some(Rc::downgrade(&devices[0].0));
        } else if let Some(master) = &master {
            let mut state = devices[0].0.state.borrow_mut();
            state.associated = Some(Rc::downgrade(&master.0));
            state.seat_owner = master.get_seat().map(|seat| Rc::downgrade(&seat.0));
        }
        self.0.devices.borrow_mut().extend(devices.iter().cloned());
        // GDK announces the first master, pairs the second one into a new seat, then
        // announces it; a slave joins its master's seat before it is announced.
        if pair {
            let (pointer, keyboard) = if use_ == U::MasterPointer {
                (&devices[0], &devices[1])
            } else {
                (&devices[1], &devices[0])
            };
            self.0.added.emit(&devices[0]);
            let seat_id = pointer
                .get_native_input_id()
                .map_or(0, |native| u64::from(native.value()));
            let seat = GdkSeat::new(self, seat_id, pointer, keyboard)?;
            display.add_seat(seat).map_err(native_device_error)?;
            self.0.added.emit(&devices[1]);
        } else {
            if let Some(seat) = devices[0].get_seat() {
                seat.reconcile();
            }
            for device in &devices {
                self.0.added.emit(device);
            }
        }
        devices
            .into_iter()
            .find(|device| device.get_native_input_id() == Some(id))
            .ok_or(GdkDeviceError::InvalidHierarchy)
    }

    // While the original core pair keeps core authority it stands for the ClientPointer master
    // pair, so that pair's slaves attach to it, as GDK attaches them to the XI2 masters.
    fn client_core_master(
        &self,
        display: &GdkNativeDisplay,
        discovery: &crate::x11::input::X11InputDiscovery,
        master: X11InputDeviceId,
    ) -> Option<GdkDevice> {
        let (pointer, keyboard) = native_client_pair(discovery).ok()?;
        let core = if master == pointer.id {
            display.native_core_pointer()
        } else if master == keyboard.id {
            display.native_core_keyboard()
        } else {
            return None;
        };
        core.core_input_authority().then_some(core)
    }

    /// GDK XI2 device-manager construction: the core pair adopts the ClientPointer pair, other
    /// enabled devices are admitted; devices that cannot be described are skipped, as in GDK.
    pub(crate) async fn import_native_hierarchy(&self) -> Result<(), GdkDeviceError> {
        let display = self.multidevice_display()?;
        let inventory = display
            .query_input_devices()
            .await
            .map_err(native_device_error)?;
        let client = native_client_pair(&inventory)
            .map(|(pointer, keyboard)| [pointer.id, keyboard.id])
            .ok();
        self.0.client_masters.set(client);
        // GDK's XI2 manager makes the ClientPointer pair the default seat's masters; the core
        // pair takes their identity before slaves attach to them. A refusal keeps the stand-ins.
        if client.is_some() {
            let _ = self.adopt_native_core_pair().await;
        }
        for device in inventory.devices.iter().filter(|device| device.enabled) {
            if client.is_some_and(|pair| pair.contains(&device.id)) {
                continue;
            }
            drop(self.import_native_device(device.id).await);
        }
        Ok(())
    }

    /// handle_hierarchy_changed: enabled devices are admitted, disabled ones removed, and
    /// attach/detach moves an admitted slave between masters (or floating) in place.
    pub(crate) async fn apply_native_hierarchy(
        &self,
        changes: &[GdkNativeHierarchyChange],
    ) -> Result<(), GdkDeviceError> {
        let display = self.multidevice_display()?;
        let disabled: Vec<u16> = changes
            .iter()
            .filter(|change| change.flags & NATIVE_DEVICE_DISABLED != 0)
            .map(|change| change.device)
            .collect();
        let leaving = |peer: &GdkDevice| {
            peer.get_native_input_id()
                .is_some_and(|id| disabled.contains(&id.value()))
        };
        for change in changes {
            if change.flags & NATIVE_DEVICE_ENABLED != 0 {
                let inventory = display
                    .query_input_devices()
                    .await
                    .map_err(native_device_error)?;
                if let Some(device) = inventory
                    .devices
                    .iter()
                    .find(|device| device.id.value() == change.device)
                {
                    drop(self.import_native_device(device.id).await);
                }
            } else if change.flags & NATIVE_DEVICE_DISABLED != 0 {
                if let Some(device) = self.native_device_by_value(change.device) {
                    // GDK's detach_from_seat: a removed master takes its seat off the display.
                    if device.get_device_type() == GdkDeviceType::Master {
                        if let Some(seat) = device.get_seat() {
                            display.remove_seat(&seat).map_err(native_device_error)?;
                        }
                    }
                    self.remove_device_sparing(&device, leaving)?;
                }
            } else if change.flags & (NATIVE_SLAVE_ATTACHED | NATIVE_SLAVE_DETACHED) != 0 {
                let Some(slave) = self.native_device_by_value(change.device) else {
                    continue;
                };
                let Some(id) = slave.get_native_input_id() else {
                    continue;
                };
                let mut master = None;
                if change.flags & NATIVE_SLAVE_ATTACHED != 0 {
                    let description = display
                        .query_input_description(id)
                        .await
                        .map_err(native_device_error)?;
                    let raw = description
                        .observation
                        .device()
                        .ok_or(GdkDeviceError::InvalidBackendObservation)?;
                    master = raw.attachment.and_then(|id| {
                        self.native_device(id).or_else(|| {
                            let discovery = &description.observation.discovery;
                            self.client_core_master(&display, discovery, id)
                        })
                    });
                }
                self.attach_slave(&slave, master.as_ref())?;
            }
        }
        Ok(())
    }

    /// handle_device_changed: the device's native details and axes come from a fresh XI2
    /// description, then changed is emitted.
    pub(crate) async fn refresh_native_axes(
        &self,
        device: &GdkDevice,
    ) -> Result<(), GdkDeviceError> {
        let display = self.multidevice_display()?;
        let id = device
            .get_native_input_id()
            .ok_or(GdkDeviceError::Unsupported)?;
        let description = display
            .query_input_description(id)
            .await
            .map_err(native_device_error)?;
        let descriptor = description.descriptor?;
        {
            let mut state = device.0.state.borrow_mut();
            state.native = Some(description.observation);
            state.scroll_last.clear();
        }
        self.replace_axes(device, descriptor.axes)
    }

    // Reuse requires every description to match its admitted device and the same hierarchy.
    fn reuse_native(
        &self,
        id: X11InputDeviceId,
        partner: Option<X11InputDeviceId>,
        pair: bool,
        slave: bool,
        existing: &[GdkDevice],
        admitted: &[(GdkDeviceDescriptor, Arc<X11InputDetails>)],
    ) -> Result<GdkDevice, GdkDeviceError> {
        if existing.len() != admitted.len() {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        for (device, (_, details)) in existing.iter().zip(admitted) {
            let state = device.state();
            let old = state.native.as_ref().and_then(|native| native.device());
            let same = old
                .zip(details.device())
                .is_some_and(|(old, new)| old.same_description_as(new));
            if !same {
                return Err(GdkDeviceError::StaleObservation);
            }
        }
        if pair
            && (existing[0].get_associated_device().as_ref() != Some(&existing[1])
                || existing[1].get_associated_device().as_ref() != Some(&existing[0]))
        {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        if slave
            && existing[0]
                .get_associated_device()
                .and_then(|device| device.get_native_input_id())
                != partner
        {
            return Err(GdkDeviceError::InvalidHierarchy);
        }
        existing
            .iter()
            .find(|device| device.get_native_input_id() == Some(id))
            .cloned()
            .ok_or(GdkDeviceError::InvalidHierarchy)
    }

    /// Give the original core pointer/keyboard pair the XI2 identity of the client pointer pair,
    /// keeping Device and Seat object identity. Refused while either device has a grab.
    pub async fn adopt_native_core_pair(&self) -> Result<(), GdkDeviceError> {
        self.0.display.ensure_open()?;
        let display = self.multidevice_display()?;
        let pointer = display.native_core_pointer();
        let keyboard = display.native_core_keyboard();
        if !pointer.core_input_authority() || !keyboard.core_input_authority() {
            return Err(GdkDeviceError::Unsupported);
        }
        let inventory = display
            .query_input_devices()
            .await
            .map_err(native_device_error)?;
        let (native_pointer, native_keyboard) = native_client_pair(&inventory)?;
        let ids = [native_pointer.id, native_keyboard.id];
        let mut adopted = Vec::new();
        for id in ids {
            let description = display
                .query_input_description(id)
                .await
                .map_err(native_device_error)?;
            let (pointer, keyboard) = native_client_pair(&description.observation.discovery)?;
            if [pointer.id, keyboard.id] != ids {
                return Err(GdkDeviceError::StaleObservation);
            }
            adopted.push((
                description.descriptor.clone()?,
                description.observation.clone(),
            ));
        }
        for device in [&pointer, &keyboard] {
            self.0.display.idle_device_grab_intent(device)?;
        }
        if !pointer.core_input_authority()
            || !keyboard.core_input_authority()
            || self.get_client_pointer().as_ref() != Some(&pointer)
            || pointer.get_associated_device().as_ref() != Some(&keyboard)
        {
            return Err(GdkDeviceError::StaleObservation);
        }
        for ((descriptor, details), device) in adopted.into_iter().zip([&pointer, &keyboard]) {
            let mut state = device.0.state.borrow_mut();
            state.axis_flags = flags_for_axes(&descriptor.axes);
            state.descriptor = descriptor;
            state.native = Some(details);
            state.adopted_core = true;
            state.last_event_window = None;
        }
        for device in [&pointer, &keyboard] {
            for property in NATIVE_CORE_PROPERTIES {
                device.notify_property(property);
            }
            device.0.changed.emit(device);
        }
        Ok(())
    }
}

impl GdkDevice {
    // One predicate gates every original-core compatibility consumer; implicit core fallback cannot
    // establish an XI2 device ID after adoption.
    pub(crate) fn core_input_authority(&self) -> bool {
        self.state().native.is_none()
    }

    /// The core pair's routing role, which it keeps after adopting the ClientPointer masters'
    /// XI2 identity (GDK's client pointer pair); admitted XI2 devices have none.
    pub(crate) fn core_pair_authority(&self) -> bool {
        let state = self.state();
        state.native.is_none() || state.adopted_core
    }

    /// Historical admitted ID, not proof of current physical-device membership.
    pub fn get_native_input_id(&self) -> Option<X11InputDeviceId> {
        self.state().native.as_ref().map(|details| details.id)
    }

    fn native_details(&self) -> Result<Arc<X11InputDetails>, GdkDeviceError> {
        self.ensure_pointer()?;
        self.state()
            .native
            .clone()
            .ok_or(GdkDeviceError::Unsupported)
    }

    /// Warp only this admitted XI2 device; the worker checks its description before sending.
    pub async fn warp_adopted_pointer(
        &self,
        screen: &GdkNativeScreen,
        x: i32,
        y: i32,
    ) -> Result<(), GdkDeviceQueryError> {
        let details = self.native_details()?;
        let display = self.native_display()?;
        let known = (0..display.get_n_screens()).any(|index| {
            display.get_screen(index).is_some_and(|current| {
                current.identity() == screen.identity()
                    && current.get_root_window() == screen.get_root_window()
            })
        });
        if screen.identity().display() != &display.identity() || !known {
            return Err(GdkDeviceError::ForeignDevice.into());
        }
        let scale = screen.get_root_scale_factor();
        let physical = |value: i32| {
            crate::x11::input::X11InputCoordinate::from_f64(
                (f64::from(value) * f64::from(scale.numerator()) / f64::from(scale.denominator()))
                    .round(),
            )
            .map_err(|_| GdkDeviceQueryError::InvalidObservation)
        };
        let position = [physical(x)?, physical(y)?];
        display
            .warp_input_pointer(
                details.id,
                screen.get_root_window(),
                position,
                Some(details.clone()),
            )
            .await?;
        Ok(())
    }

    // Menu advice uses the original native worker and admitted descriptor, never
    // a historical numeric ID or a caller backend that cannot release native grabs.
    pub(crate) fn window_menu_source(
        &self,
        worker: &crate::x11_worker::X11Worker,
    ) -> Result<Option<Arc<X11InputDetails>>, GdkDeviceError> {
        let source = self
            .seat_native_source()?
            .ok_or(GdkDeviceError::Unsupported)?;
        if !source.display.worker().shares_connection_with(worker) {
            return Err(GdkDeviceError::ForeignDevice);
        }
        Ok(source.input)
    }

    /// XIQueryPointer for this admitted device.
    pub async fn query_adopted_pointer(
        &self,
        window: X11PeerWindow,
    ) -> Result<GdkNativeInputPointer, GdkDeviceQueryError> {
        let details = self.native_details()?;
        let display = self.native_display()?;
        Ok(display.query_input_pointer(details.id, window).await?)
    }
}
