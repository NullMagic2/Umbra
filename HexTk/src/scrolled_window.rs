//! Module: hex_toolkit.scrolled_window
//! Purpose: Compose scrolling content, scrollbar bodies, their layout, painting and windows.
//! Created: 2026-10-06
//! Architecture: The owner holds one bin child (a Scrollable added directly or other content in
//! an added Viewport) and two Scrollbars sharing the axes. Its class measures, allocates and paints
//! like GTK's gadget in its own native window; overlay indicator windows host the scrollbars.
//! Touch, smooth and wheel scrolling move the axes; frame ticks run inertial/spring motion and
//! indicators fade, conceal and hover through runtime timers and a capture controller.
//! Provenance: GTK 3.24.52 gtkscrolledwindow.c, gtksizerequest.c, gtkwidget.c, GTK team, Peter
//! Mattis, Spencer Kimball and Josh MacDonald, LGPL-2.0-or-later; independent Rust translation.

use crate::adjustment::{Adjustment, AdjustmentAnimationError, AdjustmentError};
use crate::box_layout::BoxOrientation;
use crate::container::{Container, ContainerClass, ContainerError, CssBoxExtents};
use crate::event_controller::{ControllerError, PropagationPhase};
use crate::widget_layout::FrameShadowType;
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::GdkWindow;
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::gesture::{EventSequenceState, Gesture};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT};
use crate::range::{RangeAction, RangeTextDirection};
use crate::scrollbar::{Scrollbar, ScrollbarChangeKind, ScrollbarError};
use crate::signal::{HandlerId, Signal};
use crate::viewport::{Viewport, ViewportAllocation, ViewportError, ViewportScrollPolicy};
use crate::widget::{
    WidgetChange, WidgetClassError, WidgetError, WidgetFocusDirection, WidgetNativeError,
    WidgetState,
};
use crate::widget_box::WidgetBox;
use crate::widget_layout::{
    UNSET_WIDGET_SIZE_REQUEST, WidgetAxisAllocation, WidgetAxisSize, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::widget_paint::WidgetPaintPadding;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// GTK's raw retry counter threshold before a forced both-scrollbars allocation.
pub const SCROLLED_WINDOW_VISIBILITY_RETRY_THRESHOLD: usize = 3;
/// GTK floors a view dimension to one after removing visible scrollbars.
pub const MIN_SCROLLED_WINDOW_VIEW_EXTENT: u32 = 1;
/// Signed source representation for an unset content size limit.
pub const UNSET_SCROLLED_WINDOW_CONTENT_SIZE: i32 = -1;
/// Maximum kinetic overshoot beyond either adjustment edge, in logical units.
pub const SCROLLED_WINDOW_OVERSHOOT_DISTANCE: f64 = 100.0;
/// GtkScrolledWindow style property: pixels between the scrollbars and the content (GTK 3).
pub const SCROLLED_WINDOW_SCROLLBAR_SPACING_PROPERTY: &str = "scrollbar-spacing";
pub const DEFAULT_SCROLLED_WINDOW_SCROLLBAR_SPACING: u32 = 3;
/// Depth of the undershoot marks painted along edges with clipped content.
const UNDERSHOOT_SIZE: u32 = 40;
const SCROLLED_WINDOW_FRAME_CLASS: &str = "frame";
const JUNCTION_NODE: &str = "junction";
const UNDERSHOOT_NODE: &str = "undershoot";
const OVERSHOOT_NODE: &str = "overshoot";
const LEFT_CLASS: &str = "left";
const RIGHT_CLASS: &str = "right";
const TOP_CLASS: &str = "top";
const BOTTOM_CLASS: &str = "bottom";
const OVERLAY_SCROLLING_ENVIRONMENT: &str = "GTK_OVERLAY_SCROLLING";
const OVERLAY_SCROLLING_DISABLED_VALUE: &str = "0";
const SCROLLED_WINDOW_ANIMATION_DURATION_MS: u32 = 200;
const SCROLLED_WINDOW_ANIMATION_SETTING: &str = "gtk-enable-animations";
const DEFAULT_SCROLLED_WINDOW_ANIMATIONS: bool = true;
const SCROLLED_WINDOW_DECELERATION_FRICTION: f64 = 4.0;
const SCROLLED_WINDOW_OVERSHOOT_FRICTION: f64 = 20.0;
const KINETIC_MICROSECONDS_PER_SECOND: f64 = 1_000_000.0;
const KINETIC_REST_VELOCITY: f64 = 1.0;
const KINETIC_REST_DISTANCE: f64 = 0.1;
const SCROLLED_WINDOW_DRAG_THRESHOLD: f64 = crate::gesture::DEFAULT_GESTURE_DISTANCE;
/// GTK overlay indicator timing: inactivity before fading, conceal poll and fade length.
const INDICATOR_FADE_OUT_DELAY: std::time::Duration = std::time::Duration::from_millis(2000);
const INDICATOR_FADE_OUT_TIME_MS: u64 = 500;
const INDICATOR_FADE_OUT_DURATION_US: f64 = 1_000_000.0;
const INDICATOR_HOVER_DELAY_MS: u64 = 30;
/// Pointer distance from an indicator that arms (close) or keeps (far) its hover state.
const INDICATOR_CLOSE_DISTANCE: i64 = 5;
const INDICATOR_FAR_DISTANCE: i64 = 10;
const OVERLAY_INDICATOR_CLASS: &str = "overlay-indicator";
const INDICATOR_HOVERING_CLASS: &str = "hovering";
/// Smooth-scroll history window and the delay before an overshoot springs back.
const SCROLL_CAPTURE_THRESHOLD_MS: u32 = 150;
const SCROLL_DECELERATION_DELAY_MS: u64 = 50;
const SCROLL_MILLISECONDS_PER_SECOND: f64 = 1000.0;
/// GTK's smooth and wheel scroll unit of a scrollbar: min(page^(2/3), page/2).
const SCROLL_UNIT_EXPONENT: f64 = 2.0 / 3.0;
const SCROLL_UNIT_PAGE_DIVISOR: f64 = 2.0;
const SCROLL_SHIFT_MASK: u32 = 1;

/// Events the owner window selects for the scroll, gesture and indicator handlers.
fn scrolled_window_events() -> GdkEventMask {
    [
        GdkEventMask::EXPOSURE,
        GdkEventMask::VISIBILITY_NOTIFY,
        GdkEventMask::BUTTON_PRESS,
        GdkEventMask::BUTTON_RELEASE,
        GdkEventMask::BUTTON_MOTION,
        GdkEventMask::POINTER_MOTION,
        GdkEventMask::ENTER_NOTIFY,
        GdkEventMask::LEAVE_NOTIFY,
        GdkEventMask::SCROLL,
        GdkEventMask::SMOOTH_SCROLL,
    ]
    .into_iter()
    .fold(GdkEventMask::EXPOSURE, GdkEventMask::union)
}

/// Source policy for one scrollbar/scroll axis. Never hides the scrollbar and rejects user
/// scrolling; External hides it but still admits scrolling.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScrolledWindowPolicy {
    Always,
    #[default]
    Automatic,
    Never,
    External,
}

impl ScrolledWindowPolicy {
    fn may_be_visible(self) -> bool {
        matches!(self, Self::Always | Self::Automatic)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScrolledWindowPolicies {
    pub horizontal: ScrolledWindowPolicy,
    pub vertical: ScrolledWindowPolicy,
}

/// Source content corner relative to the scrollbars; horizontal side resolves RTL.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ScrolledWindowPlacement {
    #[default]
    TopLeft,
    TopRight,
    BottomLeft,
    BottomRight,
}

impl ScrolledWindowPlacement {
    fn content_right(self) -> bool {
        matches!(self, Self::TopRight | Self::BottomRight)
    }

    fn content_bottom(self) -> bool {
        matches!(self, Self::BottomLeft | Self::BottomRight)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrolledWindowEdge {
    Left,
    Right,
    Top,
    Bottom,
}

/// Content size policy for one axis: None (GTK's -1) is unset and the maximum caps the request;
/// GTK stores any negative limit as written (stored) and treats it as unset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrolledWindowAxisSizing {
    minimum: Option<u32>,
    maximum: Option<u32>,
    propagate_natural: bool,
    stored: [i32; 2],
}

impl Default for ScrolledWindowAxisSizing {
    fn default() -> Self {
        Self {
            minimum: None,
            maximum: None,
            propagate_natural: false,
            stored: [UNSET_SCROLLED_WINDOW_CONTENT_SIZE; 2],
        }
    }
}

impl ScrolledWindowAxisSizing {
    /// Reject out-of-range or inverted limits; zero is a valid limit.
    pub fn new(
        minimum: Option<u32>,
        maximum: Option<u32>,
        propagate_natural: bool,
    ) -> Result<Self, ScrolledWindowError> {
        let too_large = |value: Option<u32>| value.is_some_and(|value| value > MAX_PIXEL_COUNT);
        let inverted = minimum
            .zip(maximum)
            .is_some_and(|(minimum, maximum)| minimum > maximum);
        if too_large(minimum) || too_large(maximum) || inverted {
            return Err(ScrolledWindowError::InvalidSizing);
        }
        Ok(Self {
            minimum,
            maximum,
            propagate_natural,
            stored: [signed_size(minimum), signed_size(maximum)],
        })
    }

    /// The minimum and maximum as written (GTK's -1 or any negative value when unset).
    pub const fn stored(self) -> [i32; 2] {
        self.stored
    }

    pub const fn minimum(self) -> Option<u32> {
        self.minimum
    }

    pub const fn maximum(self) -> Option<u32> {
        self.maximum
    }

    pub const fn propagate_natural(self) -> bool {
        self.propagate_natural
    }
}

/// Owned composition slot: the bin child or one of the internal scrollbars.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrolledWindowBody {
    Child,
    HorizontalScrollbar,
    VerticalScrollbar,
}

const SCROLLBAR_BODIES: [ScrolledWindowBody; 2] = [
    ScrolledWindowBody::HorizontalScrollbar,
    ScrolledWindowBody::VerticalScrollbar,
];

/// Actual scrollbar display decision, independent of public widget visibility.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ScrolledWindowVisibility {
    pub horizontal: bool,
    pub vertical: bool,
}

/// Class geometry in owner-window coordinates: CSS content box, child slot, inner area without
/// the scrollable border, scrollbar slots, junction and the added Viewport's geometry.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScrolledWindowAllocation {
    pub bounds: PixelRect,
    pub viewport_slot: PixelRect,
    pub inner: PixelRect,
    pub viewport: Option<ViewportAllocation>,
    pub horizontal_scrollbar: Option<PixelRect>,
    pub vertical_scrollbar: Option<PixelRect>,
    pub junction: Option<PixelRect>,
    pub visibility: ScrolledWindowVisibility,
    pub use_overlay_indicators: bool,
}

/// Internal body observation category.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrolledWindowInternalChange {
    /// Numeric source changed emission, including unchanged manual configuration.
    Parameters,
    Value,
    /// A body replaced its adjustment.
    Source,
    /// Numeric, style, direction or base policy changed.
    Policy,
    Child,
    Allocated,
}

/// Reason delivered by the changed signal; native property notifications are separate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrolledWindowChangeKind {
    Policy,
    OverlayScrolling,
    Placement,
    Direction,
    Sizing(WidgetLayoutAxis),
    Shadow,
    /// The owner widget's base state changed.
    Base,
    Internal {
        body: ScrolledWindowBody,
        kind: ScrolledWindowInternalChange,
    },
    Axes,
    Allocated,
}

#[derive(Debug)]
pub enum ScrolledWindowError {
    Style(Box<crate::widget::WidgetStyleError>),
    Widget(WidgetError),
    Parent(crate::widget::WidgetParentError),
    Adjustment(AdjustmentError),
    Animation(AdjustmentAnimationError),
    Native(WidgetNativeError),
    Viewport(ViewportError),
    Scrollbar(ScrollbarError),
    Container(Box<ContainerError>),
    Controller(ControllerError),
    Geometry(GeometryError),
    Layout(WidgetLayoutError),
    Request(LayoutError),
    Class(Box<WidgetClassError>),
    /// A Scrollable child refused an adjustment.
    Scrollable(Box<dyn std::error::Error>),
    /// Content limits exceed the finite domain or minimum exceeds maximum.
    InvalidSizing,
    ArithmeticOverflow,
    /// No committed allocation is available for this operation.
    AllocationRequired,
    /// The axis policy or current visibility does not admit scrolling.
    AxisUnavailable,
    InvalidProperty,
    /// A scroll delta or position is not finite.
    InvalidValue,
    /// The widget is not this owner's bin child or that child's Viewport content.
    NotChild,
    /// A scroll context's owner or bin body was reparented (even back), replaced or destroyed.
    StaleContext(crate::widget_object::WidgetAncestryError),
}

impl fmt::Display for ScrolledWindowError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "scrolled window error: {self:?}")
    }
}

impl std::error::Error for ScrolledWindowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Style(error) => Some(error.as_ref()),
            Self::Animation(error) => Some(error),
            Self::Native(error) => Some(error),
            Self::Container(error) => Some(error.as_ref()),
            Self::Class(error) => Some(error.as_ref()),
            Self::Scrollable(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<AdjustmentAnimationError> for ScrolledWindowError {
    fn from(error: AdjustmentAnimationError) -> Self {
        Self::Animation(error)
    }
}

impl From<WidgetError> for ScrolledWindowError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<crate::widget::WidgetParentError> for ScrolledWindowError {
    fn from(value: crate::widget::WidgetParentError) -> Self {
        Self::Parent(value)
    }
}

impl From<AdjustmentError> for ScrolledWindowError {
    fn from(value: AdjustmentError) -> Self {
        Self::Adjustment(value)
    }
}

impl From<ViewportError> for ScrolledWindowError {
    fn from(value: ViewportError) -> Self {
        Self::Viewport(value)
    }
}

impl From<ScrollbarError> for ScrolledWindowError {
    fn from(value: ScrollbarError) -> Self {
        Self::Scrollbar(value)
    }
}

impl From<ControllerError> for ScrolledWindowError {
    fn from(value: ControllerError) -> Self {
        Self::Controller(value)
    }
}

impl From<GeometryError> for ScrolledWindowError {
    fn from(value: GeometryError) -> Self {
        Self::Geometry(value)
    }
}

impl From<WidgetLayoutError> for ScrolledWindowError {
    fn from(value: WidgetLayoutError) -> Self {
        Self::Layout(value)
    }
}

impl From<LayoutError> for ScrolledWindowError {
    fn from(value: LayoutError) -> Self {
        Self::Request(value)
    }
}

impl From<WidgetClassError> for ScrolledWindowError {
    fn from(value: WidgetClassError) -> Self {
        Self::Class(Box::new(value))
    }
}

impl From<WidgetNativeError> for ScrolledWindowError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(value)
    }
}

impl From<ContainerError> for ScrolledWindowError {
    fn from(value: ContainerError) -> Self {
        Self::Container(Box::new(value))
    }
}

/// Local policy; geometry is invalidated by every change except value and allocation events.
#[derive(Clone, Copy)]
struct State {
    policies: ScrolledWindowPolicies,
    overlay_scrolling: bool,
    placement: ScrolledWindowPlacement,
    direction: WidgetLayoutDirection,
    horizontal_sizing: ScrolledWindowAxisSizing,
    vertical_sizing: ScrolledWindowAxisSizing,
    shadow: FrameShadowType,
    allocation: Option<ScrolledWindowAllocation>,
}

impl State {
    fn sizing(&self, axis: WidgetLayoutAxis) -> ScrolledWindowAxisSizing {
        match axis {
            WidgetLayoutAxis::Horizontal => self.horizontal_sizing,
            WidgetLayoutAxis::Vertical => self.vertical_sizing,
        }
    }

    fn policy(&self, axis: WidgetLayoutAxis) -> ScrolledWindowPolicy {
        match axis {
            WidgetLayoutAxis::Horizontal => self.policies.horizontal,
            WidgetLayoutAxis::Vertical => self.policies.vertical,
        }
    }

    /// Whether the content sits on the physical right, after RTL mirroring.
    fn content_right(&self) -> bool {
        self.placement.content_right() != (self.direction == WidgetLayoutDirection::RightToLeft)
    }
}

/// The bin child: a Scrollable added directly, or ordinary content inside the Viewport that
/// add created for it (GTK auto_added_viewport). The handler detaches it when destroyed.
struct BinChild {
    widget: OwnedWidget,
    auto_viewport: Option<Viewport>,
    handler: HandlerId,
    /// Observer of a Viewport bin's axis replacements, for the connection-fault latch.
    source: Option<(crate::viewport::WeakViewport, HandlerId)>,
}

// Overlay indicator windows (horizontal, vertical) inside the owner window; dropping a
// realization queues their retirement.
struct ScrolledNative {
    indicators: Vec<GdkWindow>,
}

impl Drop for ScrolledNative {
    fn drop(&mut self) {
        for window in &self.indicators {
            let _ = window.destroy_queued();
        }
    }
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    container: RefCell<Option<Container>>,
    child: RefCell<Option<BinChild>>,
    /// Latched per axis (horizontal, vertical) when the bin child's scroll source was replaced
    /// with an adjustment other than this owner's; only a complete reattachment clears it.
    connection_fault: Cell<[bool; 2]>,
    /// Set while this owner itself assigns the bin child's adjustments.
    composing: Cell<bool>,
    scrollbars: [Scrollbar; 2],
    class: Rc<dyn ScrolledWindowClass>,
    state: RefCell<State>,
    scroll_visibility: Cell<ScrolledWindowVisibility>,
    animation_clock: RefCell<Option<crate::frame_pacing::GdkFrameClock>>,
    changed: Signal<ScrolledWindowChangeKind>,
    property_changed: Signal<ScrolledWindowPropertyChange>,
    edge_reached: Signal<ScrolledWindowEdge>,
    scroll_requested: Signal<ScrolledWindowScrollRequest, bool>,
    scroll_after: Signal<ScrolledWindowScrollRequest, bool>,
    scroll_emissions: RefCell<Vec<Rc<Cell<bool>>>>,
    focus_requested: Signal<WidgetFocusDirection>,
    focus_after: Signal<WidgetFocusDirection>,
    focus_emissions: RefCell<Vec<Rc<Cell<bool>>>>,
    focus_out: Cell<bool>,
    kinetic: KineticState,
    use_indicators: Cell<bool>,
    indicators: [RefCell<Indicator>; 2],
    settings_watch: RefCell<Option<(crate::settings::Settings, HandlerId)>>,
    native: RefCell<Option<ScrolledNative>>,
    class_error: RefCell<Option<ScrolledWindowError>>,
}

impl Inner {
    fn scrollbar_widget(&self, body: ScrolledWindowBody) -> WidgetState {
        match body {
            ScrolledWindowBody::VerticalScrollbar => self.scrollbars[1].widget(),
            _ => self.scrollbars[0].widget(),
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(tick) = self.kinetic.tick.take() {
            self.widget.remove_tick_callback(tick);
        }
        for (indicator, scrollbar) in self.indicators.iter_mut().zip(&self.scrollbars) {
            if let Some(tick) = indicator.get_mut().tick.take() {
                scrollbar.widget().remove_tick_callback(tick);
            }
        }
        if let Some((settings, handler)) = self.settings_watch.get_mut().take() {
            settings.disconnect(handler);
        }
        for body in SCROLLBAR_BODIES {
            self.scrollbar_widget(body)
                .release_container_parent(self.owner);
        }
        if let Some(child) = self.child.get_mut().take() {
            let widget = child.widget.widget_state();
            widget.disconnect_changed(child.handler);
            widget.release_container_parent(self.owner);
        }
    }
}

/// Owns the bin child and two Scrollbars sharing the horizontal and vertical adjustments.
/// Destroying the owner destroys the child and the scrollbars.
#[derive(Clone)]
pub struct ScrolledWindow {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakScrolledWindow {
    inner: Weak<Inner>,
}

impl WeakScrolledWindow {
    pub fn upgrade(&self) -> Option<ScrolledWindow> {
        self.inner.upgrade().map(|inner| ScrolledWindow { inner })
    }
}

impl WidgetObject for ScrolledWindow {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.child().into_iter().collect())
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.internal_children())
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child.clone())
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        match self.remove(child) {
            Err(ScrolledWindowError::NotChild) => {
                Err(crate::widget_object::WidgetChildRemovalError::NotChild)
            }
            result => result.map_err(crate::widget_object::WidgetChildRemovalError::class),
        }
    }
}

/// Run one forwarding callback on a live owner.
fn with_owner(weak: &WeakScrolledWindow, action: impl FnOnce(&ScrolledWindow)) {
    if let Some(owner) = weak.upgrade() {
        action(&owner);
    }
}

impl ScrolledWindow {
    /// gtk_scrolled_window_new(NULL, NULL): fresh zero adjustments for both axes.
    pub fn new() -> Result<Self, ScrolledWindowError> {
        Self::new_with_adjustments(None, None)
    }

    /// gtk_scrolled_window_new: given or zero adjustments back both scrollbars and any child;
    /// Automatic policies, no shadow, TopLeft, overlay/kinetic on, can-focus, own window.
    pub fn new_with_adjustments(
        hadjustment: Option<Adjustment>,
        vadjustment: Option<Adjustment>,
    ) -> Result<Self, ScrolledWindowError> {
        Self::build(
            Rc::new(DefaultScrolledWindowClass),
            [hadjustment, vadjustment],
        )
    }

    pub fn with_class(class: Rc<dyn ScrolledWindowClass>) -> Result<Self, ScrolledWindowError> {
        Self::build(class, [None, None])
    }

    fn build(
        class: Rc<dyn ScrolledWindowClass>,
        adjustments: [Option<Adjustment>; 2],
    ) -> Result<Self, ScrolledWindowError> {
        let [horizontal, vertical] = adjustments.map(|given| given.map_or_else(zero_axis, Ok));
        let scrollbars = [
            Scrollbar::new(BoxOrientation::Horizontal, Some(horizontal?))?,
            Scrollbar::new(BoxOrientation::Vertical, Some(vertical?))?,
        ];
        let owner = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(
                    Rc::new(ScrolledWindowWidgetClass(weak.clone())),
                    "GtkScrolledWindow",
                    "scrolledwindow",
                ),
                container: RefCell::new(None),
                child: RefCell::new(None),
                connection_fault: Cell::new([false; 2]),
                composing: Cell::new(false),
                scrollbars,
                class,
                state: RefCell::new(State {
                    policies: ScrolledWindowPolicies::default(),
                    overlay_scrolling: true,
                    placement: ScrolledWindowPlacement::TopLeft,
                    direction: WidgetLayoutDirection::LeftToRight,
                    horizontal_sizing: ScrolledWindowAxisSizing::default(),
                    vertical_sizing: ScrolledWindowAxisSizing::default(),
                    shadow: FrameShadowType::None,
                    allocation: None,
                }),
                scroll_visibility: Cell::new(ScrolledWindowVisibility::default()),
                animation_clock: RefCell::new(None),
                changed: Signal::new(),
                property_changed: Signal::new(),
                edge_reached: Signal::new(),
                scroll_requested: Signal::new(),
                scroll_after: Signal::new(),
                scroll_emissions: RefCell::new(Vec::new()),
                focus_requested: Signal::new(),
                focus_after: Signal::new(),
                focus_emissions: RefCell::new(Vec::new()),
                focus_out: Cell::new(false),
                kinetic: KineticState::default(),
                use_indicators: Cell::new(false),
                indicators: Default::default(),
                settings_watch: RefCell::new(None),
                native: RefCell::new(None),
                class_error: RefCell::new(None),
            }),
        };
        owner.widget().set_has_window(true)?;
        let body = WidgetBox::with_widget(owner.widget(), BoxOrientation::Vertical, 0);
        let metadata = crate::container::ContainerClassMetadata::new(None, None, None);
        metadata.handle_border_width()?;
        let component = Container::component_for_body_with_metadata(
            &body,
            Rc::new(ScrolledContainerClass(Rc::downgrade(&owner.inner))),
            Rc::downgrade(&owner.inner),
            metadata,
        )?;
        owner.inner.container.replace(Some(component));
        owner.widget().set_can_focus(true)?;
        owner.claim_scrollbars()?;
        let body_source = owner.downgrade();
        owner
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))?;
        owner.connect_bodies()?;
        owner.update_scrollbar_positions()?;
        // GTK runs the captured-event handler after the capture-phase gestures; the newest
        // controller runs first, so the indicator observer is attached before them.
        let capture = crate::event_controller::EventController::with_class(
            &owner.widget(),
            Rc::new(IndicatorCapture(owner.downgrade())),
        )?;
        capture.set_propagation_phase(PropagationPhase::Capture)?;
        owner.install_kinetic_gestures()?;
        owner.update_use_indicators();
        Ok(owner)
    }

    /// Parent the scrollbars; they start child-invisible until allocation.
    fn claim_scrollbars(&self) -> Result<(), ScrolledWindowError> {
        for body in SCROLLBAR_BODIES {
            let widget = self.inner.scrollbar_widget(body);
            let transition = widget.prepare_parent_transition(Some(&self.inner.widget))?;
            widget.claim_container_parent(self.inner.owner, &self.inner.widget)?;
            transition.publish_now()?;
            widget.set_visible(true)?;
            let change = widget.commit_child_visible_for_parent(self.inner.owner, false)?;
            if let Some(change) = change {
                widget.emit_child_visible_change(change);
            }
        }
        Ok(())
    }

    fn connect_bodies(&self) -> Result<(), ScrolledWindowError> {
        for (index, body) in SCROLLBAR_BODIES.iter().copied().enumerate() {
            let weak = self.downgrade();
            self.inner.scrollbars[index].connect_changed(move |change| {
                let kind = match change {
                    ScrollbarChangeKind::Parameters => ScrolledWindowInternalChange::Parameters,
                    ScrollbarChangeKind::Value => ScrolledWindowInternalChange::Value,
                    ScrollbarChangeKind::Source => ScrolledWindowInternalChange::Source,
                    _ => ScrolledWindowInternalChange::Policy,
                };
                with_owner(&weak, |owner| {
                    if kind == ScrolledWindowInternalChange::Value {
                        owner.maybe_emit_edge_reached(index);
                        owner.indicator_value_changed(index);
                    }
                    owner.internal_changed(body, kind);
                });
            });
            let weak = self.downgrade();
            self.inner
                .scrollbar_widget(body)
                .connect_changed(move |change| {
                    if matches!(change, WidgetChange::Destroyed) {
                        with_owner(&weak, |owner| owner.inner.widget.destroy());
                    }
                })?;
        }
        let weak = self.downgrade();
        self.inner.widget.connect_changed(move |change| {
            with_owner(&weak, |owner| {
                owner.cancel_kinetic_activity();
                if matches!(change, WidgetChange::Destroyed) {
                    owner.destroy_bodies();
                } else {
                    owner.update(ScrolledWindowChangeKind::Base, |_| true);
                }
            });
        })?;
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn as_container(&self) -> Container {
        self.inner
            .container
            .borrow()
            .as_ref()
            .expect("scrolled window container component")
            .with_concrete_owner(self.inner.clone())
    }

    pub fn downgrade(&self) -> WeakScrolledWindow {
        WeakScrolledWindow {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// The bin child (gtk_bin_get_child): a Scrollable, or the Viewport add created.
    pub fn child(&self) -> Option<OwnedWidget> {
        let child = self.inner.child.borrow();
        child.as_ref().map(|child| child.widget.clone())
    }

    /// The bin child when it is a Viewport, created by add or added directly.
    pub fn viewport(&self) -> Option<Viewport> {
        let child = self.inner.child.borrow();
        let child = child.as_ref()?;
        child
            .auto_viewport
            .clone()
            .or_else(|| child.widget.downcast_ref::<Viewport>().cloned())
    }

    pub fn hscrollbar(&self) -> Scrollbar {
        self.inner.scrollbars[0].clone()
    }

    pub fn vscrollbar(&self) -> Scrollbar {
        self.inner.scrollbars[1].clone()
    }

    pub fn hadjustment(&self) -> Adjustment {
        self.inner.scrollbars[0].adjustment()
    }

    pub fn vadjustment(&self) -> Adjustment {
        self.inner.scrollbars[1].adjustment()
    }

    fn axis(&self, index: usize) -> Adjustment {
        self.inner.scrollbars[index].adjustment()
    }

    /// GTK forall order: the bin child, then the vertical and horizontal scrollbars.
    fn internal_children(&self) -> Vec<OwnedWidget> {
        let [horizontal, vertical] = &self.inner.scrollbars;
        let mut children: Vec<_> = self.child().into_iter().collect();
        children.push(OwnedWidget::new(vertical.clone()));
        children.push(OwnedWidget::new(horizontal.clone()));
        children
    }

    fn state(&self) -> State {
        *self.inner.state.borrow()
    }

    pub fn policies(&self) -> ScrolledWindowPolicies {
        self.state().policies
    }

    pub fn placement(&self) -> ScrolledWindowPlacement {
        self.state().placement
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.state().direction
    }

    pub fn shadow_type(&self) -> FrameShadowType {
        self.state().shadow
    }

    pub fn sizing(&self, axis: WidgetLayoutAxis) -> ScrolledWindowAxisSizing {
        self.state().sizing(axis)
    }

    /// Source -1/value representations of the content size limits.
    pub fn min_content_width(&self) -> i32 {
        self.state().horizontal_sizing.stored[0]
    }

    pub fn min_content_height(&self) -> i32 {
        self.state().vertical_sizing.stored[0]
    }

    pub fn max_content_width(&self) -> i32 {
        self.state().horizontal_sizing.stored[1]
    }

    pub fn max_content_height(&self) -> i32 {
        self.state().vertical_sizing.stored[1]
    }

    pub fn propagate_natural_width(&self) -> bool {
        self.state().horizontal_sizing.propagate_natural
    }

    pub fn propagate_natural_height(&self) -> bool {
        self.state().vertical_sizing.propagate_natural
    }

    /// Apply an edit; when it reports a change, invalidate geometry (except value and allocation
    /// events), emit the changed signal and property notifications. Returns whether it changed.
    fn update(
        &self,
        kind: ScrolledWindowChangeKind,
        edit: impl FnOnce(&mut State) -> bool,
    ) -> bool {
        // Terminal destroy: a destroyed window keeps its last state and notifies nothing.
        if self.inner.widget.is_destroyed() {
            return false;
        }
        let (before, after) = {
            let mut state = self.inner.state.borrow_mut();
            let before = *state;
            if !edit(&mut state) {
                return false;
            }
            let keeps_geometry = match kind {
                ScrolledWindowChangeKind::Allocated => true,
                ScrolledWindowChangeKind::Internal { kind, .. } => {
                    kind == ScrolledWindowInternalChange::Value
                }
                _ => false,
            };
            if !keeps_geometry {
                state.allocation = None;
            }
            (before, *state)
        };
        self.inner.changed.emit(&kind);
        self.notify_properties(&before, &after);
        true
    }

    fn set_scroll_visibility(&self, index: usize, visible: bool) {
        let before = self.inner.scroll_visibility.get();
        let mut after = before;
        if index == 0 {
            after.horizontal = visible;
        } else {
            after.vertical = visible;
        }
        self.inner.scroll_visibility.set(after);
        if before != after {
            // A destroyed owner has nothing to resize.
            let _ = self.widget().queue_resize();
        }
    }

    /// GTK adjustment_changed: an Automatic scrollbar shows while the axis range exceeds its
    /// page; a change queues a resize.
    fn adjustment_changed(&self, index: usize) {
        let axis = if index == 0 {
            WidgetLayoutAxis::Horizontal
        } else {
            WidgetLayoutAxis::Vertical
        };
        if self.state().policy(axis) == ScrolledWindowPolicy::Automatic {
            let numbers = self.axis(index).snapshot();
            self.set_scroll_visibility(index, numbers.upper - numbers.lower > numbers.page_size);
        }
    }

    fn internal_changed(&self, body: ScrolledWindowBody, kind: ScrolledWindowInternalChange) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        if kind == ScrolledWindowInternalChange::Parameters && body != ScrolledWindowBody::Child {
            self.adjustment_changed(usize::from(body == ScrolledWindowBody::VerticalScrollbar));
        }
        let kinetic = &self.inner.kinetic;
        let idle = kinetic.drag.borrow().is_none() && kinetic.animation.borrow().is_none();
        if kind != ScrolledWindowInternalChange::Value {
            self.cancel_kinetic_activity();
        }
        if kind != ScrolledWindowInternalChange::Value || idle {
            kinetic
                .positions
                .set([self.axis(0).snapshot().value, self.axis(1).snapshot().value]);
        }
        self.update(ScrolledWindowChangeKind::Internal { body, kind }, |_| true);
    }

    /// Replace the bin child: remove the current one (as remove does), then add the new one.
    pub fn set_child(&self, child: Option<OwnedWidget>) -> Result<(), ScrolledWindowError> {
        let current = self.child();
        let same = match (&current, &child) {
            (Some(current), Some(next)) => current.shares_object_with(next),
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        if let Some(current) = current {
            self.remove(&current)?;
        }
        match child {
            Some(child) => self.add(child),
            None => Ok(()),
        }
    }

    /// gtk_scrolled_window_add: a Scrollable is added directly, anything else into a new shown
    /// Viewport with owner focus adjustments; the bin child then gets both owner adjustments.
    pub fn add(&self, child: OwnedWidget) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_live()?;
        if self.child().is_some() || child.widget_state().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        let (horizontal, vertical) = (self.hadjustment(), self.vadjustment());
        let (bin, auto_viewport) = if child.scrollable().is_some() {
            (child, None)
        } else {
            let viewport = Viewport::new(Some(horizontal.clone()), Some(vertical.clone()));
            if let Some(error) = viewport.take_class_error() {
                return Err(error.into());
            }
            viewport.widget().set_visible(true)?;
            let component = viewport.as_container();
            component.set_focus_hadjustment(Some(horizontal.clone()));
            component.set_focus_vadjustment(Some(vertical.clone()));
            viewport.set_child(Some(child))?;
            (OwnedWidget::new(viewport.clone()), Some(viewport))
        };
        self.attach_child(bin.clone(), auto_viewport)?;
        let _composing = ComposingScope::enter(&self.inner.composing);
        set_child_adjustments(&bin, Some(horizontal), Some(vertical))?;
        Ok(())
    }

    /// Latched connection faults (horizontal, vertical): the public bin child's scroll source
    /// was replaced independently of this owner, even if it was later set back.
    pub fn connection_faults(&self) -> [bool; 2] {
        self.inner.connection_fault.get()
    }

    /// Staged reattachment of faulted axes in order; a failure stops it with earlier axes kept.
    /// Faults clear only when the same bin child then exposes exactly both owner adjustments.
    pub fn reattach_connections(&self) -> Result<ScrolledWindowReattachment, ScrolledWindowError> {
        self.widget().ensure_live()?;
        let bin = self.child().ok_or(ScrolledWindowError::NotChild)?;
        let faults = self.connection_faults();
        let mut report = ScrolledWindowReattachment {
            horizontal: None,
            vertical: None,
            restored: false,
        };
        for (index, axis) in [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical]
            .into_iter()
            .enumerate()
        {
            if !faults[index] {
                continue;
            }
            let outcome = {
                let _composing = ComposingScope::enter(&self.inner.composing);
                match bin.scrollable() {
                    Some(scrollable) => scrollable
                        .set_scroll_adjustment(axis, Some(self.axis(index)))
                        .map_err(|error| error.to_string()),
                    None => Err("bin child is not scrollable".to_owned()),
                }
            };
            let failed = outcome.is_err();
            match axis {
                WidgetLayoutAxis::Horizontal => report.horizontal = Some(outcome),
                WidgetLayoutAxis::Vertical => report.vertical = Some(outcome),
            }
            if failed {
                return Ok(report);
            }
        }
        let same_bin = self
            .child()
            .is_some_and(|current| current.shares_object_with(&bin));
        let exact = bin.scrollable().is_some_and(|scrollable| {
            [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical]
                .into_iter()
                .enumerate()
                .all(|(index, axis)| {
                    scrollable
                        .scroll_adjustment(axis)
                        .same_owner(&self.axis(index))
                })
        });
        if same_bin && exact {
            self.inner.connection_fault.set([false; 2]);
            report.restored = true;
        }
        Ok(report)
    }

    // A Viewport bin's axis replacement by anyone but this owner latches a fault when the new
    // source is not this owner's adjustment.
    fn observe_bin_source(
        &self,
        widget: &OwnedWidget,
    ) -> Option<(crate::viewport::WeakViewport, HandlerId)> {
        let viewport = widget.downcast_ref::<Viewport>()?;
        let owner = self.downgrade();
        let source = viewport.downgrade();
        let handler = viewport.connect_changed(move |change| {
            let crate::viewport::ViewportChangeKind::Axis { axis, .. } = change else {
                return;
            };
            let (Some(owner), Some(viewport)) = (owner.upgrade(), source.upgrade()) else {
                return;
            };
            if owner.inner.composing.get() {
                return;
            }
            let index = axis_index(*axis);
            if !crate::viewport::Scrollable::scroll_adjustment(&viewport, *axis)
                .same_owner(&owner.axis(index))
            {
                let mut faults = owner.inner.connection_fault.get();
                faults[index] = true;
                owner.inner.connection_fault.set(faults);
            }
        });
        Some((viewport.downgrade(), handler))
    }

    /// gtk_scrolled_window_remove: the added Viewport and its content leave together; the bin
    /// child gets fresh adjustments before it is unparented.
    pub fn remove(&self, child: &OwnedWidget) -> Result<(), ScrolledWindowError> {
        let (bin, auto_viewport) = {
            let current = self.inner.child.borrow();
            let current = current.as_ref().ok_or(ScrolledWindowError::NotChild)?;
            (current.widget.clone(), current.auto_viewport.clone())
        };
        match auto_viewport {
            None if !bin.shares_object_with(child) => return Err(ScrolledWindowError::NotChild),
            None => {}
            Some(viewport) if bin.shares_object_with(child) => {
                if let Some(content) = viewport.child() {
                    viewport.remove(&content)?;
                }
            }
            Some(viewport) => {
                let content = viewport
                    .child()
                    .filter(|content| content.shares_object_with(child));
                viewport.remove(&content.ok_or(ScrolledWindowError::NotChild)?)?;
            }
        }
        {
            let _composing = ComposingScope::enter(&self.inner.composing);
            set_child_adjustments(&bin, None, None)?;
        }
        self.detach_child()
    }

    /// Deprecated GTK convenience: an empty Viewport bin child receives the child; otherwise a
    /// new Viewport on the owner axes is added first. The Viewport is shown.
    pub fn add_with_viewport(&self, child: OwnedWidget) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_live()?;
        if child.widget_state().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        let viewport = match self.child() {
            Some(current) => {
                let viewport = current
                    .downcast_ref::<Viewport>()
                    .cloned()
                    .ok_or(WidgetError::AlreadyParented)?;
                if viewport.child().is_some() {
                    return Err(WidgetError::AlreadyParented.into());
                }
                viewport
            }
            None => {
                let viewport = Viewport::new(Some(self.hadjustment()), Some(self.vadjustment()));
                if let Some(error) = viewport.take_class_error() {
                    return Err(error.into());
                }
                let component = viewport.as_container();
                component.set_focus_hadjustment(Some(self.hadjustment()));
                component.set_focus_vadjustment(Some(self.vadjustment()));
                self.add(OwnedWidget::new(viewport.clone()))?;
                viewport
            }
        };
        viewport.widget().set_visible(true)?;
        viewport.set_child(Some(child))?;
        Ok(())
    }

    // Claims the bin child; destruction of the child detaches it like a removal.
    fn attach_child(
        &self,
        widget: OwnedWidget,
        auto_viewport: Option<Viewport>,
    ) -> Result<(), ScrolledWindowError> {
        let state = widget.widget_state();
        let transition = state.prepare_parent_transition(Some(&self.inner.widget))?;
        state.claim_container_parent(self.inner.owner, &self.inner.widget)?;
        let weak = self.downgrade();
        let handler = state.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                with_owner(&weak, |owner| {
                    let result = owner.detach_child();
                    owner.retain(result);
                });
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                state.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        let source = self.observe_bin_source(&widget);
        self.inner.child.replace(Some(BinChild {
            widget,
            auto_viewport,
            handler,
            source,
        }));
        transition.publish_now()?;
        if state.is_visible() {
            self.widget().queue_resize()?;
        }
        self.internal_changed(
            ScrolledWindowBody::Child,
            ScrolledWindowInternalChange::Child,
        );
        Ok(())
    }

    fn detach_child(&self) -> Result<(), ScrolledWindowError> {
        let Some(child) = self.child() else {
            return Ok(());
        };
        let state = child.widget_state();
        let component = self.as_container();
        if component
            .focus_child()
            .is_some_and(|focus| focus.shares_object_with(&child))
        {
            component.set_focus_child(None)?;
        }
        let transition = if state.is_destroyed() {
            None
        } else {
            Some(state.prepare_parent_transition(None)?)
        };
        let Some(bin) = self.inner.child.borrow_mut().take() else {
            return Ok(());
        };
        state.disconnect_changed(bin.handler);
        if let Some((viewport, handler)) = &bin.source {
            if let Some(viewport) = viewport.upgrade() {
                viewport.disconnect_changed(*handler);
            }
        }
        self.inner.connection_fault.set([false; 2]);
        state.release_container_parent(self.inner.owner);
        if let Some(transition) = transition {
            transition.publish_now()?;
        }
        if state.is_visible() && !self.widget().is_destroyed() {
            self.widget().queue_resize()?;
        }
        self.internal_changed(
            ScrolledWindowBody::Child,
            ScrolledWindowInternalChange::Child,
        );
        Ok(())
    }

    /// Emit edge-reached when a scrollbar value lands exactly on an adjustment edge.
    fn maybe_emit_edge_reached(&self, index: usize) {
        let vertical = index == 1;
        let numeric = self.axis(index).snapshot();
        let edge = if numeric.value == numeric.lower {
            if vertical {
                ScrolledWindowEdge::Top
            } else {
                ScrolledWindowEdge::Left
            }
        } else if numeric.value == numeric.upper - numeric.page_size {
            if vertical {
                ScrolledWindowEdge::Bottom
            } else {
                ScrolledWindowEdge::Right
            }
        } else {
            return;
        };
        self.inner.edge_reached.emit(&self.mirror_edge(edge));
    }

    /// Mirror horizontal edges for right-to-left direction.
    fn mirror_edge(&self, edge: ScrolledWindowEdge) -> ScrolledWindowEdge {
        match (edge, self.direction()) {
            (ScrolledWindowEdge::Left, WidgetLayoutDirection::RightToLeft) => {
                ScrolledWindowEdge::Right
            }
            (ScrolledWindowEdge::Right, WidgetLayoutDirection::RightToLeft) => {
                ScrolledWindowEdge::Left
            }
            _ => edge,
        }
    }

    pub fn connect_edge_reached(
        &self,
        callback: impl Fn(&ScrolledWindowEdge) + 'static,
    ) -> HandlerId {
        self.inner.edge_reached.connect(callback)
    }

    pub fn disconnect_edge_reached(&self, handler: HandlerId) -> bool {
        self.inner.edge_reached.disconnect(handler)
    }

    /// Store both scrollbar policies; visibility changes on the next allocation.
    pub fn set_policies(
        &self,
        policies: ScrolledWindowPolicies,
    ) -> Result<(), ScrolledWindowError> {
        if self.update(ScrolledWindowChangeKind::Policy, |state| {
            std::mem::replace(&mut state.policies, policies) != policies
        }) {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    pub fn get_overlay_scrolling(&self) -> bool {
        self.state().overlay_scrolling
    }

    /// Store the preference and re-evaluate indicator use with the setting and environment
    /// veto (realized indicators follow it, a change queues a resize), then notify.
    pub fn set_overlay_scrolling(&self, enabled: bool) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_live()?;
        let before = self.state();
        if before.overlay_scrolling == enabled {
            return Ok(());
        }
        {
            let mut state = self.inner.state.borrow_mut();
            state.overlay_scrolling = enabled;
            state.allocation = None;
        }
        self.update_use_indicators();
        let after = self.state();
        self.inner
            .changed
            .emit(&ScrolledWindowChangeKind::OverlayScrolling);
        self.notify_properties(&before, &after);
        self.widget().notify_property("overlay-scrolling");
        Ok(())
    }

    /// Overlay preference combined with the gtk-overlay-scrolling setting and the
    /// GTK_OVERLAY_SCROLLING=0 environment veto.
    pub fn use_overlay_indicators(&self) -> bool {
        let setting = self.widget().setting_boolean(
            crate::settings::OVERLAY_SCROLLING_SETTING,
            crate::settings::DEFAULT_OVERLAY_SCROLLING,
        );
        let vetoed = std::env::var_os(OVERLAY_SCROLLING_ENVIRONMENT).as_deref()
            == Some(std::ffi::OsStr::new(OVERLAY_SCROLLING_DISABLED_VALUE));
        self.get_overlay_scrolling() && setting && !vetoed
    }

    /// Store content corner placement, restyle the scrollbar sides and queue a resize.
    pub fn set_placement(
        &self,
        placement: ScrolledWindowPlacement,
    ) -> Result<(), ScrolledWindowError> {
        if self.update(ScrolledWindowChangeKind::Placement, |state| {
            std::mem::replace(&mut state.placement, placement) != placement
        }) {
            self.update_scrollbar_positions()?;
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    /// Reset the source placement to TopLeft, independent of deprecated settings.
    pub fn unset_placement(&self) -> Result<(), ScrolledWindowError> {
        self.set_placement(ScrolledWindowPlacement::TopLeft)
    }

    /// GTK update_scrollbar_positions: the horizontal bar is styled bottom or top and the
    /// vertical bar right or left, on the side away from the content after RTL mirroring.
    fn update_scrollbar_positions(&self) -> Result<(), ScrolledWindowError> {
        let state = self.state();
        let sides = [
            if state.placement.content_bottom() {
                (TOP_CLASS, BOTTOM_CLASS)
            } else {
                (BOTTOM_CLASS, TOP_CLASS)
            },
            if state.content_right() {
                (LEFT_CLASS, RIGHT_CLASS)
            } else {
                (RIGHT_CLASS, LEFT_CLASS)
            },
        ];
        for (scrollbar, (add, remove)) in self.inner.scrollbars.iter().zip(sides) {
            let context = scrollbar
                .widget()
                .get_style_context()
                .map_err(|error| ScrolledWindowError::Style(Box::new(error)))?;
            context.add_class(add).map_err(|error| {
                ScrolledWindowError::Style(Box::new(crate::widget::WidgetStyleError::Context(
                    error,
                )))
            })?;
            context.remove_class(remove);
        }
        Ok(())
    }

    pub fn set_sizing(
        &self,
        axis: WidgetLayoutAxis,
        sizing: ScrolledWindowAxisSizing,
    ) -> Result<(), ScrolledWindowError> {
        if self.update(ScrolledWindowChangeKind::Sizing(axis), |state| {
            let slot = match axis {
                WidgetLayoutAxis::Horizontal => &mut state.horizontal_sizing,
                WidgetLayoutAxis::Vertical => &mut state.vertical_sizing,
            };
            std::mem::replace(slot, sizing) != sizing
        }) {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    /// Store the shadow and toggle the "frame" style class; the CSS border it selects is the
    /// frame the class measures and paints.
    pub fn set_shadow_type(&self, shadow: FrameShadowType) -> Result<(), ScrolledWindowError> {
        let changed = self.update(ScrolledWindowChangeKind::Shadow, |state| {
            std::mem::replace(&mut state.shadow, shadow) != shadow
        });
        if !changed {
            return Ok(());
        }
        let context = self
            .widget()
            .get_style_context()
            .map_err(|error| ScrolledWindowError::Style(Box::new(error)))?;
        if shadow == FrameShadowType::None {
            context.remove_class(SCROLLED_WINDOW_FRAME_CLASS);
        } else {
            context
                .add_class(SCROLLED_WINDOW_FRAME_CLASS)
                .map_err(|error| {
                    ScrolledWindowError::Style(Box::new(crate::widget::WidgetStyleError::Context(
                        error,
                    )))
                })?;
        }
        if self.widget().is_drawable() {
            self.widget().queue_draw()?;
        }
        self.widget().queue_resize()?;
        self.widget().notify_property("shadow-type");
        Ok(())
    }

    /// Committed class geometry with live Viewport scroll offsets.
    pub fn allocation(&self) -> Result<Option<ScrolledWindowAllocation>, ScrolledWindowError> {
        let Some(mut allocation) = self.state().allocation else {
            return Ok(None);
        };
        if allocation.viewport.is_some() {
            allocation.viewport = self.viewport().and_then(|viewport| viewport.allocation());
        }
        Ok(Some(allocation))
    }

    /// Observe owner changes; use WeakScrolledWindow in self callbacks.
    pub fn connect_changed(
        &self,
        callback: impl Fn(&ScrolledWindowChangeKind) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Last failure retained by class measurement, allocation, painting or child callbacks.
    pub fn take_class_error(&self) -> Option<ScrolledWindowError> {
        self.inner.class_error.take()
    }

    fn retain(&self, result: Result<(), ScrolledWindowError>) {
        if let Err(error) = result {
            self.inner.class_error.replace(Some(error));
        }
    }

    /// Destroy the bin child and the scrollbars after owner destruction. Failures here cannot be
    /// reported to a caller; each body is still released and destroyed.
    fn destroy_bodies(&self) {
        let component = self.as_container();
        if component.focus_child().is_some() {
            let _ = component.set_focus_child(None);
        }
        if let Some(child) = self.inner.child.borrow_mut().take() {
            let widget = child.widget.widget_state();
            widget.disconnect_changed(child.handler);
            widget.release_container_parent(self.inner.owner);
            widget.destroy();
        }
        for body in SCROLLBAR_BODIES {
            let widget = self.inner.scrollbar_widget(body);
            let transition = widget.prepare_parent_transition(None).ok();
            widget.release_container_parent(self.inner.owner);
            if let Some(transition) = transition {
                let _ = transition.publish_now();
            }
            widget.destroy();
        }
        self.inner.state.borrow_mut().allocation = None;
        // As GObject dispose: the GTK signals lose every handler, pending ones included.
        self.inner.edge_reached.disconnect_all();
        self.inner.scroll_requested.disconnect_all();
        self.inner.scroll_after.disconnect_all();
        self.inner.focus_requested.disconnect_all();
        self.inner.focus_after.disconnect_all();
        self.inner.kinetic.edge_overshot.disconnect_all();
        self.inner.kinetic.edge_overshot_after.disconnect_all();
    }

    /// Commit the owner direction, then synchronize an added Viewport, both scrollbars and their
    /// side style classes.
    pub fn set_direction(
        &self,
        direction: WidgetLayoutDirection,
    ) -> Result<(), ScrolledWindowError> {
        self.update(ScrolledWindowChangeKind::Direction, |state| {
            std::mem::replace(&mut state.direction, direction) != direction
        });
        if let Some(viewport) = self.viewport() {
            viewport.set_direction(direction);
        }
        for scrollbar in &self.inner.scrollbars {
            scrollbar.set_text_direction(range_direction(direction));
        }
        self.update_scrollbar_positions()
    }
}

/// One staged reattachment: per-axis results (None when not faulted or not reached) and
/// whether the exact composition was restored.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScrolledWindowReattachment {
    pub horizontal: Option<Result<(), String>>,
    pub vertical: Option<Result<(), String>>,
    pub restored: bool,
}

// Restores the composing flag after one owner-made adjustment assignment.
struct ComposingScope<'a>(&'a Cell<bool>, bool);

impl<'a> ComposingScope<'a> {
    fn enter(flag: &'a Cell<bool>) -> Self {
        Self(flag, flag.replace(true))
    }
}

impl Drop for ComposingScope<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Gives a Scrollable bin child the owner axes, or fresh ones on removal (None).
fn set_child_adjustments(
    child: &OwnedWidget,
    horizontal: Option<Adjustment>,
    vertical: Option<Adjustment>,
) -> Result<(), ScrolledWindowError> {
    let Some(scrollable) = child.scrollable() else {
        return Ok(());
    };
    scrollable
        .set_scroll_adjustment(WidgetLayoutAxis::Horizontal, horizontal)
        .map_err(ScrolledWindowError::Scrollable)?;
    scrollable
        .set_scroll_adjustment(WidgetLayoutAxis::Vertical, vertical)
        .map_err(ScrolledWindowError::Scrollable)
}

/// Scrollbar thickness used by GTK's layout: the horizontal bar's minimum height, the vertical
/// bar's minimum width and the scrollbar-spacing style property.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct BarMetrics {
    height: u32,
    width: u32,
    spacing: u32,
}

impl BarMetrics {
    fn horizontal_cost(self) -> u32 {
        self.height.saturating_add(self.spacing)
    }

    fn vertical_cost(self) -> u32 {
        self.width.saturating_add(self.spacing)
    }
}

/// Normalized scroll input for an allocated composition; no wheel settings or bubbling.
/// It keeps the owner and the bin body it was created with under ancestry guards.
pub struct ScrolledWindowScrollContext {
    owner: WeakScrolledWindow,
    owner_guard: crate::widget_object::WidgetAncestryGuard,
    body: Option<(
        crate::widget_object::WeakOwnedWidget,
        crate::widget_object::WidgetAncestryGuard,
    )>,
}

impl ScrolledWindowScrollContext {
    pub fn new(owner: &ScrolledWindow) -> Result<Self, ScrolledWindowError> {
        owner.widget().ensure_interactive()?;
        let stale = ScrolledWindowError::StaleContext;
        let owner_guard =
            crate::widget_object::WidgetAncestryGuard::capture(&owner.widget()).map_err(stale)?;
        let body = match owner.child() {
            Some(body) => Some((
                body.downgrade(),
                crate::widget_object::WidgetAncestryGuard::capture(&body.widget_state())
                    .map_err(stale)?,
            )),
            None => None,
        };
        Ok(Self {
            owner: owner.downgrade(),
            owner_guard,
            body,
        })
    }

    // The owner keeps its captured ancestry and the same bin body keeps its own.
    fn check_epochs(&self, owner: &ScrolledWindow) -> Result<(), ScrolledWindowError> {
        let stale = ScrolledWindowError::StaleContext;
        self.owner_guard.check(&owner.widget()).map_err(stale)?;
        let current = owner.child();
        match (&self.body, current) {
            (None, None) => Ok(()),
            (Some((weak, guard)), Some(current)) => {
                let same = weak
                    .upgrade()
                    .is_some_and(|body| body.shares_object_with(&current));
                if !same {
                    return Err(stale(crate::widget_object::WidgetAncestryError::Foreign));
                }
                guard.check(&current.widget_state()).map_err(stale)
            }
            _ => Err(stale(crate::widget_object::WidgetAncestryError::Foreign)),
        }
    }

    /// Require an interactive owner and committed allocation. External axes are allowed despite
    /// concealed internal bars; Never is denied.
    fn preflight(&self, axis: WidgetLayoutAxis) -> Result<ScrolledWindow, ScrolledWindowError> {
        let owner = self.owner.upgrade().ok_or(WidgetError::Destroyed)?;
        owner.widget().ensure_interactive()?;
        self.check_epochs(&owner)?;
        let allocation = owner
            .state()
            .allocation
            .ok_or(ScrolledWindowError::AllocationRequired)?;
        let visible = match axis {
            WidgetLayoutAxis::Horizontal => allocation.visibility.horizontal,
            WidgetLayoutAxis::Vertical => allocation.visibility.vertical,
        };
        let policy = owner.state().policy(axis);
        if policy == ScrolledWindowPolicy::Never
            || !(visible || policy == ScrolledWindowPolicy::External)
        {
            return Err(ScrolledWindowError::AxisUnavailable);
        }
        Ok(owner)
    }

    /// Finite delta in logical/step/page units of the axis adjustment; direction is already
    /// resolved by the caller.
    pub fn scroll_delta(
        &self,
        axis: WidgetLayoutAxis,
        delta: f64,
        unit: crate::viewport::ViewportScrollUnit,
    ) -> Result<(), ScrolledWindowError> {
        if !delta.is_finite() {
            return Err(ScrolledWindowError::InvalidValue);
        }
        let owner = self.preflight(axis)?;
        let numbers = owner.axis(axis_index(axis)).snapshot();
        let multiplier = match unit {
            crate::viewport::ViewportScrollUnit::Logical => 1.0,
            crate::viewport::ViewportScrollUnit::Steps => numbers.step_increment,
            crate::viewport::ViewportScrollUnit::Pages => numbers.page_increment,
        };
        self.scroll_to(axis, numbers.value + delta * multiplier)
    }

    /// Finite absolute target clamped to the page-adjusted range, with the same policy contract.
    pub fn scroll_to(&self, axis: WidgetLayoutAxis, value: f64) -> Result<(), ScrolledWindowError> {
        if !value.is_finite() {
            return Err(ScrolledWindowError::InvalidValue);
        }
        let owner = self.preflight(axis)?;
        let adjustment = owner.axis(axis_index(axis));
        let numbers = adjustment.snapshot();
        let value = value
            .min(numbers.upper - numbers.page_size)
            .max(numbers.lower);
        adjustment.set_value(value)?;
        Ok(())
    }
}

fn zero_axis() -> Result<Adjustment, AdjustmentError> {
    Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
}

fn axis_index(axis: WidgetLayoutAxis) -> usize {
    usize::from(axis == WidgetLayoutAxis::Vertical)
}

fn signed_size(size: Option<u32>) -> i32 {
    size.map_or(UNSET_SCROLLED_WINDOW_CONTENT_SIZE, |size| size as i32)
}

fn range_direction(direction: WidgetLayoutDirection) -> RangeTextDirection {
    match direction {
        WidgetLayoutDirection::LeftToRight => RangeTextDirection::LeftToRight,
        WidgetLayoutDirection::RightToLeft => RangeTextDirection::RightToLeft,
    }
}

fn offset(origin: i64, delta: u32) -> Result<i64, ScrolledWindowError> {
    origin
        .checked_add(i64::from(delta))
        .ok_or(ScrolledWindowError::ArithmeticOverflow)
}

/// GTK relative_allocation: the child slot after reserving traditional scrollbar space on the
/// placement sides; overlay indicators reserve nothing.
fn relative_rectangle(
    bounds: PixelRect,
    visible: ScrolledWindowVisibility,
    state: &State,
    bars: BarMetrics,
    overlay: bool,
) -> Result<PixelRect, ScrolledWindowError> {
    if overlay {
        return Ok(bounds);
    }
    let (hcost, vcost) = (bars.horizontal_cost(), bars.vertical_cost());
    let dx = if visible.vertical && state.content_right() {
        vcost
    } else {
        0
    };
    let dy = if visible.horizontal && state.placement.content_bottom() {
        hcost
    } else {
        0
    };
    let shrink = |extent: u32, visible: bool, cost: u32| {
        if visible {
            extent
                .saturating_sub(cost)
                .max(MIN_SCROLLED_WINDOW_VIEW_EXTENT)
        } else {
            extent
        }
    };
    Ok(PixelRect::new(
        offset(bounds.x(), dx)?,
        offset(bounds.y(), dy)?,
        shrink(bounds.width(), visible.vertical, vcost),
        shrink(bounds.height(), visible.horizontal, hcost),
    )?)
}

/// GTK inner_allocation: the relative slot without the Scrollable border.
fn inner_rectangle(
    relative: PixelRect,
    border: WidgetPaintPadding,
) -> Result<PixelRect, ScrolledWindowError> {
    Ok(PixelRect::new(
        offset(relative.x(), border.left)?,
        offset(relative.y(), border.top)?,
        relative
            .width()
            .saturating_sub(border.left.saturating_add(border.right)),
        relative
            .height()
            .saturating_sub(border.top.saturating_add(border.bottom)),
    )?)
}

/// GTK allocate_scrollbar for the horizontal bar, against the inner area.
fn horizontal_rectangle(
    view: PixelRect,
    placement: ScrolledWindowPlacement,
    bars: BarMetrics,
    overlay: bool,
) -> Result<PixelRect, ScrolledWindowError> {
    let height = bars.height;
    let y = match (overlay, placement.content_bottom()) {
        (true, true) => Some(view.y()),
        (true, false) => view.bottom().checked_sub(i64::from(height)),
        (false, true) => view.y().checked_sub(i64::from(bars.horizontal_cost())),
        (false, false) => view.bottom().checked_add(i64::from(bars.spacing)),
    }
    .ok_or(ScrolledWindowError::ArithmeticOverflow)?;
    Ok(PixelRect::new(view.x(), y, view.width(), height)?)
}

/// GTK allocate_scrollbar for the vertical bar, against the inner area.
fn vertical_rectangle(
    view: PixelRect,
    state: &State,
    bars: BarMetrics,
    overlay: bool,
) -> Result<PixelRect, ScrolledWindowError> {
    let width = bars.width;
    let x = match (overlay, state.content_right()) {
        (true, true) => Some(view.x()),
        (true, false) => view.right().checked_sub(i64::from(width)),
        (false, true) => view.x().checked_sub(i64::from(bars.vertical_cost())),
        (false, false) => view.right().checked_add(i64::from(bars.spacing)),
    }
    .ok_or(ScrolledWindowError::ArithmeticOverflow)?;
    Ok(PixelRect::new(x, view.y(), width, view.height())?)
}

fn gdk_rectangle(rectangle: PixelRect) -> Result<GdkRectangle, ScrolledWindowError> {
    let narrow =
        |value: i64| i32::try_from(value).map_err(|_| ScrolledWindowError::ArithmeticOverflow);
    Ok(GdkRectangle {
        x: narrow(rectangle.x())?,
        y: narrow(rectangle.y())?,
        width: narrow(i64::from(rectangle.width()))?,
        height: narrow(i64::from(rectangle.height()))?,
    })
}

fn pixel_rectangle(rectangle: GdkRectangle) -> Result<PixelRect, ScrolledWindowError> {
    let extent = |value: i32| {
        u32::try_from(value.max(0)).map_err(|_| ScrolledWindowError::ArithmeticOverflow)
    };
    Ok(PixelRect::new(
        i64::from(rectangle.x),
        i64::from(rectangle.y),
        extent(rectangle.width)?,
        extent(rectangle.height)?,
    )?)
}

/// A band of depth pixels along one side (named by its style class) of the inner area.
fn edge_rectangle(inner: PixelRect, side: &str, depth: u32) -> Result<PixelRect, GeometryError> {
    let (x, y, width, height) = (inner.x(), inner.y(), inner.width(), inner.height());
    match side {
        RIGHT_CLASS => PixelRect::new(inner.right() - i64::from(depth), y, depth, height),
        BOTTOM_CLASS => PixelRect::new(x, inner.bottom() - i64::from(depth), width, depth),
        LEFT_CLASS => PixelRect::new(x, y, depth, height),
        _ => PixelRect::new(x, y, width, depth),
    }
}

/// Keybinding scroll request; horizontal selects the axis for Start/End.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScrolledWindowScrollRequest {
    pub scroll: RangeAction,
    pub horizontal: bool,
}

pub trait ScrolledWindowClass {
    fn scroll_child(
        &self,
        owner: &ScrolledWindow,
        request: ScrolledWindowScrollRequest,
    ) -> Result<bool, ScrolledWindowError> {
        owner.scroll_child_default(request)
    }

    fn move_focus_out(
        &self,
        owner: &ScrolledWindow,
        direction: WidgetFocusDirection,
    ) -> Result<bool, ScrolledWindowError> {
        owner.move_focus_out_default(direction)
    }
}

struct DefaultScrolledWindowClass;

impl ScrolledWindowClass for DefaultScrolledWindowClass {}

// Action emissions nest; each owns the top stop flag until it returns.
struct EmissionFrame<'a>(&'a RefCell<Vec<Rc<Cell<bool>>>>);

impl<'a> EmissionFrame<'a> {
    fn enter(stack: &'a RefCell<Vec<Rc<Cell<bool>>>>) -> (Self, Rc<Cell<bool>>) {
        let stopped = Rc::new(Cell::new(false));
        stack.borrow_mut().push(stopped.clone());
        (Self(stack), stopped)
    }
}

impl Drop for EmissionFrame<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

fn stop_innermost(stack: &RefCell<Vec<Rc<Cell<bool>>>>) -> bool {
    stack
        .borrow()
        .last()
        .map(|stopped| stopped.set(true))
        .is_some()
}

// The first focus traversal consumes the flag to permit later wrap-around;
// every exit, including a callback failure, clears the remaining request.
struct FocusExit<'a>(&'a Cell<bool>);

impl Drop for FocusExit<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn container_failure(error: ScrolledWindowError) -> ContainerError {
    match error {
        ScrolledWindowError::Widget(error) => ContainerError::Widget(error),
        ScrolledWindowError::Container(error) => *error,
        ScrolledWindowError::NotChild => ContainerError::NotChild,
        error => ContainerError::Layout(error.to_string()),
    }
}

struct ScrolledContainerClass(Weak<Inner>);

impl ScrolledContainerClass {
    fn owner(&self) -> Result<ScrolledWindow, ContainerError> {
        let inner = self.0.upgrade().ok_or(ContainerError::Obsolete)?;
        Ok(ScrolledWindow { inner })
    }
}

impl ContainerClass for ScrolledContainerClass {
    fn forall(
        &self,
        _: &Container,
        include_internals: bool,
    ) -> Result<Vec<OwnedWidget>, ContainerError> {
        let owner = self.owner()?;
        Ok(if include_internals {
            owner.internal_children()
        } else {
            owner.child().into_iter().collect()
        })
    }

    fn add(&self, _: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        self.owner()?.add(child.clone()).map_err(container_failure)
    }

    fn remove(&self, _: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        self.owner()?.remove(child).map_err(container_failure)
    }

    fn set_focus_child(
        &self,
        container: &Container,
        child: Option<&OwnedWidget>,
    ) -> Result<(), ContainerError> {
        if let Some(child) = child {
            let owner = self.owner()?;
            if !owner
                .internal_children()
                .iter()
                .any(|body| body.shares_object_with(child))
            {
                return Err(ContainerError::NotChild);
            }
        }
        container.set_focus_child_default(child)
    }
}

struct ScrolledWindowWidgetClass(Weak<Inner>);

impl ScrolledWindowWidgetClass {
    fn owner(&self) -> Option<ScrolledWindow> {
        self.0.upgrade().map(|inner| ScrolledWindow { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let unset = WidgetAxisSize {
            minimum: UNSET_WIDGET_SIZE_REQUEST,
            natural: UNSET_WIDGET_SIZE_REQUEST,
        };
        let Some(owner) = self.owner() else {
            return unset;
        };
        owner.measure_class(axis).unwrap_or_else(|error| {
            owner.inner.class_error.replace(Some(error));
            unset
        })
    }
}

impl crate::widget::WidgetClass for ScrolledWindowWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let owner = self.owner().ok_or(WidgetNativeError::StaleOperation)?;
        owner.realize_class(widget)
    }

    fn unrealize<'a>(
        &'a self,
        widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            if let Some(owner) = self.owner() {
                owner.unrealize_class(widget).await?;
            }
            widget.unrealize_default().await
        })
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(owner) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        // GtkContainer: the request mode of the visible bin child.
        match owner.child().map(|child| child.widget_state()) {
            Some(child) if child.is_visible() => child.request_mode().unwrap_or_else(|error| {
                owner.inner.class_error.replace(Some(error.into()));
                WidgetRequestMode::ConstantSize
            }),
            _ => WidgetRequestMode::ConstantSize,
        }
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        crate::container::adjust_container_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, WidgetLayoutError> {
        crate::container::adjust_container_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, WidgetLayoutError> {
        crate::container::adjust_container_baseline_allocation(widget, baseline)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        widget.size_allocate_default(allocation)?;
        owner
            .allocate_class(allocation)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        match self.owner() {
            Some(owner) => owner.draw_class(draw),
            None => Ok(false),
        }
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(owner) = self.owner() {
            let result = owner.set_direction(widget.direction());
            owner.retain(result);
        }
        let _ = widget.queue_resize();
    }

    fn scroll_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let Some(owner) = self.owner() else {
            return false;
        };
        let handled = owner.scroll_event_class(&event.event).unwrap_or_else(|_| {
            let _ = owner.cancel_kinetic_scrolling();
            false
        });
        handled
            || event
                .widget
                .dispatch_event_controllers(&event.event, PropagationPhase::Bubble)
    }

    fn leave_notify_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        if let Some(owner) = self.owner() {
            owner.indicator_leave(&event.event);
        }
        event
            .widget
            .dispatch_event_controllers(&event.event, PropagationPhase::Bubble)
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let owner = self.owner().ok_or(WidgetError::HierarchyUnavailable)?;
        if owner.inner.focus_out.replace(false) {
            return Ok(false);
        }
        let had_focus_child = owner.as_container().focus_child().is_some();
        if request.widget.is_focus() {
            return Ok(false);
        }
        // The owner joins the focus chain only when no child can take focus.
        if let Some(child) = owner.child() {
            if child.widget_state().child_focus(request.direction)? {
                return Ok(true);
            }
        }
        if !had_focus_child && request.widget.can_focus() {
            request.widget.grab_focus()?;
            return Ok(true);
        }
        Ok(false)
    }

    // Animation synchronization failures leave the previous animation policy in place.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let result = widget.map_container_default().await;
            if let Some(owner) = self.owner().filter(|_| widget.get_mapped()) {
                let _ = owner.synchronize_scroll_animation().await;
            }
            result
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let result = widget.unmap_container_default().await;
            if let Some(owner) = self.owner().filter(|_| !widget.get_mapped()) {
                let _ = owner.synchronize_scroll_animation().await;
            }
            result
        })
    }
}

// GTK gadget measure, allocation and painting plus the owner and indicator windows.
impl ScrolledWindow {
    fn scrollbar_spacing(&self) -> u32 {
        match self
            .widget()
            .style_get_property(SCROLLED_WINDOW_SCROLLBAR_SPACING_PROPERTY)
        {
            Ok(crate::style_values::StyleValue::Number(value))
                if value.is_finite() && value >= 0.0 =>
            {
                (value as u32).min(MAX_PIXEL_COUNT)
            }
            _ => DEFAULT_SCROLLED_WINDOW_SCROLLBAR_SPACING,
        }
    }

    // Minimum scrollbar requisitions; the spacing is the scrollbar-spacing style property.
    fn bar_requisitions(&self) -> Result<([u32; 2], [u32; 2], u32), ScrolledWindowError> {
        let size = |index: usize| -> Result<[u32; 2], ScrolledWindowError> {
            let widget = self.inner.scrollbars[index].widget();
            let width = widget.preferred_axis(WidgetLayoutAxis::Horizontal, -1)?;
            let height = widget.preferred_axis(WidgetLayoutAxis::Vertical, -1)?;
            Ok([width.minimum.max(0) as u32, height.minimum.max(0) as u32])
        };
        Ok((size(0)?, size(1)?, self.scrollbar_spacing()))
    }

    fn scroll_border(&self) -> WidgetPaintPadding {
        self.child()
            .and_then(|child| child.scrollable().and_then(|child| child.scroll_border()))
            .unwrap_or_default()
    }

    fn child_scroll_policy(&self, axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        self.child()
            .and_then(|child| child.scrollable().map(|child| child.scroll_policy(axis)))
            .unwrap_or_default()
    }

    /// GTK measure: limited child request floored by the along-axis bar plus scrollable border;
    /// traditional bars add the crossing bar and spacing; the CSS box wraps the result.
    fn measure_class(&self, axis: WidgetLayoutAxis) -> Result<WidgetAxisSize, ScrolledWindowError> {
        let state = self.state();
        let (hbar, vbar, spacing) = self.bar_requisitions()?;
        let border = self.scroll_border();
        let (mut minimum, mut natural) = (0i64, 0i64);
        let child = self.child().map(|child| child.widget_state());
        if let Some(child) = child.filter(WidgetState::is_visible) {
            let request = child.preferred_axis(axis, -1)?;
            let sizing = state.sizing(axis);
            if sizing.propagate_natural {
                natural += i64::from(request.natural);
            }
            if state.policy(axis) == ScrolledWindowPolicy::Never {
                minimum += i64::from(request.minimum);
            } else {
                let low = i64::from(sizing.minimum.unwrap_or(0));
                let high = sizing.maximum.map_or(i64::from(i32::MAX), i64::from);
                minimum = minimum.clamp(low, high);
                natural = natural.clamp(low, high);
            }
        }
        natural = natural.max(minimum);
        let traditional = !self.inner.use_indicators.get();
        if state.policies.horizontal.may_be_visible() {
            if axis == WidgetLayoutAxis::Horizontal {
                let floor = i64::from(hbar[0]) + i64::from(border.left) + i64::from(border.right);
                minimum = minimum.max(floor);
                natural = natural.max(floor);
            } else if traditional {
                minimum += i64::from(spacing) + i64::from(hbar[1]);
                natural += i64::from(spacing) + i64::from(hbar[1]);
            }
        }
        if state.policies.vertical.may_be_visible() {
            if axis == WidgetLayoutAxis::Vertical {
                let floor = i64::from(vbar[1]) + i64::from(border.top) + i64::from(border.bottom);
                minimum = minimum.max(floor);
                natural = natural.max(floor);
            } else if traditional {
                minimum += i64::from(spacing) + i64::from(vbar[0]);
                natural += i64::from(spacing) + i64::from(vbar[0]);
            }
        }
        let narrow =
            |value: i64| i32::try_from(value).map_err(|_| ScrolledWindowError::ArithmeticOverflow);
        let content = WidgetAxisSize {
            minimum: narrow(minimum)?,
            natural: narrow(natural)?,
        };
        Ok(CssBoxExtents::of(&self.widget())?.request(axis, content)?)
    }

    // One child request selected by its Scrollable policy; for_size -1 is unconstrained.
    fn child_scroll_extent(
        &self,
        child: &WidgetState,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<i64, ScrolledWindowError> {
        let request = child.preferred_axis(axis, for_size)?;
        Ok(i64::from(match self.child_scroll_policy(axis) {
            ViewportScrollPolicy::Minimum => request.minimum,
            ViewportScrollPolicy::Natural => request.natural,
        }))
    }

    /// GTK's scrollbar visibility guess from the child's height-for-width (or width-for-height)
    /// requests before the allocation loop, including its fixed-vertical width quirk.
    fn guess_visibility(
        &self,
        child: &WidgetState,
        content: PixelRect,
        bars: BarMetrics,
        mut visible: ScrolledWindowVisibility,
    ) -> Result<ScrolledWindowVisibility, ScrolledWindowError> {
        let policies = self.policies();
        let automatic_h = policies.horizontal == ScrolledWindowPolicy::Automatic;
        let automatic_v = policies.vertical == ScrolledWindowPolicy::Automatic;
        let overlay = self.inner.use_indicators.get();
        let (w, h) = (i64::from(content.width()), i64::from(content.height()));
        let (hcost, vcost) = (
            i64::from(bars.horizontal_cost()),
            i64::from(bars.vertical_cost()),
        );
        let less = |visible: bool, cost: i64| if visible && !overlay { cost } else { 0 };
        let constraint =
            |value: i64| i32::try_from(value).map_err(|_| ScrolledWindowError::ArithmeticOverflow);
        if child.request_mode()? == WidgetRequestMode::HeightForWidth {
            let width = self.child_scroll_extent(child, WidgetLayoutAxis::Horizontal, -1)?;
            if automatic_v {
                let for_width = constraint(w.max(width))?;
                let height =
                    self.child_scroll_extent(child, WidgetLayoutAxis::Vertical, for_width)?;
                if automatic_h {
                    visible.vertical = height > h;
                    visible.horizontal = width > w - less(visible.vertical, vcost);
                    visible.vertical = height > h - less(visible.horizontal, hcost);
                    visible.horizontal = width > w - less(visible.vertical, vcost);
                } else {
                    visible.horizontal = policies.horizontal.may_be_visible();
                    visible.vertical = height > h - less(visible.horizontal, hcost);
                }
            } else {
                visible.vertical = policies.vertical.may_be_visible();
                visible.horizontal = if automatic_h {
                    let quirk = if visible.vertical && !overlay {
                        0
                    } else {
                        vcost
                    };
                    width > w - quirk
                } else {
                    policies.horizontal.may_be_visible()
                };
            }
        } else {
            let height = self.child_scroll_extent(child, WidgetLayoutAxis::Vertical, -1)?;
            if automatic_h {
                let for_height = constraint(h.max(height))?;
                let width =
                    self.child_scroll_extent(child, WidgetLayoutAxis::Horizontal, for_height)?;
                if automatic_v {
                    visible.horizontal = width > w;
                    visible.vertical = height > h - less(visible.horizontal, hcost);
                    visible.horizontal = width > w - less(visible.vertical, vcost);
                    visible.vertical = height > h - less(visible.horizontal, hcost);
                } else {
                    visible.vertical = policies.vertical.may_be_visible();
                    visible.horizontal = width > w - less(visible.vertical, vcost);
                }
            } else {
                visible.horizontal = policies.horizontal.may_be_visible();
                visible.vertical = if automatic_v {
                    height > h - less(visible.horizontal, hcost)
                } else {
                    policies.vertical.may_be_visible()
                };
            }
        }
        Ok(visible)
    }

    // GTK allocate_child: the visible child takes the relative slot for the current bars.
    fn allocate_child(
        &self,
        child: &WidgetState,
        content: PixelRect,
        bars: BarMetrics,
    ) -> Result<PixelRect, ScrolledWindowError> {
        let state = self.state();
        let visible = self.inner.scroll_visibility.get();
        let overlay = self.inner.use_indicators.get();
        let relative = relative_rectangle(content, visible, &state, bars, overlay)?;
        child.size_allocate(gdk_rectangle(relative)?)?;
        Ok(relative)
    }

    /// GTK size_allocate at the window origin: guess, then reallocate the child until the axes
    /// settle visibility (both after repeated flips); indicators host bars at their origin.
    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), ScrolledWindowError> {
        let widget = self.widget();
        let local = GdkRectangle {
            x: 0,
            y: 0,
            width: allocation.width,
            height: allocation.height,
        };
        let content = pixel_rectangle(CssBoxExtents::of(&widget)?.content_box(local))?;
        let (hbar, vbar, spacing) = self.bar_requisitions()?;
        let bars = BarMetrics {
            height: hbar[1],
            width: vbar[0],
            spacing,
        };
        let state = self.state();
        let fixed = |policy: ScrolledWindowPolicy, current: bool| match policy {
            ScrolledWindowPolicy::Always => true,
            ScrolledWindowPolicy::Automatic => current,
            _ => false,
        };
        let current = self.inner.scroll_visibility.get();
        let mut visible = ScrolledWindowVisibility {
            horizontal: fixed(state.policies.horizontal, current.horizontal),
            vertical: fixed(state.policies.vertical, current.vertical),
        };
        let child = self
            .child()
            .map(|child| child.widget_state())
            .filter(WidgetState::is_visible);
        let mut relative = content;
        if let Some(child) = &child {
            visible = self.guess_visibility(child, content, bars, visible)?;
            self.inner.scroll_visibility.set(visible);
            let mut count = 0;
            loop {
                let previous = self.inner.scroll_visibility.get();
                relative = self.allocate_child(child, content, bars)?;
                // Explicit checks: the child may not re-emit unchanged adjustments.
                for index in 0..2 {
                    let axis = [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical][index];
                    if state.policy(axis) == ScrolledWindowPolicy::Automatic {
                        let numbers = self.axis(index).snapshot();
                        let shown = numbers.upper - numbers.lower > numbers.page_size;
                        let mut next = self.inner.scroll_visibility.get();
                        if index == 0 {
                            next.horizontal = shown;
                        } else {
                            next.vertical = shown;
                        }
                        self.inner.scroll_visibility.set(next);
                    }
                }
                let now = self.inner.scroll_visibility.get();
                let both_flipped =
                    previous.horizontal != now.horizontal && previous.vertical != now.vertical;
                if (count > 0 && both_flipped) || count > SCROLLED_WINDOW_VISIBILITY_RETRY_THRESHOLD
                {
                    self.inner.scroll_visibility.set(ScrolledWindowVisibility {
                        horizontal: true,
                        vertical: true,
                    });
                    relative = self.allocate_child(child, content, bars)?;
                    break;
                }
                count += 1;
                if previous == now {
                    break;
                }
            }
            visible = self.inner.scroll_visibility.get();
        } else {
            visible = ScrolledWindowVisibility {
                horizontal: state.policies.horizontal == ScrolledWindowPolicy::Always,
                vertical: state.policies.vertical == ScrolledWindowPolicy::Always,
            };
            self.inner.scroll_visibility.set(visible);
        }
        if child.is_none() {
            relative = relative_rectangle(content, visible, &state, bars, false)?;
        }
        let state = self.state();
        let overlay = self.inner.use_indicators.get();
        let inner = inner_rectangle(relative, self.scroll_border())?;
        let slots = [
            visible
                .horizontal
                .then(|| horizontal_rectangle(inner, state.placement, bars, overlay))
                .transpose()?,
            visible
                .vertical
                .then(|| vertical_rectangle(inner, &state, bars, overlay))
                .transpose()?,
        ];
        for (index, slot) in slots.into_iter().enumerate() {
            self.apply_indicator_visibility(index)?;
            let Some(slot) = slot else {
                continue;
            };
            let mut rectangle = gdk_rectangle(slot)?;
            if overlay {
                if let Some(window) = self.indicator_window(index) {
                    let [x, y, width, height] = [
                        rectangle.x,
                        rectangle.y,
                        rectangle.width.max(1),
                        rectangle.height.max(1),
                    ]
                    .map(f64::from);
                    crate::container::wait_window(
                        &window,
                        window.move_resize(x, y, width, height),
                    )?;
                }
                rectangle.x = 0;
                rectangle.y = 0;
            }
            self.inner.scrollbars[index]
                .widget()
                .size_allocate(rectangle)?;
        }
        let junction = match (slots, overlay) {
            ([Some(horizontal), Some(vertical)], false) => Some(PixelRect::new(
                vertical.x(),
                horizontal.y(),
                vertical.width(),
                horizontal.height(),
            )?),
            _ => None,
        };
        let layout = ScrolledWindowAllocation {
            bounds: content,
            viewport_slot: relative,
            inner,
            viewport: self.viewport().and_then(|viewport| viewport.allocation()),
            horizontal_scrollbar: slots[0],
            vertical_scrollbar: slots[1],
            junction,
            visibility: visible,
            use_overlay_indicators: overlay,
        };
        self.update(ScrolledWindowChangeKind::Allocated, |state| {
            state.allocation = Some(layout);
            true
        });
        self.check_attach_pan_gesture()
    }

    // Computed style of a CSS child node of the owner node (junction, undershoot, overshoot),
    // in the owner state, as GTK's save_named/save_to_node contexts resolve it.
    fn node_style(
        &self,
        name: &str,
        classes: &[&str],
    ) -> Result<crate::css::CssComputedStyle, ScrolledWindowError> {
        let widget = self.widget();
        let style = |error: crate::style_context::StyleContextError| {
            ScrolledWindowError::Style(Box::new(crate::widget::WidgetStyleError::Context(error)))
        };
        let flags = crate::widget_path::WidgetPathState::from_bits(widget.get_state_flags().bits())
            .map_err(|_| ScrolledWindowError::InvalidProperty)?;
        let context = widget
            .get_style_context()
            .map_err(|error| ScrolledWindowError::Style(Box::new(error)))?;
        let capture = context
            .capture()
            .and_then(|parent| parent.child(name, classes, flags))
            .map_err(style)?;
        Ok(capture.computed())
    }

    // Background and frame of one node box at an owner-window rectangle.
    fn paint_node(
        &self,
        context: &crate::widget::WidgetDrawContext,
        name: &str,
        classes: &[&str],
        rectangle: PixelRect,
    ) -> Result<(), ScrolledWindowError> {
        let origin = self.widget().allocation();
        let mut target = gdk_rectangle(rectangle)?;
        target.x = target.x.saturating_add(origin.x);
        target.y = target.y.saturating_add(origin.y);
        let style = self.node_style(name, classes)?;
        crate::container::draw_css_style_box(style, context, target)?;
        Ok(())
    }

    /// GTK render: node box (shadow frame), junction, children, undershoot and overshoot marks;
    /// decoration failures are retained so the children still paint.
    fn draw_class(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        let layout = self.state().allocation;
        let visible = self.inner.scroll_visibility.get();
        if visible.horizontal && visible.vertical && !self.inner.use_indicators.get() {
            let result = self.paint_junction(&draw.context);
            self.retain(result);
        }
        let drawn = crate::container::draw_container_children(draw)?;
        if let Some(layout) = layout {
            let result = self.paint_edges(&draw.context, layout.inner);
            self.retain(result);
        }
        Ok(drawn)
    }

    // The junction spans the vertical bar's columns and the horizontal bar's rows.
    fn paint_junction(
        &self,
        context: &crate::widget::WidgetDrawContext,
    ) -> Result<(), ScrolledWindowError> {
        let horizontal = self.inner.scrollbars[0].widget().allocation();
        let vertical = self.inner.scrollbars[1].widget().allocation();
        let junction = pixel_rectangle(GdkRectangle {
            x: vertical.x,
            y: horizontal.y,
            width: vertical.width,
            height: horizontal.height,
        })?;
        self.paint_node(context, JUNCTION_NODE, &[], junction)
    }

    fn paint_edges(
        &self,
        context: &crate::widget::WidgetDrawContext,
        inner: PixelRect,
    ) -> Result<(), ScrolledWindowError> {
        let sides = [(LEFT_CLASS, RIGHT_CLASS), (TOP_CLASS, BOTTOM_CLASS)];
        let mut marks = Vec::new();
        for (index, (start, end)) in sides.into_iter().enumerate() {
            let numbers = self.axis(index).snapshot();
            if numbers.value < numbers.upper - numbers.page_size {
                marks.push((UNDERSHOOT_NODE, end, UNDERSHOOT_SIZE));
            }
            if numbers.value > numbers.lower {
                marks.push((UNDERSHOOT_NODE, start, UNDERSHOOT_SIZE));
            }
        }
        let limit = SCROLLED_WINDOW_OVERSHOOT_DISTANCE;
        let overshoot = self
            .kinetic_overshoot()
            .map(|value| value.clamp(-limit, limit).trunc() as i32);
        for (amount, (start, end)) in overshoot.into_iter().zip(sides) {
            if amount > 0 {
                marks.push((OVERSHOOT_NODE, end, amount.unsigned_abs()));
            } else if amount < 0 {
                marks.push((OVERSHOOT_NODE, start, amount.unsigned_abs()));
            }
        }
        for (node, side, depth) in marks {
            self.paint_node(context, node, &[side], edge_rectangle(inner, side, depth)?)?;
        }
        Ok(())
    }

    fn indicator_window(&self, index: usize) -> Option<GdkWindow> {
        let native = self.inner.native.borrow();
        native.as_ref()?.indicators.get(index).cloned()
    }

    /// GTK realize: the owner window at the allocation, then one transparent hidden indicator
    /// window per scrollbar inside it; indicators then follow overlay scrolling.
    fn realize_class(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let window = crate::container::realize_own_window(widget, scrolled_window_events())?;
        let transparent = crate::color::GdkRgba::new(0.0, 0.0, 0.0, 0.0);
        let mut indicators = Vec::new();
        let created = (|| -> Result<(), WidgetNativeError> {
            for index in 0..2 {
                let slot = self.state().allocation.and_then(|layout| {
                    [layout.horizontal_scrollbar, layout.vertical_scrollbar][index]
                });
                let geometry = slot.and_then(|slot| gdk_rectangle(slot).ok()).map_or(
                    GdkRectangle {
                        x: 0,
                        y: 0,
                        width: 1,
                        height: 1,
                    },
                    |slot| GdkRectangle {
                        width: slot.width.max(1),
                        height: slot.height.max(1),
                        ..slot
                    },
                );
                let indicator = crate::container::create_widget_child_window(
                    widget,
                    &window,
                    geometry,
                    GdkEventMask::EXPOSURE,
                    false,
                )?;
                indicators.push(indicator.clone());
                indicator
                    .set_background_rgba(Some(transparent))
                    .map_err(WidgetNativeError::from)?;
            }
            Ok(())
        })();
        if let Err(error) = created {
            for indicator in &indicators {
                if widget.owns_registered_window(indicator) {
                    let _ = widget.unregister_window(indicator);
                }
                let _ = indicator.destroy_queued();
            }
            if widget.owns_registered_window(&window) {
                let _ = widget.unregister_window(&window);
            }
            let _ = window.destroy_queued();
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
            return Err(error);
        }
        self.inner
            .native
            .replace(Some(ScrolledNative { indicators }));
        self.realize_indicators();
        Ok(())
    }

    /// GTK unrealize: scrollbars leave the indicator windows, which are destroyed; indicator
    /// timers and fades reset.
    async fn unrealize_class(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.unrealize_indicators();
        for scrollbar in &self.inner.scrollbars {
            let scrollbar = scrollbar.widget();
            scrollbar.unrealize().await?;
            scrollbar.set_parent_window(None)?;
        }
        let windows = self
            .inner
            .native
            .borrow_mut()
            .as_mut()
            .map(|native| std::mem::take(&mut native.indicators))
            .unwrap_or_default();
        self.inner.native.replace(None);
        for window in &windows {
            crate::container::destroy_widget_child_window(widget, window).await?;
        }
        Ok(())
    }

    /// Moves a scrollbar into an indicator window (Some) or the owner window (None), unrealizing
    /// and realizing/mapping it again as GTK's unparent and set_parent do.
    fn reparent_scrollbar(
        &self,
        index: usize,
        window: Option<GdkWindow>,
    ) -> Result<(), ScrolledWindowError> {
        let scrollbar = self.inner.scrollbars[index].widget();
        if !scrollbar.get_realized() {
            scrollbar.set_parent_window(window)?;
            return Ok(());
        }
        let owner_window = self
            .widget()
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let worker = owner_window.native_display().worker();
        let wait = crate::gdk_window::GdkWindowError::Worker;
        worker
            .wait_native(scrollbar.unrealize())
            .map_err(wait)
            .map_err(WidgetNativeError::from)??;
        scrollbar.set_parent_window(window)?;
        if self.widget().get_realized() {
            scrollbar.realize()?;
        }
        if self.widget().get_mapped() && scrollbar.is_visible() && scrollbar.is_child_visible() {
            worker
                .wait_native(scrollbar.map())
                .map_err(wait)
                .map_err(WidgetNativeError::from)??;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScrolledWindowProperty {
    HorizontalAdjustment,
    VerticalAdjustment,
    HorizontalPolicy,
    VerticalPolicy,
    MinimumContentWidth,
    MinimumContentHeight,
    MaximumContentWidth,
    MaximumContentHeight,
    PropagateNaturalWidth,
    PropagateNaturalHeight,
    ShadowType,
    Placement,
    PlacementSet,
    KineticScrolling,
    OverlayScrolling,
}

#[derive(Clone)]
pub enum ScrolledWindowValue {
    Adjustment(Option<Adjustment>),
    Policy(ScrolledWindowPolicy),
    ContentSize(i32),
    Boolean(bool),
    Shadow(FrameShadowType),
    Placement(ScrolledWindowPlacement),
}

#[derive(Clone)]
pub struct ScrolledWindowPropertyChange {
    pub property: ScrolledWindowProperty,
    pub before: ScrolledWindowValue,
    pub after: ScrolledWindowValue,
}

impl ScrolledWindow {
    fn notify_property_change(
        &self,
        property: ScrolledWindowProperty,
        before: ScrolledWindowValue,
        after: ScrolledWindowValue,
    ) {
        use ScrolledWindowProperty as P;
        // overlay-scrolling and shadow-type notify from their setters.
        let name = match property {
            P::HorizontalAdjustment => Some("hadjustment"),
            P::VerticalAdjustment => Some("vadjustment"),
            P::HorizontalPolicy => Some("hscrollbar-policy"),
            P::VerticalPolicy => Some("vscrollbar-policy"),
            P::MinimumContentWidth => Some("min-content-width"),
            P::MinimumContentHeight => Some("min-content-height"),
            P::MaximumContentWidth => Some("max-content-width"),
            P::MaximumContentHeight => Some("max-content-height"),
            P::PropagateNaturalWidth => Some("propagate-natural-width"),
            P::PropagateNaturalHeight => Some("propagate-natural-height"),
            P::Placement => Some("window-placement"),
            P::PlacementSet => Some("window-placement-set"),
            P::KineticScrolling => Some("kinetic-scrolling"),
            P::ShadowType | P::OverlayScrolling => None,
        };
        if let Some(name) = name {
            self.widget().notify_property(name);
        }
        let change = ScrolledWindowPropertyChange {
            property,
            before,
            after,
        };
        self.inner.property_changed.emit(&change);
    }

    fn notify_properties(&self, before: &State, after: &State) {
        use ScrolledWindowProperty as P;
        use ScrolledWindowValue as V;
        let mut changed = Vec::new();
        if before.overlay_scrolling != after.overlay_scrolling {
            changed.push((
                P::OverlayScrolling,
                V::Boolean(before.overlay_scrolling),
                V::Boolean(after.overlay_scrolling),
            ));
        }
        let policies = [
            (P::HorizontalPolicy, WidgetLayoutAxis::Horizontal),
            (P::VerticalPolicy, WidgetLayoutAxis::Vertical),
        ];
        // gtk_scrolled_window_set_policy notifies both policies when either changes.
        let policy_changed = before.policies != after.policies;
        for (property, axis) in policies {
            if policy_changed {
                let values = (
                    V::Policy(before.policy(axis)),
                    V::Policy(after.policy(axis)),
                );
                changed.push((property, values.0, values.1));
            }
        }
        if before.placement != after.placement {
            changed.push((
                P::Placement,
                V::Placement(before.placement),
                V::Placement(after.placement),
            ));
        }
        if before.shadow != after.shadow {
            changed.push((
                P::ShadowType,
                V::Shadow(before.shadow),
                V::Shadow(after.shadow),
            ));
        }
        let sizing = [
            (
                WidgetLayoutAxis::Horizontal,
                [
                    P::MinimumContentWidth,
                    P::MaximumContentWidth,
                    P::PropagateNaturalWidth,
                ],
            ),
            (
                WidgetLayoutAxis::Vertical,
                [
                    P::MinimumContentHeight,
                    P::MaximumContentHeight,
                    P::PropagateNaturalHeight,
                ],
            ),
        ];
        for (axis, [minimum, maximum, natural]) in sizing {
            let (old, new) = (before.sizing(axis), after.sizing(axis));
            if old.stored[0] != new.stored[0] {
                let values = (old.stored[0], new.stored[0]);
                changed.push((minimum, V::ContentSize(values.0), V::ContentSize(values.1)));
            }
            if old.stored[1] != new.stored[1] {
                let values = (old.stored[1], new.stored[1]);
                changed.push((maximum, V::ContentSize(values.0), V::ContentSize(values.1)));
            }
            if old.propagate_natural != new.propagate_natural {
                let values = (old.propagate_natural, new.propagate_natural);
                changed.push((natural, V::Boolean(values.0), V::Boolean(values.1)));
            }
        }
        for (property, before, after) in changed {
            self.notify_property_change(property, before, after);
        }
    }

    pub fn property(&self, property: ScrolledWindowProperty) -> ScrolledWindowValue {
        use ScrolledWindowProperty as P;
        use ScrolledWindowValue as V;
        match property {
            P::HorizontalAdjustment => V::Adjustment(Some(self.hadjustment())),
            P::VerticalAdjustment => V::Adjustment(Some(self.vadjustment())),
            P::HorizontalPolicy => V::Policy(self.policies().horizontal),
            P::VerticalPolicy => V::Policy(self.policies().vertical),
            P::MinimumContentWidth => V::ContentSize(self.min_content_width()),
            P::MinimumContentHeight => V::ContentSize(self.min_content_height()),
            P::MaximumContentWidth => V::ContentSize(self.max_content_width()),
            P::MaximumContentHeight => V::ContentSize(self.max_content_height()),
            P::PropagateNaturalWidth => V::Boolean(self.propagate_natural_width()),
            P::PropagateNaturalHeight => V::Boolean(self.propagate_natural_height()),
            P::ShadowType => V::Shadow(self.shadow_type()),
            P::Placement => V::Placement(self.placement()),
            P::PlacementSet => V::Boolean(true),
            P::KineticScrolling => V::Boolean(self.get_kinetic_scrolling()),
            P::OverlayScrolling => V::Boolean(self.get_overlay_scrolling()),
        }
    }

    pub fn set_property(
        &self,
        property: ScrolledWindowProperty,
        value: ScrolledWindowValue,
    ) -> Result<(), ScrolledWindowError> {
        use ScrolledWindowProperty as P;
        use ScrolledWindowValue as V;
        // g_object_set freezes notify: each name emits once, newest first, at the end.
        let _freeze = self.widget().freeze_notify();
        match (property, value) {
            (P::HorizontalAdjustment, V::Adjustment(value)) => self.set_hadjustment(value),
            (P::VerticalAdjustment, V::Adjustment(value)) => self.set_vadjustment(value),
            (P::HorizontalPolicy, V::Policy(value)) => {
                let policies = self.policies();
                self.set_policies(ScrolledWindowPolicies {
                    horizontal: value,
                    ..policies
                })
            }
            (P::VerticalPolicy, V::Policy(value)) => {
                let policies = self.policies();
                self.set_policies(ScrolledWindowPolicies {
                    vertical: value,
                    ..policies
                })
            }
            (P::MinimumContentWidth, V::ContentSize(value)) => self.set_min_content_width(value),
            (P::MinimumContentHeight, V::ContentSize(value)) => self.set_min_content_height(value),
            (P::MaximumContentWidth, V::ContentSize(value)) => self.set_max_content_width(value),
            (P::MaximumContentHeight, V::ContentSize(value)) => self.set_max_content_height(value),
            (P::PropagateNaturalWidth, V::Boolean(value)) => {
                self.set_propagate_natural_width(value)
            }
            (P::PropagateNaturalHeight, V::Boolean(value)) => {
                self.set_propagate_natural_height(value)
            }
            (P::ShadowType, V::Shadow(value)) => self.set_shadow_type(value),
            (P::Placement, V::Placement(value)) => self.set_placement(value),
            (P::KineticScrolling, V::Boolean(enabled)) => self.set_kinetic_scrolling(enabled),
            (P::OverlayScrolling, V::Boolean(enabled)) => self.set_overlay_scrolling(enabled),
            // GTK3.10+ deliberately ignores this deprecated setter and always reads true.
            (P::PlacementSet, V::Boolean(_)) => Ok(()),
            _ => Err(ScrolledWindowError::InvalidProperty),
        }
    }

    /// gtk_scrolled_window_set_min/max_content_*: GTK's guard compares the pair only when
    /// neither is -1, so any other value is stored as written; a negative one acts as unset.
    fn write_limit(
        &self,
        axis: WidgetLayoutAxis,
        index: usize,
        value: i32,
    ) -> Result<(), ScrolledWindowError> {
        let mut sizing = self.sizing(axis);
        let other = sizing.stored[1 - index];
        let unset = UNSET_SCROLLED_WINDOW_CONTENT_SIZE;
        let inverted = if index == 0 {
            value > other
        } else {
            value < other
        };
        if value != unset && other != unset && inverted {
            return Err(ScrolledWindowError::InvalidSizing);
        }
        let limit = u32::try_from(value).ok();
        if limit.is_some_and(|limit| limit > MAX_PIXEL_COUNT) {
            return Err(ScrolledWindowError::InvalidSizing);
        }
        if index == 0 {
            sizing.minimum = limit;
        } else {
            sizing.maximum = limit;
        }
        // A negative partner is unset in effect, so no inversion remains.
        if sizing
            .minimum
            .zip(sizing.maximum)
            .is_some_and(|(low, high)| low > high)
        {
            return Err(ScrolledWindowError::InvalidSizing);
        }
        sizing.stored[index] = value;
        self.set_sizing(axis, sizing)
    }

    fn update_sizing(
        &self,
        axis: WidgetLayoutAxis,
        edit: impl FnOnce(&mut ScrolledWindowAxisSizing),
    ) -> Result<(), ScrolledWindowError> {
        let mut sizing = self.sizing(axis);
        edit(&mut sizing);
        self.set_sizing(axis, sizing)
    }

    pub fn set_min_content_width(&self, value: i32) -> Result<(), ScrolledWindowError> {
        self.write_limit(WidgetLayoutAxis::Horizontal, 0, value)
    }

    pub fn set_min_content_height(&self, value: i32) -> Result<(), ScrolledWindowError> {
        self.write_limit(WidgetLayoutAxis::Vertical, 0, value)
    }

    pub fn set_max_content_width(&self, value: i32) -> Result<(), ScrolledWindowError> {
        self.write_limit(WidgetLayoutAxis::Horizontal, 1, value)
    }

    pub fn set_max_content_height(&self, value: i32) -> Result<(), ScrolledWindowError> {
        self.write_limit(WidgetLayoutAxis::Vertical, 1, value)
    }

    pub fn set_propagate_natural_width(&self, value: bool) -> Result<(), ScrolledWindowError> {
        let axis = WidgetLayoutAxis::Horizontal;
        self.update_sizing(axis, |sizing| sizing.propagate_natural = value)
    }

    pub fn set_propagate_natural_height(&self, value: bool) -> Result<(), ScrolledWindowError> {
        let axis = WidgetLayoutAxis::Vertical;
        self.update_sizing(axis, |sizing| sizing.propagate_natural = value)
    }

    pub fn set_hadjustment(
        &self,
        adjustment: Option<Adjustment>,
    ) -> Result<(), ScrolledWindowError> {
        self.replace_adjustment(0, adjustment)
    }

    pub fn set_vadjustment(
        &self,
        adjustment: Option<Adjustment>,
    ) -> Result<(), ScrolledWindowError> {
        self.replace_adjustment(1, adjustment)
    }

    /// Attach a new (or zero) axis to the scrollbar and Scrollable child; visibility follows at
    /// once, the old axis loses animation and the new one gains the current policy.
    fn replace_adjustment(
        &self,
        index: usize,
        adjustment: Option<Adjustment>,
    ) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_live()?;
        let adjustment = adjustment.map_or_else(zero_axis, Ok)?;
        let before = self.axis(index);
        if before.same_owner(&adjustment) {
            return Ok(());
        }
        before.enable_animation(None, 0);
        self.inner.scrollbars[index].set_adjustment(Some(adjustment.clone()))?;
        self.adjustment_changed(index);
        if let Some(child) = self.child() {
            let axis = [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical][index];
            if let Some(scrollable) = child.scrollable() {
                let _composing = ComposingScope::enter(&self.inner.composing);
                scrollable
                    .set_scroll_adjustment(axis, Some(adjustment.clone()))
                    .map_err(ScrolledWindowError::Scrollable)?;
            }
        }
        self.update(ScrolledWindowChangeKind::Axes, |_| true);
        if self.animations_enabled() {
            let clock = match self.widget().bound_frame_clock()? {
                Some(clock) => Some(clock),
                None => self.inner.animation_clock.borrow().clone(),
            };
            if let Some(clock) = clock {
                adjustment.enable_animation(Some(&clock), SCROLLED_WINDOW_ANIMATION_DURATION_MS);
            }
        }
        let property = if index == 0 {
            ScrolledWindowProperty::HorizontalAdjustment
        } else {
            ScrolledWindowProperty::VerticalAdjustment
        };
        self.notify_property_change(
            property,
            ScrolledWindowValue::Adjustment(Some(before)),
            ScrolledWindowValue::Adjustment(Some(adjustment)),
        );
        Ok(())
    }

    fn animations_enabled(&self) -> bool {
        let widget = self.widget();
        widget.get_mapped()
            && widget.setting_boolean(
                SCROLLED_WINDOW_ANIMATION_SETTING,
                DEFAULT_SCROLLED_WINDOW_ANIMATIONS,
            )
    }

    /// Bind both axes to the mapped frame clock when animations are enabled, or disable their
    /// animation otherwise.
    pub async fn synchronize_scroll_animation(&self) -> Result<(), ScrolledWindowError> {
        let widget = self.widget();
        let clock = if widget.get_mapped() {
            widget
                .get_frame_clock()
                .await
                .map_err(ScrolledWindowError::Native)?
        } else {
            None
        };
        let enabled = self.animations_enabled();
        self.inner.animation_clock.replace(clock.clone());
        for index in 0..2 {
            if enabled {
                let duration = SCROLLED_WINDOW_ANIMATION_DURATION_MS;
                self.axis(index).enable_animation(clock.as_ref(), duration);
            } else {
                self.axis(index).enable_animation(None, 0);
            }
        }
        Ok(())
    }

    /// Emit scroll-child: handlers, then the class, then after-handlers; the last returned value
    /// wins and stop_scroll_child_emission ends the innermost emission.
    pub fn scroll_child(
        &self,
        request: ScrolledWindowScrollRequest,
    ) -> Result<bool, ScrolledWindowError> {
        self.widget().ensure_live()?;
        let (_frame, stopped) = EmissionFrame::enter(&self.inner.scroll_emissions);
        let ordinary = self.inner.scroll_requested.snapshot_ids();
        let after = self.inner.scroll_after.snapshot_ids();
        let mut result = false;
        let mut record = |_, value: bool| {
            result = value;
            false
        };
        self.inner
            .scroll_requested
            .emit_in(&request, &ordinary, &mut record, || stopped.get());
        if !stopped.get() {
            result = self.inner.class.scroll_child(self, request)?;
        }
        if !stopped.get() {
            let mut record = |_, value: bool| {
                result = value;
                false
            };
            self.inner
                .scroll_after
                .emit_in(&request, &after, &mut record, || stopped.get());
        }
        Ok(result)
    }

    pub fn stop_scroll_child_emission(&self) -> bool {
        stop_innermost(&self.inner.scroll_emissions)
    }

    /// Animate the visible (or External) axis by one step, page or to an end; page left/right
    /// keep GTK's step mapping. Adjustment owns scheduling and clamping.
    pub fn scroll_child_default(
        &self,
        request: ScrolledWindowScrollRequest,
    ) -> Result<bool, ScrolledWindowError> {
        let (action, horizontal) = match request.scroll {
            RangeAction::StepUp => (RangeAction::StepBackward, false),
            RangeAction::StepDown => (RangeAction::StepForward, false),
            RangeAction::StepLeft | RangeAction::PageLeft => (RangeAction::StepBackward, true),
            RangeAction::StepRight | RangeAction::PageRight => (RangeAction::StepForward, true),
            RangeAction::PageUp => (RangeAction::PageBackward, false),
            RangeAction::PageDown => (RangeAction::PageForward, false),
            RangeAction::None | RangeAction::Jump => return Ok(false),
            action => (action, request.horizontal),
        };
        let (axis, visible) = if horizontal {
            (
                WidgetLayoutAxis::Horizontal,
                self.inner.scroll_visibility.get().horizontal,
            )
        } else {
            (
                WidgetLayoutAxis::Vertical,
                self.inner.scroll_visibility.get().vertical,
            )
        };
        if !visible && self.state().policy(axis) != ScrolledWindowPolicy::External {
            return Ok(false);
        }
        let adjustment = self.axis(usize::from(!horizontal));
        let numbers = adjustment.snapshot();
        let value = match action {
            RangeAction::StepBackward => numbers.value - numbers.step_increment,
            RangeAction::StepForward => numbers.value + numbers.step_increment,
            RangeAction::PageBackward => numbers.value - numbers.page_increment,
            RangeAction::PageForward => numbers.value + numbers.page_increment,
            RangeAction::Start => numbers.lower,
            RangeAction::End => numbers.upper,
            _ => return Ok(false),
        };
        let value = value
            .min(numbers.upper - numbers.page_size)
            .max(numbers.lower);
        adjustment.animate_to_value(value)?;
        Ok(true)
    }

    /// Emit move-focus-out: handlers, then the class, then after-handlers. Returns whether the
    /// class moved focus.
    pub fn move_focus_out(
        &self,
        direction: impl Into<WidgetFocusDirection>,
    ) -> Result<bool, ScrolledWindowError> {
        self.widget().ensure_live()?;
        let direction = direction.into();
        let (_frame, stopped) = EmissionFrame::enter(&self.inner.focus_emissions);
        let ordinary = self.inner.focus_requested.snapshot_ids();
        let after = self.inner.focus_after.snapshot_ids();
        self.inner
            .focus_requested
            .emit_in(&direction, &ordinary, |_, ()| false, || stopped.get());
        let mut dispatched = false;
        if !stopped.get() {
            dispatched = self.inner.class.move_focus_out(self, direction)?;
        }
        if !stopped.get() {
            self.inner
                .focus_after
                .emit_in(&direction, &after, |_, ()| false, || stopped.get());
        }
        Ok(dispatched)
    }

    /// Move focus from the toplevel while this composition refuses its next focus request.
    pub fn move_focus_out_default(
        &self,
        direction: WidgetFocusDirection,
    ) -> Result<bool, ScrolledWindowError> {
        let root = self.widget().get_toplevel()?;
        if !root.is_toplevel() {
            return Ok(false);
        }
        self.inner.focus_out.set(true);
        let _exit = FocusExit(&self.inner.focus_out);
        root.move_focus(direction)?;
        Ok(true)
    }

    pub fn stop_move_focus_out_emission(&self) -> bool {
        stop_innermost(&self.inner.focus_emissions)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ScrolledWindowPropertyChange) + 'static,
    ) -> HandlerId {
        self.inner.property_changed.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.inner.property_changed.disconnect(handler)
    }

    pub fn connect_scroll_child(
        &self,
        callback: impl Fn(&ScrolledWindowScrollRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.scroll_requested.connect(callback)
    }

    pub fn connect_scroll_child_after(
        &self,
        callback: impl Fn(&ScrolledWindowScrollRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.scroll_after.connect(callback)
    }

    pub fn block_scroll_child_handler(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.scroll_requested.set_blocked(handler, blocked)
            || self.inner.scroll_after.set_blocked(handler, blocked)
    }

    pub fn disconnect_scroll_child(&self, handler: HandlerId) -> bool {
        self.inner.scroll_requested.disconnect(handler)
            || self.inner.scroll_after.disconnect(handler)
    }

    pub fn connect_move_focus_out(
        &self,
        callback: impl Fn(&WidgetFocusDirection) + 'static,
    ) -> HandlerId {
        self.inner.focus_requested.connect(callback)
    }

    pub fn connect_move_focus_out_after(
        &self,
        callback: impl Fn(&WidgetFocusDirection) + 'static,
    ) -> HandlerId {
        self.inner.focus_after.connect(callback)
    }

    pub fn block_move_focus_out_handler(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.focus_requested.set_blocked(handler, blocked)
            || self.inner.focus_after.set_blocked(handler, blocked)
    }

    pub fn disconnect_move_focus_out(&self, handler: HandlerId) -> bool {
        self.inner.focus_requested.disconnect(handler) || self.inner.focus_after.disconnect(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum KineticPhase {
    Decelerating,
    Overshooting,
    Finished,
}

/// One axis of GTK's kinetic scrolling: exponential deceleration inside the domain, then a
/// critically damped spring back to the crossed edge.
#[derive(Clone, Copy)]
struct KineticAxis {
    phase: KineticPhase,
    lower: f64,
    upper: f64,
    c1: f64,
    c2: f64,
    equilibrium: f64,
    time: f64,
    position: f64,
    velocity: f64,
}

impl KineticAxis {
    fn new(lower: f64, upper: f64, position: f64, velocity: f64) -> Self {
        let mut axis = Self {
            phase: KineticPhase::Decelerating,
            lower,
            upper,
            c1: position + velocity / SCROLLED_WINDOW_DECELERATION_FRICTION,
            c2: -velocity / SCROLLED_WINDOW_DECELERATION_FRICTION,
            equilibrium: 0.0,
            time: 0.0,
            position,
            velocity,
        };
        if position < lower {
            axis.overshoot(lower, position, velocity);
        } else if position > upper {
            axis.overshoot(upper, position, velocity);
        }
        axis
    }

    fn overshoot(&mut self, equilibrium: f64, position: f64, velocity: f64) {
        self.phase = KineticPhase::Overshooting;
        self.equilibrium = equilibrium;
        self.c1 = position - equilibrium;
        self.c2 = velocity + SCROLLED_WINDOW_OVERSHOOT_FRICTION / 2.0 * self.c1;
        self.time = 0.0;
    }

    /// Advance by delta seconds; returns whether motion continues.
    fn tick(&mut self, delta: f64) -> bool {
        match self.phase {
            KineticPhase::Decelerating => {
                let old_position = self.position;
                let old_time = self.time;
                self.time += delta;
                let exponential = (-SCROLLED_WINDOW_DECELERATION_FRICTION * self.time).exp();
                self.position = self.c1 + self.c2 * exponential;
                self.velocity = -SCROLLED_WINDOW_DECELERATION_FRICTION * self.c2 * exponential;
                if self.position < self.lower {
                    self.overshoot(self.lower, self.position, self.velocity);
                } else if self.position > self.upper {
                    self.overshoot(self.upper, self.position, self.velocity);
                } else if self.velocity.abs() < KINETIC_REST_VELOCITY
                    || old_time != 0.0
                        && (self.position - old_position).abs() < KINETIC_REST_VELOCITY
                {
                    self.phase = KineticPhase::Finished;
                    self.position = self.position.round();
                    self.velocity = 0.0;
                }
            }
            KineticPhase::Overshooting => {
                self.time += delta;
                let exponential = (-SCROLLED_WINDOW_OVERSHOOT_FRICTION / 2.0 * self.time).exp();
                let mut displacement = exponential * (self.c1 + self.c2 * self.time);
                // The spring operates in boundary-relative coordinates. Bound
                // that displacement, rather than comparing it with absolute adjustment bounds.
                let spring_limit = SCROLLED_WINDOW_OVERSHOOT_DISTANCE / 2.0;
                if displacement.abs() > spring_limit {
                    displacement = displacement.clamp(-spring_limit, spring_limit);
                    self.overshoot(self.equilibrium, self.equilibrium + displacement, 0.0);
                } else {
                    self.velocity = self.c2 * exponential
                        - SCROLLED_WINDOW_OVERSHOOT_FRICTION / 2.0 * displacement;
                }
                self.position = self.equilibrium + displacement;
                if displacement.abs() < KINETIC_REST_DISTANCE {
                    self.phase = KineticPhase::Finished;
                    self.position = self.equilibrium;
                    self.velocity = 0.0;
                }
            }
            KineticPhase::Finished => {}
        }
        self.phase != KineticPhase::Finished
    }
}

/// Scroll domain [lower, upper - page] of one axis, collapsed to lower for oversized pages.
fn kinetic_domain(adjustment: &Adjustment) -> (f64, f64) {
    let numbers = adjustment.snapshot();
    let upper = (numbers.upper - numbers.page_size).max(numbers.lower);
    (numbers.lower, upper)
}

/// Touch drag from start positions; press is the captured descendant event for replay.
#[derive(Clone)]
struct KineticDrag {
    start: [f64; 2],
    moved: bool,
    long_press_drag: bool,
    press: Option<Rc<KineticPress>>,
}

#[derive(Clone, Copy)]
struct KineticAnimation {
    axes: [Option<KineticAxis>; 2],
    last_time: Option<i64>,
}

struct KineticGestures {
    drag: Gesture,
    swipe: Gesture,
    long_press: Gesture,
    pan: Gesture,
}

impl KineticGestures {
    fn all(&self) -> [&Gesture; 4] {
        [&self.drag, &self.pan, &self.swipe, &self.long_press]
    }
}

// Gestures are attached to the owner widget; detach them with the composition.
impl Drop for KineticGestures {
    fn drop(&mut self) {
        for gesture in self.all() {
            let _ = gesture.controller().detach();
        }
    }
}

/// Kinetic state; positions include overshoot beyond the adjustment domain.
struct KineticState {
    enabled: Cell<bool>,
    capture_press: Cell<bool>,
    positions: Cell<[f64; 2]>,
    drag: RefCell<Option<KineticDrag>>,
    animation: RefCell<Option<KineticAnimation>>,
    gestures: RefCell<Option<KineticGestures>>,
    replay: RefCell<Option<Rc<dyn ScrolledWindowTouchReplay>>>,
    tick: Cell<Option<crate::widget::WidgetTickId>>,
    edge_overshot: Signal<ScrolledWindowEdge>,
    edge_overshot_after: Signal<ScrolledWindowEdge>,
    edge_overshot_emissions: RefCell<Vec<Rc<Cell<bool>>>>,
    scroll_history: RefCell<Vec<ScrollHistory>>,
    scroll_device: RefCell<Option<crate::gdk_device::GdkDevice>>,
    overshoot_timer: RefCell<Option<crate::context::RuntimeTimer>>,
}

/// One smooth-scroll delta (axes already swapped for Shift) at its event time.
#[derive(Clone, Copy)]
struct ScrollHistory {
    delta: [f64; 2],
    time: u32,
}

impl Default for KineticState {
    fn default() -> Self {
        Self {
            enabled: Cell::new(true),
            capture_press: Cell::new(true),
            positions: Cell::new([0.0; 2]),
            drag: RefCell::new(None),
            animation: RefCell::new(None),
            gestures: RefCell::new(None),
            replay: RefCell::new(None),
            tick: Cell::new(None),
            edge_overshot: Signal::new(),
            edge_overshot_after: Signal::new(),
            edge_overshot_emissions: RefCell::new(Vec::new()),
            scroll_history: RefCell::new(Vec::new()),
            scroll_device: RefCell::new(None),
            overshoot_timer: RefCell::new(None),
        }
    }
}

impl ScrolledWindow {
    pub fn get_kinetic_scrolling(&self) -> bool {
        self.inner.kinetic.enabled.get()
    }

    pub fn get_capture_button_press(&self) -> bool {
        self.inner.kinetic.capture_press.get()
    }

    pub fn set_capture_button_press(&self, capture: bool) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        self.inner.kinetic.capture_press.set(capture);
    }

    /// Enable or disable touch kinetic scrolling and its gesture propagation.
    pub fn set_kinetic_scrolling(&self, enabled: bool) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_live()?;
        if self.get_kinetic_scrolling() == enabled {
            return Ok(());
        }
        self.inner.kinetic.enabled.set(enabled);
        self.check_attach_pan_gesture()?;
        if !enabled {
            self.cancel_kinetic_activity();
        }
        let phase = if enabled {
            PropagationPhase::Capture
        } else {
            PropagationPhase::None
        };
        if let Some(gestures) = self.inner.kinetic.gestures.borrow().as_ref() {
            for gesture in gestures.all() {
                gesture.controller().set_propagation_phase(phase)?;
            }
        }
        self.notify_property_change(
            ScrolledWindowProperty::KineticScrolling,
            ScrolledWindowValue::Boolean(!enabled),
            ScrolledWindowValue::Boolean(enabled),
        );
        Ok(())
    }

    /// Current overshoot beyond each axis domain, in logical units.
    pub fn kinetic_overshoot(&self) -> [f64; 2] {
        let positions = self.inner.kinetic.positions.get();
        [0, 1].map(|index| {
            let (lower, upper) = kinetic_domain(&self.axis(index));
            positions[index] - positions[index].clamp(lower, upper)
        })
    }

    pub fn connect_edge_overshot(
        &self,
        callback: impl Fn(&ScrolledWindowEdge) + 'static,
    ) -> HandlerId {
        self.inner.kinetic.edge_overshot.connect(callback)
    }

    pub fn connect_edge_overshot_after(
        &self,
        callback: impl Fn(&ScrolledWindowEdge) + 'static,
    ) -> HandlerId {
        self.inner.kinetic.edge_overshot_after.connect(callback)
    }

    pub fn disconnect_edge_overshot(&self, handler: HandlerId) -> bool {
        self.inner.kinetic.edge_overshot.disconnect(handler)
            || self.inner.kinetic.edge_overshot_after.disconnect(handler)
    }

    pub fn set_edge_overshot_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        let kinetic = &self.inner.kinetic;
        kinetic.edge_overshot.set_blocked(handler, blocked)
            || kinetic.edge_overshot_after.set_blocked(handler, blocked)
    }

    pub fn stop_edge_overshot_emission(&self) -> bool {
        stop_innermost(&self.inner.kinetic.edge_overshot_emissions)
    }

    /// GTK registers this run-last signal without a class closure. Both phases are snapshotted
    /// before callbacks; stopping affects only the innermost emission.
    pub fn emit_edge_overshot(&self, edge: ScrolledWindowEdge) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        let kinetic = &self.inner.kinetic;
        let (_frame, stopped) = EmissionFrame::enter(&kinetic.edge_overshot_emissions);
        let normal = kinetic.edge_overshot.snapshot_ids();
        let after = kinetic.edge_overshot_after.snapshot_ids();
        kinetic
            .edge_overshot
            .emit_in(&edge, &normal, |_, ()| false, || stopped.get());
        if !stopped.get() {
            kinetic
                .edge_overshot_after
                .emit_in(&edge, &after, |_, ()| false, || stopped.get());
        }
    }

    /// Whether scroll/touch motion may move this axis: non-Never policy with External, a
    /// displayed scrollbar, or overflowing content (`upper - lower > page_size`).
    fn may_kinetic_scroll(&self, index: usize) -> bool {
        let state = self.state();
        let (axis, visible) = match (index, state.allocation) {
            (0, allocation) => (
                WidgetLayoutAxis::Horizontal,
                allocation.is_some_and(|allocation| allocation.visibility.horizontal),
            ),
            (_, allocation) => (
                WidgetLayoutAxis::Vertical,
                allocation.is_some_and(|allocation| allocation.visibility.vertical),
            ),
        };
        let policy = state.policy(axis);
        if policy == ScrolledWindowPolicy::Never {
            return false;
        }
        if policy == ScrolledWindowPolicy::External || visible {
            return true;
        }
        let adjustment = self.axis(index).snapshot();
        adjustment.upper - adjustment.lower > adjustment.page_size + 0.5
    }

    fn cancel_kinetic_activity(&self) {
        let kinetic = &self.inner.kinetic;
        kinetic.drag.replace(None);
        kinetic.animation.replace(None);
        if let Some(tick) = kinetic.tick.take() {
            self.widget().remove_tick_callback(tick);
        }
    }

    /// Stop drag and deceleration and resynchronize positions with the adjustments.
    pub fn cancel_kinetic_scrolling(&self) -> Result<(), ScrolledWindowError> {
        self.cancel_kinetic_activity();
        let values = [self.axis(0).snapshot().value, self.axis(1).snapshot().value];
        self.inner.kinetic.positions.set(values);
        self.widget().queue_draw()?;
        Ok(())
    }

    /// Run a gesture-driven kinetic step; a failure cancels kinetic scrolling.
    fn kinetic_step(&self, step: impl FnOnce() -> Result<(), ScrolledWindowError>) {
        if step().is_err() {
            let _ = self.cancel_kinetic_scrolling();
        }
    }

    /// Move one axis to a position clamped to the overshoot range; the adjustment receives the
    /// in-domain value and reaching the overshoot limit may emit edge-overshot.
    fn set_kinetic_position(
        &self,
        index: usize,
        value: f64,
        emit_overshot: bool,
    ) -> Result<(), ScrolledWindowError> {
        if !value.is_finite() {
            return Err(ScrolledWindowError::ArithmeticOverflow);
        }
        let adjustment = self.axis(index);
        let (lower, upper) = kinetic_domain(&adjustment);
        let minimum = lower - SCROLLED_WINDOW_OVERSHOOT_DISTANCE;
        let maximum = upper + SCROLLED_WINDOW_OVERSHOOT_DISTANCE;
        let value = value.clamp(minimum, maximum);
        let mut positions = self.inner.kinetic.positions.get();
        if positions[index] == value {
            return Ok(());
        }
        positions[index] = value;
        self.inner.kinetic.positions.set(positions);
        adjustment.set_value(value)?;
        self.widget().queue_draw()?;
        let edge = match (value == minimum, value == maximum, index) {
            (true, _, 0) => ScrolledWindowEdge::Left,
            (true, _, _) => ScrolledWindowEdge::Top,
            (_, true, 0) => ScrolledWindowEdge::Right,
            (_, true, _) => ScrolledWindowEdge::Bottom,
            _ => return Ok(()),
        };
        if emit_overshot {
            self.emit_edge_overshot(self.mirror_edge(edge));
        }
        Ok(())
    }

    /// The pan gesture only claims touches when exactly one axis can scroll kinetically.
    fn check_attach_pan_gesture(&self) -> Result<(), ScrolledWindowError> {
        let Some(pan) = self
            .inner
            .kinetic
            .gestures
            .borrow()
            .as_ref()
            .map(|g| g.pan.clone())
        else {
            return Ok(());
        };
        let horizontal = self.may_kinetic_scroll(0);
        let vertical = self.may_kinetic_scroll(1);
        let phase = if self.get_kinetic_scrolling() && horizontal != vertical {
            pan.set_orientation(if horizontal {
                BoxOrientation::Horizontal
            } else {
                BoxOrientation::Vertical
            });
            PropagationPhase::Capture
        } else {
            PropagationPhase::None
        };
        pan.controller().set_propagation_phase(phase)?;
        Ok(())
    }

    /// A cancelled long press denies a pressed sequence and otherwise turns the drag into a
    /// long-press drag.
    fn kinetic_long_press_cancelled(&self, gesture: &Gesture) -> Result<(), ScrolledWindowError> {
        use crate::gdk_event::GdkEventType;
        let sequence = gesture.get_last_updated_sequence();
        let Some(event) = gesture.get_last_event(sequence) else {
            return Ok(());
        };
        match event.get_event_type() {
            GdkEventType::TouchBegin | GdkEventType::ButtonPress => {
                gesture.set_sequence_state(sequence, EventSequenceState::Denied)?;
            }
            GdkEventType::TouchEnd | GdkEventType::ButtonRelease => {}
            _ => {
                if let Some(drag) = self.inner.kinetic.drag.borrow_mut().as_mut() {
                    drag.long_press_drag = true;
                }
            }
        }
        Ok(())
    }

    fn install_kinetic_gestures(&self) -> Result<(), ScrolledWindowError> {
        let widget = self.widget();
        let drag = crate::gesture::GestureDrag::new(&widget)?.gesture();
        let pan =
            crate::gesture::GesturePan::new_with_orientation(&widget, BoxOrientation::Horizontal)?
                .gesture();
        let swipe = crate::gesture::GestureSwipe::new(&widget)?.gesture();
        let long_press = crate::gesture::GestureLongPress::new(&widget)?.gesture();
        let gestures = KineticGestures {
            drag: drag.clone(),
            swipe: swipe.clone(),
            long_press: long_press.clone(),
            pan: pan.clone(),
        };
        pan.set_orientation(BoxOrientation::Vertical);
        for gesture in gestures.all() {
            gesture.set_touch_only(true);
            gesture
                .controller()
                .set_propagation_phase(PropagationPhase::Capture)?;
            if !std::ptr::eq(gesture, &gestures.drag) {
                gesture.group(&drag)?;
            }
        }
        let (owner, weak) = (self.downgrade(), drag.downgrade());
        drag.connect_drag_begin(move |point| {
            if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                owner.kinetic_step(|| owner.begin_kinetic_drag(&gesture, *point));
            }
        });
        let (owner, weak) = (self.downgrade(), drag.downgrade());
        drag.connect_drag_update(move |offset| {
            if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                owner.kinetic_step(|| owner.update_kinetic_drag(&gesture, *offset));
            }
        });
        let (owner, weak) = (self.downgrade(), drag.downgrade());
        drag.connect_drag_end(move |_| {
            if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                owner.kinetic_step(|| owner.end_kinetic_drag(&gesture));
            }
        });
        let owner = self.downgrade();
        drag.connect_cancel(move |_| with_owner(&owner, ScrolledWindow::cancel_kinetic_activity));
        let owner = self.downgrade();
        swipe.connect_swipe(move |velocity| {
            with_owner(&owner, |owner| {
                owner.kinetic_step(|| owner.start_kinetic_deceleration([-velocity.x, -velocity.y]));
            });
        });
        let (owner, weak) = (self.downgrade(), long_press.downgrade());
        long_press.connect_long_pressed(move |_| {
            if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                owner.kinetic_step(|| {
                    let sequence = gesture.get_current_sequence();
                    gesture.set_sequence_state(sequence, EventSequenceState::Denied)?;
                    Ok(())
                });
            }
        });
        let (owner, weak) = (self.downgrade(), long_press.downgrade());
        long_press.connect_cancelled(move |_| {
            if let (Some(owner), Some(gesture)) = (owner.upgrade(), weak.upgrade()) {
                owner.kinetic_step(|| owner.kinetic_long_press_cancelled(&gesture));
            }
        });
        self.inner.kinetic.gestures.replace(Some(gestures));
        Ok(())
    }

    /// Start a touchscreen drag outside the scrollbars on an allocated, scrollable composition;
    /// other presses are denied. A capturing press claims the sequence immediately.
    fn begin_kinetic_drag(
        &self,
        gesture: &Gesture,
        point: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), ScrolledWindowError> {
        self.widget().ensure_interactive()?;
        if !self.get_kinetic_scrolling() {
            return Ok(());
        }
        let event = gesture.get_last_event(gesture.get_current_sequence());
        let touchscreen = event
            .as_ref()
            .and_then(|event| event.get_source_device())
            .is_some_and(|device| {
                device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            });
        let allocation = self.state().allocation;
        let inside_bar = allocation.is_some_and(|allocation| {
            let (x, y) = (point.x, point.y);
            [
                allocation.horizontal_scrollbar,
                allocation.vertical_scrollbar,
            ]
            .into_iter()
            .flatten()
            .any(|rect| {
                x >= rect.x() as f64
                    && x < rect.right() as f64
                    && y >= rect.y() as f64
                    && y < rect.bottom() as f64
            })
        });
        let scrollable = self.may_kinetic_scroll(0) || self.may_kinetic_scroll(1);
        if !touchscreen || allocation.is_none() || inside_bar || !scrollable {
            gesture.set_state(EventSequenceState::Denied)?;
            return Ok(());
        }
        self.cancel_kinetic_activity();
        let press = match &event {
            Some(event) => self.capture_kinetic_press(event)?,
            None => None,
        };
        let capture = press.as_ref().is_some_and(|press| press.captured);
        self.inner.kinetic.drag.replace(Some(KineticDrag {
            start: self.inner.kinetic.positions.get(),
            moved: false,
            long_press_drag: false,
            press,
        }));
        if capture {
            gesture.set_state(EventSequenceState::Claimed)?;
        }
        Ok(())
    }

    /// Follow a drag past the GTK drag threshold; the first real move cancels a non-capturing
    /// descendant press before the sequence is claimed.
    fn update_kinetic_drag(
        &self,
        gesture: &Gesture,
        offset: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), ScrolledWindowError> {
        let Some(mut drag) = self.inner.kinetic.drag.borrow().clone() else {
            return Ok(());
        };
        if !offset.x.is_finite() || !offset.y.is_finite() {
            return Err(ScrolledWindowError::ArithmeticOverflow);
        }
        if !drag.moved && offset.x.abs().max(offset.y.abs()) < SCROLLED_WINDOW_DRAG_THRESHOLD {
            return Ok(());
        }
        let first_move = !drag.moved;
        drag.moved = true;
        self.inner.kinetic.drag.replace(Some(drag.clone()));
        if first_move {
            let press = drag.press.as_ref().filter(|press| !press.captured);
            let event = gesture.get_last_event(gesture.get_current_sequence());
            if let (Some(press), Some(event)) = (press, event) {
                press.cancel(&event)?;
            }
        }
        gesture.set_state(EventSequenceState::Claimed)?;
        for (index, offset) in [offset.x, offset.y].into_iter().enumerate() {
            if self.may_kinetic_scroll(index) {
                self.set_kinetic_position(index, drag.start[index] - offset, true)?;
            }
        }
        Ok(())
    }

    /// A drag that never moved replays a captured press to its target and is denied; otherwise
    /// deceleration starts from rest (springing back from any overshoot).
    fn end_kinetic_drag(&self, gesture: &Gesture) -> Result<(), ScrolledWindowError> {
        let drag = self.inner.kinetic.drag.take();
        if drag
            .as_ref()
            .is_some_and(|drag| drag.moved || drag.long_press_drag)
        {
            return self.start_kinetic_deceleration([0.0; 2]);
        }
        let press = drag
            .and_then(|drag| drag.press)
            .filter(|press| press.captured);
        let event = gesture.get_last_event(gesture.get_current_sequence());
        if let (Some(press), Some(event)) = (press, event) {
            press.replay(&event)?;
        }
        gesture.set_state(EventSequenceState::Denied)?;
        Ok(())
    }

    /// Start frame-clock deceleration with the given logical velocity per axis.
    pub fn start_kinetic_deceleration(
        &self,
        velocity: [f64; 2],
    ) -> Result<(), ScrolledWindowError> {
        if !self.get_kinetic_scrolling() {
            return Ok(());
        }
        self.start_deceleration(velocity)
    }

    // Shared GTK start_deceleration for touch release and scroll-event deceleration.
    fn start_deceleration(&self, velocity: [f64; 2]) -> Result<(), ScrolledWindowError> {
        if velocity.into_iter().any(|value| !value.is_finite()) {
            return Err(ScrolledWindowError::ArithmeticOverflow);
        }
        self.cancel_kinetic_activity();
        let positions = self.inner.kinetic.positions.get();
        let axes = [0, 1].map(|index| {
            let (lower, upper) = kinetic_domain(&self.axis(index));
            let position = positions[index];
            let moving = velocity[index] != 0.0 || position < lower || position > upper;
            (self.may_kinetic_scroll(index) && moving)
                .then(|| KineticAxis::new(lower, upper, position, velocity[index]))
        });
        if axes.iter().all(Option::is_none) {
            return Ok(());
        }
        let last_time = self
            .widget()
            .bound_frame_clock()?
            .map(|clock| clock.get_frame_time())
            .transpose()
            .map_err(|_| ScrolledWindowError::ArithmeticOverflow)?;
        self.inner
            .kinetic
            .animation
            .replace(Some(KineticAnimation { axes, last_time }));
        let owner = self.downgrade();
        let id = self.widget().add_tick_callback(move |tick| {
            let Some(owner) = owner.upgrade() else {
                return false;
            };
            owner.tick_kinetic(&tick.clock).unwrap_or_else(|_| {
                let _ = owner.cancel_kinetic_scrolling();
                false
            })
        })?;
        self.inner.kinetic.tick.set(Some(id));
        Ok(())
    }

    /// Advance both axes to the clock's frame time; returns whether motion continues.
    fn tick_kinetic(
        &self,
        clock: &crate::frame_pacing::GdkFrameClock,
    ) -> Result<bool, ScrolledWindowError> {
        let Some(mut animation) = *self.inner.kinetic.animation.borrow() else {
            return Ok(false);
        };
        let now = clock
            .get_frame_time()
            .map_err(|_| ScrolledWindowError::ArithmeticOverflow)?;
        let elapsed = animation
            .last_time
            .map_or(0, |previous| now.saturating_sub(previous).max(0));
        animation.last_time = Some(now);
        for index in 0..2 {
            if let Some(mut axis) = animation.axes[index] {
                let active = axis.tick(elapsed as f64 / KINETIC_MICROSECONDS_PER_SECOND);
                self.set_kinetic_position(index, axis.position, false)?;
                animation.axes[index] = active.then_some(axis);
            }
        }
        let active = animation.axes.iter().any(Option::is_some);
        self.inner
            .kinetic
            .animation
            .replace(active.then_some(animation));
        if !active {
            self.inner.kinetic.tick.set(None);
        }
        Ok(active)
    }
}

/// Overlay indicator for one scrollbar. The scrollbar itself is the indicator surface: a hidden
/// surface clears its child-visible flag, and fading drives its widget opacity.
#[derive(Default)]
struct Indicator {
    installed: bool,
    shown: bool,
    window_shown: bool,
    over: bool,
    current: f64,
    source: f64,
    target: f64,
    fade_start: Option<i64>,
    tick: Option<crate::widget::WidgetTickId>,
    conceal_timer: Option<crate::context::RuntimeTimer>,
    over_timer: Option<crate::context::RuntimeTimer>,
    last_scroll: Option<std::time::Instant>,
}

/// Capture-phase observer of descendant motion, leave and scroll events (GTK captured-event).
struct IndicatorCapture(WeakScrolledWindow);

impl crate::event_controller::EventControllerClass for IndicatorCapture {
    fn handle_event(
        &self,
        controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ControllerError> {
        if let Some(owner) = self.0.upgrade() {
            owner.captured_event(controller, event);
        }
        Ok(false)
    }
}

fn ease_out_cubic(progress: f64) -> f64 {
    let remaining = progress - 1.0;
    remaining * remaining * remaining + 1.0
}

impl ScrolledWindow {
    /// GTK update_use_indicators: the overlay preference, gtk-overlay-scrolling and the
    /// environment veto; a change installs or removes realized indicators and queues a resize.
    fn update_use_indicators(&self) {
        let use_indicators = self.use_overlay_indicators();
        if self.inner.use_indicators.replace(use_indicators) == use_indicators {
            return;
        }
        if self.widget().get_realized() {
            for index in 0..2 {
                if use_indicators {
                    self.setup_indicator(index);
                } else {
                    self.remove_indicator(index);
                }
            }
        }
        let _ = self.widget().queue_resize();
    }

    // Realize installs indicators when overlay scrolling is in use and follows setting changes.
    fn realize_indicators(&self) {
        if let Ok(Some(settings)) = self.widget().bound_settings() {
            let weak = self.downgrade();
            let handler = settings.connect_changed(move |notification| {
                if notification.name == crate::settings::OVERLAY_SCROLLING_SETTING {
                    with_owner(&weak, ScrolledWindow::update_use_indicators);
                }
            });
            let retired = self.inner.settings_watch.replace(Some((settings, handler)));
            if let Some((settings, handler)) = retired {
                settings.disconnect(handler);
            }
        }
        self.inner.use_indicators.set(self.use_overlay_indicators());
        let _ = self.widget().queue_resize();
        for index in 0..2 {
            if self.inner.use_indicators.get() {
                self.setup_indicator(index);
            } else {
                self.remove_indicator(index);
            }
        }
    }

    // GTK indicator_reset at unrealize: timers, fade and hover state are dropped.
    fn unrealize_indicators(&self) {
        if let Some((settings, handler)) = self.inner.settings_watch.take() {
            settings.disconnect(handler);
        }
        for index in 0..2 {
            let (tick, timers) = {
                let mut indicator = self.inner.indicators[index].borrow_mut();
                let timers = (indicator.conceal_timer.take(), indicator.over_timer.take());
                let tick = indicator.tick.take();
                *indicator = Indicator::default();
                (tick, timers)
            };
            drop(timers);
            if let Some(tick) = tick {
                self.inner.scrollbars[index]
                    .widget()
                    .remove_tick_callback(tick);
            }
            let _ = self.apply_indicator_visibility(index);
        }
    }

    fn setup_indicator(&self, index: usize) {
        {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            indicator.installed = true;
            indicator.shown = false;
            indicator.current = 0.0;
        }
        let scrollbar = self.inner.scrollbars[index].widget();
        if let Some(window) = self.indicator_window(index) {
            let result = self.reparent_scrollbar(index, Some(window));
            self.retain(result);
        }
        if let Ok(context) = scrollbar.get_style_context() {
            let _ = context.add_class(OVERLAY_INDICATOR_CLASS);
        }
        let _ = self.apply_indicator_visibility(index);
        let _ = scrollbar.set_opacity(0.0);
    }

    fn remove_indicator(&self, index: usize) {
        let (tick, timers) = {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            if !indicator.installed {
                return;
            }
            indicator.installed = false;
            indicator.shown = false;
            indicator.current = 1.0;
            (
                indicator.tick.take(),
                (indicator.conceal_timer.take(), indicator.over_timer.take()),
            )
        };
        drop(timers);
        let scrollbar = self.inner.scrollbars[index].widget();
        if let Some(tick) = tick {
            scrollbar.remove_tick_callback(tick);
        }
        if let Ok(context) = scrollbar.get_style_context() {
            context.remove_class(OVERLAY_INDICATOR_CLASS);
        }
        if self.indicator_window(index).is_some() {
            let result = self.reparent_scrollbar(index, None);
            self.retain(result);
        }
        let _ = self.apply_indicator_visibility(index);
        let _ = scrollbar.set_opacity(1.0);
    }

    /// Scrollbar child-visible = display decision and installed surface shown; a realized
    /// indicator window shows exactly while that surface does (GTK indicator_set_fade).
    fn apply_indicator_visibility(&self, index: usize) -> Result<(), ScrolledWindowError> {
        let displayed = self.inner.scroll_visibility.get();
        let displayed = if index == 0 {
            displayed.horizontal
        } else {
            displayed.vertical
        };
        let (surface, window_change) = {
            let indicator = self.inner.indicators[index].borrow();
            let raised = indicator.installed && indicator.shown;
            let change = (indicator.window_shown != raised).then_some(raised);
            (!indicator.installed || indicator.shown, change)
        };
        if let (Some(raised), Some(window)) = (window_change, self.indicator_window(index)) {
            if raised {
                crate::container::wait_window(&window, window.show())?;
            } else {
                crate::container::wait_window(&window, window.hide())?;
            }
            self.inner.indicators[index].borrow_mut().window_shown = raised;
        }
        let widget = self.inner.scrollbars[index].widget();
        let change =
            widget.commit_child_visible_for_parent(self.inner.owner, displayed && surface)?;
        if let Some(change) = change {
            widget.emit_child_visible_change(change);
        }
        Ok(())
    }

    fn timeout(
        &self,
        milliseconds: u64,
        callback: impl FnMut() + 'static,
    ) -> Option<crate::context::RuntimeTimer> {
        let runtime = self.widget().timer_event_runtime().ok()??;
        let service = runtime.timing_service()?.upgrade()?;
        service.timeout(milliseconds, callback).ok()
    }

    /// GTK indicator_set_fade: show the surface (arming the conceal poll) while fading in or
    /// shown, hide it once fully faded out, and mirror the fade into the scrollbar opacity.
    fn indicator_set_fade(&self, index: usize, position: f64) {
        let (changed, show, hide) = {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            let changed = indicator.current != position;
            indicator.current = position;
            let visible = indicator.current != 0.0 || indicator.target != 0.0;
            let show = visible && !indicator.shown;
            let hide = !visible && indicator.shown && indicator.conceal_timer.is_some();
            if show || hide {
                indicator.shown = show;
            }
            (changed, show, hide.then(|| indicator.conceal_timer.take()))
        };
        if show {
            let weak = self.downgrade();
            let timer = self.timeout(INDICATOR_FADE_OUT_TIME_MS, move || {
                with_owner(&weak, |owner| owner.maybe_hide_indicator(index));
            });
            self.inner.indicators[index].borrow_mut().conceal_timer = timer;
        }
        let hidden = hide.is_some();
        drop(hide);
        if show || hidden {
            let _ = self.apply_indicator_visibility(index);
        }
        if changed {
            let scrollbar = self.inner.scrollbars[index].widget();
            let _ = scrollbar.set_opacity(position);
            let _ = scrollbar.queue_draw();
        }
    }

    /// Reveal immediately. Only a visible fade-out needs frame callbacks.
    fn indicator_start_fade(&self, index: usize, target: f64) {
        {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            if !indicator.installed || indicator.target == target {
                return;
            }
            indicator.target = target;
        }
        let scrollbar = self.inner.scrollbars[index].widget();
        let animate = target == 0.0
            && scrollbar.get_mapped()
            && scrollbar.setting_boolean(
                SCROLLED_WINDOW_ANIMATION_SETTING,
                DEFAULT_SCROLLED_WINDOW_ANIMATIONS,
            );
        if !animate {
            let tick = self.inner.indicators[index].borrow_mut().tick.take();
            if let Some(tick) = tick {
                scrollbar.remove_tick_callback(tick);
            }
            self.indicator_set_fade(index, target);
            return;
        }
        let ticking = {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            indicator.source = indicator.current;
            indicator.fade_start = None;
            indicator.tick.is_some()
        };
        if ticking {
            return;
        }
        let weak = self.downgrade();
        let tick = scrollbar.add_tick_callback(move |tick| {
            let Some(owner) = weak.upgrade() else {
                return false;
            };
            let Ok(now) = tick.clock.get_frame_time() else {
                return false;
            };
            owner.indicator_fade_tick(index, now)
        });
        if let Ok(tick) = tick {
            self.inner.indicators[index].borrow_mut().tick = Some(tick);
        }
    }

    // One fade frame: the first frame anchors the progress clock; returns whether to continue.
    fn indicator_fade_tick(&self, index: usize, now: i64) -> bool {
        let (progress, source, target) = {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            let start = *indicator.fade_start.get_or_insert(now);
            let elapsed = now.saturating_sub(start).max(0) as f64;
            let progress = (elapsed / INDICATOR_FADE_OUT_DURATION_US).min(1.0);
            (progress, indicator.source, indicator.target)
        };
        let eased = ease_out_cubic(progress);
        self.indicator_set_fade(index, source + eased * (target - source));
        if progress >= 1.0 {
            self.inner.indicators[index].borrow_mut().tick = None;
            return false;
        }
        true
    }

    // Conceal poll: fade out after two seconds without scrolling unless hovered.
    fn maybe_hide_indicator(&self, index: usize) {
        let idle = {
            let indicator = self.inner.indicators[index].borrow();
            !indicator.over
                && indicator
                    .last_scroll
                    .is_none_or(|last| last.elapsed() >= INDICATOR_FADE_OUT_DELAY)
        };
        if idle {
            self.indicator_start_fade(index, 0.0);
        }
        let weak = self.downgrade();
        let rearm = self.inner.indicators[index]
            .borrow()
            .conceal_timer
            .is_some();
        if rearm {
            let timer = self.timeout(INDICATOR_FADE_OUT_TIME_MS, move || {
                with_owner(&weak, |owner| owner.maybe_hide_indicator(index));
            });
            let mut indicator = self.inner.indicators[index].borrow_mut();
            if indicator.conceal_timer.is_some() {
                indicator.conceal_timer = timer;
            }
        }
    }

    fn indicator_value_changed(&self, index: usize) {
        self.inner.indicators[index].borrow_mut().last_scroll = Some(std::time::Instant::now());
        self.indicator_start_fade(index, 1.0);
    }

    /// GTK indicator_set_over: toggles the hovering class, which widens the themed indicator.
    fn indicator_set_over(&self, index: usize, over: bool) {
        let timer = {
            let mut indicator = self.inner.indicators[index].borrow_mut();
            let timer = indicator.over_timer.take();
            if indicator.over == over {
                return;
            }
            indicator.over = over;
            timer
        };
        drop(timer);
        let scrollbar = self.inner.scrollbars[index].widget();
        if let Ok(context) = scrollbar.get_style_context() {
            if over {
                let _ = context.add_class(INDICATOR_HOVERING_CLASS);
            } else {
                context.remove_class(INDICATOR_HOVERING_CLASS);
            }
        }
        let _ = scrollbar.queue_resize();
    }

    // Distance test against the indicator rectangle in widget coordinates; the vertical bar
    // mirrors its slop side for right-to-left layouts.
    fn event_close_to_indicator(&self, index: usize, x: f64, y: f64) -> bool {
        let Some(allocation) = self.state().allocation else {
            return false;
        };
        let rect = if index == 0 {
            allocation.horizontal_scrollbar
        } else {
            allocation.vertical_scrollbar
        };
        let Some(rect) = rect else {
            return false;
        };
        let distance = if self.inner.indicators[index].borrow().over {
            INDICATOR_FAR_DISTANCE
        } else {
            INDICATOR_CLOSE_DISTANCE
        } as f64;
        let (start_x, start_y) = (rect.x() as f64, rect.y() as f64);
        if index == 0 {
            return y >= start_y - distance && y < start_y + f64::from(rect.height()) + distance;
        }
        let end = start_x + f64::from(rect.width()) + distance;
        if self.widget().direction() == WidgetLayoutDirection::RightToLeft {
            x >= start_x - distance && x < end
        } else {
            x <= end && x > start_x - distance
        }
    }

    /// GTK check_update_scrollbar_proximity: hover at once on the bar, after a short delay when
    /// close to it (not over the other bar), otherwise clear; returns closeness.
    fn check_update_scrollbar_proximity(
        &self,
        index: usize,
        event: &crate::gdk_event::GdkEvent,
        point: (f64, f64),
        target: Option<&WidgetState>,
    ) -> bool {
        let leave = event.get_event_type() == crate::gdk_event::GdkEventType::LeaveNotify;
        let close = self.event_close_to_indicator(index, point.0, point.1);
        let bar = |slot: usize| {
            target.is_some_and(|target| {
                target.shares_state_with(&self.inner.scrollbars[slot].widget())
            })
        };
        let on_scrollbar = bar(index) && !leave;
        let on_other = !on_scrollbar && !leave && (bar(0) || bar(1));
        drop(self.inner.indicators[index].borrow_mut().over_timer.take());
        if on_scrollbar {
            self.indicator_set_over(index, true);
        } else if close && !on_other {
            let weak = self.downgrade();
            let timer = self.timeout(INDICATOR_HOVER_DELAY_MS, move || {
                with_owner(&weak, |owner| owner.indicator_set_over(index, true));
            });
            self.inner.indicators[index].borrow_mut().over_timer = timer;
        } else {
            self.indicator_set_over(index, false);
        }
        close
    }

    /// GTK captured-event: scrolls stop deceleration; with indicators, pointer motion reveals
    /// displayed bars and updates hover, and an ungrab leave from a bar rechecks proximity.
    fn captured_event(
        &self,
        controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) {
        use crate::gdk_device::GdkInputSource as Source;
        use crate::gdk_event::GdkEventType as Type;
        let kind = event.get_event_type();
        if kind == Type::Scroll {
            self.cancel_deceleration();
            return;
        }
        if !self.inner.use_indicators.get()
            || !matches!(kind, Type::MotionNotify | Type::LeaveNotify)
        {
            return;
        }
        let source = event.get_source_device().map(|device| device.get_source());
        if matches!(source, Some(Source::Keyboard | Source::Touchscreen)) {
            return;
        }
        let target = self
            .widget()
            .current_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.get_event_widget(event));
        let on_scrollbar = (0..2).any(|index| {
            target.as_ref().is_some_and(|target| {
                target.shares_state_with(&self.inner.scrollbars[index].widget())
            })
        });
        let point = controller
            .event_point(event)
            .map(|point| (point.x, point.y))
            .unwrap_or((f64::NAN, f64::NAN));
        if kind == Type::MotionNotify {
            let displayed = self.inner.scroll_visibility.get();
            if displayed.horizontal {
                self.indicator_start_fade(0, 1.0);
            }
            if displayed.vertical {
                self.indicator_start_fade(1, 1.0);
            }
            let buttons = crate::gdk_event::GDK_BUTTON1_MASK
                | crate::gdk_event::GDK_BUTTON2_MASK
                | crate::gdk_event::GDK_BUTTON3_MASK;
            if !on_scrollbar && event.get_state().unwrap_or(0) & buttons != 0 {
                self.indicator_set_over(0, false);
                self.indicator_set_over(1, false);
            } else if matches!(
                source,
                Some(Source::Pen | Source::Eraser | Source::Trackpoint)
            ) {
                self.indicator_set_over(0, true);
                self.indicator_set_over(1, true);
            } else if !self.check_update_scrollbar_proximity(1, event, point, target.as_ref()) {
                self.check_update_scrollbar_proximity(0, event, point, target.as_ref());
            } else {
                self.indicator_set_over(0, false);
            }
        } else if on_scrollbar
            && matches!(
                event.payload(),
                crate::gdk_event::GdkEventPayload::Crossing { mode, .. }
                    if *mode == crate::gdk_event::GdkCrossingMode::Ungrab as u32
            )
        {
            self.check_update_scrollbar_proximity(1, event, point, target.as_ref());
            self.check_update_scrollbar_proximity(0, event, point, target.as_ref());
        }
    }

    // Leaving the composition (not into a child) clears both hover states.
    fn indicator_leave(&self, event: &crate::gdk_event::GdkEvent) {
        let inferior = matches!(
            event.payload(),
            crate::gdk_event::GdkEventPayload::Crossing { detail, .. }
                if *detail == crate::gdk_event::GdkNotifyType::Inferior as u32
        );
        if self.inner.use_indicators.get() && !inferior {
            self.indicator_set_over(0, false);
            self.indicator_set_over(1, false);
        }
    }

    /// GTK get_scroll_unit for smooth deltas: min(page^(2/3), page/2) of that axis.
    fn scroll_unit(&self, index: usize) -> f64 {
        let page = self.axis(index).snapshot().page_size;
        page.powf(SCROLL_UNIT_EXPONENT)
            .min(page / SCROLL_UNIT_PAGE_DIVISOR)
    }

    /// GTK _gtk_range_get_wheel_delta for a scrollbar: min(page^(2/3), page/2), negative for
    /// up/left, inverted only for a move along an inverted bar.
    fn wheel_delta(&self, index: usize, direction: crate::gdk_event::GdkScrollDirection) -> f64 {
        use crate::gdk_event::GdkScrollDirection as Direction;
        let unit = self.scroll_unit(index);
        let horizontal_move = matches!(direction, Direction::Left | Direction::Right);
        let delta = if matches!(direction, Direction::Left | Direction::Up) {
            -unit
        } else {
            unit
        };
        let parallel = horizontal_move == (index == 0);
        if parallel && self.inner.scrollbars[index].range().get_inverted() {
            -delta
        } else {
            delta
        }
    }

    // GTK scroll_history_push: keep entries within the capture threshold before this event.
    fn scroll_history_push(&self, delta: [f64; 2], time: u32) {
        let mut history = self.inner.kinetic.scroll_history.borrow_mut();
        let floor = time.saturating_sub(SCROLL_CAPTURE_THRESHOLD_MS);
        let stale = history
            .iter()
            .position(|entry| entry.time >= floor)
            .unwrap_or(history.len());
        history.drain(..stale);
        history.push(ScrollHistory { delta, time });
    }

    // GTK scroll_history_finish: average velocity in units per second, then reset.
    fn scroll_history_finish(&self) -> Option<[f64; 2]> {
        let history = self.inner.kinetic.scroll_history.take();
        let (first, last) = (history.first()?.time, history.last()?.time);
        if first == last {
            return None;
        }
        let span = f64::from(last - first);
        let sum = history.iter().fold([0.0; 2], |sum, entry| {
            [sum[0] + entry.delta[0], sum[1] + entry.delta[1]]
        });
        Some([0, 1].map(|index| {
            sum[index] * SCROLL_MILLISECONDS_PER_SECOND * self.scroll_unit(index) / span
        }))
    }

    /// Smooth deltas move unclamped positions (overshoot may emit edge-overshot), wheel steps
    /// animate; a stop event decelerates by history and an overshoot springs back after 50 ms.
    // As in GTK, only the overshoot glow changes with a scroll step. The
    // scrollbars redraw themselves when their value moves.
    fn invalidate_overshoot(&self) -> Result<(), ScrolledWindowError> {
        if self.kinetic_overshoot() != [0.0; 2] {
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    fn scroll_event_class(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ScrolledWindowError> {
        use crate::gdk_event::GdkScrollDirection as Direction;
        let shifted = event.get_state().unwrap_or(0) & SCROLL_SHIFT_MASK != 0;
        self.invalidate_overshoot()?;
        let mut handled = false;
        let mut start_deceleration = false;
        if let Some(delta) = event.get_scroll_deltas() {
            let device = event.get_source_device();
            let changed = *self.inner.kinetic.scroll_device.borrow() != device;
            if changed {
                self.inner.kinetic.scroll_device.replace(device);
                self.inner.kinetic.scroll_history.borrow_mut().clear();
            }
            let delta = if shifted {
                [delta.y, delta.x]
            } else {
                [delta.x, delta.y]
            };
            self.scroll_history_push(delta, event.get_time());
            for (index, delta) in delta.into_iter().enumerate() {
                if delta != 0.0 && self.may_kinetic_scroll(index) {
                    let position = if self.kinetic_overshoot()[index] != 0.0 {
                        self.inner.kinetic.positions.get()[index]
                    } else {
                        self.axis(index).snapshot().value
                    };
                    let target = position + delta * self.scroll_unit(index);
                    self.set_kinetic_position(index, target, true)?;
                    handled = true;
                }
            }
            if event.is_scroll_stop_event() {
                handled = true;
                start_deceleration = true;
            }
        } else if let Some(direction) = event.get_scroll_direction() {
            let vertical = matches!(
                (shifted, direction),
                (false, Direction::Up | Direction::Down)
                    | (true, Direction::Left | Direction::Right)
            );
            let index = usize::from(vertical);
            if self.may_kinetic_scroll(index) {
                let adjustment = self.axis(index);
                let numbers = adjustment.snapshot();
                let value = numbers.value + self.wheel_delta(index, direction);
                let high = numbers.upper - numbers.page_size;
                let value = if value > high {
                    high
                } else if value < numbers.lower {
                    numbers.lower
                } else {
                    value
                };
                // GTK moves by a wheel step at once. Only keys and the
                // scrollbar trough animate.
                adjustment.set_value(value)?;
                let mut positions = self.inner.kinetic.positions.get();
                positions[index] = adjustment.snapshot().value;
                self.inner.kinetic.positions.set(positions);
                handled = true;
            }
        }
        if !handled {
            return Ok(false);
        }
        self.invalidate_overshoot()?;
        drop(self.inner.kinetic.overshoot_timer.take());
        let velocity = if start_deceleration {
            self.scroll_history_finish()
        } else {
            None
        };
        if let Some(velocity) = velocity {
            self.decelerate(velocity)?;
        } else if self
            .kinetic_overshoot()
            .iter()
            .any(|overshoot| *overshoot != 0.0)
        {
            let weak = self.downgrade();
            let resume = move || {
                with_owner(&weak, |owner| {
                    owner.inner.kinetic.overshoot_timer.replace(None);
                    if owner.inner.kinetic.animation.borrow().is_none() {
                        let _ = owner.start_deceleration([0.0; 2]);
                    }
                });
            };
            match self.timeout(SCROLL_DECELERATION_DELAY_MS, resume.clone()) {
                Some(timer) => {
                    self.inner.kinetic.overshoot_timer.replace(Some(timer));
                }
                None => resume(),
            }
        }
        Ok(true)
    }

    // GTK decelerate: drop velocity on axes that cannot scroll; start when moving or overshot.
    fn decelerate(&self, velocity: [f64; 2]) -> Result<(), ScrolledWindowError> {
        let overshot = self.kinetic_overshoot().iter().any(|value| *value != 0.0);
        let velocity = [0, 1].map(|index| {
            if self.may_kinetic_scroll(index) {
                velocity[index]
            } else {
                0.0
            }
        });
        if velocity.iter().any(|value| *value != 0.0) || overshot {
            self.start_deceleration(velocity)?;
        }
        Ok(())
    }

    // GTK cancel_deceleration: stop only the deceleration tick, keeping any touch drag.
    fn cancel_deceleration(&self) {
        let kinetic = &self.inner.kinetic;
        if kinetic.animation.borrow_mut().take().is_some() {
            if let Some(tick) = kinetic.tick.take() {
                self.widget().remove_tick_callback(tick);
            }
        }
    }
}

/// Dispatcher service for touch presses on descendants. It supplies the original target;
/// replay and cancel act only on that captured event sequence, never by native re-injection.
pub trait ScrolledWindowTouchReplay {
    fn target(
        &self,
        owner: &ScrolledWindow,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<OwnedWidget>, ScrolledWindowError>;

    fn replay(
        &self,
        target: &OwnedWidget,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), ScrolledWindowError>;

    fn cancel(
        &self,
        target: &OwnedWidget,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<(), ScrolledWindowError>;
}

/// A descendant press held back while a drag decides; captured presses replay on release.
struct KineticPress {
    service: Rc<dyn ScrolledWindowTouchReplay>,
    target: OwnedWidget,
    begin: crate::gdk_event::GdkEvent,
    captured: bool,
}

impl KineticPress {
    fn cancel(&self, event: &crate::gdk_event::GdkEvent) -> Result<(), ScrolledWindowError> {
        self.service.cancel(&self.target, event)
    }

    /// Replay the begin event and the current one; a failure cancels the live target.
    fn replay(&self, event: &crate::gdk_event::GdkEvent) -> Result<(), ScrolledWindowError> {
        let result = self
            .service
            .replay(&self.target, &self.begin)
            .and_then(|()| self.service.replay(&self.target, event));
        if result.is_err() && !self.target.widget_state().is_destroyed() {
            let _ = self.cancel(event);
        }
        result
    }
}

impl ScrolledWindow {
    pub fn set_touch_replay_service(&self, service: Option<Rc<dyn ScrolledWindowTouchReplay>>) {
        self.cancel_kinetic_activity();
        self.inner.kinetic.replay.replace(service);
    }

    /// Hold the service's target for a press when it is a descendant of this composition.
    fn capture_kinetic_press(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<Option<Rc<KineticPress>>, ScrolledWindowError> {
        let Some(service) = self.inner.kinetic.replay.borrow().clone() else {
            return Ok(None);
        };
        let Some(target) = service.target(self, event)? else {
            return Ok(None);
        };
        let mut current = Some(target.widget_state());
        while let Some(widget) = current {
            if widget.shares_state_with(&self.widget()) {
                return Ok(Some(Rc::new(KineticPress {
                    service,
                    target,
                    begin: event.clone(),
                    captured: self.get_capture_button_press(),
                })));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }
}
