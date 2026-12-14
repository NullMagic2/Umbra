//! Module: hex_toolkit::range_input
//! Purpose: GtkRange's native input shared by Scale and Scrollbar: event window, gestures,
//! slider drags with grab offset and fine-tune, trough warps/pages/autoscroll, stepper
//! autoscroll, Escape/Shift keys, GTK grab, scroll-event handler and gadget states.
//! Created: 2026-11-20
//! Architecture: Scale and Scrollbar own one RangeInput and forward their realize, map,
//! allocate, event, scroll-event and state hooks; a RangeInputTarget supplies widget-local
//! gadget boxes for any slider value. Numeric moves emit RangeModel change-value.
//! Provenance: GTK 3.24.52 gtk/gtkrange.c (GTK Team, LGPL-2.0-or-later); independent Rust.

use crate::event_controller::ControllerError;
use crate::gdk_event::{GdkEvent, GdkEventMask, GdkEventType, GdkScrollDirection};
use crate::gdk_window::GdkWindow;
use crate::geometry::{GdkRectangle, PixelRect};
use crate::gesture::{EventSequenceState, Gesture};
use crate::range::{RangeAction, RangeAutoscroll, RangeDragLease, RangeError, RangeModel};
use crate::widget::{
    WidgetEvent, WidgetNativeError, WidgetState, WidgetStateFlags, WidgetStateFlagsChange,
};
use crate::x11::X11Request;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// GTK TIMEOUT_INITIAL, TIMEOUT_REPEAT and SCROLL_DELAY_FACTOR of the trough/stepper timer.
const RANGE_TIMEOUT_INITIAL_MS: u64 = 500;
const RANGE_TIMEOUT_REPEAT_MS: u64 = 50;
const RANGE_SCROLL_DELAY_FACTOR: u64 = 5;
/// Zoomed drags near an edge autoscroll within this many pixels (GTK SCROLL_EDGE_SIZE).
const RANGE_SCROLL_EDGE_SIZE: f64 = 15.0;
/// GTK MARK_SNAP_LENGTH and the three-delta approach window of update_slider_position.
const RANGE_MARK_SNAP_LENGTH: f64 = 12.0;
const RANGE_MARK_APPROACH_LENGTH: f64 = 3.0;
/// The fine-tune factor of scales, whose trough is shorter than their numeric range.
const RANGE_SCALE_ZOOM: f64 = 0.25;
/// Scrollbar wheel unit: min(page^(2/3), page/2).
const RANGE_WHEEL_EXPONENT: f64 = 2.0 / 3.0;
const RANGE_WHEEL_PAGE_DIVISOR: f64 = 2.0;
const RANGE_SHIFT_MASK: u32 = 1;
/// Keys gtk_range_key_press handles during a pointer grab: Escape and either Shift.
const RANGE_KEY_ESCAPE: u32 = 0xff1b;
const RANGE_KEY_SHIFT_L: u32 = 0xffe1;
const RANGE_KEY_SHIFT_R: u32 = 0xffe2;
/// GTK's stepper slots A, B, C and D.
pub const RANGE_STEPPER_SLOTS: usize = 4;
const RANGE_FINE_TUNE_CLASS: &str = "fine-tune";
const RANGE_DRAGGING_CLASS: &str = "dragging";
const RANGE_EVENT_MASK: GdkEventMask = GdkEventMask::SCROLL
    .union(GdkEventMask::SMOOTH_SCROLL)
    .union(GdkEventMask::BUTTON_PRESS)
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::POINTER_MOTION);

/// The gadget under the pointer or holding the grab; steppers are A, B, C, D (0 to 3).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum RangeLocation {
    #[default]
    None,
    /// Inside the widget but on no trough, slider or stepper.
    Widget,
    Trough,
    Slider,
    Stepper(usize),
}

/// GtkRange pointer state: mouse and grab locations, fine-tune zoom, and the slider, trough
/// and stepper A-D gadget states (widget state without prelight/active, plus their own).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RangeInputSnapshot {
    pub mouse_location: RangeLocation,
    pub grab_location: RangeLocation,
    pub zoom: bool,
    pub slider_state: WidgetStateFlags,
    pub trough_state: WidgetStateFlags,
    pub stepper_states: [WidgetStateFlags; RANGE_STEPPER_SLOTS],
}

/// One stepper's border box, direction (backward steppers are A and C) and arrow sensitivity
/// (gtk_range_calc_stepper_sensitivity for the end it moves toward).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RangeInputStepper {
    pub bounds: PixelRect,
    pub backward: bool,
    pub sensitive: bool,
}

/// Widget-local gadget boxes for one slider value: the allocation, the trough border and
/// content boxes, the slider margin box (its travel length) and border box (its hit area).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RangeInputLayout {
    pub bounds: PixelRect,
    pub trough: PixelRect,
    pub trough_content: PixelRect,
    pub slider: Option<PixelRect>,
    pub slider_border: Option<PixelRect>,
    pub steppers: [Option<RangeInputStepper>; RANGE_STEPPER_SLOTS],
}

/// Scrollbars scroll the wheel by a page-size power, other ranges by the page increment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RangeInputKind {
    #[allow(dead_code)]
    Scale,
    Scrollbar,
}

/// The concrete range behind one RangeInput; implementations hold their owner weakly.
pub(crate) trait RangeInputTarget {
    fn range(&self) -> Option<RangeModel>;

    fn kind(&self) -> RangeInputKind;

    fn layout(&self, value: f64) -> Result<RangeInputLayout, RangeError>;

    /// Mark values a dragged slider snaps to (GTK's range stop values).
    fn snap_values(&self) -> Vec<f64> {
        Vec::new()
    }
}

#[derive(Clone, Copy, Default)]
struct Pointer {
    mouse: Option<(f64, f64)>,
    mouse_location: RangeLocation,
    grab: RangeLocation,
    grab_button: u32,
    trough_click_forward: bool,
    in_drag: bool,
    zoom: bool,
    slide_initial_slider_position: f64,
    slide_initial_coordinate_delta: f64,
}

/// The drag gesture first, then multipress and long press grouped with it; newer controllers
/// run first, so a press reaches multipress before drag-begin, as in gtk_range_init.
struct Gestures {
    drag: Gesture,
    press: Gesture,
    long_press: Gesture,
}

struct State {
    widget: crate::widget::WeakWidgetState,
    target: Box<dyn RangeInputTarget>,
    pointer: Cell<Pointer>,
    window: RefCell<Option<GdkWindow>>,
    gestures: RefCell<Option<Gestures>>,
    drag_lease: RefCell<Option<Rc<RangeDragLease>>>,
    timer: RefCell<Option<crate::context::RuntimeTimer>>,
    step: Cell<RangeAction>,
    autoscroll: RefCell<Option<RangeAutoscroll>>,
    autoscroll_mode: Cell<RangeAction>,
}

impl Drop for State {
    fn drop(&mut self) {
        if let Some(gestures) = self.gestures.get_mut().take() {
            for gesture in [gestures.long_press, gestures.press, gestures.drag] {
                let _ = gesture.controller().detach();
            }
        }
    }
}

/// One range's native input; clones share it and dropping the last detaches the gestures.
#[derive(Clone)]
pub(crate) struct RangeInput {
    state: Rc<State>,
}

impl RangeInput {
    pub(crate) fn new(
        widget: &WidgetState,
        target: Box<dyn RangeInputTarget>,
    ) -> Result<Self, ControllerError> {
        let state = Rc::new(State {
            widget: widget.downgrade(),
            target,
            pointer: Cell::new(Pointer::default()),
            window: RefCell::new(None),
            gestures: RefCell::new(None),
            drag_lease: RefCell::new(None),
            timer: RefCell::new(None),
            step: Cell::new(RangeAction::None),
            autoscroll: RefCell::new(None),
            autoscroll_mode: Cell::new(RangeAction::None),
        });
        install_gestures(&state, widget)?;
        Ok(Self { state })
    }

    pub(crate) fn snapshot(&self) -> RangeInputSnapshot {
        let pointer = self.state.pointer.get();
        RangeInputSnapshot {
            mouse_location: pointer.mouse_location,
            grab_location: pointer.grab,
            zoom: pointer.zoom,
            slider_state: self.state.gadget_state(RangeLocation::Slider),
            trough_state: self.state.gadget_state(RangeLocation::Trough),
            stepper_states: [0, 1, 2, 3]
                .map(|index| self.state.gadget_state(RangeLocation::Stepper(index))),
        }
    }

    /// GTK realize: the widget shares its parent window and owns an input-only event window
    /// over its allocation selecting scroll, button, crossing and motion events.
    pub(crate) fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = crate::container::create_widget_child_window(
            widget,
            &parent,
            widget.allocation(),
            RANGE_EVENT_MASK,
            true,
        )?;
        self.state.window.replace(Some(window));
        Ok(())
    }

    pub(crate) async fn map(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        let first = widget.map_default().await?;
        let window = self.state.window.borrow().clone();
        if let Some(window) = window {
            window.show().await?;
        }
        Ok(first)
    }

    pub(crate) async fn unmap(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        self.state.stop_scrolling();
        let window = self.state.window.borrow().clone();
        let hidden = match window {
            Some(window) => Some(window.hide().await?),
            None => None,
        };
        Ok(hidden.or(widget.unmap_default().await?))
    }

    pub(crate) async fn unrealize(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<X11Request>, WidgetNativeError> {
        drop(self.state.timer.take());
        let retired = self.state.window.borrow_mut().take();
        let first = match retired {
            Some(window) => crate::container::destroy_widget_child_window(widget, &window).await?,
            None => None,
        };
        Ok(first.or(widget.unrealize_default().await?))
    }

    /// Moves the event window over a new allocation.
    pub(crate) fn allocate(&self, allocation: GdkRectangle) -> Result<(), WidgetNativeError> {
        let window = self.state.window.borrow().clone();
        if let Some(window) = window {
            crate::container::wait_window(
                &window,
                window.move_resize(
                    f64::from(allocation.x),
                    f64::from(allocation.y),
                    f64::from(allocation.width),
                    f64::from(allocation.height),
                ),
            )?;
        }
        Ok(())
    }

    /// GTK gtk_range_event: every event with coordinates moves the tracked pointer (a leave
    /// forgets it) and updates the mouse location; the event always propagates.
    pub(crate) fn event(&self, event: &WidgetEvent) -> bool {
        let mut pointer = self.state.pointer.get();
        if event.event.get_event_type() == GdkEventType::LeaveNotify {
            pointer.mouse = None;
        } else if let Some(point) = event.event.get_coords() {
            pointer.mouse = Some((point.x, point.y));
        } else {
            return false;
        }
        self.state.pointer.set(pointer);
        self.state.update_mouse_location();
        false
    }

    /// GTK gtk_range_scroll_event: change-value JUMP to value plus the wheel delta; the event
    /// stops here, so bubble scroll controllers of a range never run.
    pub(crate) fn scroll_event(&self, event: &WidgetEvent) -> bool {
        if event.widget.get_realized() {
            if let Some(range) = self.state.target.range() {
                let delta = wheel_delta(&range, self.state.target.kind(), &event.event);
                let value = range.get_value() + delta;
                if value.is_finite() {
                    let _ = range.change_value(RangeAction::Jump, value);
                }
            }
        }
        true
    }

    /// GTK gtk_range_state_flags_changed: an insensitive range ends its grab and timers.
    pub(crate) fn state_flags_changed(&self, change: &WidgetStateFlagsChange) {
        if change.current.contains(WidgetStateFlags::INSENSITIVE) {
            self.state.stop_scrolling();
        }
    }

    /// GTK gtk_range_key_press: Escape in an active drag ends the grab (the value stays); Shift
    /// while dragging toggles fine-tune from the slider's position. Releases change nothing.
    pub(crate) fn key_press(&self, event: &WidgetEvent) -> bool {
        let Some(keyval) = event.event.get_keyval() else {
            return false;
        };
        let pointer = self.state.pointer.get();
        let dragging = self
            .state
            .gesture(|g| &g.drag)
            .is_some_and(|drag| drag.is_active());
        if dragging && keyval == RANGE_KEY_ESCAPE && pointer.grab != RangeLocation::None {
            self.state.stop_scrolling();
            return true;
        }
        if pointer.in_drag && matches!(keyval, RANGE_KEY_SHIFT_L | RANGE_KEY_SHIFT_R) {
            self.state.restart_slide();
            self.state.update_zoom_state(!pointer.zoom);
            return true;
        }
        false
    }

    /// GTK gtk_range_grab_notify: a GTK grab shadowing the range ends its scrolling.
    pub(crate) fn grab_notify(&self, was_shadowed: bool) {
        if !was_shadowed {
            self.state.stop_scrolling();
        }
    }

    /// Extra state flags of the slider or trough CSS node over the widget's own.
    pub(crate) fn gadget_state(&self, location: RangeLocation) -> WidgetStateFlags {
        self.state.gadget_state(location)
    }
}

fn install_gestures(state: &Rc<State>, widget: &WidgetState) -> Result<(), ControllerError> {
    let drag = crate::gesture::GestureDrag::new(widget)?.gesture();
    drag.set_button(0);
    let press = crate::gesture::GestureMultiPress::new(widget)?.gesture();
    press.set_button(0);
    drag.group(&press)?;
    let long_press = crate::gesture::GestureLongPress::new(widget)?.gesture();
    long_press.set_button(0);
    drag.group(&long_press)?;
    let weak = Rc::downgrade(state);
    drag.connect_drag_begin(move |_| with_state(&weak, |state| state.drag_begin()));
    let weak = Rc::downgrade(state);
    drag.connect_drag_update(move |offset| {
        let offset = *offset;
        with_state(&weak, |state| state.drag_update(offset.x, offset.y));
    });
    let weak = Rc::downgrade(state);
    drag.connect_drag_end(move |_| {
        with_state(&weak, |state| {
            state.set_pointer(|pointer| pointer.in_drag = false);
            state.stop_scrolling();
        });
    });
    let weak = Rc::downgrade(state);
    press.connect_pressed(move |press| {
        let position = press.position;
        with_state(&weak, |state| state.pressed(position.x, position.y));
    });
    let weak = Rc::downgrade(state);
    press.connect_released(move |press| {
        let position = press.position;
        with_state(&weak, |state| {
            state.set_pointer(|pointer| {
                pointer.mouse = Some((position.x, position.y));
                pointer.in_drag = false;
            });
            state.stop_scrolling();
        });
    });
    let weak = Rc::downgrade(state);
    long_press.connect_long_pressed(move |_| with_state(&weak, |state| state.long_pressed()));
    state.gestures.replace(Some(Gestures {
        drag,
        press,
        long_press,
    }));
    Ok(())
}

fn with_state(weak: &Weak<State>, action: impl FnOnce(&Rc<State>)) {
    if let Some(state) = weak.upgrade() {
        action(&state);
    }
}

impl State {
    fn widget(&self) -> Option<WidgetState> {
        self.widget
            .upgrade()
            .filter(|widget| !widget.is_destroyed())
    }

    fn set_pointer(&self, change: impl FnOnce(&mut Pointer)) {
        let mut pointer = self.pointer.get();
        change(&mut pointer);
        self.pointer.set(pointer);
    }

    fn gesture(&self, pick: impl FnOnce(&Gestures) -> &Gesture) -> Option<Gesture> {
        self.gestures
            .borrow()
            .as_ref()
            .map(|gestures| pick(gestures).clone())
    }

    fn layout(&self) -> Option<RangeInputLayout> {
        let range = self.target.range()?;
        self.target.layout(range.get_value()).ok()
    }

    fn horizontal(&self) -> bool {
        self.target.range().is_some_and(|range| {
            range.get_orientation() == crate::box_layout::BoxOrientation::Horizontal
        })
    }

    fn main_axis(&self, x: f64, y: f64) -> f64 {
        if self.horizontal() { x } else { y }
    }

    /// A gadget's CSS state: widget flags less prelight/active, plus prelight under a sensitive
    /// pointer and active while grabbed; a stepper at its end is only insensitive.
    fn gadget_state(&self, location: RangeLocation) -> WidgetStateFlags {
        let Some(widget) = self.widget() else {
            return WidgetStateFlags::NORMAL;
        };
        let cleared = WidgetStateFlags::PRELIGHT.bits() | WidgetStateFlags::ACTIVE.bits();
        let mut bits = widget.get_state_flags().bits() & !cleared;
        let pointer = self.pointer.get();
        if matches!(location, RangeLocation::None | RangeLocation::Widget) {
            return WidgetStateFlags::from_bits(bits).unwrap_or(WidgetStateFlags::NORMAL);
        }
        if let RangeLocation::Stepper(index) = location {
            let sensitive = self
                .layout()
                .and_then(|layout| layout.steppers.get(index).copied().flatten())
                .is_none_or(|stepper| stepper.sensitive);
            if !sensitive {
                bits |= WidgetStateFlags::INSENSITIVE.bits();
            }
            if bits & WidgetStateFlags::INSENSITIVE.bits() != 0 {
                return WidgetStateFlags::from_bits(bits).unwrap_or(WidgetStateFlags::NORMAL);
            }
        }
        if pointer.mouse_location == location && bits & WidgetStateFlags::INSENSITIVE.bits() == 0 {
            bits |= WidgetStateFlags::PRELIGHT.bits();
        }
        if pointer.grab == location {
            bits |= WidgetStateFlags::ACTIVE.bits();
        }
        WidgetStateFlags::from_bits(bits).unwrap_or(WidgetStateFlags::NORMAL)
    }

    /// GTK gtk_range_update_mouse_location: the grab, else steppers, slider, trough-slider union
    /// or widget under the pointer; any location prelights the widget, none clears it.
    fn update_mouse_location(&self) {
        let Some(widget) = self.widget() else {
            return;
        };
        let pointer = self.pointer.get();
        let location = if pointer.grab != RangeLocation::None {
            pointer.grab
        } else {
            match (pointer.mouse, self.layout()) {
                (Some((x, y)), Some(layout)) => location_at(&layout, x, y),
                _ => RangeLocation::None,
            }
        };
        if location == pointer.mouse_location {
            return;
        }
        self.set_pointer(|pointer| pointer.mouse_location = location);
        let _ = if location == RangeLocation::None {
            widget.unset_state_flags(WidgetStateFlags::PRELIGHT)
        } else {
            widget.set_state_flags(WidgetStateFlags::PRELIGHT, false)
        };
        let _ = widget.queue_draw();
    }

    fn set_style_class(&self, class: &str, enabled: bool) {
        let Some(context) = self
            .widget()
            .and_then(|widget| widget.get_style_context().ok())
        else {
            return;
        };
        if enabled {
            let _ = context.add_class(class);
        } else {
            context.remove_class(class);
        }
    }

    fn update_zoom_state(&self, enabled: bool) {
        self.set_style_class(RANGE_FINE_TUNE_CLASS, enabled);
        self.set_pointer(|pointer| pointer.zoom = enabled);
    }

    /// GTK range_grab_add: a GTK grab (key events reach the range first), no GDK grab; a slider
    /// grab marks the Range as dragging so its moves skip the value animation.
    fn grab_add(&self, location: RangeLocation) {
        self.set_pointer(|pointer| pointer.grab = location);
        if let Some(widget) = self.widget() {
            let _ = widget.grab_add();
        }
        if location == RangeLocation::Slider && self.drag_lease.borrow().is_none() {
            let lease = self
                .target
                .range()
                .and_then(|range| range.begin_drag_input().ok());
            self.drag_lease.replace(lease);
        }
        self.update_mouse_location();
        self.set_style_class(RANGE_DRAGGING_CLASS, true);
        if let Some(widget) = self.widget() {
            let _ = widget.queue_draw();
        }
    }

    fn grab_remove(&self) {
        if self.pointer.get().grab == RangeLocation::None {
            return;
        }
        self.set_pointer(|pointer| pointer.grab = RangeLocation::None);
        if let Some(widget) = self.widget() {
            let _ = widget.grab_remove();
        }
        drop(self.drag_lease.take());
        self.update_mouse_location();
        self.update_zoom_state(false);
        self.set_style_class(RANGE_DRAGGING_CLASS, false);
        if let Some(widget) = self.widget() {
            let _ = widget.queue_draw();
        }
    }

    /// GTK stop_scrolling: the grab, the step timer and autoscroll end.
    fn stop_scrolling(&self) {
        self.grab_remove();
        drop(self.timer.take());
        self.step.set(RangeAction::None);
        self.remove_autoscroll();
    }

    fn remove_autoscroll(&self) {
        if let Some(autoscroll) = self.autoscroll.take() {
            autoscroll.stop();
        }
        self.autoscroll_mode.set(RangeAction::None);
    }

    fn add_autoscroll(&self, mode: RangeAction) {
        self.remove_autoscroll();
        let Some(range) = self.target.range() else {
            return;
        };
        if let Ok(autoscroll) = range.start_autoscroll(mode, 0.0) {
            self.autoscroll.replace(Some(autoscroll));
            self.autoscroll_mode.set(mode);
        }
    }

    /// GTK coord_to_value: the main-axis coordinate past the trough content start over the
    /// trough-minus-slider length, inverted for an effectively inverted range.
    fn coord_to_value(&self, layout: &RangeInputLayout, coordinate: f64) -> Option<f64> {
        let range = self.target.range()?;
        let snapshot = range.snapshot();
        let horizontal = self.horizontal();
        let main = |rect: PixelRect| {
            if horizontal {
                (rect.x() as f64, f64::from(rect.width()))
            } else {
                (rect.y() as f64, f64::from(rect.height()))
            }
        };
        let (start, trough_length) = main(layout.trough_content);
        let slider_length = layout.slider.map_or(0.0, |slider| main(slider).1);
        let mut fraction = if trough_length == slider_length {
            1.0
        } else {
            (coordinate - start).max(0.0) / (trough_length - slider_length)
        };
        if snapshot.effective_inverted {
            fraction = 1.0 - fraction;
        }
        let numeric = snapshot.adjustment;
        let value = numeric.lower + fraction * (numeric.upper - numeric.lower - numeric.page_size);
        value.is_finite().then_some(value)
    }

    /// GTK range_get_scroll_for_grab: steppers by button (step, page, start/end), the trough
    /// one page toward the click.
    fn scroll_for_grab(&self) -> RangeAction {
        let pointer = self.pointer.get();
        let invert = self
            .target
            .range()
            .is_some_and(|range| range.snapshot().effective_inverted);
        let pick = |forward: bool, backward: RangeAction, onward: RangeAction| {
            if forward != invert { onward } else { backward }
        };
        match pointer.grab {
            RangeLocation::Stepper(index) => {
                let forward = self
                    .layout()
                    .and_then(|layout| layout.steppers[index])
                    .is_some_and(|stepper| !stepper.backward);
                match pointer.grab_button {
                    crate::gdk_event::GDK_BUTTON_PRIMARY => {
                        pick(forward, RangeAction::StepBackward, RangeAction::StepForward)
                    }
                    crate::gdk_event::GDK_BUTTON_SECONDARY => {
                        pick(forward, RangeAction::PageBackward, RangeAction::PageForward)
                    }
                    crate::gdk_event::GDK_BUTTON_MIDDLE => {
                        pick(forward, RangeAction::Start, RangeAction::End)
                    }
                    _ => RangeAction::None,
                }
            }
            RangeLocation::Trough if pointer.trough_click_forward => RangeAction::PageForward,
            RangeLocation::Trough => RangeAction::PageBackward,
            _ => RangeAction::None,
        }
    }

    /// GTK gtk_range_scroll through step_back/forward, page_back/forward and start/end.
    fn scroll(&self, action: RangeAction) {
        if let Some(range) = self.target.range() {
            let _ = range.apply(action);
        }
    }

    /// GTK gtk_range_add_step_timer (trough pages): one scroll now, the next after 500 + 250 ms,
    /// then every 250 ms until the grab ends, past the pointer and at an end alike.
    fn add_step_timer(self: &Rc<Self>, step: RangeAction) {
        if step == RangeAction::None {
            return;
        }
        drop(self.timer.take());
        self.step.set(step);
        self.arm_timer(RANGE_TIMEOUT_INITIAL_MS, false);
        self.scroll(step);
    }

    fn arm_timer(self: &Rc<Self>, milliseconds: u64, repeat: bool) {
        let service = self
            .widget()
            .and_then(|widget| widget.timer_event_runtime().ok().flatten())
            .and_then(|runtime| runtime.timing_service())
            .and_then(|service| service.upgrade());
        let Some(service) = service else {
            return;
        };
        let weak = Rc::downgrade(self);
        let timer = service.timeout_full(
            crate::context::DEFAULT_IDLE_PRIORITY,
            milliseconds,
            move || {
                if let Some(state) = weak.upgrade() {
                    state.timer_fired(repeat);
                }
            },
        );
        self.timer.replace(timer.ok());
    }

    // GTK initial_timeout installs the repeat; second_timeout scrolls and continues.
    fn timer_fired(self: &Rc<Self>, repeat: bool) {
        drop(self.timer.take());
        let step = self.step.get();
        if step == RangeAction::None {
            return;
        }
        if repeat {
            self.scroll(step);
        }
        if self.step.get() != RangeAction::None && self.timer.borrow().is_none() {
            self.arm_timer(RANGE_TIMEOUT_REPEAT_MS * RANGE_SCROLL_DELAY_FACTOR, true);
        }
    }

    /// GTK gtk_range_multipress_gesture_pressed.
    fn pressed(self: &Rc<Self>, x: f64, y: f64) {
        let (Some(widget), Some(press)) = (self.widget(), self.gesture(|g| &g.press)) else {
            return;
        };
        if !widget.has_focus() {
            let _ = widget.grab_focus();
        }
        let button = press.get_current_button();
        let event = press.get_last_event(press.get_current_sequence());
        let shift = event
            .as_ref()
            .and_then(GdkEvent::get_state)
            .is_some_and(|state| state & RANGE_SHIFT_MASK != 0);
        let touch = event
            .as_ref()
            .and_then(GdkEvent::get_source_device)
            .is_some_and(|device| {
                device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            });
        self.set_pointer(|pointer| {
            pointer.mouse = Some((x, y));
            pointer.grab_button = button;
        });
        self.update_mouse_location();
        let location = self.pointer.get().mouse_location;
        let primary_warps = widget.setting_boolean(
            crate::settings::PRIMARY_BUTTON_WARPS_SLIDER_SETTING,
            crate::settings::DEFAULT_PRIMARY_BUTTON_WARPS_SLIDER,
        );
        let primary = button == crate::gdk_event::GDK_BUTTON_PRIMARY;
        let middle = button == crate::gdk_event::GDK_BUTTON_MIDDLE;
        let secondary = button == crate::gdk_event::GDK_BUTTON_SECONDARY;
        let Some(layout) = self.layout() else {
            return;
        };
        if location == RangeLocation::Slider && secondary {
            let _ = press.set_state(EventSequenceState::Claimed);
            let _ = widget.popup_menu();
            return;
        }
        match location {
            RangeLocation::Slider => {
                if shift {
                    self.update_zoom_state(true);
                }
                if let Some(slider) = layout.slider {
                    self.update_initial_slider_position(x, y, slider);
                }
                self.grab_add(RangeLocation::Slider);
            }
            // Steppers autoscroll by a twentieth of a step or page per frame, even when their
            // end is reached (they only draw insensitive); the middle button jumps to an end.
            RangeLocation::Stepper(index) => {
                self.grab_add(RangeLocation::Stepper(index));
                let scroll = self.scroll_for_grab();
                if matches!(scroll, RangeAction::Start | RangeAction::End) {
                    self.scroll(scroll);
                } else if scroll != RangeAction::None {
                    self.add_autoscroll(scroll);
                }
            }
            RangeLocation::Trough
                if touch || (primary && primary_warps != shift) || (middle && !primary_warps) =>
            {
                self.warp(&layout, x, y);
            }
            RangeLocation::Trough if primary || middle => {
                self.trough_click(&layout, x, y);
                let scroll = self.scroll_for_grab();
                self.add_step_timer(scroll);
            }
            RangeLocation::Trough if secondary => {
                self.trough_click(&layout, x, y);
                let forward = self.pointer.get().trough_click_forward;
                self.add_autoscroll(if forward {
                    RangeAction::End
                } else {
                    RangeAction::Start
                });
            }
            _ => {}
        }
        let grab = self.pointer.get().grab;
        // A slider grab leaves the claim to drag-begin.
        if grab != RangeLocation::None && grab != RangeLocation::Slider {
            let _ = press.set_state(EventSequenceState::Claimed);
        }
    }

    fn trough_click(&self, layout: &RangeInputLayout, x: f64, y: f64) {
        let value = self.target.range().map_or(0.0, |range| range.get_value());
        let clicked = self.coord_to_value(layout, self.main_axis(x, y));
        self.set_pointer(|pointer| {
            pointer.trough_click_forward = clicked.is_some_and(|clicked| clicked > value);
        });
        self.grab_add(RangeLocation::Trough);
    }

    /// The warp: the slider centred on the pointer by the low/high value average, its
    /// position becomes the drag anchor and the slider grab starts with one slider update.
    fn warp(&self, layout: &RangeInputLayout, x: f64, y: f64) {
        let horizontal = self.horizontal();
        let length = layout.slider.map_or(0.0, |slider| {
            f64::from(if horizontal {
                slider.width()
            } else {
                slider.height()
            })
        });
        let coordinate = self.main_axis(x, y);
        let (Some(high), Some(low)) = (
            self.coord_to_value(layout, coordinate),
            self.coord_to_value(layout, coordinate - length),
        ) else {
            return;
        };
        let warped = self
            .target
            .layout((low + high) / 2.0)
            .ok()
            .and_then(|warped| warped.slider)
            .or(layout.slider);
        if let Some(slider) = warped {
            self.update_initial_slider_position(x, y, slider);
        }
        self.grab_add(RangeLocation::Slider);
        self.update_slider_position(x, y);
    }

    /// GTK update_initial_slider_position: the slider origin, floored at zero, and the
    /// pointer's offset from it.
    fn update_initial_slider_position(&self, x: f64, y: f64, slider: PixelRect) {
        let origin = if self.horizontal() {
            slider.x()
        } else {
            slider.y()
        } as f64;
        let position = origin.max(0.0);
        let coordinate = self.main_axis(x, y);
        self.set_pointer(|pointer| {
            pointer.slide_initial_slider_position = position;
            pointer.slide_initial_coordinate_delta = coordinate - position;
        });
    }

    /// Shift during a drag: the slider's margin-box origin becomes the anchor, so zooming goes
    /// on from the slider (unzoomed, the next motion returns it to the grab offset).
    fn restart_slide(&self) {
        let Some(slider) = self.layout().and_then(|layout| layout.slider) else {
            return;
        };
        let origin = if self.horizontal() {
            slider.x()
        } else {
            slider.y()
        } as f64;
        self.set_pointer(|pointer| pointer.slide_initial_slider_position = origin);
    }

    /// GTK update_slider_position: the slider follows the pointer from its grab offset,
    /// scaled by the fine-tune zoom, snaps to a nearby mark and emits change-value JUMP.
    fn update_slider_position(&self, x: f64, y: f64) {
        let (Some(range), Some(layout)) = (self.target.range(), self.layout()) else {
            return;
        };
        let pointer = self.pointer.get();
        let numeric = range.adjustment().snapshot();
        let zoom = if pointer.zoom {
            let trough = f64::from(if self.horizontal() {
                layout.trough.width()
            } else {
                layout.trough.height()
            });
            let factor = (trough / (numeric.upper - numeric.lower - numeric.page_size)).min(1.0);
            if factor == 1.0 {
                RANGE_SCALE_ZOOM
            } else {
                factor
            }
        } else {
            1.0
        };
        let coordinate = self.main_axis(x, y);
        let delta = coordinate
            - pointer.slide_initial_coordinate_delta
            - pointer.slide_initial_slider_position;
        let position = pointer.slide_initial_slider_position + zoom * delta;
        let (Some(mut value), Some(next)) = (
            self.coord_to_value(&layout, position),
            self.coord_to_value(&layout, position + 1.0),
        ) else {
            return;
        };
        let mark_delta = (next - value).abs();
        let snapped = self.target.snap_values().into_iter().find(|mark| {
            (numeric.value - mark).abs() < RANGE_MARK_APPROACH_LENGTH * mark_delta
                && (value - mark).abs() < RANGE_MARK_SNAP_LENGTH * mark_delta
        });
        if let Some(mark) = snapped {
            value = mark;
        }
        let _ = range.change_value(RangeAction::Jump, value);
    }

    /// GTK update_autoscroll_mode: a zoomed drag within SCROLL_EDGE_SIZE of an end steps that
    /// way on every frame (explicit inversion swaps the ends).
    fn update_autoscroll_mode(&self) {
        let pointer = self.pointer.get();
        let mut mode = RangeAction::None;
        if let (true, Some(widget), Some((x, y))) = (pointer.zoom, self.widget(), pointer.mouse) {
            let allocation = widget.allocation();
            let (size, position) = if self.horizontal() {
                (f64::from(allocation.width), x)
            } else {
                (f64::from(allocation.height), y)
            };
            let inverted = self
                .target
                .range()
                .is_some_and(|range| range.get_inverted());
            if position < RANGE_SCROLL_EDGE_SIZE {
                mode = if inverted {
                    RangeAction::StepForward
                } else {
                    RangeAction::StepBackward
                };
            } else if position > size - RANGE_SCROLL_EDGE_SIZE {
                mode = if inverted {
                    RangeAction::StepBackward
                } else {
                    RangeAction::StepForward
                };
            }
        }
        if mode != self.autoscroll_mode.get() {
            if mode == RangeAction::None {
                self.remove_autoscroll();
            } else {
                self.add_autoscroll(mode);
            }
        }
    }

    fn drag_begin(&self) {
        if self.pointer.get().grab == RangeLocation::Slider {
            if let Some(drag) = self.gesture(|g| &g.drag) {
                let _ = drag.set_state(EventSequenceState::Claimed);
            }
        }
    }

    /// GTK gtk_range_drag_gesture_update; trough autoscroll speed follows the cross offset.
    fn drag_update(&self, offset_x: f64, offset_y: f64) {
        let horizontal = self.horizontal();
        if let Some(autoscroll) = self.autoscroll.borrow().as_ref() {
            let _ = autoscroll.set_cross_offset(if horizontal { offset_y } else { offset_x });
        }
        if self.pointer.get().grab != RangeLocation::Slider {
            return;
        }
        let Some(start) = self
            .gesture(|g| &g.drag)
            .and_then(|drag| drag.get_start_point())
        else {
            return;
        };
        let (x, y) = (start.x + offset_x, start.y + offset_y);
        self.set_pointer(|pointer| {
            pointer.mouse = Some((x, y));
            pointer.in_drag = true;
        });
        self.update_autoscroll_mode();
        if self.autoscroll_mode.get() == RangeAction::None {
            self.update_slider_position(x, y);
        }
    }

    /// GTK gtk_range_long_press_gesture_pressed: holding still on the slider zooms.
    fn long_pressed(&self) {
        self.update_mouse_location();
        let pointer = self.pointer.get();
        if !pointer.in_drag && pointer.mouse_location == RangeLocation::Slider {
            self.update_zoom_state(true);
        }
    }
}

fn contains(rect: PixelRect, x: f64, y: f64) -> bool {
    x >= rect.x() as f64
        && x < rect.right() as f64
        && y >= rect.y() as f64
        && y < rect.bottom() as f64
}

fn location_at(layout: &RangeInputLayout, x: f64, y: f64) -> RangeLocation {
    for (index, stepper) in layout.steppers.iter().enumerate() {
        if stepper.is_some_and(|stepper| contains(stepper.bounds, x, y)) {
            return RangeLocation::Stepper(index);
        }
    }
    if layout
        .slider_border
        .is_some_and(|slider| contains(slider, x, y))
    {
        return RangeLocation::Slider;
    }
    let trace = match layout.slider_border {
        Some(slider) => union(layout.trough, slider),
        None => layout.trough,
    };
    if contains(trace, x, y) {
        RangeLocation::Trough
    } else if contains(layout.bounds, x, y) {
        RangeLocation::Widget
    } else {
        RangeLocation::None
    }
}

fn union(first: PixelRect, second: PixelRect) -> PixelRect {
    let x = first.x().min(second.x());
    let y = first.y().min(second.y());
    let right = first.right().max(second.right());
    let bottom = first.bottom().max(second.bottom());
    let extent = |value: i64| u32::try_from(value).unwrap_or(u32::MAX);
    PixelRect::new(x, y, extent(right - x), extent(bottom - y)).unwrap_or(first)
}

/// GTK _gtk_range_get_wheel_delta: smooth deltas (dx only for a horizontal range) or one
/// discrete step of the scroll unit, negated for a move along an explicitly inverted range.
fn wheel_delta(range: &RangeModel, kind: RangeInputKind, event: &GdkEvent) -> f64 {
    let numeric = range.adjustment().snapshot();
    let unit = match kind {
        RangeInputKind::Scrollbar => numeric
            .page_size
            .powf(RANGE_WHEEL_EXPONENT)
            .min(numeric.page_size / RANGE_WHEEL_PAGE_DIVISOR),
        RangeInputKind::Scale => numeric.page_increment,
    };
    let horizontal_range = range.get_orientation() == crate::box_layout::BoxOrientation::Horizontal;
    let (delta, horizontal_move) = if let Some(deltas) = event.get_scroll_deltas() {
        if deltas.x != 0.0 && horizontal_range {
            (deltas.x * unit, true)
        } else {
            (deltas.y * unit, false)
        }
    } else if let Some(direction) = event.get_scroll_direction() {
        let horizontal = matches!(
            direction,
            GdkScrollDirection::Left | GdkScrollDirection::Right
        );
        let backward = matches!(direction, GdkScrollDirection::Up | GdkScrollDirection::Left);
        (if backward { -unit } else { unit }, horizontal)
    } else {
        (0.0, false)
    };
    if range.get_inverted() && horizontal_range == horizontal_move {
        -delta
    } else {
        delta
    }
}
