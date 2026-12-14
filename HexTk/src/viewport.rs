//! Module: hex_toolkit.viewport
//! Purpose: Own one scrollable child and source-derived contextual viewport geometry.
//! Created: 2026-10-06
//! Architecture: OwnedWidget content, Adjustment axes and weak forwarding connect layout to
//! scrolling; measurement providers run outside borrows. Native outer/view/bin windows use
//! owned X11 child resources; the bin window follows the adjustment values.
//! Source provenance: GTK 3.24.52 gtkviewport.c, gtksizerequest.c and gtkwidget.c, GTK team,
//! Peter Mattis, Spencer Kimball and Josh MacDonald, LGPL-2.0-or-later; independent translation.

use crate::adjustment::{Adjustment, AdjustmentError, AdjustmentSnapshot};
use crate::box_layout::BoxOrientation;
use crate::container::{Container, ContainerClass, ContainerDrawFailure, ContainerError};
use crate::widget_layout::FrameShadowType;
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::kinetic_scroll::{KineticBounds, KineticError, KineticScroll};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::range::{RangeAction, RangeChange, RangeError, RangeModel};
use crate::scroll_event::{
    ScrollDelta, ScrollEventController, ScrollEventFlags, ScrollInput, WeakScrollEventController,
};
use crate::signal::{HandlerId, Signal};
use crate::style_context::StyleCapture;
use crate::widget::{
    WidgetChange, WidgetClassError, WidgetError, WidgetNativeClassFuture, WidgetNativeError,
    WidgetParentError, WidgetState, WidgetStyleError,
};
use crate::widget_box::WidgetBox;
use crate::widget_layout::{
    NO_WIDGET_BASELINE, UNSET_WIDGET_SIZE_REQUEST, WidgetAxisAllocation, WidgetAxisSize,
    WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError, WidgetLayoutProperties,
    WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::widget_paint::WidgetPaintPadding;
use crate::x11::X11Request;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// GTK configures the step increment to this fraction of the visible axis.
pub const VIEWPORT_STEP_FRACTION: f64 = 0.1;
/// GTK configures the page increment to this fraction of the visible axis.
pub const VIEWPORT_PAGE_FRACTION: f64 = 0.9;
/// GTK outer widget allocation floors both child content dimensions to one.
pub const MIN_VIEWPORT_CHILD_ALLOCATION: i32 = 1;
const VIEWPORT_FRAME_CLASS: &str = "frame";
const AXES: [WidgetLayoutAxis; 2] = [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewportProperty {
    Hadjustment,
    Vadjustment,
    ShadowType,
    HscrollPolicy,
    VscrollPolicy,
}

// Adjustment values retain their shared source; equality compares owner identity.
// A None assignment creates a fresh zero source, while reads return Some.
#[derive(Clone)]
pub enum ViewportValue {
    Hadjustment(Option<Adjustment>),
    Vadjustment(Option<Adjustment>),
    ShadowType(FrameShadowType),
    HscrollPolicy(ViewportScrollPolicy),
    VscrollPolicy(ViewportScrollPolicy),
}

impl fmt::Debug for ViewportValue {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let numbers = |source: &Option<Adjustment>| source.as_ref().map(Adjustment::snapshot);
        match self {
            Self::Hadjustment(source) => write!(formatter, "Hadjustment({:?})", numbers(source)),
            Self::Vadjustment(source) => write!(formatter, "Vadjustment({:?})", numbers(source)),
            Self::ShadowType(value) => write!(formatter, "ShadowType({value:?})"),
            Self::HscrollPolicy(value) => write!(formatter, "HscrollPolicy({value:?})"),
            Self::VscrollPolicy(value) => write!(formatter, "VscrollPolicy({value:?})"),
        }
    }
}

impl PartialEq for ViewportValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Hadjustment(left), Self::Hadjustment(right))
            | (Self::Vadjustment(left), Self::Vadjustment(right)) => match (left, right) {
                (Some(left), Some(right)) => left.same_owner(right),
                (None, None) => true,
                _ => false,
            },
            (Self::ShadowType(left), Self::ShadowType(right)) => left == right,
            (Self::HscrollPolicy(left), Self::HscrollPolicy(right))
            | (Self::VscrollPolicy(left), Self::VscrollPolicy(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for ViewportValue {}

/// Minimum or natural child request used to establish an axis scroll extent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ViewportScrollPolicy {
    /// Begin scrolling below the child minimum request; GTK's default.
    #[default]
    Minimum,
    /// Preserve the natural request even when the visible extent is smaller.
    Natural,
}

impl ViewportScrollPolicy {
    fn select(self, size: RequestedSize) -> u32 {
        match self {
            Self::Minimum => size.minimum(),
            Self::Natural => size.natural(),
        }
    }
}

/// GtkScrollable: scrolls its content through parent-supplied adjustments (None: fresh zero);
/// the policy picks the request used as extent, the border names edges that do not scroll.
pub trait Scrollable {
    fn scroll_adjustment(&self, axis: WidgetLayoutAxis) -> Adjustment;

    fn set_scroll_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>>;

    fn scroll_policy(&self, _axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        ViewportScrollPolicy::Minimum
    }

    fn scroll_border(&self) -> Option<WidgetPaintPadding> {
        None
    }
}

impl Scrollable for Viewport {
    fn scroll_adjustment(&self, axis: WidgetLayoutAxis) -> Adjustment {
        self.inner.ranges[axis_index(axis)].adjustment()
    }

    fn set_scroll_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        Ok(self.set_adjustment(axis, adjustment)?)
    }

    fn scroll_policy(&self, axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        self.inner.state.borrow().policies[axis_index(axis)]
    }
}

/// GtkScrollable hscroll-policy and vscroll-policy of a widget that scrolls its own content;
/// GTK's default is Minimum, and a change queues a resize and notifies the property.
#[derive(Debug, Default)]
pub struct ScrollablePolicies(Cell<[ViewportScrollPolicy; 2]>);

impl ScrollablePolicies {
    pub fn get(&self, axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        self.0.get()[axis_index(axis)]
    }

    pub fn set(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        policy: ViewportScrollPolicy,
    ) -> Result<(), WidgetError> {
        let mut policies = self.0.get();
        if std::mem::replace(&mut policies[axis_index(axis)], policy) == policy {
            return Ok(());
        }
        self.0.set(policies);
        widget.queue_resize()?;
        widget.notify_property(match axis {
            WidgetLayoutAxis::Horizontal => "hscroll-policy",
            WidgetLayoutAxis::Vertical => "vscroll-policy",
        });
        Ok(())
    }
}

/// Logical scroll content size; no pixels or native resources are allocated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportContentSize {
    pub width: u32,
    pub height: u32,
}

/// Geometry in caller logical coordinates. Integer origins truncate negative scroll values
/// toward zero, matching GTK's native integer window movement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportAllocation {
    /// Styled content/view rectangle and mandatory paint/input clip.
    pub clip: PixelRect,
    pub content_size: ViewportContentSize,
    pub horizontal_value: f64,
    pub vertical_value: f64,
    pub content: PixelRect,
    /// Child raw allocation in unscrolled content coordinates; absent when hidden.
    pub child_slot: Option<PixelRect>,
    pub child_local: Option<PixelRect>,
    /// Translated global child body. Paint/input must intersect this with clip.
    pub child: Option<PixelRect>,
}

impl ViewportAllocation {
    /// Extra logical translation for integer rectangles when painting at the fractional scroll.
    pub fn fractional_offset(self) -> Result<ViewportFractionalOffset, ViewportError> {
        let horizontal = integer_offset(self.horizontal_value)?;
        let vertical = integer_offset(self.vertical_value)?;
        Ok(ViewportFractionalOffset {
            x: -self.horizontal_value - horizontal as f64,
            y: -self.vertical_value - vertical as f64,
        })
    }

    /// Routes a finite logical point against the half-open view clip, then translates by the
    /// fractional scroll values.
    pub fn fractional_content_point(
        self,
        x: f64,
        y: f64,
    ) -> Result<Option<ViewportFractionalPoint>, ViewportError> {
        check_scroll_value(x)?;
        check_scroll_value(y)?;
        if x < self.clip.x() as f64
            || y < self.clip.y() as f64
            || x >= self.clip.right() as f64
            || y >= self.clip.bottom() as f64
        {
            return Ok(None);
        }
        Ok(Some(ViewportFractionalPoint {
            x: x - self.clip.x() as f64 + self.horizontal_value,
            y: y - self.clip.y() as f64 + self.vertical_value,
        }))
    }

    fn with_values(mut self, horizontal: f64, vertical: f64) -> Result<Self, ViewportError> {
        let x = self.clip.x() + integer_offset(horizontal)?;
        let y = self.clip.y() + integer_offset(vertical)?;
        self.horizontal_value = horizontal;
        self.vertical_value = vertical;
        self.content = PixelRect::new(x, y, self.content_size.width, self.content_size.height)?;
        self.child = self
            .child_local
            .map(|rect| rect.translated(x, y))
            .transpose()?;
        Ok(self)
    }

    /// Translates a point inside the half-open view clip to content coordinates using the integer
    /// content origin shared with painting. Outside points return None.
    pub fn content_point(self, x: i64, y: i64) -> Result<Option<ViewportPoint>, ViewportError> {
        if x < self.clip.x()
            || y < self.clip.y()
            || x >= self.clip.right()
            || y >= self.clip.bottom()
        {
            return Ok(None);
        }
        Ok(Some(ViewportPoint {
            x: x.checked_sub(self.content.x())
                .ok_or(ViewportError::ArithmeticOverflow)?,
            y: y.checked_sub(self.content.y())
                .ok_or(ViewportError::ArithmeticOverflow)?,
        }))
    }
}

/// Checked logical point in the unscrolled content coordinate system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportPoint {
    pub x: i64,
    pub y: i64,
}

/// Subpixel logical displacement relative to returned integer child rectangles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportFractionalOffset {
    /// Horizontal displacement, strictly between minus one and one.
    pub x: f64,
    pub y: f64,
}

/// Logical point using the same fractional scroll position as selected painting.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ViewportFractionalPoint {
    pub x: f64,
    pub y: f64,
}

/// Explicit caller-normalized delta units; no OS wheel settings are discovered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewportScrollUnit {
    /// Logical coordinates, including fractional pixel deltas.
    Logical,
    /// Multiply by the current signed step increment.
    Steps,
    /// Multiply by the current signed page increment.
    Pages,
}

/// Numeric event category, preserving changed versus value-changed sequencing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewportAxisChangeKind {
    /// Adjustment changed emission, even for unchanged configuration.
    Parameters,
    /// Adjustment value-changed emission, including explicit manual emissions.
    Value,
    Replaced,
}

/// Reason for a committed viewport change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewportChangeKind {
    Child,
    /// One axis's minimum/natural scroll policy changed.
    ScrollPolicy(WidgetLayoutAxis),
    /// Explicit RTL/LTR policy changed.
    Direction,
    Shadow,
    Axis {
        axis: WidgetLayoutAxis,
        kind: ViewportAxisChangeKind,
    },
    /// Geometry was committed after both numeric axes.
    Allocated,
    Destroyed,
}

#[derive(Debug)]
pub enum ViewportError {
    ChildDraw(Box<ContainerDrawFailure>),
    Native(Box<WidgetNativeError>),
    Class(Box<WidgetClassError>),
    Context(crate::style_context::StyleContextError),
    Style(Box<WidgetStyleError>),
    Widget(WidgetError),
    Parent(WidgetParentError),
    Adjustment(AdjustmentError),
    Range(RangeError),
    Container(Box<ContainerError>),
    Geometry(GeometryError),
    WidgetLayout(WidgetLayoutError),
    /// A requested size cannot enter the supported logical extent domain.
    Request(LayoutError),
    /// The caller kinetic clock or numeric trajectory rejected an advance.
    Kinetic(KineticError),
    /// Kinetic bounds differ from the current page-adjusted source range.
    KineticBoundsMismatch,
    MissingChild,
    /// A measure spec was supplied without a child, or omitted for an admitted child.
    InvalidChildCapability,
    /// Signed logical extent, integer origin or RTL arithmetic overflowed.
    ArithmeticOverflow,
    /// Pointer routing and scrolling require a committed allocation.
    AllocationRequired,
    /// A caller-normalized delta/position is nonfinite or exceeds signed extent.
    InvalidScrollValue,
    /// A scroll-event controller belongs to a different widget body.
    ForeignScrollController,
    /// A scroll observation refused its scroll or its result; committed values stay.
    ObservationRejected(ViewportObservationFault),
}

/// Why a scroll observation refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ViewportObservationFault {
    /// The viewport was dropped.
    Expired,
    /// A scroll through the observation started while another one was running.
    Reentrant,
    /// The observed axis source was replaced since the observation began, even if back.
    SourceReplaced,
    /// The scroll produced a parameter change or a value other than the expected one.
    UnexpectedChange,
}

/// Values the observed axis committed during one observed scroll that a report keeps.
pub const MAX_VIEWPORT_OBSERVED_VALUES: usize = 64;

/// One observed scroll: the value before, the clamped expected value, the value after and the
/// bounded value-only history committed in between (callbacks may add values).
#[derive(Clone, Debug, PartialEq)]
pub struct ViewportScrollReport {
    pub before: f64,
    pub expected: f64,
    pub after: f64,
    pub history: Vec<f64>,
}

struct ObservationState {
    replaced: Cell<bool>,
    active: Cell<bool>,
    unexpected: Cell<bool>,
    history: RefCell<Vec<f64>>,
}

/// Reusable weak observation of one viewport axis. It latches source replacement for its whole
/// life and admits only value changes during its own scrolls; disconnects on drop.
pub struct ViewportScrollObservation {
    viewport: WeakViewport,
    axis: WidgetLayoutAxis,
    handler: HandlerId,
    state: Rc<ObservationState>,
}

impl Drop for ViewportScrollObservation {
    fn drop(&mut self) {
        if let Some(viewport) = self.viewport.upgrade() {
            viewport.disconnect_changed(self.handler);
        }
    }
}

impl ViewportScrollObservation {
    /// scroll_to through the observation. A refused result keeps the committed value.
    pub fn scroll_to(&self, position: f64) -> Result<ViewportScrollReport, ViewportError> {
        let rejected = ViewportError::ObservationRejected;
        let viewport = self
            .viewport
            .upgrade()
            .ok_or(rejected(ViewportObservationFault::Expired))?;
        if self.state.replaced.get() {
            return Err(rejected(ViewportObservationFault::SourceReplaced));
        }
        if self.state.active.get() {
            return Err(rejected(ViewportObservationFault::Reentrant));
        }
        let source = viewport.inner.ranges[axis_index(self.axis)].adjustment();
        let numbers = source.snapshot();
        let expected = position
            .min(numbers.upper - numbers.page_size)
            .max(numbers.lower);
        self.state.unexpected.set(false);
        self.state.history.borrow_mut().clear();
        self.state.active.set(true);
        let result = viewport.scroll_to(self.axis, position);
        self.state.active.set(false);
        result?;
        let after = viewport.inner.ranges[axis_index(self.axis)]
            .adjustment()
            .get_value();
        if self.state.replaced.get() {
            return Err(rejected(ViewportObservationFault::SourceReplaced));
        }
        if self.state.unexpected.get() || after != expected {
            return Err(rejected(ViewportObservationFault::UnexpectedChange));
        }
        Ok(ViewportScrollReport {
            before: numbers.value,
            expected,
            after,
            history: self.state.history.borrow().clone(),
        })
    }

    pub fn axis(&self) -> WidgetLayoutAxis {
        self.axis
    }
}

impl fmt::Display for ViewportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "viewport error: {self:?}")
    }
}

impl std::error::Error for ViewportError {}

impl From<WidgetError> for ViewportError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<WidgetParentError> for ViewportError {
    fn from(value: WidgetParentError) -> Self {
        Self::Parent(value)
    }
}

impl From<WidgetClassError> for ViewportError {
    fn from(value: WidgetClassError) -> Self {
        Self::Class(Box::new(value))
    }
}

impl From<WidgetNativeError> for ViewportError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(Box::new(value))
    }
}

impl From<WidgetStyleError> for ViewportError {
    fn from(value: WidgetStyleError) -> Self {
        Self::Style(Box::new(value))
    }
}

impl From<ContainerError> for ViewportError {
    fn from(value: ContainerError) -> Self {
        Self::Container(Box::new(value))
    }
}

impl From<AdjustmentError> for ViewportError {
    fn from(value: AdjustmentError) -> Self {
        Self::Adjustment(value)
    }
}

impl From<RangeError> for ViewportError {
    fn from(value: RangeError) -> Self {
        Self::Range(value)
    }
}

impl From<GeometryError> for ViewportError {
    fn from(value: GeometryError) -> Self {
        Self::Geometry(value)
    }
}

impl From<WidgetLayoutError> for ViewportError {
    fn from(value: WidgetLayoutError) -> Self {
        Self::WidgetLayout(value)
    }
}

impl From<LayoutError> for ViewportError {
    fn from(value: LayoutError) -> Self {
        Self::Request(value)
    }
}

impl From<KineticError> for ViewportError {
    fn from(value: KineticError) -> Self {
        Self::Kinetic(value)
    }
}

struct Child {
    object: OwnedWidget,
    handler: HandlerId,
}

struct State {
    child: Option<Child>,
    policies: [ViewportScrollPolicy; 2],
    direction: WidgetLayoutDirection,
    shadow: FrameShadowType,
    allocation: Option<ViewportAllocation>,
}

// Outer window holds the view window, which holds the scrolled bin window. Descendants are
// retired first because the transport's owned-window table is flat.
struct NativeWindows {
    outer: GdkWindow,
    view: Option<GdkWindow>,
    bin: Option<GdkWindow>,
}

impl Drop for NativeWindows {
    fn drop(&mut self) {
        for window in [self.bin.take(), self.view.take(), Some(self.outer.clone())]
            .into_iter()
            .flatten()
        {
            let _ = window.destroy_queued();
        }
    }
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    container: RefCell<Option<Container>>,
    state: RefCell<State>,
    ranges: [RangeModel; 2],
    axis_handlers: Cell<[Option<(HandlerId, HandlerId)>; 2]>,
    destroy_handler: Cell<Option<HandlerId>>,
    changed: Signal<ViewportChangeKind>,
    native: RefCell<Option<NativeWindows>>,
    gadget_allocation: Cell<Option<GdkRectangle>>,
    class_error: RefCell<Option<ViewportError>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        for (index, handlers) in self.axis_handlers.take().into_iter().enumerate() {
            if let Some((changed, value)) = handlers {
                self.ranges[index].disconnect_changed(changed);
                self.ranges[index].disconnect_value_changed(value);
            }
        }
        if let Some(child) = self.state.get_mut().child.take() {
            let widget = child.object.widget_state();
            widget.release_container_parent(self.owner);
            widget.disconnect_changed(child.handler);
        }
    }
}

fn viewport_container_failure(error: ViewportError) -> ContainerError {
    match error {
        ViewportError::Widget(error) => ContainerError::Widget(error),
        ViewportError::Container(error) => *error,
        error => ContainerError::Layout(error.to_string()),
    }
}

struct ViewportContainerClass(Weak<Inner>);

impl ViewportContainerClass {
    fn owner(&self) -> Result<Viewport, ContainerError> {
        self.0
            .upgrade()
            .map(|inner| Viewport { inner })
            .ok_or(ContainerError::Obsolete)
    }
}

impl ContainerClass for ViewportContainerClass {
    fn forall(&self, _: &Container, _: bool) -> Result<Vec<OwnedWidget>, ContainerError> {
        Ok(self.owner()?.child().into_iter().collect())
    }

    fn add(&self, _: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        let owner = self.owner()?;
        if owner.child().is_some() {
            return Err(ContainerError::NotChild);
        }
        owner
            .set_child(Some(child.clone()))
            .map_err(viewport_container_failure)
    }

    fn remove(&self, _: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        let owner = self.owner()?;
        if !owner.is_child(child) {
            return Err(ContainerError::NotChild);
        }
        owner.set_child(None).map_err(viewport_container_failure)
    }

    fn set_focus_child(
        &self,
        container: &Container,
        child: Option<&OwnedWidget>,
    ) -> Result<(), ContainerError> {
        if child.is_some_and(|child| !self.owner().is_ok_and(|owner| owner.is_child(child))) {
            return Err(ContainerError::NotChild);
        }
        container.set_focus_child_default(child)
    }
}

struct ViewportWidgetClass(Weak<Inner>);

impl ViewportWidgetClass {
    fn owner(&self) -> Option<Viewport> {
        self.0.upgrade().map(|inner| Viewport { inner })
    }

    fn native_owner(&self) -> Result<Viewport, WidgetNativeError> {
        self.owner().ok_or(WidgetNativeError::StaleOperation)
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let unset = WidgetAxisSize {
            minimum: UNSET_WIDGET_SIZE_REQUEST,
            natural: UNSET_WIDGET_SIZE_REQUEST,
        };
        let Some(owner) = self.owner() else {
            return unset;
        };
        owner.measure_class(axis, for_size).unwrap_or_else(|error| {
            owner.inner.class_error.replace(Some(error));
            unset
        })
    }
}

impl crate::widget::WidgetClass for ViewportWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        if let Some(owner) = self.owner() {
            if let Err(error) = owner.draw_class(draw) {
                owner.inner.class_error.replace(Some(error));
            }
        }
        false
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    // The child lives in the bin window, inside the view window at the content clip.
    fn raster_child_window_origin(
        &self,
        _widget: &WidgetState,
        _child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        let (view, bin) = self.owner()?.native_geometry().ok()?;
        Some(crate::widget::WidgetWindowOrigin {
            x: view.x.checked_add(bin.x)?,
            y: view.y.checked_add(bin.y)?,
        })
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

    fn get_request_mode(&self, _: &WidgetState) -> WidgetRequestMode {
        let Some(owner) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        let Some(child) = owner.child() else {
            return WidgetRequestMode::ConstantSize;
        };
        child.widget_state().request_mode().unwrap_or_else(|error| {
            owner.inner.class_error.replace(Some(error.into()));
            WidgetRequestMode::ConstantSize
        })
    }

    fn get_preferred_width(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, UNSET_WIDGET_SIZE_REQUEST)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, UNSET_WIDGET_SIZE_REQUEST)
    }

    fn get_preferred_width_for_height(&self, _: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn get_preferred_height_for_width(&self, _: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.native_owner()?.realize_native()
    }

    fn map<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.map_native().await })
    }

    fn unmap<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.unmap_native().await })
    }

    fn unrealize<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.unrealize_native().await })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        if !widget.shares_state_with(&owner.widget()) {
            return Err(WidgetClassError::InvalidRequest);
        }
        owner.allocate_from_class(allocation).map_err(|error| {
            owner.inner.class_error.replace(Some(error));
            WidgetClassError::InvalidRequest
        })
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let owner = self.owner().ok_or(WidgetError::HierarchyUnavailable)?;
        owner
            .as_container()
            .focus(request.direction)
            .map_err(|error| {
                owner.inner.class_error.replace(Some(error.into()));
                WidgetError::HierarchyUnavailable
            })
    }
}

/// Concrete single-child scroll owner; clones share children, axes and signals. Explicit
/// destruction releases the claim before destroying the child; last drop does not.
#[derive(Clone)]
pub struct Viewport {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakViewport {
    inner: Weak<Inner>,
}

impl WeakViewport {
    pub fn upgrade(&self) -> Option<Viewport> {
        self.inner.upgrade().map(|inner| Viewport { inner })
    }
}

impl Default for Viewport {
    fn default() -> Self {
        Self::new(None, None)
    }
}

impl WidgetObject for Viewport {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// GtkBin add, refused while a child is present.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if self.child().is_some() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.set_child(Some(child.clone()))
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let admitted = self
            .child()
            .filter(|admitted| {
                admitted
                    .widget_state()
                    .shares_state_with(&child.widget_state())
            })
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(&admitted)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.child().into_iter().collect())
    }

    fn scrollable(&self) -> Option<&dyn Scrollable> {
        Some(self)
    }
}

impl Viewport {
    /// Creates a hidden sensitive Viewport: None creates a zero Adjustment; axes are configured
    /// to the empty box. No windows are opened.
    pub fn new(horizontal: Option<Adjustment>, vertical: Option<Adjustment>) -> Self {
        let viewport = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(ViewportWidgetClass(weak.clone())),
                    "GtkViewport",
                    "viewport",
                ),
                owner: OwnerId::new(),
                container: RefCell::new(None),
                state: RefCell::new(State {
                    child: None,
                    policies: [ViewportScrollPolicy::Minimum; 2],
                    direction: WidgetLayoutDirection::LeftToRight,
                    shadow: FrameShadowType::In,
                    allocation: None,
                }),
                ranges: [
                    RangeModel::new(zero_adjustment(), BoxOrientation::Horizontal),
                    RangeModel::new(zero_adjustment(), BoxOrientation::Vertical),
                ],
                axis_handlers: Cell::new([None, None]),
                destroy_handler: Cell::new(None),
                changed: Signal::new(),
                native: RefCell::new(None),
                gadget_allocation: Cell::new(None),
                class_error: RefCell::new(None),
            }),
        };
        let widget = viewport.widget();
        widget
            .set_has_window(true)
            .expect("fresh viewport window policy");
        widget
            .set_redraw_on_allocate(false)
            .expect("fresh viewport redraw policy");
        let body = WidgetBox::with_widget(widget.clone(), BoxOrientation::Vertical, 0);
        let metadata = crate::container::ContainerClassMetadata::new(None, None, None);
        metadata
            .handle_border_width()
            .expect("fresh viewport border policy");
        let component = Container::component_for_body_with_metadata(
            &body,
            Rc::new(ViewportContainerClass(Rc::downgrade(&viewport.inner))),
            Rc::downgrade(&viewport.inner),
            metadata,
        )
        .expect("fresh viewport container component");
        viewport.inner.container.replace(Some(component));
        widget
            .get_style_context()
            .expect("fresh viewport style context")
            .add_class(VIEWPORT_FRAME_CLASS)
            .expect("fresh viewport frame style");
        let body_source = viewport.downgrade();
        widget
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let mut handlers = [None, None];
        for (index, axis) in AXES.into_iter().enumerate() {
            let weak = viewport.downgrade();
            let changed = viewport.inner.ranges[index].connect_changed(move |change| {
                if let Some(viewport) = weak.upgrade() {
                    let kind = match change {
                        RangeChange::AdjustmentReplaced(_) => ViewportAxisChangeKind::Replaced,
                        _ => ViewportAxisChangeKind::Parameters,
                    };
                    viewport.axis_changed(axis, kind);
                }
            });
            let weak = viewport.downgrade();
            let value = viewport.inner.ranges[index].connect_value_changed(move |_| {
                if let Some(viewport) = weak.upgrade() {
                    viewport.axis_changed(axis, ViewportAxisChangeKind::Value);
                }
            });
            handlers[index] = Some((changed, value));
        }
        viewport.inner.axis_handlers.set(handlers);
        let weak = viewport.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(viewport)) = (change, weak.upgrade()) {
                    viewport.destroy_child();
                }
            })
            .expect("new viewport base state is live");
        viewport.inner.destroy_handler.set(Some(handler));
        let freeze = widget.freeze_property_notify();
        for (axis, source) in AXES.into_iter().zip([horizontal, vertical]) {
            if let Err(error) = viewport.set_adjustment(axis, source) {
                viewport.inner.class_error.replace(Some(error));
                break;
            }
        }
        drop(freeze);
        viewport
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn as_container(&self) -> Container {
        self.inner
            .container
            .borrow()
            .as_ref()
            .expect("viewport container component")
            .with_concrete_owner(self.inner.clone())
    }

    /// Last failure from a class callback (measure, allocate, draw, focus, native scrolling).
    pub fn take_class_error(&self) -> Option<ViewportError> {
        self.inner.class_error.borrow_mut().take()
    }

    pub fn downgrade(&self) -> WeakViewport {
        WeakViewport {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        let state = self.inner.state.borrow();
        state.child.as_ref().map(|child| child.object.clone())
    }

    fn is_child(&self, object: &OwnedWidget) -> bool {
        self.child()
            .is_some_and(|child| child.shares_object_with(object))
    }

    pub fn get_bin_window(&self) -> Option<GdkWindow> {
        let native = self.inner.native.borrow();
        native.as_ref().and_then(|windows| windows.bin.clone())
    }

    pub fn get_view_window(&self) -> Option<GdkWindow> {
        let native = self.inner.native.borrow();
        native.as_ref().and_then(|windows| windows.view.clone())
    }

    pub fn hadjustment(&self) -> Adjustment {
        self.inner.ranges[0].adjustment()
    }

    pub fn vadjustment(&self) -> Adjustment {
        self.inner.ranges[1].adjustment()
    }

    pub fn shadow_type(&self) -> FrameShadowType {
        self.inner.state.borrow().shadow
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.inner.state.borrow().direction
    }

    /// Read one axis's minimum/natural request selection.
    pub fn scroll_policy(&self, axis: WidgetLayoutAxis) -> ViewportScrollPolicy {
        self.inner.state.borrow().policies[axis_index(axis)]
    }

    fn emit(&self, kind: ViewportChangeKind) {
        self.inner.changed.emit(&kind);
    }

    fn style(&self) -> Result<StyleCapture, ViewportError> {
        self.widget()
            .get_style_context()?
            .capture()
            .map_err(ViewportError::Context)
    }

    fn draw_class(&self, draw: &crate::widget::WidgetDraw) -> Result<(), ViewportError> {
        crate::container::draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        let Some(child) = self
            .child()
            .filter(|child| child.widget_state().is_drawable())
        else {
            return Ok(());
        };
        let geometry = self.allocation().ok_or(ViewportError::AllocationRequired)?;
        let Some(clip) = draw.context.clip.intersection(geometry.clip) else {
            return Ok(());
        };
        let mut context = draw.context.clone();
        context.clip = clip;
        self.as_container()
            .propagate_draw(&child, &context, None)
            .map_err(|error| ViewportError::ChildDraw(Box::new(error)))
    }

    fn measure_class(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, ViewportError> {
        let style = self.style()?;
        let extents = viewport_style_extents(&style)?;
        let horizontal = extents.left + extents.right;
        let vertical = extents.top + extents.bottom;
        let (extra, opposite, minimum) = match axis {
            WidgetLayoutAxis::Horizontal => (horizontal, vertical, style.computed().minimum_width),
            WidgetLayoutAxis::Vertical => (vertical, horizontal, style.computed().minimum_height),
        };
        let constraint = if for_size < 0 {
            UNSET_WIDGET_SIZE_REQUEST
        } else {
            i32::try_from((for_size as u32).saturating_sub(opposite))
                .map_err(|_| ViewportError::ArithmeticOverflow)?
        };
        let request = match self.child().map(|child| child.widget_state()) {
            Some(child) if child.is_visible() => child.preferred_axis(axis, constraint)?,
            _ => WidgetAxisSize {
                minimum: 0,
                natural: 0,
            },
        };
        let finish = |value: i32| -> Result<i32, ViewportError> {
            let value = u32::try_from(value)
                .map_err(|_| ViewportError::ArithmeticOverflow)?
                .max(minimum)
                .checked_add(extra)
                .ok_or(ViewportError::ArithmeticOverflow)?;
            check_extent(Some(value))?;
            Ok(value as i32)
        };
        Ok(WidgetAxisSize {
            minimum: finish(request.minimum)?,
            natural: finish(request.natural)?,
        })
    }

    fn content_clip(&self) -> Result<PixelRect, ViewportError> {
        let WidgetPaintPadding {
            left,
            right,
            top,
            bottom,
        } = viewport_style_extents(&self.style()?)?;
        let allocation = self.inner.gadget_allocation.get().unwrap_or(GdkRectangle {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
        });
        let width = (allocation.width.max(0) as u32).saturating_sub(left + right);
        let height = (allocation.height.max(0) as u32).saturating_sub(top + bottom);
        Ok(PixelRect::new(
            i64::from(allocation.x) + i64::from(left),
            i64::from(allocation.y) + i64::from(top),
            width,
            height,
        )?)
    }

    // Class allocation measures through the child's own class and uses the same geometry as
    // explicit measurement; the actual child allocation is published afterwards.
    fn allocate_from_class(&self, allocation: GdkRectangle) -> Result<(), ViewportError> {
        let widget = self.widget();
        widget.set_allocation(allocation)?;
        self.configure_native(true, false)?;
        self.inner.gadget_allocation.set(Some(allocation));
        let child = self.child().map(|child| child.widget_state());
        let spec = child
            .as_ref()
            .map(|child| {
                Ok::<_, ViewportError>(ViewportChildMeasureSpec {
                    mode: child.request_mode()?,
                    direction: child.direction(),
                })
            })
            .transpose()?;
        let clip = self.content_clip()?;
        let mut context = ViewportMeasureContext::new(self, spec)?;
        context.direction = widget.direction();
        context.class_requests = true;
        let provider = &mut |query: &ViewportMeasureQuery| {
            let child = child.as_ref().ok_or(ViewportError::MissingChild)?;
            let constraint = query
                .for_size
                .map(i32::try_from)
                .transpose()
                .map_err(|_| ViewportError::ArithmeticOverflow)?
                .unwrap_or(UNSET_WIDGET_SIZE_REQUEST);
            let request = child.preferred_axis(query.axis, constraint)?;
            Ok(RequestedSize::new(
                request.minimum as u32,
                request.natural as u32,
            )?)
        };
        let freezes = [
            self.hadjustment().freeze_notifications(),
            self.vadjustment().freeze_notifications(),
        ];
        let geometry = context.allocate(clip, provider)?;
        if let (Some(child), Some(slot)) = (&child, geometry.child_slot) {
            let rectangle = GdkRectangle {
                x: slot.x() as i32,
                y: slot.y() as i32,
                width: i32::try_from(slot.width())
                    .map_err(|_| ViewportError::ArithmeticOverflow)?,
                height: i32::try_from(slot.height())
                    .map_err(|_| ViewportError::ArithmeticOverflow)?,
            };
            child.size_allocate_with_baseline(rectangle, NO_WIDGET_BASELINE)?;
            let actual = child.allocation();
            let mut resolved = geometry;
            resolved.child_local = Some(PixelRect::new(
                i64::from(actual.x),
                i64::from(actual.y),
                actual.width.max(0) as u32,
                actual.height.max(0) as u32,
            )?);
            let resolved = resolved.with_values(
                self.hadjustment().get_value(),
                self.vadjustment().get_value(),
            )?;
            self.inner.state.borrow_mut().allocation = Some(resolved);
            self.emit(ViewportChangeKind::Allocated);
        }
        drop(freezes);
        Ok(())
    }

    fn native_windows(&self) -> Option<(GdkWindow, GdkWindow, GdkWindow)> {
        let native = self.inner.native.borrow();
        let windows = native.as_ref()?;
        Some((
            windows.outer.clone(),
            windows.view.clone()?,
            windows.bin.clone()?,
        ))
    }

    // View rectangle relative to the outer window and the scrolled bin rectangle; offscreen
    // translation uses them as the raster stand-in for those window positions.
    fn native_geometry(&self) -> Result<(GdkRectangle, GdkRectangle), WidgetNativeError> {
        let outer = self.widget().allocation();
        let range = || WidgetNativeError::Native(GdkWindowError::CoordinateRange);
        let coordinate = |value: f64| -> Result<i32, WidgetNativeError> {
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                return Err(range());
            }
            Ok(value as i32)
        };
        let view = match self.allocation() {
            Some(allocation) => GdkRectangle {
                x: i32::try_from(allocation.clip.x() - i64::from(outer.x)).map_err(|_| range())?,
                y: i32::try_from(allocation.clip.y() - i64::from(outer.y)).map_err(|_| range())?,
                width: i32::try_from(allocation.clip.width())
                    .map_err(|_| range())?
                    .max(1),
                height: i32::try_from(allocation.clip.height())
                    .map_err(|_| range())?
                    .max(1),
            },
            None => GdkRectangle {
                x: 0,
                y: 0,
                width: outer.width.max(1),
                height: outer.height.max(1),
            },
        };
        let [horizontal, vertical] = [self.hadjustment().snapshot(), self.vadjustment().snapshot()];
        let bin = GdkRectangle {
            x: coordinate(-horizontal.value)?,
            y: coordinate(-vertical.value)?,
            width: coordinate(horizontal.upper)?.max(1),
            height: coordinate(vertical.upper)?.max(1),
        };
        Ok((view, bin))
    }

    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_realized() || self.inner.native.borrow().is_some() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let events = widget.get_events();
        // gtk_viewport_realize: outer = events + scroll, view = none, bin = events (touch and
        // smooth scroll stay unselected: core input reports neither).
        let outer_events = events
            .union(GdkEventMask::SCROLL)
            .union(GdkEventMask::SMOOTH_SCROLL);
        let allocation = widget.allocation();
        let backend = parent.native_display();
        let windows = backend
            .worker()
            .wait_native(async {
                if widget.get_visual().await? != parent.get_visual().await? {
                    return Err(GdkWindowError::UnsupportedVisual.into());
                }
                let outer = backend
                    .create_child_logical(&parent, allocation, outer_events, false)
                    .await?;
                let mut windows = NativeWindows {
                    outer: outer.window,
                    view: None,
                    bin: None,
                };
                let (view_geometry, bin_geometry) = self.native_geometry()?;
                let none = GdkEventMask::default();
                let view = backend
                    .create_child_logical(&windows.outer, view_geometry, none, false)
                    .await?
                    .window;
                windows.view = Some(view.clone());
                let bin = backend
                    .create_child_logical(&view, bin_geometry, events, false)
                    .await?;
                windows.bin = Some(bin.window);
                Ok::<_, WidgetNativeError>(windows)
            })
            .map_err(GdkWindowError::Worker)??;
        let all = [
            windows.outer.clone(),
            windows.view.clone().expect("created view window"),
            windows.bin.clone().expect("created bin window"),
        ];
        self.inner.native.replace(Some(windows));
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.set_realized(true)?;
            widget.set_window(Some(all[0].clone()))?;
            for window in &all {
                widget.register_window(window.clone())?;
            }
            if let Some(child) = self.child() {
                child
                    .widget_state()
                    .set_parent_window(Some(all[2].clone()))?;
            }
            backend
                .worker()
                .wait_native(async {
                    all[2].show().await?;
                    all[1].show().await
                })
                .map_err(GdkWindowError::Worker)??;
            Ok(())
        })();
        if result.is_err() {
            for window in &all {
                if widget.owns_registered_window(window) {
                    let _ = widget.unregister_window(window);
                }
            }
            drop(self.inner.native.take());
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    fn configure_native(&self, outer: bool, contents: bool) -> Result<(), WidgetNativeError> {
        let Some((outer_window, view, bin)) = self.native_windows() else {
            return Ok(());
        };
        let mut tasks = Vec::new();
        if outer {
            tasks.push((outer_window.clone(), self.widget().allocation()));
        }
        if contents {
            let (view_geometry, bin_geometry) = self.native_geometry()?;
            tasks.push((view, view_geometry));
            tasks.push((bin, bin_geometry));
        }
        outer_window
            .native_display()
            .worker()
            .wait_native(async {
                for (window, geometry) in tasks {
                    window
                        .move_resize(
                            f64::from(geometry.x),
                            f64::from(geometry.y),
                            f64::from(geometry.width),
                            f64::from(geometry.height),
                        )
                        .await?;
                }
                Ok::<_, WidgetNativeError>(())
            })
            .map_err(GdkWindowError::Worker)?
    }

    fn move_native_bin(&self) -> Result<(), WidgetNativeError> {
        if !self
            .child()
            .is_some_and(|child| child.widget_state().is_visible())
        {
            return Ok(());
        }
        let Some((_, _, bin)) = self.native_windows() else {
            return Ok(());
        };
        let coordinate = |value: f64| -> Result<f64, WidgetNativeError> {
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                return Err(GdkWindowError::CoordinateRange.into());
            }
            Ok(f64::from(value as i32))
        };
        let x = coordinate(-self.hadjustment().get_value())?;
        let y = coordinate(-self.vadjustment().get_value())?;
        bin.native_display()
            .worker()
            .wait_native(async {
                if bin.get_position().await? != (x, y) {
                    bin.move_window(x, y).await?;
                }
                Ok::<_, WidgetNativeError>(())
            })
            .map_err(GdkWindowError::Worker)?
    }

    async fn map_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (outer, _, bin) = self
            .native_windows()
            .ok_or(WidgetNativeError::MissingWindow)?;
        self.widget().set_mapped(true)?;
        let mut first = None;
        if let Some(child) = self.child().map(|child| child.widget_state()) {
            if child.is_visible() && child.is_child_visible() {
                if !child
                    .get_parent_window()?
                    .is_some_and(|window| window.shares_object_with(&bin))
                {
                    child.set_parent_window(Some(bin))?;
                }
                first = child.map().await?;
            }
        }
        outer.show().await?;
        Ok(first)
    }

    async fn unmap_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let outer = self
            .widget()
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        self.widget().set_mapped(false)?;
        let first = outer.hide().await?;
        if let Some(child) = self.child() {
            child.widget_state().unmap().await?;
        }
        Ok(Some(first))
    }

    async fn unrealize_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let widget = self.widget();
        if widget.get_mapped() {
            return Err(WidgetNativeError::AlreadyMapped);
        }
        let mut first = None;
        if let Some(child) = self.child().map(|child| child.widget_state()) {
            first = child.unrealize().await?;
            if let (Some(bin), Some(parent)) = (self.get_bin_window(), child.get_parent_window()?) {
                if parent.shares_object_with(&bin) {
                    child.set_parent_window(None)?;
                }
            }
        }
        for window in [self.get_bin_window(), self.get_view_window()]
            .into_iter()
            .flatten()
        {
            if widget.owns_registered_window(&window) {
                widget.unregister_window(&window)?;
            }
            first = first.or(window.destroy().await?);
        }
        if let Some(windows) = self.inner.native.borrow_mut().as_mut() {
            windows.bin = None;
            windows.view = None;
        }
        first = first.or(widget.unrealize_default().await?);
        drop(self.inner.native.take());
        Ok(first)
    }

    /// Replaces or removes the owned body; a new child must be unparented and cycle-safe. The
    /// already admitted child is a no-op.
    pub fn set_child(&self, object: Option<OwnedWidget>) -> Result<(), ViewportError> {
        let same = match (self.child(), &object) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_object_with(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let transition = object
            .as_ref()
            .map(|object| {
                object
                    .widget_state()
                    .prepare_parent_transition(Some(&self.widget()))
            })
            .transpose()?;
        self.detach(false)?;
        let (Some(object), Some(transition)) = (object, transition) else {
            return Ok(());
        };
        let widget = object.widget_state();
        widget.claim_container_parent(self.inner.owner, &self.widget())?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(viewport)) = (change, weak.upgrade()) {
                if let Err(error) = viewport.detach(false) {
                    viewport.inner.class_error.replace(Some(error));
                }
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        {
            let mut state = self.inner.state.borrow_mut();
            state.child = Some(Child { object, handler });
            state.allocation = None;
        }
        if let Some(bin) = self.get_bin_window() {
            widget.set_parent_window(Some(bin))?;
        }
        transition.publish_now()?;
        self.emit(ViewportChangeKind::Child);
        Ok(())
    }

    /// Remove the given child without destroying externally shared child state.
    pub fn remove(&self, child: &OwnedWidget) -> Result<(), ViewportError> {
        if !self.is_child(child) {
            return Err(ViewportError::MissingChild);
        }
        self.detach(false)
    }

    fn detach(&self, destroy: bool) -> Result<(), ViewportError> {
        let Some(widget) = self.child().map(|child| child.widget_state()) else {
            return Ok(());
        };
        if widget.is_destroyed() || destroy {
            let component = self.as_container();
            if component.focus_child().is_some() {
                component.set_focus_child(None)?;
            }
        }
        // Owner destruction releases the claim directly before destroying the child.
        let transition = if widget.is_destroyed() || destroy {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        let Some(child) = ({
            let mut state = self.inner.state.borrow_mut();
            state.allocation = None;
            state.child.take()
        }) else {
            return Ok(());
        };
        widget.disconnect_changed(child.handler);
        widget.release_container_parent(self.inner.owner);
        if let Some(transition) = transition {
            transition.publish_now()?;
        }
        if widget.is_visible() && !self.widget().is_destroyed() {
            self.widget().queue_resize()?;
        }
        if destroy {
            widget.destroy();
        }
        self.emit(ViewportChangeKind::Child);
        Ok(())
    }

    fn destroy_child(&self) {
        for (index, handlers) in self.inner.axis_handlers.take().into_iter().enumerate() {
            if let Some((changed, value)) = handlers {
                self.inner.ranges[index].disconnect_changed(changed);
                self.inner.ranges[index].disconnect_value_changed(value);
            }
        }
        if let Err(error) = self.detach(true) {
            self.inner.class_error.replace(Some(error));
        }
        drop(self.inner.native.take());
        self.emit(ViewportChangeKind::Destroyed);
    }

    pub fn set_scroll_policy(
        &self,
        axis: WidgetLayoutAxis,
        next: ViewportScrollPolicy,
    ) -> Result<(), ViewportError> {
        // Terminal destroy: a destroyed viewport keeps its policy and notifies nothing.
        self.widget().ensure_live()?;
        {
            let mut state = self.inner.state.borrow_mut();
            if std::mem::replace(&mut state.policies[axis_index(axis)], next) == next {
                return Ok(());
            }
            state.allocation = None;
        }
        self.widget().queue_resize()?;
        self.widget().notify_property(match axis {
            WidgetLayoutAxis::Horizontal => "hscroll-policy",
            WidgetLayoutAxis::Vertical => "vscroll-policy",
        });
        self.emit(ViewportChangeKind::ScrollPolicy(axis));
        Ok(())
    }

    /// Change resolved direction. This affects RTL resize anchoring; logical scroll actions
    /// still use their explicit RangeAction direction.
    pub fn set_direction(&self, next: WidgetLayoutDirection) {
        {
            let mut state = self.inner.state.borrow_mut();
            if std::mem::replace(&mut state.direction, next) == next {
                return;
            }
            state.allocation = None;
        }
        self.emit(ViewportChangeKind::Direction);
    }

    pub fn set_shadow_type(&self, next: FrameShadowType) -> Result<(), ViewportError> {
        self.widget().ensure_live()?;
        {
            let mut state = self.inner.state.borrow_mut();
            if std::mem::replace(&mut state.shadow, next) == next {
                return Ok(());
            }
            state.allocation = None;
        }
        let context = self.widget().get_style_context()?;
        if next == FrameShadowType::None {
            context.remove_class(VIEWPORT_FRAME_CLASS);
        } else {
            context
                .add_class(VIEWPORT_FRAME_CLASS)
                .map_err(ViewportError::Context)?;
        }
        self.widget().queue_resize()?;
        self.widget().notify_property("shadow-type");
        self.emit(ViewportChangeKind::Shadow);
        Ok(())
    }

    pub fn property(&self, property: ViewportProperty) -> ViewportValue {
        match property {
            ViewportProperty::Hadjustment => ViewportValue::Hadjustment(Some(self.hadjustment())),
            ViewportProperty::Vadjustment => ViewportValue::Vadjustment(Some(self.vadjustment())),
            ViewportProperty::ShadowType => ViewportValue::ShadowType(self.shadow_type()),
            ViewportProperty::HscrollPolicy => {
                ViewportValue::HscrollPolicy(self.scroll_policy(WidgetLayoutAxis::Horizontal))
            }
            ViewportProperty::VscrollPolicy => {
                ViewportValue::VscrollPolicy(self.scroll_policy(WidgetLayoutAxis::Vertical))
            }
        }
    }

    pub fn set_property(&self, value: ViewportValue) -> Result<(), ViewportError> {
        let _freeze = self.widget().freeze_property_notify();
        match value {
            ViewportValue::Hadjustment(value) => self.set_hadjustment(value),
            ViewportValue::Vadjustment(value) => self.set_vadjustment(value),
            ViewportValue::ShadowType(value) => self.set_shadow_type(value),
            ViewportValue::HscrollPolicy(value) => {
                self.set_scroll_policy(WidgetLayoutAxis::Horizontal, value)
            }
            ViewportValue::VscrollPolicy(value) => {
                self.set_scroll_policy(WidgetLayoutAxis::Vertical, value)
            }
        }
    }

    pub fn set_hadjustment(&self, source: Option<Adjustment>) -> Result<(), ViewportError> {
        self.set_adjustment(WidgetLayoutAxis::Horizontal, source)
    }

    pub fn set_vadjustment(&self, source: Option<Adjustment>) -> Result<(), ViewportError> {
        self.set_adjustment(WidgetLayoutAxis::Vertical, source)
    }

    // Setters always notify, even for the same source; a fresh source is configured from the
    // child requests before notification and the bin window follows its value.
    fn set_adjustment(
        &self,
        axis: WidgetLayoutAxis,
        source: Option<Adjustment>,
    ) -> Result<(), ViewportError> {
        self.widget().ensure_live()?;
        let index = axis_index(axis);
        let source = source.unwrap_or_else(zero_adjustment);
        if !self.inner.ranges[index].adjustment().same_owner(&source) {
            let clip = match (self.inner.gadget_allocation.get(), self.allocation()) {
                (None, Some(allocation)) => allocation.clip,
                _ => self.content_clip()?,
            };
            self.inner.ranges[index].set_adjustment(source.clone());
            let content = ViewportContentSize {
                width: clip.width(),
                height: clip.height(),
            };
            let upper = self.adjustment_upper(axis, content)?;
            let rtl = axis == WidgetLayoutAxis::Horizontal
                && self.widget().direction() == WidgetLayoutDirection::RightToLeft;
            let numbers = configured_axis(source.snapshot(), extent(content, axis), upper, rtl)?;
            configure(&source, numbers)?;
            self.move_native_bin()?;
        }
        self.widget().notify_property(match axis {
            WidgetLayoutAxis::Horizontal => "hadjustment",
            WidgetLayoutAxis::Vertical => "vadjustment",
        });
        Ok(())
    }

    fn adjustment_upper(
        &self,
        axis: WidgetLayoutAxis,
        content: ViewportContentSize,
    ) -> Result<u32, ViewportError> {
        let page = extent(content, axis);
        let Some(child) = self
            .child()
            .map(|child| child.widget_state())
            .filter(WidgetState::is_visible)
        else {
            return Ok(page);
        };
        let opposite = opposite_axis(axis);
        let select = |axis, size: WidgetAxisSize| match self.scroll_policy(axis) {
            ViewportScrollPolicy::Minimum => size.minimum,
            ViewportScrollPolicy::Natural => size.natural,
        };
        let opposite_request = child.preferred_axis(opposite, UNSET_WIDGET_SIZE_REQUEST)?;
        let constraint = i32::try_from(extent(content, opposite))
            .map_err(|_| ViewportError::ArithmeticOverflow)?
            .max(select(opposite, opposite_request));
        let request = child.preferred_axis(axis, constraint)?;
        let upper = u32::try_from(select(axis, request))
            .map_err(|_| ViewportError::ArithmeticOverflow)?
            .max(page);
        check_extent(Some(upper))?;
        Ok(upper)
    }

    fn axis_changed(&self, axis: WidgetLayoutAxis, kind: ViewportAxisChangeKind) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        let [horizontal, vertical] = [self.hadjustment().snapshot(), self.vadjustment().snapshot()];
        let mut error = None;
        {
            let mut state = self.inner.state.borrow_mut();
            state.allocation = match state.allocation {
                Some(allocation)
                    if kind != ViewportAxisChangeKind::Replaced
                        && horizontal.upper == f64::from(allocation.content_size.width)
                        && vertical.upper == f64::from(allocation.content_size.height)
                        && horizontal.page_size == f64::from(allocation.clip.width())
                        && vertical.page_size == f64::from(allocation.clip.height()) =>
                {
                    allocation
                        .with_values(horizontal.value, vertical.value)
                        .map_err(|failure| error = Some(failure))
                        .ok()
                }
                _ => None,
            };
        }
        if kind == ViewportAxisChangeKind::Value {
            error = error.or(self.move_native_bin().err().map(Into::into));
        }
        if let Some(error) = error {
            self.inner.class_error.replace(Some(error));
        }
        self.emit(ViewportChangeKind::Axis { axis, kind });
    }

    /// Applies a local numeric action to an interactive viewport; registers no wheel/key
    /// bindings and does not bubble. Returns whether the value moved.
    pub fn scroll(
        &self,
        axis: WidgetLayoutAxis,
        action: RangeAction,
    ) -> Result<bool, ViewportError> {
        self.inner.widget.ensure_interactive()?;
        Ok(self.inner.ranges[axis_index(axis)].apply(action)?)
    }

    /// Last committed geometry, updated by scrolling and cleared by child/policy/source changes.
    pub fn allocation(&self) -> Option<ViewportAllocation> {
        self.inner.state.borrow().allocation
    }

    fn interactive_allocation(&self) -> Result<ViewportAllocation, ViewportError> {
        self.inner.widget.ensure_interactive()?;
        self.allocation().ok_or(ViewportError::AllocationRequired)
    }

    /// Route a point through the current clip/content transform of an interactive viewport.
    pub fn content_point(&self, x: i64, y: i64) -> Result<Option<ViewportPoint>, ViewportError> {
        self.interactive_allocation()?.content_point(x, y)
    }

    /// Clips and translates a point into the interactive child body with margins and alignment;
    /// outside or absent children return None.
    pub fn child_point(&self, x: i64, y: i64) -> Result<Option<ViewportPoint>, ViewportError> {
        let allocation = self.interactive_allocation()?;
        let Some(child) = self.child() else {
            return Ok(None);
        };
        child.widget_state().ensure_interactive()?;
        let Some(bounds) = allocation.child else {
            return Ok(None);
        };
        if allocation.content_point(x, y)?.is_none()
            || x < bounds.x()
            || y < bounds.y()
            || x >= bounds.right()
            || y >= bounds.bottom()
        {
            return Ok(None);
        }
        Ok(Some(ViewportPoint {
            x: x - bounds.x(),
            y: y - bounds.y(),
        }))
    }

    /// Fractional counterpart of child_point, paired with fractional painting.
    pub fn fractional_child_point(
        &self,
        x: f64,
        y: f64,
    ) -> Result<Option<ViewportFractionalPoint>, ViewportError> {
        let allocation = self.interactive_allocation()?;
        let Some(child) = self.child() else {
            return Ok(None);
        };
        child.widget_state().ensure_interactive()?;
        let Some(point) = allocation.fractional_content_point(x, y)? else {
            return Ok(None);
        };
        let Some(bounds) = allocation.child_local else {
            return Ok(None);
        };
        if point.x < bounds.x() as f64
            || point.y < bounds.y() as f64
            || point.x >= bounds.right() as f64
            || point.y >= bounds.bottom() as f64
        {
            return Ok(None);
        }
        Ok(Some(ViewportFractionalPoint {
            x: point.x - bounds.x() as f64,
            y: point.y - bounds.y() as f64,
        }))
    }

    /// Applies one finite caller-normalized delta to an allocated interactive viewport, keeping
    /// fractions; inversion and RTL are the caller's job.
    pub fn scroll_delta(
        &self,
        axis: WidgetLayoutAxis,
        delta: f64,
        unit: ViewportScrollUnit,
    ) -> Result<(), ViewportError> {
        check_scroll_value(delta)?;
        let numbers = self.inner.ranges[axis_index(axis)].adjustment().snapshot();
        let multiplier = match unit {
            ViewportScrollUnit::Logical => 1.0,
            ViewportScrollUnit::Steps => numbers.step_increment,
            ViewportScrollUnit::Pages => numbers.page_increment,
        };
        self.scroll_to(axis, numbers.value + delta * multiplier)
    }

    /// Sets an explicit finite absolute position (e.g. a kinetic clamped position); page-adjusted
    /// bounds clamp first. Overshoot is not stored in the Adjustment.
    pub fn scroll_to(&self, axis: WidgetLayoutAxis, position: f64) -> Result<(), ViewportError> {
        check_scroll_value(position)?;
        self.interactive_allocation()?;
        let source = self.inner.ranges[axis_index(axis)].adjustment();
        let numbers = source.snapshot();
        let value = position
            .min(numbers.upper - numbers.page_size)
            .max(numbers.lower);
        check_scroll_value(value)?;
        Ok(source.set_value(value)?)
    }

    /// Advances caller-owned kinetics whose bounds match the axis and scrolls to the clamped
    /// position.
    pub fn advance_kinetic(
        &self,
        axis: WidgetLayoutAxis,
        motion: &mut KineticScroll,
        timestamp_ns: u64,
    ) -> Result<(), ViewportError> {
        self.interactive_allocation()?;
        let numbers = self.inner.ranges[axis_index(axis)].adjustment().snapshot();
        if motion.bounds() != KineticBounds::from_adjustment(numbers)? {
            return Err(ViewportError::KineticBoundsMismatch);
        }
        motion.advance_to(timestamp_ns)?;
        self.scroll_to(axis, motion.clamped_position())
    }

    /// Connects a controller on this body to scrolling; deltas commit horizontal then vertical
    /// and an event is consumed when a value moved. Disconnects on drop.
    pub fn bind_scroll_events(
        &self,
        controller: &ScrollEventController,
        units: ViewportScrollEventUnits,
    ) -> Result<ViewportScrollBinding, ViewportError> {
        if !controller
            .widget()
            .is_some_and(|widget| widget.shares_state_with(&self.widget()))
        {
            return Err(ViewportError::ForeignScrollController);
        }
        let viewport = self.downgrade();
        let weak = controller.downgrade();
        let handler = controller.connect_consumer(move |delta| {
            viewport
                .upgrade()
                .is_some_and(|viewport| viewport.dispatch_scroll(&weak, delta, units))
        });
        Ok(ViewportScrollBinding {
            controller: controller.downgrade(),
            handler: Some(handler),
        })
    }

    fn dispatch_scroll(
        &self,
        controller: &WeakScrollEventController,
        delta: &ScrollDelta,
        units: ViewportScrollEventUnits,
    ) -> bool {
        let discrete = matches!(delta.event.input, ScrollInput::Discrete(_))
            || controller
                .upgrade()
                .is_some_and(|controller| controller.flags().contains(ScrollEventFlags::DISCRETE));
        let unit = if discrete {
            units.discrete
        } else {
            units.smooth
        };
        let mut consumed = false;
        for (axis, amount) in AXES.into_iter().zip([delta.dx, delta.dy]) {
            if amount == 0.0 {
                continue;
            }
            let before = self.inner.ranges[axis_index(axis)].adjustment().get_value();
            if let Err(error) = self.scroll_delta(axis, amount, unit) {
                self.inner.class_error.replace(Some(error));
                break;
            }
            consumed |= self.inner.ranges[axis_index(axis)].adjustment().get_value() != before;
        }
        consumed
    }

    /// Start a reusable scroll observation of one axis.
    pub fn observe_scrolls(
        &self,
        axis: WidgetLayoutAxis,
    ) -> Result<ViewportScrollObservation, ViewportError> {
        self.inner.widget.ensure_live()?;
        let state = Rc::new(ObservationState {
            replaced: Cell::new(false),
            active: Cell::new(false),
            unexpected: Cell::new(false),
            history: RefCell::new(Vec::new()),
        });
        let observed = state.clone();
        let viewport = self.downgrade();
        let handler = self.connect_changed(move |change| {
            let ViewportChangeKind::Axis {
                axis: changed,
                kind,
            } = *change
            else {
                return;
            };
            if changed != axis {
                return;
            }
            match kind {
                ViewportAxisChangeKind::Replaced => observed.replaced.set(true),
                ViewportAxisChangeKind::Parameters if observed.active.get() => {
                    observed.unexpected.set(true)
                }
                ViewportAxisChangeKind::Value if observed.active.get() => {
                    let value = viewport.upgrade().map(|viewport| {
                        viewport.inner.ranges[axis_index(axis)]
                            .adjustment()
                            .get_value()
                    });
                    let mut history = observed.history.borrow_mut();
                    if let (Some(value), true) =
                        (value, history.len() < MAX_VIEWPORT_OBSERVED_VALUES)
                    {
                        history.push(value);
                    }
                }
                _ => {}
            }
        });
        Ok(ViewportScrollObservation {
            viewport: self.downgrade(),
            axis,
            handler,
            state,
        })
    }

    /// Observe committed changes; use WeakViewport in self-referencing callbacks.
    pub fn connect_changed(&self, callback: impl Fn(&ViewportChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }
}

/// Caller description of the admitted child. Providers measure content requests before shared
/// base margins and explicit minimum adjustments are applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportChildMeasureSpec {
    pub mode: WidgetRequestMode,
    /// Already-resolved direction for base margin/alignment adjustment.
    pub direction: WidgetLayoutDirection,
}

/// Provider query in the content constraint domain; None is GTK's unconstrained request.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportMeasureQuery {
    pub axis: WidgetLayoutAxis,
    pub mode: WidgetRequestMode,
    pub for_size: Option<u32>,
}

/// Delta interpretation after controller masking/accumulation; smooth events coerced by DISCRETE
/// use discrete units. Local caller policies, not inferred GTK/OS wheel settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ViewportScrollEventUnits {
    /// Continuous caller deltas, commonly Logical for pixel-normalized input.
    pub smooth: ViewportScrollUnit,
    pub discrete: ViewportScrollUnit,
}

/// Consumer connection holding only weak references; dropping it disconnects.
pub struct ViewportScrollBinding {
    controller: WeakScrollEventController,
    handler: Option<HandlerId>,
}

impl ViewportScrollBinding {
    pub fn disconnect(&mut self) -> bool {
        self.handler.take().is_some_and(|handler| {
            self.controller
                .upgrade()
                .is_some_and(|controller| controller.disconnect_consumer(handler))
        })
    }
}

impl Drop for ViewportScrollBinding {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Measurement and allocation of one viewport state with caller-supplied child requests.
pub struct ViewportMeasureContext {
    viewport: Viewport,
    child: Option<(ViewportChildMeasureSpec, WidgetLayoutProperties, bool)>,
    policies: [ViewportScrollPolicy; 2],
    direction: WidgetLayoutDirection,
    // Class allocation passes widget requests that already include base adjustments.
    class_requests: bool,
}

impl ViewportMeasureContext {
    /// A spec is required exactly when a child, possibly hidden, is admitted.
    pub fn new(
        viewport: &Viewport,
        spec: Option<ViewportChildMeasureSpec>,
    ) -> Result<Self, ViewportError> {
        let child = match (viewport.child(), spec) {
            (None, None) => None,
            (Some(child), Some(spec)) => {
                let widget = child.widget_state();
                Some((
                    spec,
                    widget.layout_properties(),
                    widget.is_visible() && !widget.is_destroyed(),
                ))
            }
            _ => return Err(ViewportError::InvalidChildCapability),
        };
        let state = viewport.inner.state.borrow();
        Ok(Self {
            viewport: viewport.clone(),
            child,
            policies: state.policies,
            direction: state.direction,
            class_requests: false,
        })
    }

    /// GtkBin-style child request-mode propagation, or ConstantSize when empty.
    pub fn request_mode(&self) -> WidgetRequestMode {
        self.child
            .map_or(WidgetRequestMode::ConstantSize, |(spec, _, _)| spec.mode)
    }

    fn visible(&self) -> bool {
        self.child.is_some_and(|(_, _, visible)| visible)
    }

    /// Visible child core request; empty or hidden children request zero. The caller owns the
    /// Viewport CSS/base size.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&ViewportMeasureQuery) -> Result<RequestedSize, ViewportError>,
    ) -> Result<RequestedSize, ViewportError> {
        check_extent(for_size)?;
        if !self.visible() {
            return Ok(RequestedSize::new(0, 0)?);
        }
        Measure::new(self, provider).query(axis, for_size)
    }

    /// Computes horizontal and vertical scroll extents in GTK helper order; mutates no
    /// Adjustment.
    pub fn prepare(
        &self,
        clip: PixelRect,
        provider: &mut impl FnMut(&ViewportMeasureQuery) -> Result<RequestedSize, ViewportError>,
    ) -> Result<ViewportAllocation, ViewportError> {
        check_extent(Some(clip.width()))?;
        check_extent(Some(clip.height()))?;
        let mut measure = Measure::new(self, provider);
        let [h_policy, v_policy] = self.policies;
        let mut content = ViewportContentSize {
            width: clip.width(),
            height: clip.height(),
        };
        let mut child_slot = None;
        let mut child_local = None;
        if self.visible() {
            let height = measure.query(WidgetLayoutAxis::Vertical, None)?;
            let scroll_height = v_policy.select(height).max(clip.height());
            let width = measure.query(WidgetLayoutAxis::Horizontal, Some(scroll_height))?;
            content.width = h_policy.select(width).max(clip.width());
            let width = measure.query(WidgetLayoutAxis::Horizontal, None)?;
            let scroll_width = h_policy.select(width).max(clip.width());
            let height = measure.query(WidgetLayoutAxis::Vertical, Some(scroll_width))?;
            content.height = v_policy.select(height).max(clip.height());
            child_slot = Some(PixelRect::new(0, 0, content.width, content.height)?);
            if !self.class_requests {
                let (spec, properties, _) = self.child.ok_or(ViewportError::MissingChild)?;
                let (horizontal, vertical) = if spec.mode == WidgetRequestMode::HeightForWidth {
                    let horizontal = measure.query(WidgetLayoutAxis::Horizontal, None)?;
                    let vertical =
                        measure.query(WidgetLayoutAxis::Vertical, Some(content.width))?;
                    (horizontal, vertical)
                } else {
                    let vertical = measure.query(WidgetLayoutAxis::Vertical, None)?;
                    let horizontal =
                        measure.query(WidgetLayoutAxis::Horizontal, Some(content.height))?;
                    (horizontal, vertical)
                };
                child_local = Some(adjust_child_allocation(
                    content,
                    horizontal,
                    vertical,
                    properties,
                    spec.direction,
                )?);
            }
        }
        let [horizontal, vertical] = self.configured(clip, content)?;
        ViewportAllocation {
            clip,
            content_size: content,
            horizontal_value: horizontal.value,
            vertical_value: vertical.value,
            content: PixelRect::new(clip.x(), clip.y(), content.width, content.height)?,
            child_slot,
            child_local,
            child: None,
        }
        .with_values(horizontal.value, vertical.value)
    }

    fn configured(
        &self,
        clip: PixelRect,
        content: ViewportContentSize,
    ) -> Result<[AdjustmentSnapshot; 2], ViewportError> {
        let rtl = self.direction == WidgetLayoutDirection::RightToLeft;
        Ok([
            configured_axis(
                self.viewport.hadjustment().snapshot(),
                clip.width(),
                content.width,
                rtl,
            )?,
            configured_axis(
                self.viewport.vadjustment().snapshot(),
                clip.height(),
                content.height,
                false,
            )?,
        ])
    }

    /// Prepares, configures H then V, and commits the geometry with the resulting values.
    pub fn allocate(
        &self,
        clip: PixelRect,
        provider: &mut impl FnMut(&ViewportMeasureQuery) -> Result<RequestedSize, ViewportError>,
    ) -> Result<ViewportAllocation, ViewportError> {
        let prepared = self.prepare(clip, provider)?;
        let viewport = &self.viewport;
        for (index, numbers) in self
            .configured(clip, prepared.content_size)?
            .into_iter()
            .enumerate()
        {
            configure(&viewport.inner.ranges[index].adjustment(), numbers)?;
        }
        let geometry = prepared.with_values(
            viewport.hadjustment().get_value(),
            viewport.vadjustment().get_value(),
        )?;
        viewport.inner.state.borrow_mut().allocation = Some(geometry);
        viewport.configure_native(!self.class_requests, true)?;
        viewport.emit(ViewportChangeKind::Allocated);
        Ok(geometry)
    }
}

// Provider queries within one operation are cached by axis and constraint.
struct Measure<'a, F> {
    context: &'a ViewportMeasureContext,
    provider: &'a mut F,
    cache: Vec<(WidgetLayoutAxis, Option<u32>, RequestedSize)>,
}

impl<'a, F> Measure<'a, F>
where
    F: FnMut(&ViewportMeasureQuery) -> Result<RequestedSize, ViewportError>,
{
    fn new(context: &'a ViewportMeasureContext, provider: &'a mut F) -> Self {
        Self {
            context,
            provider,
            cache: Vec::new(),
        }
    }

    fn query(
        &mut self,
        axis: WidgetLayoutAxis,
        constraint: Option<u32>,
    ) -> Result<RequestedSize, ViewportError> {
        let (spec, properties, _) = self.context.child.ok_or(ViewportError::MissingChild)?;
        let constraint = constraint.filter(|_| spec.mode != WidgetRequestMode::ConstantSize);
        if let Some((_, _, request)) = self
            .cache
            .iter()
            .find(|entry| entry.0 == axis && entry.1 == constraint)
        {
            return Ok(*request);
        }
        let class = self.context.class_requests;
        let for_size = match constraint {
            Some(extent) if !class => {
                let opposite = opposite_axis(axis);
                let request = self.query(opposite, None)?;
                let allocation = properties.adjust_size_allocation(
                    opposite,
                    spec.direction,
                    WidgetAxisAllocation {
                        request: axis_size(request),
                        position: 0,
                        size: extent as i32,
                    },
                )?;
                Some(
                    u32::try_from(allocation.size.max(allocation.request.minimum))
                        .map_err(|_| ViewportError::ArithmeticOverflow)?,
                )
            }
            constraint => constraint,
        };
        let raw = (self.provider)(&ViewportMeasureQuery {
            axis,
            mode: spec.mode,
            for_size,
        })?;
        let adjusted = if class {
            axis_size(raw)
        } else {
            properties.adjust_size_request(axis, axis_size(raw))?
        };
        let request = if adjusted.minimum < raw.minimum() as i32
            || adjusted.natural < raw.natural() as i32
            || adjusted.minimum > adjusted.natural
        {
            raw
        } else {
            RequestedSize::new(adjusted.minimum as u32, adjusted.natural as u32)?
        };
        self.cache.push((axis, constraint, request));
        Ok(request)
    }
}

fn zero_adjustment() -> Adjustment {
    Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).expect("zero viewport adjustment is valid")
}

fn configure(source: &Adjustment, numbers: AdjustmentSnapshot) -> Result<(), AdjustmentError> {
    source.configure(
        numbers.value,
        numbers.lower,
        numbers.upper,
        numbers.step_increment,
        numbers.page_increment,
        numbers.page_size,
    )
}

fn viewport_style_extents(style: &StyleCapture) -> Result<WidgetPaintPadding, ViewportError> {
    let computed = style.computed();
    let inset = |margin: i32, padding: u32| {
        u32::try_from(
            (i64::from(margin) + i64::from(padding) + i64::from(computed.border_width)).max(0),
        )
        .ok()
        .filter(|value| *value <= MAX_PIXEL_COUNT)
        .ok_or(ViewportError::ArithmeticOverflow)
    };
    Ok(WidgetPaintPadding {
        left: inset(computed.margin.left, computed.padding.left)?,
        right: inset(computed.margin.right, computed.padding.right)?,
        top: inset(computed.margin.top, computed.padding.top)?,
        bottom: inset(computed.margin.bottom, computed.padding.bottom)?,
    })
}

fn axis_index(axis: WidgetLayoutAxis) -> usize {
    match axis {
        WidgetLayoutAxis::Horizontal => 0,
        WidgetLayoutAxis::Vertical => 1,
    }
}

fn opposite_axis(axis: WidgetLayoutAxis) -> WidgetLayoutAxis {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    }
}

fn extent(content: ViewportContentSize, axis: WidgetLayoutAxis) -> u32 {
    match axis {
        WidgetLayoutAxis::Horizontal => content.width,
        WidgetLayoutAxis::Vertical => content.height,
    }
}

fn axis_size(request: RequestedSize) -> WidgetAxisSize {
    WidgetAxisSize {
        minimum: request.minimum() as i32,
        natural: request.natural() as i32,
    }
}

fn check_extent(extent: Option<u32>) -> Result<(), ViewportError> {
    if extent.is_some_and(|extent| extent > MAX_PIXEL_COUNT) {
        Err(ViewportError::ArithmeticOverflow)
    } else {
        Ok(())
    }
}

fn check_scroll_value(value: f64) -> Result<(), ViewportError> {
    if value.is_finite() && value.abs() <= f64::from(MAX_PIXEL_COUNT) {
        Ok(())
    } else {
        Err(ViewportError::InvalidScrollValue)
    }
}

fn integer_offset(value: f64) -> Result<i64, ViewportError> {
    let offset = -value;
    if !offset.is_finite() || offset < f64::from(i32::MIN) || offset > f64::from(i32::MAX) {
        return Err(ViewportError::ArithmeticOverflow);
    }
    Ok(i64::from(offset as i32))
}

fn configured_axis(
    old: AdjustmentSnapshot,
    page: u32,
    upper: u32,
    preserve_right: bool,
) -> Result<AdjustmentSnapshot, ViewportError> {
    let value = if preserve_right {
        f64::from(upper) - (old.upper - old.value - old.page_size) - f64::from(page)
    } else {
        old.value
    };
    if !value.is_finite() {
        return Err(ViewportError::ArithmeticOverflow);
    }
    let available = upper
        .checked_sub(page)
        .ok_or(ViewportError::ArithmeticOverflow)?;
    Ok(AdjustmentSnapshot {
        value: value.min(f64::from(available)).max(0.0),
        lower: 0.0,
        upper: f64::from(upper),
        step_increment: f64::from(page) * VIEWPORT_STEP_FRACTION,
        page_increment: f64::from(page) * VIEWPORT_PAGE_FRACTION,
        page_size: f64::from(page),
    })
}

fn adjust_child_allocation(
    content: ViewportContentSize,
    horizontal: RequestedSize,
    vertical: RequestedSize,
    properties: WidgetLayoutProperties,
    direction: WidgetLayoutDirection,
) -> Result<PixelRect, ViewportError> {
    let adjust = |axis, request, size: u32| {
        properties.adjust_size_allocation(
            axis,
            direction,
            WidgetAxisAllocation {
                request: axis_size(request),
                position: 0,
                size: size as i32,
            },
        )
    };
    let horizontal = adjust(WidgetLayoutAxis::Horizontal, horizontal, content.width)?;
    let vertical = adjust(WidgetLayoutAxis::Vertical, vertical, content.height)?;
    let contained = horizontal.position >= 0
        && vertical.position >= 0
        && i64::from(horizontal.position) + i64::from(horizontal.size) <= i64::from(content.width)
        && i64::from(vertical.position) + i64::from(vertical.size) <= i64::from(content.height);
    let (x, y, width, height) = if contained {
        (
            horizontal.position,
            vertical.position,
            horizontal.size,
            vertical.size,
        )
    } else {
        (0, 0, content.width as i32, content.height as i32)
    };
    Ok(PixelRect::new(
        i64::from(x),
        i64::from(y),
        width.max(MIN_VIEWPORT_CHILD_ALLOCATION) as u32,
        height.max(MIN_VIEWPORT_CHILD_ALLOCATION) as u32,
    )?)
}
