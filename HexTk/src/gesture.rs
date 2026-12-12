//! Module: hex_toolkit.gesture
//! Purpose: Recognize owned pointer/touch sequences and dispatch gesture actions.
//! Created: 2026-10-25
//! Architecture: Widget-owned EventControllers retain recognizers; weak gesture groups
//! coordinate sequence states and immutable events outlive callback delivery.
//! Signals preserve ordinary/class/after phases and support stopping an emission.
//! Timed recognizers use shared Settings defaults and cancellable runtime sources.
//! Provenance: GTK 3.24.52 gesture sources, LGPL-2.0-or-later; Rust ownership/state.

use crate::box_layout::BoxOrientation;
use crate::context::{MainLoop, RuntimeTimer, RuntimeTimingService, WeakRuntimeTimingService};
use crate::event_controller::{
    ControllerError, EventController, EventControllerClass, WeakEventController,
};
use crate::gdk_device::{GdkAxisUse, GdkDevice, GdkDeviceTool, GdkDeviceWindow, GdkInputSource};
use crate::gdk_event::{
    GDK_BUTTON1_MASK, GdkEvent, GdkEventMask, GdkEventPayload, GdkEventPoint, GdkEventSequence,
    GdkEventType, GdkTouchpadPhase,
};
use crate::geometry::GdkRectangle;
use crate::signal::{HandlerId, Signal};
use crate::widget::WidgetState;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::{Rc, Weak};

pub const GESTURE_HISTORY_MILLISECONDS: u32 = 150;
pub const DEFAULT_LONG_PRESS_MILLISECONDS: u32 = crate::settings::DEFAULT_LONG_PRESS_MILLISECONDS;
pub const DEFAULT_MULTI_PRESS_MILLISECONDS: u32 =
    crate::settings::DEFAULT_DOUBLE_CLICK_MILLISECONDS;
pub const DEFAULT_GESTURE_DISTANCE: f64 = crate::settings::DEFAULT_DOUBLE_CLICK_DISTANCE as f64;
pub const MIN_LONG_PRESS_DELAY_FACTOR: f64 = 0.5;
pub const MAX_LONG_PRESS_DELAY_FACTOR: f64 = 2.0;
pub const DEFAULT_LONG_PRESS_DELAY_FACTOR: f64 = 1.0;
pub const GESTURE_ANY_BUTTON: u32 = 0;
const MILLISECONDS_PER_SECOND: f64 = 1000.0;
const SERVER_TIME_HALF_RANGE: u32 = 1_u32 << 31;
const POINTER_BUTTON_LIMIT: u32 = 5;
const POINTER_DEFAULT_SEARCH_BUTTONS: u32 = 3;
const TWO_POINTS: usize = 2;
const PAN_AXIS_FACTOR: f64 = 2.0;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum EventSequenceState {
    #[default]
    None,
    Claimed,
    Denied,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GestureKind {
    Basic,
    Single,
    Drag,
    Pan,
    Rotate,
    Zoom,
    Swipe,
    MultiPress,
    LongPress,
    Stylus,
}

fn gesture_event_mask(kind: GestureKind, touch_only: bool) -> GdkEventMask {
    if matches!(
        kind,
        GestureKind::Basic | GestureKind::Rotate | GestureKind::Zoom
    ) {
        GdkEventMask::TOUCH.union(GdkEventMask::TOUCHPAD_GESTURE)
    } else if touch_only {
        GdkEventMask::TOUCH
    } else {
        GdkEventMask::TOUCH
            .union(GdkEventMask::BUTTON_PRESS)
            .union(GdkEventMask::BUTTON_RELEASE)
            .union(GdkEventMask::BUTTON_MOTION)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct GestureSequenceChange {
    pub sequence: Option<GdkEventSequence>,
    pub state: EventSequenceState,
}

#[derive(Clone, Copy, Debug)]
pub struct GestureAngle {
    pub angle: f64,
    pub delta: f64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GesturePanDirection {
    Left,
    Right,
    Up,
    Down,
}

#[derive(Clone, Copy, Debug)]
pub struct GesturePanEvent {
    pub direction: GesturePanDirection,
    pub offset: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct GesturePress {
    pub count: u32,
    pub position: GdkEventPoint,
}

#[derive(Clone)]
pub enum GestureProperty {
    Bool(bool),
    Button(u32),
    Points(usize),
    Window(Option<GdkDeviceWindow>),
    Orientation(BoxOrientation),
    DelayFactor(f64),
}

type Sequence = Option<GdkEventSequence>;
type ClassResult = Result<(), ControllerError>;

/// Class handlers run between ordinary and after handlers (first for angle/scale changes).
pub trait GestureClass {
    fn check(&self, gesture: &Gesture) -> bool {
        gesture.check_default()
    }
    fn begin(&self, gesture: &Gesture, sequence: Sequence) -> ClassResult {
        gesture.begin_default(sequence)
    }
    fn update(&self, gesture: &Gesture, sequence: Sequence) -> ClassResult {
        gesture.update_default(sequence)
    }
    fn end(&self, gesture: &Gesture, sequence: Sequence) -> ClassResult {
        gesture.end_default(sequence)
    }
    fn cancel(&self, gesture: &Gesture, sequence: Sequence) -> ClassResult {
        gesture.cancel_default(sequence)
    }
    fn sequence_state_changed(
        &self,
        gesture: &Gesture,
        event: &GestureSequenceChange,
    ) -> ClassResult {
        gesture.sequence_state_changed_default(event)
    }
    fn drag_begin(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn drag_update(&self, gesture: &Gesture, event: &GdkEventPoint) -> ClassResult {
        gesture.drag_update_default(event)
    }
    fn drag_end(&self, gesture: &Gesture, event: &GdkEventPoint) -> ClassResult {
        gesture.drag_end_default(event)
    }
    fn pan(&self, _gesture: &Gesture, _event: &GesturePanEvent) -> ClassResult {
        Ok(())
    }
    fn angle(&self, _gesture: &Gesture, _event: &GestureAngle) -> ClassResult {
        Ok(())
    }
    fn scale(&self, _gesture: &Gesture, _event: &f64) -> ClassResult {
        Ok(())
    }
    fn swipe(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn pressed(&self, _gesture: &Gesture, _event: &GesturePress) -> ClassResult {
        Ok(())
    }
    fn released(&self, _gesture: &Gesture, _event: &GesturePress) -> ClassResult {
        Ok(())
    }
    fn stopped(&self, _gesture: &Gesture, _event: &()) -> ClassResult {
        Ok(())
    }
    fn long_pressed(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn cancelled(&self, _gesture: &Gesture, _event: &()) -> ClassResult {
        Ok(())
    }
    fn stylus_down(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn stylus_motion(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn stylus_up(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
    fn stylus_proximity(&self, _gesture: &Gesture, _event: &GdkEventPoint) -> ClassResult {
        Ok(())
    }
}

struct DefaultGestureClass;

impl GestureClass for DefaultGestureClass {}

struct GesturePoint {
    sequence: Sequence,
    event: GdkEvent,
    position: GdkEventPoint,
    state: EventSequenceState,
    ending: bool,
    touchpad_fingers: Option<usize>,
}

impl GesturePoint {
    fn live(&self) -> bool {
        !self.ending && self.state != EventSequenceState::Denied
    }

    fn present(&self) -> bool {
        self.state != EventSequenceState::Denied
            && !matches!(
                self.event.get_event_type(),
                GdkEventType::TouchEnd | GdkEventType::ButtonRelease
            )
    }
}

struct GestureState {
    points: Vec<GesturePoint>,
    last_sequence: Sequence,
    device: Option<GdkDevice>,
    window: Option<GdkDeviceWindow>,
    filter_window: Option<GdkDeviceWindow>,
    recognized: bool,
    origin: GdkEventPoint,
    manual_coordinates: bool,
    touchpad_delta: GdkEventPoint,
    button: u32,
    current_button: u32,
    current_sequence: Sequence,
    touch_only: bool,
    exclusive: bool,
    orientation: BoxOrientation,
    panning: bool,
    start: GdkEventPoint,
    last: GdkEventPoint,
    initial_distance: f64,
    initial_angle: f64,
    touchpad_scale: f64,
    touchpad_angle: f64,
    history: VecDeque<(u32, GdkEventPoint)>,
    deadline: Option<u32>,
    delay_factor: f64,
    long_press_triggered: bool,
    long_press_cancelled: bool,
    multi_deadline: Option<u32>,
    multi_device: Option<crate::gdk_device::WeakGdkDevice>,
    multi_button: u32,
    press_release_count: u32,
    press_count: u32,
    last_press_position: GdkEventPoint,
    press_area: Option<GdkRectangle>,
}

impl GestureState {
    fn new(orientation: BoxOrientation) -> Self {
        Self {
            points: Vec::new(),
            last_sequence: None,
            device: None,
            window: None,
            filter_window: None,
            recognized: false,
            origin: GdkEventPoint::default(),
            manual_coordinates: false,
            touchpad_delta: GdkEventPoint::default(),
            button: 1,
            current_button: 0,
            current_sequence: None,
            touch_only: false,
            exclusive: false,
            orientation,
            panning: false,
            start: GdkEventPoint::default(),
            last: GdkEventPoint::default(),
            initial_distance: 0.0,
            initial_angle: 0.0,
            touchpad_scale: 1.0,
            touchpad_angle: 0.0,
            history: VecDeque::new(),
            deadline: None,
            delay_factor: DEFAULT_LONG_PRESS_DELAY_FACTOR,
            long_press_triggered: false,
            long_press_cancelled: false,
            multi_deadline: None,
            multi_device: None,
            multi_button: 0,
            press_release_count: 0,
            press_count: 0,
            last_press_position: GdkEventPoint::default(),
            press_area: None,
        }
    }

    fn point(&self, sequence: Sequence) -> Option<&GesturePoint> {
        self.points.iter().find(|point| point.sequence == sequence)
    }
}

struct GestureGroup {
    members: RefCell<Vec<Weak<GestureInner>>>,
}

struct GestureSignal<T> {
    ordinary: Signal<T>,
    after: Signal<T>,
}

impl<T> Default for GestureSignal<T> {
    fn default() -> Self {
        Self {
            ordinary: Signal::new(),
            after: Signal::new(),
        }
    }
}

#[derive(Default)]
struct GestureTiming {
    service: RefCell<Option<WeakRuntimeTimingService>>,
    owned: RefCell<Option<RuntimeTimingService>>,
    timer: RefCell<Option<RuntimeTimer>>,
}

impl GestureTiming {
    fn cancel(&self) {
        let timer = self.timer.take();
        drop(timer);
    }
}

struct GestureInner {
    kind: GestureKind,
    n_points: usize,
    controller: RefCell<Option<WeakEventController>>,
    group: RefCell<Rc<GestureGroup>>,
    state: RefCell<GestureState>,
    signals: GestureSignals,
    emissions: RefCell<Vec<(GestureSignalKind, Rc<Cell<bool>>)>>,
    class: Rc<dyn GestureClass>,
    timing: GestureTiming,
}

#[derive(Clone)]
pub struct Gesture {
    inner: Rc<GestureInner>,
    controller: EventController,
}

#[derive(Clone)]
pub struct WeakGesture {
    inner: Weak<GestureInner>,
    controller: WeakEventController,
}

impl WeakGesture {
    pub fn upgrade(&self) -> Option<Gesture> {
        Some(Gesture {
            inner: self.inner.upgrade()?,
            controller: self.controller.upgrade()?,
        })
    }
}

struct GestureHandler(Rc<GestureInner>);

impl GestureHandler {
    fn gesture(&self, controller: &EventController) -> Gesture {
        Gesture {
            inner: self.0.clone(),
            controller: controller.clone(),
        }
    }
}

impl EventControllerClass for GestureHandler {
    fn set_runtime_timing(
        &self,
        controller: &EventController,
        service: WeakRuntimeTimingService,
    ) -> Result<(), ControllerError> {
        self.gesture(controller).bind_runtime_timing(service);
        Ok(())
    }

    fn filter_event(&self, _controller: &EventController, event: &GdkEvent) -> bool {
        let wrong_count = |fingers: &i8| usize::try_from(*fingers).ok() != Some(self.0.n_points);
        match event.payload() {
            GdkEventPayload::TouchpadSwipe { fingers, .. } => {
                !matches!(
                    self.0.kind,
                    GestureKind::Drag | GestureKind::Pan | GestureKind::Swipe
                ) || wrong_count(fingers)
            }
            GdkEventPayload::TouchpadPinch { fingers, .. } => {
                !matches!(self.0.kind, GestureKind::Rotate | GestureKind::Zoom)
                    || wrong_count(fingers)
            }
            _ => false,
        }
    }

    fn handle_event(
        &self,
        controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        self.gesture(controller).process(event)
    }

    fn reset(&self, controller: &EventController) -> Result<(), ControllerError> {
        self.gesture(controller).reset_sequences()
    }

    // Pending timeouts end with the widget; the sequences stay as they were (GTK emits nothing).
    fn widget_destroyed(&self, _controller: &EventController) {
        self.0.timing.cancel();
        let mut state = self.0.state.borrow_mut();
        state.deadline = None;
        state.multi_deadline = None;
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        Some(self)
    }
}

impl Gesture {
    pub fn with_class(
        widget: &WidgetState,
        kind: GestureKind,
        n_points: usize,
        class: Rc<dyn GestureClass>,
    ) -> Result<Self, ControllerError> {
        Self::construct(widget, kind, n_points, class, BoxOrientation::Horizontal)
    }

    fn construct(
        widget: &WidgetState,
        kind: GestureKind,
        n_points: usize,
        class: Rc<dyn GestureClass>,
        orientation: BoxOrientation,
    ) -> Result<Self, ControllerError> {
        if n_points == 0 {
            return Err(ControllerError::InvalidEvent);
        }
        // These two subtype constructors override the inherited point count.
        let n_points = if matches!(kind, GestureKind::Rotate | GestureKind::Zoom) {
            TWO_POINTS
        } else {
            n_points
        };
        let group = Rc::new(GestureGroup {
            members: RefCell::new(Vec::new()),
        });
        let inner = Rc::new(GestureInner {
            kind,
            n_points,
            controller: RefCell::new(None),
            group: RefCell::new(group.clone()),
            state: RefCell::new(GestureState::new(orientation)),
            signals: GestureSignals::default(),
            emissions: RefCell::new(Vec::new()),
            class,
            timing: GestureTiming::default(),
        });
        group.members.borrow_mut().push(Rc::downgrade(&inner));
        let controller = EventController::with_class_mask(
            widget,
            Rc::new(GestureHandler(inner.clone())),
            gesture_event_mask(kind, false),
        )?;
        inner.controller.replace(Some(controller.downgrade()));
        Ok(Self { inner, controller })
    }

    pub fn new(widget: &WidgetState, n_points: usize) -> Result<Self, ControllerError> {
        Self::with_class(
            widget,
            GestureKind::Basic,
            n_points,
            Rc::new(DefaultGestureClass),
        )
    }

    fn for_kind(widget: &WidgetState, kind: GestureKind) -> Result<Self, ControllerError> {
        Self::with_class(widget, kind, 1, Rc::new(DefaultGestureClass))
    }

    pub fn controller(&self) -> EventController {
        self.controller.clone()
    }

    pub fn downgrade(&self) -> WeakGesture {
        WeakGesture {
            inner: Rc::downgrade(&self.inner),
            controller: self.controller.downgrade(),
        }
    }

    pub fn kind(&self) -> GestureKind {
        self.inner.kind
    }

    pub fn n_points(&self) -> usize {
        self.inner.n_points
    }

    fn widget(&self) -> Result<WidgetState, ControllerError> {
        self.controller.get_widget().ok_or(ControllerError::Expired)
    }

    fn notify(&self, name: &str) {
        self.inner.signals.property.emit(&name.to_owned());
    }

    pub fn get_property(&self, name: &str) -> Result<GestureProperty, ControllerError> {
        Ok(match name {
            "n-points" => GestureProperty::Points(self.n_points()),
            "window" => GestureProperty::Window(self.get_window()),
            "button" => GestureProperty::Button(self.get_button()),
            "exclusive" => GestureProperty::Bool(self.get_exclusive()),
            "touch-only" => GestureProperty::Bool(self.get_touch_only()),
            "orientation" => GestureProperty::Orientation(self.get_orientation()),
            "delay-factor" => GestureProperty::DelayFactor(self.delay_factor()),
            _ => return Err(ControllerError::WrongProperty),
        })
    }

    pub fn set_property(&self, name: &str, value: GestureProperty) -> Result<(), ControllerError> {
        match (name, value) {
            ("window", GestureProperty::Window(window)) => {
                return self.set_window_value(window.as_ref(), true);
            }
            ("button", GestureProperty::Button(button)) => self.set_button(button),
            ("exclusive", GestureProperty::Bool(value)) => self.set_exclusive(value),
            ("touch-only", GestureProperty::Bool(value)) => self.set_touch_only(value),
            ("orientation", GestureProperty::Orientation(value)) => self.set_orientation(value),
            // delay-factor has no explicit-notify flag in GTK: g_object_set notifies even an
            // equal value.
            ("delay-factor", GestureProperty::DelayFactor(value)) => {
                let unchanged = self.delay_factor() == value;
                self.set_delay_factor(value)?;
                if unchanged {
                    self.notify("delay-factor");
                }
                return Ok(());
            }
            _ => return Err(ControllerError::WrongProperty),
        }
        Ok(())
    }

    pub fn get_device(&self) -> Option<GdkDevice> {
        self.inner.state.borrow().device.clone()
    }

    pub fn get_window(&self) -> Option<GdkDeviceWindow> {
        self.inner.state.borrow().filter_window.clone()
    }

    pub fn set_window(&self, window: Option<&GdkDeviceWindow>) -> Result<(), ControllerError> {
        self.set_window_value(window, false)
    }

    fn set_window_value(
        &self,
        window: Option<&GdkDeviceWindow>,
        always_notify: bool,
    ) -> Result<(), ControllerError> {
        let widget = self.widget()?;
        if let Some(window) = window {
            if !window_registered_to(&widget, window)? {
                return Err(ControllerError::InvalidEvent);
            }
        }
        if self.get_window().as_ref() == window {
            if !always_notify {
                return Ok(());
            }
        } else {
            self.inner.state.borrow_mut().filter_window = window.cloned();
        }
        self.notify("window");
        Ok(())
    }

    pub fn set_coordinate_origin(&self, origin: GdkEventPoint) -> Result<(), ControllerError> {
        if !finite(origin) {
            return Err(ControllerError::InvalidEvent);
        }
        let mut state = self.inner.state.borrow_mut();
        state.origin = origin;
        state.manual_coordinates = true;
        Ok(())
    }

    pub fn get_last_updated_sequence(&self) -> Sequence {
        self.inner.state.borrow().last_sequence
    }

    pub fn get_last_event(&self, sequence: Sequence) -> Option<GdkEvent> {
        self.inner
            .state
            .borrow()
            .point(sequence)
            .map(|point| point.event.copy())
    }

    pub fn get_point(&self, sequence: Sequence) -> Option<GdkEventPoint> {
        self.inner
            .state
            .borrow()
            .point(sequence)
            .map(|point| point.position)
    }

    pub fn get_sequence_state(&self, sequence: Sequence) -> EventSequenceState {
        self.inner
            .state
            .borrow()
            .point(sequence)
            .map_or(EventSequenceState::None, |point| point.state)
    }

    pub fn get_sequences(&self) -> Vec<Sequence> {
        let state = self.inner.state.borrow();
        state
            .points
            .iter()
            .filter(|point| point.present())
            .map(|point| point.sequence)
            .collect()
    }

    pub fn handles_sequence(&self, sequence: Sequence) -> bool {
        self.inner
            .state
            .borrow()
            .point(sequence)
            .is_some_and(|point| point.state != EventSequenceState::Denied)
    }

    pub fn is_active(&self) -> bool {
        self.inner
            .state
            .borrow()
            .points
            .iter()
            .any(|point| point.live() && point.touchpad_fingers.unwrap_or(1) != 0)
    }

    pub fn is_recognized(&self) -> bool {
        self.inner.state.borrow().recognized
    }

    pub fn get_bounding_box(&self) -> Result<Option<GdkRectangle>, ControllerError> {
        let state = self.inner.state.borrow();
        let mut points = state
            .points
            .iter()
            .filter(|point| point.present())
            .filter_map(|point| point.event.get_coords());
        let Some(first) = points.next() else {
            return Ok(None);
        };
        let (mut left, mut top, mut right, mut bottom) = (first.x, first.y, first.x, first.y);
        for point in points {
            left = left.min(point.x);
            top = top.min(point.y);
            right = right.max(point.x);
            bottom = bottom.max(point.y);
        }
        // GTK truncates each signed integer field independently, including the
        // extents. Reject unrepresentable coordinates instead of C cast overflow.
        let values = [left, top, right - left, bottom - top];
        if values.iter().any(|value| {
            !value.is_finite() || *value < f64::from(i32::MIN) || *value > f64::from(i32::MAX)
        }) {
            return Err(ControllerError::InvalidEvent);
        }
        Ok(Some(GdkRectangle {
            x: left as i32,
            y: top as i32,
            width: (right - left) as i32,
            height: (bottom - top) as i32,
        }))
    }

    pub fn get_bounding_box_center(&self) -> Result<Option<GdkEventPoint>, ControllerError> {
        let sequence = self.get_last_updated_sequence();
        if self.get_last_event(sequence).is_some_and(|event| {
            matches!(
                event.payload(),
                GdkEventPayload::TouchpadSwipe { .. } | GdkEventPayload::TouchpadPinch { .. }
            )
        }) {
            return Ok(self.get_point(sequence));
        }
        Ok(self.get_bounding_box()?.map(|rect| GdkEventPoint {
            x: f64::from(rect.x) + f64::from(rect.width / 2),
            y: f64::from(rect.y) + f64::from(rect.height / 2),
        }))
    }

    pub fn get_group(&self) -> Vec<Gesture> {
        let group = self.inner.group.borrow().clone();
        let members = group.members.borrow();
        members
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|inner| {
                let controller = inner.controller.borrow().as_ref()?.upgrade()?;
                Some(Gesture { inner, controller })
            })
            .collect()
    }

    pub fn is_grouped_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner.group.borrow(), &other.inner.group.borrow())
    }

    /// Joins other's group right after other; both gestures must share a widget.
    pub fn group(&self, other: &Self) -> Result<(), ControllerError> {
        let widget = self.widget()?;
        if !other
            .controller
            .get_widget()
            .is_some_and(|other| widget.shares_state_with(&other))
        {
            return Err(ControllerError::InvalidEvent);
        }
        if self.is_grouped_with(other) {
            return Ok(());
        }
        self.ungroup();
        let group = other.inner.group.borrow().clone();
        {
            let mut members = group.members.borrow_mut();
            members.retain(|member| member.strong_count() != 0);
            let index = members
                .iter()
                .position(|member| std::ptr::eq(member.as_ptr(), Rc::as_ptr(&other.inner)))
                .map_or(members.len(), |index| index + 1);
            members.insert(index, Rc::downgrade(&self.inner));
        }
        self.inner.group.replace(group);
        Ok(())
    }

    pub fn ungroup(&self) {
        let old = self.inner.group.borrow().clone();
        let own = Rc::as_ptr(&self.inner);
        old.members
            .borrow_mut()
            .retain(|member| member.strong_count() != 0 && !std::ptr::eq(member.as_ptr(), own));
        self.inner.group.replace(Rc::new(GestureGroup {
            members: RefCell::new(vec![Rc::downgrade(&self.inner)]),
        }));
    }

    /// gtk_gesture_set_sequence_state: the widget's own sequence-state-changed handler, which
    /// _gtk_widget_add_controller connects first, runs before the user handlers.
    pub fn set_sequence_state(
        &self,
        sequence: Sequence,
        next: EventSequenceState,
    ) -> Result<bool, ControllerError> {
        self.change_state(sequence, next, true)
    }

    /// The gesture behind a widget's controller, when the controller is one.
    fn from_controller(controller: &EventController) -> Option<Self> {
        controller
            .class_any()?
            .downcast_ref::<GestureHandler>()
            .map(|handler| handler.gesture(controller))
    }

    fn widget_gestures(widget: &WidgetState) -> Vec<Self> {
        widget
            .event_controllers()
            .iter()
            .filter_map(Self::from_controller)
            .collect()
    }

    // event_controller_sequence_state_changed: group follows, a claim denies claimed rivals, then
    // from the last event's widget up, ones below cancel and ancestors deny claimed gestures.
    fn widget_state_changed(
        &self,
        sequence: Sequence,
        next: EventSequenceState,
    ) -> Result<(), ControllerError> {
        let Some(widget) = self.controller.get_widget() else {
            return Ok(());
        };
        for gesture in Self::widget_gestures(&widget) {
            if Rc::ptr_eq(&gesture.inner, &self.inner) {
                continue;
            }
            if self.is_grouped_with(&gesture) {
                gesture.change_state(sequence, next, false)?;
            } else if next == EventSequenceState::Claimed
                && gesture.get_sequence_state(sequence) == EventSequenceState::Claimed
            {
                gesture.change_state(sequence, EventSequenceState::Denied, false)?;
            }
        }
        if next != EventSequenceState::Claimed {
            return Ok(());
        }
        let last = Self::widget_gestures(&widget)
            .iter()
            .find_map(|gesture| gesture.get_last_event(sequence));
        let Some(window) = last.as_ref().and_then(GdkEvent::get_window) else {
            return Ok(());
        };
        let mut current = window_owner(&widget, &window).ok().flatten();
        let mut below = true;
        while let Some(member) = current {
            if member.shares_state_with(&widget) {
                below = false;
            } else if below {
                for gesture in Self::widget_gestures(&member) {
                    if gesture.handles_sequence(sequence) {
                        gesture.cancel_sequence(sequence)?;
                    }
                }
            } else {
                for gesture in Self::widget_gestures(&member) {
                    if gesture.get_sequence_state(sequence) == EventSequenceState::Claimed {
                        gesture.change_state(sequence, EventSequenceState::Denied, false)?;
                    }
                }
            }
            current = member.checked_container_parent().ok().flatten();
        }
        Ok(())
    }

    // Sets one gesture's state and emits sequence-state-changed; widget_handler false is GTK's
    // blocked widget handler for states set by another gesture's propagation.
    fn change_state(
        &self,
        sequence: Sequence,
        next: EventSequenceState,
        widget_handler: bool,
    ) -> Result<bool, ControllerError> {
        {
            let mut state = self.inner.state.borrow_mut();
            let Some(point) = state
                .points
                .iter_mut()
                .find(|point| point.sequence == sequence)
            else {
                return Ok(false);
            };
            let current = point.state;
            if current == next
                || current == EventSequenceState::Denied
                || next == EventSequenceState::None && current != EventSequenceState::None
            {
                return Ok(false);
            }
            point.state = next;
        }
        if widget_handler {
            self.widget_state_changed(sequence, next)?;
        }
        self.emit_sequence(&GestureSequenceChange {
            sequence,
            state: next,
        })?;
        if next == EventSequenceState::Denied {
            self.check_recognition(sequence)?;
        }
        Ok(true)
    }

    pub fn set_state(&self, state: EventSequenceState) -> Result<bool, ControllerError> {
        let sequences = self.sequences();
        let mut changed = false;
        for sequence in sequences {
            changed |= self.set_sequence_state(sequence, state)?;
        }
        Ok(changed)
    }

    fn sequences(&self) -> Vec<Sequence> {
        self.inner
            .state
            .borrow()
            .points
            .iter()
            .map(|point| point.sequence)
            .collect()
    }

    fn reset_sequences(&self) -> Result<(), ControllerError> {
        if self.kind() == GestureKind::MultiPress {
            self.multi_press_stop()?;
        }
        for sequence in self.sequences() {
            self.cancel_sequence(sequence)?;
        }
        Ok(())
    }

    fn matching_points(&self) -> bool {
        let state = self.inner.state.borrow();
        let fingers = |point: &GesturePoint| point.touchpad_fingers.unwrap_or(1);
        let physical = state.points.iter().map(fingers).sum::<usize>();
        let active = state
            .points
            .iter()
            .filter(|point| point.live())
            .map(fingers)
            .sum::<usize>();
        physical == self.n_points() && active == self.n_points()
    }

    fn check_recognition(&self, sequence: Sequence) -> Result<(), ControllerError> {
        let matching = self.matching_points();
        let recognized = self.is_recognized();
        if recognized && !matching {
            self.set_recognized(false, sequence)?;
        } else if !recognized && matching && self.inner.class.check(self) {
            self.set_recognized(true, sequence)?;
        }
        Ok(())
    }

    fn set_recognized(&self, recognized: bool, sequence: Sequence) -> Result<(), ControllerError> {
        self.inner.state.borrow_mut().recognized = recognized;
        if recognized {
            self.emit_begin(&sequence)
        } else {
            self.emit_end(&sequence)
        }
    }

    // Drag and pan report the sequence that started the drag.
    fn drag_sequence(&self, sequence: Sequence) -> Sequence {
        if matches!(self.kind(), GestureKind::Drag | GestureKind::Pan) {
            self.get_current_sequence()
        } else {
            sequence
        }
    }

    pub fn begin_default(&self, sequence: Sequence) -> Result<(), ControllerError> {
        if !self.is_recognized() {
            return Ok(());
        }
        self.begin_kind(self.drag_sequence(sequence))
    }

    pub fn update_default(&self, sequence: Sequence) -> Result<(), ControllerError> {
        if self.is_recognized() && self.handles_sequence(sequence) {
            self.update_kind(sequence)
        } else if matches!(self.kind(), GestureKind::Drag | GestureKind::Pan)
            && self.get_point(sequence).is_none()
        {
            // GTK's drag update handler always emits; with its point reset away by an earlier
            // update handler it reports the last offset unchanged.
            let offset = {
                let state = self.inner.state.borrow();
                GdkEventPoint {
                    x: state.last.x - state.start.x,
                    y: state.last.y - state.start.y,
                }
            };
            self.emit_drag_update(&offset)
        } else {
            Ok(())
        }
    }

    pub fn end_default(&self, sequence: Sequence) -> Result<(), ControllerError> {
        self.end_kind(self.drag_sequence(sequence))
    }

    pub fn cancel_default(&self, sequence: Sequence) -> Result<(), ControllerError> {
        match self.kind() {
            GestureKind::LongPress => self.long_press_end()?,
            GestureKind::MultiPress => self.multi_press_stop()?,
            _ => {}
        }
        let mut state = self.inner.state.borrow_mut();
        if state.current_sequence == sequence {
            state.current_button = 0;
        }
        Ok(())
    }

    fn single_filter(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        if matches!(event.payload(), GdkEventPayload::TouchpadSwipe { .. })
            || matches!(
                self.kind(),
                GestureKind::Basic | GestureKind::Rotate | GestureKind::Zoom
            )
        {
            return Ok(true);
        }
        let Some(device) = event.get_source_device() else {
            return Ok(false);
        };
        let state = self.inner.state.borrow();
        let not_touch = state.touch_only && device.get_source() != GdkInputSource::Touchscreen;
        let mut button = match event.payload() {
            GdkEventPayload::Touch {
                emulating_pointer, ..
            } => {
                if state.exclusive && !emulating_pointer {
                    return Ok(false);
                }
                1
            }
            GdkEventPayload::Button { .. } | GdkEventPayload::Motion { .. } if not_touch => {
                return Ok(false);
            }
            GdkEventPayload::Button { button, .. } => *button,
            GdkEventPayload::Motion { pointer, .. } => {
                let pressed = |button: u32| pointer.state & (GDK_BUTTON1_MASK << (button - 1)) != 0;
                if state.current_button > 0
                    && state.current_button <= POINTER_BUTTON_LIMIT
                    && pressed(state.current_button)
                {
                    state.current_button
                } else if state.current_button == 0 {
                    (1..=POINTER_DEFAULT_SEARCH_BUTTONS)
                        .find(|button| pressed(*button))
                        .unwrap_or(0)
                } else {
                    0
                }
            }
            GdkEventPayload::GrabBroken { .. } => return Ok(true),
            _ => return Ok(false),
        };
        if event.get_event_type() == GdkEventType::TouchCancel {
            button = 1;
        }
        let accepted = button != 0
            && (state.button == 0 || state.button == button)
            && (state.current_button == 0 || state.current_button == button);
        drop(state);
        if !accepted {
            if self.is_active() {
                self.reset_sequences()?;
            }
            return Ok(false);
        }
        if matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress
                | GdkEventType::TouchBegin
                | GdkEventType::MotionNotify
                | GdkEventType::TouchUpdate
        ) {
            let mut state = self.inner.state.borrow_mut();
            if !state.points.iter().any(GesturePoint::live) {
                state.current_sequence = event.get_event_sequence();
            }
            state.current_button = button;
        }
        Ok(true)
    }

    fn process(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        if self.kind() == GestureKind::Stylus {
            self.process_stylus(event)
        } else {
            self.process_sequence(event)
        }
    }

    fn process_sequence(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        let Some(device) = event.get_device() else {
            return Ok(false);
        };
        if !self.single_filter(event)? {
            return Ok(false);
        }
        let sequence = event.get_event_sequence();
        match event.get_event_type() {
            GdkEventType::GrabBroken => {
                self.reset_sequences()?;
                return Ok(false);
            }
            GdkEventType::TouchCancel => {
                self.cancel_sequence(sequence)?;
                return Ok(false);
            }
            _ => {}
        }
        let phase = match event.get_event_type() {
            GdkEventType::ButtonPress | GdkEventType::TouchBegin => GdkTouchpadPhase::Begin,
            GdkEventType::ButtonRelease | GdkEventType::TouchEnd => GdkTouchpadPhase::End,
            GdkEventType::MotionNotify | GdkEventType::TouchUpdate => GdkTouchpadPhase::Update,
            GdkEventType::TouchpadPinch | GdkEventType::TouchpadSwipe => match event.payload() {
                GdkEventPayload::TouchpadPinch { phase, .. }
                | GdkEventPayload::TouchpadSwipe { phase, .. } => *phase,
                _ => return Ok(false),
            },
            _ => return Ok(false),
        };
        if phase == GdkTouchpadPhase::Cancel {
            self.cancel_sequence(sequence)?;
            return Ok(false);
        }
        let raw = event.get_coords().ok_or(ControllerError::InvalidEvent)?;
        if !finite(raw) {
            return Err(ControllerError::InvalidEvent);
        }
        const ANY_BUTTON_MASK: u32 = GDK_BUTTON1_MASK * 0b11111;
        if event.get_event_type() == GdkEventType::MotionNotify
            && event.get_state().unwrap_or(0) & ANY_BUTTON_MASK == 0
        {
            return Ok(false);
        }
        let widget = self.widget()?;
        let coordinates = widget.event_coordinates()?;
        let window = match (&coordinates, event.get_window()) {
            (Some(coordinates), Some(window)) => Some(coordinates.widget_window(&window, &widget)?),
            (_, window) => window,
        };
        let touchpad = matches!(
            event.payload(),
            GdkEventPayload::TouchpadPinch { .. } | GdkEventPayload::TouchpadSwipe { .. }
        );
        let mut state = self.inner.state.borrow_mut();
        let mut position = if let Some(coordinates) = coordinates {
            coordinates.point(event, &widget)?
        } else if state.manual_coordinates {
            GdkEventPoint {
                x: raw.x - state.origin.x,
                y: raw.y - state.origin.y,
            }
        } else {
            return Err(ControllerError::MissingCoordinates);
        };
        let touchpad_delta = match event.payload() {
            GdkEventPayload::TouchpadPinch { delta, .. }
            | GdkEventPayload::TouchpadSwipe { delta, .. } => match phase {
                GdkTouchpadPhase::Begin => GdkEventPoint::default(),
                GdkTouchpadPhase::Update => GdkEventPoint {
                    x: state.touchpad_delta.x + delta.x,
                    y: state.touchpad_delta.y + delta.y,
                },
                _ => state.touchpad_delta,
            },
            _ => GdkEventPoint::default(),
        };
        position.x += touchpad_delta.x;
        position.y += touchpad_delta.y;
        if !finite(position) {
            return Err(ControllerError::InvalidEvent);
        }
        if state
            .device
            .as_ref()
            .is_some_and(|current| *current != device)
            || state
                .filter_window
                .as_ref()
                .is_some_and(|filter| window.as_ref() != Some(filter))
        {
            return Ok(false);
        }
        if phase == GdkTouchpadPhase::Begin
            && (state
                .window
                .as_ref()
                .is_some_and(|current| window.as_ref() != Some(current))
                || touchpad && !state.points.is_empty()
                || !touchpad
                    && state
                        .points
                        .iter()
                        .any(|point| point.touchpad_fingers.is_some()))
        {
            return Ok(false);
        }
        if state.points.is_empty() {
            state.device = Some(device);
            state.window = window;
        }
        state.touchpad_delta = touchpad_delta;
        let existing = state
            .points
            .iter()
            .position(|point| point.sequence == sequence);
        match (phase, existing) {
            (GdkTouchpadPhase::Begin, Some(_)) => return Ok(false),
            (GdkTouchpadPhase::Begin, None) => {
                let fingers = match event.payload() {
                    GdkEventPayload::TouchpadPinch { fingers, .. }
                    | GdkEventPayload::TouchpadSwipe { fingers, .. } => {
                        Some(usize::try_from(*fingers).map_err(|_| ControllerError::InvalidEvent)?)
                    }
                    _ => None,
                };
                state.points.push(GesturePoint {
                    sequence,
                    event: event.copy(),
                    position,
                    state: EventSequenceState::None,
                    ending: false,
                    touchpad_fingers: fingers,
                });
            }
            (_, Some(index)) => {
                let point = &mut state.points[index];
                point.position = position;
                point.event = event.copy();
                point.ending = phase == GdkTouchpadPhase::End;
            }
            (_, None) => return Ok(false),
        }
        if state
            .point(sequence)
            .is_some_and(|point| point.state != EventSequenceState::Denied)
        {
            state.last_sequence = sequence;
        }
        if let GdkEventPayload::TouchpadPinch {
            angle_delta, scale, ..
        } = event.payload()
        {
            match phase {
                GdkTouchpadPhase::Begin | GdkTouchpadPhase::End => state.touchpad_angle = 0.0,
                GdkTouchpadPhase::Update => state.touchpad_angle += angle_delta,
                GdkTouchpadPhase::Cancel => {}
            }
            state.touchpad_scale = *scale;
        }
        drop(state);
        let result = self.check_recognition(sequence).and_then(|()| {
            if phase == GdkTouchpadPhase::Update && self.is_recognized() {
                self.emit_update(&sequence)?;
            }
            Ok(self.get_sequence_state(sequence) == EventSequenceState::Claimed)
        });
        // The terminal point stays queryable through end callbacks, then always retires; GTK
        // reads the claim after the removal, so an ending event is never reported handled.
        if phase == GdkTouchpadPhase::End {
            self.remove_point(sequence);
            return result.map(|_| false);
        }
        result
    }

    fn remove_point(&self, sequence: Sequence) {
        let mut state = self.inner.state.borrow_mut();
        let Some(index) = state
            .points
            .iter()
            .position(|point| point.sequence == sequence)
        else {
            return;
        };
        let retired = state.points.remove(index);
        if state.current_sequence == sequence {
            state.current_button = 0;
        }
        if state.points.is_empty() {
            state.device = None;
            state.window = None;
        }
        drop(state);
        drop(retired);
    }

    fn cancel_sequence(&self, sequence: Sequence) -> Result<(), ControllerError> {
        if self.inner.state.borrow().point(sequence).is_none() {
            return Ok(());
        }
        let emitted = self.emit_cancel(&sequence);
        self.remove_point(sequence);
        let recognized = self.check_recognition(sequence);
        emitted.and(recognized)
    }

    fn begin_kind(&self, sequence: Sequence) -> Result<(), ControllerError> {
        match self.kind() {
            GestureKind::LongPress => return self.long_press_begin(),
            GestureKind::MultiPress => return self.multi_press_begin(sequence),
            _ => {}
        }
        let point = self.get_point(sequence).unwrap_or_default();
        let pair = self.pair_measure();
        {
            let mut state = self.inner.state.borrow_mut();
            state.start = point;
            state.panning = false;
            state.last = point;
            if self.kind() != GestureKind::Swipe {
                state.history.clear();
            }
            state.initial_distance = pair.map_or(0.0, |pair| pair.0);
            state.initial_angle = pair.map_or(0.0, |pair| pair.1);
        }
        if matches!(self.kind(), GestureKind::Drag | GestureKind::Pan) {
            self.emit_drag_begin(&point)
        } else {
            Ok(())
        }
    }

    // Moves the last point to the sequence's position and returns the offset from start.
    fn track(&self, point: GdkEventPoint) -> GdkEventPoint {
        let mut state = self.inner.state.borrow_mut();
        state.last = point;
        GdkEventPoint {
            x: point.x - state.start.x,
            y: point.y - state.start.y,
        }
    }

    fn update_kind(&self, sequence: Sequence) -> Result<(), ControllerError> {
        let point = self.get_point(sequence).unwrap_or_default();
        let offset = self.track(point);
        match self.kind() {
            GestureKind::Swipe => self.append_swipe_event(sequence),
            GestureKind::Drag | GestureKind::Pan => self.emit_drag_update(&offset),
            GestureKind::Rotate => {
                let angle = self.pair_measure().map_or(0.0, |pair| pair.1);
                let mut delta = self.get_angle_delta();
                if delta < 0.0 {
                    delta += std::f64::consts::TAU;
                }
                self.emit_angle_changed(&GestureAngle { angle, delta })
            }
            GestureKind::Zoom => {
                let current = self.pair_measure().map_or(0.0, |pair| pair.0);
                if current == 0.0 || self.inner.state.borrow().initial_distance == 0.0 {
                    return Ok(());
                }
                self.emit_scale_changed(&self.get_scale_delta())
            }
            GestureKind::LongPress => self.long_press_update(self.get_current_sequence()),
            GestureKind::MultiPress if !self.multi_press_within(point)? => self.multi_press_stop(),
            _ => Ok(()),
        }
    }

    pub fn drag_update_default(&self, offset: &GdkEventPoint) -> Result<(), ControllerError> {
        if self.kind() != GestureKind::Pan {
            return Ok(());
        }
        if !finite(*offset) {
            return Err(ControllerError::InvalidEvent);
        }
        let (orientation, panning) = {
            let state = self.inner.state.borrow();
            (state.orientation, state.panning)
        };
        if !panning {
            let guessed = if offset.x.abs() > offset.y.abs() * PAN_AXIS_FACTOR {
                BoxOrientation::Horizontal
            } else if offset.y.abs() > offset.x.abs() * PAN_AXIS_FACTOR {
                BoxOrientation::Vertical
            } else {
                return Ok(());
            };
            if guessed != orientation {
                self.set_state(EventSequenceState::Denied)?;
                return Ok(());
            }
            self.inner.state.borrow_mut().panning = true;
        }
        let amount = if orientation == BoxOrientation::Horizontal {
            offset.x
        } else {
            offset.y
        };
        let direction = match (orientation, amount > 0.0) {
            (BoxOrientation::Horizontal, true) => GesturePanDirection::Right,
            (BoxOrientation::Horizontal, false) => GesturePanDirection::Left,
            (BoxOrientation::Vertical, true) => GesturePanDirection::Down,
            (BoxOrientation::Vertical, false) => GesturePanDirection::Up,
        };
        self.emit_pan(&GesturePanEvent {
            direction,
            offset: amount.abs(),
        })
    }

    pub fn drag_end_default(&self, _offset: &GdkEventPoint) -> Result<(), ControllerError> {
        if self.kind() == GestureKind::Pan {
            self.inner.state.borrow_mut().panning = false;
        }
        Ok(())
    }

    fn end_kind(&self, sequence: Sequence) -> Result<(), ControllerError> {
        let last = self.inner.state.borrow().last;
        let offset = self.track(self.get_point(sequence).unwrap_or(last));
        match self.kind() {
            GestureKind::Drag | GestureKind::Pan => self.emit_drag_end(&offset),
            GestureKind::Swipe => {
                if self.get_sequence_state(self.get_current_sequence())
                    == EventSequenceState::Denied
                    || self.is_active()
                {
                    return Ok(());
                }
                self.append_swipe_event(sequence)?;
                let emitted = self.emit_swipe(&self.velocity());
                self.inner.state.borrow_mut().history.clear();
                emitted
            }
            GestureKind::MultiPress => self.multi_press_end(),
            GestureKind::LongPress => self.long_press_end(),
            _ => Ok(()),
        }
    }

    fn pair_measure(&self) -> Option<(f64, f64)> {
        let state = self.inner.state.borrow();
        if state
            .points
            .iter()
            .any(|point| point.touchpad_fingers.is_some())
        {
            return Some((state.touchpad_scale, state.touchpad_angle));
        }
        let mut points = state
            .points
            .iter()
            .filter(|point| point.live())
            .map(|point| point.position);
        let first = points.next()?;
        let second = points.next()?;
        let x = first.x - second.x;
        let y = first.y - second.y;
        let angle = (std::f64::consts::TAU - x.atan2(y)) % std::f64::consts::TAU;
        Some((x.hypot(y), angle))
    }

    pub fn get_angle_delta(&self) -> f64 {
        if !self.is_recognized() {
            return 0.0;
        }
        self.pair_measure()
            .map_or(0.0, |pair| pair.1 - self.inner.state.borrow().initial_angle)
    }

    pub fn get_scale_delta(&self) -> f64 {
        if !self.is_recognized() {
            return 1.0;
        }
        self.pair_measure().map_or(1.0, |pair| {
            pair.0 / self.inner.state.borrow().initial_distance
        })
    }

    fn append_swipe_event(&self, sequence: Sequence) -> Result<(), ControllerError> {
        let time = self
            .get_last_event(sequence)
            .map_or(0, |event| event.get_time());
        let point = self
            .get_point(sequence)
            .ok_or(ControllerError::InvalidEvent)?;
        let integer_coordinate = |value: f64| {
            let value = value.trunc();
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                Err(ControllerError::InvalidEvent)
            } else {
                Ok(value)
            }
        };
        let point = GdkEventPoint {
            x: integer_coordinate(point.x)?,
            y: integer_coordinate(point.y)?,
        };
        let mut state = self.inner.state.borrow_mut();
        clear_swipe_backlog(&mut state.history, time);
        state.history.push_back((time, point));
        Ok(())
    }

    fn velocity(&self) -> GdkEventPoint {
        let time = self
            .get_last_event(self.get_current_sequence())
            .map_or(0, |event| event.get_time());
        let mut state = self.inner.state.borrow_mut();
        clear_swipe_backlog(&mut state.history, time);
        let Some((first, last)) = state.history.front().zip(state.history.back()) else {
            return GdkEventPoint::default();
        };
        let elapsed = last.0.wrapping_sub(first.0);
        if elapsed == 0 {
            return GdkEventPoint::default();
        }
        GdkEventPoint {
            x: (last.1.x - first.1.x) * MILLISECONDS_PER_SECOND / f64::from(elapsed),
            y: (last.1.y - first.1.y) * MILLISECONDS_PER_SECOND / f64::from(elapsed),
        }
    }

    pub fn get_velocity(&self) -> Option<GdkEventPoint> {
        (self.kind() == GestureKind::Swipe && self.is_recognized()).then(|| self.velocity())
    }

    pub fn get_start_point(&self) -> Option<GdkEventPoint> {
        self.handles_sequence(self.get_current_sequence())
            .then(|| self.inner.state.borrow().start)
    }

    pub fn get_offset(&self) -> Option<GdkEventPoint> {
        self.handles_sequence(self.get_current_sequence()).then(|| {
            let state = self.inner.state.borrow();
            GdkEventPoint {
                x: state.last.x - state.start.x,
                y: state.last.y - state.start.y,
            }
        })
    }

    pub fn get_button(&self) -> u32 {
        self.inner.state.borrow().button
    }

    pub fn get_current_button(&self) -> u32 {
        self.inner.state.borrow().current_button
    }

    pub fn get_current_sequence(&self) -> Sequence {
        self.inner.state.borrow().current_sequence
    }

    pub fn get_exclusive(&self) -> bool {
        self.inner.state.borrow().exclusive
    }

    pub fn get_touch_only(&self) -> bool {
        self.inner.state.borrow().touch_only
    }

    // Stores a property value and notifies when it changed.
    fn set_field<V: PartialEq>(
        &self,
        name: &str,
        value: V,
        field: fn(&mut GestureState) -> &mut V,
    ) {
        let changed = {
            let mut state = self.inner.state.borrow_mut();
            let slot = field(&mut state);
            let changed = *slot != value;
            *slot = value;
            changed
        };
        if changed {
            self.notify(name);
        }
    }

    pub fn set_button(&self, button: u32) {
        self.set_field("button", button, |state| &mut state.button);
    }

    pub fn set_exclusive(&self, exclusive: bool) {
        self.set_field("exclusive", exclusive, |state| &mut state.exclusive);
    }

    pub fn set_touch_only(&self, touch_only: bool) {
        if self.get_touch_only() != touch_only {
            self.controller
                .set_event_mask(gesture_event_mask(self.kind(), touch_only));
        }
        self.set_field("touch-only", touch_only, |state| &mut state.touch_only);
    }

    pub fn get_orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().orientation
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) {
        self.set_field("orientation", orientation, |state| &mut state.orientation);
    }

    pub fn get_area(&self) -> Option<GdkRectangle> {
        self.inner.state.borrow().press_area
    }

    pub fn set_area(&self, area: Option<GdkRectangle>) {
        self.inner.state.borrow_mut().press_area = area;
    }

    pub fn delay_factor(&self) -> f64 {
        self.inner.state.borrow().delay_factor
    }

    pub fn set_delay_factor(&self, factor: f64) -> Result<(), ControllerError> {
        if !(MIN_LONG_PRESS_DELAY_FACTOR..=MAX_LONG_PRESS_DELAY_FACTOR).contains(&factor) {
            return Err(ControllerError::InvalidEvent);
        }
        self.set_field("delay-factor", factor, |state| &mut state.delay_factor);
        Ok(())
    }

    // Explicit model-clock advancement remains available without a MainLoop.
    // A bound Runtime uses real cancellable MainLoop sources instead.
    pub fn advance_time(&self, time: u32) -> Result<(), ControllerError> {
        let due = {
            let state = self.inner.state.borrow();
            let deadline = if self.kind() == GestureKind::MultiPress {
                state.multi_deadline
            } else {
                state.deadline
            };
            deadline.is_some_and(|deadline| time.wrapping_sub(deadline) < SERVER_TIME_HALF_RANGE)
        };
        if due {
            self.timing_fired()?;
        }
        Ok(())
    }

    fn process_stylus(&self, event: &GdkEvent) -> Result<bool, ControllerError> {
        self.process_sequence(event)?;
        if event.get_device_tool().is_none() {
            return Ok(false);
        }
        let raw = event.get_coords().ok_or(ControllerError::InvalidEvent)?;
        let widget = self.widget()?;
        let point = if let Some(coordinates) = widget.event_coordinates()? {
            coordinates.point(event, &widget)?
        } else {
            let state = self.inner.state.borrow();
            if !state.manual_coordinates {
                return Err(ControllerError::MissingCoordinates);
            }
            GdkEventPoint {
                x: raw.x - state.origin.x,
                y: raw.y - state.origin.y,
            }
        };
        if !finite(point) {
            return Err(ControllerError::InvalidEvent);
        }
        let emit: fn(&Self, &GdkEventPoint) -> Result<(), ControllerError> =
            match event.get_event_type() {
                GdkEventType::ButtonPress => Self::emit_stylus_down,
                GdkEventType::ButtonRelease => Self::emit_stylus_up,
                GdkEventType::MotionNotify
                    if event.get_state().unwrap_or(0) & GDK_BUTTON1_MASK != 0 =>
                {
                    Self::emit_stylus_motion
                }
                GdkEventType::MotionNotify => Self::emit_stylus_proximity,
                _ => return Ok(false),
            };
        emit(self, &point).map(|()| true)
    }

    // GTK's gesture_get_current_event: the last event of the current sequence's point, so
    // proximity (no pressed point) and up (point already removed) read nothing.
    fn current_event(&self) -> Option<GdkEvent> {
        self.get_last_event(self.get_current_sequence())
    }

    pub fn get_device_tool(&self) -> Option<GdkDeviceTool> {
        self.current_event()
            .as_ref()
            .and_then(GdkEvent::get_device_tool)
    }

    pub fn get_axis(&self, axis: GdkAxisUse) -> Result<Option<f64>, ControllerError> {
        let event = self.current_event();
        match event {
            Some(event) => event
                .get_axis(axis)
                .map_err(|_| ControllerError::InvalidEvent),
            None => Ok(None),
        }
    }

    /// Reads axes up to an explicit Ignore sentinel; None when any axis is absent.
    pub fn get_axes(&self, axes: &[GdkAxisUse]) -> Result<Option<Vec<f64>>, ControllerError> {
        let event = self.current_event();
        let Some(event) = event else {
            return Ok(None);
        };
        let mut values = Vec::new();
        for axis in axes.iter().take_while(|axis| **axis != GdkAxisUse::Ignore) {
            match event
                .get_axis(*axis)
                .map_err(|_| ControllerError::InvalidEvent)?
            {
                Some(value) => values.push(value),
                None => return Ok(None),
            }
        }
        Ok(Some(values))
    }

    pub fn connect_property_changed(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.inner.signals.property.connect(callback)
    }

    fn dispatch<T>(
        &self,
        kind: GestureSignalKind,
        signal: &GestureSignal<T>,
        value: &T,
        class: impl FnOnce() -> ClassResult,
    ) -> ClassResult {
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .emissions
            .borrow_mut()
            .push((kind, stopped.clone()));
        // A widget destroyed by a handler ends the emission; a gesture whose widget was already
        // gone (GTK keeps emitting for it: set_state, reset) runs every handler.
        let live = |gesture: &Self| {
            gesture
                .controller
                .get_widget()
                .is_some_and(|widget| !widget.is_destroyed())
        };
        let started_live = live(self);
        let interrupted = || stopped.get() || started_live && !live(self);
        let ordinary_ids = signal.ordinary.snapshot_ids();
        let after_ids = signal.after.snapshot_ids();
        let ordinary = || {
            signal
                .ordinary
                .emit_in(value, &ordinary_ids, |_, ()| false, &interrupted)
        };
        let run_first = matches!(
            kind,
            GestureSignalKind::AngleChanged | GestureSignalKind::ScaleChanged
        );
        if !run_first {
            ordinary();
        }
        let mut result = Ok(());
        if !interrupted() {
            result = class();
        }
        if result.is_ok() && run_first && !interrupted() {
            ordinary();
        }
        if result.is_ok() && !interrupted() {
            signal
                .after
                .emit_in(value, &after_ids, |_, ()| false, &interrupted);
        }
        let mut emissions = self.inner.emissions.borrow_mut();
        if let Some(index) = emissions
            .iter()
            .rposition(|(_, flag)| Rc::ptr_eq(flag, &stopped))
        {
            emissions.remove(index);
        }
        result
    }

    /// Stops the innermost running emission of kind, like g_signal_stop_emission.
    pub fn stop_signal(&self, kind: GestureSignalKind) -> bool {
        let emissions = self.inner.emissions.borrow();
        let Some((_, stopped)) = emissions.iter().rev().find(|(active, _)| *active == kind) else {
            return false;
        };
        stopped.set(true);
        true
    }

    pub fn set_main_loop(&self, main_loop: Option<MainLoop>) {
        let timing = &self.inner.timing;
        if let (Some(main_loop), Some(owned)) = (&main_loop, &*timing.owned.borrow()) {
            if owned.uses_main_loop(main_loop) {
                return;
            }
        }
        let next = main_loop.map(RuntimeTimingService::new);
        timing.cancel();
        timing
            .service
            .replace(next.as_ref().map(RuntimeTimingService::downgrade));
        let retired = timing.owned.replace(next);
        if let Some(retired) = &retired {
            retired.close();
        }
    }

    /// Uses a runtime's timing service instead of an owned MainLoop service.
    pub fn bind_runtime_timing(&self, service: WeakRuntimeTimingService) {
        let timing = &self.inner.timing;
        if timing
            .service
            .borrow()
            .as_ref()
            .is_some_and(|current| current.same_service(&service))
        {
            return;
        }
        timing.cancel();
        timing.service.replace(Some(service));
        let retired = timing.owned.take();
        if let Some(retired) = &retired {
            retired.close();
        }
    }

    fn schedule_timing(&self, milliseconds: u64) -> Result<(), ControllerError> {
        self.inner.timing.cancel();
        let service = self
            .inner
            .timing
            .service
            .borrow()
            .as_ref()
            .and_then(WeakRuntimeTimingService::upgrade);
        let Some(service) = service else {
            return Ok(());
        };
        let weak = self.downgrade();
        let timer = service
            .timeout(milliseconds, move || {
                if let Some(gesture) = weak.upgrade() {
                    let _ = gesture.timing_fired();
                }
            })
            .map_err(ControllerError::Timing)?;
        self.inner.timing.timer.replace(Some(timer));
        Ok(())
    }

    fn timing_fired(&self) -> Result<(), ControllerError> {
        self.inner.timing.cancel();
        match self.kind() {
            GestureKind::LongPress => {
                let Some(point) = self.get_point(self.get_last_updated_sequence()) else {
                    return Ok(());
                };
                {
                    let mut state = self.inner.state.borrow_mut();
                    if state.deadline.is_none() || !state.recognized {
                        return Ok(());
                    }
                    state.deadline = None;
                    state.long_press_triggered = true;
                }
                self.emit_long_pressed(&point)
            }
            GestureKind::MultiPress => {
                self.inner.state.borrow_mut().multi_deadline = None;
                self.multi_press_stop()
            }
            _ => Ok(()),
        }
    }

    pub fn check_default(&self) -> bool {
        let state = self.inner.state.borrow();
        let live = state.points.iter().filter(|point| point.live());
        match self.kind() {
            GestureKind::LongPress if state.long_press_cancelled => false,
            GestureKind::MultiPress => live.count() == 1 || state.multi_deadline.is_some(),
            _ => {
                live.map(|point| point.touchpad_fingers.unwrap_or(1))
                    .sum::<usize>()
                    == self.n_points()
            }
        }
    }

    pub fn sequence_state_changed_default(
        &self,
        event: &GestureSequenceChange,
    ) -> Result<(), ControllerError> {
        if self.kind() == GestureKind::LongPress && event.state == EventSequenceState::Denied {
            self.long_press_end()?;
        }
        Ok(())
    }

    fn long_press_begin(&self) -> Result<(), ControllerError> {
        let sequence = self.get_current_sequence();
        let Some(event) = self.get_last_event(sequence) else {
            return Ok(());
        };
        if !matches!(
            event.get_event_type(),
            GdkEventType::ButtonPress | GdkEventType::TouchBegin
        ) {
            return Ok(());
        }
        let widget = self.widget()?;
        let point = self
            .get_point(sequence)
            .ok_or(ControllerError::InvalidEvent)?;
        let factor = self.delay_factor();
        let delay = widget.setting_integer(
            "gtk-long-press-time",
            i64::from(DEFAULT_LONG_PRESS_MILLISECONDS),
        ) as f64
            * factor;
        let delay = delay.trunc();
        if !(0.0..=f64::from(i32::MAX)).contains(&delay) {
            return Err(ControllerError::InvalidEvent);
        }
        {
            let mut state = self.inner.state.borrow_mut();
            state.start = point;
            state.last = point;
            state.deadline = Some(event.get_time().wrapping_add(delay as u32));
        }
        self.schedule_timing(delay as u64)
    }

    fn long_press_update(&self, sequence: Sequence) -> Result<(), ControllerError> {
        let Some(point) = self.get_point(sequence) else {
            return Ok(());
        };
        let initial = self.inner.state.borrow().start;
        let coordinate = |value: f64| {
            let value = value.trunc();
            if (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
                Ok(value as i32)
            } else {
                Err(ControllerError::InvalidEvent)
            }
        };
        if !self.widget()?.drag_check_threshold(
            coordinate(initial.x)?,
            coordinate(initial.y)?,
            coordinate(point.x)?,
            coordinate(point.y)?,
        )? {
            return Ok(());
        }
        self.cancel_long_press()?;
        self.inner.state.borrow_mut().long_press_cancelled = true;
        self.check_recognition(self.get_last_updated_sequence())
    }

    // Emits cancelled when a long-press timeout was still pending.
    fn cancel_long_press(&self) -> Result<(), ControllerError> {
        let pending = self.inner.state.borrow_mut().deadline.take().is_some();
        self.inner.timing.cancel();
        if pending {
            self.emit_cancelled(&())?;
        }
        Ok(())
    }

    fn long_press_end(&self) -> Result<(), ControllerError> {
        self.cancel_long_press()?;
        let mut state = self.inner.state.borrow_mut();
        state.long_press_cancelled = false;
        state.long_press_triggered = false;
        Ok(())
    }

    fn multi_press_stop(&self) -> Result<(), ControllerError> {
        {
            let mut state = self.inner.state.borrow_mut();
            if state.press_count == 0 {
                return Ok(());
            }
            state.multi_device = None;
            state.multi_button = 0;
            state.press_count = 0;
        }
        self.emit_stopped(&())?;
        self.check_recognition(self.get_last_updated_sequence())
    }

    fn multi_press_within(&self, point: GdkEventPoint) -> Result<bool, ControllerError> {
        let distance = self
            .widget()?
            .setting_integer("gtk-double-click-distance", DEFAULT_GESTURE_DISTANCE as i64)
            as f64;
        let state = self.inner.state.borrow();
        Ok(state.press_count == 0
            || (state.last_press_position.x - point.x).abs() < distance
                && (state.last_press_position.y - point.y).abs() < distance
                && state.press_area.is_none_or(|area| inside(area, point)))
    }

    fn multi_press_begin(&self, sequence: Sequence) -> Result<(), ControllerError> {
        if !self.handles_sequence(sequence) {
            return Ok(());
        }
        let Some(event) = self.get_last_event(sequence) else {
            return Ok(());
        };
        let button = match (event.get_event_type(), event.payload()) {
            (GdkEventType::ButtonPress, GdkEventPayload::Button { button, .. }) => *button,
            (GdkEventType::TouchBegin, GdkEventPayload::Touch { .. }) => 1,
            _ => return Ok(()),
        };
        let device = event
            .get_source_device()
            .ok_or(ControllerError::InvalidEvent)?;
        let current = self.get_current_sequence();
        let changed = {
            let state = self.inner.state.borrow();
            state.press_count > 0 && state.multi_button != button
                || state
                    .multi_device
                    .as_ref()
                    .is_some_and(|old| !old.matches(&device))
        };
        if changed {
            self.multi_press_stop()?;
        }
        {
            let mut state = self.inner.state.borrow_mut();
            state.multi_device = Some(device.downgrade());
            state.multi_button = button;
        }
        let delay = u32::try_from(self.widget()?.setting_integer(
            "gtk-double-click-time",
            i64::from(DEFAULT_MULTI_PRESS_MILLISECONDS),
        ))
        .map_err(|_| ControllerError::InvalidEvent)?;
        self.inner.state.borrow_mut().multi_deadline = Some(event.get_time().wrapping_add(delay));
        self.schedule_timing(u64::from(delay))?;
        let point = self
            .get_point(current)
            .ok_or(ControllerError::InvalidEvent)?;
        if !self.multi_press_within(point)? {
            self.multi_press_stop()?;
        }
        let count = self.inner.state.borrow().press_count + 1;
        self.inner.state.borrow_mut().press_release_count = count;
        self.emit_pressed(&GesturePress {
            count,
            position: point,
        })?;
        let mut state = self.inner.state.borrow_mut();
        if state.press_count == 0 {
            state.last_press_position = point;
        }
        state.press_count += 1;
        Ok(())
    }

    fn multi_press_end(&self) -> Result<(), ControllerError> {
        let current = self.get_current_sequence();
        let count = self.inner.state.borrow().press_release_count;
        let emitted = match self.get_point(current) {
            Some(position) if self.get_sequence_state(current) != EventSequenceState::Denied => {
                self.emit_released(&GesturePress { count, position })
            }
            _ => Ok(()),
        };
        self.inner.state.borrow_mut().press_release_count = 0;
        emitted
    }
}

macro_rules! gesture_signals {
    ($($field:ident: $ty:ty, $kind:ident, $connect:ident, $after:ident, $emit:ident,
        |$gesture:ident, $class:ident, $value:ident| $call:expr;)*) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum GestureSignalKind {
            $($kind,)*
        }

        #[derive(Default)]
        struct GestureSignals {
            $($field: GestureSignal<$ty>,)*
            property: Signal<String>,
        }

        impl Gesture {
            $(
                pub fn $connect(&self, callback: impl Fn(&$ty) + 'static) -> HandlerId {
                    self.inner.signals.$field.ordinary.connect(callback)
                }

                pub fn $after(&self, callback: impl Fn(&$ty) + 'static) -> HandlerId {
                    self.inner.signals.$field.after.connect(callback)
                }

                fn $emit(&self, $value: &$ty) -> ClassResult {
                    let ($gesture, $class) = (self, self.inner.class.clone());
                    let signal = &self.inner.signals.$field;
                    self.dispatch(GestureSignalKind::$kind, signal, $value, || $call)
                }
            )*

            pub fn disconnect(&self, id: HandlerId) -> bool {
                let signals = &self.inner.signals;
                $(signals.$field.ordinary.disconnect(id) || signals.$field.after.disconnect(id) ||)*
                    signals.property.disconnect(id)
            }

            pub fn block_handler(&self, id: HandlerId, blocked: bool) -> bool {
                let signals = &self.inner.signals;
                $(signals.$field.ordinary.set_blocked(id, blocked)
                    || signals.$field.after.set_blocked(id, blocked) ||)*
                    signals.property.set_blocked(id, blocked)
            }
        }
    };
}

gesture_signals! {
    begin: Sequence, Begin, connect_begin, connect_begin_after, emit_begin,
        |g, c, v| c.begin(g, *v);
    update: Sequence, Update, connect_update, connect_update_after, emit_update,
        |g, c, v| c.update(g, *v);
    end: Sequence, End, connect_end, connect_end_after, emit_end, |g, c, v| c.end(g, *v);
    cancel: Sequence, Cancel, connect_cancel, connect_cancel_after, emit_cancel,
        |g, c, v| c.cancel(g, *v);
    sequence: GestureSequenceChange, SequenceStateChanged, connect_sequence_state_changed,
        connect_sequence_state_changed_after, emit_sequence,
        |g, c, v| c.sequence_state_changed(g, v);
    drag_begin: GdkEventPoint, DragBegin, connect_drag_begin, connect_drag_begin_after,
        emit_drag_begin, |g, c, v| c.drag_begin(g, v);
    drag_update: GdkEventPoint, DragUpdate, connect_drag_update, connect_drag_update_after,
        emit_drag_update, |g, c, v| c.drag_update(g, v);
    drag_end: GdkEventPoint, DragEnd, connect_drag_end, connect_drag_end_after, emit_drag_end,
        |g, c, v| c.drag_end(g, v);
    pan: GesturePanEvent, Pan, connect_pan, connect_pan_after, emit_pan, |g, c, v| c.pan(g, v);
    angle: GestureAngle, AngleChanged, connect_angle_changed, connect_angle_changed_after,
        emit_angle_changed, |g, c, v| c.angle(g, v);
    scale: f64, ScaleChanged, connect_scale_changed, connect_scale_changed_after,
        emit_scale_changed, |g, c, v| c.scale(g, v);
    swipe: GdkEventPoint, Swipe, connect_swipe, connect_swipe_after, emit_swipe,
        |g, c, v| c.swipe(g, v);
    pressed: GesturePress, Pressed, connect_pressed, connect_pressed_after, emit_pressed,
        |g, c, v| c.pressed(g, v);
    released: GesturePress, Released, connect_released, connect_released_after, emit_released,
        |g, c, v| c.released(g, v);
    stopped: (), Stopped, connect_stopped, connect_stopped_after, emit_stopped,
        |g, c, v| c.stopped(g, v);
    long_pressed: GdkEventPoint, LongPressed, connect_long_pressed, connect_long_pressed_after,
        emit_long_pressed, |g, c, v| c.long_pressed(g, v);
    cancelled: (), Cancelled, connect_cancelled, connect_cancelled_after, emit_cancelled,
        |g, c, v| c.cancelled(g, v);
    stylus_down: GdkEventPoint, StylusDown, connect_stylus_down, connect_stylus_down_after,
        emit_stylus_down, |g, c, v| c.stylus_down(g, v);
    stylus_motion: GdkEventPoint, StylusMotion, connect_stylus_motion,
        connect_stylus_motion_after, emit_stylus_motion, |g, c, v| c.stylus_motion(g, v);
    stylus_up: GdkEventPoint, StylusUp, connect_stylus_up, connect_stylus_up_after,
        emit_stylus_up, |g, c, v| c.stylus_up(g, v);
    stylus_proximity: GdkEventPoint, StylusProximity, connect_stylus_proximity,
        connect_stylus_proximity_after, emit_stylus_proximity, |g, c, v| c.stylus_proximity(g, v);
}

fn clear_swipe_backlog(history: &mut VecDeque<(u32, GdkEventPoint)>, time: u32) {
    let threshold = time.wrapping_sub(GESTURE_HISTORY_MILLISECONDS);
    if let Some(index) = history
        .iter()
        .position(|(observed, _)| *observed >= threshold)
    {
        history.drain(..index.saturating_sub(1));
    }
}

fn inside(area: GdkRectangle, point: GdkEventPoint) -> bool {
    point.x >= f64::from(area.x)
        && point.y >= f64::from(area.y)
        && point.x < f64::from(area.x) + f64::from(area.width)
        && point.y < f64::from(area.y) + f64::from(area.height)
}

fn finite(point: GdkEventPoint) -> bool {
    point.x.is_finite() && point.y.is_finite()
}

macro_rules! gesture_type {
    ($name:ident, $kind:ident) => {
        #[derive(Clone)]
        pub struct $name(Gesture);

        impl std::ops::Deref for $name {
            type Target = Gesture;

            fn deref(&self) -> &Self::Target {
                &self.0
            }
        }

        impl $name {
            pub fn new(widget: &WidgetState) -> Result<Self, ControllerError> {
                Gesture::for_kind(widget, GestureKind::$kind).map(Self)
            }

            pub fn gesture(&self) -> Gesture {
                self.0.clone()
            }

            pub fn controller(&self) -> EventController {
                self.0.controller()
            }
        }
    };
}

gesture_type!(GestureSingle, Single);
gesture_type!(GestureDrag, Drag);
gesture_type!(GesturePan, Pan);
gesture_type!(GestureRotate, Rotate);
gesture_type!(GestureZoom, Zoom);
gesture_type!(GestureSwipe, Swipe);
gesture_type!(GestureMultiPress, MultiPress);
gesture_type!(GestureLongPress, LongPress);
gesture_type!(GestureStylus, Stylus);

impl GesturePan {
    pub fn new_with_orientation(
        widget: &WidgetState,
        orientation: BoxOrientation,
    ) -> Result<Self, ControllerError> {
        Gesture::construct(
            widget,
            GestureKind::Pan,
            1,
            Rc::new(DefaultGestureClass),
            orientation,
        )
        .map(Self)
    }
}

// gtk_get_event_widget: the user data of a native window registered on the widget's display,
// else the owner of an admitted coordinate window.
fn window_owner(
    widget: &WidgetState,
    window: &GdkDeviceWindow,
) -> Result<Option<WidgetState>, ControllerError> {
    let native = widget
        .get_window()
        .filter(|native| native.get_display() == *window.display());
    let registered = native.and_then(|native| {
        let id = u32::try_from(window.native_id()).ok()?;
        native.native_display().lookup_native_window(id)
    });
    if let Some(registered) = registered {
        return Ok(registered
            .get_user_data()
            .and_then(|data| data.downcast::<crate::widget::WeakWidgetState>().ok())
            .and_then(|owner| owner.upgrade()));
    }
    let coordinates = widget
        .event_coordinates()?
        .ok_or(ControllerError::MissingCoordinates)?;
    Ok(coordinates.window_widget(window))
}

// GTK accepts a window whose user data, the widget that registered it, is the gesture widget.
fn window_registered_to(
    widget: &WidgetState,
    window: &GdkDeviceWindow,
) -> Result<bool, ControllerError> {
    Ok(window_owner(widget, window)?.is_some_and(|owner| owner.shares_state_with(widget)))
}
