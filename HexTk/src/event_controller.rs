//! Module: hex_toolkit.event_controller
//! Purpose: Attach and dispatch owning key, motion, scroll, pad and custom event controllers.
//! Created: 2026-10-25
//! Architecture: Widgets retain controllers; controllers weakly refer to widgets. GdkEvent
//! delivery runs outside owner borrows with phase/grab checks. A weak window registry maps
//! fractional coordinates through widget ancestry and native-parent offsets; policy crossings
//! walk native ancestry and deliver synthesized crossings. Raw XI2 integration is separate.
//! Provenance: GTK 3.24.52 event controller sources, LGPL-2.0-or-later.

use crate::gdk_device::{GdkDevice, GdkDeviceWindow, GdkInputSource};
use crate::gdk_event::{
    GdkCrossingMode, GdkEvent, GdkEventMask, GdkEventPayload, GdkEventPoint, GdkEventType,
    GdkEventWindow, GdkNotifyType, GdkPointerEvent, GdkScrollDirection,
};
use crate::gdk_window::{GdkWindow, GdkWindowError, GdkWindowParent, WeakGdkWindow};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{WeakWidgetState, WidgetError, WidgetState};
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

pub const SCROLL_HISTORY_MILLISECONDS: u32 = 150;
const MILLISECONDS_PER_SECOND: f64 = 1000.0;
pub const DEFAULT_NATIVE_CROSSING_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum PropagationPhase {
    #[default]
    None,
    Capture,
    Bubble,
    Target,
}

#[derive(Debug)]
pub enum ControllerError {
    Widget(WidgetError),
    Expired,
    /// A registered window, its owner or its display is gone or no longer matches.
    StaleOperation,
    InvalidEvent,
    WrongProperty,
    MissingCurrentEvent,
    MissingCoordinates,
    UnsupportedCoordinates,
    Native(GdkWindowError),
    DeviceQuery(crate::gdk_device::GdkDeviceQueryError),
    DuplicateWindow,
    InputMethod(crate::im_context::ImError),
    WidgetNative(crate::widget::WidgetNativeError),
    Timing(crate::context::ContextError),
    FutureWait(crate::context::ContextFutureError),
}

impl std::fmt::Display for ControllerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "event controller: {self:?}")
    }
}

impl std::error::Error for ControllerError {}

impl From<WidgetError> for ControllerError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<GdkWindowError> for ControllerError {
    fn from(error: GdkWindowError) -> Self {
        Self::Native(error)
    }
}

#[derive(Clone)]
pub enum ControllerProperty {
    Phase(PropagationPhase),
    Widget(Option<WidgetState>),
}

pub trait EventControllerClass {
    /// Receives the event runtime's timers when the owning widget joins a runtime.
    fn set_runtime_timing(
        &self,
        _controller: &EventController,
        _service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), ControllerError> {
        Ok(())
    }

    fn filter_event(&self, _controller: &EventController, _event: &GdkEvent) -> bool {
        false
    }

    fn handle_event(
        &self,
        _controller: &EventController,
        _event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        Ok(false)
    }

    fn reset(&self, _controller: &EventController) -> Result<(), ControllerError> {
        Ok(())
    }

    /// The widget was destroyed: the controller is already detached (GTK's dispose drops it
    /// silently); release timers without emitting anything.
    fn widget_destroyed(&self, _controller: &EventController) {}

    /// The concrete class, so the crate's own controller kinds recognize their siblings.
    fn as_any(&self) -> Option<&dyn std::any::Any> {
        None
    }
}

/// Slot of a stand-in for a GTK subclass event vfunc around the bubble controllers: Before runs
/// first and may skip them, After (bindings) only if unhandled; KeysAfter: After for keys only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ClassHandlerSlot {
    BeforeChainUp,
    AfterChainUp,
    KeysAfterChainUp,
}

impl ClassHandlerSlot {
    fn for_event(self, event: &GdkEvent) -> Option<Self> {
        let key = matches!(
            event.get_event_type(),
            GdkEventType::KeyPress | GdkEventType::KeyRelease
        );
        match self {
            Self::KeysAfterChainUp if key => Some(Self::AfterChainUp),
            Self::KeysAfterChainUp => None,
            slot => Some(slot),
        }
    }
}

struct ControllerInner {
    widget: WeakWidgetState,
    attached: Cell<bool>,
    phase: Cell<PropagationPhase>,
    class_slot: Cell<Option<ClassHandlerSlot>>,
    event_mask: Cell<GdkEventMask>,
    class: Rc<dyn EventControllerClass>,
    changed: Signal<PropagationPhase>,
}

#[derive(Clone)]
pub struct EventController(Rc<ControllerInner>);

#[derive(Clone)]
pub struct WeakEventController(Weak<ControllerInner>);

impl WeakEventController {
    pub fn upgrade(&self) -> Option<EventController> {
        self.0.upgrade().map(EventController)
    }
}

impl EventController {
    pub(crate) fn bind_runtime_timing(
        &self,
        service: crate::context::WeakRuntimeTimingService,
    ) -> Result<(), ControllerError> {
        self.0.class.set_runtime_timing(self, service)
    }

    pub fn with_class(
        widget: &WidgetState,
        class: Rc<dyn EventControllerClass>,
    ) -> Result<Self, ControllerError> {
        Self::with_class_mask(widget, class, GdkEventMask::default())
    }

    pub(crate) fn with_class_mask(
        widget: &WidgetState,
        class: Rc<dyn EventControllerClass>,
        mask: GdkEventMask,
    ) -> Result<Self, ControllerError> {
        widget.ensure_live()?;
        let controller = Self(Rc::new(ControllerInner {
            widget: widget.downgrade(),
            attached: Cell::new(true),
            phase: Cell::new(PropagationPhase::Bubble),
            class_slot: Cell::new(None),
            event_mask: Cell::new(mask),
            class,
            changed: Signal::new(),
        }));
        widget.attach_event_controller(controller.clone())?;
        Ok(controller)
    }

    pub fn detach(&self) -> Result<bool, ControllerError> {
        let detached = self
            .get_widget()
            .is_some_and(|widget| widget.detach_event_controller(self));
        if detached {
            self.0.attached.set(false);
            self.reset()?;
        }
        Ok(detached)
    }

    pub fn downgrade(&self) -> WeakEventController {
        WeakEventController(Rc::downgrade(&self.0))
    }

    /// Widget destruction: as GTK's widget dispose, the controller loses its widget without a
    /// reset, so no cancel or end is emitted; get_widget answers None from now on.
    pub(crate) fn widget_destroyed(&self) {
        self.0.attached.set(false);
        self.0.class.widget_destroyed(self);
    }

    pub(crate) fn class_any(&self) -> Option<&dyn std::any::Any> {
        self.0.class.as_any()
    }

    pub fn same_controller(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn get_widget(&self) -> Option<WidgetState> {
        self.0
            .attached
            .get()
            .then(|| self.0.widget.upgrade())
            .flatten()
    }

    pub fn event_mask(&self) -> GdkEventMask {
        self.0.event_mask.get()
    }

    pub(crate) fn set_event_mask(&self, mask: GdkEventMask) {
        self.0.event_mask.set(mask);
    }

    /// Moves a bubble-phase crate controller into a GTK class-handler slot.
    pub(crate) fn run_as_class_handler(&self, slot: ClassHandlerSlot) {
        self.0.class_slot.set(Some(slot));
    }

    fn class_slot_for(&self, event: &GdkEvent) -> Option<ClassHandlerSlot> {
        self.0.class_slot.get()?.for_event(event)
    }

    pub fn get_propagation_phase(&self) -> PropagationPhase {
        self.0.phase.get()
    }

    /// Entering PropagationPhase::None resets the controller, as in GTK.
    pub fn set_propagation_phase(&self, phase: PropagationPhase) -> Result<(), ControllerError> {
        if self.0.phase.replace(phase) == phase {
            return Ok(());
        }
        if phase == PropagationPhase::None {
            self.0.class.reset(self)?;
        }
        self.0.changed.emit(&phase);
        Ok(())
    }

    pub fn get_property(&self, name: &str) -> Result<ControllerProperty, ControllerError> {
        match name {
            "propagation-phase" => Ok(ControllerProperty::Phase(self.get_propagation_phase())),
            "widget" => Ok(ControllerProperty::Widget(self.get_widget())),
            _ => Err(ControllerError::WrongProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ControllerProperty,
    ) -> Result<(), ControllerError> {
        match (name, value) {
            ("propagation-phase", ControllerProperty::Phase(phase)) => {
                self.set_propagation_phase(phase)
            }
            _ => Err(ControllerError::WrongProperty),
        }
    }

    pub fn connect_phase_changed(
        &self,
        callback: impl Fn(&PropagationPhase) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    pub fn handle_event(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        self.get_widget()
            .ok_or(ControllerError::Expired)?
            .ensure_live()?;
        if self.0.class.filter_event(self, event) {
            return Ok(false);
        }
        self.0.class.handle_event(self, event)
    }

    /// Reset does not require a live widget.
    pub fn reset(&self) -> Result<(), ControllerError> {
        self.0.class.reset(self)
    }

    pub fn event_point(&self, event: &GdkEvent) -> Result<GdkEventPoint, ControllerError> {
        let widget = self.get_widget().ok_or(ControllerError::Expired)?;
        widget
            .event_coordinates()?
            .ok_or(ControllerError::MissingCoordinates)?
            .point(event, &widget)
    }
}

// Policy crossings describe an effective-pointer change after a grab or state transition; filtering
// the old recipient by its new shadow/sensitivity would suppress the leave that clears its state.
fn controller_widget_shadowed(
    widget: &WidgetState,
    event: &GdkEvent,
    class_handler: bool,
) -> Result<bool, WidgetError> {
    if event.send_event()
        && matches!(
            event.payload(),
            GdkEventPayload::Crossing { mode, .. }
                if *mode == GdkCrossingMode::GtkGrab as u32
                    || *mode == GdkCrossingMode::GtkUngrab as u32
                    || *mode == GdkCrossingMode::StateChanged as u32
        )
    {
        widget.ensure_ancestry_live()?;
        Ok(false)
    } else {
        // A class stand-in is GTK's own event vfunc, which gtk_widget_event still runs on a
        // hidden realized widget; added controllers keep the visibility admission.
        if class_handler {
            widget.ensure_ancestry_live()?;
            if !widget.is_effectively_sensitive() {
                return Err(WidgetError::Insensitive);
            }
        } else {
            widget.ensure_interactive()?;
        }
        widget.event_is_shadowed(event.get_device().as_ref())
    }
}

/// _gtk_widget_run_controllers, newest first, results ORed; attached-during ones wait, detached
/// skip. Bubble is GtkWidget's chained-up handler, with class stand-ins in their slots.
pub(crate) fn dispatch_widget(
    widget: &WidgetState,
    event: &GdkEvent,
    phase: PropagationPhase,
) -> bool {
    match phase {
        PropagationPhase::None => false,
        PropagationPhase::Bubble => {
            run_controllers(widget, event, phase, Some(ClassHandlerSlot::BeforeChainUp))
                || run_controllers(widget, event, phase, None)
                || run_controllers(widget, event, phase, Some(ClassHandlerSlot::AfterChainUp))
        }
        _ => run_controllers(widget, event, phase, None),
    }
}

fn run_controllers(
    widget: &WidgetState,
    event: &GdkEvent,
    phase: PropagationPhase,
    slot: Option<ClassHandlerSlot>,
) -> bool {
    let mut handled = false;
    for controller in widget.event_controllers() {
        if widget.is_destroyed()
            || controller_widget_shadowed(widget, event, slot.is_some()).unwrap_or(true)
        {
            break;
        }
        let in_slot = || {
            let own = match controller.get_propagation_phase() {
                PropagationPhase::Bubble => controller.class_slot_for(event),
                _ => None,
            };
            own == slot
        };
        // A callback may have detached a controller later in this snapshot.
        if controller.get_propagation_phase() != phase
            || !in_slot()
            || !widget
                .event_controllers()
                .iter()
                .any(|current| current.same_controller(&controller))
        {
            continue;
        }
        if let Ok(true) = controller.handle_event(event) {
            handled = true;
        }
    }
    handled
}

#[derive(Clone, Copy, Debug)]
pub struct ControllerKeyEvent {
    pub keyval: u32,
    pub keycode: u16,
    pub state: u32,
}

pub trait ControllerInputMethod {
    fn filter_keypress(&self, event: &GdkEvent) -> bool;

    fn filter_keypress_result(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        Ok(self.filter_keypress(event))
    }

    fn reset(&self) -> Result<(), ControllerError> {
        Ok(())
    }

    fn as_im_context(&self) -> Option<crate::im_context::ImContext> {
        None
    }
}

struct KeyInner {
    modifiers: Cell<u32>,
    current: RefCell<Vec<GdkEvent>>,
    pressed: RefCell<Vec<u32>>,
    input_method: RefCell<Option<Rc<dyn ControllerInputMethod>>>,
    focus_in: Signal<()>,
    focus_out: Signal<()>,
    im_update: Signal<()>,
    key_pressed: Signal<ControllerKeyEvent, bool>,
    key_released: Signal<ControllerKeyEvent>,
    modifiers_changed: Signal<u32, bool>,
}

// Keeps the dispatched key event current for get_group and forward while handlers run.
struct CurrentKeyEvent<'a>(&'a RefCell<Vec<GdkEvent>>);

impl Drop for CurrentKeyEvent<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

impl EventControllerClass for KeyInner {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        if let GdkEventPayload::Focus { in_ } = event.payload() {
            if *in_ {
                self.focus_in.emit(&());
            } else {
                self.focus_out.emit(&());
            }
            return Ok(false);
        }
        let event_type = event.get_event_type();
        let key = match event.payload() {
            GdkEventPayload::Key {
                keyval,
                hardware_keycode,
                state,
                ..
            } if matches!(
                event_type,
                GdkEventType::KeyPress | GdkEventType::KeyRelease
            ) =>
            {
                ControllerKeyEvent {
                    keyval: *keyval,
                    keycode: *hardware_keycode,
                    state: *state,
                }
            }
            _ => return Ok(false),
        };
        let method = self.input_method.borrow().clone();
        if let Some(method) = method {
            if method.filter_keypress_result(event)? {
                self.im_update.emit(&());
                return Ok(true);
            }
        }
        self.current.borrow_mut().push(event.copy());
        let _current = CurrentKeyEvent(&self.current);
        if self.modifiers.replace(key.state) != key.state {
            self.modifiers_changed.emit_all(&key.state);
        }
        if event_type == GdkEventType::KeyPress {
            let handled = self.key_pressed.emit_handled(&key).is_some();
            let mut pressed = self.pressed.borrow_mut();
            if handled && !pressed.contains(&key.keyval) {
                pressed.push(key.keyval);
            }
            Ok(handled)
        } else {
            self.key_released.emit(&key);
            let mut pressed = self.pressed.borrow_mut();
            let handled = pressed.iter().position(|value| *value == key.keyval);
            if let Some(index) = handled {
                pressed.remove(index);
            }
            // The source hash-set lookup of the zero key returns a null value.
            Ok(handled.is_some() && key.keyval != 0)
        }
    }

    // GtkEventControllerKey has no reset: held keys, the modifier state and the current event
    // survive it, so a later release of a handled press is still reported handled.
    fn reset(&self, _controller: &EventController) -> Result<(), ControllerError> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct EventControllerKey {
    controller: EventController,
    inner: Rc<KeyInner>,
}

impl EventControllerKey {
    pub fn new(widget: &WidgetState) -> Result<Self, ControllerError> {
        let inner = Rc::new(KeyInner {
            modifiers: Cell::new(0),
            current: RefCell::new(Vec::new()),
            pressed: RefCell::new(Vec::new()),
            input_method: RefCell::new(None),
            focus_in: Signal::new(),
            focus_out: Signal::new(),
            im_update: Signal::new(),
            key_pressed: Signal::new(),
            key_released: Signal::new(),
            modifiers_changed: Signal::new(),
        });
        let controller = EventController::with_class(widget, inner.clone())?;
        Ok(Self { controller, inner })
    }

    pub fn controller(&self) -> EventController {
        self.controller.clone()
    }

    pub fn get_group(&self) -> u32 {
        match self.inner.current.borrow().last().map(GdkEvent::payload) {
            Some(GdkEventPayload::Key { group, .. }) => u32::from(*group),
            _ => 0,
        }
    }

    pub fn get_im_context(&self) -> Option<Rc<dyn ControllerInputMethod>> {
        self.inner.input_method.borrow().clone()
    }

    /// Resets the previous method before replacing it.
    pub fn set_im_context(
        &self,
        method: Option<Rc<dyn ControllerInputMethod>>,
    ) -> Result<(), ControllerError> {
        if let Some(previous) = self.get_im_context() {
            previous.reset()?;
        }
        drop(self.inner.input_method.replace(method));
        Ok(())
    }

    pub fn set_im_context_object(
        &self,
        context: Option<&crate::im_context::ImContext>,
    ) -> Result<(), ControllerError> {
        self.set_im_context(
            context.map(|context| Rc::new(context.clone()) as Rc<dyn ControllerInputMethod>),
        )
    }

    pub fn get_im_context_object(&self) -> Option<crate::im_context::ImContext> {
        self.get_im_context()?.as_im_context()
    }

    /// Re-dispatches the current key event to widget: capture controllers, then the widget's
    /// event signals. Returns whether it was handled.
    pub fn forward(&self, widget: &WidgetState) -> Result<bool, ControllerError> {
        let event = self
            .inner
            .current
            .borrow()
            .last()
            .map(GdkEvent::copy)
            .ok_or(ControllerError::MissingCurrentEvent)?;
        widget.ensure_live()?;
        if !widget.get_realized() {
            widget.realize().map_err(ControllerError::WidgetNative)?;
        }
        if dispatch_widget(widget, &event, PropagationPhase::Capture) {
            return Ok(true);
        }
        widget.ensure_live()?;
        Ok(widget.emit_event(&event, true))
    }

    pub fn connect_focus_in(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.focus_in.connect(callback)
    }

    pub fn connect_focus_out(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.focus_out.connect(callback)
    }

    pub fn connect_im_update(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.im_update.connect(callback)
    }

    pub fn connect_key_pressed(
        &self,
        callback: impl Fn(&ControllerKeyEvent) -> bool + 'static,
    ) -> HandlerId {
        self.inner.key_pressed.connect(callback)
    }

    pub fn connect_key_released(
        &self,
        callback: impl Fn(&ControllerKeyEvent) + 'static,
    ) -> HandlerId {
        self.inner.key_released.connect(callback)
    }

    pub fn connect_modifiers(&self, callback: impl Fn(&u32) -> bool + 'static) -> HandlerId {
        self.inner.modifiers_changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.focus_in.disconnect(id)
            || self.inner.focus_out.disconnect(id)
            || self.inner.im_update.disconnect(id)
            || self.inner.key_pressed.disconnect(id)
            || self.inner.key_released.disconnect(id)
            || self.inner.modifiers_changed.disconnect(id)
    }
}

const SHORTCUT_MODIFIER_MASK: u32 = crate::accelerator::ACCEL_SHIFT
    | crate::accelerator::ACCEL_CONTROL
    | crate::accelerator::ACCEL_ALT
    | crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER
    | crate::accelerator::ACCEL_META;

fn normalize_shortcut_keyval(keyval: u32) -> u32 {
    if (b'A' as u32..=b'Z' as u32).contains(&keyval) {
        keyval + (b'a' as u32 - b'A' as u32)
    } else {
        keyval
    }
}

/// Handle returned by [`WidgetState::intercept_key_press`] and [`WidgetState::intercept_shortcut`].
#[derive(Clone)]
pub struct ShortcutInterceptor {
    controller: EventController,
    handler: HandlerId,
}

impl ShortcutInterceptor {
    pub fn handler_id(&self) -> HandlerId {
        self.handler
    }

    pub fn detach(&self) -> Result<bool, ControllerError> {
        self.controller.detach()
    }
}

impl WidgetState {
    /// Installs a capture-phase key-press interceptor on this widget.
    ///
    /// Runs before descendant widgets and default widget bindings (such as `TextView`
    /// editing/clipboard shortcuts). Returning `true` consumes the key event; returning
    /// `false` lets normal dispatch continue.
    pub fn intercept_key_press(
        &self,
        callback: impl Fn(u32, u32) -> bool + 'static,
    ) -> Result<ShortcutInterceptor, ControllerError> {
        let key = EventControllerKey::new(self)?;
        let controller = key.controller();
        controller.set_propagation_phase(PropagationPhase::Capture)?;
        let handler = key.connect_key_pressed(move |event| callback(event.keyval, event.state));
        Ok(ShortcutInterceptor {
            controller,
            handler,
        })
    }

    /// Installs a capture-phase shortcut interceptor matching `modifiers` and `keyval`.
    ///
    /// Lock bits (CapsLock/NumLock) are ignored, and ASCII letter keyvals are matched
    /// case-insensitively. Returning `true` consumes the event; returning `false` falls
    /// through to normal widget handling.
    pub fn intercept_shortcut(
        &self,
        modifiers: u32,
        keyval: u32,
        callback: impl Fn() -> bool + 'static,
    ) -> Result<ShortcutInterceptor, ControllerError> {
        let want_mods = modifiers & SHORTCUT_MODIFIER_MASK;
        let want_key = normalize_shortcut_keyval(keyval);
        self.intercept_key_press(move |pressed_keyval, state| {
            let mods = state & SHORTCUT_MODIFIER_MASK;
            mods == want_mods && normalize_shortcut_keyval(pressed_keyval) == want_key && callback()
        })
    }
}

struct MotionInner {
    enter: Signal<GdkEventPoint>,
    motion: Signal<GdkEventPoint>,
    leave: Signal<()>,
}

impl EventControllerClass for MotionInner {
    fn handle_event(
        &self,
        controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        match event.get_event_type() {
            GdkEventType::EnterNotify => self.enter.emit(&motion_point(controller, event)?),
            GdkEventType::LeaveNotify => self.leave.emit(&()),
            GdkEventType::MotionNotify => self.motion.emit(&motion_point(controller, event)?),
            _ => {}
        }
        Ok(false)
    }
}

// GTK's motion controller reports gdk_event_get_coords; a widget without event coordinates
// (not realized on a native display) gets those raw coordinates too.
fn motion_point(
    controller: &EventController,
    event: &GdkEvent,
) -> Result<GdkEventPoint, ControllerError> {
    match controller.event_point(event) {
        Err(ControllerError::MissingCoordinates) => {
            event.get_coords().ok_or(ControllerError::InvalidEvent)
        }
        other => other,
    }
}

#[derive(Clone)]
pub struct EventControllerMotion {
    controller: EventController,
    inner: Rc<MotionInner>,
}

impl EventControllerMotion {
    pub fn new(widget: &WidgetState) -> Result<Self, ControllerError> {
        let inner = Rc::new(MotionInner {
            enter: Signal::new(),
            motion: Signal::new(),
            leave: Signal::new(),
        });
        let controller = EventController::with_class(widget, inner.clone())?;
        Ok(Self { controller, inner })
    }

    pub fn controller(&self) -> EventController {
        self.controller.clone()
    }

    pub fn connect_enter(&self, callback: impl Fn(&GdkEventPoint) + 'static) -> HandlerId {
        self.inner.enter.connect(callback)
    }

    pub fn connect_motion(&self, callback: impl Fn(&GdkEventPoint) + 'static) -> HandlerId {
        self.inner.motion.connect(callback)
    }

    pub fn connect_leave(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.leave.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.enter.disconnect(id)
            || self.inner.motion.disconnect(id)
            || self.inner.leave.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ControllerScrollFlags(u8);

impl ControllerScrollFlags {
    pub const NONE: Self = Self(0);
    pub const VERTICAL: Self = Self(1);
    pub const HORIZONTAL: Self = Self(2);
    pub const DISCRETE: Self = Self(4);
    pub const KINETIC: Self = Self(8);
    pub const BOTH_AXES: Self = Self(3);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Default)]
struct ScrollState {
    active: bool,
    remainder: GdkEventPoint,
    history: VecDeque<(u32, GdkEventPoint)>,
}

impl ScrollState {
    // Kinetic velocity over the retained history window, in units per second.
    fn take_velocity(&mut self) -> GdkEventPoint {
        let elapsed = self
            .history
            .front()
            .zip(self.history.back())
            .map_or(0, |(first, last)| last.0.wrapping_sub(first.0));
        let (x, y) = self
            .history
            .drain(..)
            .fold((0.0, 0.0), |(x, y), (_, point)| (x + point.x, y + point.y));
        if elapsed == 0 {
            return GdkEventPoint::default();
        }
        let scale = MILLISECONDS_PER_SECOND / f64::from(elapsed);
        GdkEventPoint {
            x: x * scale,
            y: y * scale,
        }
    }
}

struct ScrollInner {
    flags: Cell<ControllerScrollFlags>,
    state: RefCell<ScrollState>,
    scroll: Signal<GdkEventPoint>,
    begin: Signal<()>,
    end: Signal<()>,
    decelerate: Signal<GdkEventPoint>,
    changed: Signal<ControllerScrollFlags>,
}

impl EventControllerClass for ScrollInner {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        let GdkEventPayload::Scroll {
            direction,
            delta,
            is_stop,
            ..
        } = event.payload()
        else {
            return Ok(false);
        };
        let flags = self.flags.get();
        if !flags.contains(ControllerScrollFlags::VERTICAL)
            && !flags.contains(ControllerScrollFlags::HORIZONTAL)
        {
            return Ok(false);
        }
        let smooth = *direction == GdkScrollDirection::Smooth;
        let mut point = match direction {
            GdkScrollDirection::Up => GdkEventPoint { x: 0.0, y: -1.0 },
            GdkScrollDirection::Down => GdkEventPoint { x: 0.0, y: 1.0 },
            GdkScrollDirection::Left => GdkEventPoint { x: -1.0, y: 0.0 },
            GdkScrollDirection::Right => GdkEventPoint { x: 1.0, y: 0.0 },
            GdkScrollDirection::Smooth => *delta,
        };
        if !point.x.is_finite() || !point.y.is_finite() {
            return Err(ControllerError::InvalidEvent);
        }
        let start = smooth
            && !self.state.borrow().active
            && event.get_source_device().is_some_and(|device| {
                matches!(
                    device.get_source(),
                    GdkInputSource::Touchpad | GdkInputSource::Trackpoint
                )
            });
        if start {
            self.begin.emit(&());
            let mut state = self.state.borrow_mut();
            state.active = true;
            state.history.clear();
        }
        if !flags.contains(ControllerScrollFlags::VERTICAL) {
            point.y = 0.0;
        }
        if !flags.contains(ControllerScrollFlags::HORIZONTAL) {
            point.x = 0.0;
        }
        if smooth && flags.contains(ControllerScrollFlags::DISCRETE) {
            let mut state = self.state.borrow_mut();
            state.remainder.x += point.x;
            state.remainder.y += point.y;
            point = GdkEventPoint {
                x: state.remainder.x.trunc(),
                y: state.remainder.y.trunc(),
            };
            state.remainder.x -= point.x;
            state.remainder.y -= point.y;
        }
        if point.x != 0.0 || point.y != 0.0 {
            self.scroll.emit(&point);
        }
        if smooth && flags.contains(ControllerScrollFlags::KINETIC) {
            let time = event.get_time();
            let mut state = self.state.borrow_mut();
            while state
                .history
                .front()
                .is_some_and(|(old, _)| time.wrapping_sub(*old) > SCROLL_HISTORY_MILLISECONDS)
            {
                state.history.pop_front();
            }
            state.history.push_back((time, point));
        }
        if self.state.borrow().active && *is_stop {
            self.end.emit(&());
            let velocity = {
                let mut state = self.state.borrow_mut();
                state.active = false;
                state.take_velocity()
            };
            if flags.contains(ControllerScrollFlags::KINETIC) {
                self.decelerate.emit(&velocity);
            }
        }
        Ok(true)
    }

    fn reset(&self, _controller: &EventController) -> Result<(), ControllerError> {
        *self.state.borrow_mut() = ScrollState::default();
        Ok(())
    }
}

#[derive(Clone)]
pub struct EventControllerScroll {
    controller: EventController,
    inner: Rc<ScrollInner>,
}

impl EventControllerScroll {
    pub fn new(
        widget: &WidgetState,
        flags: ControllerScrollFlags,
    ) -> Result<Self, ControllerError> {
        let inner = Rc::new(ScrollInner {
            flags: Cell::new(flags),
            state: RefCell::new(ScrollState::default()),
            scroll: Signal::new(),
            begin: Signal::new(),
            end: Signal::new(),
            decelerate: Signal::new(),
            changed: Signal::new(),
        });
        let controller = EventController::with_class_mask(
            widget,
            inner.clone(),
            GdkEventMask::SCROLL.union(GdkEventMask::SMOOTH_SCROLL),
        )?;
        Ok(Self { controller, inner })
    }

    pub fn controller(&self) -> EventController {
        self.controller.clone()
    }

    pub fn get_flags(&self) -> ControllerScrollFlags {
        self.inner.flags.get()
    }

    pub fn set_flags(&self, flags: ControllerScrollFlags) {
        if self.inner.flags.replace(flags) != flags {
            self.inner.changed.emit(&flags);
        }
    }

    pub fn connect_scroll(&self, callback: impl Fn(&GdkEventPoint) + 'static) -> HandlerId {
        self.inner.scroll.connect(callback)
    }

    pub fn connect_scroll_begin(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.begin.connect(callback)
    }

    pub fn connect_scroll_end(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.inner.end.connect(callback)
    }

    pub fn connect_decelerate(&self, callback: impl Fn(&GdkEventPoint) + 'static) -> HandlerId {
        self.inner.decelerate.connect(callback)
    }

    pub fn connect_flags_changed(
        &self,
        callback: impl Fn(&ControllerScrollFlags) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.scroll.disconnect(id)
            || self.inner.begin.disconnect(id)
            || self.inner.end.disconnect(id)
            || self.inner.decelerate.disconnect(id)
            || self.inner.changed.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum PadActionType {
    Button,
    Ring,
    Strip,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PadActionEntry {
    pub action_type: PadActionType,
    pub index: i32,
    pub mode: i32,
    pub label: String,
    pub action_name: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PadControllerProperty {
    ActionGroup,
    Pad,
}

#[derive(Clone)]
pub enum PadControllerPropertyValue {
    ActionGroup(crate::action::WidgetActionGroup),
    Pad(Option<GdkDevice>),
}

struct PadControllerState {
    group: crate::action::WidgetActionGroup,
    pad: Option<GdkDevice>,
    entries: RefCell<Vec<PadActionEntry>>,
}

impl PadControllerState {
    // Negative entry index or mode matches any value.
    fn find(&self, action_type: PadActionType, index: i32, mode: i32) -> Option<PadActionEntry> {
        self.entries
            .borrow()
            .iter()
            .find(|entry| {
                entry.action_type == action_type
                    && (entry.index < 0 || entry.index == index)
                    && (entry.mode < 0 || entry.mode == mode)
            })
            .cloned()
    }
}

struct PadControllerClass(Rc<PadControllerState>);

impl EventControllerClass for PadControllerClass {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        let device = event.get_source_device();
        if device.as_ref().is_some_and(GdkDevice::is_retired)
            || self
                .0
                .pad
                .as_ref()
                .is_some_and(|pad| device.as_ref() != Some(pad))
        {
            return Ok(false);
        }
        let (kind, index, mode, value) = match (event.get_event_type(), event.payload()) {
            (GdkEventType::PadButtonPress, GdkEventPayload::PadButton { button, mode, .. }) => {
                (PadActionType::Button, *button, *mode, None)
            }
            (
                GdkEventType::PadRing,
                GdkEventPayload::PadAxis {
                    index, mode, value, ..
                },
            ) => (PadActionType::Ring, *index, *mode, Some(*value)),
            (
                GdkEventType::PadStrip,
                GdkEventPayload::PadAxis {
                    index, mode, value, ..
                },
            ) => (PadActionType::Strip, *index, *mode, Some(*value)),
            _ => return Ok(false),
        };
        if value.is_some_and(|value| !value.is_finite()) {
            return Err(ControllerError::InvalidEvent);
        }
        let mode = i32::try_from(mode).map_err(|_| ControllerError::InvalidEvent)?;
        let index = i32::try_from(index).map_err(|_| ControllerError::InvalidEvent)?;
        let Some(entry) = self.0.find(kind, index, mode) else {
            return Ok(false);
        };
        let value = value.as_ref().map(|value| value as &dyn std::any::Any);
        let _ = self.0.group.activate(&entry.action_name, value);
        Ok(true)
    }
}

#[derive(Clone)]
pub struct PadController {
    controller: EventController,
    state: Rc<PadControllerState>,
}

impl PadController {
    pub fn new(
        window: &crate::window::Window,
        group: crate::action::WidgetActionGroup,
        pad: Option<GdkDevice>,
    ) -> Result<Self, ControllerError> {
        if pad
            .as_ref()
            .is_some_and(|pad| pad.is_retired() || pad.get_source() != GdkInputSource::TabletPad)
        {
            return Err(ControllerError::InvalidEvent);
        }
        let state = Rc::new(PadControllerState {
            group,
            pad,
            entries: RefCell::new(Vec::new()),
        });
        let controller = EventController::with_class(
            &window.widget(),
            Rc::new(PadControllerClass(state.clone())),
        )?;
        controller.set_propagation_phase(PropagationPhase::Capture)?;
        Ok(Self { controller, state })
    }

    pub fn controller(&self) -> EventController {
        self.controller.clone()
    }

    pub fn get_property(&self, property: PadControllerProperty) -> PadControllerPropertyValue {
        match property {
            PadControllerProperty::ActionGroup => {
                PadControllerPropertyValue::ActionGroup(self.state.group.clone())
            }
            PadControllerProperty::Pad => PadControllerPropertyValue::Pad(self.state.pad.clone()),
        }
    }

    /// Both properties are construct-only.
    pub fn set_property(
        &self,
        _property: PadControllerProperty,
        _value: PadControllerPropertyValue,
    ) -> Result<(), ControllerError> {
        Err(ControllerError::WrongProperty)
    }

    pub fn set_action(
        &self,
        action_type: PadActionType,
        index: i32,
        mode: i32,
        label: &str,
        action_name: &str,
    ) -> Result<(), ControllerError> {
        self.set_action_entries(&[PadActionEntry {
            action_type,
            index,
            mode,
            label: label.to_owned(),
            action_name: action_name.to_owned(),
        }])
    }

    /// Entries are kept ordered by descending (mode, index) so specific entries match first.
    pub fn set_action_entries(&self, entries: &[PadActionEntry]) -> Result<(), ControllerError> {
        if entries.iter().any(|entry| {
            entry.label.contains('\0')
                || entry.action_name.is_empty()
                || entry.action_name.contains('\0')
        }) {
            return Err(ControllerError::InvalidEvent);
        }
        let mut current = self.state.entries.borrow_mut();
        for entry in entries {
            let index =
                current.partition_point(|old| (old.mode, old.index) > (entry.mode, entry.index));
            current.insert(index, entry.clone());
        }
        Ok(())
    }

    pub fn action_for(
        &self,
        action_type: PadActionType,
        index: u32,
        mode: u32,
    ) -> Option<PadActionEntry> {
        let mode = i32::try_from(mode).ok()?;
        let index = i32::try_from(index).ok()?;
        self.state.find(action_type, index, mode)
    }
}

#[derive(Clone)]
struct CoordinateWindow {
    admission: OwnerId,
    window: GdkDeviceWindow,
    widget: WeakWidgetState,
    parent: Option<GdkDeviceWindow>,
    offset: GdkEventPoint,
    offset_scale: Option<crate::scaling::ScaleFactor>,
    tracks_native_geometry: bool,
    native: Option<WeakGdkWindow>,
    owner_native: Option<WeakGdkWindow>,
}

/// Window-user-data and logical coordinate offsets shared by one event runtime; subwindow
/// offsets are relative to the owner's window. Known native descendants follow toolkit geometry
/// and scale changes; opaque registrations still require their owner to refresh offsets.
#[derive(Clone, Default)]
pub struct EventCoordinates(
    Rc<RefCell<Vec<CoordinateWindow>>>,
    Option<crate::context::WeakMainContext>,
);

#[derive(Clone)]
pub(crate) struct WeakEventCoordinates(
    Weak<RefCell<Vec<CoordinateWindow>>>,
    Option<crate::context::WeakMainContext>,
);

impl WeakEventCoordinates {
    pub(crate) fn upgrade(&self) -> Option<EventCoordinates> {
        self.0
            .upgrade()
            .map(|windows| EventCoordinates(windows, self.1.clone()))
    }
}

fn device_window(
    display: &crate::gdk_desktop::GdkDisplay,
    id: u32,
) -> Result<GdkDeviceWindow, ControllerError> {
    GdkDeviceWindow::new(display, u64::from(id)).map_err(|_| ControllerError::InvalidEvent)
}

fn native_device_window(window: &GdkWindow) -> Result<GdkDeviceWindow, ControllerError> {
    device_window(&window.get_display(), window.native_window().id())
}

// The widget named by the window's user data, else by its nearest owned logical ancestor.
fn native_owner(native: &GdkWindow) -> Option<WidgetState> {
    let mut current = native.clone();
    let mut visited = Vec::new();
    loop {
        let owner = current
            .get_user_data()
            .and_then(|data| data.downcast::<WeakWidgetState>().ok())
            .and_then(|owner| owner.upgrade());
        if owner.is_some() {
            return owner;
        }
        visited.push(current.native_window().id());
        current = current.logical_parent_window()?;
        if visited.contains(&current.native_window().id()) {
            return None;
        }
    }
}

fn owner_native_window(widget: &WidgetState) -> Result<Option<GdkWindow>, ControllerError> {
    widget
        .event_native_window()
        .map_err(|_| ControllerError::InvalidEvent)
}

// Walks native parents to the screen root, rejecting cycles, peers and mixed scales.
async fn native_root(
    start: &GdkWindow,
    scale: crate::scaling::ScaleFactor,
) -> Result<crate::x11::X11PeerWindow, ControllerError> {
    let mut node = start.clone();
    let mut visited = Vec::new();
    loop {
        if node.get_scale_factor() != scale {
            return Err(ControllerError::UnsupportedCoordinates);
        }
        let id = node.native_window().id();
        if visited.contains(&id) {
            return Err(ControllerError::InvalidEvent);
        }
        visited.push(id);
        match node.get_parent().await? {
            Some(GdkWindowParent::Window(parent)) => node = parent,
            Some(GdkWindowParent::Root(screen)) => return Ok(screen.get_root_window()),
            Some(GdkWindowParent::Peer(_)) => return Err(ControllerError::UnsupportedCoordinates),
            None => return Err(ControllerError::MissingCoordinates),
        }
    }
}

fn native_descendant_offset(native: &GdkWindow, owner: &GdkWindow) -> Option<GdkEventPoint> {
    let scale = owner.get_scale_factor();
    let mut current = native.clone();
    let mut offset = GdkEventPoint::default();
    let mut visited = Vec::new();
    while current.native_window() != owner.native_window() {
        let id = current.native_window().id();
        if visited.contains(&id) || current.get_scale_factor() != scale {
            return None;
        }
        visited.push(id);
        let parent = current.logical_parent_window()?;
        if parent.get_scale_factor() != scale {
            return None;
        }
        let (x, y) = current.logical_position()?;
        offset.x += x;
        offset.y += y;
        current = parent;
    }
    Some(offset)
}

impl EventCoordinates {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_context(context: &crate::context::MainContext) -> Self {
        Self(Rc::new(RefCell::new(Vec::new())), Some(context.downgrade()))
    }

    pub(crate) fn downgrade(&self) -> WeakEventCoordinates {
        WeakEventCoordinates(Rc::downgrade(&self.0), self.1.clone())
    }

    pub(crate) fn same_domain(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn find(&self, window: &GdkDeviceWindow) -> Option<CoordinateWindow> {
        let windows = self.0.borrow();
        windows
            .iter()
            .find(|binding| &binding.window == window)
            .cloned()
    }

    pub fn register_window(
        &self,
        window: GdkDeviceWindow,
        widget: &WidgetState,
        parent: Option<GdkDeviceWindow>,
        offset: GdkEventPoint,
    ) -> Result<(), ControllerError> {
        widget.ensure_live()?;
        if !offset.x.is_finite()
            || !offset.y.is_finite()
            || window.display().is_closed()
            || parent
                .as_ref()
                .is_some_and(|parent| parent == &window || parent.display() != window.display())
            || widget
                .get_display()
                .is_ok_and(|display| &display != window.display())
        {
            return Err(ControllerError::InvalidEvent);
        }
        if self.find(&window).is_some() {
            return Err(ControllerError::DuplicateWindow);
        }
        widget.bind_event_coordinates(self)?;
        let owner_native = owner_native_window(widget)?;
        let native = owner_native
            .as_ref()
            .filter(|native| u64::from(native.native_window().id()) == window.native_id())
            .map(GdkWindow::downgrade);
        self.0.borrow_mut().push(CoordinateWindow {
            admission: OwnerId::new(),
            window,
            widget: widget.downgrade(),
            parent,
            offset,
            offset_scale: owner_native.as_ref().map(GdkWindow::get_scale_factor),
            tracks_native_geometry: false,
            native,
            owner_native: owner_native.as_ref().map(GdkWindow::downgrade),
        });
        Ok(())
    }

    fn set_native(&self, window: &GdkDeviceWindow, native: &GdkWindow) {
        let mut windows = self.0.borrow_mut();
        if let Some(binding) = windows.iter_mut().find(|binding| &binding.window == window) {
            binding.native = Some(native.downgrade());
            binding.tracks_native_geometry = true;
        }
    }

    /// Registers a native descendant of the widget's window with its offset from that window.
    pub async fn register_native_window(
        &self,
        native: &GdkWindow,
        widget: &WidgetState,
    ) -> Result<(), ControllerError> {
        let owner = owner_native_window(widget)?.ok_or(ControllerError::MissingCoordinates)?;
        if native.get_display() != owner.get_display() || native.is_destroyed() {
            return Err(ControllerError::InvalidEvent);
        }
        let scale = owner.get_scale_factor();
        let mut current = native.clone();
        let mut offset = GdkEventPoint::default();
        let mut visited = Vec::new();
        let mut first_parent = None;
        while current.native_window() != owner.native_window() {
            let id = current.native_window().id();
            if current.get_scale_factor() != scale {
                return Err(ControllerError::UnsupportedCoordinates);
            }
            if visited.contains(&id) {
                return Err(ControllerError::InvalidEvent);
            }
            visited.push(id);
            let parent = current
                .get_native_parent()
                .await?
                .ok_or(ControllerError::MissingCoordinates)?;
            if parent.get_scale_factor() != scale {
                return Err(ControllerError::UnsupportedCoordinates);
            }
            let (x, y) = current.coords_to_parent(offset.x, offset.y).await?;
            if first_parent.is_none() {
                first_parent = Some(native_device_window(&parent)?);
            }
            offset = GdkEventPoint { x, y };
            current = parent;
        }
        let window = native_device_window(native)?;
        self.register_window(window.clone(), widget, first_parent, offset)?;
        self.set_native(&window, native);
        Ok(())
    }

    // Auxiliary input windows may be root siblings of the owner's native window; require widget
    // ownership and a common screen root.
    pub(crate) async fn register_owned_native_window(
        &self,
        native: &GdkWindow,
        widget: &WidgetState,
    ) -> Result<(), ControllerError> {
        let owner = owner_native_window(widget)?.ok_or(ControllerError::MissingCoordinates)?;
        let scale = owner.get_scale_factor();
        if !widget.owns_registered_window(native)
            || native.get_display() != owner.get_display()
            || !native
                .native_display()
                .worker()
                .shares_connection_with(&owner.native_display().worker())
        {
            return Err(ControllerError::InvalidEvent);
        }
        let window = native_device_window(native)?;
        // The owner's own native window needs no common root: a plug inside another client's
        // socket has a foreign parent and its events are already in the owner's coordinates.
        let offset = if native.native_window() == owner.native_window() {
            GdkEventPoint::default()
        } else {
            if native_root(native, scale).await? != native_root(&owner, scale).await? {
                return Err(ControllerError::UnsupportedCoordinates);
            }
            let origin = native.get_origin().await?;
            let owner_origin = owner.get_origin().await?;
            if !origin.same_screen || !owner_origin.same_screen {
                return Err(ControllerError::UnsupportedCoordinates);
            }
            GdkEventPoint {
                x: scale.physical_to_logical(
                    i64::from(origin.native_x) - i64::from(owner_origin.native_x),
                ),
                y: scale.physical_to_logical(
                    i64::from(origin.native_y) - i64::from(owner_origin.native_y),
                ),
            }
        };
        self.register_window(window.clone(), widget, None, offset)?;
        self.set_native(&window, native);
        Ok(())
    }

    pub fn unregister_window(&self, window: &GdkDeviceWindow) -> bool {
        let mut windows = self.0.borrow_mut();
        let before = windows.len();
        windows.retain(|binding| &binding.window != window);
        windows.len() != before
    }

    pub(crate) fn registration_identity(
        &self,
        window: &GdkDeviceWindow,
    ) -> Result<OwnerId, ControllerError> {
        Ok(self.binding(window)?.admission)
    }

    // Removes only the exact registration, never a later registration of the same window.
    pub(crate) fn unregister_admission(&self, window: &GdkDeviceWindow, admission: OwnerId) {
        self.0
            .borrow_mut()
            .retain(|binding| &binding.window != window || binding.admission != admission);
    }

    // A registered binding, else the native window's user-data binding.
    fn resolve(&self, window: &GdkDeviceWindow) -> Option<CoordinateWindow> {
        self.find(window).or_else(|| self.native_binding(window))
    }

    // gtk_get_event_widget outside the registry: the user data of the window or its nearest owned
    // ancestor, offset by GDK child positions to that widget's window; only this domain resolves.
    fn native_binding(&self, window: &GdkDeviceWindow) -> Option<CoordinateWindow> {
        let native = self.lookup_native(window)?;
        let owner = native_owner(&native)?;
        let bound = owner.event_coordinates().ok().flatten();
        if !bound.is_some_and(|bound| bound.same_domain(self)) {
            return None;
        }
        let owner_native = owner_native_window(&owner).ok().flatten()?;
        let offset = native_descendant_offset(&native, &owner_native)?;
        let parent = native
            .logical_parent_window()
            .and_then(|parent| native_device_window(&parent).ok());
        Some(CoordinateWindow {
            admission: OwnerId::new(),
            window: window.clone(),
            widget: owner.downgrade(),
            parent,
            offset,
            offset_scale: Some(owner_native.get_scale_factor()),
            tracks_native_geometry: true,
            native: Some(native.downgrade()),
            owner_native: Some(owner_native.downgrade()),
        })
    }

    // The live toolkit window behind an event identity, found through the displays of the
    // registered windows.
    fn lookup_native(&self, window: &GdkDeviceWindow) -> Option<GdkWindow> {
        let id = u32::try_from(window.native_id()).ok()?;
        let known: Vec<GdkWindow> = self
            .0
            .borrow()
            .iter()
            .flat_map(|binding| [binding.native.clone(), binding.owner_native.clone()])
            .flatten()
            .filter_map(|weak| weak.upgrade())
            .collect();
        known
            .iter()
            .filter(|known| known.get_display() == *window.display())
            .find_map(|known| known.native_display().lookup_native_window(id))
            .filter(|native| !native.is_destroyed())
    }

    // A binding is usable while its owner lives and keeps the same native window.
    fn binding(&self, window: &GdkDeviceWindow) -> Result<CoordinateWindow, ControllerError> {
        let mut binding = self
            .resolve(window)
            .ok_or(ControllerError::MissingCoordinates)?;
        let owner = binding.widget.upgrade().ok_or(ControllerError::Expired)?;
        let native_gone =
            |native: &WeakGdkWindow| native.upgrade().is_none_or(|n| n.is_destroyed());
        let owner_moved = binding.owner_native.as_ref().is_some_and(|expected| {
            owner_native_window(&owner)
                .ok()
                .flatten()
                .is_none_or(|current| !expected.shares_state_with(&current.downgrade()))
                || native_gone(expected)
        });
        if owner.is_destroyed()
            || owner_moved
            || window.display().is_closed()
            || binding.native.as_ref().is_some_and(native_gone)
        {
            return Err(ControllerError::StaleOperation);
        }
        if let (true, Some(native), Some(owner_native)) = (
            binding.tracks_native_geometry,
            binding.native.as_ref().and_then(WeakGdkWindow::upgrade),
            binding
                .owner_native
                .as_ref()
                .and_then(WeakGdkWindow::upgrade),
        ) {
            if native.get_scale_factor() != owner_native.get_scale_factor() {
                return Err(ControllerError::UnsupportedCoordinates);
            }
            if let Some(offset) = native_descendant_offset(&native, &owner_native) {
                binding.offset = offset;
            } else if let Some(previous) = binding.offset_scale {
                let current = owner_native.get_scale_factor();
                let ratio = f64::from(previous.numerator()) / f64::from(previous.denominator())
                    * f64::from(current.denominator())
                    / f64::from(current.numerator());
                binding.offset.x *= ratio;
                binding.offset.y *= ratio;
            }
        }
        Ok(binding)
    }

    pub fn window_widget(&self, window: &GdkDeviceWindow) -> Option<WidgetState> {
        self.binding(window).ok()?.widget.upgrade()
    }

    /// Walks registered parents from window to the one owned by widget.
    pub fn widget_window(
        &self,
        window: &GdkDeviceWindow,
        widget: &WidgetState,
    ) -> Result<GdkDeviceWindow, ControllerError> {
        let native = owner_native_window(widget)?;
        let mut current = window.clone();
        // Registered parents are caller data; a window seen twice closes a cycle.
        let mut visited = Vec::new();
        while !visited.contains(&current) {
            visited.push(current.clone());
            let binding = self.binding(&current)?;
            let owned = binding
                .widget
                .upgrade()
                .is_some_and(|owner| owner.shares_state_with(widget));
            let native_match = native.as_ref().is_some_and(|native| {
                u64::from(native.native_window().id()) == current.native_id()
                    && &native.get_display() == current.display()
            });
            if owned || native_match {
                return Ok(current);
            }
            current = binding.parent.ok_or(ControllerError::MissingCoordinates)?;
        }
        Err(ControllerError::InvalidEvent)
    }

    pub fn point(
        &self,
        event: &GdkEvent,
        target: &WidgetState,
    ) -> Result<GdkEventPoint, ControllerError> {
        target.ensure_live()?;
        let window = event
            .get_window()
            .ok_or(ControllerError::MissingCoordinates)?;
        let binding = self.binding(&window)?;
        let source = binding.widget.upgrade().ok_or(ControllerError::Expired)?;
        let mut point = event.get_coords().ok_or(ControllerError::InvalidEvent)?;
        point.x += binding.offset.x;
        point.y += binding.offset.y;
        if !source.get_has_window() {
            let allocation = source.allocation();
            point.x -= f64::from(allocation.x);
            point.y -= f64::from(allocation.y);
        }
        let (x, y) = source
            .translate_coordinates(target, 0, 0)?
            .ok_or(ControllerError::MissingCoordinates)?;
        point.x += f64::from(x);
        point.y += f64::from(y);
        if !point.x.is_finite() || !point.y.is_finite() {
            return Err(ControllerError::InvalidEvent);
        }
        Ok(point)
    }

    /// Only an exact registered window owner counts as the physical pointer widget; an ancestor's
    /// shared window does not make a windowless child a pointer target.
    pub fn device_window(
        &self,
        widget: &WidgetState,
        device: &GdkDevice,
    ) -> Result<Option<GdkDeviceWindow>, ControllerError> {
        widget.ensure_live()?;
        if device.is_retired() || device.get_display().is_closed() {
            return Err(ControllerError::Expired);
        }
        if device.get_source() == GdkInputSource::Keyboard {
            return Ok(None);
        }
        if widget
            .get_display()
            .is_ok_and(|display| display != device.get_display())
        {
            return Err(ControllerError::InvalidEvent);
        }
        let Some(window) = device
            .get_last_event_window()
            .map_err(|_| ControllerError::InvalidEvent)?
        else {
            return Ok(None);
        };
        if self.resolve(&window).is_none() {
            return Ok(None);
        }
        let owner = self.binding(&window)?.widget.upgrade();
        Ok(owner
            .filter(|owner| owner.shares_state_with(widget))
            .map(|_| window))
    }

    pub fn pointer_devices(
        &self,
        widget: &WidgetState,
        manager: &crate::gdk_device::GdkDeviceManager,
    ) -> Result<Vec<GdkDevice>, ControllerError> {
        widget.ensure_live()?;
        if widget
            .get_display()
            .is_ok_and(|display| display != manager.get_display())
        {
            return Err(ControllerError::InvalidEvent);
        }
        let mut result = Vec::new();
        if !widget.get_mapped() {
            return Ok(result);
        }
        for kind in [
            crate::gdk_device::GdkDeviceType::Master,
            crate::gdk_device::GdkDeviceType::Slave,
        ] {
            for device in manager.list_devices(kind) {
                if !device.is_retired() && self.device_window(widget, &device)?.is_some() {
                    result.push(device);
                }
            }
        }
        Ok(result)
    }

    // Native ancestry from the device's physical window (or the widget's window) to the root.
    async fn native_crossing_path(
        &self,
        widget: Option<&WidgetState>,
        device: &GdkDevice,
        current: &impl Fn() -> Result<(), ControllerError>,
    ) -> Result<NativeCrossingPath, ControllerError> {
        let mut path = NativeCrossingPath::default();
        let Some(widget) = widget else {
            return Ok(path);
        };
        widget.ensure_live()?;
        let Some(endpoint) = owner_native_window(widget)? else {
            return Ok(path);
        };
        let mut native = match self.device_window(widget, device)? {
            Some(window) => self
                .binding(&window)?
                .native
                .as_ref()
                .and_then(WeakGdkWindow::upgrade)
                .ok_or(ControllerError::MissingCoordinates)?,
            None => endpoint.clone(),
        };
        loop {
            current()?;
            if native.is_destroyed() || native.get_display() != device.get_display() {
                return Err(ControllerError::InvalidEvent);
            }
            let window = native_device_window(&native)?;
            let owner = if path.nodes.is_empty() {
                Some(widget.clone())
            } else if self.resolve(&window).is_some() {
                self.binding(&window)?.widget.upgrade()
            } else {
                None
            };
            path.push(window, Some(native.clone()), owner)?;
            let mut parent = native.get_effective_parent().await?;
            loop {
                current()?;
                match parent {
                    Some(GdkWindowParent::Window(next)) => {
                        native = next;
                        break;
                    }
                    Some(GdkWindowParent::Root(screen)) => {
                        let root =
                            device_window(&screen.get_display(), screen.get_root_window().id())?;
                        path.push(root, None, None)?;
                        path.screen = Some(screen.identity());
                        path.root_scale = Some(screen.get_root_scale_factor());
                        return Ok(path);
                    }
                    Some(GdkWindowParent::Peer(peer)) => {
                        if peer.is_root() {
                            return Err(ControllerError::MissingCoordinates);
                        }
                        if peer.get_display() != device.get_display()
                            || !peer
                                .native_display()
                                .worker()
                                .shares_connection_with(&endpoint.native_display().worker())
                        {
                            return Err(ControllerError::InvalidEvent);
                        }
                        let window = device_window(&peer.get_display(), peer.native_peer().id())?;
                        path.push(window, None, None)?;
                        parent = peer.get_parent().await?;
                    }
                    None => return Err(ControllerError::MissingCoordinates),
                }
            }
        }
    }

    /// Delivers synthesized native crossing events between the widgets' window ancestries;
    /// source_current returning false stops delivery with StaleOperation.
    pub async fn synthesize_native_crossing(
        &self,
        from: Option<&WidgetState>,
        to: Option<&WidgetState>,
        device: &GdkDevice,
        mode: GdkCrossingMode,
        source_current: impl Fn() -> bool,
    ) -> Result<(), ControllerError> {
        let current = || {
            if source_current() && !device.is_retired() && !device.get_display().is_closed() {
                Ok(())
            } else {
                Err(ControllerError::StaleOperation)
            }
        };
        current()?;
        if from.is_none() && to.is_none() || device.get_source() == GdkInputSource::Keyboard {
            return Err(ControllerError::InvalidEvent);
        }
        let from = self.native_crossing_path(from, device, &current).await?;
        let to = self.native_crossing_path(to, device, &current).await?;
        for step in native_crossing_plan(&from, &to, mode) {
            current()?;
            let path = if step.from_path { &from } else { &to };
            let node = &path.nodes[step.node];
            let (Some(owner), Some(native)) = (
                node.owner.as_ref().and_then(WeakWidgetState::upgrade),
                node.native.as_ref(),
            ) else {
                continue;
            };
            let (Some(screen), Some(scale), Some(root)) =
                (path.screen.clone(), path.root_scale, path.nodes.last())
            else {
                return Err(ControllerError::MissingCoordinates);
            };
            let pointer = device
                .query_crossing_position(native, &screen, &root.window, scale)
                .await
                .map_err(ControllerError::DeviceQuery)?;
            current()?;
            let root = GdkEventPoint {
                x: pointer.root_x,
                y: pointer.root_y,
            };
            if [pointer.x, pointer.y, root.x, root.y]
                .iter()
                .any(|value| !value.is_finite())
            {
                return Err(ControllerError::InvalidEvent);
            }
            let keyboard = device
                .get_associated_device()
                .filter(|device| device.get_source() == GdkInputSource::Keyboard);
            let event_window = GdkEventWindow::new(
                node.window.clone(),
                screen,
                Some(device.clone()),
                keyboard,
                0,
            )
            .map_err(|_| ControllerError::InvalidEvent)?;
            let mut event = GdkEvent::new(step.event_type);
            let payload = GdkEventPayload::Crossing {
                pointer: GdkPointerEvent {
                    time: crate::gdk_desktop::GDK_CURRENT_TIME,
                    position: GdkEventPoint {
                        x: pointer.x,
                        y: pointer.y,
                    },
                    root,
                    state: 0,
                    axes: None,
                    device: Some(device.clone()),
                },
                subwindow: Some(node.window.clone()),
                mode: mode as u32,
                detail: step.detail as u32,
                focus: false,
            };
            event
                .set_window(Some(event_window))
                .and_then(|()| event.set_payload(payload))
                .and_then(|()| event.set_device(Some(device.clone())))
                .map_err(|_| ControllerError::InvalidEvent)?;
            event.set_send_event(true);
            let target = self
                .window_widget(&node.window)
                .is_some_and(|widget| widget.shares_state_with(&owner));
            owner.emit_event(&event, target);
        }
        Ok(())
    }
}

struct NativeCrossingNode {
    window: GdkDeviceWindow,
    native: Option<GdkWindow>,
    owner: Option<WeakWidgetState>,
}

#[derive(Default)]
struct NativeCrossingPath {
    nodes: Vec<NativeCrossingNode>,
    screen: Option<crate::gdk_desktop::GdkScreen>,
    root_scale: Option<crate::scaling::ScaleFactor>,
}

impl NativeCrossingPath {
    fn push(
        &mut self,
        window: GdkDeviceWindow,
        native: Option<GdkWindow>,
        owner: Option<WidgetState>,
    ) -> Result<(), ControllerError> {
        if self.nodes.iter().any(|node| node.window == window) {
            return Err(ControllerError::InvalidEvent);
        }
        self.nodes.push(NativeCrossingNode {
            window,
            native,
            owner: owner.as_ref().map(WidgetState::downgrade),
        });
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct NativeCrossingStep {
    from_path: bool,
    node: usize,
    event_type: GdkEventType,
    detail: GdkNotifyType,
}

// Grab changes deduplicate across roots, sensitivity changes per widget. A cooperative deadline
// bounds each pass; the first failure is kept for the caller.
pub(crate) struct PolicyCrossingState {
    from_grab: bool,
    notified: Vec<GdkDeviceWindow>,
    deadline: Option<std::time::Instant>,
    pub(crate) failure: Option<ControllerError>,
}

impl PolicyCrossingState {
    pub(crate) fn new(from_grab: bool) -> Self {
        Self {
            from_grab,
            notified: Vec::new(),
            deadline: std::time::Instant::now().checked_add(DEFAULT_NATIVE_CROSSING_TIMEOUT),
            failure: None,
        }
    }

    pub(crate) fn note_failure(&mut self, error: ControllerError) {
        self.failure.get_or_insert(error);
    }

    fn endpoint(
        &self,
        coordinates: &EventCoordinates,
        widget: Option<&WidgetState>,
        device: &GdkDevice,
    ) -> Result<Option<GdkDeviceWindow>, ControllerError> {
        let Some(widget) = widget.filter(|widget| !widget.is_destroyed()) else {
            return Ok(None);
        };
        let Some(window) = coordinates.device_window(widget, device)? else {
            return Ok(None);
        };
        let native = coordinates
            .binding(&window)?
            .native
            .as_ref()
            .and_then(WeakGdkWindow::upgrade)
            .ok_or(ControllerError::MissingCoordinates)?;
        if !native.get_support_multidevice() && self.notified.contains(&window) {
            return Ok(None);
        }
        Ok(Some(window))
    }

    pub(crate) fn notify_widget(
        &mut self,
        widget: &WidgetState,
        old: Option<&WidgetState>,
        new: Option<&WidgetState>,
        device: Option<&GdkDevice>,
        was_shadowed: bool,
        shadowed: bool,
        source_current: impl Fn() -> bool,
    ) -> Result<(), ControllerError> {
        if was_shadowed == shadowed
            || !widget.is_effectively_sensitive()
            || device.is_none() && !widget.get_mapped()
        {
            return Ok(());
        }
        let native = widget
            .event_native_window()
            .map_err(|_| ControllerError::MissingCoordinates)?;
        let Some(coordinates) = widget.event_coordinates()? else {
            return match native {
                None => Ok(()),
                Some(_) => Err(ControllerError::MissingCoordinates),
            };
        };
        let mut devices = Vec::new();
        if let Some(device) = device {
            if !device.is_retired() && coordinates.device_window(widget, device)?.is_some() {
                devices.push(device.clone());
            }
        }
        if devices.is_empty() && widget.get_mapped() {
            let manager = native
                .as_ref()
                .and_then(GdkWindow::event_device_manager)
                .or_else(|| device.and_then(GdkDevice::get_device_manager))
                .ok_or(ControllerError::MissingCoordinates)?;
            devices = coordinates.pointer_devices(widget, &manager)?;
        }
        let (from, to, mode) = if shadowed {
            (Some(widget), new, GdkCrossingMode::GtkGrab)
        } else if self.from_grab {
            (old, Some(widget), GdkCrossingMode::GtkGrab)
        } else {
            (old, Some(widget), GdkCrossingMode::GtkUngrab)
        };
        for device in &devices {
            self.deliver_device(&coordinates, from, to, device, mode, &source_current)?;
        }
        Ok(())
    }

    pub(crate) fn notify_sensitivity(
        &mut self,
        widget: &WidgetState,
        sensitive: bool,
        source_current: impl Fn() -> bool,
    ) -> Result<(), ControllerError> {
        if !widget.get_mapped() || widget.event_is_shadowed(None)? {
            return Ok(());
        }
        self.notified.clear();
        let native = widget
            .event_native_window()
            .map_err(|_| ControllerError::MissingCoordinates)?;
        let Some(coordinates) = widget.event_coordinates()? else {
            return match native {
                None => Ok(()),
                Some(_) => Err(ControllerError::MissingCoordinates),
            };
        };
        let manager = native
            .as_ref()
            .and_then(GdkWindow::event_device_manager)
            .ok_or(ControllerError::MissingCoordinates)?;
        let (from, to) = if sensitive {
            (None, Some(widget))
        } else {
            (Some(widget), None)
        };
        for device in coordinates.pointer_devices(widget, &manager)? {
            if widget.event_is_shadowed(Some(&device))? {
                continue;
            }
            let mode = GdkCrossingMode::StateChanged;
            self.deliver_device(&coordinates, from, to, &device, mode, &source_current)?;
        }
        Ok(())
    }

    fn deliver_device(
        &mut self,
        coordinates: &EventCoordinates,
        from: Option<&WidgetState>,
        to: Option<&WidgetState>,
        device: &GdkDevice,
        mode: GdkCrossingMode,
        source_current: impl Fn() -> bool,
    ) -> Result<(), ControllerError> {
        if !source_current() {
            return Err(ControllerError::StaleOperation);
        }
        let from_window = self.endpoint(coordinates, from, device)?;
        let to_window = self.endpoint(coordinates, to, device)?;
        if from_window.is_none() && to_window.is_none() {
            return Ok(());
        }
        let timed_out =
            || ControllerError::FutureWait(crate::context::ContextFutureError::TimedOut);
        let deadline = self
            .deadline
            .filter(|deadline| *deadline > std::time::Instant::now())
            .ok_or_else(timed_out)?;
        // GTK's synth_crossing queries synchronously without dispatch: the worker answers with
        // the main context idle, so input queued behind the grab waits for grab-notify.
        let worker = [&from_window, &to_window]
            .into_iter()
            .flatten()
            .find_map(|window| {
                let native = coordinates.binding(window).ok()?.native.as_ref()?.upgrade();
                native.map(|native| native.native_display().worker())
            })
            .ok_or(ControllerError::MissingCoordinates)?;
        let crossing = coordinates.synthesize_native_crossing(
            from.filter(|_| from_window.is_some()),
            to.filter(|_| to_window.is_some()),
            device,
            mode,
            &source_current,
        );
        let result = match worker.wait_native_until(crossing, Some(deadline)) {
            Ok(Some(result)) => result,
            Ok(None) => Err(timed_out()),
            Err(_) => Err(ControllerError::Timing(
                crate::context::ContextError::Closed,
            )),
        };
        for window in [from_window, to_window].into_iter().flatten() {
            if !self.notified.contains(&window) {
                self.notified.push(window);
            }
        }
        result
    }
}

fn native_crossing_plan(
    from: &NativeCrossingPath,
    to: &NativeCrossingPath,
    mode: GdkCrossingMode,
) -> Vec<NativeCrossingStep> {
    let mut plan = Vec::with_capacity(from.nodes.len() + to.nodes.len());
    let mut push = |from_path, node, event_type, detail| {
        plan.push(NativeCrossingStep {
            from_path,
            node,
            event_type,
            detail,
        });
    };
    let leave = GdkEventType::LeaveNotify;
    let enter = GdkEventType::EnterNotify;
    match (from.nodes.first(), to.nodes.first()) {
        (None, None) => {}
        (Some(_), None) => {
            push(true, 0, leave, GdkNotifyType::Ancestor);
            for index in 1..from.nodes.len() {
                push(true, index, leave, GdkNotifyType::Virtual);
            }
        }
        (None, Some(_)) => {
            for index in (1..to.nodes.len()).rev() {
                push(false, index, enter, GdkNotifyType::Virtual);
            }
            push(false, 0, enter, GdkNotifyType::Ancestor);
        }
        (Some(a), Some(b)) if a.window == b.window => {}
        (Some(a), Some(b)) => {
            if let Some(ancestor) = to.nodes.iter().position(|node| node.window == a.window) {
                if mode != GdkCrossingMode::GtkUngrab {
                    push(true, 0, leave, GdkNotifyType::Inferior);
                }
                for index in (1..ancestor).rev() {
                    push(false, index, enter, GdkNotifyType::Virtual);
                }
                push(false, 0, enter, GdkNotifyType::Ancestor);
            } else if let Some(ancestor) =
                from.nodes.iter().position(|node| node.window == b.window)
            {
                push(true, 0, leave, GdkNotifyType::Ancestor);
                for index in 1..ancestor {
                    push(true, index, leave, GdkNotifyType::Virtual);
                }
                if mode != GdkCrossingMode::GtkGrab {
                    push(false, 0, enter, GdkNotifyType::Inferior);
                }
            } else {
                let common = from
                    .nodes
                    .iter()
                    .rev()
                    .zip(to.nodes.iter().rev())
                    .take_while(|(a, b)| a.window == b.window)
                    .count();
                push(true, 0, leave, GdkNotifyType::Nonlinear);
                for index in 1..from.nodes.len() - common {
                    push(true, index, leave, GdkNotifyType::NonlinearVirtual);
                }
                for index in (1..to.nodes.len() - common).rev() {
                    push(false, index, enter, GdkNotifyType::NonlinearVirtual);
                }
                push(false, 0, enter, GdkNotifyType::Nonlinear);
            }
        }
    }
    plan
}
