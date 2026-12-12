//! Module: hex_toolkit.switch
//! Purpose: Own switch position, delayed backend state and caller-clock animation.
//! Created: 2026-10-05
//! Architecture: handled signals dispatch requests and ordinary signals publish commits; a
//! weak WidgetClass measures and paints the switch node, ON/OFF layouts and slider sub-node,
//! owns the input-only event window, and multipress/pan gestures drive the handle.
//! Provenance: GTK3.24.52 gtkswitch.c, GTK team, LGPL-2.0-or-later; independently
//! translated active/state distinction, handled accumulator, half-width geometry
//! and 100ms ease-out animation.

use crate::container::{CssBoxExtents, draw_css_box, draw_css_outline, draw_css_style_box};
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::GdkWindow;
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::gesture::{EventSequenceState, Gesture, GesturePanDirection};
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetEvent,
    WidgetNativeClassFuture, WidgetNativeError, WidgetState, WidgetStateFlags, WidgetTextLayout,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const SWITCH_ACTIVATION_KEYS: [&str; 4] = ["space", "KP_Space", "Return", "KP_Enter"];

/// GTK switch animation duration, in caller monotonic nanoseconds.
pub const SWITCH_ANIMATION_DURATION_NS: u64 = 100_000_000;
const SWITCH_HANDLE_PARTS: u32 = 2;
const SWITCH_NANOSECONDS_PER_MICROSECOND: u64 = 1000;
const SWITCH_SLIDER_NODE: &str = "slider";
/// GtkBuiltinIcon request when the slider node sets no CSS minimum size.
const SWITCH_SLIDER_DEFAULT_SIZE: i32 = 16;
const SWITCH_ON_TEXT: &str = "ON";
const SWITCH_OFF_TEXT: &str = "OFF";
/// The pan handle switches state once it passes the middle of its travel.
const SWITCH_PAN_THRESHOLD: f64 = 0.5;

/// Switch-owned request identity; a later active transition supersedes it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SwitchRequestId(u64);

/// Visual/backend state; backend state selects the trough color while handle position
/// selects its location.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwitchSnapshot {
    pub active: bool,
    /// Last explicitly accepted backend state.
    pub state: bool,
    /// Unit horizontal handle travel, zero at left and one at right.
    pub handle_position: f64,
    pub animating: bool,
    /// Explicit policy; true by default, without a native settings dependency.
    pub animations_enabled: bool,
    pub pending_request: Option<SwitchRequestId>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwitchChangeKind {
    /// Requested active position changed; emitted after state-set/default work.
    Active,
    /// Accepted backend state changed; emitted after active synchronization.
    State,
    Visual,
    /// A pending backend request completed without a property transition.
    RequestCompleted,
    Destroyed,
}

/// Values before and after a committed transition; reentry may make later getters differ.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwitchChange {
    pub kind: SwitchChangeKind,
    pub previous: SwitchSnapshot,
    pub current: SwitchSnapshot,
}

/// Active transition presented to boolean-returning backend handlers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SwitchStateRequest {
    pub id: SwitchRequestId,
    pub state: bool,
    pub snapshot: SwitchSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SwitchError {
    Widget(WidgetError),
    /// Frame time preceded the last accepted time in this transition.
    NonMonotonicTime,
    StaleRequest,
    /// Snapshot handle position is nonfinite or outside unit travel.
    InvalidHandlePosition,
    Geometry(GeometryError),
}

impl std::fmt::Display for SwitchError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "switch operation rejected: {self:?}")
    }
}

impl std::error::Error for SwitchError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SwitchPropertyNotification {
    pub name: &'static str,
    pub value: bool,
}

// State-set uses run-last class dispatch; activate is run-first. A subclass can
// defer backend state by returning false, leaving the request pending.
pub trait SwitchClass {
    fn activate(&self, switch: &Switch) -> Result<(), SwitchError> {
        switch.activate_default()
    }

    /// Returns whether the backend state is now synchronized with the request.
    fn state_set(&self, switch: &Switch, active: bool) -> Result<bool, SwitchError> {
        switch.state_set_default(active)?;
        Ok(true)
    }
}

#[derive(Clone, Copy, Default)]
struct Animation {
    first_frame: Option<u64>,
    last_frame: Option<u64>,
}

struct State {
    snapshot: SwitchSnapshot,
    next_request: u64,
    animation: Option<Animation>,
}

struct Inner {
    widget: WidgetState,
    class: RefCell<Option<Rc<dyn SwitchClass>>>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    property_notify: Signal<SwitchPropertyNotification>,
    keyboard: RefCell<Option<crate::event_controller::EventControllerKey>>,
    state: RefCell<State>,
    changed: Signal<SwitchChange>,
    state_set: Signal<SwitchStateRequest, bool>,
    activated: Signal<SwitchSnapshot>,
    base_handler: Cell<Option<HandlerId>>,
    event_window: RefCell<Option<GdkWindow>>,
    gestures: RefCell<Option<SwitchGestures>>,
    labels: RefCell<Option<[WidgetTextLayout; 2]>>,
    in_switch: Cell<bool>,
    class_error: RefCell<Option<WidgetClassError>>,
}

// GTK's bubble-phase multipress gesture toggles on release; the horizontal pan gesture drags
// the handle when the press started on it.
struct SwitchGestures {
    press: Gesture,
    pan: Gesture,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(keyboard) = self.keyboard.get_mut().take() {
            let _ = keyboard.controller().detach();
        }
        if let Some(gestures) = self.gestures.get_mut().take() {
            let _ = gestures.press.controller().detach();
            let _ = gestures.pan.controller().detach();
        }
        if let Some(id) = self.tick.take() {
            self.widget.remove_tick_callback(id);
        }
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
    }
}

/// Shared switch: true state-set handlers defer backend acknowledgment to
/// complete_request/set_state.
#[derive(Clone)]
pub struct Switch {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSwitch {
    inner: Weak<Inner>,
}

impl WeakSwitch {
    pub fn upgrade(&self) -> Option<Switch> {
        self.inner.upgrade().map(|inner| Switch { inner })
    }
}

impl Default for Switch {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Switch {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<crate::widget_object::WidgetActivationReceipt> {
        Some(crate::widget_object::WidgetActivationReceipt::new(
            self.activate(),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        let source = self.clone();
        let handler = self.on_activated(move |_| callback());
        Ok(Some(crate::widget_object::WidgetActivationConnection::new(
            self.widget(),
            move || {
                source.disconnect(handler);
            },
        )))
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Switch {
    /// gtk_switch_new: hidden, sensitive and focusable with active and state false, its class,
    /// key activation, multipress and pan gestures installed.
    pub fn new() -> Self {
        let switch = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(SwitchWidgetClass(weak.clone())),
                    "GtkSwitch",
                    "switch",
                ),
                class: RefCell::new(None),
                tick: Cell::new(None),
                property_notify: Signal::new(),
                keyboard: RefCell::new(None),
                state: RefCell::new(State {
                    snapshot: SwitchSnapshot {
                        active: false,
                        state: false,
                        handle_position: 0.0,
                        animating: false,
                        animations_enabled: true,
                        pending_request: None,
                    },
                    next_request: 0,
                    animation: None,
                }),
                changed: Signal::new(),
                state_set: Signal::new(),
                activated: Signal::new(),
                base_handler: Cell::new(None),
                event_window: RefCell::new(None),
                gestures: RefCell::new(None),
                labels: RefCell::new(None),
                in_switch: Cell::new(false),
                class_error: RefCell::new(None),
            }),
        };
        let widget = switch.widget();
        widget
            .set_has_window(false)
            .expect("fresh windowless Switch");
        widget.set_can_focus(true).expect("fresh focusable Switch");
        let weak = switch.downgrade();
        widget
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh Switch body capture");
        let weak = switch.downgrade();
        widget
            .set_activation_callback(Some(Rc::new(move || {
                let Some(switch) = weak.upgrade() else {
                    return Ok(false);
                };
                switch
                    .activate()
                    .map(|()| true)
                    .map_err(|error| match error {
                        SwitchError::Widget(error) => error,
                        _ => WidgetError::HierarchyUnavailable,
                    })
            })))
            .expect("fresh Switch activation hook");
        let keyboard = crate::event_controller::EventControllerKey::new(&widget)
            .expect("fresh Switch key controller");
        // Activation keys stand in for key bindings, run after the bubble controllers.
        keyboard
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = switch.downgrade();
        keyboard.connect_key_pressed(move |event| {
            let modifiers = event.state
                & crate::accelerator::ACCEL_MODIFIER_MASK
                & !(crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2);
            if modifiers != 0
                || !SWITCH_ACTIVATION_KEYS
                    .iter()
                    .any(|name| event.keyval == crate::keysym::keyval_from_name(name))
            {
                return false;
            }
            let Some(switch) = weak.upgrade() else {
                return false;
            };
            let _ = switch.widget().activate();
            true
        });
        *switch.inner.keyboard.borrow_mut() = Some(keyboard);
        switch
            .install_gestures()
            .expect("fresh Switch pointer gestures");
        widget
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::TOGGLE_BUTTON);
        let weak = switch.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(switch) = weak.upgrade() {
                        switch.record_destruction();
                    }
                }
            })
            .expect("fresh switch base state is live");
        switch.inner.base_handler.set(Some(handler));
        let read = switch.downgrade();
        let write = switch.downgrade();
        widget
            .install_action_presentation(Some(Rc::new(
                crate::action::WidgetActionPresentation::toggle(
                    move || {
                        read.upgrade()
                            .map(|switch| switch.is_active())
                            .ok_or(crate::action::WidgetActionSyncError::Stale)
                    },
                    move |active| {
                        write
                            .upgrade()
                            .ok_or(crate::action::WidgetActionSyncError::Stale)?
                            .set_active(active)
                            .map_err(|error| {
                                crate::action::WidgetActionSyncError::Source(Some(Box::new(error)))
                            })
                    },
                ),
            )))
            .expect("fresh Switch action projection");
        switch
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakSwitch {
        WeakSwitch {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> SwitchSnapshot {
        self.inner.state.borrow().snapshot
    }

    pub fn is_active(&self) -> bool {
        self.snapshot().active
    }

    pub fn state(&self) -> bool {
        self.snapshot().state
    }

    /// Applies a change to the stored snapshot, returning it before and after when applied.
    fn commit(
        &self,
        change: impl FnOnce(&mut State) -> bool,
    ) -> Option<(SwitchSnapshot, SwitchSnapshot)> {
        let mut state = self.inner.state.borrow_mut();
        let previous = state.snapshot;
        change(&mut state).then_some((previous, state.snapshot))
    }

    fn update(&self, kind: SwitchChangeKind, change: impl FnOnce(&mut State) -> bool) {
        if let Some((previous, current)) = self.commit(change) {
            self.notify(kind, previous, current);
        }
    }

    fn notify(&self, kind: SwitchChangeKind, previous: SwitchSnapshot, current: SwitchSnapshot) {
        let widget = self.widget();
        let _ = widget.queue_allocate().and_then(|()| widget.queue_draw());
        let _ = self.synchronize_tick();
        self.inner.changed.emit(&SwitchChange {
            kind,
            previous,
            current,
        });
        let property = match kind {
            SwitchChangeKind::Active => Some(("active", current.active)),
            SwitchChangeKind::State => Some(("state", current.state)),
            _ => None,
        };
        if let Some((name, value)) = property {
            self.widget().notify_property(name);
            self.inner
                .property_notify
                .emit(&SwitchPropertyNotification { name, value });
        }
    }

    /// Observe committed local changes; capture weak handles.
    pub fn on_changed(&self, callback: impl Fn(&SwitchChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    /// Return true to stop later handlers and default backend synchronization.
    /// A retained request identity permits a separately scheduled completion.
    pub fn on_state_set(
        &self,
        callback: impl Fn(&SwitchStateRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.state_set.connect(callback)
    }

    /// Observe run-first activation after its default has started or committed.
    pub fn on_activated(&self, callback: impl Fn(&SwitchSnapshot) + 'static) -> HandlerId {
        self.inner.activated.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
            || self.inner.state_set.disconnect(id)
            || self.inner.activated.disconnect(id)
    }

    pub fn set_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.inner.changed.set_blocked(id, blocked)
            || self.inner.state_set.set_blocked(id, blocked)
            || self.inner.activated.set_blocked(id, blocked)
    }

    /// Commit requested position and issue state-set before active notification.
    /// This also stops animation when active already equals the requested value.
    pub fn set_active(&self, active: bool) -> Result<(), SwitchError> {
        self.widget().ensure_live().map_err(SwitchError::Widget)?;
        let mut request = None;
        let Some((previous, current)) = self.commit(|state| {
            let previous = state.snapshot;
            if previous.active == active && !previous.animating {
                return false;
            }
            if previous.active != active {
                state.next_request += 1;
                let id = SwitchRequestId(state.next_request);
                request = Some(id);
                state.snapshot.pending_request = Some(id);
                state.snapshot.handle_position = if active { 1.0 } else { 0.0 };
            }
            state.snapshot.active = active;
            state.snapshot.animating = false;
            state.animation = None;
            true
        }) else {
            return Ok(());
        };
        let Some(id) = request else {
            self.notify(SwitchChangeKind::Visual, previous, current);
            return Ok(());
        };
        let event = SwitchStateRequest {
            id,
            state: active,
            snapshot: current,
        };
        let mut result = Ok(());
        if self.inner.state_set.emit_handled(&event).is_none() {
            let class = self.inner.class.borrow().clone();
            let synchronized = match class {
                Some(class) => class.state_set(self, active),
                None => self.state_set_default(active).map(|()| true),
            };
            // An already matching backend needs no state event, but the request has completed.
            result = match synchronized {
                Ok(true) => {
                    self.clear_request(id);
                    Ok(())
                }
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
        }
        self.notify(SwitchChangeKind::Active, previous, current);
        result
    }

    pub fn state_set_default(&self, active: bool) -> Result<(), SwitchError> {
        if self.widget().get_action_name().is_some() {
            let _ = self.widget().activate_bound_action();
        }
        self.set_state(active)
    }

    /// Commit backend state and synchronize active before state notification.
    /// As GTK does, an unchanged backend state is a no-op even if active differs.
    pub fn set_state(&self, backend: bool) -> Result<(), SwitchError> {
        self.widget().ensure_live().map_err(SwitchError::Widget)?;
        let (previous, current) = {
            let mut state = self.inner.state.borrow_mut();
            let previous = state.snapshot;
            if previous.state == backend {
                return Ok(());
            }
            state.snapshot.state = backend;
            state.snapshot.pending_request = None;
            (previous, state.snapshot)
        };
        let result = self.set_active(backend);
        let widget = self.widget();
        let flagged = if backend {
            widget.set_state_flags(WidgetStateFlags::CHECKED, false)
        } else {
            widget.unset_state_flags(WidgetStateFlags::CHECKED)
        };
        self.notify(SwitchChangeKind::State, previous, current);
        result.and(flagged.map_err(SwitchError::Widget))
    }

    /// Acknowledges an outstanding request, including a rejection returning the prior backend
    /// value; reconciles active even if backend is unchanged.
    pub fn complete_request(&self, id: SwitchRequestId, backend: bool) -> Result<(), SwitchError> {
        if self.snapshot().pending_request != Some(id) {
            return Err(SwitchError::StaleRequest);
        }
        if self.state() == backend {
            self.set_active(backend)?;
        } else {
            self.set_state(backend)?;
        }
        self.clear_request(id);
        Ok(())
    }

    fn clear_request(&self, id: SwitchRequestId) {
        self.update(SwitchChangeKind::RequestCompleted, |state| {
            state
                .snapshot
                .pending_request
                .take_if(|pending| *pending == id)
                .is_some()
        });
    }

    fn record_destruction(&self) {
        self.update(SwitchChangeKind::Destroyed, |state| {
            state.snapshot.animating = false;
            state.snapshot.pending_request = None;
            state.animation = None;
            true
        });
        // Dispose destroys the handlers, including those pending in a running emission.
        self.inner.state_set.disconnect_all();
        self.inner.activated.disconnect_all();
        self.inner.property_notify.disconnect_all();
    }

    /// Set explicit animation policy. Disabling does not advance an existing
    /// transition automatically; the next frame completes it without interpolation.
    pub fn set_animations_enabled(&self, enabled: bool) {
        self.update(SwitchChangeKind::Visual, |state| {
            let changed = state.snapshot.animations_enabled != enabled;
            state.snapshot.animations_enabled = enabled;
            changed
        });
    }

    /// Starts the 100ms caller-clock transition, or toggles at once without animations; like
    /// gtk_switch_activate it needs no visible or sensitive ancestry (a destroyed one refuses).
    pub fn activate_default(&self) -> Result<(), SwitchError> {
        self.inner
            .widget
            .ensure_live()
            .map_err(SwitchError::Widget)?;
        self.begin_toggle_animation()
    }

    // gtk_switch_begin_toggle_animation: a frame-clock transition, or an immediate toggle when
    // animations are disabled.
    fn begin_toggle_animation(&self) -> Result<(), SwitchError> {
        if self.snapshot().animations_enabled
            && self.widget().setting_boolean("gtk-enable-animations", true)
        {
            self.update(SwitchChangeKind::Visual, |state| {
                state.animation = Some(Animation::default());
                state.snapshot.animating = true;
                true
            });
            Ok(())
        } else {
            self.set_active(!self.is_active())
        }
    }

    /// Advances explicit monotonic frames with GTK ease-out cubic travel; active changes only at
    /// completion. Backward time rejects before mutation.
    pub fn advance_frame(&self, now_ns: u64) -> Result<(), SwitchError> {
        let (mut animation, snapshot) = {
            let state = self.inner.state.borrow();
            let Some(animation) = state.animation else {
                return Ok(());
            };
            (animation, state.snapshot)
        };
        if animation.last_frame.is_some_and(|last| now_ns < last) {
            return Err(SwitchError::NonMonotonicTime);
        }
        let first = animation.first_frame.unwrap_or(now_ns);
        if now_ns - first > SWITCH_ANIMATION_DURATION_NS || !snapshot.animations_enabled {
            return self.set_active(!snapshot.active);
        }
        let elapsed = (now_ns - first) as f64 / SWITCH_ANIMATION_DURATION_NS as f64;
        let remaining = 1.0 - elapsed;
        let eased = 1.0 - remaining * remaining * remaining;
        animation.first_frame = Some(first);
        animation.last_frame = Some(now_ns);
        self.update(SwitchChangeKind::Visual, |state| {
            state.snapshot.handle_position = if snapshot.active { 1.0 - eased } else { eased };
            state.animation = Some(animation);
            true
        });
        Ok(())
    }

    pub fn set_class(&self, class: Option<Rc<dyn SwitchClass>>) {
        drop(self.inner.class.replace(class));
    }

    pub fn activate(&self) -> Result<(), SwitchError> {
        self.widget().ensure_live().map_err(SwitchError::Widget)?;
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.activate(self)?,
            None => self.activate_default()?,
        }
        if !self.widget().is_destroyed() {
            self.inner.activated.emit(&self.snapshot());
        }
        Ok(())
    }

    pub fn property(&self, name: &str) -> Option<bool> {
        match name {
            "active" => Some(self.is_active()),
            "state" => Some(self.state()),
            _ => None,
        }
    }

    /// One property write with notifications frozen until it finishes.
    pub fn set_property(&self, name: &str, value: bool) -> Result<(), SwitchError> {
        let _freeze = self.widget().freeze_property_notify();
        match name {
            "active" => self.set_active(value),
            "state" => self.set_state(value),
            _ => Err(SwitchError::StaleRequest),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&SwitchPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.property_notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.inner.property_notify.disconnect(id)
    }

    fn synchronize_tick(&self) -> Result<(), SwitchError> {
        if !self.snapshot().animating || self.widget().is_destroyed() {
            if let Some(id) = self.inner.tick.take() {
                self.widget().remove_tick_callback(id);
            }
            return Ok(());
        }
        if self.inner.tick.get().is_some() {
            return Ok(());
        }
        let weak = self.downgrade();
        let id = self
            .widget()
            .add_tick_callback(move |event| {
                let Some(switch) = weak.upgrade() else {
                    return false;
                };
                let time = event.clock.get_frame_time().ok().and_then(|time| {
                    u64::try_from(time)
                        .ok()?
                        .checked_mul(SWITCH_NANOSECONDS_PER_MICROSECOND)
                });
                if let Some(time) = time {
                    let _ = switch.advance_frame(time);
                }
                let active = switch.snapshot().animating && !switch.widget().is_destroyed();
                if !active {
                    switch.inner.tick.set(None);
                }
                active
            })
            .map_err(SwitchError::Widget)?;
        self.inner.tick.set(Some(id));
        Ok(())
    }
}

impl SwitchSnapshot {
    /// Derives the half-width handle from an explicit styled content allocation; odd widths keep
    /// the extra pixel in travel. No text/CSS measurement or RTL mirroring is inferred.
    pub fn handle_bounds(self, content: PixelRect) -> Result<PixelRect, SwitchError> {
        if !self.handle_position.is_finite() || !(0.0..=1.0).contains(&self.handle_position) {
            return Err(SwitchError::InvalidHandlePosition);
        }
        let width = content.width() / SWITCH_HANDLE_PARTS;
        let travel = content.width() - width;
        let offset = (self.handle_position * f64::from(travel)).round() as i64;
        let x = content
            .x()
            .checked_add(offset)
            .ok_or(SwitchError::Geometry(GeometryError::CoordinateOverflow))?;
        PixelRect::new(x, content.y(), width, content.height()).map_err(SwitchError::Geometry)
    }
}

impl Switch {
    // gtk_switch_init adds the press, then the pan; the pan runs first, so its drag-end sees
    // the press still owning a click and keeps the toggle animation the release starts.
    fn install_gestures(&self) -> Result<(), crate::event_controller::ControllerError> {
        let widget = self.widget();
        let press = crate::gesture::GestureMultiPress::new(&widget)?.gesture();
        let pan = crate::gesture::GesturePan::new_with_orientation(
            &widget,
            crate::box_layout::BoxOrientation::Horizontal,
        )?
        .gesture();
        for gesture in [&press, &pan] {
            gesture.set_touch_only(false);
            gesture.set_exclusive(true);
            gesture
                .controller()
                .set_propagation_phase(crate::event_controller::PropagationPhase::Bubble)?;
        }
        let weak = self.downgrade();
        press.connect_pressed(move |press| {
            if let Some(switch) = weak.upgrade() {
                switch.press_pressed(press.position.x);
            }
        });
        let weak = self.downgrade();
        press.connect_released(move |_| {
            if let Some(switch) = weak.upgrade() {
                switch.press_released();
            }
        });
        let weak = self.downgrade();
        pan.connect_pan(move |event| {
            if let Some(switch) = weak.upgrade() {
                switch.pan_moved(event.direction, event.offset);
            }
        });
        let weak = self.downgrade();
        pan.connect_drag_end(move |_| {
            if let Some(switch) = weak.upgrade() {
                switch.pan_ended();
            }
        });
        self.inner
            .gestures
            .replace(Some(SwitchGestures { press, pan }));
        Ok(())
    }

    fn gestures(&self) -> Option<(Gesture, Gesture)> {
        let gestures = self.inner.gestures.borrow();
        gestures
            .as_ref()
            .map(|gestures| (gestures.press.clone(), gestures.pan.clone()))
    }

    // A press claims its sequence; one outside the draggable handle half denies the pan.
    fn press_pressed(&self, x: f64) {
        let Some((press, pan)) = self.gestures() else {
            return;
        };
        let _ = press.set_state(EventSequenceState::Claimed);
        self.inner.in_switch.set(true);
        let half = f64::from(self.widget().allocated_width()) / 2.0;
        let active = self.is_active();
        if (active && x <= half) || (!active && x > half) {
            let _ = pan.set_state(EventSequenceState::Denied);
        }
    }

    fn press_released(&self) {
        let Some((press, _)) = self.gestures() else {
            return;
        };
        let sequence = press.get_current_sequence();
        if self.inner.in_switch.get() && press.handles_sequence(sequence) {
            let _ = self.begin_toggle_animation();
        }
    }

    // The handle follows the pan offset from its current end, clamped to its travel.
    fn pan_moved(&self, direction: GesturePanDirection, offset: f64) {
        let Some((_, pan)) = self.gestures() else {
            return;
        };
        let offset = if direction == GesturePanDirection::Left {
            -offset
        } else {
            offset
        };
        let _ = pan.set_state(EventSequenceState::Claimed);
        let half = self.widget().allocated_width() / SWITCH_HANDLE_PARTS as i32;
        if half <= 0 {
            return;
        }
        let travel = if self.is_active() {
            offset + f64::from(half)
        } else {
            offset
        };
        self.set_handle_position((travel / f64::from(half)).clamp(0.0, 1.0));
    }

    // A claimed pan commits the half the handle is in; an unclaimed one resets the handle
    // unless the press gesture owns the sequence.
    fn pan_ended(&self) {
        let Some((press, pan)) = self.gestures() else {
            return;
        };
        let sequence = pan.get_current_sequence();
        let active = if pan.get_sequence_state(sequence) == EventSequenceState::Claimed {
            self.snapshot().handle_position >= SWITCH_PAN_THRESHOLD
        } else if !press.handles_sequence(sequence) {
            self.is_active()
        } else {
            return;
        };
        self.set_handle_position(if active { 1.0 } else { 0.0 });
        let _ = self.set_active(active);
    }

    fn set_handle_position(&self, position: f64) {
        self.update(SwitchChangeKind::Visual, |state| {
            let changed = state.snapshot.handle_position != position;
            state.snapshot.handle_position = position;
            changed
        });
    }

    /// The last measure, allocation or event-window failure of the widget class, cleared on read.
    pub fn take_class_error(&self) -> Option<WidgetClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn slider_style(&self) -> Result<crate::css::CssComputedStyle, WidgetClassError> {
        let style = |error: crate::style_context::StyleContextError| {
            WidgetClassError::Style(Box::new(error.into()))
        };
        let widget = self.widget();
        widget
            .ensure_computed_style()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let context = widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let flags = context.get_state();
        Ok(context
            .capture()
            .and_then(|capture| capture.child(SWITCH_SLIDER_NODE, &[], flags))
            .map_err(style)?
            .computed())
    }

    // gtk_switch_create_pango_layouts: ON and OFF layouts from the widget text context.
    fn label_layouts(&self) -> Result<[WidgetTextLayout; 2], WidgetClassError> {
        if let Some(labels) = self.inner.labels.borrow().clone() {
            return Ok(labels);
        }
        let widget = self.widget();
        let layout = |text| {
            widget
                .create_pango_layout(Some(text))
                .map_err(|error| WidgetClassError::Drawing(Box::new(TextError(error))))
        };
        let labels = [layout(SWITCH_ON_TEXT)?, layout(SWITCH_OFF_TEXT)?];
        self.inner.labels.replace(Some(labels.clone()));
        Ok(labels)
    }

    // Logical pixel extents of the ON and OFF layouts, rounded out as pango pixel extents.
    fn label_sizes(&self) -> Result<[(i32, i32); 2], WidgetClassError> {
        let labels = self.label_layouts()?;
        let mut sizes = [(0, 0); 2];
        for (size, layout) in sizes.iter_mut().zip(&labels) {
            let prepared = layout
                .prepare()
                .map_err(|error| WidgetClassError::Drawing(Box::new(TextError(error))))?;
            *size = (
                prepared.layout.width().ceil() as i32,
                prepared.layout.height().ceil() as i32,
            );
        }
        Ok(sizes)
    }

    // gtk_switch_get_content_size inside the switch node box.
    fn measure_class(&self, axis: WidgetLayoutAxis) -> Result<WidgetAxisSize, WidgetClassError> {
        let widget = self.widget();
        widget
            .ensure_computed_style()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let slider_style = self.slider_style()?;
        let default = match axis {
            WidgetLayoutAxis::Horizontal if slider_style.minimum_width == 0 => {
                SWITCH_SLIDER_DEFAULT_SIZE
            }
            WidgetLayoutAxis::Vertical if slider_style.minimum_height == 0 => {
                SWITCH_SLIDER_DEFAULT_SIZE
            }
            _ => 0,
        };
        let slider = CssBoxExtents::of_style(&slider_style)?.request(
            axis,
            WidgetAxisSize {
                minimum: default,
                natural: default,
            },
        )?;
        let [on, off] = self.label_sizes()?;
        let content = match axis {
            WidgetLayoutAxis::Horizontal => {
                let text = on.0.max(off.0);
                WidgetAxisSize {
                    minimum: slider.minimum.max(text).saturating_mul(2),
                    natural: slider.natural.max(text).saturating_mul(2),
                }
            }
            WidgetLayoutAxis::Vertical => {
                let text = on.1.max(off.1);
                WidgetAxisSize {
                    minimum: slider.minimum.max(text),
                    natural: slider.natural.max(text),
                }
            }
        };
        CssBoxExtents::of(&widget)?.request(axis, content)
    }

    fn record_class_error(&self, error: WidgetClassError) {
        self.inner.class_error.replace(Some(error));
    }

    // Trough box, ON and OFF centred in their halves of the content box, the slider at the
    // handle position, then the focus outline when focus is visible.
    fn draw_class(&self, draw: &WidgetDraw) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        draw_css_box(&widget, &draw.context, allocation)?;
        let content = CssBoxExtents::of(&widget)?.content_box(allocation);
        let root = widget
            .get_style_context()
            .and_then(|context| context.capture().map_err(Into::into))
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?
            .computed();
        let labels = self.label_layouts()?;
        let half = content.width / SWITCH_HANDLE_PARTS as i32;
        let [on, off] = self.label_sizes()?;
        for (index, (layout, (width, height))) in labels.iter().zip([on, off]).enumerate() {
            let x = content.x + index as i32 * half + (half - width) / 2;
            let y = content.y + (content.height - height) / 2;
            self.paint_label(draw, layout, x, y, root.color)?;
        }
        let drawing = |error: SwitchError| WidgetClassError::Drawing(Box::new(error));
        let bounds = PixelRect::new(
            i64::from(content.x),
            i64::from(content.y),
            content.width.max(0) as u32,
            content.height.max(0) as u32,
        )
        .map_err(|error| drawing(SwitchError::Geometry(error)))?;
        let slider = self.snapshot().handle_bounds(bounds).map_err(drawing)?;
        let narrow =
            |value: i64| i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
        let slider = GdkRectangle {
            x: narrow(slider.x())?,
            y: narrow(slider.y())?,
            width: narrow(i64::from(slider.width()))?,
            height: narrow(i64::from(slider.height()))?,
        };
        draw_css_style_box(self.slider_style()?, &draw.context, slider)?;
        if widget.has_visible_focus()? {
            draw_css_outline(&root, &draw.context, allocation)?;
        }
        Ok(())
    }

    fn paint_label(
        &self,
        draw: &WidgetDraw,
        layout: &WidgetTextLayout,
        x: i32,
        y: i32,
        color: crate::color::ProfiledColor,
    ) -> Result<(), WidgetClassError> {
        let text = |error| WidgetClassError::Drawing(Box::new(TextError(error)));
        let origin = crate::vector_path::PathPoint::new(f64::from(x), f64::from(y))
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let mut options = layout.options();
        options.origin = origin;
        layout
            .set_options(options)
            .map_err(|error| text(Rc::new(error)))?;
        let prepared = layout.prepare().map_err(text)?;
        let fills = prepared
            .layout
            .vector_fills(crate::vector_path::FlattenOptions::default(), color)
            .map_err(|error| text(Rc::new(error)))?
            .into_iter()
            .map(|fill| crate::vector_render::VectorClippedFill { fill, clip: None })
            .collect::<Vec<_>>();
        draw.context
            .paint_vector_fills(&fills)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    fn realize_class(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let events = GdkEventMask::BUTTON_PRESS
            .union(GdkEventMask::BUTTON_RELEASE)
            .union(GdkEventMask::BUTTON1_MOTION)
            .union(GdkEventMask::POINTER_MOTION)
            .union(GdkEventMask::ENTER_NOTIFY)
            .union(GdkEventMask::LEAVE_NOTIFY);
        let window = crate::container::create_widget_child_window(
            widget,
            &parent,
            widget.allocation(),
            events,
            true,
        )?;
        self.inner.event_window.replace(Some(window));
        Ok(())
    }

    fn is_event_window(&self, event: &WidgetEvent) -> bool {
        let window = self.inner.event_window.borrow();
        match (window.as_ref(), event.event.get_window()) {
            (Some(window), Some(target)) => {
                target.native_id() == u64::from(window.native_window().id())
            }
            _ => false,
        }
    }
}

/// Text layout failures carried as class drawing errors.
#[derive(Debug)]
struct TextError(Rc<crate::widget::WidgetTextContextError>);

impl std::fmt::Display for TextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "switch label text: {:?}", self.0)
    }
}

impl std::error::Error for TextError {}

/// GtkSwitch class: the switch gadget request and painting, its input-only event window and the
/// prelight crossing handlers; failures of size requests are kept for take_class_error.
struct SwitchWidgetClass(Weak<Inner>);

impl SwitchWidgetClass {
    fn owner(&self) -> Option<Switch> {
        self.0.upgrade().map(|inner| Switch { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let unmeasured = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        let Some(switch) = self.owner() else {
            return unmeasured;
        };
        switch.measure_class(axis).unwrap_or_else(|error| {
            switch.record_class_error(error);
            unmeasured
        })
    }
}

impl WidgetClass for SwitchWidgetClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let window = self
            .owner()
            .and_then(|switch| switch.inner.event_window.borrow().clone());
        if let Some(window) = window {
            crate::container::wait_window(
                &window,
                window.move_resize(
                    f64::from(allocation.x),
                    f64::from(allocation.y),
                    f64::from(allocation.width),
                    f64::from(allocation.height),
                ),
            )
            .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let switch = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        switch.draw_class(draw)?;
        Ok(false)
    }

    fn style_updated(&self, widget: &WidgetState) {
        if let Some(switch) = self.owner() {
            switch.inner.labels.replace(None);
        }
        let _ = widget.queue_resize();
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let switch = self.owner().ok_or(WidgetNativeError::StaleOperation)?;
        switch.realize_class(widget)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_default().await?;
            let window = self
                .owner()
                .and_then(|switch| switch.inner.event_window.borrow().clone());
            if let Some(window) = window {
                window.show().await?;
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let window = self
                .owner()
                .and_then(|switch| switch.inner.event_window.borrow().clone());
            let hidden = match window {
                Some(window) => Some(window.hide().await?),
                None => None,
            };
            Ok(hidden.or(widget.unmap_default().await?))
        })
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let retired = self
                .owner()
                .and_then(|switch| switch.inner.event_window.borrow_mut().take());
            let first = match retired {
                Some(window) => {
                    crate::container::destroy_widget_child_window(widget, &window).await?
                }
                None => None,
            };
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn enter_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(switch) = self.owner().filter(|switch| switch.is_event_window(event)) {
            switch.inner.in_switch.set(true);
            let _ = event
                .widget
                .set_state_flags(WidgetStateFlags::PRELIGHT, false);
        }
        event.widget.button_event_default(event)
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        let inferior = matches!(
            event.event.payload(),
            crate::gdk_event::GdkEventPayload::Crossing { detail, .. }
                if *detail == crate::gdk_event::GdkNotifyType::Inferior as u32
        );
        if let Some(switch) = self
            .owner()
            .filter(|switch| switch.is_event_window(event) && !inferior)
        {
            switch.inner.in_switch.set(false);
            let _ = event.widget.unset_state_flags(WidgetStateFlags::PRELIGHT);
        }
        event.widget.button_event_default(event)
    }
}
