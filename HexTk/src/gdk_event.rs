//! Module: hex_toolkit::gdk_event
//! Purpose: Own typed event payloads, variant-specific queries and explicit display queues.
//! Created: 2026-10-25
//! Architecture: Rust devices and display-qualified windows supply identity; owned event copies
//! retain resources and duplicate mutable payloads. Queues dispatch outside borrows. Native
//! motion-hint uses device queries and connection-qualified serials; callers or a display's
//! event source poll, and appends wake that source. Window-state synthesis replaces pending
//! queue-tail state events.
//! References: GTK 3.24.52 gdkevents.c and gdkevents.h, GTK authors,
//! LGPL-2.0-or-later; independently implemented Rust storage and dispatch.

use crate::gdk_desktop::{GDK_CURRENT_TIME, GdkDisplay, GdkScreen};
use crate::gdk_device::{
    GdkAxisUse, GdkDevice, GdkDeviceError, GdkDeviceTool, GdkDeviceWindow, GdkSeat, WeakGdkDevice,
    WeakGdkSeat,
};
use crate::gdk_values::GdkAtom;
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::rc::Rc;
use std::task::Waker;

const MOTION_HINT_BLOCKED_SERIAL: u64 = u64::MAX;
pub const GDK_BUTTON_PRIMARY: u32 = 1;
pub const GDK_BUTTON_MIDDLE: u32 = 2;
pub const GDK_BUTTON_SECONDARY: u32 = 3;
pub const GDK_BUTTON1_MASK: u32 = 1 << 8;
pub const GDK_BUTTON2_MASK: u32 = 1 << 9;
pub const GDK_BUTTON3_MASK: u32 = 1 << 10;
pub const GDK_BUTTON4_MASK: u32 = 1 << 11;
pub const GDK_BUTTON5_MASK: u32 = 1 << 12;
const DOUBLE_CLICK_COUNT: u32 = 2;
const TRIPLE_CLICK_COUNT: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum GdkCrossingMode {
    Normal = 0,
    Grab = 1,
    Ungrab = 2,
    GtkGrab = 3,
    GtkUngrab = 4,
    StateChanged = 5,
    TouchBegin = 6,
    TouchEnd = 7,
    DeviceSwitch = 8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u32)]
pub enum GdkNotifyType {
    Ancestor = 0,
    Virtual = 1,
    Inferior = 2,
    Nonlinear = 3,
    NonlinearVirtual = 4,
    Unknown = 5,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
pub enum GdkEventType {
    Nothing = -1,
    Delete = 0,
    Destroy = 1,
    Expose = 2,
    MotionNotify = 3,
    ButtonPress = 4,
    DoubleButtonPress = 5,
    TripleButtonPress = 6,
    ButtonRelease = 7,
    KeyPress = 8,
    KeyRelease = 9,
    EnterNotify = 10,
    LeaveNotify = 11,
    FocusChange = 12,
    Configure = 13,
    Map = 14,
    Unmap = 15,
    PropertyNotify = 16,
    SelectionClear = 17,
    SelectionRequest = 18,
    SelectionNotify = 19,
    ProximityIn = 20,
    ProximityOut = 21,
    DragEnter = 22,
    DragLeave = 23,
    DragMotion = 24,
    DragStatus = 25,
    DropStart = 26,
    DropFinished = 27,
    ClientEvent = 28,
    VisibilityNotify = 29,
    Scroll = 31,
    WindowState = 32,
    Setting = 33,
    OwnerChange = 34,
    GrabBroken = 35,
    Damage = 36,
    TouchBegin = 37,
    TouchUpdate = 38,
    TouchEnd = 39,
    TouchCancel = 40,
    TouchpadSwipe = 41,
    TouchpadPinch = 42,
    PadButtonPress = 43,
    PadButtonRelease = 44,
    PadRing = 45,
    PadStrip = 46,
    PadGroupMode = 47,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkScrollDirection {
    #[default]
    Up,
    Down,
    Left,
    Right,
    Smooth,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GdkTouchpadPhase {
    #[default]
    Begin,
    Update,
    End,
    Cancel,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct GdkEventPoint {
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Default)]
pub struct GdkPointerEvent {
    pub time: u32,
    pub position: GdkEventPoint,
    pub root: GdkEventPoint,
    pub state: u32,
    pub axes: Option<Vec<f64>>,
    pub device: Option<GdkDevice>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GdkEventSequence(OwnerId);

impl Default for GdkEventSequence {
    fn default() -> Self {
        Self::new()
    }
}

impl GdkEventSequence {
    pub fn new() -> Self {
        Self(OwnerId::new())
    }
}

/// Payload replacement is checked against the immutable event type; coordinate and axis values keep
/// IEEE values unnormalized. Drag contexts retain caller-owned Rust objects.
#[derive(Clone)]
pub enum GdkEventPayload {
    Any,
    Expose {
        area: GdkRectangle,
        region: Vec<GdkRectangle>,
        count: i32,
    },
    Visibility {
        state: u32,
    },
    Motion {
        pointer: GdkPointerEvent,
        is_hint: bool,
    },
    Button {
        pointer: GdkPointerEvent,
        button: u32,
    },
    Touch {
        pointer: GdkPointerEvent,
        sequence: Option<GdkEventSequence>,
        emulating_pointer: bool,
    },
    Scroll {
        pointer: GdkPointerEvent,
        direction: GdkScrollDirection,
        delta: GdkEventPoint,
        is_stop: bool,
    },
    Key {
        time: u32,
        state: u32,
        keyval: u32,
        hardware_keycode: u16,
        group: u8,
        is_modifier: bool,
        text: Vec<u8>,
    },
    Crossing {
        pointer: GdkPointerEvent,
        subwindow: Option<GdkDeviceWindow>,
        mode: u32,
        detail: u32,
        focus: bool,
    },
    Focus {
        in_: bool,
    },
    Configure(GdkRectangle),
    Property {
        atom: Option<GdkAtom>,
        time: u32,
        state: u32,
    },
    Selection {
        selection: Option<GdkAtom>,
        target: Option<GdkAtom>,
        property: Option<GdkAtom>,
        time: u32,
        requestor: Option<GdkDeviceWindow>,
    },
    OwnerChange {
        owner: Option<GdkDeviceWindow>,
        reason: u32,
        selection: Option<GdkAtom>,
        time: u32,
        selection_time: u32,
    },
    Proximity {
        time: u32,
        device: Option<GdkDevice>,
    },
    Drag {
        context: Option<Rc<dyn Any>>,
        time: u32,
        root_x: i16,
        root_y: i16,
    },
    WindowState {
        changed_mask: u32,
        new_window_state: u32,
    },
    Setting {
        action: u32,
        name: Option<String>,
    },
    GrabBroken {
        keyboard: bool,
        implicit: bool,
        grab_window: Option<GdkDeviceWindow>,
    },
    TouchpadSwipe {
        pointer: GdkPointerEvent,
        phase: GdkTouchpadPhase,
        fingers: i8,
        delta: GdkEventPoint,
    },
    TouchpadPinch {
        pointer: GdkPointerEvent,
        phase: GdkTouchpadPhase,
        fingers: i8,
        delta: GdkEventPoint,
        angle_delta: f64,
        scale: f64,
    },
    PadButton {
        time: u32,
        group: u32,
        button: u32,
        mode: u32,
    },
    PadAxis {
        time: u32,
        group: u32,
        index: u32,
        mode: u32,
        value: f64,
    },
    PadGroup {
        time: u32,
        group: u32,
        mode: u32,
    },
}

impl GdkEventPayload {
    pub(crate) fn pointer(&self) -> Option<&GdkPointerEvent> {
        match self {
            Self::Motion { pointer, .. }
            | Self::Button { pointer, .. }
            | Self::Touch { pointer, .. }
            | Self::Scroll { pointer, .. }
            | Self::Crossing { pointer, .. }
            | Self::TouchpadSwipe { pointer, .. }
            | Self::TouchpadPinch { pointer, .. } => Some(pointer),
            _ => None,
        }
    }

    /// Device slot of the variants whose pointer or proximity record carries a device.
    fn device_slot(&mut self) -> Option<&mut Option<GdkDevice>> {
        match self {
            Self::Motion { pointer, .. }
            | Self::Button { pointer, .. }
            | Self::Touch { pointer, .. }
            | Self::Scroll { pointer, .. } => Some(&mut pointer.device),
            Self::Proximity { device, .. } => Some(device),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GdkEventError {
    PayloadMismatch,
    ForeignDisplay,
    MissingWindow,
    MissingDevice,
    DisplayClosed,
    Device(GdkDeviceError),
}

impl fmt::Display for GdkEventError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GDK event: {self:?}")
    }
}

impl std::error::Error for GdkEventError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Device(error) => Some(error),
            _ => None,
        }
    }
}

/// A numeric native window id cannot discover a screen, seat or keymap; platform owners update
/// shared defaults explicitly and event copies observe current defaults, not a stale seat capture.
#[derive(Clone)]
pub struct GdkEventWindow {
    window: GdkDeviceWindow,
    screen: GdkScreen,
    defaults: Rc<RefCell<GdkEventWindowDefaults>>,
}

#[derive(Clone, Default)]
pub struct GdkEventWindowDefaults {
    pub pointer: Option<GdkDevice>,
    pub keyboard: Option<GdkDevice>,
    pub context_menu_modifiers: u32,
}

impl GdkEventWindowDefaults {
    fn on_display(&self, display: &GdkDisplay) -> bool {
        self.pointer
            .iter()
            .chain(self.keyboard.iter())
            .all(|device| device.get_display() == *display)
    }
}

impl GdkEventWindow {
    pub fn new(
        window: GdkDeviceWindow,
        screen: GdkScreen,
        pointer: Option<GdkDevice>,
        keyboard: Option<GdkDevice>,
        context_menu_modifiers: u32,
    ) -> Result<Self, GdkEventError> {
        let defaults = GdkEventWindowDefaults {
            pointer,
            keyboard,
            context_menu_modifiers,
        };
        if window.display() != screen.display() || !defaults.on_display(window.display()) {
            return Err(GdkEventError::ForeignDisplay);
        }
        Ok(Self {
            window,
            screen,
            defaults: Rc::new(RefCell::new(defaults)),
        })
    }

    pub fn window(&self) -> &GdkDeviceWindow {
        &self.window
    }

    /// The same screen and shared defaults for another window of the display, such as an
    /// offscreen window inside this native window.
    pub(crate) fn for_window(&self, window: GdkDeviceWindow) -> Result<Self, GdkEventError> {
        if window.display() != self.window.display() {
            return Err(GdkEventError::ForeignDisplay);
        }
        Ok(Self {
            window,
            screen: self.screen.clone(),
            defaults: self.defaults.clone(),
        })
    }

    pub fn defaults(&self) -> GdkEventWindowDefaults {
        self.defaults.borrow().clone()
    }

    pub fn set_defaults(&self, defaults: GdkEventWindowDefaults) -> Result<(), GdkEventError> {
        if !defaults.on_display(self.window.display()) {
            return Err(GdkEventError::ForeignDisplay);
        }
        let previous = self.defaults.replace(defaults);
        drop(previous);
        Ok(())
    }
}

#[derive(Clone)]
pub struct GdkEvent {
    event_type: GdkEventType,
    payload: GdkEventPayload,
    window: Option<GdkEventWindow>,
    screen: Option<GdkScreen>,
    device: Option<GdkDevice>,
    source_device: Option<GdkDevice>,
    tool: Option<GdkDeviceTool>,
    seat: Option<WeakGdkSeat>,
    scancode: u16,
    pointer_emulated: bool,
    send_event: bool,
    native_window_owner: Option<GdkWindow>,
}

impl GdkEvent {
    pub fn new(event_type: GdkEventType) -> Self {
        use GdkEventPayload as P;
        use GdkEventType as T;
        let payload = match event_type {
            T::Expose | T::Damage => P::Expose {
                area: GdkRectangle::default(),
                region: Vec::new(),
                count: 0,
            },
            T::VisibilityNotify => P::Visibility { state: 0 },
            T::MotionNotify => P::Motion {
                pointer: GdkPointerEvent::default(),
                is_hint: false,
            },
            T::ButtonPress | T::DoubleButtonPress | T::TripleButtonPress | T::ButtonRelease => {
                P::Button {
                    pointer: GdkPointerEvent::default(),
                    button: 0,
                }
            }
            T::TouchBegin | T::TouchUpdate | T::TouchEnd | T::TouchCancel => P::Touch {
                pointer: GdkPointerEvent::default(),
                sequence: None,
                emulating_pointer: false,
            },
            T::Scroll => P::Scroll {
                pointer: GdkPointerEvent::default(),
                direction: GdkScrollDirection::Up,
                delta: GdkEventPoint::default(),
                is_stop: false,
            },
            T::KeyPress | T::KeyRelease => P::Key {
                time: 0,
                state: 0,
                keyval: 0,
                hardware_keycode: 0,
                group: 0,
                is_modifier: false,
                text: Vec::new(),
            },
            T::EnterNotify | T::LeaveNotify => P::Crossing {
                pointer: GdkPointerEvent::default(),
                subwindow: None,
                mode: 0,
                detail: 0,
                focus: false,
            },
            T::FocusChange => P::Focus { in_: false },
            T::Configure => P::Configure(GdkRectangle::default()),
            T::PropertyNotify => P::Property {
                atom: None,
                time: 0,
                state: 0,
            },
            T::SelectionClear | T::SelectionRequest | T::SelectionNotify => P::Selection {
                selection: None,
                target: None,
                property: None,
                time: 0,
                requestor: None,
            },
            T::OwnerChange => P::OwnerChange {
                owner: None,
                reason: 0,
                selection: None,
                time: 0,
                selection_time: 0,
            },
            T::ProximityIn | T::ProximityOut => P::Proximity {
                time: 0,
                device: None,
            },
            T::DragEnter
            | T::DragLeave
            | T::DragMotion
            | T::DragStatus
            | T::DropStart
            | T::DropFinished => P::Drag {
                context: None,
                time: 0,
                root_x: 0,
                root_y: 0,
            },
            T::WindowState => P::WindowState {
                changed_mask: 0,
                new_window_state: 0,
            },
            T::Setting => P::Setting {
                action: 0,
                name: None,
            },
            T::GrabBroken => P::GrabBroken {
                keyboard: false,
                implicit: false,
                grab_window: None,
            },
            T::TouchpadSwipe => P::TouchpadSwipe {
                pointer: GdkPointerEvent::default(),
                phase: GdkTouchpadPhase::Begin,
                fingers: 0,
                delta: GdkEventPoint::default(),
            },
            T::TouchpadPinch => P::TouchpadPinch {
                pointer: GdkPointerEvent::default(),
                phase: GdkTouchpadPhase::Begin,
                fingers: 0,
                delta: GdkEventPoint::default(),
                angle_delta: 0.0,
                scale: 0.0,
            },
            T::PadButtonPress | T::PadButtonRelease => P::PadButton {
                time: 0,
                group: 0,
                button: 0,
                mode: 0,
            },
            T::PadRing | T::PadStrip => P::PadAxis {
                time: 0,
                group: 0,
                index: 0,
                mode: 0,
                value: 0.0,
            },
            T::PadGroupMode => P::PadGroup {
                time: 0,
                group: 0,
                mode: 0,
            },
            T::Nothing | T::Delete | T::Destroy | T::Map | T::Unmap | T::ClientEvent => P::Any,
        };
        Self {
            event_type,
            payload,
            window: None,
            screen: None,
            device: None,
            source_device: None,
            tool: None,
            seat: None,
            scancode: 0,
            pointer_emulated: false,
            send_event: false,
            native_window_owner: None,
        }
    }

    pub fn get_event_type(&self) -> GdkEventType {
        self.event_type
    }

    pub fn payload(&self) -> &GdkEventPayload {
        &self.payload
    }

    /// Menu motion synthesizes a zero-time normal enter with the same window, coordinates, state
    /// and device; source-device/tool/axis metadata is not copied, matching GTK.
    pub(crate) fn enter_from_motion(&self) -> Result<Self, GdkEventError> {
        let GdkEventPayload::Motion { pointer, .. } = &self.payload else {
            return Err(GdkEventError::PayloadMismatch);
        };
        let mut crossing = Self::new(GdkEventType::EnterNotify);
        crossing.window = Some(self.window.clone().ok_or(GdkEventError::MissingWindow)?);
        crossing.native_window_owner = self.native_window_owner.clone();
        crossing.set_payload(GdkEventPayload::Crossing {
            pointer: GdkPointerEvent {
                position: pointer.position,
                root: pointer.root,
                state: pointer.state,
                ..Default::default()
            },
            subwindow: None,
            mode: GdkCrossingMode::Normal as u32,
            detail: GdkNotifyType::Ancestor as u32,
            focus: false,
        })?;
        crossing.set_device(self.get_device())?;
        crossing.set_send_event(true);
        Ok(crossing)
    }

    pub fn set_payload(&mut self, payload: GdkEventPayload) -> Result<(), GdkEventError> {
        if std::mem::discriminant(&payload) != std::mem::discriminant(&self.payload) {
            return Err(GdkEventError::PayloadMismatch);
        }
        validate_payload(&payload, self.window_display())?;
        if let Some(seat) = self.seat_display() {
            validate_payload(&payload, Some(&seat))?;
        }
        self.payload = payload;
        Ok(())
    }

    /// GTK3 copies public payloads and objects but initializes the private emulation flag and
    /// scancode anew. Clone keeps the whole Rust observation.
    pub(crate) fn pointer_synthesis(
        &self,
        kind: GdkEventType,
        payload: GdkEventPayload,
    ) -> Result<Self, GdkEventError> {
        let mut event = Self::new(kind);
        event.seat = self.seat.clone();
        event.set_window(self.window.clone())?;
        event.set_payload(payload)?;
        event.set_device(self.get_device())?;
        if let Some(source) = self.get_source_device() {
            event.set_source_device(&source)?;
        }
        Ok(event)
    }

    pub fn copy(&self) -> Self {
        let mut copy = self.clone();
        copy.pointer_emulated = false;
        copy.scancode = 0;
        copy
    }

    pub fn free(self) {
        drop(self);
    }

    pub fn set_window(&mut self, window: Option<GdkEventWindow>) -> Result<(), GdkEventError> {
        if let Some(window) = &window {
            let display = window.window.display();
            validate_payload(&self.payload, Some(display))?;
            if self
                .screen
                .as_ref()
                .is_some_and(|screen| screen.display() != display)
                || !self.devices_on(display)
                || self.seat_display().is_some_and(|seat| seat != *display)
            {
                return Err(GdkEventError::ForeignDisplay);
            }
        }
        self.window = window;
        self.native_window_owner = None;
        Ok(())
    }

    pub fn get_native_window_owner(&self) -> Option<GdkWindow> {
        self.native_window_owner.clone()
    }

    /// An event for a native window with the window's own event identity and owner.
    pub(crate) fn native(
        window: &GdkWindow,
        kind: GdkEventType,
        payload: GdkEventPayload,
        device: Option<GdkDevice>,
        synthetic: bool,
    ) -> Result<Self, GdkWindowError> {
        let mut event = Self::new(kind);
        event
            .set_window(Some(window.state_event_window()?))
            .and_then(|()| event.set_payload(payload))
            .and_then(|()| event.set_device(device))
            .map_err(GdkWindowError::Event)?;
        event.native_window_owner = Some(window.clone());
        event.send_event = synthetic;
        Ok(event)
    }

    /// GDK's event-window choice moved a motion or scroll event to an ancestor native window:
    /// the event takes that window's identity and owner, its position moved by the offset.
    pub(crate) fn retarget_native(
        &mut self,
        window: &GdkWindow,
        offset: GdkEventPoint,
    ) -> Result<(), GdkWindowError> {
        let mut payload = self.payload.clone();
        match &mut payload {
            GdkEventPayload::Motion { pointer, .. }
            | GdkEventPayload::Scroll { pointer, .. }
            | GdkEventPayload::Button { pointer, .. } => {
                pointer.position.x += offset.x;
                pointer.position.y += offset.y;
            }
            _ => return Err(GdkWindowError::Event(GdkEventError::PayloadMismatch)),
        }
        self.set_window(Some(window.state_event_window()?))
            .and_then(|()| self.set_payload(payload))
            .map_err(GdkWindowError::Event)?;
        self.native_window_owner = Some(window.clone());
        Ok(())
    }

    pub(crate) fn native_focus(
        window: &GdkWindow,
        device: Option<GdkDevice>,
        in_: bool,
    ) -> Result<Self, GdkWindowError> {
        let payload = GdkEventPayload::Focus { in_ };
        Self::native(window, GdkEventType::FocusChange, payload, device, false)
    }

    // Synthetic configure on a widget window, as windowed widgets send after allocation.
    pub(crate) fn native_configure(
        window: &GdkWindow,
        geometry: GdkRectangle,
    ) -> Result<Self, GdkWindowError> {
        let payload = GdkEventPayload::Configure(geometry);
        Self::native(window, GdkEventType::Configure, payload, None, true)
    }

    pub(crate) fn native_motion(
        window: &GdkWindow,
        pointer: GdkPointerEvent,
        is_hint: bool,
        synthetic: bool,
    ) -> Result<Self, GdkWindowError> {
        let device = pointer.device.clone();
        let payload = GdkEventPayload::Motion { pointer, is_hint };
        Self::native(
            window,
            GdkEventType::MotionNotify,
            payload,
            device,
            synthetic,
        )
    }

    pub(crate) fn native_owner_change(
        window: &GdkWindow,
        change: crate::x11::X11SelectionOwnerChange,
        selection: GdkAtom,
        synthetic: bool,
    ) -> Result<Self, GdkWindowError> {
        if window.is_destroyed() || !change.is_for(window.native_window()) {
            return Err(GdkWindowError::WrongDisplay);
        }
        let owner = change
            .owner
            .map(|owner| GdkDeviceWindow::new(&window.get_display(), u64::from(owner.id())))
            .transpose()
            .map_err(GdkWindowError::Device)?;
        let payload = GdkEventPayload::OwnerChange {
            owner,
            reason: u32::from(change.reason),
            selection: Some(selection),
            time: change.time_ms,
            selection_time: change.selection_time_ms,
        };
        Self::native(window, GdkEventType::OwnerChange, payload, None, synthetic)
    }

    pub fn get_window(&self) -> Option<GdkDeviceWindow> {
        self.window.as_ref().map(|window| window.window.clone())
    }

    pub fn set_screen(&mut self, screen: Option<GdkScreen>) -> Result<(), GdkEventError> {
        if screen.as_ref().is_some_and(|screen| {
            self.window_display()
                .is_some_and(|window| window != screen.display())
                || self
                    .seat_display()
                    .is_some_and(|seat| seat != *screen.display())
        }) {
            return Err(GdkEventError::ForeignDisplay);
        }
        self.screen = screen;
        Ok(())
    }

    pub fn get_screen(&self) -> Option<GdkScreen> {
        self.screen
            .clone()
            .or_else(|| self.window.as_ref().map(|window| window.screen.clone()))
    }

    pub fn set_device(&mut self, device: Option<GdkDevice>) -> Result<(), GdkEventError> {
        self.validate_device(device.as_ref())?;
        if let Some(slot) = self.payload.device_slot() {
            *slot = device.clone();
        }
        self.device = device;
        Ok(())
    }

    pub fn get_device(&self) -> Option<GdkDevice> {
        if self.device.is_some() {
            return self.device.clone();
        }
        let default = |keyboard: bool| {
            let defaults = self.window.as_ref()?.defaults.borrow();
            let device = if keyboard {
                &defaults.keyboard
            } else {
                &defaults.pointer
            };
            device.clone().filter(GdkDevice::core_pair_authority)
        };
        match &self.payload {
            GdkEventPayload::Motion { pointer, .. }
            | GdkEventPayload::Button { pointer, .. }
            | GdkEventPayload::Touch { pointer, .. }
            | GdkEventPayload::Scroll { pointer, .. } => pointer.device.clone(),
            GdkEventPayload::Proximity { device, .. } => device.clone(),
            GdkEventPayload::Key { .. } => default(true),
            GdkEventPayload::Crossing { .. }
            | GdkEventPayload::Focus { .. }
            | GdkEventPayload::Drag { .. }
            | GdkEventPayload::GrabBroken { .. } => default(false),
            _ => None,
        }
    }

    pub fn set_source_device(&mut self, device: &GdkDevice) -> Result<(), GdkEventError> {
        self.validate_device(Some(device))?;
        self.source_device = Some(device.clone());
        Ok(())
    }

    pub fn get_source_device(&self) -> Option<GdkDevice> {
        self.source_device.clone().or_else(|| self.get_device())
    }

    pub fn set_device_tool(&mut self, tool: Option<GdkDeviceTool>) {
        self.tool = tool;
    }

    pub fn get_device_tool(&self) -> Option<GdkDeviceTool> {
        self.tool.clone()
    }

    pub fn set_seat(&mut self, seat: Option<&GdkSeat>) -> Result<(), GdkEventError> {
        if seat.is_some_and(|seat| {
            let display = seat.get_display();
            self.window_display()
                .is_some_and(|window| *window != display)
                || self
                    .screen
                    .as_ref()
                    .is_some_and(|screen| *screen.display() != display)
                || self
                    .get_device()
                    .is_some_and(|device| device.get_display() != display)
                || self
                    .source_device
                    .as_ref()
                    .is_some_and(|device| device.get_display() != display)
        }) {
            return Err(GdkEventError::ForeignDisplay);
        }
        self.seat = seat.map(GdkSeat::downgrade);
        Ok(())
    }

    pub fn get_seat(&self) -> Option<GdkSeat> {
        match &self.seat {
            Some(seat) => seat.upgrade(),
            None => self.get_device().and_then(|device| device.get_seat()),
        }
    }

    pub fn get_seat_id(&self) -> Option<u64> {
        self.get_seat().map(|seat| seat.id())
    }

    pub fn set_scancode(&mut self, scancode: u16) {
        self.scancode = scancode;
    }

    pub fn get_scancode(&self) -> u16 {
        self.scancode
    }

    pub fn set_pointer_emulated(&mut self, emulated: bool) {
        self.pointer_emulated = emulated;
    }

    pub fn get_pointer_emulated(&self) -> bool {
        self.pointer_emulated
    }

    pub fn set_send_event(&mut self, send_event: bool) {
        self.send_event = send_event;
    }

    pub fn send_event(&self) -> bool {
        self.send_event
    }

    pub fn get_time(&self) -> u32 {
        if let Some(pointer) = self.payload.pointer() {
            return pointer.time;
        }
        match &self.payload {
            GdkEventPayload::Key { time, .. }
            | GdkEventPayload::Property { time, .. }
            | GdkEventPayload::Selection { time, .. }
            | GdkEventPayload::Proximity { time, .. }
            | GdkEventPayload::Drag { time, .. }
            | GdkEventPayload::PadButton { time, .. }
            | GdkEventPayload::PadAxis { time, .. }
            | GdkEventPayload::PadGroup { time, .. } => *time,
            _ => GDK_CURRENT_TIME,
        }
    }

    pub fn get_state(&self) -> Option<u32> {
        match &self.payload {
            GdkEventPayload::Key { state, .. } => Some(*state),
            payload => payload.pointer().map(|pointer| pointer.state),
        }
    }

    pub fn get_coords(&self) -> Option<GdkEventPoint> {
        match &self.payload {
            GdkEventPayload::Configure(rectangle) => Some(GdkEventPoint {
                x: f64::from(rectangle.x),
                y: f64::from(rectangle.y),
            }),
            payload => payload.pointer().map(|pointer| pointer.position),
        }
    }

    pub fn get_root_coords(&self) -> Option<GdkEventPoint> {
        match &self.payload {
            GdkEventPayload::Drag { root_x, root_y, .. } => Some(GdkEventPoint {
                x: f64::from(*root_x),
                y: f64::from(*root_y),
            }),
            payload => payload.pointer().map(|pointer| pointer.root),
        }
    }

    pub fn get_button(&self) -> Option<u32> {
        match &self.payload {
            GdkEventPayload::Button { button, .. } | GdkEventPayload::PadButton { button, .. } => {
                Some(*button)
            }
            _ => None,
        }
    }

    pub fn get_click_count(&self) -> Option<u32> {
        match self.event_type {
            GdkEventType::ButtonPress | GdkEventType::ButtonRelease => Some(1),
            GdkEventType::DoubleButtonPress => Some(DOUBLE_CLICK_COUNT),
            GdkEventType::TripleButtonPress => Some(TRIPLE_CLICK_COUNT),
            _ => None,
        }
    }

    pub fn get_keyval(&self) -> Option<u32> {
        match &self.payload {
            GdkEventPayload::Key { keyval, .. } => Some(*keyval),
            _ => None,
        }
    }

    pub fn get_keycode(&self) -> Option<u16> {
        match &self.payload {
            GdkEventPayload::Key {
                hardware_keycode, ..
            } => Some(*hardware_keycode),
            _ => None,
        }
    }

    pub fn get_event_sequence(&self) -> Option<GdkEventSequence> {
        match &self.payload {
            GdkEventPayload::Touch { sequence, .. } => *sequence,
            _ => None,
        }
    }

    pub fn get_scroll_direction(&self) -> Option<GdkScrollDirection> {
        match &self.payload {
            GdkEventPayload::Scroll { direction, .. }
                if *direction != GdkScrollDirection::Smooth =>
            {
                Some(*direction)
            }
            _ => None,
        }
    }

    pub fn get_scroll_deltas(&self) -> Option<GdkEventPoint> {
        match &self.payload {
            GdkEventPayload::Scroll {
                direction: GdkScrollDirection::Smooth,
                delta,
                ..
            } => Some(*delta),
            _ => None,
        }
    }

    pub fn is_scroll_stop_event(&self) -> bool {
        matches!(self.payload, GdkEventPayload::Scroll { is_stop: true, .. })
    }

    /// Axis queries deliberately exclude multiple-click and touchpad events even
    /// when ordinary coordinate queries succeed, matching the GDK3 switch tables.
    pub fn get_axis(&self, axis: GdkAxisUse) -> Result<Option<f64>, GdkEventError> {
        let pointer = match &self.payload {
            GdkEventPayload::Motion { pointer, .. } | GdkEventPayload::Touch { pointer, .. } => {
                pointer
            }
            GdkEventPayload::Button { pointer, .. }
                if matches!(
                    self.event_type,
                    GdkEventType::ButtonPress | GdkEventType::ButtonRelease
                ) =>
            {
                pointer
            }
            GdkEventPayload::Scroll { pointer, .. } | GdkEventPayload::Crossing { pointer, .. }
                if matches!(axis, GdkAxisUse::X | GdkAxisUse::Y) =>
            {
                pointer
            }
            _ => return Ok(None),
        };
        match axis {
            GdkAxisUse::X => Ok(Some(pointer.position.x)),
            GdkAxisUse::Y => Ok(Some(pointer.position.y)),
            _ => match (&pointer.device, &pointer.axes) {
                (Some(device), Some(axes)) => {
                    device.get_axis(axes, axis).map_err(GdkEventError::Device)
                }
                _ => Ok(None),
            },
        }
    }

    pub fn get_distance(&self, other: &Self) -> Option<f64> {
        let (first, second) = (self.get_coords()?, other.get_coords()?);
        let (x, y) = (second.x - first.x, second.y - first.y);
        Some((x * x + y * y).sqrt())
    }

    pub fn get_angle(&self, other: &Self) -> Option<f64> {
        let (first, second) = (self.get_coords()?, other.get_coords()?);
        let angle = (second.x - first.x).atan2(second.y - first.y);
        Some((std::f64::consts::TAU - angle + std::f64::consts::FRAC_PI_2) % std::f64::consts::TAU)
    }

    pub fn get_center(&self, other: &Self) -> Option<GdkEventPoint> {
        let (first, second) = (self.get_coords()?, other.get_coords()?);
        Some(GdkEventPoint {
            x: (first.x + second.x) / 2.0,
            y: (first.y + second.y) / 2.0,
        })
    }

    pub fn triggers_context_menu(&self) -> bool {
        if self.event_type != GdkEventType::ButtonPress {
            return false;
        }
        let Some(window) = &self.window else {
            return false;
        };
        let GdkEventPayload::Button { pointer, button } = &self.payload else {
            return false;
        };
        (*button == GDK_BUTTON_SECONDARY
            && pointer.state & (GDK_BUTTON1_MASK | GDK_BUTTON2_MASK) == 0)
            || (*button == GDK_BUTTON_PRIMARY
                && pointer.state & (GDK_BUTTON2_MASK | GDK_BUTTON3_MASK) == 0
                && pointer.state & window.defaults.borrow().context_menu_modifiers != 0)
    }

    pub fn put(&self, queues: &GdkEventQueues) -> Result<(), GdkEventError> {
        queues.put(self)
    }

    /// gdk_event_request_motions: a hint motion queries its device on the event's native window
    /// and re-enables hints on that window's display; other events return false.
    pub async fn request_motions(&self) -> Result<bool, GdkMotionHintError> {
        if self.event_type != GdkEventType::MotionNotify
            || !matches!(self.payload, GdkEventPayload::Motion { is_hint: true, .. })
        {
            return Ok(false);
        }
        let window = self
            .native_window_owner
            .as_ref()
            .ok_or(GdkMotionHintError::Event(GdkEventError::MissingWindow))?;
        let hints = window
            .native_display()
            .native_desktop()
            .ok_or(GdkMotionHintError::Stale)?
            .motion_hints()?;
        hints.request(self, window).await
    }

    fn window_display(&self) -> Option<&GdkDisplay> {
        self.window.as_ref().map(|window| window.window.display())
    }

    fn seat_display(&self) -> Option<GdkDisplay> {
        self.seat
            .as_ref()
            .and_then(WeakGdkSeat::upgrade)
            .map(|seat| seat.get_display())
    }

    fn devices_on(&self, display: &GdkDisplay) -> bool {
        self.device
            .iter()
            .chain(self.source_device.iter())
            .all(|device| device.get_display() == *display)
    }

    fn validate_for_display(&self, display: &GdkDisplay) -> Result<(), GdkEventError> {
        if self
            .window_display()
            .is_some_and(|window| window != display)
            || self
                .screen
                .as_ref()
                .is_some_and(|screen| screen.display() != display)
            || !self.devices_on(display)
            || self.seat_display().is_some_and(|seat| seat != *display)
        {
            return Err(GdkEventError::ForeignDisplay);
        }
        validate_payload(&self.payload, Some(display))
    }

    fn validate_device(&self, device: Option<&GdkDevice>) -> Result<(), GdkEventError> {
        if device.is_some_and(|device| {
            let display = device.get_display();
            self.window_display()
                .is_some_and(|window| *window != display)
                || self.seat_display().is_some_and(|seat| seat != display)
        }) {
            return Err(GdkEventError::ForeignDisplay);
        }
        Ok(())
    }
}

/// Devices and windows referenced by a payload must belong to the event's display.
fn validate_payload(
    payload: &GdkEventPayload,
    display: Option<&GdkDisplay>,
) -> Result<(), GdkEventError> {
    let Some(display) = display else {
        return Ok(());
    };
    let (device, window) = match payload {
        GdkEventPayload::Crossing {
            pointer, subwindow, ..
        } => (pointer.device.as_ref(), subwindow.as_ref()),
        GdkEventPayload::Proximity { device, .. } => (device.as_ref(), None),
        GdkEventPayload::Selection { requestor, .. } => (None, requestor.as_ref()),
        GdkEventPayload::OwnerChange { owner, .. } => (None, owner.as_ref()),
        GdkEventPayload::GrabBroken { grab_window, .. } => (None, grab_window.as_ref()),
        payload => (
            payload
                .pointer()
                .and_then(|pointer| pointer.device.as_ref()),
            None,
        ),
    };
    if device.is_some_and(|device| device.get_display() != *display)
        || window.is_some_and(|window| window.display() != display)
    {
        return Err(GdkEventError::ForeignDisplay);
    }
    Ok(())
}

#[derive(Debug)]
pub enum GdkMotionHintError {
    Event(GdkEventError),
    Native(crate::gdk_desktop::GdkNativeDesktopError),
    Window(GdkWindowError),
    UnqualifiedSerial,
    Stale,
}

impl fmt::Display for GdkMotionHintError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "motion hint: {self:?}")
    }
}

impl std::error::Error for GdkMotionHintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Event(error) => Some(error),
            Self::Native(error) => Some(error),
            Self::Window(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GdkEventError> for GdkMotionHintError {
    fn from(error: GdkEventError) -> Self {
        Self::Event(error)
    }
}

struct GdkMotionHintEntry {
    device: WeakGdkDevice,
    connection: Option<crate::x11::X11RequestSerial>,
    serial: u64,
    pending: usize,
}

struct GdkNativeMotionHintsInner {
    display: crate::gdk_desktop::WeakGdkNativeDisplay,
    identity: GdkDisplay,
    entries: RefCell<Vec<GdkMotionHintEntry>>,
}

// Native service: state queries precede worker serial sampling; thresholds are per device on
// one connection, admission needs the expanded serial. One service per display; starts no pump.
#[derive(Clone)]
pub struct GdkNativeMotionHints(Rc<GdkNativeMotionHintsInner>);

/// Outcome of admitting one native motion event through the hint filter.
#[derive(Debug)]
pub enum GdkMotionHintAdmission {
    Suppressed,
    Queued { hint: bool },
    Deferred(GdkDeferredMotion),
}

/// The input owner retains this event while rearming is pending and retries it afterwards.
pub struct GdkDeferredMotion {
    event: GdkEvent,
    window: GdkWindow,
    expanded_serial: u64,
    selected: GdkEventMask,
}

impl fmt::Debug for GdkDeferredMotion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GdkDeferredMotion")
            .field("expanded_serial", &self.expanded_serial)
            .field("selected", &self.selected)
            .finish_non_exhaustive()
    }
}

impl GdkDeferredMotion {
    pub fn event(&self) -> &GdkEvent {
        &self.event
    }

    pub fn retry(
        self,
        hints: &GdkNativeMotionHints,
        queues: &GdkEventQueues,
    ) -> Result<GdkMotionHintAdmission, GdkMotionHintError> {
        hints.admit_native_motion(
            queues,
            self.event,
            &self.window,
            self.expanded_serial,
            self.selected,
        )
    }
}

/// Marks a rearm in flight for one device; motion for that device is deferred until it drops.
pub(crate) struct GdkMotionRearm {
    owner: GdkNativeMotionHints,
    device: WeakGdkDevice,
}

impl GdkMotionRearm {
    pub(crate) async fn finish_for_window(
        &self,
        window: &GdkWindow,
    ) -> Result<(), GdkMotionHintError> {
        let device = self.device.upgrade().ok_or(GdkMotionHintError::Stale)?;
        self.owner
            .enable_for_window_after_query(window, &device, None)
            .await
    }
}

impl Drop for GdkMotionRearm {
    fn drop(&mut self) {
        let Some(device) = self.device.upgrade() else {
            return;
        };
        let mut entries = self.owner.0.entries.borrow_mut();
        if let Some(index) = entries
            .iter()
            .position(|entry| entry.device.matches(&device))
        {
            entries[index].pending -= 1;
            if entries[index].pending == 0 && entries[index].connection.is_none() {
                entries.remove(index);
            }
        }
    }
}

impl GdkNativeMotionHints {
    pub fn new(display: &crate::gdk_desktop::GdkNativeDisplay) -> Result<Self, GdkMotionHintError> {
        display.motion_hints()
    }

    pub(crate) fn for_native_display(display: &crate::gdk_desktop::GdkNativeDisplay) -> Self {
        Self(Rc::new(GdkNativeMotionHintsInner {
            display: display.downgrade(),
            identity: display.identity(),
            entries: RefCell::new(Vec::new()),
        }))
    }

    fn native_display(&self) -> Result<crate::gdk_desktop::GdkNativeDisplay, GdkMotionHintError> {
        self.0
            .display
            .upgrade()
            .filter(|display| !display.is_closed())
            .ok_or(GdkMotionHintError::Stale)
    }

    fn validate_device(&self, device: &GdkDevice) -> Result<(), GdkMotionHintError> {
        self.native_display()?;
        if device.is_retired() {
            return Err(GdkMotionHintError::Stale);
        }
        if device.get_display() != self.0.identity {
            return Err(GdkEventError::ForeignDisplay.into());
        }
        Ok(())
    }

    /// Runs f on the device's entry, creating it blocked; entries of retired devices are pruned.
    fn with_entry<R>(&self, device: &GdkDevice, f: impl FnOnce(&mut GdkMotionHintEntry) -> R) -> R {
        let mut entries = self.0.entries.borrow_mut();
        entries.retain(|entry| {
            entry
                .device
                .upgrade()
                .is_some_and(|device| !device.is_retired())
        });
        let index = match entries
            .iter()
            .position(|entry| entry.device.matches(device))
        {
            Some(index) => index,
            None => {
                entries.push(GdkMotionHintEntry {
                    device: device.downgrade(),
                    connection: None,
                    serial: MOTION_HINT_BLOCKED_SERIAL,
                    pending: 0,
                });
                entries.len() - 1
            }
        };
        f(&mut entries[index])
    }

    pub async fn request(
        &self,
        event: &GdkEvent,
        window: &GdkWindow,
    ) -> Result<bool, GdkMotionHintError> {
        let GdkEventPayload::Motion {
            pointer,
            is_hint: true,
        } = &event.payload
        else {
            return Ok(false);
        };
        if event.event_type != GdkEventType::MotionNotify {
            return Ok(false);
        }
        let device = pointer
            .device
            .as_ref()
            .ok_or(GdkEventError::MissingDevice)?;
        self.validate_device(device)?;
        let event_window = event.get_window().ok_or(GdkEventError::MissingWindow)?;
        if event_window.display() != &self.0.identity
            || window.get_display() != self.0.identity
            || event_window.native_id() != u64::from(window.native_window().id())
        {
            return Err(GdkEventError::ForeignDisplay.into());
        }
        let _rearm = self.begin_rearm(device)?;
        let query_serial = if device
            .motion_hint_needs_query(&event_window)
            .map_err(GdkEventError::Device)?
        {
            let observation = window
                .get_device_position_double(device)
                .await
                .map_err(GdkMotionHintError::Window)?;
            observation.pointer.request_sequence()
        } else {
            None
        };
        if window.is_destroyed() {
            return Err(GdkMotionHintError::Stale);
        }
        self.enable_for_window_after_query(window, device, query_serial)
            .await?;
        Ok(true)
    }

    // The input owner also calls this when initially selecting motion hints;
    // unlike request, initial enabling does not issue a pointer-state query.
    pub async fn enable_for_window(
        &self,
        window: &GdkWindow,
        device: &GdkDevice,
    ) -> Result<(), GdkMotionHintError> {
        let _rearm = self.begin_rearm(device)?;
        self.enable_for_window_after_query(window, device, None)
            .await
    }

    pub(crate) async fn enable_for_window_after_query(
        &self,
        window: &GdkWindow,
        device: &GdkDevice,
        query_serial: Option<u64>,
    ) -> Result<(), GdkMotionHintError> {
        let display = self.native_display()?;
        self.validate_device(device)?;
        if window.get_display() != self.0.identity || window.is_destroyed() {
            return Err(GdkEventError::ForeignDisplay.into());
        }
        let serial = display
            .request_serial_snapshot()
            .await
            .map_err(GdkMotionHintError::Native)?;
        self.validate_device(device)?;
        if window.is_destroyed() || !serial.is_for_window(window.native_window()) {
            return Err(GdkMotionHintError::Stale);
        }
        let boundary = serial.next_sequence().saturating_sub(1);
        let threshold = query_serial.map_or(boundary, |query| query.min(boundary));
        self.with_entry(device, |entry| {
            entry.serial = entry.serial.min(threshold);
            entry.connection = Some(serial);
        });
        Ok(())
    }

    pub(crate) fn begin_rearm(
        &self,
        device: &GdkDevice,
    ) -> Result<GdkMotionRearm, GdkMotionHintError> {
        self.validate_device(device)?;
        self.with_entry(device, |entry| entry.pending += 1);
        Ok(GdkMotionRearm {
            owner: self.clone(),
            device: device.downgrade(),
        })
    }

    // The caller has already resolved the target window. This local path uses
    // its retained logical selection; parent propagation and grabs are separate.
    pub fn admit_window_motion(
        &self,
        queues: &GdkEventQueues,
        observed: &crate::x11::X11ObservedMessage,
        window: &GdkWindow,
    ) -> Result<GdkMotionHintAdmission, GdkMotionHintError> {
        self.admit_observed_motion(queues, observed, window, window.get_events())
    }

    pub fn admit_observed_motion(
        &self,
        queues: &GdkEventQueues,
        observed: &crate::x11::X11ObservedMessage,
        window: &GdkWindow,
        selected: GdkEventMask,
    ) -> Result<GdkMotionHintAdmission, GdkMotionHintError> {
        let serial = observed
            .event_serial()
            .ok_or(GdkMotionHintError::UnqualifiedSerial)?;
        if !serial.is_for_window(window.native_window()) {
            return Err(GdkEventError::ForeignDisplay.into());
        }
        let crate::x11::X11ServerMessage::Event(native) = observed.message() else {
            return Err(GdkEventError::PayloadMismatch.into());
        };
        let event = window
            .translate_motion_event(native)
            .map_err(GdkMotionHintError::Window)?
            .ok_or(GdkEventError::PayloadMismatch)?;
        self.admit_native_motion(queues, event, window, serial.sequence(), selected)
    }

    pub fn admit_native_motion(
        &self,
        queues: &GdkEventQueues,
        mut event: GdkEvent,
        window: &GdkWindow,
        expanded_serial: u64,
        selected: GdkEventMask,
    ) -> Result<GdkMotionHintAdmission, GdkMotionHintError> {
        self.native_display()?;
        if event.event_type != GdkEventType::MotionNotify {
            return Err(GdkEventError::PayloadMismatch.into());
        }
        event.validate_for_display(&self.0.identity)?;
        let event_window = event.get_window().ok_or(GdkEventError::MissingWindow)?;
        if window.is_destroyed()
            || window.get_display() != self.0.identity
            || event_window.native_id() != u64::from(window.native_window().id())
        {
            return Err(GdkEventError::ForeignDisplay.into());
        }
        let GdkEventPayload::Motion { pointer, .. } = &event.payload else {
            return Err(GdkEventError::PayloadMismatch.into());
        };
        let device = pointer.device.clone().ok_or(GdkEventError::MissingDevice)?;
        self.validate_device(&device)?;
        if !selected.selects_motion(pointer.state) {
            return Ok(GdkMotionHintAdmission::Suppressed);
        }
        let hint = selected.contains(GdkEventMask::POINTER_MOTION_HINT);
        if hint {
            let (connection, serial, pending) = {
                let entries = self.0.entries.borrow();
                let entry = entries.iter().find(|entry| entry.device.matches(&device));
                entry.map_or((None, MOTION_HINT_BLOCKED_SERIAL, false), |entry| {
                    (entry.connection, entry.serial, entry.pending != 0)
                })
            };
            if connection
                .is_some_and(|connection| !connection.is_for_window(window.native_window()))
            {
                return Err(GdkEventError::ForeignDisplay.into());
            }
            if pending {
                return Ok(GdkMotionHintAdmission::Deferred(GdkDeferredMotion {
                    event,
                    window: window.clone(),
                    expanded_serial,
                    selected,
                }));
            }
            if connection.is_none() || serial != 0 && expanded_serial < serial {
                return Ok(GdkMotionHintAdmission::Suppressed);
            }
        }
        if let GdkEventPayload::Motion { is_hint, .. } = &mut event.payload {
            *is_hint = hint;
        }
        queues.push_native(&self.0.identity, event)?;
        if hint {
            let mut entries = self.0.entries.borrow_mut();
            if let Some(entry) = entries
                .iter_mut()
                .find(|entry| entry.device.matches(&device))
            {
                entry.serial = MOTION_HINT_BLOCKED_SERIAL;
            }
        }
        Ok(GdkMotionHintAdmission::Queued { hint })
    }
}

/// Backends return owned observations and never run while queue state is borrowed.
/// Polling is explicit and nonblocking; no transport is opened by construction.
pub trait GdkEventPoller {
    fn poll_event(&self, display: &GdkDisplay) -> Result<Option<GdkEvent>, GdkEventError>;
}

pub type GdkEventHandler = Rc<dyn Fn(&GdkEvent)>;

struct DisplayQueue {
    polling: Rc<Cell<bool>>,
    display: GdkDisplay,
    events: VecDeque<GdkEvent>,
    poller: Option<Rc<dyn GdkEventPoller>>,
    // A main-context event source waiting for this display; appends wake it once.
    wakeup: Option<Waker>,
    // GDK's event pause (frame clock flush-events): while paused only the first flushed events
    // are delivered and the backend is not polled.
    paused: u32,
    flushed: usize,
}

impl DisplayQueue {
    fn deliverable(&self) -> bool {
        !self.events.is_empty() && (self.paused == 0 || self.flushed != 0)
    }

    fn pop_deliverable(&mut self) -> Option<GdkEvent> {
        if !self.deliverable() {
            return None;
        }
        self.flushed = self.flushed.saturating_sub(1);
        self.events.pop_front()
    }

    fn remove_at(&mut self, index: usize) -> Option<GdkEvent> {
        if index < self.flushed {
            self.flushed -= 1;
        }
        self.events.remove(index)
    }
}

struct QueueState {
    displays: Vec<DisplayQueue>,
    default: Option<GdkDisplay>,
    handler: Option<GdkEventHandler>,
}

impl QueueState {
    fn queue(&mut self, display: &GdkDisplay) -> Option<&mut DisplayQueue> {
        self.displays
            .iter_mut()
            .find(|queue| &queue.display == display)
    }

    fn take_wakeup(&mut self, display: &GdkDisplay) -> Option<Waker> {
        self.queue(display)?.wakeup.take()
    }
}

/// Wakes a taken event-source waker after the queue borrow has ended.
fn wake(wakeup: Option<Waker>) {
    if let Some(waker) = wakeup {
        waker.wake();
    }
}

#[derive(Clone)]
pub struct GdkEventQueues(Rc<RefCell<QueueState>>);

/// Non-owning queue handle for a display's native poller, avoiding a queue-poller cycle.
#[derive(Clone)]
pub struct WeakGdkEventQueues(std::rc::Weak<RefCell<QueueState>>);

impl WeakGdkEventQueues {
    pub fn upgrade(&self) -> Option<GdkEventQueues> {
        self.0.upgrade().map(GdkEventQueues)
    }
}

impl Default for GdkEventQueues {
    fn default() -> Self {
        Self::new()
    }
}

impl GdkEventQueues {
    pub fn new() -> Self {
        Self(Rc::new(RefCell::new(QueueState {
            displays: Vec::new(),
            default: None,
            handler: None,
        })))
    }

    pub fn add_display(
        &self,
        display: GdkDisplay,
        poller: Option<Rc<dyn GdkEventPoller>>,
    ) -> Result<(), GdkEventError> {
        if display.is_closed() {
            return Err(GdkEventError::DisplayClosed);
        }
        let mut state = self.0.borrow_mut();
        if let Some(queue) = state.queue(&display) {
            let previous = std::mem::replace(&mut queue.poller, poller);
            drop(state);
            drop(previous);
            return Ok(());
        }
        if state.default.is_none() {
            state.default = Some(display.clone());
        }
        state.displays.push(DisplayQueue {
            polling: Rc::new(Cell::new(false)),
            display,
            events: VecDeque::new(),
            poller,
            wakeup: None,
            paused: 0,
            flushed: 0,
        });
        Ok(())
    }

    /// _gdk_event_queue_flush: every event queued now stays deliverable during a pause.
    pub(crate) fn flush_display(&self, display: &GdkDisplay) {
        if let Some(queue) = self.0.borrow_mut().queue(display) {
            queue.flushed = queue.events.len();
        }
    }

    /// _gdk_display_pause_events; false when the display has no queue here.
    pub(crate) fn pause_display(&self, display: &GdkDisplay) -> bool {
        let mut state = self.0.borrow_mut();
        let Some(queue) = state.queue(display) else {
            return false;
        };
        queue.paused += 1;
        true
    }

    /// _gdk_display_unpause_events: the last unpause wakes a waiting source for held events.
    pub(crate) fn unpause_display(&self, display: &GdkDisplay) {
        let wakeup = {
            let mut state = self.0.borrow_mut();
            let Some(queue) = state.queue(display) else {
                return;
            };
            queue.paused = queue.paused.saturating_sub(1);
            if queue.paused == 0 && !queue.events.is_empty() {
                queue.wakeup.take()
            } else {
                None
            }
        };
        wake(wakeup);
    }

    fn display_paused(&self, display: &GdkDisplay) -> bool {
        self.0
            .borrow()
            .displays
            .iter()
            .any(|queue| &queue.display == display && queue.paused != 0)
    }

    /// Registers a display's event-source waker, woken once by an append, handler change or
    /// removal of the display; false when the display has no queue here.
    pub fn watch_display(&self, display: &GdkDisplay, waker: &Waker) -> bool {
        let mut state = self.0.borrow_mut();
        let Some(queue) = state.queue(display) else {
            return false;
        };
        let previous = queue.wakeup.replace(waker.clone());
        drop(state);
        drop(previous);
        true
    }

    /// Wakes the display's waiting event source, as g_main_context_wakeup after a native fetch.
    pub(crate) fn wake_display(&self, display: &GdkDisplay) {
        let wakeup = self.0.borrow_mut().take_wakeup(display);
        wake(wakeup);
    }

    pub fn has_handler(&self) -> bool {
        self.0.borrow().handler.is_some()
    }

    /// gdk_event_source_prepare and check: true when the display has a queued event, polling
    /// its backend once when the queue is empty. Nothing is popped or dispatched.
    pub fn prepare_display(&self, display: &GdkDisplay) -> Result<bool, GdkEventError> {
        if !self.has_display_events(display) && !self.display_paused(display) {
            self.poll_display(display)?;
        }
        Ok(self.has_display_events(display))
    }

    /// gdk_event_source_dispatch: pops one queued display event without polling and passes it
    /// to the handler (consumed even without one, as GDK); false when nothing was queued.
    pub fn dispatch_display_event(&self, display: &GdkDisplay) -> bool {
        let Some(event) = self.pop_display_event(display) else {
            return false;
        };
        let handler = self.0.borrow().handler.clone();
        if let Some(handler) = handler {
            handler(&event);
        }
        true
    }

    pub fn downgrade(&self) -> WeakGdkEventQueues {
        WeakGdkEventQueues(Rc::downgrade(&self.0))
    }

    /// Pops the first queued event of one display without polling its backend.
    pub fn pop_display_event(&self, display: &GdkDisplay) -> Option<GdkEvent> {
        let event = self.0.borrow_mut().queue(display)?.pop_deliverable();
        event
    }

    pub fn has_display_events(&self, display: &GdkDisplay) -> bool {
        self.0
            .borrow()
            .displays
            .iter()
            .any(|queue| &queue.display == display && queue.deliverable())
    }

    pub fn set_default_display(&self, display: &GdkDisplay) -> Result<(), GdkEventError> {
        let mut state = self.0.borrow_mut();
        if state.queue(display).is_none() {
            return Err(GdkEventError::ForeignDisplay);
        }
        state.default = Some(display.clone());
        Ok(())
    }

    pub fn put(&self, event: &GdkEvent) -> Result<(), GdkEventError> {
        let copy = event.copy();
        let mut state = self.0.borrow_mut();
        let display = copy
            .window_display()
            .cloned()
            .or_else(|| state.default.clone())
            .ok_or(GdkEventError::MissingWindow)?;
        copy.validate_for_display(&display)?;
        let queue = state.queue(&display).ok_or(GdkEventError::ForeignDisplay)?;
        if display.is_closed() {
            return Err(GdkEventError::DisplayClosed);
        }
        // The pinned implementation appends despite its public prose saying front.
        queue.events.push_back(copy);
        let wakeup = queue.wakeup.take();
        drop(state);
        wake(wakeup);
        Ok(())
    }

    /// A zero delta can still be queued when successive changes restore the original
    /// state before delivery. No native window-manager operation is submitted.
    pub fn synthesize_window_state(
        &self,
        window: &GdkWindow,
        unset_flags: u32,
        set_flags: u32,
    ) -> Result<(), GdkWindowError> {
        self.synthesize_state(window, unset_flags, set_flags, true)
    }

    /// The state change of a real show or hide: the native map of the window itself decides
    /// its children's viewability, so they are not mapped or unmapped here.
    pub(crate) fn synthesize_mapping_state(
        &self,
        window: &GdkWindow,
        unset_flags: u32,
        set_flags: u32,
    ) -> Result<(), GdkWindowError> {
        self.synthesize_state(window, unset_flags, set_flags, false)
    }

    fn synthesize_state(
        &self,
        window: &GdkWindow,
        unset_flags: u32,
        set_flags: u32,
        reconcile: bool,
    ) -> Result<(), GdkWindowError> {
        let (before, original, send) = window.state_synthesis_source()?;
        let after = (before | set_flags) & !unset_flags;
        if before == after {
            return Ok(());
        }
        let candidates = if reconcile {
            window.prepare_state_viewability(after)?
        } else {
            Vec::new()
        };
        if !send {
            window.commit_synthesized_state(after, before);
            return window.reconcile_state_viewability(candidates);
        }
        let mut event = GdkEvent::new(GdkEventType::WindowState);
        event
            .set_window(Some(window.state_event_window()?))
            .map_err(GdkWindowError::Event)?;
        event.native_window_owner = Some(window.clone());
        let display = window.get_display();
        let native_id = u64::from(window.native_window().id());
        let retired = {
            let mut state = self.0.borrow_mut();
            let queue = state
                .queue(&display)
                .ok_or(GdkWindowError::Event(GdkEventError::ForeignDisplay))?;
            if display.is_closed() {
                return Err(GdkWindowError::Event(GdkEventError::DisplayClosed));
            }
            let pending = queue.events.iter().position(|event| {
                event.event_type == GdkEventType::WindowState
                    && event.get_window().is_some_and(|identity| {
                        identity.display() == &display && identity.native_id() == native_id
                    })
                    && event
                        .native_window_owner
                        .as_ref()
                        .is_none_or(|owner| owner.shares_object_with(window))
            });
            let baseline = if pending.is_some() { original } else { before };
            event.payload = GdkEventPayload::WindowState {
                changed_mask: after ^ baseline,
                new_window_state: after,
            };
            let retired = pending.and_then(|index| queue.remove_at(index));
            window.commit_synthesized_state(after, baseline);
            queue.events.push_back(event);
            (retired, queue.wakeup.take())
        };
        drop(retired.0);
        wake(retired.1);
        window.reconcile_state_viewability(candidates)
    }

    pub fn peek(&self) -> Option<GdkEvent> {
        self.0
            .borrow()
            .displays
            .iter()
            .filter(|queue| !queue.display.is_closed() && queue.deliverable())
            .find_map(|queue| queue.events.front().map(GdkEvent::copy))
    }

    /// Pops the first queued event, polling each display's backend outside the queue borrow.
    pub fn get(&self) -> Result<Option<GdkEvent>, GdkEventError> {
        let displays: Vec<GdkDisplay> = self
            .0
            .borrow()
            .displays
            .iter()
            .map(|queue| queue.display.clone())
            .collect();
        for display in displays {
            if display.is_closed() {
                continue;
            }
            if let Some(event) = self.pop_display_event(&display) {
                return Ok(Some(event));
            }
            if self.display_paused(&display) {
                continue;
            }
            self.poll_display(&display)?;
            if let Some(event) = self.pop_display_event(&display) {
                return Ok(Some(event));
            }
        }
        Ok(None)
    }

    // Polls one display's backend once, outside the queue borrow, and appends what it observed.
    // A display without a poller, or whose poller is already running, is left unchanged.
    fn poll_display(&self, display: &GdkDisplay) -> Result<(), GdkEventError> {
        let (poller, guard) = {
            let mut state = self.0.borrow_mut();
            let Some(queue) = state.queue(display) else {
                return Ok(());
            };
            let Some(poller) = queue.poller.clone().filter(|_| !queue.polling.get()) else {
                return Ok(());
            };
            queue.polling.set(true);
            (poller, EventPollGuard(queue.polling.clone()))
        };
        let observed = poller.poll_event(display)?;
        if let Some(event) = &observed {
            event.validate_for_display(display)?;
        }
        let mut state = self.0.borrow_mut();
        let queue = state.queue(display).ok_or(GdkEventError::ForeignDisplay)?;
        if display.is_closed() {
            return Err(GdkEventError::DisplayClosed);
        }
        let mut wakeup = None;
        if let Some(event) = observed {
            let generated = display.native_click_event(&event)?;
            queue.events.push_back(event);
            queue.events.extend(generated);
            wakeup = queue.wakeup.take();
        }
        drop(state);
        drop(guard);
        wake(wakeup);
        Ok(())
    }

    pub fn remove_display(&self, display: &GdkDisplay) -> bool {
        let mut retired = {
            let mut state = self.0.borrow_mut();
            let Some(index) = state
                .displays
                .iter()
                .position(|queue| &queue.display == display)
            else {
                return false;
            };
            let retired = state.displays.remove(index);
            if state.default.as_ref() == Some(display) {
                state.default = state
                    .displays
                    .iter()
                    .find(|queue| !queue.display.is_closed())
                    .map(|queue| queue.display.clone());
            }
            retired
        };
        let wakeup = retired.wakeup.take();
        drop(retired);
        wake(wakeup);
        true
    }

    /// gdk_event_handler_set; waiting event sources are woken so they start or stop dispatch.
    pub fn handler_set(&self, handler: Option<GdkEventHandler>) {
        let (old, wakeups) = {
            let mut state = self.0.borrow_mut();
            let old = std::mem::replace(&mut state.handler, handler);
            let wakeups: Vec<_> = state
                .displays
                .iter_mut()
                .filter_map(|queue| queue.wakeup.take())
                .collect();
            (old, wakeups)
        };
        drop(old);
        wakeups.into_iter().for_each(Waker::wake);
    }

    pub fn dispatch_next(&self) -> Result<bool, GdkEventError> {
        let Some(event) = self.get()? else {
            return Ok(false);
        };
        let handler = self.0.borrow().handler.clone();
        if let Some(handler) = handler {
            handler(&event);
        }
        Ok(true)
    }

    /// Native backend admission appends the original press before its optional double/triple
    /// copy; ordinary put keeps the pinned behavior and never changes native click history.
    pub fn push_native(&self, display: &GdkDisplay, event: GdkEvent) -> Result<(), GdkEventError> {
        event.validate_for_display(display)?;
        if display.is_closed() {
            return Err(GdkEventError::DisplayClosed);
        }
        let mut state = self.0.borrow_mut();
        let queue = state.queue(display).ok_or(GdkEventError::ForeignDisplay)?;
        let generated = display.native_click_event(&event)?;
        queue.events.push_back(event);
        queue.events.extend(generated);
        let wakeup = state.take_wakeup(display);
        drop(state);
        wake(wakeup);
        Ok(())
    }
}

struct EventPollGuard(Rc<Cell<bool>>);

impl Drop for EventPollGuard {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

const CLICK_PREVIOUS: usize = 0;
const CLICK_FIRST_OF_DOUBLE: usize = 1;

struct GdkClickObservation {
    window: u64,
    lifetime: std::rc::Weak<RefCell<GdkEventWindowDefaults>>,
    button: u32,
    time: u32,
    position: GdkEventPoint,
}

struct GdkDeviceClicks {
    device: Option<WeakGdkDevice>,
    source: Option<WeakGdkDevice>,
    history: [Option<GdkClickObservation>; 2],
}

#[derive(Default)]
pub(crate) struct GdkClickState {
    devices: Vec<GdkDeviceClicks>,
}

impl GdkClickState {
    pub(crate) fn clear(&mut self) {
        self.devices.clear();
    }

    pub(crate) fn remove_device(&mut self, device: &GdkDevice) {
        let matches = |known: &Option<WeakGdkDevice>| {
            known.as_ref().is_some_and(|known| known.matches(device))
        };
        self.devices
            .retain(|entry| !matches(&entry.device) && !matches(&entry.source));
    }

    pub(crate) fn observe(
        &mut self,
        display: &GdkDisplay,
        event: &GdkEvent,
        policy: crate::gdk_desktop::GdkClickPolicy,
    ) -> Result<Option<GdkEvent>, GdkEventError> {
        event.validate_for_display(display)?;
        self.devices.retain_mut(|entry| {
            for click in &mut entry.history {
                if click
                    .as_ref()
                    .is_some_and(|click| click.lifetime.strong_count() == 0)
                {
                    *click = None;
                }
            }
            entry
                .device
                .as_ref()
                .is_none_or(|device| device.upgrade().is_some_and(|device| !device.is_retired()))
        });
        if event.get_event_type() == GdkEventType::Destroy {
            if let Some(window) = event.window.as_ref() {
                let lifetime = Rc::downgrade(&window.defaults);
                for entry in &mut self.devices {
                    if entry.history.iter().flatten().any(|click| {
                        click.window == window.window.native_id()
                            && click.lifetime.ptr_eq(&lifetime)
                    }) {
                        entry.history = [None, None];
                        entry.source = None;
                    }
                }
            }
            return Ok(None);
        }
        if event.get_event_type() != GdkEventType::ButtonPress {
            return Ok(None);
        }
        let window = event.window.as_ref().ok_or(GdkEventError::MissingWindow)?;
        let window_lifetime = Rc::downgrade(&window.defaults);
        let GdkEventPayload::Button { pointer, button } = &event.payload else {
            return Err(GdkEventError::PayloadMismatch);
        };
        let device = event.get_device();
        let source = event.get_source_device();
        if device
            .iter()
            .chain(source.iter())
            .any(GdkDevice::is_retired)
        {
            return Err(GdkEventError::Device(GdkDeviceError::Retired));
        }
        let same =
            |known: &Option<WeakGdkDevice>, current: &Option<GdkDevice>| match (known, current) {
                (None, None) => true,
                (Some(known), Some(current)) => {
                    known.upgrade().is_some_and(|known| &known == current)
                }
                _ => false,
            };
        let index = match self
            .devices
            .iter()
            .position(|entry| same(&entry.device, &device))
        {
            Some(index) => index,
            None => {
                self.devices.push(GdkDeviceClicks {
                    device: device.as_ref().map(GdkDevice::downgrade),
                    source: None,
                    history: [None, None],
                });
                self.devices.len() - 1
            }
        };
        let entry = &mut self.devices[index];
        let same_source = same(&entry.source, &source);
        let matches = |old: Option<&GdkClickObservation>, interval: u32| {
            old.is_some_and(|old| {
                pointer.time < old.time.wrapping_add(interval)
                    && old.window == window.window.native_id()
                    && old.lifetime.ptr_eq(&window_lifetime)
                    && old.lifetime.strong_count() != 0
                    && old.button == *button
                    && same_source
                    && (pointer.position.x - old.position.x).abs() <= f64::from(policy.distance)
                    && (pointer.position.y - old.position.y).abs() <= f64::from(policy.distance)
            })
        };
        let multiple = if matches(
            entry.history[CLICK_FIRST_OF_DOUBLE].as_ref(),
            policy.time_ms.wrapping_mul(DOUBLE_CLICK_COUNT),
        ) {
            entry.history = [None, None];
            entry.source = None;
            Some(GdkEventType::TripleButtonPress)
        } else {
            let double = matches(entry.history[CLICK_PREVIOUS].as_ref(), policy.time_ms);
            entry.history[CLICK_FIRST_OF_DOUBLE] = if double {
                entry.history[CLICK_PREVIOUS].take()
            } else {
                None
            };
            entry.history[CLICK_PREVIOUS] = Some(GdkClickObservation {
                window: window.window.native_id(),
                lifetime: window_lifetime,
                button: *button,
                time: pointer.time,
                position: pointer.position,
            });
            entry.source = source.as_ref().map(GdkDevice::downgrade);
            double.then_some(GdkEventType::DoubleButtonPress)
        };
        Ok(multiple.map(|kind| {
            let mut generated = event.copy();
            generated.event_type = kind;
            generated
        }))
    }
}

/// GTK logical interests are distinct from X11 selection bits. Native consumers
/// select the supported core subset and retain unsupported extension interests.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkEventMask(u32);

impl GdkEventMask {
    pub const EXPOSURE: Self = Self(1 << 1);
    pub const POINTER_MOTION: Self = Self(1 << 2);
    pub const POINTER_MOTION_HINT: Self = Self(1 << 3);
    pub const BUTTON_MOTION: Self = Self(1 << 4);
    pub const BUTTON1_MOTION: Self = Self(1 << 5);
    pub const BUTTON2_MOTION: Self = Self(1 << 6);
    pub const BUTTON3_MOTION: Self = Self(1 << 7);
    pub const BUTTON_PRESS: Self = Self(1 << 8);
    pub const BUTTON_RELEASE: Self = Self(1 << 9);
    pub const KEY_PRESS: Self = Self(1 << 10);
    pub const KEY_RELEASE: Self = Self(1 << 11);
    pub const ENTER_NOTIFY: Self = Self(1 << 12);
    pub const LEAVE_NOTIFY: Self = Self(1 << 13);
    pub const FOCUS_CHANGE: Self = Self(1 << 14);
    pub const STRUCTURE: Self = Self(1 << 15);
    pub const PROPERTY_CHANGE: Self = Self(1 << 16);
    pub const VISIBILITY_NOTIFY: Self = Self(1 << 17);
    pub const PROXIMITY_IN: Self = Self(1 << 18);
    pub const PROXIMITY_OUT: Self = Self(1 << 19);
    pub const SUBSTRUCTURE: Self = Self(1 << 20);
    pub const SCROLL: Self = Self(1 << 21);
    pub const TOUCH: Self = Self(1 << 22);
    pub const SMOOTH_SCROLL: Self = Self(1 << 23);
    pub const TOUCHPAD_GESTURE: Self = Self(1 << 24);
    pub const TABLET_PAD: Self = Self(1 << 25);
    pub const ALL: Self = Self(0x3fffffe);

    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    pub const fn difference(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    pub fn selects_motion(self, state: u32) -> bool {
        let buttons = GDK_BUTTON1_MASK
            | GDK_BUTTON2_MASK
            | GDK_BUTTON3_MASK
            | GDK_BUTTON4_MASK
            | GDK_BUTTON5_MASK;
        self.contains(Self::POINTER_MOTION)
            || self.contains(Self::BUTTON_MOTION) && state & buttons != 0
            || self.contains(Self::BUTTON1_MOTION) && state & GDK_BUTTON1_MASK != 0
            || self.contains(Self::BUTTON2_MOTION) && state & GDK_BUTTON2_MASK != 0
            || self.contains(Self::BUTTON3_MOTION) && state & GDK_BUTTON3_MASK != 0
    }

    pub fn core_selection(self) -> (crate::x11::X11EventMask, Self) {
        self.core_selection_for_window(false)
    }

    pub(crate) fn core_selection_for_window(
        self,
        native_hints: bool,
    ) -> (crate::x11::X11EventMask, Self) {
        let mappings = [
            (Self::EXPOSURE, 1 << 15),
            (Self::POINTER_MOTION, 1 << 6),
            (Self::BUTTON_PRESS, 1 << 2),
            (Self::BUTTON_RELEASE, 1 << 3),
            (Self::KEY_PRESS, 1 << 0),
            (Self::KEY_RELEASE, 1 << 1),
            (Self::ENTER_NOTIFY, 1 << 4),
            (Self::LEAVE_NOTIFY, 1 << 5),
            (Self::FOCUS_CHANGE, 1 << 21),
            (Self::STRUCTURE, 1 << 17),
            (Self::PROPERTY_CHANGE, 1 << 22),
            (
                Self::VISIBILITY_NOTIFY,
                crate::x11::X11EventMask::VISIBILITY.bits(),
            ),
            (
                Self::SUBSTRUCTURE,
                crate::x11::X11EventMask::SUBSTRUCTURE.bits(),
            ),
            (Self::SCROLL, 1 << 2),
        ];
        let mut native = 0;
        // Owned GDK windows implement hints in the event proxy, never by
        // throttling the shared native X11 window with PointerMotionHintMask.
        let mut supported = self.0 & Self::POINTER_MOTION_HINT.0;
        if native_hints && self.contains(Self::POINTER_MOTION_HINT) {
            native |= crate::x11::X11EventMask::POINTER_MOTION_HINT.bits();
        }
        for (logical, wire) in mappings {
            if self.0 & logical.0 != 0 {
                native |= wire;
                supported |= logical.0;
            }
        }
        let motions = [
            (Self::BUTTON_MOTION, 1 << 13),
            (Self::BUTTON1_MOTION, 1 << 8),
            (Self::BUTTON2_MOTION, 1 << 9),
            (Self::BUTTON3_MOTION, 1 << 10),
        ];
        for (logical, wire) in motions {
            if self.0 & logical.0 != 0 {
                native |= wire;
                supported |= logical.0;
            }
        }
        (
            crate::x11::X11EventMask::from_bits(native).expect("supported core mapping"),
            Self(self.0 & !supported),
        )
    }

    /// The logical interests a raw core selection stands for. ButtonPress also stands for scroll,
    /// which the core protocol reports as wheel presses; native hint throttling is not one.
    pub(crate) fn from_core_selection(mask: crate::x11::X11EventMask) -> Self {
        let mappings = [
            (1 << 0, Self::KEY_PRESS),
            (1 << 1, Self::KEY_RELEASE),
            (1 << 2, Self::BUTTON_PRESS.union(Self::SCROLL)),
            (1 << 3, Self::BUTTON_RELEASE),
            (1 << 4, Self::ENTER_NOTIFY),
            (1 << 5, Self::LEAVE_NOTIFY),
            (1 << 6, Self::POINTER_MOTION),
            (1 << 8, Self::BUTTON1_MOTION),
            (1 << 9, Self::BUTTON2_MOTION),
            (1 << 10, Self::BUTTON3_MOTION),
            (1 << 13, Self::BUTTON_MOTION),
            (1 << 15, Self::EXPOSURE),
            (
                crate::x11::X11EventMask::VISIBILITY.bits(),
                Self::VISIBILITY_NOTIFY,
            ),
            (crate::x11::X11EventMask::STRUCTURE.bits(), Self::STRUCTURE),
            (
                crate::x11::X11EventMask::SUBSTRUCTURE.bits(),
                Self::SUBSTRUCTURE,
            ),
            (1 << 21, Self::FOCUS_CHANGE),
            (
                crate::x11::X11EventMask::PROPERTY_CHANGED.bits(),
                Self::PROPERTY_CHANGE,
            ),
        ];
        mappings
            .into_iter()
            .filter(|(wire, _)| mask.bits() & wire != 0)
            .fold(Self::default(), |selected, (_, logical)| {
                selected.union(logical)
            })
    }
}
