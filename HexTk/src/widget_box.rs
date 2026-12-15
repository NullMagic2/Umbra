//! Module: hex_toolkit.widget_box
//! Purpose: Own ordered GTK-derived box packing and committed local allocations.
//! Created: 2026-10-05
//! Architecture: The box owns ordered child admissions and commits every edit as a new
//! WidgetBoxSnapshot revision before notifying observers. Signed slot planning adds
//! Start/Center/End, RTL and baseline policy; widget_box_measure owns contextual measurement.
//! Native map/unmap, drawing and awaitable packing use the widget container lifecycle.
//! Provenance: GTK3.24.52 gtkbox.c, GTK team, LGPL-2.0-or-later; independently translated
//! Rust ownership/packing, without retained C source.

#![deny(unsafe_code)]

use crate::box_layout::{BOX_PADDING_EDGES, BoxChild, BoxLayout, BoxLayoutError, BoxOrientation};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize, distribute_natural_allocation};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetState};
use crate::widget_box_measure::{
    WidgetBoxAxisMeasurement, WidgetBoxChildMeasureSpec, WidgetBoxChildMeasurement,
    WidgetBoxMeasureContext, WidgetBoxMeasureError, WidgetBoxMeasureQuery,
};
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAlignment, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutProperties, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

/// Shared Top/Center/Bottom baseline vocabulary, without a duplicated protocol.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WidgetBoxBaselinePosition {
    Top,
    #[default]
    Center,
    Bottom,
}
const MIN_WIDGET_BOX_CONTENT_EXTENT: u32 = 1;
const WIDGET_BOX_NOTIFY_DETAILS: [&str; 4] =
    ["spacing", "homogeneous", "baseline-position", "orientation"];

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum WidgetBoxProperty {
    Orientation,
    Spacing,
    Homogeneous,
    BaselinePosition,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetBoxPropertyValue {
    Orientation(BoxOrientation),
    Spacing(i32),
    Homogeneous(bool),
    BaselinePosition(WidgetBoxBaselinePosition),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxPropertyNotification {
    pub property: WidgetBoxProperty,
    pub value: WidgetBoxPropertyValue,
    pub revision: u64,
}

impl WidgetBoxProperty {
    const ALL: [Self; 4] = [
        Self::Orientation,
        Self::Spacing,
        Self::Homogeneous,
        Self::BaselinePosition,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Orientation => "orientation",
            Self::Spacing => "spacing",
            Self::Homogeneous => "homogeneous",
            Self::BaselinePosition => "baseline-position",
        }
    }

    fn value_in(self, snapshot: &WidgetBoxSnapshot) -> WidgetBoxPropertyValue {
        match self {
            Self::Orientation => WidgetBoxPropertyValue::Orientation(snapshot.orientation),
            Self::Spacing => WidgetBoxPropertyValue::Spacing(i32::from(snapshot.spacing)),
            Self::Homogeneous => WidgetBoxPropertyValue::Homogeneous(snapshot.homogeneous),
            Self::BaselinePosition => {
                WidgetBoxPropertyValue::BaselinePosition(snapshot.baseline_position)
            }
        }
    }
}

/// Packing edge independent of original append/reorder list position.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetBoxPack {
    /// Left/top edge before optional horizontal RTL mirroring.
    Start,
    /// Right/bottom edge before optional horizontal RTL mirroring.
    End,
}

/// Literal child packing properties. Expand OR caller computed expansion shares
/// residual space; fill controls main-axis content within the padded slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxPacking {
    pub expand: bool,
    pub fill: bool,
    pub padding: u16,
    pub pack: WidgetBoxPack,
}

impl Default for WidgetBoxPacking {
    fn default() -> Self {
        Self {
            expand: false,
            fill: true,
            padding: 0,
            pack: WidgetBoxPack::Start,
        }
    }
}

/// Nonreused admission identity of one box; changing order/packing preserves it.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WidgetBoxChildId {
    owner: OwnerId,
    sequence: u64,
}

/// One admission in original order with its child's base properties at the last commit.
#[derive(Clone)]
pub struct WidgetBoxChildSnapshot {
    pub id: WidgetBoxChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
    pub packing: WidgetBoxPacking,
    pub visible: bool,
    pub child_visible: bool,
    pub layout: WidgetLayoutProperties,
}

/// Committed box state: children in original order, exact signed spacing (negative spacing
/// geometry errors) and the last local allocation, cleared by any layout-affecting edit.
#[derive(Clone)]
pub struct WidgetBoxSnapshot {
    pub revision: u64,
    pub children: Vec<WidgetBoxChildSnapshot>,
    pub center: Option<WidgetBoxChildId>,
    pub orientation: BoxOrientation,
    pub spacing: i16,
    pub homogeneous: bool,
    pub baseline_position: WidgetBoxBaselinePosition,
    /// Explicit caller direction for horizontal RTL mirroring.
    pub direction: WidgetLayoutDirection,
    pub allocation: Option<WidgetBoxAllocation>,
}

/// Explicit caller measurement for one admission; requests already include margins, overrides
/// and size-group effects. Allocation needs main requests valid for the cross extent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxChildRequest {
    pub id: WidgetBoxChildId,
    pub horizontal: RequestedSize,
    pub vertical: RequestedSize,
    /// Already computed main-axis expansion, including base override/subtree policy.
    pub computed_expand: bool,
    pub baselines: Option<WidgetBaselines>,
}

/// Aggregate requests including the symmetric outer inset. GTK intermediate vertical
/// aggregates may have natural below minimum, which is preserved rather than normalized.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxMeasurement {
    pub horizontal: RequestedSize,
    pub vertical_minimum: u32,
    pub vertical_natural: u32,
    /// Horizontal-box vertical baseline pair, including the outer inset.
    pub baselines: Option<WidgetBaselines>,
}

/// One visible child's padded slot and filled content. A horizontal box baseline is relative
/// to the cross interior; a vertical box forwards the parent baseline after the outer inset.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxChildAllocation {
    pub id: WidgetBoxChildId,
    pub slot: PixelRect,
    pub content: PixelRect,
    pub baseline: Option<i32>,
}

/// Local geometry for the visible children in original list order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WidgetBoxAllocation {
    pub parent: PixelRect,
    pub children: Vec<WidgetBoxChildAllocation>,
    /// Unassigned main-axis space after side groups and any visible center.
    pub unused_main: u32,
    pub baseline: Option<i32>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetBoxChangeKind {
    PropertyNotified(WidgetBoxProperty),
    Added(WidgetBoxChildId),
    Removed(WidgetBoxChildId),
    Packing(WidgetBoxChildId),
    Reordered(WidgetBoxChildId),
    ChildProperties(WidgetBoxChildId),
    /// Orientation, spacing, homogeneous, baseline or direction changed.
    Policy,
    Invalidated,
    Allocated,
    Destroyed,
}

/// Committed before/after states delivered to changed observers.
#[derive(Clone)]
pub struct WidgetBoxChange {
    pub kind: WidgetBoxChangeKind,
    pub before: WidgetBoxSnapshot,
    pub after: WidgetBoxSnapshot,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetBoxError {
    Widget(WidgetError),
    Style,
    ForeignChild,
    MissingChild,
    DuplicateRequest,
    MissingRequest,
    NegativeSpacingUnsupported,
    /// Baseline pair is negative, outside its matching heights or inconsistent.
    InvalidBaseline,
    /// A layout capture outlived the box revision it was taken from.
    ObsoleteSnapshot,
    /// Checked signed coordinate or pixel-domain arithmetic failed.
    ArithmeticOverflow,
    Layout(BoxLayoutError),
    Request(LayoutError),
    Geometry(GeometryError),
    /// Native realization, mapping or unrealization during a parent change failed.
    Native,
    WrongProperty,
}

impl From<crate::widget::WidgetParentError> for WidgetBoxError {
    fn from(error: crate::widget::WidgetParentError) -> Self {
        match error {
            crate::widget::WidgetParentError::Widget(error) => Self::Widget(error),
            _ => Self::Native,
        }
    }
}

impl From<WidgetError> for WidgetBoxError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<BoxLayoutError> for WidgetBoxError {
    fn from(error: BoxLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<GeometryError> for WidgetBoxError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<LayoutError> for WidgetBoxError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl fmt::Display for WidgetBoxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "owning box error: {self:?}")
    }
}

impl std::error::Error for WidgetBoxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            _ => None,
        }
    }
}

/// CSS sibling nodes of the visible children in CSS order, plus the target's position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct WidgetBoxCssObservation {
    pub target: Option<WidgetBoxChildId>,
    pub position: Option<crate::css::CssSiblingPosition>,
    pub nodes: Vec<crate::css::CssNode>,
}

struct State {
    owner: OwnerId,
    next_child: u64,
    snapshot: WidgetBoxSnapshot,
    handlers: BTreeMap<WidgetBoxChildId, HandlerId>,
    css_order: Vec<WidgetBoxChildId>,
    css_direction: WidgetLayoutDirection,
}

struct Inner {
    widget: WidgetState,
    child_properties: bool,
    orientation_style: crate::widget::WidgetOrientationStyle,
    style_error: RefCell<Option<crate::widget::WidgetStyleError>>,
    default_expand: Cell<bool>,
    state: RefCell<State>,
    changed: Signal<WidgetBoxChange>,
    base_handler: Cell<Option<HandlerId>>,
    layout_error: RefCell<Option<WidgetBoxMeasureError>>,
}

/// One level of a child's child-notify freeze; dropping it thaws the queued notifications.
struct ChildNotifyFreeze(WidgetState);

impl ChildNotifyFreeze {
    fn new(widget: &WidgetState) -> Self {
        widget.freeze_child_notify();
        Self(widget.clone())
    }
}

impl Drop for ChildNotifyFreeze {
    fn drop(&mut self) {
        let _ = self.0.thaw_child_notify();
    }
}

/// A committed admission whose child notifications are still frozen.
struct PendingPack {
    id: WidgetBoxChildId,
    widget: WidgetState,
    change: Option<WidgetBoxChange>,
    published: Result<bool, crate::widget::WidgetParentError>,
    freeze: ChildNotifyFreeze,
    notifications: Vec<&'static str>,
}

struct BoxWidgetClass(RefCell<Weak<Inner>>);

impl BoxWidgetClass {
    fn owner(&self) -> Option<WidgetBox> {
        self.0.borrow().upgrade().map(|inner| WidgetBox { inner })
    }

    fn measure(
        &self,
        axis: WidgetLayoutAxis,
        constraint: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        let unset = WidgetBaselines {
            minimum: NO_WIDGET_BASELINE,
            natural: NO_WIDGET_BASELINE,
        };
        let fallback = WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        let Some(owner) = self.owner() else {
            return (fallback, unset);
        };
        match owner.measure_widgets(axis, constraint) {
            Ok(measured) => (measured.size, measured.baselines.unwrap_or(unset)),
            Err(error) => {
                owner.inner.layout_error.replace(Some(error));
                (fallback, unset)
            }
        }
    }
}

impl WidgetClass for BoxWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_container_children(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, crate::widget_layout::WidgetLayoutError> {
        crate::container::adjust_container_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, crate::widget_layout::WidgetLayoutError>
    {
        crate::container::adjust_container_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, crate::widget_layout::WidgetLayoutError> {
        crate::container::adjust_container_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, crate::widget_layout::WidgetLayoutError> {
        crate::container::adjust_container_baseline_allocation(widget, baseline)
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(owner) = self
            .owner()
            .filter(|owner| owner.widget().shares_state_with(widget))
        {
            owner.reverse_css_children(widget.direction());
        }
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(owner) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        owner.request_mode_widgets().unwrap_or_else(|error| {
            owner.inner.layout_error.replace(Some(error));
            WidgetRequestMode::ConstantSize
        })
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1).0
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1).0
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height).0
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width).0
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let owner = self.owner().ok_or(WidgetClassError::InvalidRequest)?;
        owner
            .allocate_widgets(allocation, baseline)
            .map_err(|error| {
                owner.inner.layout_error.replace(Some(error));
                WidgetClassError::InvalidRequest
            })
    }
}

fn box_class_error(error: WidgetClassError) -> WidgetBoxMeasureError {
    WidgetBoxMeasureError::CallbackRejected(error.to_string())
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        let state = self.state.get_mut();
        for child in &state.snapshot.children {
            if let Some(handler) = state.handlers.remove(&child.id) {
                child.widget.disconnect_changed(handler);
            }
            child.widget.release_container_parent(state.owner);
        }
    }
}

/// Concrete local owning box. Last-owner drop releases claims without destroying children;
/// explicit base destruction destroys admitted states. No auto-show or child flag forcing.
#[derive(Clone)]
pub struct WidgetBox {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakWidgetBox {
    inner: Weak<Inner>,
}

impl WeakWidgetBox {
    pub fn upgrade(&self) -> Option<WidgetBox> {
        self.inner.upgrade().map(|inner| WidgetBox { inner })
    }
}

impl WidgetObject for WidgetBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child.clone())
            .map(|_| ())
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        use crate::widget_object::WidgetChildRemovalError;
        let id = self
            .child_id_of(&child.widget_state())
            .ok_or(WidgetChildRemovalError::NotChild)?;
        self.remove(id).map_err(WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        let snapshot = &state.snapshot;
        let side = move |pack: WidgetBoxPack| {
            snapshot.children.iter().filter(move |child| {
                Some(child.id) != snapshot.center && child.packing.pack == pack
            })
        };
        let center = snapshot
            .children
            .iter()
            .filter(|child| Some(child.id) == snapshot.center);
        crate::widget_object::collect_show_all_children(
            side(WidgetBoxPack::Start)
                .chain(center)
                .chain(side(WidgetBoxPack::End).rev())
                .map(|child| &child.object),
        )
    }
}

impl Default for WidgetBox {
    fn default() -> Self {
        Self::new(BoxOrientation::Horizontal, 0)
    }
}

fn shown(widget: &WidgetState) -> bool {
    widget.is_visible() && !widget.is_destroyed()
}

fn capture_properties(snapshot: &mut WidgetBoxSnapshot) {
    for child in &mut snapshot.children {
        child.visible = shown(&child.widget);
        child.child_visible = child.widget.is_child_visible();
        child.layout = child.widget.layout_properties();
    }
}

/// Compares everything that affects layout; revision and allocation are excluded.
fn same_layout(left: &WidgetBoxSnapshot, right: &WidgetBoxSnapshot) -> bool {
    left.center == right.center
        && left.orientation == right.orientation
        && left.spacing == right.spacing
        && left.homogeneous == right.homogeneous
        && left.baseline_position == right.baseline_position
        && left.direction == right.direction
        && left.children.len() == right.children.len()
        && left
            .children
            .iter()
            .zip(&right.children)
            .all(|(left, right)| {
                left.id == right.id
                    && left.packing == right.packing
                    && left.visible == right.visible
                    && left.child_visible == right.child_visible
                    && left.layout == right.layout
            })
}

fn replace_changed<T: Copy + PartialEq>(slot: &mut T, value: T) -> bool {
    let changed = *slot != value;
    *slot = value;
    changed
}

impl WidgetBox {
    /// Create hidden/sensitive empty owning state, nonhomogeneous and Center baseline.
    pub fn new(orientation: BoxOrientation, spacing: i16) -> Self {
        Self::with_class_wrapper(orientation, spacing, |class| class)
    }

    /// GTK validates the spacing property before its signed-16-bit storage conversion.
    pub fn new_with_spacing(
        orientation: BoxOrientation,
        spacing: i32,
    ) -> Result<Self, crate::widget::WidgetStyleError> {
        Self::construct_named(orientation, spacing, false, "GtkBox", false)
    }

    pub fn horizontal(
        homogeneous: bool,
        spacing: i32,
    ) -> Result<Self, crate::widget::WidgetStyleError> {
        Self::construct_named(
            BoxOrientation::Horizontal,
            spacing,
            homogeneous,
            "GtkHBox",
            true,
        )
    }

    pub fn vertical(
        homogeneous: bool,
        spacing: i32,
    ) -> Result<Self, crate::widget::WidgetStyleError> {
        Self::construct_named(
            BoxOrientation::Vertical,
            spacing,
            homogeneous,
            "GtkVBox",
            true,
        )
    }

    /// HBox/VBox bodies default add() to expanding children.
    fn construct_named(
        orientation: BoxOrientation,
        spacing: i32,
        homogeneous: bool,
        nominal: &'static str,
        default_expand: bool,
    ) -> Result<Self, crate::widget::WidgetStyleError> {
        let owner = Self::with_class(
            |class| WidgetState::with_builtin_class(class, nominal, "box"),
            orientation,
            spacing.max(0) as i16,
            true,
        );
        owner.inner.default_expand.set(default_expand);
        owner.inner.state.borrow_mut().snapshot.homogeneous = homogeneous;
        owner.synchronize_orientation_style()?;
        Ok(owner)
    }

    pub(crate) fn with_class_wrapper(
        orientation: BoxOrientation,
        spacing: i16,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        Self::with_wrapped_class(orientation, spacing, true, wrap)
    }

    pub(crate) fn with_internal_class_wrapper(
        orientation: BoxOrientation,
        spacing: i16,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        Self::with_wrapped_class(orientation, spacing, false, wrap)
    }

    fn with_wrapped_class(
        orientation: BoxOrientation,
        spacing: i16,
        child_properties: bool,
        wrap: impl FnOnce(Rc<dyn WidgetClass>) -> Rc<dyn WidgetClass>,
    ) -> Self {
        let owner = Self::with_class(
            |class| WidgetState::with_builtin_class(wrap(class), "GtkBox", "box"),
            orientation,
            spacing,
            child_properties,
        );
        owner.retain_orientation_style();
        owner
    }

    pub fn with_style_class(
        orientation: BoxOrientation,
        spacing: i16,
        metadata: crate::widget::WidgetStyleClass,
    ) -> Self {
        let owner = Self::with_class(
            |class| WidgetState::with_style_class(class, metadata),
            orientation,
            spacing,
            true,
        );
        owner.retain_orientation_style();
        owner
    }

    /// Builds the base widget around this box's class and binds both back to the box.
    fn with_class(
        widget: impl FnOnce(Rc<dyn WidgetClass>) -> WidgetState,
        orientation: BoxOrientation,
        spacing: i16,
        child_properties: bool,
    ) -> Self {
        let class = Rc::new(BoxWidgetClass(RefCell::new(Weak::new())));
        let owner = Self::with_widget_policy(
            widget(class.clone()),
            orientation,
            spacing,
            child_properties,
        );
        *class.0.borrow_mut() = Rc::downgrade(&owner.inner);
        owner.widget().bind_box_style_owner(owner.downgrade());
        owner
    }

    pub(crate) fn with_widget(
        widget: WidgetState,
        orientation: BoxOrientation,
        spacing: i16,
    ) -> Self {
        Self::with_widget_policy(widget, orientation, spacing, true)
    }

    // Composite layout retains parent services without GtkBox child-property notices.
    pub(crate) fn with_internal_widget(
        widget: WidgetState,
        orientation: BoxOrientation,
        spacing: i16,
    ) -> Self {
        Self::with_widget_policy(widget, orientation, spacing, false)
    }

    fn with_widget_policy(
        widget: WidgetState,
        orientation: BoxOrientation,
        spacing: i16,
        child_properties: bool,
    ) -> Self {
        let css_direction = widget.direction();
        let widget_box = Self {
            inner: Rc::new(Inner {
                widget,
                child_properties,
                orientation_style: crate::widget::WidgetOrientationStyle::new(),
                style_error: RefCell::new(None),
                default_expand: Cell::new(false),
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    next_child: 0,
                    handlers: BTreeMap::new(),
                    css_order: Vec::new(),
                    css_direction,
                    snapshot: WidgetBoxSnapshot {
                        revision: 0,
                        children: Vec::new(),
                        center: None,
                        orientation,
                        spacing,
                        homogeneous: false,
                        baseline_position: WidgetBoxBaselinePosition::Center,
                        direction: WidgetLayoutDirection::LeftToRight,
                        allocation: None,
                    },
                }),
                changed: Signal::new(),
                base_handler: Cell::new(None),
                layout_error: RefCell::new(None),
            }),
        };
        let body_source = widget_box.downgrade();
        widget_box
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = widget_box.downgrade();
        let handler = widget_box
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(widget_box) = weak.upgrade() {
                        widget_box.destroy_children();
                    }
                }
            })
            .expect("new owning box state is live");
        widget_box.inner.base_handler.set(Some(handler));
        widget_box
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    /// GtkContainer border-width: empty space the automatic size adjustment keeps around the
    /// children; changes notify border-width and queue a resize once realized.
    pub fn border_width(&self) -> u16 {
        self.widget().container_border_width()
    }

    pub fn set_border_width(&self, width: u16) -> Result<(), crate::widget::WidgetError> {
        self.widget().set_container_border_width(width)
    }

    pub fn downgrade(&self) -> WeakWidgetBox {
        WeakWidgetBox {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub(crate) fn reverse_css_children(&self, direction: WidgetLayoutDirection) {
        let mut state = self.inner.state.borrow_mut();
        if state.snapshot.orientation == BoxOrientation::Horizontal {
            state.css_order.reverse();
        }
        state.css_direction = direction;
    }

    pub(crate) fn css_child_observation(
        &self,
        child: &WidgetState,
    ) -> Result<WidgetBoxCssObservation, WidgetBoxError> {
        let id = self
            .child_id_of(child)
            .ok_or(WidgetBoxError::MissingChild)?;
        self.css_observation(Some(id))
    }

    /// Zero-allocation sibling position for positional pseudo-classes (`:first-child`,
    /// `:last-child`, `:nth-child`, `:only-child`) when no `+`/`~` sibling combinators exist.
    pub(crate) fn css_child_position(
        &self,
        child: &WidgetState,
    ) -> Result<crate::css::CssSiblingPosition, WidgetBoxError> {
        let state = self.inner.state.borrow();
        let children = &state.snapshot.children;
        let target = children
            .iter()
            .find(|entry| entry.widget.shares_state_with(child))
            .map(|entry| entry.id)
            .ok_or(WidgetBoxError::MissingChild)?;
        let mut by_id: Option<BTreeMap<WidgetBoxChildId, usize>> = None;
        let mut index = None;
        let mut count: u32 = 0;
        for (pos, id) in state.css_order.iter().enumerate() {
            let entry = if let Some(direct) = children.get(pos).filter(|c| c.id == *id) {
                direct
            } else {
                let map = by_id.get_or_insert_with(|| {
                    children
                        .iter()
                        .enumerate()
                        .map(|(i, c)| (c.id, i))
                        .collect()
                });
                let child_idx = *map.get(id).ok_or(WidgetBoxError::MissingChild)?;
                &children[child_idx]
            };
            if *id == target {
                index = Some(count);
                count += 1;
            } else if shown(&entry.widget) {
                count += 1;
            }
        }
        let index = index.ok_or(WidgetBoxError::MissingChild)?;
        crate::css::CssSiblingPosition::new(index, count).map_err(|_| WidgetBoxError::Style)
    }

    /// A target is positioned among the visible siblings in CSS order, counting itself.
    pub(crate) fn css_observation(
        &self,
        target: Option<WidgetBoxChildId>,
    ) -> Result<WidgetBoxCssObservation, WidgetBoxError> {
        let state = self.inner.state.borrow();
        let mut nodes = Vec::new();
        let mut position = None;
        if let Some(target) = target {
            Self::child_index(&state, target)?;
            let children = &state.snapshot.children;
            let mut by_id: Option<BTreeMap<WidgetBoxChildId, usize>> = None;
            let mut index = None;
            for (pos, id) in state.css_order.iter().enumerate() {
                let child = if let Some(direct) = children.get(pos).filter(|c| c.id == *id) {
                    direct
                } else {
                    let map = by_id.get_or_insert_with(|| {
                        children
                            .iter()
                            .enumerate()
                            .map(|(i, c)| (c.id, i))
                            .collect()
                    });
                    let child_idx = *map.get(id).ok_or(WidgetBoxError::MissingChild)?;
                    &children[child_idx]
                };
                if *id == target {
                    index = Some(nodes.len() as u32);
                } else if !shown(&child.widget) {
                    continue;
                }
                nodes.push(child.widget.css_sibling_node()?);
            }
            let index = index.ok_or(WidgetBoxError::MissingChild)?;
            position = Some(
                crate::css::CssSiblingPosition::new(index, nodes.len() as u32)
                    .map_err(|_| WidgetBoxError::Style)?,
            );
        }
        Ok(WidgetBoxCssObservation {
            target,
            position,
            nodes,
        })
    }

    pub fn take_style_error(&self) -> Option<crate::widget::WidgetStyleError> {
        self.inner.style_error.borrow_mut().take()
    }

    fn synchronize_orientation_style(&self) -> Result<(), crate::widget::WidgetStyleError> {
        let orientation = self.orientation();
        self.inner
            .orientation_style
            .synchronize(&self.widget(), orientation, || {
                self.orientation() == orientation
            })
    }

    fn retain_orientation_style(&self) -> bool {
        match self.synchronize_orientation_style() {
            Ok(()) => true,
            Err(error) => {
                self.inner.style_error.replace(Some(error));
                false
            }
        }
    }

    fn widget_measure_context(&self) -> Result<WidgetBoxMeasureContext, WidgetBoxMeasureError> {
        let snapshot = self.snapshot();
        let mut specs = Vec::with_capacity(snapshot.children.len());
        for child in &snapshot.children {
            let widget = &child.widget;
            specs.push(WidgetBoxChildMeasureSpec {
                id: child.id,
                mode: widget.request_mode().map_err(box_class_error)?,
                direction: widget.direction(),
                horizontal_expand: widget
                    .compute_expand(WidgetLayoutAxis::Horizontal)
                    .map_err(box_class_error)?,
                vertical_expand: widget
                    .compute_expand(WidgetLayoutAxis::Vertical)
                    .map_err(box_class_error)?,
            });
        }
        let mut context = WidgetBoxMeasureContext::new(self, &specs)?;
        context.set_native_direction(self.widget().direction());
        Ok(context)
    }

    fn measure_widget_child(
        context: &WidgetBoxMeasureContext,
        query: &WidgetBoxMeasureQuery,
    ) -> Result<WidgetBoxChildMeasurement, WidgetBoxMeasureError> {
        let child = context
            .snapshot()
            .children
            .iter()
            .find(|child| child.id == query.id)
            .ok_or(WidgetBoxMeasureError::MissingChild)?;
        let constraint = query.for_size.map_or(-1, |value| value as i32);
        let (size, baselines) = match query.axis {
            WidgetLayoutAxis::Horizontal => (
                crate::container::bordered_content_axis(&child.widget, query.axis, constraint)
                    .map_err(box_class_error)?,
                None,
            ),
            WidgetLayoutAxis::Vertical => {
                let (size, baselines) = crate::container::bordered_content_height_and_baseline(
                    &child.widget,
                    constraint,
                )
                .map_err(box_class_error)?;
                let baselines = match (baselines.minimum, baselines.natural) {
                    (NO_WIDGET_BASELINE, NO_WIDGET_BASELINE) => None,
                    (minimum, natural) if minimum >= 0 && natural >= 0 => Some(baselines),
                    _ => return Err(WidgetBoxMeasureError::UnsupportedBaseline),
                };
                (size, baselines)
            }
        };
        Ok(WidgetBoxChildMeasurement {
            size: RequestedSize::new(size.minimum as u32, size.natural as u32)?,
            baselines,
        })
    }

    pub(crate) fn request_mode_widgets(&self) -> Result<WidgetRequestMode, WidgetBoxMeasureError> {
        Ok(self.widget_measure_context()?.request_mode())
    }

    pub fn measure_widgets(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetBoxAxisMeasurement, WidgetBoxMeasureError> {
        if for_size < -1 {
            return Err(WidgetBoxMeasureError::ArithmeticOverflow);
        }
        let context = self.widget_measure_context()?;
        context.measure_axis(axis, u32::try_from(for_size).ok(), 0, &mut |query| {
            Self::measure_widget_child(&context, query)
        })
    }

    /// Commits the local allocation, then size-allocates Start children, End children and the
    /// visible center (GTK order). Children removed by a child callback are skipped.
    pub fn allocate_widgets(
        &self,
        bounds: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetBoxMeasureError> {
        if bounds.width < 0 || bounds.height < 0 || baseline < NO_WIDGET_BASELINE {
            return Err(WidgetBoxMeasureError::ArithmeticOverflow);
        }
        let bounds = PixelRect::new(
            i64::from(bounds.x),
            i64::from(bounds.y),
            bounds.width as u32,
            bounds.height as u32,
        )
        .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?;
        let context = self.widget_measure_context()?;
        let allocation = context.allocate(
            bounds,
            0,
            (baseline >= 0).then_some(baseline),
            &mut |query| Self::measure_widget_child(&context, query),
        )?;
        let revision = self.current_revision();
        let snapshot = context.snapshot();
        let mut delivery = Vec::with_capacity(allocation.children.len());
        for child_allocation in &allocation.children {
            let child = snapshot
                .children
                .iter()
                .find(|child| child.id == child_allocation.id)
                .ok_or(WidgetBoxMeasureError::MissingChild)?;
            let rank = if Some(child.id) == snapshot.center {
                2
            } else {
                usize::from(child.packing.pack == WidgetBoxPack::End)
            };
            delivery.push((rank, child, child_allocation));
        }
        delivery.sort_by_key(|(rank, _, _)| *rank);
        // As gtk_box_size_allocate walks its live list, a child removed by an earlier child's
        // callback is skipped and the rest keep this plan; the edit queued the next layout.
        for (_, child, child_allocation) in delivery {
            if self.current_revision() != revision
                && Self::child_index(&self.inner.state.borrow(), child.id).is_err()
            {
                continue;
            }
            let content = child_allocation.content;
            let rectangle = GdkRectangle {
                x: i32::try_from(content.x())
                    .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?,
                y: i32::try_from(content.y())
                    .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?,
                width: content.width() as i32,
                height: content.height() as i32,
            };
            child
                .widget
                .size_allocate_with_baseline(
                    rectangle,
                    child_allocation.baseline.unwrap_or(NO_WIDGET_BASELINE),
                )
                .map_err(box_class_error)?;
        }
        Ok(())
    }

    pub fn take_layout_error(&self) -> Option<WidgetBoxMeasureError> {
        self.inner.layout_error.borrow_mut().take()
    }

    pub fn property(&self, property: WidgetBoxProperty) -> WidgetBoxPropertyValue {
        property.value_in(&self.inner.state.borrow().snapshot)
    }

    /// Dispatches to the typed setter while the owner's property notifications are frozen.
    pub fn set_property(
        &self,
        property: WidgetBoxProperty,
        value: WidgetBoxPropertyValue,
    ) -> Result<(), WidgetBoxError> {
        let _freeze = self.widget().freeze_property_notify();
        match (property, value) {
            (WidgetBoxProperty::Orientation, WidgetBoxPropertyValue::Orientation(value)) => {
                self.set_orientation(value)
            }
            (WidgetBoxProperty::Spacing, WidgetBoxPropertyValue::Spacing(value)) => {
                self.set_spacing_raw(value.max(0))
            }
            (WidgetBoxProperty::Homogeneous, WidgetBoxPropertyValue::Homogeneous(value)) => {
                self.set_homogeneous(value)
            }
            (
                WidgetBoxProperty::BaselinePosition,
                WidgetBoxPropertyValue::BaselinePosition(value),
            ) => self.set_baseline_position(value),
            _ => Err(WidgetBoxError::WrongProperty),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&WidgetBoxPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&WIDGET_BOX_NOTIFY_DETAILS, move |event| {
                let property = WidgetBoxProperty::ALL
                    .into_iter()
                    .find(|property| property.name() == event.name);
                let (Some(property), Some(owner)) = (property, weak.upgrade()) else {
                    return;
                };
                let notification = {
                    let state = owner.inner.state.borrow();
                    WidgetBoxPropertyNotification {
                        property,
                        value: property.value_in(&state.snapshot),
                        revision: state.snapshot.revision,
                    }
                };
                callback(&notification);
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub fn set_property_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.widget().set_notify_handler_blocked(handler, blocked)
    }

    /// Owned record with current base properties; a changed child property drops the allocation.
    pub fn snapshot(&self) -> WidgetBoxSnapshot {
        let mut snapshot = self.inner.state.borrow().snapshot.clone();
        let before = snapshot.clone();
        capture_properties(&mut snapshot);
        if !same_layout(&before, &snapshot) {
            snapshot.allocation = None;
        }
        snapshot
    }

    pub fn current_revision(&self) -> u64 {
        self.inner.state.borrow().snapshot.revision
    }

    pub fn center_widget(&self) -> Option<OwnedWidget> {
        let state = self.inner.state.borrow();
        state
            .snapshot
            .children
            .iter()
            .find(|child| Some(child.id) == state.snapshot.center)
            .map(|child| child.object.clone())
    }

    pub fn center_child_id(&self) -> Option<WidgetBoxChildId> {
        self.inner.state.borrow().snapshot.center
    }

    fn designate_center(&self, id: WidgetBoxChildId) -> Result<(), WidgetBoxError> {
        let mut state = self.inner.state.borrow_mut();
        Self::child_index(&state, id)?;
        state.snapshot.center = Some(id);
        state.snapshot.allocation = None;
        state.snapshot.revision += 1;
        Ok(())
    }

    /// Replacement removes before packing (even the same body); callbacks see the new admission
    /// as a Start child until packing returns. Native teardown and mapping finish before return.
    pub fn set_center_widget(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<WidgetBoxChildId>, WidgetBoxError> {
        if let Some(id) = self.center_child_id() {
            self.remove(id)?;
        }
        let Some(object) = object else {
            return Ok(None);
        };
        let id = self.pack_now(object.clone(), WidgetBoxPacking::default(), false)?;
        self.designate_center(id)?;
        Ok(Some(id))
    }

    pub async fn set_center_widget_async(
        &self,
        object: Option<&OwnedWidget>,
    ) -> Result<Option<WidgetBoxChildId>, WidgetBoxError> {
        if let Some(id) = self.center_child_id() {
            self.remove_async(id).await?;
        }
        let Some(object) = object else {
            return Ok(None);
        };
        let id = self
            .pack_native(object.clone(), WidgetBoxPacking::default(), false)
            .await?;
        self.designate_center(id)?;
        Ok(Some(id))
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().snapshot.orientation
    }

    /// Read stored signed spacing exactly, including unsupported negative geometry.
    pub fn spacing(&self) -> i16 {
        self.inner.state.borrow().snapshot.spacing
    }

    pub fn homogeneous(&self) -> bool {
        self.inner.state.borrow().snapshot.homogeneous
    }

    pub fn baseline_position(&self) -> WidgetBoxBaselinePosition {
        self.inner.state.borrow().snapshot.baseline_position
    }

    fn live(&self) -> Result<(), WidgetBoxError> {
        if self.inner.widget.is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn child_index(state: &State, id: WidgetBoxChildId) -> Result<usize, WidgetBoxError> {
        if id.owner != state.owner {
            return Err(WidgetBoxError::ForeignChild);
        }
        state
            .snapshot
            .children
            .iter()
            .position(|child| child.id == id)
            .ok_or(WidgetBoxError::MissingChild)
    }

    pub(crate) fn child_id_of(&self, widget: &WidgetState) -> Option<WidgetBoxChildId> {
        let state = self.inner.state.borrow();
        let mut children = state.snapshot.children.iter();
        children
            .find(|child| child.widget.shares_state_with(widget))
            .map(|child| child.id)
    }

    fn child_widget(&self, id: WidgetBoxChildId) -> Result<WidgetState, WidgetBoxError> {
        let state = self.inner.state.borrow();
        Ok(state.snapshot.children[Self::child_index(&state, id)?]
            .widget
            .clone())
    }

    /// Keeps CSS sibling order: an added, reordered or repacked child goes after the previous
    /// same-edge sibling, mirrored for End packing and for horizontal RTL.
    fn update_css_order(
        state: &mut State,
        before: &WidgetBoxSnapshot,
        after: &WidgetBoxSnapshot,
        kind: WidgetBoxChangeKind,
    ) {
        let reposition = match kind {
            WidgetBoxChangeKind::Added(id) | WidgetBoxChangeKind::Reordered(id) => Some(id),
            WidgetBoxChangeKind::Packing(id) => {
                let old = before.children.iter().find(|child| child.id == id);
                let new = after.children.iter().find(|child| child.id == id);
                old.zip(new)
                    .filter(|(old, new)| old.packing.pack != new.packing.pack)
                    .map(|_| id)
            }
            WidgetBoxChangeKind::Removed(id) => {
                state.css_order.retain(|child| *child != id);
                None
            }
            WidgetBoxChangeKind::Destroyed => {
                state.css_order.clear();
                None
            }
            _ => None,
        };
        let Some(id) = reposition else {
            return;
        };
        let Some(index) = after.children.iter().position(|child| child.id == id) else {
            return;
        };
        let pack = after.children[index].packing.pack;
        let previous = after.children[..index]
            .iter()
            .rev()
            .find(|child| child.packing.pack == pack)
            .map(|child| child.id);
        state.css_order.retain(|child| *child != id);
        let reverse = (pack == WidgetBoxPack::End)
            ^ (after.orientation == BoxOrientation::Horizontal
                && state.css_direction == WidgetLayoutDirection::RightToLeft);
        let index = previous.and_then(|id| state.css_order.iter().position(|child| *child == id));
        let insertion = match (reverse, index) {
            (true, Some(index)) => index,
            (false, Some(index)) => index + 1,
            (true, None) => state.css_order.len(),
            (false, None) => 0,
        };
        state.css_order.insert(insertion, id);
    }

    /// Applies edit to a copy with refreshed child properties and commits the next revision.
    /// Layout edits drop the stale allocation; unchanged results commit only for forced kinds.
    fn commit_locked(
        state: &mut State,
        kind: WidgetBoxChangeKind,
        edit: impl FnOnce(&mut WidgetBoxSnapshot),
    ) -> Option<WidgetBoxChange> {
        let before = state.snapshot.clone();
        let mut after = before.clone();
        capture_properties(&mut after);
        edit(&mut after);
        let same = same_layout(&before, &after);
        if !same && kind != WidgetBoxChangeKind::Allocated {
            after.allocation = None;
        }
        let forced = matches!(
            kind,
            WidgetBoxChangeKind::Invalidated
                | WidgetBoxChangeKind::Destroyed
                | WidgetBoxChangeKind::PropertyNotified(_)
        );
        Self::update_css_order(state, &before, &after, kind);
        if !forced && same && before.allocation == after.allocation {
            return None;
        }
        after.revision = before.revision + 1;
        state.snapshot = after.clone();
        Some(WidgetBoxChange {
            kind,
            before,
            after,
        })
    }

    /// Notifies changed box properties, queues an owner resize and then emits the change.
    fn deliver(&self, change: Option<WidgetBoxChange>, resize: bool) -> Result<(), WidgetBoxError> {
        if let Some(change) = &change {
            for property in WidgetBoxProperty::ALL {
                if property.value_in(&change.before) != property.value_in(&change.after)
                    || change.kind == WidgetBoxChangeKind::PropertyNotified(property)
                {
                    self.widget().notify_property(property.name());
                }
            }
        }
        let resized = if resize {
            self.widget().queue_resize()
        } else {
            Ok(())
        };
        if let Some(change) = &change {
            self.inner.changed.emit(change);
        }
        Ok(resized?)
    }

    /// The edit returns whether the owner should queue a resize.
    fn commit(
        &self,
        kind: WidgetBoxChangeKind,
        edit: impl FnOnce(&mut WidgetBoxSnapshot) -> bool,
    ) -> Result<(), WidgetBoxError> {
        // Terminal destroy: a destroyed box keeps its last policy and notifies nothing.
        self.live()?;
        let mut resize = false;
        let change = Self::commit_locked(&mut self.inner.state.borrow_mut(), kind, |snapshot| {
            resize = edit(snapshot);
        });
        self.deliver(change, resize)
    }

    /// Emits child-property notifications and an optional visible child resize, thaws the
    /// child's notify freeze, then emits the committed change.
    fn finish_child_change(
        &self,
        change: Option<WidgetBoxChange>,
        widget: &WidgetState,
        notifications: &[&'static str],
        freeze: Option<ChildNotifyFreeze>,
        resize: bool,
    ) -> Result<(), WidgetBoxError> {
        if self.inner.child_properties {
            for name in notifications {
                widget.child_notify(name)?;
            }
        }
        if resize && widget.is_visible() && self.widget().is_visible() {
            widget.queue_resize()?;
        }
        drop(freeze);
        if let Some(change) = &change {
            self.inner.changed.emit(change);
        }
        Ok(())
    }

    /// Synchronous packing publishes ownership and, under a realized or mapped Box, realizes
    /// and maps the child before returning, as gtk_widget_set_parent does.
    pub fn add(&self, object: OwnedWidget) -> Result<WidgetBoxChildId, WidgetBoxError> {
        self.pack_now(object, self.default_packing(), false)
    }

    pub fn pack_start(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u16,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        self.pack_start_raw(object, expand, fill, u32::from(padding))
    }

    pub fn pack_end(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u16,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        self.pack_end_raw(object, expand, fill, u32::from(padding))
    }

    /// Source guint padding narrows into its stored sixteen-bit slot. Admission
    /// notification uses the original input, including a nonzero input that wraps.
    pub fn pack_start_raw(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u32,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let packing = raw_packing(expand, fill, padding, WidgetBoxPack::Start);
        self.pack_now(object, packing, padding != 0)
    }

    pub fn pack_end_raw(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u32,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let packing = raw_packing(expand, fill, padding, WidgetBoxPack::End);
        self.pack_now(object, packing, padding != 0)
    }

    pub async fn add_async(&self, object: OwnedWidget) -> Result<WidgetBoxChildId, WidgetBoxError> {
        self.pack_native(object, self.default_packing(), false)
            .await
    }

    pub async fn pack_start_async(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u32,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let packing = raw_packing(expand, fill, padding, WidgetBoxPack::Start);
        self.pack_native(object, packing, padding != 0).await
    }

    pub async fn pack_end_async(
        &self,
        object: OwnedWidget,
        expand: bool,
        fill: bool,
        padding: u32,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let packing = raw_packing(expand, fill, padding, WidgetBoxPack::End);
        self.pack_native(object, packing, padding != 0).await
    }

    fn default_packing(&self) -> WidgetBoxPacking {
        WidgetBoxPacking {
            expand: self.inner.default_expand.get(),
            ..WidgetBoxPacking::default()
        }
    }

    /// Claims the child, commits its admission and publishes the parent change while the
    /// child's notifications stay frozen until finish_pack.
    fn begin_pack(
        &self,
        object: OwnedWidget,
        packing: WidgetBoxPacking,
        padding_notify: bool,
    ) -> Result<PendingPack, WidgetBoxError> {
        self.live()?;
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.widget()))?;
        let freeze = ChildNotifyFreeze::new(&widget);
        let (id, change) = {
            let mut state = self.inner.state.borrow_mut();
            state.next_child += 1;
            let id = WidgetBoxChildId {
                owner: state.owner,
                sequence: state.next_child,
            };
            widget.claim_container_parent(state.owner, &self.inner.widget)?;
            let handler = match widget.connect_changed(self.child_handler(id)) {
                Ok(handler) => handler,
                Err(error) => {
                    widget.release_container_parent(state.owner);
                    return Err(error.into());
                }
            };
            state.handlers.insert(id, handler);
            let record = WidgetBoxChildSnapshot {
                id,
                object,
                widget: widget.clone(),
                packing,
                visible: widget.is_visible(),
                child_visible: widget.is_child_visible(),
                layout: widget.layout_properties(),
            };
            let change = Self::commit_locked(&mut state, WidgetBoxChangeKind::Added(id), |after| {
                after.children.push(record);
            });
            (id, change)
        };
        let published = transition.publish();
        let notifications = [
            (packing.expand, "expand"),
            (!packing.fill, "fill"),
            (padding_notify, "padding"),
            (packing.pack != WidgetBoxPack::Start, "pack-type"),
            (true, "position"),
        ]
        .into_iter()
        .filter_map(|(notify, name)| notify.then_some(name))
        .collect();
        Ok(PendingPack {
            id,
            widget,
            change,
            published,
            freeze,
            notifications,
        })
    }

    fn finish_pack(&self, pending: PendingPack) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let PendingPack {
            id,
            widget,
            change,
            freeze,
            notifications,
            published,
        } = pending;
        self.finish_child_change(change, &widget, &notifications, Some(freeze), false)?;
        published?;
        Ok(id)
    }

    // The synchronous pack_native: the native phase is driven on this thread before the child
    // notifications thaw; its failure is returned after the admission is committed.
    fn pack_now(
        &self,
        object: OwnedWidget,
        packing: WidgetBoxPacking,
        padding_notify: bool,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let pending = self.begin_pack(object, packing, padding_notify)?;
        let native = if matches!(pending.published, Ok(true)) {
            pending.widget.finish_parent_native()
        } else {
            Ok(())
        };
        let id = self.finish_pack(pending)?;
        native?;
        Ok(id)
    }

    // Child notifications stay frozen through realization/mapping; cancellation thaws them
    // and keeps the committed admission.
    async fn pack_native(
        &self,
        object: OwnedWidget,
        packing: WidgetBoxPacking,
        padding_notify: bool,
    ) -> Result<WidgetBoxChildId, WidgetBoxError> {
        let pending = self.begin_pack(object, packing, padding_notify)?;
        if matches!(pending.published, Ok(true)) {
            pending.widget.complete_parent_native().await?;
        }
        self.finish_pack(pending)
    }

    fn child_handler(&self, id: WidgetBoxChildId) -> impl Fn(&WidgetChange) + 'static {
        let weak = self.downgrade();
        move |change| {
            let Some(widget_box) = weak.upgrade() else {
                return;
            };
            match change {
                WidgetChange::Destroyed => {
                    let _ = widget_box.remove(id);
                }
                WidgetChange::Visible(_)
                | WidgetChange::ChildVisible(_)
                | WidgetChange::Layout(_) => {
                    let _ = widget_box.child_properties_changed(id);
                }
                _ => {}
            }
        }
    }

    /// Detach an exact admission without destroying it.
    pub fn remove(&self, id: WidgetBoxChildId) -> Result<(), WidgetBoxError> {
        let widget = self.child_widget(id)?;
        let transition = if widget.is_destroyed() {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        self.detach(id, transition)
    }

    /// Prepares native unparenting with the child's property and child notifications frozen,
    /// then detaches; cancelled native preparation keeps the admission.
    pub async fn remove_async(&self, id: WidgetBoxChildId) -> Result<(), WidgetBoxError> {
        let widget = self.child_widget(id)?;
        let _child_notify = ChildNotifyFreeze::new(&widget);
        let _notify = widget.freeze_notify();
        let mut transition = widget.prepare_parent_transition(None)?;
        transition.prepare_native_unparent().await?;
        self.detach(id, Some(transition))
    }

    fn detach(
        &self,
        id: WidgetBoxChildId,
        transition: Option<crate::widget::WidgetParentTransition>,
    ) -> Result<(), WidgetBoxError> {
        let (change, widget, handler) = {
            let mut state = self.inner.state.borrow_mut();
            let index = Self::child_index(&state, id)?;
            let widget = state.snapshot.children[index].widget.clone();
            widget.release_container_parent(state.owner);
            let handler = state.handlers.remove(&id);
            let change =
                Self::commit_locked(&mut state, WidgetBoxChangeKind::Removed(id), |after| {
                    after.children.remove(index);
                    if after.center == Some(id) {
                        after.center = None;
                    }
                });
            (change, widget, handler)
        };
        let resize = widget.is_visible();
        if let Some(handler) = handler {
            widget.disconnect_changed(handler);
        }
        let published = transition.map(|transition| transition.publish());
        self.deliver(change, resize)?;
        if let Some(published) = published {
            published?;
        }
        Ok(())
    }

    fn child_properties_changed(&self, id: WidgetBoxChildId) -> Result<(), WidgetBoxError> {
        Self::child_index(&self.inner.state.borrow(), id)?;
        self.commit(WidgetBoxChangeKind::ChildProperties(id), |snapshot| {
            snapshot.allocation = None;
            false
        })
    }

    pub fn query_child_packing(
        &self,
        id: WidgetBoxChildId,
    ) -> Result<WidgetBoxPacking, WidgetBoxError> {
        let state = self.inner.state.borrow();
        Ok(state.snapshot.children[Self::child_index(&state, id)?].packing)
    }

    /// Changed packing fields freeze together and thaw in source order (pack-type, padding,
    /// fill, expand). Visible equal setters still queue a child resize.
    pub fn set_child_packing(
        &self,
        id: WidgetBoxChildId,
        packing: WidgetBoxPacking,
    ) -> Result<(), WidgetBoxError> {
        self.set_child_packing_raw(
            id,
            packing.expand,
            packing.fill,
            u32::from(packing.padding),
            packing.pack,
        )
    }

    pub fn set_child_packing_raw(
        &self,
        id: WidgetBoxChildId,
        expand: bool,
        fill: bool,
        padding: u32,
        pack: WidgetBoxPack,
    ) -> Result<(), WidgetBoxError> {
        let packing = raw_packing(expand, fill, padding, pack);
        let (widget, change, notifications) = {
            let mut state = self.inner.state.borrow_mut();
            let index = Self::child_index(&state, id)?;
            let child = &state.snapshot.children[index];
            let old = child.packing;
            let widget = child.widget.clone();
            let notifications: Vec<_> = [
                (old.expand != packing.expand, "expand"),
                (old.fill != packing.fill, "fill"),
                (u32::from(old.padding) != padding, "padding"),
                (old.pack != packing.pack, "pack-type"),
            ]
            .into_iter()
            .filter_map(|(changed, name)| changed.then_some(name))
            .collect();
            let change =
                Self::commit_locked(&mut state, WidgetBoxChangeKind::Packing(id), |after| {
                    after.children[index].packing = packing;
                });
            (widget, change, notifications)
        };
        let freeze = ChildNotifyFreeze::new(&widget);
        self.finish_child_change(change, &widget, &notifications, Some(freeze), true)
    }

    /// Indices resolve after removal; negative and out-of-range positions append. Only a literal
    /// current index is a no-op; an already-last append still emits position and queues a resize.
    pub fn reorder_child(&self, id: WidgetBoxChildId, position: i32) -> Result<(), WidgetBoxError> {
        let (widget, change) = {
            let mut state = self.inner.state.borrow_mut();
            let old = Self::child_index(&state, id)?;
            if position == old as i32 {
                return Ok(());
            }
            let widget = state.snapshot.children[old].widget.clone();
            let change =
                Self::commit_locked(&mut state, WidgetBoxChangeKind::Reordered(id), |after| {
                    let last = after.children.len() - 1;
                    let target = usize::try_from(position)
                        .ok()
                        .filter(|position| *position <= last)
                        .unwrap_or(last);
                    let child = after.children.remove(old);
                    after.children.insert(target, child);
                });
            (widget, change)
        };
        self.finish_child_change(change, &widget, &["position"], None, true)
    }

    /// Commit orientation, then synchronize the Orientable CSS classes.
    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), WidgetBoxError> {
        self.commit(WidgetBoxChangeKind::Policy, |snapshot| {
            replace_changed(&mut snapshot.orientation, orientation)
        })?;
        if self.orientation() == orientation && !self.retain_orientation_style() {
            return Err(WidgetBoxError::Style);
        }
        Ok(())
    }

    /// Store exact signed spacing; negative overlapping layout remains an explicit error.
    pub fn set_spacing(&self, spacing: i16) -> Result<(), WidgetBoxError> {
        self.set_spacing_raw(i32::from(spacing))
    }

    /// Compare the source gint input before signed-sixteen-bit storage narrowing.
    /// Wrapped equal storage still emits the source notification and resize request.
    pub fn set_spacing_raw(&self, spacing: i32) -> Result<(), WidgetBoxError> {
        if i32::from(self.spacing()) == spacing {
            return Ok(());
        }
        let kind = WidgetBoxChangeKind::PropertyNotified(WidgetBoxProperty::Spacing);
        self.commit(kind, |snapshot| {
            snapshot.spacing = spacing as i16;
            snapshot.allocation = None;
            true
        })
    }

    pub fn set_homogeneous(&self, homogeneous: bool) -> Result<(), WidgetBoxError> {
        self.commit(WidgetBoxChangeKind::Policy, |snapshot| {
            replace_changed(&mut snapshot.homogeneous, homogeneous)
        })
    }

    pub fn set_baseline_position(
        &self,
        position: WidgetBoxBaselinePosition,
    ) -> Result<(), WidgetBoxError> {
        self.commit(WidgetBoxChangeKind::Policy, |snapshot| {
            replace_changed(&mut snapshot.baseline_position, position)
        })
    }

    /// Explicit caller horizontal RTL policy, without inherited native direction.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), WidgetBoxError> {
        self.commit(WidgetBoxChangeKind::Policy, |snapshot| {
            replace_changed(&mut snapshot.direction, direction)
        })
    }

    /// Force invalidation for external text/font/style/provider changes which do not emit
    /// WidgetChange. This always commits a change and queues a resize.
    pub fn invalidate_layout(&self) -> Result<(), WidgetBoxError> {
        self.commit(WidgetBoxChangeKind::Invalidated, |snapshot| {
            snapshot.allocation = None;
            true
        })
    }

    pub fn capture_layout(&self) -> Result<WidgetBoxLayoutCapture, WidgetBoxError> {
        self.live()?;
        Ok(WidgetBoxLayoutCapture {
            owner: self.downgrade(),
            snapshot: self.snapshot(),
        })
    }

    /// Observe committed changes. Capture WeakWidgetBox to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&WidgetBoxChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Base destruction releases and destroys every admitted child.
    fn destroy_children(&self) {
        let (change, handlers) = {
            let mut state = self.inner.state.borrow_mut();
            for child in &state.snapshot.children {
                child.widget.release_container_parent(state.owner);
            }
            let handlers = std::mem::take(&mut state.handlers);
            let change = Self::commit_locked(&mut state, WidgetBoxChangeKind::Destroyed, |after| {
                after.children.clear();
                after.center = None;
                after.allocation = None;
            });
            (change, handlers)
        };
        if let Some(change) = &change {
            for child in &change.before.children {
                if let Some(handler) = handlers.get(&child.id) {
                    child.widget.disconnect_changed(*handler);
                }
                child.widget.destroy();
            }
        }
        let _ = self.deliver(change, false);
    }
}

fn raw_packing(expand: bool, fill: bool, padding: u32, pack: WidgetBoxPack) -> WidgetBoxPacking {
    WidgetBoxPacking {
        expand,
        fill,
        padding: padding as u16,
        pack,
    }
}

/// Owned snapshot for external measurement; it is obsolete once the box commits another
/// revision. External text/font changes that do not emit WidgetChange need invalidate_layout.
pub struct WidgetBoxLayoutCapture {
    owner: WeakWidgetBox,
    snapshot: WidgetBoxSnapshot,
}

impl WidgetBoxLayoutCapture {
    pub fn snapshot(&self) -> &WidgetBoxSnapshot {
        &self.snapshot
    }

    fn owner(&self) -> Result<WidgetBox, WidgetBoxError> {
        self.owner
            .upgrade()
            .filter(|owner| {
                !owner.widget().is_destroyed() && owner.current_revision() == self.snapshot.revision
            })
            .ok_or(WidgetBoxError::ObsoleteSnapshot)
    }

    pub fn check_current(&self) -> Result<(), WidgetBoxError> {
        self.owner().map(|_| ())
    }

    pub(crate) fn set_native_direction(&mut self, direction: WidgetLayoutDirection) {
        self.snapshot.direction = direction;
    }

    pub(crate) fn main_plan(
        &self,
        requests: &[WidgetBoxChildRequest],
        extent: u32,
        outer_padding: u32,
    ) -> Result<WidgetBoxMainPlan, WidgetBoxError> {
        let indexed = requests_by_id(&self.snapshot, requests)?;
        plan_main_axis(&self.snapshot, &indexed, extent, outer_padding)
    }

    pub(crate) fn allocation_plan(
        &self,
        requests: &[WidgetBoxChildRequest],
        extent: u32,
        outer_padding: u32,
    ) -> Result<WidgetBoxMainPlan, WidgetBoxError> {
        let indexed = requests_by_id(&self.snapshot, requests)?;
        plan_allocation_axis(&self.snapshot, &indexed, extent, outer_padding)
    }

    /// Measures with any center treated as an ordinary child, as GTK constrained queries do.
    pub(crate) fn measure_ordinary(
        &self,
        requests: &[WidgetBoxChildRequest],
        outer_padding: u32,
    ) -> Result<WidgetBoxMeasurement, WidgetBoxError> {
        let mut snapshot = self.snapshot.clone();
        snapshot.center = None;
        measure_box(&snapshot, requests, outer_padding)
    }

    pub(crate) fn preview_allocation(
        &self,
        requests: &[WidgetBoxChildRequest],
        rectangle: PixelRect,
        outer_padding: u32,
        baseline: Option<i32>,
    ) -> Result<WidgetBoxAllocation, WidgetBoxError> {
        allocate_box(&self.snapshot, requests, rectangle, outer_padding, baseline)
    }

    pub fn measure(
        &self,
        requests: &[WidgetBoxChildRequest],
        outer_padding: u32,
    ) -> Result<WidgetBoxMeasurement, WidgetBoxError> {
        self.check_current()?;
        measure_box(&self.snapshot, requests, outer_padding)
    }

    /// Compute and commit local geometry. Parent baseline is relative to allocation top;
    /// undersized or outside-domain input errors (GTK overlap unsupported).
    pub fn allocate(
        &self,
        requests: &[WidgetBoxChildRequest],
        rectangle: PixelRect,
        outer_padding: u32,
        parent_baseline: Option<i32>,
    ) -> Result<WidgetBoxAllocation, WidgetBoxError> {
        let owner = self.owner()?;
        let allocation = allocate_box(
            &self.snapshot,
            requests,
            rectangle,
            outer_padding,
            parent_baseline,
        )?;
        let committed = allocation.clone();
        owner.commit(WidgetBoxChangeKind::Allocated, |snapshot| {
            snapshot.allocation = Some(committed);
            false
        })?;
        Ok(allocation)
    }
}

pub(crate) struct WidgetBoxMainSlot {
    pub(crate) id: WidgetBoxChildId,
    // Contextual queries may be narrower than minimum; GTK keeps the signed slot
    // while a fill provider still receives at least one logical pixel.
    pub(crate) slot_extent: i64,
    pub(crate) content_extent: u32,
}

pub(crate) struct WidgetBoxMainPlan {
    pub(crate) slots: Vec<WidgetBoxMainSlot>,
    pub(crate) unused_main: u32,
}

fn main_request(orientation: BoxOrientation, request: &WidgetBoxChildRequest) -> RequestedSize {
    match orientation {
        BoxOrientation::Horizontal => request.horizontal,
        BoxOrientation::Vertical => request.vertical,
    }
}

fn unsigned_spacing(snapshot: &WidgetBoxSnapshot) -> Result<u32, WidgetBoxError> {
    u32::try_from(snapshot.spacing).map_err(|_| WidgetBoxError::NegativeSpacingUnsupported)
}

fn plan_main_axis(
    snapshot: &WidgetBoxSnapshot,
    requests: &BTreeMap<WidgetBoxChildId, WidgetBoxChildRequest>,
    extent: u32,
    outer_padding: u32,
) -> Result<WidgetBoxMainPlan, WidgetBoxError> {
    if extent > MAX_PIXEL_COUNT || outer_padding > MAX_PIXEL_COUNT {
        return Err(WidgetBoxError::ArithmeticOverflow);
    }
    checked_size(u64::from(outer_padding) * u64::from(BOX_PADDING_EDGES))?;
    let spacing = unsigned_spacing(snapshot)?;
    let visible: Vec<_> = snapshot
        .children
        .iter()
        .filter(|child| child.visible)
        .map(|child| {
            Ok((
                child,
                requests
                    .get(&child.id)
                    .ok_or(WidgetBoxError::MissingRequest)?,
            ))
        })
        .collect::<Result<_, WidgetBoxError>>()?;
    let count = visible.len();
    let mut sizes = Vec::with_capacity(count);
    let mut minimum = 0_u64;
    let mut expands = 0_usize;
    for (child, request) in &visible {
        let size = main_request(snapshot.orientation, request);
        minimum = minimum
            .checked_add(
                u64::from(size.minimum())
                    + u64::from(child.packing.padding) * u64::from(BOX_PADDING_EDGES),
            )
            .ok_or(WidgetBoxError::ArithmeticOverflow)?;
        sizes.push(size);
        expands += usize::from(child.packing.expand || request.computed_expand);
    }
    checked_size(minimum)?;
    let available = i64::from(extent)
        - i64::from(outer_padding) * i64::from(BOX_PADDING_EDGES)
        - i64::from(spacing) * count.saturating_sub(1) as i64;
    // Source gint intermediates are checked even when the later homogeneous
    // branch discards the subtraction or MAX(0, size) would hide overflow.
    signed_gint(available)?;
    signed_gint(available - minimum as i64)?;
    let remainder_space = if snapshot.homogeneous || count == 0 {
        0
    } else {
        distribute_natural_allocation(
            checked_size((available - minimum as i64).max(0) as u64)?,
            &mut sizes,
        )?
    };
    let (share, mut remainder) = if snapshot.homogeneous && count > 0 {
        (available / count as i64, available % count as i64)
    } else if expands > 0 {
        (
            i64::from(remainder_space) / expands as i64,
            i64::from(remainder_space) % expands as i64,
        )
    } else {
        (0, 0)
    };
    // Start children take the remainder pixels before End children; slots keep list order.
    let mut slots: Vec<Option<WidgetBoxMainSlot>> = (0..count).map(|_| None).collect();
    for pack in [WidgetBoxPack::Start, WidgetBoxPack::End] {
        for (index, (child, request)) in visible.iter().enumerate() {
            if child.packing.pack != pack {
                continue;
            }
            let expanding = child.packing.expand || request.computed_expand;
            let padding = i64::from(child.packing.padding) * i64::from(BOX_PADDING_EDGES);
            let mut slot = if snapshot.homogeneous {
                share
            } else {
                i64::from(sizes[index].minimum()) + padding + if expanding { share } else { 0 }
            };
            if (snapshot.homogeneous || expanding) && remainder > 0 {
                slot += 1;
                remainder -= 1;
            }
            signed_gint(slot)?;
            signed_gint(slot - padding)?;
            let content = if child.packing.fill {
                (slot - padding).max(i64::from(MIN_WIDGET_BOX_CONTENT_EXTENT))
            } else {
                i64::from(sizes[index].minimum())
            };
            slots[index] = Some(WidgetBoxMainSlot {
                id: child.id,
                slot_extent: slot,
                content_extent: checked_size(content as u64)?,
            });
        }
    }
    let unused_main = if count == 0 {
        checked_size(available.max(0) as u64)?
    } else if snapshot.homogeneous || expands > 0 {
        0
    } else {
        remainder_space
    };
    Ok(WidgetBoxMainPlan {
        slots: slots.into_iter().flatten().collect(),
        unused_main,
    })
}

fn visible_center(snapshot: &WidgetBoxSnapshot) -> Option<&WidgetBoxChildSnapshot> {
    snapshot
        .children
        .iter()
        .find(|child| Some(child.id) == snapshot.center && child.visible)
}

fn signed_gint(value: i64) -> Result<i64, WidgetBoxError> {
    i32::try_from(value).map_err(|_| WidgetBoxError::ArithmeticOverflow)?;
    Ok(value)
}

fn plan_allocation_axis(
    snapshot: &WidgetBoxSnapshot,
    requests: &BTreeMap<WidgetBoxChildId, WidgetBoxChildRequest>,
    extent: u32,
    outer_padding: u32,
) -> Result<WidgetBoxMainPlan, WidgetBoxError> {
    let Some(center) = visible_center(snapshot) else {
        return plan_main_axis(snapshot, requests, extent, outer_padding);
    };
    if extent > MAX_PIXEL_COUNT || outer_padding > MAX_PIXEL_COUNT {
        return Err(WidgetBoxError::ArithmeticOverflow);
    }
    let spacing = i64::from(unsigned_spacing(snapshot)?);
    let main =
        signed_gint(i64::from(extent) - i64::from(outer_padding) * i64::from(BOX_PADDING_EDGES))?;
    let request_of = |id| requests.get(id).ok_or(WidgetBoxError::MissingRequest);
    let center_size = main_request(snapshot.orientation, request_of(&center.id)?);
    let mut sizes = [Vec::new(), Vec::new()];
    let mut sides = [Vec::new(), Vec::new()];
    let mut minimum = [0_i64; 2];
    let mut natural = [0_i64; 2];
    let mut expands = [0_usize; 2];
    for (side, pack) in [WidgetBoxPack::Start, WidgetBoxPack::End]
        .into_iter()
        .enumerate()
    {
        for child in snapshot
            .children
            .iter()
            .filter(|child| child.visible && child.id != center.id && child.packing.pack == pack)
        {
            let request = request_of(&child.id)?;
            sizes[side].push(main_request(snapshot.orientation, request));
            sides[side].push((child, request));
        }
        minimum[side] = signed_gint(sides[side].len() as i64 * spacing)?;
        natural[side] = minimum[side];
        for (index, (child, request)) in sides[side].iter().enumerate() {
            let size = sizes[side][index];
            let padding = i64::from(child.packing.padding) * i64::from(BOX_PADDING_EDGES);
            minimum[side] = signed_gint(minimum[side] + i64::from(size.minimum()) + padding)?;
            natural[side] = signed_gint(natural[side] + i64::from(size.natural()) + padding)?;
            expands[side] += usize::from(child.packing.expand || request.computed_expand);
        }
    }
    let centered = if center.packing.expand {
        signed_gint(main - signed_gint(2 * natural[0].max(natural[1]))?)?
            .max(i64::from(center_size.minimum()))
    } else {
        i64::from(center_size.natural())
            .min(signed_gint(main - minimum[0] - minimum[1])?)
            .max(i64::from(center_size.minimum()))
    };
    let centered = signed_gint(centered)?;
    let mut share = [0_i64; 2];
    let mut remainder = [0_i64; 2];
    if snapshot.homogeneous {
        for side in 0..2 {
            let count = sides[side].len() as i64;
            share[side] = if count == 0 {
                0
            } else {
                signed_gint((main - centered) / 2 - count * spacing)? / count
            };
        }
        share[0] = share[0].min(share[1]);
        share[1] = share[0];
    } else {
        for side in 0..2 {
            let available = signed_gint((main - centered) / 2 - minimum[side])?
                .min(signed_gint(main - centered - minimum[0] - minimum[1])?);
            let left = distribute_natural_allocation(
                checked_size(available.max(0) as u64)?,
                &mut sizes[side],
            )?;
            if expands[side] > 0 {
                share[side] = i64::from(left) / expands[side] as i64;
                remainder[side] = i64::from(left) % expands[side] as i64;
            }
        }
    }
    let mut slots = Vec::with_capacity(sides[0].len() + sides[1].len() + 1);
    let mut used = centered;
    for side in 0..2 {
        for (index, (child, request)) in sides[side].iter().enumerate() {
            let expanding = child.packing.expand || request.computed_expand;
            let padding = i64::from(child.packing.padding) * i64::from(BOX_PADDING_EDGES);
            let mut slot = if snapshot.homogeneous {
                share[side]
            } else {
                i64::from(sizes[side][index].minimum())
                    + padding
                    + if expanding { share[side] } else { 0 }
            };
            if !snapshot.homogeneous && expanding && remainder[side] > 0 {
                slot += 1;
                remainder[side] -= 1;
            }
            slot = signed_gint(slot)?;
            let content = if child.packing.fill {
                signed_gint(slot - padding)?.max(i64::from(MIN_WIDGET_BOX_CONTENT_EXTENT))
            } else {
                i64::from(sizes[side][index].minimum())
            };
            slots.push(WidgetBoxMainSlot {
                id: child.id,
                slot_extent: slot,
                content_extent: checked_size(content as u64)?,
            });
            used = signed_gint(used + slot + spacing)?;
        }
    }
    slots.push(WidgetBoxMainSlot {
        id: center.id,
        slot_extent: centered,
        content_extent: checked_size(centered as u64)?,
    });
    Ok(WidgetBoxMainPlan {
        slots,
        unused_main: checked_size((main - used).max(0) as u64)?,
    })
}

/// Indexes one request per admission; every visible child needs one with consistent baselines.
fn requests_by_id(
    snapshot: &WidgetBoxSnapshot,
    requests: &[WidgetBoxChildRequest],
) -> Result<BTreeMap<WidgetBoxChildId, WidgetBoxChildRequest>, WidgetBoxError> {
    let mut indexed = BTreeMap::new();
    for request in requests {
        let child = snapshot
            .children
            .iter()
            .find(|child| child.id == request.id)
            .ok_or(WidgetBoxError::MissingChild)?;
        let invalid_baseline = request.baselines.is_some_and(|baselines| {
            baselines.minimum < 0
                || baselines.natural < 0
                || baselines.minimum as u32 > request.vertical.minimum()
                || baselines.natural as u32 > request.vertical.natural()
        });
        if child.visible && invalid_baseline {
            return Err(WidgetBoxError::InvalidBaseline);
        }
        if indexed.insert(request.id, *request).is_some() {
            return Err(WidgetBoxError::DuplicateRequest);
        }
    }
    if snapshot
        .children
        .iter()
        .any(|child| child.visible && !indexed.contains_key(&child.id))
    {
        return Err(WidgetBoxError::MissingRequest);
    }
    Ok(indexed)
}

fn layout_children(
    snapshot: &WidgetBoxSnapshot,
    requests: &BTreeMap<WidgetBoxChildId, WidgetBoxChildRequest>,
) -> Result<Vec<BoxChild>, WidgetBoxError> {
    let zero = RequestedSize::new(0, 0)?;
    snapshot
        .children
        .iter()
        .map(|child| {
            let (horizontal, vertical) = requests.get(&child.id).map_or((zero, zero), |request| {
                (request.horizontal, request.vertical)
            });
            Ok(BoxChild::new(
                horizontal,
                vertical,
                u32::from(child.packing.padding),
                child.visible,
                false,
                true,
            )?)
        })
        .collect()
}

fn checked_size(value: u64) -> Result<u32, WidgetBoxError> {
    if value > u64::from(MAX_PIXEL_COUNT) {
        Err(WidgetBoxError::ArithmeticOverflow)
    } else {
        Ok(value as u32)
    }
}

fn baseline_at(
    position: WidgetBoxBaselinePosition,
    above: i64,
    below: i64,
    height: i64,
) -> Result<i32, WidgetBoxError> {
    let baseline = match position {
        WidgetBoxBaselinePosition::Top => above,
        WidgetBoxBaselinePosition::Center => {
            above + (height - above - below) / i64::from(BOX_PADDING_EDGES)
        }
        WidgetBoxBaselinePosition::Bottom => height - below,
    };
    i32::try_from(baseline).map_err(|_| WidgetBoxError::ArithmeticOverflow)
}

/// Largest minimum/natural extents above and below the baseline of horizontal-box children,
/// or None when no child reports baselines. Allocation skips the center and non-baseline rows.
fn baseline_extents(
    snapshot: &WidgetBoxSnapshot,
    requests: &BTreeMap<WidgetBoxChildId, WidgetBoxChildRequest>,
    allocation: bool,
) -> Option<[i64; 4]> {
    if snapshot.orientation != BoxOrientation::Horizontal {
        return None;
    }
    let mut extents: Option<[i64; 4]> = None;
    for child in snapshot.children.iter().filter(|child| {
        child.visible
            && (!allocation
                || (Some(child.id) != snapshot.center
                    && child.layout.vertical_alignment_with_baseline()
                        == WidgetAlignment::Baseline))
    }) {
        let Some(request) = requests.get(&child.id) else {
            continue;
        };
        let Some(baselines) = request.baselines else {
            continue;
        };
        let [min_above, min_below, nat_above, nat_below] = extents.get_or_insert([0; 4]);
        *min_above = (*min_above).max(i64::from(baselines.minimum));
        *nat_above = (*nat_above).max(i64::from(baselines.natural));
        *min_below =
            (*min_below).max(i64::from(request.vertical.minimum()) - i64::from(baselines.minimum));
        *nat_below =
            (*nat_below).max(i64::from(request.vertical.natural()) - i64::from(baselines.natural));
    }
    extents
}

fn measure_box(
    snapshot: &WidgetBoxSnapshot,
    requests: &[WidgetBoxChildRequest],
    outer_padding: u32,
) -> Result<WidgetBoxMeasurement, WidgetBoxError> {
    let indexed = requests_by_id(snapshot, requests)?;
    let edges = u64::from(outer_padding) * u64::from(BOX_PADDING_EDGES);
    let center = visible_center(snapshot).filter(|_| snapshot.homogeneous);
    let mut size = if center.is_some() {
        // Do not first multiply the center with ordinary homogeneous slots:
        // that discarded intermediate can overflow a valid center request.
        let mut cross = [0_u32; 2];
        for child in snapshot.children.iter().filter(|child| child.visible) {
            let request = indexed
                .get(&child.id)
                .ok_or(WidgetBoxError::MissingRequest)?;
            let size = match snapshot.orientation {
                BoxOrientation::Horizontal => request.vertical,
                BoxOrientation::Vertical => request.horizontal,
            };
            cross[0] = cross[0].max(size.minimum());
            cross[1] = cross[1].max(size.natural());
        }
        let cross = RequestedSize::new(
            checked_size(u64::from(cross[0]) + edges)?,
            checked_size(u64::from(cross[1]) + edges)?,
        )?;
        let zero = RequestedSize::new(0, 0)?;
        match snapshot.orientation {
            BoxOrientation::Horizontal => crate::box_layout::BoxMeasurement {
                horizontal: zero,
                vertical: cross,
            },
            BoxOrientation::Vertical => crate::box_layout::BoxMeasurement {
                horizontal: cross,
                vertical: zero,
            },
        }
    } else {
        BoxLayout::new(
            snapshot.orientation,
            unsigned_spacing(snapshot)?,
            outer_padding,
            snapshot.homogeneous,
        )?
        .measure(&layout_children(snapshot, &indexed)?)?
    };
    if let Some(center) = center {
        let request = indexed
            .get(&center.id)
            .ok_or(WidgetBoxError::MissingRequest)?;
        let center_size = main_request(snapshot.orientation, request);
        let center_edges = u64::from(center.packing.padding) * u64::from(BOX_PADDING_EDGES);
        let center_minimum = u64::from(center_size.minimum()) + center_edges;
        let center_natural = u64::from(center_size.natural()) + center_edges;
        let mut largest = [0_u64; 2];
        let mut count = 0_u64;
        for child in snapshot
            .children
            .iter()
            .filter(|child| child.visible && child.id != center.id)
        {
            let request = indexed
                .get(&child.id)
                .ok_or(WidgetBoxError::MissingRequest)?;
            let size = main_request(snapshot.orientation, request);
            let padding = u64::from(child.packing.padding) * u64::from(BOX_PADDING_EDGES);
            largest[0] = largest[0].max(u64::from(size.minimum()) + padding);
            largest[1] = largest[1].max(u64::from(size.natural()) + padding);
            count += 1;
        }
        let inset = edges + count * u64::from(unsigned_spacing(snapshot)?);
        let aggregate = if center_minimum > 0 {
            RequestedSize::new(
                checked_size(largest[0] * count + center_minimum + inset)?,
                checked_size(largest[1] * count + center_natural + inset)?,
            )?
        } else {
            RequestedSize::new(
                checked_size(largest[0] * (count + 1) + inset)?,
                checked_size(largest[1] * (count + 1) + inset)?,
            )?
        };
        match snapshot.orientation {
            BoxOrientation::Horizontal => size.horizontal = aggregate,
            BoxOrientation::Vertical => size.vertical = aggregate,
        }
    }
    let mut minimum = size.vertical.minimum();
    let mut natural = size.vertical.natural();
    let mut baselines = None;
    if let Some([above, below, nat_above, nat_below]) = baseline_extents(snapshot, &indexed, false)
    {
        minimum = minimum.max(checked_size((above + below) as u64 + edges)?);
        natural = natural.max(checked_size((nat_above + nat_below) as u64 + edges)?);
        let position = snapshot.baseline_position;
        let offset = |baseline: i32| {
            baseline
                .checked_add(outer_padding as i32)
                .ok_or(WidgetBoxError::ArithmeticOverflow)
        };
        baselines = Some(WidgetBaselines {
            minimum: offset(baseline_at(
                position,
                above,
                below,
                i64::from(minimum) - edges as i64,
            )?)?,
            natural: offset(baseline_at(
                position,
                nat_above,
                nat_below,
                i64::from(natural) - edges as i64,
            )?)?,
        });
    }
    Ok(WidgetBoxMeasurement {
        horizontal: size.horizontal,
        vertical_minimum: minimum,
        vertical_natural: natural,
        baselines,
    })
}

fn axis_rectangle(
    parent: PixelRect,
    orientation: BoxOrientation,
    main: u32,
    main_size: u32,
    cross: u32,
    cross_size: u32,
) -> Result<PixelRect, WidgetBoxError> {
    let (x, y, width, height) = match orientation {
        BoxOrientation::Horizontal => (main, cross, main_size, cross_size),
        BoxOrientation::Vertical => (cross, main, cross_size, main_size),
    };
    Ok(PixelRect::new(
        parent
            .x()
            .checked_add(i64::from(x))
            .ok_or(WidgetBoxError::ArithmeticOverflow)?,
        parent
            .y()
            .checked_add(i64::from(y))
            .ok_or(WidgetBoxError::ArithmeticOverflow)?,
        width,
        height,
    )?)
}

fn mirror_rectangle(rectangle: PixelRect, parent: PixelRect) -> Result<PixelRect, WidgetBoxError> {
    let offset = rectangle
        .x()
        .checked_sub(parent.x())
        .ok_or(WidgetBoxError::ArithmeticOverflow)?;
    let x = parent
        .right()
        .checked_sub(offset)
        .and_then(|x| x.checked_sub(i64::from(rectangle.width())))
        .ok_or(WidgetBoxError::ArithmeticOverflow)?;
    Ok(PixelRect::new(
        x,
        rectangle.y(),
        rectangle.width(),
        rectangle.height(),
    )?)
}

fn contained_in(child: PixelRect, parent: PixelRect) -> bool {
    // Endpoint containment admits empty requests; intersection deliberately
    // returns None for an empty rectangle and is not a containment predicate.
    child.x() >= parent.x()
        && child.y() >= parent.y()
        && child.right() <= parent.right()
        && child.bottom() <= parent.bottom()
}

fn allocate_box(
    snapshot: &WidgetBoxSnapshot,
    requests: &[WidgetBoxChildRequest],
    rectangle: PixelRect,
    outer_padding: u32,
    parent_baseline: Option<i32>,
) -> Result<WidgetBoxAllocation, WidgetBoxError> {
    if parent_baseline.is_some_and(|baseline| baseline < 0) {
        return Err(WidgetBoxError::InvalidBaseline);
    }
    let indexed = requests_by_id(snapshot, requests)?;
    let measurement = measure_box(snapshot, requests, outer_padding)?;
    if rectangle.width() < measurement.horizontal.minimum()
        || rectangle.height() < measurement.vertical_minimum
    {
        return Err(BoxLayoutError::BelowMinimum.into());
    }
    let padding = outer_padding
        .checked_mul(BOX_PADDING_EDGES)
        .ok_or(WidgetBoxError::ArithmeticOverflow)?;
    let (main, cross) = match snapshot.orientation {
        BoxOrientation::Horizontal => (rectangle.width(), rectangle.height()),
        BoxOrientation::Vertical => (rectangle.height(), rectangle.width()),
    };
    let interior_main = main
        .checked_sub(padding)
        .ok_or(WidgetBoxError::ArithmeticOverflow)?;
    let interior_cross = cross
        .checked_sub(padding)
        .ok_or(WidgetBoxError::ArithmeticOverflow)?;
    let cross_size = interior_cross.max(MIN_WIDGET_BOX_CONTENT_EXTENT);
    let spacing = unsigned_spacing(snapshot)?;
    let plan = plan_allocation_axis(snapshot, &indexed, main, outer_padding)?;
    let inset_baseline = parent_baseline
        .map(|baseline| {
            baseline
                .checked_sub(outer_padding as i32)
                .ok_or(WidgetBoxError::ArithmeticOverflow)
        })
        .transpose()?;
    let baseline = match baseline_extents(snapshot, &indexed, true) {
        Some([above, below, _, _]) if inset_baseline.is_none() => Some(baseline_at(
            snapshot.baseline_position,
            above,
            below,
            i64::from(cross_size),
        )?),
        _ => inset_baseline,
    };
    let rtl = snapshot.orientation == BoxOrientation::Horizontal
        && snapshot.direction == WidgetLayoutDirection::RightToLeft;
    let slot_of = |id| {
        plan.slots
            .iter()
            .find(|slot| slot.id == id)
            .ok_or(WidgetBoxError::MissingRequest)
    };
    let center = visible_center(snapshot);
    let mut side_positions = [outer_padding, main - outer_padding];
    let mut positioned = BTreeMap::new();
    for pack in [WidgetBoxPack::Start, WidgetBoxPack::End] {
        let mut cursor = if pack == WidgetBoxPack::Start {
            outer_padding
        } else {
            main - outer_padding
        };
        let mut group = snapshot
            .children
            .iter()
            .filter(|child| {
                child.visible
                    && child.packing.pack == pack
                    && center.is_none_or(|center| child.id != center.id)
            })
            .peekable();
        while let Some(child) = group.next() {
            let planned = slot_of(child.id)?;
            let slot_size = u32::try_from(planned.slot_extent)
                .map_err(|_| WidgetBoxError::ArithmeticOverflow)?;
            let content_size = planned.content_extent;
            // GTK gives a fill child MAX (1, size) even in an empty slot; only that one-pixel
            // floor may overhang its slot and the box.
            let floor_only = content_size == MIN_WIDGET_BOX_CONTENT_EXTENT && slot_size == 0;
            if content_size > slot_size && !floor_only {
                return Err(BoxLayoutError::BelowMinimum.into());
            }
            let content_offset = if child.packing.fill {
                u32::from(child.packing.padding)
            } else {
                let spare = slot_size - content_size;
                // GTK packs center-box sides from the far edge in RTL, centering a nonfill
                // child in its mirrored slot, so the odd pixel stays on the other side.
                if rtl && center.is_some() {
                    spare - spare / BOX_PADDING_EDGES
                } else {
                    spare / BOX_PADDING_EDGES
                }
            };
            let start = if pack == WidgetBoxPack::Start {
                cursor
            } else {
                cursor
                    .checked_sub(slot_size)
                    .ok_or(WidgetBoxError::ArithmeticOverflow)?
            };
            let content_start = start
                .checked_add(content_offset)
                .ok_or(WidgetBoxError::ArithmeticOverflow)?;
            let place = |offset, extent| {
                let rectangle_on_axis = axis_rectangle(
                    rectangle,
                    snapshot.orientation,
                    offset,
                    extent,
                    outer_padding,
                    cross_size,
                )?;
                if rtl {
                    mirror_rectangle(rectangle_on_axis, rectangle)
                } else {
                    Ok(rectangle_on_axis)
                }
            };
            let slot = place(start, slot_size)?;
            let content = place(content_start, content_size)?;
            if !contained_in(slot, rectangle) || (!floor_only && !contained_in(content, rectangle))
            {
                return Err(BoxLayoutError::BelowMinimum.into());
            }
            positioned.insert(
                child.id,
                WidgetBoxChildAllocation {
                    id: child.id,
                    slot,
                    content,
                    baseline,
                },
            );
            // A visible center uses GTK's final side gap for its clamp bounds;
            // ordinary allocation needs no unused trailing cursor advance.
            if center.is_some() || group.peek().is_some() {
                cursor = if pack == WidgetBoxPack::Start {
                    start
                        .checked_add(slot_size)
                        .and_then(|end| end.checked_add(spacing))
                        .ok_or(WidgetBoxError::ArithmeticOverflow)?
                } else {
                    start
                        .checked_sub(spacing)
                        .ok_or(WidgetBoxError::ArithmeticOverflow)?
                };
            }
        }
        side_positions[usize::from(pack == WidgetBoxPack::End)] = cursor;
    }
    if let Some(center) = center {
        let center_size = slot_of(center.id)?.content_extent;
        let mut position = outer_padding
            .checked_add(
                interior_main
                    .checked_sub(center_size)
                    .ok_or(BoxLayoutError::BelowMinimum)?
                    / BOX_PADDING_EDGES,
            )
            .ok_or(WidgetBoxError::ArithmeticOverflow)?;
        let (lower, upper) = if rtl {
            (
                main.checked_sub(side_positions[1])
                    .ok_or(WidgetBoxError::ArithmeticOverflow)?,
                main.checked_sub(side_positions[0])
                    .ok_or(WidgetBoxError::ArithmeticOverflow)?,
            )
        } else {
            (side_positions[0], side_positions[1])
        };
        if position < lower {
            position = lower;
        } else if position
            .checked_add(center_size)
            .ok_or(WidgetBoxError::ArithmeticOverflow)?
            > upper
        {
            position = upper
                .checked_sub(center_size)
                .ok_or(BoxLayoutError::BelowMinimum)?;
        }
        let content = axis_rectangle(
            rectangle,
            snapshot.orientation,
            position,
            center_size,
            outer_padding,
            cross_size,
        )?;
        if !contained_in(content, rectangle) {
            return Err(BoxLayoutError::BelowMinimum.into());
        }
        positioned.insert(
            center.id,
            WidgetBoxChildAllocation {
                id: center.id,
                slot: content,
                content,
                baseline,
            },
        );
    }
    Ok(WidgetBoxAllocation {
        parent: rectangle,
        children: snapshot
            .children
            .iter()
            .filter_map(|child| positioned.remove(&child.id))
            .collect(),
        unused_main: plan.unused_main,
        baseline,
    })
}
