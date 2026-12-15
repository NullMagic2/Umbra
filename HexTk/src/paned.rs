//! Module: hex_toolkit.paned
//! Purpose: Own concrete split-pane children and committed divider policy/history.
//! Created: 2026-10-05
//! Architecture: Paned claims two child slots; PanedLayout supplies divider geometry and history
//! before typed change signals. The separator CSS node carries wide-handle state. Realization
//! owns an input-only handle window and two child viewports; class measure/allocate run the
//! paned_measure context, painting draws the CSS boxes, and drag/pan gestures move the divider.
//! Keyboard signals port GTK's move-handle and focus-cycling bindings through PanedClass.
//! Provenance: GTK 3.24.52 gtkpaned.c, GTK team, LGPL-2.0-or-later; no C code or GTK bindings.

use crate::css::{CssComputedStyle, CssNode, CssSiblingPosition, CssState};
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::layout::RequestedSize;
use crate::paned_layout::{
    PANED_CHILD_SLOTS, PanedAllocation, PanedChildPolicy, PanedChildRequest, PanedLayout,
    PanedLayoutError, PanedMeasurement, PanedPositionHistory,
};
use crate::paned_measure::{
    PanedChildMeasureSpec, PanedMeasureContext, PanedMeasureError, PanedMeasureQuery,
    PanedMeasureTarget,
};
use crate::range::RangeAction;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WeakWidgetState, WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetEvent,
    WidgetFocusDirection, WidgetFocusRequest, WidgetNativeClassFuture, WidgetNativeError,
    WidgetParentError, WidgetState,
};
use crate::widget_layout::{
    UNSET_WIDGET_SIZE_REQUEST, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection,
    WidgetRequestMode,
};
use crate::widget_object::OwnedWidget;
use crate::x11::X11Request;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

const PANED_HANDLE_CSS_NAME: &str = "separator";
const PANED_WIDE_CSS_CLASS: &str = "wide";
pub const PANED_KEYBOARD_SINGLE_STEP: i64 = 1;
pub const PANED_KEYBOARD_PAGE_STEP: i64 = 75;
const PANED_FOCUS_ACTION_COUNT: usize = 5;
const PANED_SHIFT_MASK: u32 = 1;
const PANED_LOCK_MASK: u32 = 1 << 1;
const PANED_CONTROL_MASK: u32 = 1 << 2;
const NATIVE_WINDOW_COUNT: usize = PANED_CHILD_SLOTS + 1;
const NATIVE_HANDLE: usize = 0;
const NATIVE_FIRST: usize = 1;
const INITIAL_HANDLE_ORIGIN: i32 = -1;
const INITIAL_HANDLE_EXTENT: i32 = 5;
/// GTK's touch slop on each side of the handle for touchscreen drags.
const PANED_TOUCH_EXTRA_AREA: i32 = 50;
/// GTK HANDLE_EXTRA_SIZE: a narrow handle's input window grows this much on every side.
const PANED_HANDLE_EXTRA_SIZE: i64 = 6;
const PANED_HORIZONTAL_CURSOR: &str = "col-resize";
const PANED_VERTICAL_CURSOR: &str = "row-resize";
const NATIVE_HANDLE_EVENTS: GdkEventMask = GdkEventMask::BUTTON_PRESS
    .union(GdkEventMask::BUTTON_RELEASE)
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::POINTER_MOTION);

/// Fixed semantic pane slot; horizontal RTL mirrors placement, not slot identity.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedSlot {
    First,
    Second,
}

impl PanedSlot {
    fn index(self) -> usize {
        self as usize
    }
}

/// Nonreusable owner-specific admission identity; removing/replacing cannot revive it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedChildId {
    owner: OwnerId,
    sequence: u64,
}

/// One admitted child: its concrete body, shared base state and packing policy.
#[derive(Clone)]
pub struct PanedChildSnapshot {
    pub id: PanedChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
    pub policy: PanedChildPolicy,
}

/// Structural and divider state; readable even after destruction.
#[derive(Clone)]
pub struct PanedSnapshot {
    pub orientation: WidgetLayoutAxis,
    /// First and second child, including locally hidden children.
    pub children: [Option<PanedChildSnapshot>; PANED_CHILD_SLOTS],
    pub history: PanedPositionHistory,
    /// Last computed minimum divider position, initially zero.
    pub minimum_position: i32,
    /// Last computed maximum divider position, initially i32::MAX.
    pub maximum_position: i32,
    pub wide_handle: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedChangeKind {
    Attached(PanedSlot),
    /// An admission was detached without destroying it.
    Removed(PanedSlot),
    PackingChanged(PanedSlot),
    PositionChanged,
    OrientationChanged,
    WideHandleChanged,
    /// Computed divider history/range changed after layout.
    Allocated,
    Destroyed,
}

/// Committed transition with the state before and after it.
#[derive(Clone)]
pub struct PanedChange {
    pub kind: PanedChangeKind,
    pub before: PanedSnapshot,
    pub after: PanedSnapshot,
}

/// One caller-measured child, keyed to its current admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedMeasuredChild {
    pub id: PanedChildId,
    /// Caller-measured horizontal request including child base policy.
    pub width: RequestedSize,
    /// Caller-measured vertical request including child base policy.
    pub height: RequestedSize,
}

#[derive(Debug)]
pub enum PanedError {
    Widget(WidgetError),
    Parent(WidgetParentError),
    Native(WidgetNativeError),
    /// Pack would replace an already owned body; remove it explicitly first.
    OccupiedSlot,
    /// The admission is absent or a measurement names no current child.
    MissingChild,
    ForeignChild,
    MissingMeasurement,
    /// Input repeats an admission or exceeds the two-slot bound.
    DuplicateMeasurement,
    Layout(PanedLayoutError),
    WrongProperty,
    ReadOnlyProperty,
    Style,
    /// Class measurement or allocation through the measure context failed.
    Measure(Box<crate::paned_measure::PanedMeasureError>),
    /// A child or owner class operation failed.
    Class(WidgetClassError),
    Paint(String),
}

impl From<WidgetError> for PanedError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetParentError> for PanedError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

impl From<WidgetNativeError> for PanedError {
    fn from(error: WidgetNativeError) -> Self {
        Self::Native(error)
    }
}

impl From<WidgetClassError> for PanedError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<crate::paned_measure::PanedMeasureError> for PanedError {
    fn from(error: crate::paned_measure::PanedMeasureError) -> Self {
        Self::Measure(Box::new(error))
    }
}

impl From<PanedLayoutError> for PanedError {
    fn from(error: PanedLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl fmt::Display for PanedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "paned error: {self:?}")
    }
}

impl std::error::Error for PanedError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedProperty {
    MaximumPosition,
    MinimumPosition,
    Position,
    PositionSet,
    WideHandle,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedPropertyValue {
    Position(i32),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedPropertyNotification {
    pub property: PanedProperty,
    pub value: PanedPropertyValue,
}

#[derive(Clone)]
pub struct PanedMoveRequest {
    pub paned: Paned,
    pub action: RangeAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedFocusAction {
    AcceptPosition,
    CancelPosition,
    CycleChildFocus { reversed: bool },
    CycleHandleFocus { reversed: bool },
    ToggleHandleFocus,
}

impl PanedFocusAction {
    fn index(self) -> usize {
        match self {
            Self::AcceptPosition => 0,
            Self::CancelPosition => 1,
            Self::CycleChildFocus { .. } => 2,
            Self::CycleHandleFocus { .. } => 3,
            Self::ToggleHandleFocus => 4,
        }
    }
}

#[derive(Clone)]
pub struct PanedFocusRequest {
    pub paned: Paned,
    pub action: PanedFocusAction,
}

#[derive(Debug)]
pub enum PanedHandleStyleError {
    Paned(PanedError),
    Widget(crate::widget::WidgetStyleError),
    Context(crate::style_context::StyleContextError),
}

impl fmt::Display for PanedHandleStyleError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "paned handle style: {self:?}")
    }
}

impl std::error::Error for PanedHandleStyleError {}

/// GtkPanedClass action handlers; each runs at the class position of its action signal.
/// Defaults run the GTK class behavior; overrides may call the matching default method.
pub trait PanedClass {
    fn cycle_child_focus(&self, paned: &Paned, reversed: bool) -> Result<bool, PanedError> {
        paned.cycle_child_focus_default(reversed)
    }

    fn toggle_handle_focus(&self, paned: &Paned) -> Result<bool, PanedError> {
        paned.toggle_handle_focus_default()
    }

    fn move_handle(&self, paned: &Paned, action: RangeAction) -> Result<bool, PanedError> {
        paned.move_handle_default(action)
    }

    fn cycle_handle_focus(&self, paned: &Paned, reversed: bool) -> Result<bool, PanedError> {
        paned.cycle_handle_focus_default(reversed)
    }

    fn accept_position(&self, paned: &Paned) -> Result<bool, PanedError> {
        paned.accept_position_default()
    }

    fn cancel_position(&self, paned: &Paned) -> Result<bool, PanedError> {
        paned.cancel_position_default()
    }
}

struct DefaultPanedClass;

impl PanedClass for DefaultPanedClass {}

#[derive(Default)]
struct FocusState {
    focus_child: Option<PanedChildId>,
    original_position: Option<i32>,
    saved_focus: Option<WeakWidgetState>,
    first: Option<WeakPaned>,
    last_child: [Option<WeakWidgetState>; PANED_CHILD_SLOTS],
}

struct PanedWidgetClass(Weak<Inner>);

impl PanedWidgetClass {
    fn owner(&self) -> Result<Paned, WidgetNativeError> {
        let inner = self.0.upgrade().ok_or(WidgetNativeError::StaleOperation)?;
        Ok(Paned { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let unset = WidgetAxisSize {
            minimum: UNSET_WIDGET_SIZE_REQUEST,
            natural: UNSET_WIDGET_SIZE_REQUEST,
        };
        let Ok(owner) = self.owner() else {
            return unset;
        };
        let result = owner.measure_class(axis, for_size);
        owner.retained(result).unwrap_or(unset)
    }
}

/// Pointer state for GTK's drag and pan gestures: the last allocated handle in pane
/// coordinates, the press offset inside it and its root position, and the prelight flag.
#[derive(Default)]
struct PanedPointer {
    handle: Option<PixelRect>,
    drag_offset: i32,
    drag_root: Option<crate::gdk_event::GdkEventPoint>,
    panning: bool,
    pending_drag: Option<(crate::widget::WidgetTickId, i32)>,
    prelit: bool,
    /// Touch pan gesture first, then the pointer drag gesture.
    gestures: Vec<crate::gesture::Gesture>,
}

impl WidgetClass for PanedWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }
    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let owner = self.owner()?;
        owner.realize_native()?;
        owner.retain(owner.update_handle_cursor());
        Ok(())
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Ok(owner) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        let mode = owner
            .measure_context()
            .map(|context| context.request_mode());
        owner
            .retained(mode)
            .unwrap_or(WidgetRequestMode::ConstantSize)
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, UNSET_WIDGET_SIZE_REQUEST)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, UNSET_WIDGET_SIZE_REQUEST)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner().map_err(|_| WidgetClassError::StaleOperation)?;
        widget.set_allocation(allocation)?;
        let result = owner.allocate_class(allocation);
        owner
            .retained(result)
            .ok_or(WidgetClassError::InvalidRequest)
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Ok(owner) = self.owner() {
            owner.retain(owner.draw_class(&draw.context));
        }
        false
    }

    fn state_flags_changed(&self, _change: &crate::widget::WidgetStateFlagsChange) {
        if let Ok(owner) = self.owner() {
            owner.retain(owner.update_handle_cursor());
            owner.retain(owner.widget().queue_draw().map_err(PanedError::from));
        }
    }

    fn enter_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Ok(owner) = self.owner() {
            owner.retain(owner.crossing_handle(&event.event, true));
        }
        false
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Ok(owner) = self.owner() {
            owner.retain(owner.crossing_handle(&event.event, false));
        }
        false
    }

    fn map<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.map_native().await })
    }

    fn unmap<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.unmap_native().await })
    }

    fn unrealize<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.unrealize_native().await })
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Ok(owner) = self.owner() {
            owner.reverse_css_children();
        }
        let _ = widget.queue_resize();
    }

    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        match self.owner() {
            Ok(paned) => paned.focus_class(request.direction),
            Err(_) => Ok(false),
        }
    }

    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        if event.widget.key_event_default(event) {
            return true;
        }
        let Ok(paned) = self.owner() else {
            return false;
        };
        paned.key_action(&event.event).unwrap_or_else(|error| {
            paned.inner.focus_error.replace(Some(error));
            false
        })
    }
}

// Handle, first and second windows; dropping the realization queues their retirement.
struct PanedNative {
    windows: Vec<GdkWindow>,
}

impl Drop for PanedNative {
    fn drop(&mut self) {
        for window in &self.windows {
            let _ = window.destroy_queued();
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PanedCssNode {
    Handle,
    Child(PanedChildId),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PanedCssTarget {
    Handle,
    Child(PanedChildId),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct PanedCssObservation {
    pub target: PanedCssTarget,
    pub position: Option<CssSiblingPosition>,
    pub nodes: Vec<CssNode>,
}

struct State {
    owner: OwnerId,
    next_child: u64,
    handle_node: CssNode,
    css_order: Vec<PanedCssNode>,
    snapshot: PanedSnapshot,
    child_handlers: [Option<HandlerId>; PANED_CHILD_SLOTS],
}

struct Inner {
    widget: WidgetState,
    class: Rc<dyn PanedClass>,
    state: RefCell<State>,
    native: RefCell<Option<PanedNative>>,
    move_handle: Signal<PanedMoveRequest, bool>,
    focus_actions: [Signal<PanedFocusRequest, bool>; PANED_FOCUS_ACTION_COUNT],
    focus_actions_after: [Signal<PanedFocusRequest, bool>; PANED_FOCUS_ACTION_COUNT],
    // Active focus-action emissions as (action index, stopped flag), innermost last.
    focus_emissions: RefCell<Vec<(usize, Rc<Cell<bool>>)>>,
    focus_state: RefCell<FocusState>,
    focus_cycle: Cell<bool>,
    focus_error: RefCell<Option<PanedError>>,
    class_error: RefCell<Option<PanedError>>,
    pointer: RefCell<PanedPointer>,
    properties: Signal<PanedPropertyNotification>,
    changed: Signal<PanedChange>,
    destroy_handler: Cell<Option<HandlerId>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        for (child, handler) in state
            .snapshot
            .children
            .iter()
            .zip(&mut state.child_handlers)
        {
            if let Some(child) = child {
                if let Some(handler) = handler.take() {
                    child.widget.disconnect_changed(handler);
                }
                child.widget.release_container_parent(state.owner);
            }
        }
    }
}

/// Owning panes: destruction detaches then destroys children; last-owner drop only
/// releases them.
#[derive(Clone)]
pub struct Paned {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakPaned {
    inner: Weak<Inner>,
}

impl WeakPaned {
    pub fn upgrade(&self) -> Option<Paned> {
        self.inner.upgrade().map(|inner| Paned { inner })
    }
}

impl Default for Paned {
    fn default() -> Self {
        Self::new(WidgetLayoutAxis::Horizontal)
    }
}

impl Paned {
    /// Create hidden empty panes with an unset divider and no native windows.
    pub fn new(orientation: WidgetLayoutAxis) -> Self {
        Self::construct(orientation, "GtkPaned", Rc::new(DefaultPanedClass))
    }

    /// Like new, with class handlers for the six action signals.
    pub fn with_class(orientation: WidgetLayoutAxis, class: Rc<dyn PanedClass>) -> Self {
        Self::construct(orientation, "GtkPaned", class)
    }

    pub fn horizontal() -> Self {
        Self::construct(
            WidgetLayoutAxis::Horizontal,
            "GtkHPaned",
            Rc::new(DefaultPanedClass),
        )
    }

    pub fn vertical() -> Self {
        Self::construct(
            WidgetLayoutAxis::Vertical,
            "GtkVPaned",
            Rc::new(DefaultPanedClass),
        )
    }

    fn construct(
        orientation: WidgetLayoutAxis,
        nominal: &'static str,
        class: Rc<dyn PanedClass>,
    ) -> Self {
        let paned = Self {
            inner: Rc::new_cyclic(|owner: &Weak<Inner>| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(PanedWidgetClass(owner.clone())),
                    nominal,
                    "paned",
                ),
                class,
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    next_child: 0,
                    handle_node: CssNode::new(
                        PANED_HANDLE_CSS_NAME,
                        None,
                        &[],
                        CssState::default(),
                    )
                    .expect("fresh pane handle node"),
                    css_order: vec![PanedCssNode::Handle],
                    child_handlers: [None; PANED_CHILD_SLOTS],
                    snapshot: PanedSnapshot {
                        orientation,
                        children: [None, None],
                        history: PanedPositionHistory::default(),
                        minimum_position: 0,
                        maximum_position: i32::MAX,
                        wide_handle: false,
                    },
                }),
                native: RefCell::new(None),
                move_handle: Signal::new(),
                focus_actions: std::array::from_fn(|_| Signal::new()),
                focus_actions_after: std::array::from_fn(|_| Signal::new()),
                focus_emissions: RefCell::new(Vec::new()),
                focus_state: RefCell::new(FocusState::default()),
                focus_cycle: Cell::new(false),
                focus_error: RefCell::new(None),
                class_error: RefCell::new(None),
                pointer: RefCell::new(PanedPointer::default()),
                properties: Signal::new(),
                changed: Signal::new(),
                destroy_handler: Cell::new(None),
            }),
        };
        let widget = paned.widget();
        widget.bind_paned_style_owner(paned.downgrade());
        let body = paned.downgrade();
        widget
            .set_owned_body_capture(move || body.upgrade().map(OwnedWidget::new))
            .expect("fresh paned is live");
        let weak = paned.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(paned)) = (change, weak.upgrade()) {
                    paned.destroy_children();
                }
            })
            .expect("fresh paned is live");
        paned.inner.destroy_handler.set(Some(handler));
        widget.set_can_focus(true).expect("fresh paned is live");
        paned
            .synchronize_orientation_style(orientation)
            .expect("fresh paned orientation style");
        let weak = paned.downgrade();
        paned.inner.changed.connect(move |change| {
            if let Some(paned) = weak.upgrade() {
                paned.forward_properties(change);
            }
        });
        paned
            .install_drag_gestures()
            .expect("fresh paned drag gestures");
        paned
    }

    fn synchronize_orientation_style(
        &self,
        orientation: WidgetLayoutAxis,
    ) -> Result<(), PanedError> {
        let axis = match orientation {
            WidgetLayoutAxis::Horizontal => crate::box_layout::BoxOrientation::Horizontal,
            WidgetLayoutAxis::Vertical => crate::box_layout::BoxOrientation::Vertical,
        };
        crate::widget::WidgetOrientationStyle::new()
            .synchronize(&self.widget(), axis, || self.orientation() == orientation)
            .map_err(|_| PanedError::Style)
    }

    fn is(&self, other: &Paned) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn connect_move_handle(
        &self,
        callback: impl Fn(&PanedMoveRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.move_handle.connect(callback)
    }

    /// An after-phase observer: it runs once the class handler returned (G_SIGNAL_RUN_LAST).
    pub fn connect_move_handle_after(
        &self,
        callback: impl Fn(&PanedMoveRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.move_handle.connect_after(callback)
    }

    pub fn disconnect_move_handle(&self, id: HandlerId) -> bool {
        self.inner.move_handle.disconnect(id)
    }

    /// Observers run first, then the class handler, then after observers; the class
    /// handler's result is returned.
    pub fn move_handle(&self, action: RangeAction) -> Result<bool, PanedError> {
        self.live()?;
        let request = PanedMoveRequest {
            paned: self.clone(),
            action,
        };
        let signal = &self.inner.move_handle;
        let after = signal.phase_ids(true);
        signal.emit_in(&request, &signal.phase_ids(false), |_, _| false, || false);
        self.live()?;
        let class = self.inner.class.clone();
        let handled = class.move_handle(self, action)?;
        signal.emit_in(&request, &after, |_, _| false, || false);
        Ok(handled)
    }

    pub fn move_handle_default(&self, action: RangeAction) -> Result<bool, PanedError> {
        self.live()?;
        if !self.widget().is_focus() {
            return Ok(false);
        }
        let snapshot = self.snapshot();
        let increment = match action {
            RangeAction::StepLeft | RangeAction::StepUp | RangeAction::StepBackward => {
                -PANED_KEYBOARD_SINGLE_STEP
            }
            RangeAction::StepRight | RangeAction::StepDown | RangeAction::StepForward => {
                PANED_KEYBOARD_SINGLE_STEP
            }
            RangeAction::PageLeft | RangeAction::PageUp | RangeAction::PageBackward => {
                -PANED_KEYBOARD_PAGE_STEP
            }
            RangeAction::PageRight | RangeAction::PageDown | RangeAction::PageForward => {
                PANED_KEYBOARD_PAGE_STEP
            }
            _ => 0,
        };
        let mirrored = snapshot.orientation == WidgetLayoutAxis::Horizontal
            && self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let increment = if mirrored { -increment } else { increment };
        let (minimum, maximum) = (snapshot.minimum_position, snapshot.maximum_position);
        let position = match action {
            RangeAction::Start => i64::from(minimum),
            RangeAction::End => i64::from(maximum),
            _ => i64::from(snapshot.history.position) + increment,
        };
        let position = position.clamp(i64::from(minimum), i64::from(maximum)) as i32;
        if snapshot.history.position != position {
            self.set_position(position)?;
        }
        Ok(true)
    }

    /// Ordinary handlers, the default handler, then after handlers run; the last return wins.
    /// stop_focus_action ends the innermost emission of that action.
    pub fn focus_action(&self, action: PanedFocusAction) -> Result<bool, PanedError> {
        self.live()?;
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .focus_emissions
            .borrow_mut()
            .push((action.index(), stopped.clone()));
        let result = self.run_focus_action(action, &stopped);
        self.inner.focus_emissions.borrow_mut().pop();
        result
    }

    fn run_focus_action(
        &self,
        action: PanedFocusAction,
        stopped: &Cell<bool>,
    ) -> Result<bool, PanedError> {
        let request = PanedFocusRequest {
            paned: self.clone(),
            action,
        };
        let normal = &self.inner.focus_actions[action.index()];
        let after = &self.inner.focus_actions_after[action.index()];
        let (normal_ids, after_ids) = (normal.snapshot_ids(), after.snapshot_ids());
        let mut handled = false;
        let mut record = |_: HandlerId, returned: bool| {
            handled = returned;
            false
        };
        normal.emit_in(&request, &normal_ids, &mut record, || stopped.get());
        if stopped.get() {
            return Ok(handled);
        }
        let class = self.inner.class.clone();
        handled = match action {
            PanedFocusAction::AcceptPosition => class.accept_position(self),
            PanedFocusAction::CancelPosition => class.cancel_position(self),
            PanedFocusAction::CycleChildFocus { reversed } => {
                class.cycle_child_focus(self, reversed)
            }
            PanedFocusAction::CycleHandleFocus { reversed } => {
                class.cycle_handle_focus(self, reversed)
            }
            PanedFocusAction::ToggleHandleFocus => class.toggle_handle_focus(self),
        }?;
        let mut record = |_: HandlerId, returned: bool| {
            handled = returned;
            false
        };
        after.emit_in(&request, &after_ids, &mut record, || stopped.get());
        Ok(handled)
    }

    fn focus_signal(
        &self,
        action: PanedFocusAction,
        after: bool,
    ) -> &Signal<PanedFocusRequest, bool> {
        let signals = if after {
            &self.inner.focus_actions_after
        } else {
            &self.inner.focus_actions
        };
        &signals[action.index()]
    }

    pub fn connect_focus_action(
        &self,
        action: PanedFocusAction,
        after: bool,
        callback: impl Fn(&PanedFocusRequest) -> bool + 'static,
    ) -> HandlerId {
        self.focus_signal(action, after).connect(callback)
    }

    pub fn disconnect_focus_action(
        &self,
        action: PanedFocusAction,
        after: bool,
        id: HandlerId,
    ) -> bool {
        self.focus_signal(action, after).disconnect(id)
    }

    pub fn set_focus_action_blocked(
        &self,
        action: PanedFocusAction,
        after: bool,
        id: HandlerId,
        blocked: bool,
    ) -> bool {
        self.focus_signal(action, after).set_blocked(id, blocked)
    }

    pub fn stop_focus_action(&self, action: PanedFocusAction) -> bool {
        let active = self.inner.focus_emissions.borrow();
        let emission = active
            .iter()
            .rev()
            .find(|(index, _)| *index == action.index());
        emission.map(|(_, stopped)| stopped.set(true)).is_some()
    }

    pub fn accept_position(&self) -> Result<bool, PanedError> {
        self.focus_action(PanedFocusAction::AcceptPosition)
    }

    pub fn cancel_position(&self) -> Result<bool, PanedError> {
        self.focus_action(PanedFocusAction::CancelPosition)
    }

    pub fn cycle_child_focus(&self, reversed: bool) -> Result<bool, PanedError> {
        self.focus_action(PanedFocusAction::CycleChildFocus { reversed })
    }

    pub fn cycle_handle_focus(&self, reversed: bool) -> Result<bool, PanedError> {
        self.focus_action(PanedFocusAction::CycleHandleFocus { reversed })
    }

    pub fn toggle_handle_focus(&self) -> Result<bool, PanedError> {
        self.focus_action(PanedFocusAction::ToggleHandleFocus)
    }

    /// Error from a key binding or focus traversal run by the widget class.
    pub fn take_focus_error(&self) -> Option<PanedError> {
        self.inner.focus_error.take()
    }

    fn current_focus(&self) -> Result<Option<WidgetState>, PanedError> {
        Ok(self
            .widget()
            .containing_window()?
            .and_then(|window| window.get_focus())
            .map(|body| body.widget_state()))
    }

    pub(crate) fn focus_child(&self) -> Option<WidgetState> {
        let selected = self.inner.focus_state.borrow().focus_child?;
        let slot = self.slot(selected).ok()?;
        self.child(slot).map(|child| child.widget)
    }

    fn focused_child_slot(&self) -> Option<PanedSlot> {
        let selected = self.inner.focus_state.borrow().focus_child?;
        self.slot(selected).ok()
    }

    fn child_id_of(&self, widget: &WidgetState) -> Option<PanedChildId> {
        let state = self.inner.state.borrow();
        let mut children = state.snapshot.children.iter().flatten();
        children
            .find(|child| child.widget.shares_state_with(widget))
            .map(|child| child.id)
    }

    // GTK remembers, for the slot losing focus, the topmost nested pane between this pane and
    // the focus widget, or the focus widget itself.
    pub(crate) fn set_focus_child(&self, child: Option<&WidgetState>) -> Result<(), PanedError> {
        self.live()?;
        let selected = match child {
            Some(widget) => Some(self.child_id_of(widget).ok_or(PanedError::MissingChild)?),
            None => None,
        };
        if let (None, Some(slot), Some(focus)) =
            (selected, self.focused_child_slot(), self.current_focus()?)
        {
            let mut last = focus.clone();
            let mut cursor = Some(focus);
            while let Some(widget) = cursor {
                if widget.shares_state_with(&self.widget()) {
                    self.inner.focus_state.borrow_mut().last_child[slot.index()] =
                        Some(last.downgrade());
                    break;
                }
                if widget.paned_style_owner().is_some() {
                    last = widget.clone();
                }
                cursor = widget.container_parent();
            }
        }
        self.inner.focus_state.borrow_mut().focus_child = selected;
        Ok(())
    }

    fn restore_focus(&self) -> Result<(), PanedError> {
        if !self.widget().is_focus() {
            return Ok(());
        }
        let saved = self.inner.focus_state.borrow().saved_focus.clone();
        let saved = saved.as_ref().and_then(WeakWidgetState::upgrade);
        let result = (|| -> Result<(), PanedError> {
            match saved.filter(|saved| !saved.is_destroyed() && saved.is_sensitive()) {
                Some(saved) => {
                    saved.grab_focus()?;
                }
                None => {
                    if !self
                        .widget()
                        .child_focus(WidgetFocusDirection::TabForward)?
                    {
                        if let Some(window) = self.widget().containing_window()? {
                            window
                                .set_focus(None)
                                .map_err(|_| WidgetError::HierarchyUnavailable)?;
                        }
                    }
                }
            }
            Ok(())
        })();
        let mut state = self.inner.focus_state.borrow_mut();
        state.saved_focus = None;
        state.first = None;
        result
    }

    pub fn accept_position_default(&self) -> Result<bool, PanedError> {
        if !self.widget().is_focus() {
            return Ok(false);
        }
        self.inner.focus_state.borrow_mut().original_position = None;
        self.restore_focus()?;
        Ok(true)
    }

    pub fn cancel_position_default(&self) -> Result<bool, PanedError> {
        if !self.widget().is_focus() {
            return Ok(false);
        }
        let original = self.inner.focus_state.borrow_mut().original_position.take();
        if let Some(position) = original {
            self.set_position(position)?;
        }
        self.restore_focus()?;
        Ok(true)
    }

    pub fn toggle_handle_focus_default(&self) -> Result<bool, PanedError> {
        if self.widget().is_focus() {
            self.accept_position_default()?;
        }
        Ok(false)
    }

    // gtk_paned_focus: GtkContainer focus over both panes while the paned itself cannot focus,
    // so traversal resumes inside the remembered focus child.
    fn focus_class(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        let widget = self.widget();
        let children = self
            .snapshot()
            .children
            .iter()
            .flatten()
            .map(|child| child.widget.clone())
            .collect();
        widget.set_can_focus(false)?;
        let result = crate::container::container_focus(&widget, children, direction);
        widget.set_can_focus(true)?;
        result.map_err(|error| match error {
            crate::container::ContainerError::Widget(error) => error,
            _ => WidgetError::HierarchyUnavailable,
        })
    }

    fn nearest_parent_paned(&self) -> Option<Paned> {
        let mut parent = self.widget().container_parent();
        while let Some(widget) = parent {
            if let Some(paned) = widget.paned_style_owner() {
                return Some(paned);
            }
            parent = widget.container_parent();
        }
        None
    }

    // GTK's cycle chain: remembered and current children around the focused slot plus the
    // parent pane, with nested panes expanded; a pane already being expanded is skipped.
    fn cycle_child_chain(&self, reversed: bool, chain: &mut Vec<WidgetState>) {
        if self.inner.focus_cycle.replace(true) {
            return;
        }
        let focused = self.focused_child_slot();
        let snapshot = self.snapshot();
        let widget = self.widget();
        let [first_last, second_last]: [Option<WidgetState>; PANED_CHILD_SLOTS] = {
            let mut state = self.inner.focus_state.borrow_mut();
            std::array::from_fn(|index| {
                let last = state.last_child[index]
                    .as_ref()
                    .and_then(WeakWidgetState::upgrade);
                let last = last.filter(|last| {
                    !last.is_destroyed() && last.is_ancestor(&widget).unwrap_or(false)
                });
                if last.is_none() {
                    state.last_child[index] = None;
                }
                last
            })
        };
        let ancestor = self.nearest_parent_paned().map(|paned| paned.widget());
        let child = |index: usize| snapshot.children[index].as_ref().map(|c| c.widget.clone());
        let first = [first_last, child(0)];
        let second = [second_last, child(1)];
        let mut candidates = Vec::new();
        match (reversed, focused) {
            (false, Some(PanedSlot::First)) => {
                candidates.extend(second);
                candidates.push(ancestor);
            }
            (false, Some(PanedSlot::Second)) => {
                candidates.push(ancestor);
                candidates.extend(first);
            }
            (false, None) => {
                candidates.extend(first);
                candidates.extend(second);
                candidates.push(ancestor);
            }
            (true, Some(PanedSlot::First)) => {
                candidates.push(ancestor);
                candidates.extend(second);
            }
            (true, Some(PanedSlot::Second)) => {
                candidates.extend(first);
                candidates.push(ancestor);
            }
            (true, None) => {
                candidates.extend(second);
                candidates.extend(first);
                candidates.push(ancestor);
            }
        }
        for widget in candidates.into_iter().flatten() {
            match widget.paned_style_owner() {
                Some(paned) => paned.cycle_child_chain(reversed, chain),
                None => chain.push(widget),
            }
        }
        self.inner.focus_cycle.set(false);
    }

    pub fn cycle_child_focus_default(&self, reversed: bool) -> Result<bool, PanedError> {
        if self.widget().is_focus() {
            return Ok(true);
        }
        let mut chain = Vec::new();
        self.cycle_child_chain(reversed, &mut chain);
        let direction = if reversed {
            WidgetFocusDirection::TabBackward
        } else {
            WidgetFocusDirection::TabForward
        };
        for widget in chain {
            if !widget.is_destroyed() && widget.child_focus(direction)? {
                break;
            }
        }
        Ok(true)
    }

    // F8 moves handle focus between the realized panes of the topmost pane tree, saving the
    // previous focus and divider position on the target as GTK does.
    pub fn cycle_handle_focus_default(&self, reversed: bool) -> Result<bool, PanedError> {
        self.live()?;
        let focused = self.widget().is_focus();
        let first_pane = || {
            let first = self.inner.focus_state.borrow().first.clone();
            first.as_ref().and_then(WeakPaned::upgrade)
        };
        if focused && first_pane().is_none() {
            self.inner.focus_state.borrow_mut().first = Some(self.downgrade());
        }
        let child = self.focused_child_slot();
        let mut top = self.clone();
        while let Some(parent) = top.nearest_parent_paned() {
            top = parent;
        }
        let mut panes = Vec::new();
        collect_panes(&OwnedWidget::new(top), &mut panes)?;
        let Some(index) = panes.iter().position(|pane| pane.is(self)) else {
            return Ok(false);
        };
        let next = panes[(index + 1) % panes.len()].clone();
        let previous = panes[(index + panes.len() - 1) % panes.len()].clone();
        // saved is Some when the target's saved focus must be replaced.
        let (target, saved, first) = if focused {
            let first = first_pane();
            let is_first = |pane: &Paned| first.as_ref().is_some_and(|first| first.is(pane));
            let target = if reversed && !previous.is(self) && !is_first(self) {
                previous
            } else if !reversed && !next.is(self) && !is_first(&next) {
                next
            } else {
                self.accept_position_default()?;
                return Ok(true);
            };
            let mut state = self.inner.focus_state.borrow_mut();
            let first = state.first.take();
            (target, Some(state.saved_focus.take()), first)
        } else {
            let (target, first) = match (child, reversed) {
                (Some(PanedSlot::First), true) => (previous, self.clone()),
                (Some(PanedSlot::First), false) => (self.clone(), self.clone()),
                (Some(PanedSlot::Second), true) => (self.clone(), next),
                (Some(PanedSlot::Second), false) => (next.clone(), next),
                (None, true) => (self.clone(), self.clone()),
                (None, false) => (self.clone(), next),
            };
            let window = self.widget().containing_window()?;
            let saved = window.map(|window| {
                window
                    .get_focus()
                    .map(|body| body.widget_state().downgrade())
            });
            (target, saved, Some(first.downgrade()))
        };
        {
            let mut state = target.inner.focus_state.borrow_mut();
            if let Some(saved) = saved {
                state.saved_focus = saved;
            }
            state.first = first;
            if !focused {
                state.original_position = Some(target.position());
            }
        }
        target.widget().grab_focus()?;
        if focused && !self.widget().is_focus() {
            self.inner.focus_state.borrow_mut().original_position = None;
            let position = target.position();
            target.inner.focus_state.borrow_mut().original_position = Some(position);
        }
        Ok(true)
    }

    // GTK paned key bindings: focus actions first, then unshifted divider movement.
    fn key_action(&self, event: &crate::gdk_event::GdkEvent) -> Result<bool, PanedError> {
        let Some(key) = event.get_keyval() else {
            return Ok(false);
        };
        let modifiers = event.get_state().unwrap_or(0) & !PANED_LOCK_MASK;
        let reversed = modifiers & PANED_SHIFT_MASK != 0;
        let control = modifiers & PANED_CONTROL_MASK != 0;
        if modifiers & !(PANED_SHIFT_MASK | PANED_CONTROL_MASK) != 0 {
            return Ok(false);
        }
        let named = |names: &[&str]| {
            names
                .iter()
                .any(|name| key == crate::keysym::keyval_from_name(name))
        };
        let focus = if named(&["F6"]) && !control {
            Some(PanedFocusAction::CycleChildFocus { reversed })
        } else if named(&["F8"]) && !control {
            Some(PanedFocusAction::CycleHandleFocus { reversed })
        } else if named(&["Tab", "ISO_Left_Tab", "KP_Tab"]) {
            Some(PanedFocusAction::ToggleHandleFocus)
        } else if modifiers == 0 && named(&["Escape"]) {
            Some(PanedFocusAction::CancelPosition)
        } else if modifiers == 0 && named(&["Return", "ISO_Enter", "KP_Enter", "space", "KP_Space"])
        {
            Some(PanedFocusAction::AcceptPosition)
        } else {
            None
        };
        if let Some(action) = focus {
            return self.focus_action(action);
        }
        if reversed {
            return Ok(false);
        }
        let step = |page, step| if control { page } else { step };
        let movement = if named(&["Left", "KP_Left"]) {
            Some(step(RangeAction::PageLeft, RangeAction::StepLeft))
        } else if named(&["Right", "KP_Right"]) {
            Some(step(RangeAction::PageRight, RangeAction::StepRight))
        } else if named(&["Up", "KP_Up"]) {
            Some(step(RangeAction::PageUp, RangeAction::StepUp))
        } else if named(&["Down", "KP_Down"]) {
            Some(step(RangeAction::PageDown, RangeAction::StepDown))
        } else if control {
            None
        } else if named(&["Page_Up", "KP_Page_Up"]) {
            Some(RangeAction::PageUp)
        } else if named(&["Page_Down", "KP_Page_Down"]) {
            Some(RangeAction::PageDown)
        } else if named(&["Home", "KP_Home"]) {
            Some(RangeAction::Start)
        } else if named(&["End", "KP_End"]) {
            Some(RangeAction::End)
        } else {
            None
        };
        match movement {
            Some(action) => self.move_handle(action),
            None => Ok(false),
        }
    }

    fn property_of(snapshot: &PanedSnapshot, property: PanedProperty) -> PanedPropertyValue {
        match property {
            PanedProperty::MaximumPosition => {
                PanedPropertyValue::Position(snapshot.maximum_position)
            }
            PanedProperty::MinimumPosition => {
                PanedPropertyValue::Position(snapshot.minimum_position)
            }
            PanedProperty::Position => PanedPropertyValue::Position(snapshot.history.position),
            PanedProperty::PositionSet => PanedPropertyValue::Bool(snapshot.history.explicitly_set),
            PanedProperty::WideHandle => PanedPropertyValue::Bool(snapshot.wide_handle),
        }
    }

    pub fn property(&self, property: PanedProperty) -> PanedPropertyValue {
        Self::property_of(&self.inner.state.borrow().snapshot, property)
    }

    pub fn set_property(
        &self,
        property: PanedProperty,
        value: PanedPropertyValue,
    ) -> Result<(), PanedError> {
        match (property, value) {
            (PanedProperty::Position, PanedPropertyValue::Position(value)) if value >= 0 => {
                self.set_position(value)
            }
            (PanedProperty::PositionSet, PanedPropertyValue::Bool(value)) => {
                self.set_position_set(value)
            }
            (PanedProperty::WideHandle, PanedPropertyValue::Bool(value)) => {
                self.set_wide_handle(value)
            }
            (PanedProperty::MaximumPosition | PanedProperty::MinimumPosition, _) => {
                Err(PanedError::ReadOnlyProperty)
            }
            _ => Err(PanedError::WrongProperty),
        }
    }

    // Typed observers hear every change. GObject notify of an allocation's divider follows
    // gtk_paned_calc_position: position, min-position, max-position under one freeze.
    fn forward_properties(&self, change: &PanedChange) {
        if change.kind == PanedChangeKind::Allocated {
            let widget = self.widget();
            let freeze = widget.freeze_notify();
            for (property, name) in [
                (PanedProperty::Position, "position"),
                (PanedProperty::MinimumPosition, "min-position"),
                (PanedProperty::MaximumPosition, "max-position"),
            ] {
                if Self::property_of(&change.before, property)
                    != Self::property_of(&change.after, property)
                {
                    widget.notify_property(name);
                }
            }
            freeze.finish();
        }
        let properties = [
            PanedProperty::MaximumPosition,
            PanedProperty::MinimumPosition,
            PanedProperty::Position,
            PanedProperty::PositionSet,
            PanedProperty::WideHandle,
        ];
        for property in properties {
            let value = Self::property_of(&change.after, property);
            if Self::property_of(&change.before, property) != value {
                let notification = PanedPropertyNotification { property, value };
                self.inner.properties.emit(&notification);
            }
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&PanedPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.properties.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.inner.properties.disconnect(id)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakPaned {
        WeakPaned {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> PanedSnapshot {
        self.inner.state.borrow().snapshot.clone()
    }

    pub fn position(&self) -> i32 {
        self.inner.state.borrow().snapshot.history.position
    }

    pub fn orientation(&self) -> WidgetLayoutAxis {
        self.inner.state.borrow().snapshot.orientation
    }

    pub fn wide_handle(&self) -> bool {
        self.inner.state.borrow().snapshot.wide_handle
    }

    pub fn child(&self, slot: PanedSlot) -> Option<PanedChildSnapshot> {
        self.inner.state.borrow().snapshot.children[slot.index()].clone()
    }

    fn live(&self) -> Result<(), PanedError> {
        Ok(self.inner.widget.ensure_live()?)
    }

    // Applies edit to the state; returns the change to emit when edit reports one.
    fn commit(
        &self,
        kind: PanedChangeKind,
        edit: impl FnOnce(&mut PanedSnapshot) -> bool,
    ) -> Result<Option<PanedChange>, PanedError> {
        self.live()?;
        let mut state = self.inner.state.borrow_mut();
        let before = state.snapshot.clone();
        let changed = edit(&mut state.snapshot);
        Ok(changed.then(|| PanedChange {
            kind,
            before,
            after: state.snapshot.clone(),
        }))
    }

    fn emit_change(&self, change: Option<PanedChange>) {
        if let Some(change) = change {
            self.inner.changed.emit(&change);
        }
    }

    /// Claim a live unparented child into an empty slot; occupied slots are rejected. Under a
    /// realized or mapped pane the child is realized and mapped before this returns.
    pub fn pack(
        &self,
        slot: PanedSlot,
        object: OwnedWidget,
        policy: PanedChildPolicy,
    ) -> Result<PanedChildId, PanedError> {
        let widget = object.widget_state();
        let (id, published) = self.attach(slot, object, policy)?;
        if published? {
            widget.finish_parent_native()?;
        }
        Ok(id)
    }

    /// Like pack, then realizes and maps the child under a realized or mapped pane.
    pub async fn pack_async(
        &self,
        slot: PanedSlot,
        object: OwnedWidget,
        policy: PanedChildPolicy,
    ) -> Result<PanedChildId, PanedError> {
        let widget = object.widget_state();
        let (id, published) = self.attach(slot, object, policy)?;
        if published? {
            widget.complete_parent_native().await?;
        }
        Ok(id)
    }

    pub fn pack_first(
        &self,
        object: OwnedWidget,
        resize: bool,
        shrink: bool,
    ) -> Result<PanedChildId, PanedError> {
        self.pack(
            PanedSlot::First,
            object,
            PanedChildPolicy { resize, shrink },
        )
    }

    pub fn pack_second(
        &self,
        object: OwnedWidget,
        resize: bool,
        shrink: bool,
    ) -> Result<PanedChildId, PanedError> {
        self.pack(
            PanedSlot::Second,
            object,
            PanedChildPolicy { resize, shrink },
        )
    }

    /// Add to the first slot with GTK's default resize=false/shrink=true policy.
    pub fn add_first(&self, object: OwnedWidget) -> Result<PanedChildId, PanedError> {
        self.pack(PanedSlot::First, object, PanedChildPolicy::FIRST_DEFAULT)
    }

    /// Add to the second slot with GTK's default resize=true/shrink=true policy.
    pub fn add_second(&self, object: OwnedWidget) -> Result<PanedChildId, PanedError> {
        self.pack(PanedSlot::Second, object, PanedChildPolicy::SECOND_DEFAULT)
    }

    // Commits ownership; the inner result is the parent publication (true: native phase due).
    fn attach(
        &self,
        slot: PanedSlot,
        object: OwnedWidget,
        policy: PanedChildPolicy,
    ) -> Result<(PanedChildId, Result<bool, PanedError>), PanedError> {
        self.live()?;
        let index = slot.index();
        if self.child(slot).is_some() {
            return Err(PanedError::OccupiedSlot);
        }
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.inner.widget))?;
        let owner = self.inner.state.borrow().owner;
        widget.claim_container_parent(owner, &self.inner.widget)?;
        let id = {
            let mut state = self.inner.state.borrow_mut();
            state.next_child += 1;
            PanedChildId {
                owner,
                sequence: state.next_child,
            }
        };
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(paned)) = (change, weak.upgrade()) {
                let _ = paned.remove(id);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(owner);
                return Err(error.into());
            }
        };
        let before_handle = (slot == PanedSlot::First)
            != (self.widget().direction() == WidgetLayoutDirection::RightToLeft);
        let change = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            state.snapshot.children[index] = Some(PanedChildSnapshot {
                id,
                object,
                widget: widget.clone(),
                policy,
            });
            state.child_handlers[index] = Some(handler);
            let handle = state
                .css_order
                .iter()
                .position(|node| *node == PanedCssNode::Handle);
            let at = handle.unwrap_or(0) + usize::from(!before_handle);
            state.css_order.insert(at, PanedCssNode::Child(id));
            PanedChange {
                kind: PanedChangeKind::Attached(slot),
                before,
                after: state.snapshot.clone(),
            }
        };
        let published = (|| -> Result<bool, PanedError> {
            widget.set_parent_window(self.native_window(NATIVE_FIRST + index))?;
            let native = transition.publish()?;
            self.inner.changed.emit(&change);
            Ok(native)
        })();
        Ok((id, published))
    }

    fn slot(&self, id: PanedChildId) -> Result<PanedSlot, PanedError> {
        let state = self.inner.state.borrow();
        if state.owner != id.owner {
            return Err(PanedError::ForeignChild);
        }
        [PanedSlot::First, PanedSlot::Second]
            .into_iter()
            .find(|slot| {
                state.snapshot.children[slot.index()]
                    .as_ref()
                    .is_some_and(|child| child.id == id)
            })
            .ok_or(PanedError::MissingChild)
    }

    /// Detach one admission without destroying it; a visible child leaving a visible pane
    /// queues a resize without redraw.
    pub fn remove(&self, id: PanedChildId) -> Result<(), PanedError> {
        self.live()?;
        let widget = self
            .child(self.slot(id)?)
            .ok_or(PanedError::MissingChild)?
            .widget;
        let transition = if widget.is_destroyed() {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        // Unparent focus handling may have run callbacks; look the admission up again.
        let slot = self.slot(id)?;
        let was_visible = widget.is_visible();
        let (change, handler, owner) = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            state.snapshot.children[slot.index()] = None;
            state
                .css_order
                .retain(|node| *node != PanedCssNode::Child(id));
            let handler = state.child_handlers[slot.index()].take();
            let change = PanedChange {
                kind: PanedChangeKind::Removed(slot),
                before,
                after: state.snapshot.clone(),
            };
            (change, handler, state.owner)
        };
        widget.release_container_parent(owner);
        {
            let mut focus = self.inner.focus_state.borrow_mut();
            if focus.focus_child == Some(id) {
                focus.focus_child = None;
            }
        }
        if let Some(handler) = handler {
            widget.disconnect_changed(handler);
        }
        if let Some(transition) = transition {
            transition.publish()?;
        }
        if let Some(window) = self.native_window(NATIVE_FIRST + slot.index()) {
            if !widget.is_destroyed()
                && !widget.get_realized()
                && !widget.has_container_parent()
                && widget
                    .get_parent_window()?
                    .is_some_and(|parent| parent.shares_object_with(&window))
            {
                widget.set_parent_window(None)?;
            }
        }
        if was_visible && self.widget().is_visible() {
            self.widget().queue_resize_no_redraw()?;
        }
        self.inner.changed.emit(&change);
        Ok(())
    }

    /// Change packing flags without changing slot identity or body ownership.
    pub fn set_child_policy(
        &self,
        id: PanedChildId,
        policy: PanedChildPolicy,
    ) -> Result<(), PanedError> {
        let slot = self.slot(id)?;
        let change = self.commit(PanedChangeKind::PackingChanged(slot), |snapshot| {
            snapshot.children[slot.index()]
                .as_mut()
                .is_some_and(|child| std::mem::replace(&mut child.policy, policy) != policy)
        })?;
        self.emit_change(change);
        Ok(())
    }

    /// The "resize" or "shrink" child property of an admission.
    pub fn child_property(&self, id: PanedChildId, name: &str) -> Result<bool, PanedError> {
        let policy = self
            .child(self.slot(id)?)
            .ok_or(PanedError::MissingChild)?
            .policy;
        match name {
            "resize" => Ok(policy.resize),
            "shrink" => Ok(policy.shrink),
            _ => Err(PanedError::WrongProperty),
        }
    }

    /// gtk_container_child_set_property: stores "resize" or "shrink" and emits child-notify
    /// for it even when the value is unchanged.
    pub fn set_child_property(
        &self,
        id: PanedChildId,
        name: &str,
        value: bool,
    ) -> Result<(), PanedError> {
        self.live()?;
        let child = self.child(self.slot(id)?).ok_or(PanedError::MissingChild)?;
        let mut policy = child.policy;
        match name {
            "resize" => policy.resize = value,
            "shrink" => policy.shrink = value,
            _ => return Err(PanedError::WrongProperty),
        }
        self.set_child_policy(id, policy)?;
        Ok(child.widget.child_notify(name)?)
    }

    fn set_position_set(&self, explicitly_set: bool) -> Result<(), PanedError> {
        let change = self.commit(PanedChangeKind::PositionChanged, |snapshot| {
            std::mem::replace(&mut snapshot.history.explicitly_set, explicitly_set)
                != explicitly_set
        })?;
        if change.is_some() {
            let widget = self.widget();
            widget.queue_resize_no_redraw()?;
            widget.notify_property("position-set");
        }
        self.emit_change(change);
        Ok(())
    }

    /// Negative positions only release the override. Position is deliberately not clamped
    /// here: allocation clamps against the eventual pane size.
    pub fn set_position(&self, position: i32) -> Result<(), PanedError> {
        let widget = self.widget();
        let freeze = widget.freeze_notify();
        let explicit = position >= 0;
        let before = self.inner.state.borrow().snapshot.history;
        let change = self.commit(PanedChangeKind::PositionChanged, |snapshot| {
            let history = &mut snapshot.history;
            history.explicitly_set = explicit;
            if explicit {
                history.position = position;
            }
            *history != before
        })?;
        let mut result = Ok(());
        if before.explicitly_set != explicit {
            widget.notify_property("position-set");
        }
        if explicit && before.position != position {
            widget.notify_property("position");
            result = widget.queue_resize_no_redraw();
        }
        freeze.finish();
        self.emit_change(change);
        Ok(result?)
    }

    /// Apply the axis and its root orientation style class, then queue a resize.
    pub fn set_orientation(&self, orientation: WidgetLayoutAxis) -> Result<(), PanedError> {
        let change = self.commit(PanedChangeKind::OrientationChanged, |snapshot| {
            std::mem::replace(&mut snapshot.orientation, orientation) != orientation
        })?;
        if change.is_some() {
            self.synchronize_orientation_style(orientation)?;
            if let Some(pan) = self.inner.pointer.borrow().gestures.first() {
                pan.set_orientation(match orientation {
                    WidgetLayoutAxis::Horizontal => crate::box_layout::BoxOrientation::Horizontal,
                    WidgetLayoutAxis::Vertical => crate::box_layout::BoxOrientation::Vertical,
                });
            }
            self.update_handle_cursor()?;
            self.widget().queue_resize()?;
        }
        self.emit_change(change);
        Ok(())
    }

    /// Compute the separator node style from its classes, state flags and visible siblings.
    pub fn handle_style(&self) -> Result<CssComputedStyle, PanedHandleStyleError> {
        use crate::style_context::StyleContextError;
        let node = self.inner.state.borrow().handle_node.clone();
        let observation = self
            .css_observation(PanedCssTarget::Handle)
            .map_err(PanedHandleStyleError::Paned)?;
        let position = observation
            .position
            .ok_or(PanedHandleStyleError::Paned(PanedError::Style))?;
        let widget = self.widget();
        let mut flags =
            crate::widget_path::WidgetPathState::from_bits(widget.get_state_flags().bits())
                .map_err(|_| PanedHandleStyleError::Paned(PanedError::Style))?;
        // GTK's handle node adds selected while the pane has focus and prelight while hovered.
        if widget.is_focus() {
            flags = flags.union(crate::widget_path::WidgetPathState::SELECTED);
        }
        if self.inner.pointer.borrow().prelit {
            flags = flags.union(crate::widget_path::WidgetPathState::PRELIGHT);
        }
        let context = widget
            .get_style_context()
            .map_err(PanedHandleStyleError::Widget)?;
        let classes: Vec<_> = node.classes().iter().map(String::as_str).collect();
        let style = context
            .capture()
            .and_then(|parent| parent.child(node.name(), &classes, flags))
            .and_then(|style| style.with_siblings(&observation.nodes, position, flags))
            .map_err(|error: StyleContextError| PanedHandleStyleError::Context(error))?;
        Ok(style.computed())
    }

    pub fn set_wide_handle(&self, wide_handle: bool) -> Result<(), PanedError> {
        self.live()?;
        let change = {
            let mut state = self.inner.state.borrow_mut();
            if state.snapshot.wide_handle == wide_handle {
                return Ok(());
            }
            if wide_handle {
                state
                    .handle_node
                    .add_class(PANED_WIDE_CSS_CLASS)
                    .map_err(|_| PanedError::Style)?;
            } else {
                state.handle_node.remove_class(PANED_WIDE_CSS_CLASS);
            }
            let before = state.snapshot.clone();
            state.snapshot.wide_handle = wide_handle;
            PanedChange {
                kind: PanedChangeKind::WideHandleChanged,
                before,
                after: state.snapshot.clone(),
            }
        };
        let resized = self.widget().queue_resize();
        self.widget().notify_property("wide-handle");
        self.inner.changed.emit(&change);
        Ok(resized?)
    }

    fn layout(
        snapshot: &PanedSnapshot,
        measured: &[PanedMeasuredChild],
        handle_size: u32,
    ) -> Result<PanedLayout, PanedError> {
        let mut requests = [None; PANED_CHILD_SLOTS];
        for measurement in measured {
            let index = snapshot
                .children
                .iter()
                .position(|child| {
                    child
                        .as_ref()
                        .is_some_and(|child| child.id == measurement.id)
                })
                .ok_or(PanedError::MissingChild)?;
            if requests[index].is_some() {
                return Err(PanedError::DuplicateMeasurement);
            }
            let child = snapshot.children[index]
                .as_ref()
                .ok_or(PanedError::MissingChild)?;
            requests[index] = Some(PanedChildRequest {
                visible: child.widget.is_visible() && !child.widget.is_destroyed(),
                width: measurement.width,
                height: measurement.height,
                policy: child.policy,
            });
        }
        if snapshot
            .children
            .iter()
            .zip(&requests)
            .any(|(child, request)| child.is_some() && request.is_none())
        {
            return Err(PanedError::MissingMeasurement);
        }
        Ok(PanedLayout::new(
            snapshot.orientation,
            requests,
            handle_size,
        )?)
    }

    /// Measure caller requests. Hidden attached children still need an admission-keyed input
    /// but contribute no space.
    pub fn measure(
        &self,
        measured: &[PanedMeasuredChild],
        handle_size: u32,
    ) -> Result<PanedMeasurement, PanedError> {
        self.live()?;
        Ok(Self::layout(&self.snapshot(), measured, handle_size)?.measurement()?)
    }

    /// Allocate and commit divider history/range before observers run.
    pub fn allocate(
        &self,
        measured: &[PanedMeasuredChild],
        handle_size: u32,
        bounds: PixelRect,
        direction: WidgetLayoutDirection,
    ) -> Result<PanedAllocation, PanedError> {
        self.live()?;
        let snapshot = self.snapshot();
        let layout = Self::layout(&snapshot, measured, handle_size)?;
        let allocation = layout.allocate(bounds, direction, snapshot.history)?;
        if let Some(position) = allocation.position {
            let change = self.commit(PanedChangeKind::Allocated, |snapshot| {
                let before = (
                    snapshot.history,
                    snapshot.minimum_position,
                    snapshot.maximum_position,
                );
                snapshot.history.position = position.position;
                snapshot.history.last_allocation = Some(position.allocation);
                snapshot.minimum_position = position.minimum;
                snapshot.maximum_position = position.maximum;
                before
                    != (
                        snapshot.history,
                        snapshot.minimum_position,
                        snapshot.maximum_position,
                    )
            })?;
            self.emit_change(change);
        }
        Ok(allocation)
    }

    /// Observe committed transitions; capture WeakPaned to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&PanedChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    fn destroy_children(&self) {
        drop(self.inner.native.take());
        drop(self.inner.focus_state.take());
        let (change, handlers) = {
            let mut state = self.inner.state.borrow_mut();
            let before = state.snapshot.clone();
            state.snapshot.children = [None, None];
            state.css_order = vec![PanedCssNode::Handle];
            let handlers = std::mem::take(&mut state.child_handlers);
            for child in before.children.iter().flatten() {
                child.widget.release_container_parent(state.owner);
            }
            let change = PanedChange {
                kind: PanedChangeKind::Destroyed,
                before,
                after: state.snapshot.clone(),
            };
            (change, handlers)
        };
        for (child, handler) in change.before.children.iter().zip(handlers) {
            if let (Some(child), Some(handler)) = (child, handler) {
                child.widget.disconnect_changed(handler);
            }
        }
        for child in change.before.children.iter().flatten() {
            child.widget.destroy();
        }
        // As GObject dispose: the action signals lose every handler, pending ones included.
        self.inner.move_handle.disconnect_all();
        for signal in self.inner.focus_actions.iter() {
            signal.disconnect_all();
        }
        for signal in self.inner.focus_actions_after.iter() {
            signal.disconnect_all();
        }
        self.inner.changed.emit(&change);
    }
}

impl Paned {
    pub(crate) fn css_child_observation(
        &self,
        widget: &WidgetState,
    ) -> Result<PanedCssObservation, PanedError> {
        let id = self.child_id_of(widget).ok_or(PanedError::MissingChild)?;
        self.css_observation(PanedCssTarget::Child(id))
    }

    // GTK counts the queried node even when it is hidden; other hidden children are skipped.
    pub(crate) fn css_observation(
        &self,
        target: PanedCssTarget,
    ) -> Result<PanedCssObservation, PanedError> {
        let queried = match target {
            PanedCssTarget::Handle => PanedCssNode::Handle,
            PanedCssTarget::Child(id) => PanedCssNode::Child(id),
        };
        let state = self.inner.state.borrow();
        let mut nodes = Vec::new();
        let mut index = None;
        for node in &state.css_order {
            let css = match node {
                PanedCssNode::Handle => state.handle_node.clone(),
                PanedCssNode::Child(id) => {
                    let mut children = state.snapshot.children.iter().flatten();
                    let child = children
                        .find(|child| child.id == *id)
                        .ok_or(PanedError::MissingChild)?;
                    if *node != queried && !child.widget.is_visible() {
                        continue;
                    }
                    child.widget.css_sibling_node()?
                }
            };
            if *node == queried {
                index = Some(nodes.len() as u32);
            }
            nodes.push(css);
        }
        let index = index.ok_or(PanedError::MissingChild)?;
        let position =
            CssSiblingPosition::new(index, nodes.len() as u32).map_err(|_| PanedError::Style)?;
        Ok(PanedCssObservation {
            target,
            position: Some(position),
            nodes,
        })
    }

    fn reverse_css_children(&self) {
        let mut state = self.inner.state.borrow_mut();
        if state.snapshot.orientation == WidgetLayoutAxis::Horizontal {
            state.css_order.reverse();
        }
    }
}

impl Paned {
    pub fn get_handle_window(&self) -> Option<GdkWindow> {
        self.native_window(NATIVE_HANDLE)
    }

    fn native_window(&self, index: usize) -> Option<GdkWindow> {
        let native = self.inner.native.borrow();
        native
            .as_ref()
            .and_then(|native| native.windows.get(index).cloned())
    }

    fn native_windows(&self) -> Result<Vec<GdkWindow>, WidgetNativeError> {
        let native = self.inner.native.borrow();
        let native = native.as_ref().ok_or(WidgetNativeError::MissingWindow)?;
        Ok(native.windows.clone())
    }

    // GTK realize: share the parent window, then create the input-only handle and one child
    // window per slot; children are reparented into their slot windows.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_has_window() || self.inner.native.borrow().is_some() {
            return Err(WidgetNativeError::WrongWindow);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let snapshot = self.snapshot();
        let allocation = widget.allocation();
        let interests = widget.get_events();
        self.inner.native.replace(Some(PanedNative {
            windows: Vec::new(),
        }));
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.set_realized(true)?;
            widget.set_window(Some(parent.clone()))?;
            let backend = parent.native_display();
            for index in 0..NATIVE_WINDOW_COUNT {
                let input_only = index == NATIVE_HANDLE;
                let geometry = if input_only {
                    GdkRectangle {
                        x: INITIAL_HANDLE_ORIGIN,
                        y: INITIAL_HANDLE_ORIGIN,
                        width: INITIAL_HANDLE_EXTENT,
                        height: INITIAL_HANDLE_EXTENT,
                    }
                } else if let Some(child) = &snapshot.children[index - NATIVE_FIRST] {
                    if child.widget.get_realized() {
                        return Err(WidgetNativeError::AlreadyRealized);
                    }
                    let child_allocation = child.widget.allocation();
                    GdkRectangle {
                        x: allocation.x,
                        y: allocation.y,
                        width: child_allocation.width.max(1),
                        height: child_allocation.height.max(1),
                    }
                } else {
                    GdkRectangle {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    }
                };
                let events = if input_only {
                    interests.union(NATIVE_HANDLE_EVENTS)
                } else {
                    interests
                };
                let created = backend
                    .worker()
                    .wait_native(
                        backend.create_child_logical(&parent, geometry, events, input_only),
                    )
                    .map_err(GdkWindowError::Worker)??;
                if let Some(native) = self.inner.native.borrow_mut().as_mut() {
                    native.windows.push(created.window.clone());
                }
                widget.register_window(created.window)?;
            }
            for (index, child) in snapshot.children.iter().enumerate() {
                if let Some(child) = child {
                    let window = self.native_window(NATIVE_FIRST + index);
                    child.widget.set_parent_window(window)?;
                }
            }
            Ok(())
        })();
        if result.is_err() {
            let native = self.inner.native.take();
            for window in native.iter().flat_map(|native| &native.windows) {
                if widget.owns_registered_window(window) {
                    let _ = widget.unregister_window(window);
                }
            }
            for child in snapshot.children.iter().flatten() {
                if !child.widget.is_destroyed() && !child.widget.get_realized() {
                    let _ = child.widget.set_parent_window(None);
                }
            }
            drop(native);
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    // Shows visible child windows and the handle when both panes are visible, then maps
    // the pane and its visible children; returns the first native request.
    async fn map_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let windows = self.native_windows()?;
        let snapshot = self.snapshot();
        let shown = |child: &PanedChildSnapshot| {
            child.widget.is_visible() && child.widget.is_child_visible()
        };
        let mut first = None;
        for (child, window) in snapshot.children.iter().zip(&windows[NATIVE_FIRST..]) {
            if child.as_ref().is_some_and(shown) {
                first = first.or(Some(window.show_unraised().await?));
            }
        }
        let both_visible = snapshot.children.iter().all(|child| {
            child
                .as_ref()
                .is_some_and(|child| child.widget.is_visible())
        });
        if both_visible {
            first = first.or(Some(windows[NATIVE_HANDLE].show_unraised().await?));
            windows[NATIVE_HANDLE].raise().await?;
        }
        first = first.or(self.widget().map_default().await?);
        for child in snapshot.children.iter().flatten() {
            if shown(child) && !child.widget.get_mapped() {
                first = first.or(child.widget.map().await?);
            }
        }
        Ok(first)
    }

    async fn unmap_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        if let Some((tick, _)) = self.inner.pointer.borrow_mut().pending_drag.take() {
            self.widget().remove_tick_callback(tick);
        }
        let windows = self.native_windows()?;
        let mut first = None;
        for window in &windows {
            first = first.or(Some(window.hide().await?));
        }
        for child in self.snapshot().children.iter().flatten() {
            if child.widget.get_mapped() {
                first = first.or(child.widget.unmap().await?);
            }
        }
        first = first.or(self.widget().unmap_default().await?);
        Ok(first)
    }

    async fn unrealize_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let windows = self.native_windows()?;
        let widget = self.widget();
        let snapshot = self.snapshot();
        let mut first = None;
        for index in (0..PANED_CHILD_SLOTS).rev() {
            let window = &windows[NATIVE_FIRST + index];
            if let Some(child) = &snapshot.children[index] {
                first = first.or(child.widget.unrealize().await?);
                let parent = child.widget.get_parent_window()?;
                if parent.is_some_and(|parent| parent.shares_object_with(window)) {
                    child.widget.set_parent_window(None)?;
                }
            }
            if widget.owns_registered_window(window) {
                widget.unregister_window(window)?;
            }
            first = first.or(window.destroy().await?);
        }
        let handle = &windows[NATIVE_HANDLE];
        if widget.owns_registered_window(handle) {
            widget.unregister_window(handle)?;
        }
        first = first.or(handle.destroy().await?);
        drop(self.inner.native.take());
        {
            let mut focus = self.inner.focus_state.borrow_mut();
            focus.last_child = [None, None];
            focus.saved_focus = None;
            focus.first = None;
        }
        first = first.or(widget.unrealize_default().await?);
        Ok(first)
    }
}

// GTK paned class layout, painting and pointer handling over the measure context.
impl Paned {
    fn retain(&self, result: Result<(), PanedError>) {
        if let Err(error) = result {
            self.inner.class_error.replace(Some(error));
        }
    }

    fn retained<T>(&self, result: Result<T, PanedError>) -> Option<T> {
        result
            .map_err(|error| self.inner.class_error.replace(Some(error)))
            .ok()
    }

    /// Error retained by class measurement, allocation, painting or pointer handling.
    pub fn take_class_error(&self) -> Option<PanedError> {
        self.inner.class_error.take()
    }

    // CSS margin, border and padding of the paned node, added around the pane content.
    fn own_insets(&self) -> Result<crate::css::CssInsets, PanedError> {
        let context = self.widget().get_style_context().map_err(paint_error)?;
        let style = context.capture().map_err(paint_error)?.computed();
        crate::css_paint::css_gadget_insets(style).map_err(paint_error)
    }

    fn measure_context(&self) -> Result<PanedMeasureContext, PanedError> {
        let specs = self
            .snapshot()
            .children
            .iter()
            .flatten()
            .map(|child| {
                Ok(PanedChildMeasureSpec {
                    id: child.id,
                    mode: child.widget.request_mode()?,
                    direction: child.widget.direction(),
                })
            })
            .collect::<Result<Vec<_>, PanedError>>()?;
        Ok(PanedMeasureContext::new(
            self,
            &specs,
            self.widget().direction(),
        )?)
    }

    /// Handle gadget request on one axis: CSS minimum size plus margin, border and padding.
    fn handle_request(&self, axis: WidgetLayoutAxis) -> Result<u32, PanedError> {
        let style = self.handle_style().map_err(paint_error)?;
        let insets = crate::css_paint::css_gadget_insets(style.clone()).map_err(paint_error)?;
        let size = match axis {
            WidgetLayoutAxis::Horizontal => i64::from(style.minimum_width) + insets.horizontal(),
            WidgetLayoutAxis::Vertical => i64::from(style.minimum_height) + insets.vertical(),
        };
        u32::try_from(size.max(0))
            .map_err(|_| PanedError::Layout(PanedLayoutError::ArithmeticOverflow))
    }

    // Children report raw class requests; the measure context applies their base policy.
    fn class_request(&self, query: &PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError> {
        let rejected = |error: PanedError| PanedMeasureError::CallbackRejected(error.to_string());
        match query.target {
            PanedMeasureTarget::Handle => {
                let size = self.handle_request(query.axis).map_err(rejected)?;
                Ok(RequestedSize::new(size, size)?)
            }
            PanedMeasureTarget::Child { slot, .. } => {
                let child = self.child(slot).ok_or(PanedMeasureError::MissingChild)?;
                let for_size = query
                    .for_size
                    .map(i32::try_from)
                    .transpose()
                    .map_err(|_| PanedMeasureError::ArithmeticOverflow)?
                    .unwrap_or(UNSET_WIDGET_SIZE_REQUEST);
                let raw =
                    crate::container::bordered_content_axis(&child.widget, query.axis, for_size)
                        .map_err(|error| rejected(error.into()))?;
                let size = |value: i32| {
                    u32::try_from(value).map_err(|_| PanedMeasureError::ArithmeticOverflow)
                };
                Ok(RequestedSize::new(size(raw.minimum)?, size(raw.natural)?)?)
            }
        }
    }

    // The pane gadget clamps content to its CSS minimum and adds its own CSS box.
    fn measure_class(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, PanedError> {
        let insets = self.own_insets()?;
        let context = self.widget().get_style_context().map_err(paint_error)?;
        let style = context.capture().map_err(paint_error)?.computed();
        let (extra, opposite, minimum) = match axis {
            WidgetLayoutAxis::Horizontal => {
                (insets.horizontal(), insets.vertical(), style.minimum_width)
            }
            WidgetLayoutAxis::Vertical => {
                (insets.vertical(), insets.horizontal(), style.minimum_height)
            }
        };
        let for_size = u32::try_from(for_size)
            .ok()
            .map(|size| u32::try_from((i64::from(size) - opposite).max(0)).unwrap_or(u32::MAX));
        let request = self
            .measure_context()?
            .measure(axis, for_size, &mut |query| self.class_request(query))?;
        let finish = |value: u32| {
            i32::try_from((i64::from(value.max(minimum)) + extra).max(0))
                .ok()
                .ok_or(PanedError::Layout(PanedLayoutError::ArithmeticOverflow))
        };
        Ok(WidgetAxisSize {
            minimum: finish(request.minimum())?,
            natural: finish(request.natural())?,
        })
    }

    /// GTK size_allocate: commit the divider, place the native windows, set each child's
    /// child-visible flag and allocate it relative to its slot window when realized.
    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), PanedError> {
        let insets = self.own_insets()?;
        let extent = |size: i32, start: i32, end: i32| {
            u32::try_from((i64::from(size) - i64::from(start) - i64::from(end)).max(0)).unwrap_or(0)
        };
        let bounds = PixelRect::new(
            i64::from(allocation.x) + i64::from(insets.left),
            i64::from(allocation.y) + i64::from(insets.top),
            extent(allocation.width, insets.left, insets.right),
            extent(allocation.height, insets.top, insets.bottom),
        )
        .map_err(|_| PanedError::Layout(PanedLayoutError::ArithmeticOverflow))?;
        let layout = self
            .measure_context()?
            .allocate(bounds, &mut |query| self.class_request(query))?;
        let previous = std::mem::replace(&mut self.inner.pointer.borrow_mut().handle, layout.handle);
        self.configure_native(&layout)?;
        // The new separator can cover pixels from the shrinking pane. Composited
        // child windows do not generate an X11 expose for this strip.
        if previous != layout.handle && let Some(handle) = layout.handle {
            let area = gdk_rectangle(
                handle.x() - i64::from(allocation.x),
                handle.y() - i64::from(allocation.y),
                handle,
            )?;
            self.widget().queue_draw_region(&[area])?;
        }
        let owner = self.inner.state.borrow().owner;
        for (slot, placed) in [
            (PanedSlot::First, layout.first),
            (PanedSlot::Second, layout.second),
        ] {
            let Some(child) = self.child(slot) else {
                continue;
            };
            // With fewer than two visible panes GTK marks every admitted child child-visible.
            let visible = placed.is_none_or(|placed| placed.child_visible);
            let change = child
                .widget
                .commit_child_visible_for_parent(owner, visible || layout.handle.is_none())?;
            if let Some(change) = change {
                child.widget.emit_child_visible_change(change);
            }
            let Some(placed) = placed else {
                continue;
            };
            let window = self.native_window(NATIVE_FIRST + slot.index());
            let in_window = match (&window, child.widget.get_parent_window()?) {
                (Some(window), Some(parent)) => parent.shares_object_with(window),
                _ => false,
            };
            let content = placed.content;
            let (x, y) = if in_window {
                let viewport = placed.viewport;
                (content.x() - viewport.x(), content.y() - viewport.y())
            } else {
                (content.x(), content.y())
            };
            child.widget.size_allocate(gdk_rectangle(x, y, content)?)?;
        }
        Ok(())
    }

    // Move the handle and slot windows; the handle shows (raised above the slot windows, as
    // gdk_window_show does) only while both panes are visible.
    fn configure_native(&self, layout: &PanedAllocation) -> Result<(), PanedError> {
        let Ok(windows) = self.native_windows() else {
            return Ok(());
        };
        let mapped = self.widget().get_mapped();
        let handle = match layout.handle {
            Some(handle) => Some(self.handle_area(handle)?),
            None => None,
        };
        let slots = [layout.first, layout.second];
        let task = async move {
            let place = |rect: PixelRect| {
                (
                    rect.x() as f64,
                    rect.y() as f64,
                    f64::from(rect.width().max(1)),
                    f64::from(rect.height().max(1)),
                )
            };
            match handle {
                Some(handle) => {
                    let (x, y, width, height) = place(handle);
                    windows[NATIVE_HANDLE]
                        .move_resize(x, y, width, height)
                        .await?;
                    if mapped && !windows[NATIVE_HANDLE].is_visible().await? {
                        windows[NATIVE_HANDLE].show().await?;
                    }
                }
                None if windows[NATIVE_HANDLE].is_visible().await? => {
                    windows[NATIVE_HANDLE].hide().await?;
                }
                None => {}
            }
            for (index, slot) in slots.into_iter().enumerate() {
                let window = &windows[NATIVE_FIRST + index];
                let Some(slot) = slot else {
                    continue;
                };
                let (x, y, width, height) = place(slot.viewport);
                window.move_resize(x, y, width, height).await?;
                if mapped && slot.child_visible != window.is_visible().await? {
                    if slot.child_visible {
                        window.show().await?;
                    } else {
                        window.hide().await?;
                    }
                }
            }
            Ok::<_, GdkWindowError>(())
        };
        let worker = self
            .native_window(NATIVE_HANDLE)
            .map(|window| window.native_display());
        if let Some(backend) = worker {
            let result = backend.worker().wait_native(task);
            result
                .map_err(GdkWindowError::Worker)
                .and_then(|configured| configured)
                .map_err(WidgetNativeError::from)?;
        }
        Ok(())
    }

    // Paint the separator gadget while both panes are shown, then windowless children clipped
    // to their pane viewports; children in realized slot windows paint through those windows.
    fn draw_class(&self, context: &crate::widget::WidgetDrawContext) -> Result<(), PanedError> {
        let allocation = self.widget().allocation();
        let own = self.widget().get_style_context().map_err(paint_error)?;
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            u32::try_from(allocation.width).unwrap_or(0),
            u32::try_from(allocation.height).unwrap_or(0),
        )
        .map_err(paint_error)?;
        let style = own.capture().map_err(paint_error)?.computed();
        paint_css_box(context, bounds, style)?;
        let handle = self.inner.pointer.borrow().handle;
        if let Some(handle) = handle {
            let style = self.handle_style().map_err(paint_error)?;
            paint_css_box(context, handle, style)?;
        }
        // Each realized pane has a registered child window. Use its target
        // and native origin when propagating the draw to windowless children.
        for slot in [PanedSlot::First, PanedSlot::Second] {
            if let Some(child) = self.child(slot) {
                crate::container::propagate_bin_draw(&self.widget(), &child.object, context)
                    .map_err(paint_error)?;
            }
        }
        Ok(())
    }

    // GTK installs a capture-phase touch pan gesture and a pointer drag gesture sharing the
    // same begin/update/end handlers.
    fn install_drag_gestures(&self) -> Result<(), PanedError> {
        let widget = self.widget();
        let orientation = match self.orientation() {
            WidgetLayoutAxis::Horizontal => crate::box_layout::BoxOrientation::Horizontal,
            WidgetLayoutAxis::Vertical => crate::box_layout::BoxOrientation::Vertical,
        };
        let pan = crate::gesture::GesturePan::new_with_orientation(&widget, orientation)
            .map_err(gesture_error)?
            .gesture();
        pan.set_touch_only(true);
        let drag = crate::gesture::GestureDrag::new(&widget)
            .map_err(gesture_error)?
            .gesture();
        for gesture in [&pan, &drag] {
            gesture
                .controller()
                .set_propagation_phase(crate::event_controller::PropagationPhase::Capture)
                .map_err(gesture_error)?;
            let (owner, weak) = (self.downgrade(), gesture.downgrade());
            gesture.connect_drag_begin(move |point| {
                if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                    owner.retain(owner.drag_begin(&gesture, *point));
                }
            });
            let (owner, weak) = (self.downgrade(), gesture.downgrade());
            gesture.connect_drag_update(move |offset| {
                if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                    owner.inner.pointer.borrow_mut().panning = true;
                    owner.retain(owner.track_drag(&gesture, *offset));
                }
            });
            let (owner, weak) = (self.downgrade(), gesture.downgrade());
            gesture.connect_drag_end(move |offset| {
                if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                    if !owner.inner.pointer.borrow().panning {
                        let denied = gesture.set_state(crate::gesture::EventSequenceState::Denied);
                        owner.retain(denied.map(|_| ()).map_err(gesture_error));
                    } else if gesture.get_last_event(gesture.get_current_sequence()).is_some_and(|event| {
                        use crate::gdk_event::GdkEventType;
                        matches!(event.get_event_type(), GdkEventType::ButtonRelease | GdkEventType::TouchEnd)
                    }) {
                        owner.retain(owner.track_drag(&gesture, *offset));
                    }
                }
            });
        }
        self.inner.pointer.borrow_mut().gestures = vec![pan, drag];
        Ok(())
    }

    // Claim presses on the handle window (or touches near the handle) and remember the
    // press offset inside it; every other sequence is denied.
    fn drag_begin(
        &self,
        gesture: &crate::gesture::Gesture,
        point: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), PanedError> {
        let event = gesture.get_last_event(gesture.get_current_sequence());
        let allocation = self.widget().allocation();
        {
            let mut pointer = self.inner.pointer.borrow_mut();
            pointer.panning = false;
            pointer.drag_root = None;
        }
        let Some(handle) = self.inner.pointer.borrow().handle else {
            gesture
                .set_state(crate::gesture::EventSequenceState::Denied)
                .map_err(gesture_error)?;
            return Ok(());
        };
        let is_touch = event.as_ref().is_some_and(|event| {
            event.get_event_type() == crate::gdk_event::GdkEventType::TouchBegin
                || event.get_source_device().is_some_and(|device| {
                    device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
                })
        });
        let horizontal = self.orientation() == WidgetLayoutAxis::Horizontal;
        let (start, origin, size) = if horizontal {
            (
                point.x as i32,
                handle.x() as i32 - allocation.x,
                handle.width(),
            )
        } else {
            (
                point.y as i32,
                handle.y() as i32 - allocation.y,
                handle.height(),
            )
        };
        let on_handle = match (
            self.get_handle_window(),
            event.as_ref().and_then(|event| event.get_window()),
        ) {
            (Some(window), Some(target)) => {
                target.native_id() == u64::from(window.native_window().id())
            }
            _ => {
                let area = self.handle_area(handle)?;
                let x = i64::from(allocation.x) + point.x as i64;
                let y = i64::from(allocation.y) + point.y as i64;
                x >= area.x() && x < area.right() && y >= area.y() && y < area.bottom()
            }
        };
        let size = i32::try_from(size).unwrap_or(i32::MAX);
        let near = start >= origin.saturating_sub(PANED_TOUCH_EXTRA_AREA)
            && start
                <= origin
                    .saturating_add(size)
                    .saturating_add(PANED_TOUCH_EXTRA_AREA);
        let state = if on_handle || (is_touch && near) {
            let mut pointer = self.inner.pointer.borrow_mut();
            pointer.drag_offset = start - origin;
            pointer.drag_root = event.as_ref().and_then(|event| event.get_root_coords());
            drop(pointer);
            crate::gesture::EventSequenceState::Claimed
        } else {
            crate::gesture::EventSequenceState::Denied
        };
        gesture.set_state(state).map_err(gesture_error)?;
        Ok(())
    }

    /// The drag offset in root coordinates: handle-window motion may predate the window's last
    /// move, and GDK's client-side windows translate it with the old position.
    fn root_offset(
        &self,
        gesture: &crate::gesture::Gesture,
    ) -> Option<crate::gdk_event::GdkEventPoint> {
        let start = self.inner.pointer.borrow().drag_root?;
        let root = gesture
            .get_last_event(gesture.get_current_sequence())?
            .get_root_coords()?;
        // GDK root coordinates use the shared desktop scale. A pane can be
        // on an output with a different backing scale.
        let window = self.get_handle_window()?;
        let ratio = window.get_scale_factor().physical_to_logical(1)
            / window.get_root_scale_factor().physical_to_logical(1);
        Some(crate::gdk_event::GdkEventPoint {
            x: (root.x - start.x) * ratio,
            y: (root.y - start.y) * ratio,
        })
    }

    /// GTK get_handle_area: the handle's border box, grown by HANDLE_EXTRA_SIZE on every side
    /// unless the handle is wide; not clamped to the pane, so it may reach past the allocation.
    fn handle_area(&self, handle: PixelRect) -> Result<PixelRect, PanedError> {
        if self.wide_handle() {
            return Ok(handle);
        }
        let grow = |extent: u32| {
            u32::try_from(i64::from(extent) + PANED_HANDLE_EXTRA_SIZE * 2)
                .map_err(|_| PanedError::Layout(PanedLayoutError::ArithmeticOverflow))
        };
        PixelRect::new(
            handle.x() - PANED_HANDLE_EXTRA_SIZE,
            handle.y() - PANED_HANDLE_EXTRA_SIZE,
            grow(handle.width())?,
            grow(handle.height())?,
        )
        .map_err(|_| PanedError::Layout(PanedLayoutError::ArithmeticOverflow))
    }

    fn track_drag(
        &self,
        gesture: &crate::gesture::Gesture,
        offset: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), PanedError> {
        let Some(start) = gesture.get_start_point() else {
            return Ok(());
        };
        let offset = self.root_offset(gesture).unwrap_or(offset);
        self.update_drag((start.x + offset.x) as i32, (start.y + offset.y) as i32)
    }

    /// GTK update_drag: widget-relative pointer to divider position, mirrored for RTL
    /// horizontal panes and clamped to the committed range.
    fn update_drag(&self, x: i32, y: i32) -> Result<(), PanedError> {
        let snapshot = self.snapshot();
        let horizontal = snapshot.orientation == WidgetLayoutAxis::Horizontal;
        let offset = self.inner.pointer.borrow().drag_offset;
        let position = if horizontal { x } else { y }.saturating_sub(offset);
        let size = if horizontal && self.widget().direction() == WidgetLayoutDirection::RightToLeft
        {
            let handle = i32::try_from(self.handle_request(WidgetLayoutAxis::Horizontal)?)
                .unwrap_or(i32::MAX);
            self.widget()
                .allocation()
                .width
                .saturating_sub(position)
                .saturating_sub(handle)
        } else {
            position
        };
        let size = size.clamp(
            snapshot.minimum_position,
            snapshot.maximum_position.max(snapshot.minimum_position),
        );
        // Keep just the latest target, including a reversal back to the original position.
        if let Some((_, target)) = &mut self.inner.pointer.borrow_mut().pending_drag {
            *target = size;
            return Ok(());
        }
        if size == snapshot.history.position {
            return Ok(());
        }
        let widget = self.widget();
        if widget.bound_frame_clock()?.is_none() {
            return self.set_position(size);
        }
        let weak = self.downgrade();
        let tick = widget.add_tick_callback(move |_| {
            let Some(owner) = weak.upgrade() else { return false };
            // Let the previous frame finish before changing its child surfaces.
            if owner.widget().native_paint_in_flight() {
                return true;
            }
            let pending = owner.inner.pointer.borrow_mut().pending_drag.take();
            if let Some((_, target)) = pending {
                if target != owner.position() {
                    owner.retain(owner.set_position(target));
                }
            }
            false
        })?;
        self.inner.pointer.borrow_mut().pending_drag = Some((tick, size));
        Ok(())
    }

    // Crossing the handle window toggles prelight unless a drag is active.
    fn crossing_handle(
        &self,
        event: &crate::gdk_event::GdkEvent,
        entered: bool,
    ) -> Result<(), PanedError> {
        let (Some(handle), Some(target)) = (self.get_handle_window(), event.get_window()) else {
            return Ok(());
        };
        if target.native_id() != u64::from(handle.native_window().id()) {
            return Ok(());
        }
        let dragging = self
            .inner
            .pointer
            .borrow()
            .gestures
            .iter()
            .any(|gesture| gesture.is_active());
        if dragging {
            return Ok(());
        }
        let changed =
            std::mem::replace(&mut self.inner.pointer.borrow_mut().prelit, entered) != entered;
        if changed {
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    /// Sensitive realized panes show the col-resize or row-resize cursor on the handle window.
    fn update_handle_cursor(&self) -> Result<(), PanedError> {
        let Some(window) = self.get_handle_window() else {
            return Ok(());
        };
        let cursor = if self.widget().is_effectively_sensitive() {
            let name = match self.orientation() {
                WidgetLayoutAxis::Horizontal => PANED_HORIZONTAL_CURSOR,
                WidgetLayoutAxis::Vertical => PANED_VERTICAL_CURSOR,
            };
            let theme = crate::gdk_desktop::GdkCursorTheme::default();
            let cursor =
                crate::gdk_desktop::GdkCursor::new_from_name(&window.get_display(), name, &theme)
                    .map_err(paint_error)?;
            Some(cursor)
        } else {
            None
        };
        let backend = window.native_display();
        let target = window.clone();
        backend
            .worker()
            .wait_native(async move { target.set_cursor(cursor.as_ref()).await })
            .map_err(GdkWindowError::Worker)
            .map_err(WidgetNativeError::from)?
            .map_err(WidgetNativeError::from)?;
        Ok(())
    }
}

// CSS gadget box: background color and linear-gradient image inside the margin, then a
// uniform border frame.
fn paint_css_box(
    context: &crate::widget::WidgetDrawContext,
    bounds: PixelRect,
    style: CssComputedStyle,
) -> Result<(), PanedError> {
    let margin = style.margin;
    let width = u32::try_from((i64::from(bounds.width()) - margin.horizontal()).max(0))
        .map_err(paint_error)?;
    let height = u32::try_from((i64::from(bounds.height()) - margin.vertical()).max(0))
        .map_err(paint_error)?;
    if width == 0 || height == 0 {
        return Ok(());
    }
    let area = PixelRect::new(
        bounds.x() + i64::from(margin.left),
        bounds.y() + i64::from(margin.top),
        width,
        height,
    )
    .map_err(paint_error)?;
    crate::css_paint::paint_css_box(&style, context, area).map_err(paint_error)
}

fn paint_error(error: impl fmt::Display) -> PanedError {
    PanedError::Paint(error.to_string())
}

fn gesture_error(error: crate::event_controller::ControllerError) -> PanedError {
    PanedError::Paint(error.to_string())
}

fn gdk_rectangle(x: i64, y: i64, rect: PixelRect) -> Result<GdkRectangle, PanedError> {
    let narrow = |value: i64| {
        i32::try_from(value).map_err(|_| PanedError::Layout(PanedLayoutError::ArithmeticOverflow))
    };
    Ok(GdkRectangle {
        x: narrow(x)?,
        y: narrow(y)?,
        width: narrow(i64::from(rect.width()))?,
        height: narrow(i64::from(rect.height()))?,
    })
}

impl crate::widget_object::WidgetObject for Paned {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_paned_add: the first empty slot with its default packing; a full pane refuses.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        let added = if self.child(PanedSlot::First).is_none() {
            self.add_first(child.clone())
        } else if self.child(PanedSlot::Second).is_none() {
            self.add_second(child.clone())
        } else {
            Err(PanedError::OccupiedSlot)
        };
        added
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let id = [PanedSlot::First, PanedSlot::Second]
            .into_iter()
            .filter_map(|slot| self.child(slot))
            .find(|entry| entry.widget.shares_state_with(&target))
            .map(|entry| entry.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        let children = state.snapshot.children.iter().flatten();
        crate::widget_object::collect_show_all_children(children.map(|child| &child.object))
    }
}

// Realized panes in GTK's in-order traversal: first child, the pane, then second child.
fn collect_panes(body: &OwnedWidget, panes: &mut Vec<Paned>) -> Result<(), PanedError> {
    let widget = body.widget_state();
    if widget.is_destroyed() || !widget.get_realized() {
        return Ok(());
    }
    let Some(paned) = body.downcast_ref::<Paned>() else {
        for child in body.all_children()? {
            collect_panes(&child, panes)?;
        }
        return Ok(());
    };
    let snapshot = paned.snapshot();
    if let Some(child) = &snapshot.children[PanedSlot::First.index()] {
        collect_panes(&child.object, panes)?;
    }
    panes.push(paned.clone());
    if let Some(child) = &snapshot.children[PanedSlot::Second.index()] {
        collect_panes(&child.object, panes)?;
    }
    Ok(())
}

#[cfg(test)]
mod drag_tests {
    use super::*;
    use crate::frame_pacing::GdkFrameClock;

    #[test]
    fn drag_commits_the_latest_position_once_per_frame() {
        for pane in [Paned::horizontal(), Paned::vertical()] {
            let clock = GdkFrameClock::with_source(|| 0);
            pane.widget().show().unwrap();
            pane.widget().attach_frame_clock(&clock, None).unwrap();
            pane.set_position(30).unwrap();
            pane.inner.pointer.borrow_mut().drag_offset = 3;
            for n in 34..=83 {
                pane.update_drag(n, n).unwrap();
            }
            assert_eq!(pane.position(), 30);
            clock.drive_at(clock.next_wakeup_us().unwrap()).unwrap();
            assert_eq!(pane.position(), 80);
            assert!(pane.inner.pointer.borrow().pending_drag.is_none());
            pane.update_drag(100, 100).unwrap();
            pane.update_drag(83, 83).unwrap();
            clock.drive_at(clock.next_wakeup_us().unwrap()).unwrap();
            assert_eq!(pane.position(), 80);
        }
    }
}
