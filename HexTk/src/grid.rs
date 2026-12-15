//! Module: hex_toolkit.grid
//! Purpose: Own GTK-derived grid attachments, insertion/removal and local properties.
//! Created: 2026-10-05
//! Architecture: Grid owns signed attachments and exclusive WidgetState parent claims; its
//! GridSnapshot feeds GridMeasureContext and child WidgetClass layout. Deprecated Table packing
//! publishes before parent observers with a separate legacy track allocation. Native
//! presentation and CSS are separate services.
//! Behavioral provenance: GTK 3.24.52 gtk/gtkgrid.c and gtk/deprecated/gtktable.c,
//! Matthias Clasen/GTK Team, LGPL-2.0-or-later. Independently written Rust ports.

use crate::box_layout::BoxOrientation;
use crate::geometry::{GdkRectangle, PixelRect};
use crate::grid_layout::{GridChildBaselines, GridLayoutDirection};
use crate::grid_measure::{
    GridAxisMeasurement, GridChildMeasureSpec, GridChildMeasurement, GridMeasureContext,
    GridMeasureError, GridMeasureQuery, GridMeasuredAllocation, GridRequestMode,
};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetChange, WidgetError, WidgetParentError, WidgetState};
use crate::widget::{WidgetClass, WidgetClassError};
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection,
};
use crate::widget_object::OwnedWidget;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

/// GTK3 grid spacing upper bound in logical pixels.
pub const MAX_GRID_SPACING: u32 = i16::MAX as u32;

/// Axis for inserting or removing an indexed grid line.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridAxis {
    Columns,
    Rows,
}

/// Side used by sibling and edge attachment/insertion operations.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridSide {
    Left,
    Right,
    Top,
    Bottom,
}

/// Policy stored for future allocation of surplus space around a row baseline.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GridBaselinePosition {
    Top,
    #[default]
    Center,
    Bottom,
}

/// Signed cell position with nonzero spans and checked endpoints; negative starts are valid and
/// overlap is allowed, the newest attached child winning get_child_at as in GTK.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridAttachment {
    left: i32,
    top: i32,
    width: u32,
    height: u32,
}

impl GridAttachment {
    /// Validate spans and i32 end-exclusive cell coordinates.
    pub fn new(left: i32, top: i32, width: u32, height: u32) -> Result<Self, GridError> {
        if width == 0 || height == 0 {
            return Err(GridError::EmptySpan);
        }
        if width > i32::MAX as u32 || height > i32::MAX as u32 {
            return Err(GridError::CoordinateOverflow);
        }
        i32::try_from(i64::from(left) + i64::from(width))
            .map_err(|_| GridError::CoordinateOverflow)?;
        i32::try_from(i64::from(top) + i64::from(height))
            .map_err(|_| GridError::CoordinateOverflow)?;
        Ok(Self {
            left,
            top,
            width,
            height,
        })
    }

    pub const fn left(self) -> i32 {
        self.left
    }

    pub const fn top(self) -> i32 {
        self.top
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    /// Excluded right column index.
    pub fn right(self) -> i32 {
        (i64::from(self.left) + i64::from(self.width)) as i32
    }

    /// Excluded bottom row index.
    pub fn bottom(self) -> i32 {
        (i64::from(self.top) + i64::from(self.height)) as i32
    }

    fn axis(self, axis: GridAxis) -> (i32, u32) {
        match axis {
            GridAxis::Columns => (self.left, self.width),
            GridAxis::Rows => (self.top, self.height),
        }
    }

    fn with_axis(self, axis: GridAxis, start: i32, span: u32) -> Result<Self, GridError> {
        match axis {
            GridAxis::Columns => Self::new(start, self.top, span, self.height),
            GridAxis::Rows => Self::new(self.left, start, self.width, span),
        }
    }
}

/// Opaque nonreused local child identity; cell positions are not identities.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct GridChildId {
    owner: OwnerId,
    sequence: u64,
}

/// One attached child record. Widget properties are shared handles.
#[derive(Clone)]
pub struct GridChildSnapshot {
    pub id: GridChildId,
    /// Shared child properties; removal does not necessarily destroy the child.
    pub widget: WidgetState,
    /// Concrete owning Rust object; base-only attachment wraps WidgetState itself.
    pub object: OwnedWidget,
    pub attachment: GridAttachment,
}

/// Grid structure and properties, newest child first; also the input of GridLayout.
#[derive(Clone)]
pub struct GridSnapshot {
    /// Children including hidden/destroyed states retained before explicit removal.
    pub children: Vec<GridChildSnapshot>,
    pub row_spacing: u32,
    pub column_spacing: u32,
    pub row_homogeneous: bool,
    pub column_homogeneous: bool,
    /// Global baseline row; insertion does not implicitly change this index.
    pub baseline_row: i32,
    pub row_baselines: BTreeMap<i32, GridBaselinePosition>,
    /// GtkOrientable orientation: the direction gtk_container_add appends in.
    pub orientation: BoxOrientation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridChangeKind {
    Attached(GridChildId),
    Removed(GridChildId),
    AttachmentChanged(GridChildId),
    LineInserted { axis: GridAxis, position: i32 },
    LineRemoved { axis: GridAxis, position: i32 },
    PropertiesChanged,
    Destroyed,
}

/// Committed structural change, delivered after parent claims and records are updated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChange {
    pub kind: GridChangeKind,
}

#[derive(Clone, Debug)]
pub enum GridError {
    Widget(WidgetError),
    /// Parent signals failed after the child record was already committed.
    Parent(Rc<WidgetParentError>),
    ForeignChild,
    MissingChild,
    EmptySpan,
    CoordinateOverflow,
    SpacingOutOfRange,
    WrongProperty,
}

impl fmt::Display for GridError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "grid error: {self:?}")
    }
}

impl std::error::Error for GridError {}

impl From<WidgetError> for GridError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetParentError> for GridError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(Rc::new(error))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridProperty {
    BaselineRow,
    ColumnHomogeneous,
    ColumnSpacing,
    RowHomogeneous,
    RowSpacing,
    Orientation,
}

impl GridProperty {
    /// The GObject property name its widget notify carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::BaselineRow => "baseline-row",
            Self::ColumnHomogeneous => "column-homogeneous",
            Self::ColumnSpacing => "column-spacing",
            Self::RowHomogeneous => "row-homogeneous",
            Self::RowSpacing => "row-spacing",
            Self::Orientation => "orientation",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GridPropertyValue {
    Row(i32),
    Homogeneous(bool),
    Spacing(u32),
    Orientation(BoxOrientation),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridPropertyNotification {
    pub property: GridProperty,
    pub value: GridPropertyValue,
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    next_id: Cell<u64>,
    state: RefCell<GridSnapshot>,
    child_handlers: RefCell<BTreeMap<GridChildId, HandlerId>>,
    changed: Signal<GridChange>,
    properties: Signal<GridPropertyNotification>,
    orientation_style: crate::widget::WidgetOrientationStyle,
    style_error: RefCell<Option<crate::widget::WidgetStyleError>>,
}

// Dropping the last grid handle releases parent claims that destruction did not clear.
impl Drop for Inner {
    fn drop(&mut self) {
        let handlers = self.child_handlers.get_mut();
        for child in &self.state.get_mut().children {
            if let Some(handler) = handlers.remove(&child.id) {
                child.widget.disconnect_changed(handler);
            }
            child.widget.release_container_parent(self.owner);
        }
    }
}

/// Grid metadata with exclusive parent claims, separate from WidgetTree. Destruction detaches
/// children before destroying states; last-owner drop only releases claims.
#[derive(Clone)]
pub struct Grid {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakGrid {
    inner: Weak<Inner>,
}

impl WeakGrid {
    pub fn upgrade(&self) -> Option<Grid> {
        self.inner.upgrade().map(|inner| Grid { inner })
    }
}

struct GridWidgetClass(RefCell<Weak<Inner>>);

impl GridWidgetClass {
    fn owner(&self) -> Option<Grid> {
        self.0.borrow().upgrade().map(|inner| Grid { inner })
    }

    // Measurement failures fall back to an empty request, as class callbacks cannot fail.
    fn measure(&self, axis: GridAxis, constraint: i32) -> (WidgetAxisSize, WidgetBaselines) {
        let result = self
            .owner()
            .and_then(|grid| grid.measure_widgets(axis, constraint).ok());
        let baseline = |value: Option<u32>| value.map_or(NO_WIDGET_BASELINE, |value| value as i32);
        match result {
            Some(result) => (
                WidgetAxisSize {
                    minimum: result.size.minimum() as i32,
                    natural: result.size.natural() as i32,
                },
                WidgetBaselines {
                    minimum: baseline(result.minimum_baseline),
                    natural: baseline(result.natural_baseline),
                },
            ),
            None => (
                WidgetAxisSize {
                    minimum: 0,
                    natural: 0,
                },
                WidgetBaselines {
                    minimum: NO_WIDGET_BASELINE,
                    natural: NO_WIDGET_BASELINE,
                },
            ),
        }
    }
}

impl WidgetClass for GridWidgetClass {
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_container_children(draw)
    }

    fn can_draw_directly(&self) -> bool {
        true
    }

    // gtk_container_map and unmap: shown children map with the grid, realizing first.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> GridRequestMode {
        self.owner()
            .and_then(|grid| grid.widget_measure_context().ok())
            .map_or(GridRequestMode::ConstantSize, |context| {
                context.request_mode()
            })
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(GridAxis::Columns, -1).0
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(GridAxis::Rows, -1).0
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(GridAxis::Columns, height).0
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(GridAxis::Rows, width).0
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.measure(GridAxis::Rows, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let grid = self.owner().ok_or(WidgetClassError::InvalidRequest)?;
        grid.allocate_widgets(allocation, baseline)
            .map(drop)
            .map_err(|_| WidgetClassError::InvalidRequest)
    }
}

fn grid_class_error(error: WidgetClassError) -> GridMeasureError {
    GridMeasureError::CallbackRejected(error.to_string())
}

impl Default for Grid {
    fn default() -> Self {
        Self::new()
    }
}

impl Grid {
    /// Create hidden sensitive grid state with zero spacing and Center baselines.
    pub fn new() -> Self {
        let class = Rc::new(GridWidgetClass(RefCell::new(Weak::new())));
        let grid = Self::with_widget(WidgetState::with_builtin_class(
            class.clone(),
            "GtkGrid",
            "grid",
        ));
        *class.0.borrow_mut() = Rc::downgrade(&grid.inner);
        grid
    }

    fn with_widget(widget: WidgetState) -> Self {
        let grid = Self {
            inner: Rc::new(Inner {
                widget,
                owner: OwnerId::new(),
                next_id: Cell::new(0),
                state: RefCell::new(GridSnapshot {
                    children: Vec::new(),
                    row_spacing: 0,
                    column_spacing: 0,
                    row_homogeneous: false,
                    column_homogeneous: false,
                    baseline_row: 0,
                    row_baselines: BTreeMap::new(),
                    orientation: BoxOrientation::Horizontal,
                }),
                child_handlers: RefCell::new(BTreeMap::new()),
                changed: Signal::new(),
                properties: Signal::new(),
                orientation_style: crate::widget::WidgetOrientationStyle::new(),
                style_error: RefCell::new(None),
            }),
        };
        grid.retain_orientation_style();
        let body_source = grid.downgrade();
        grid.widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = grid.downgrade();
        grid.inner
            .widget
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(grid) = weak.upgrade() {
                        grid.destroy_children();
                    }
                }
            })
            .expect("new grid widget is live");
        grid
    }

    fn widget_measure_context(&self) -> Result<GridMeasureContext, GridMeasureError> {
        let snapshot = self.snapshot();
        let mut specs = Vec::with_capacity(snapshot.children.len());
        for child in &snapshot.children {
            let widget = &child.widget;
            specs.push(GridChildMeasureSpec {
                id: child.id,
                mode: widget.request_mode().map_err(grid_class_error)?,
                horizontal_expand: widget
                    .compute_expand(WidgetLayoutAxis::Horizontal)
                    .map_err(grid_class_error)?,
                vertical_expand: widget
                    .compute_expand(WidgetLayoutAxis::Vertical)
                    .map_err(grid_class_error)?,
                direction: widget.direction(),
            });
        }
        let direction = match self.widget().direction() {
            WidgetLayoutDirection::LeftToRight => GridLayoutDirection::LeftToRight,
            WidgetLayoutDirection::RightToLeft => GridLayoutDirection::RightToLeft,
        };
        GridMeasureContext::new(self, &specs, direction)
    }

    fn measure_widget_child(
        context: &GridMeasureContext,
        query: &GridMeasureQuery,
    ) -> Result<GridChildMeasurement, GridMeasureError> {
        let widget = context.child_widget(query.id)?;
        let constraint = query.for_size.map_or(-1, |value| value as i32);
        let (size, baselines) = match query.axis {
            GridAxis::Columns => (
                crate::container::bordered_content_axis(
                    &widget,
                    WidgetLayoutAxis::Horizontal,
                    constraint,
                )
                .map_err(grid_class_error)?,
                None,
            ),
            GridAxis::Rows => {
                let (size, baseline) =
                    crate::container::bordered_content_height_and_baseline(&widget, constraint)
                        .map_err(grid_class_error)?;
                let baselines = match (baseline.minimum, baseline.natural) {
                    (NO_WIDGET_BASELINE, NO_WIDGET_BASELINE) => None,
                    (minimum, natural) if minimum >= 0 && natural >= 0 => {
                        Some(GridChildBaselines {
                            minimum: minimum as u32,
                            natural: natural as u32,
                        })
                    }
                    _ => return Err(GridMeasureError::UnsupportedBaseline),
                };
                (size, baselines)
            }
        };
        Ok(GridChildMeasurement {
            size: crate::layout::RequestedSize::new(size.minimum as u32, size.natural as u32)?,
            baselines,
        })
    }

    /// Query the real child classes. The contextual engine applies base margins, expansion and
    /// baseline policy once, after content measurement.
    pub fn measure_widgets(
        &self,
        axis: GridAxis,
        for_size: i32,
    ) -> Result<GridAxisMeasurement, GridMeasureError> {
        if for_size < -1 {
            return Err(GridMeasureError::NegativeConstraint);
        }
        let context = self.widget_measure_context()?;
        let baseline = u32::try_from(self.widget().allocated_baseline()).ok();
        context.measure(axis, u32::try_from(for_size).ok(), baseline, &mut |query| {
            Self::measure_widget_child(&context, query)
        })
    }

    /// Lays out the children and allocates each visible one in attachment order.
    pub fn allocate_widgets(
        &self,
        bounds: GdkRectangle,
        baseline: i32,
    ) -> Result<GridMeasuredAllocation, GridMeasureError> {
        if bounds.width < 0 || bounds.height < 0 || baseline < NO_WIDGET_BASELINE {
            return Err(GridMeasureError::NegativeConstraint);
        }
        let bounds = PixelRect::new(
            i64::from(bounds.x),
            i64::from(bounds.y),
            bounds.width as u32,
            bounds.height as u32,
        )
        .map_err(|_| GridMeasureError::ArithmeticOverflow)?;
        let context = self.widget_measure_context()?;
        let layout = context.allocate(bounds, u32::try_from(baseline).ok(), &mut |query| {
            Self::measure_widget_child(&context, query)
        })?;
        let overflow = |_| GridMeasureError::ArithmeticOverflow;
        for child in &layout.allocation.children {
            let widget = context.child_widget(child.id)?;
            let allocation = GdkRectangle {
                x: i32::try_from(child.rect.x()).map_err(overflow)?,
                y: i32::try_from(child.rect.y()).map_err(overflow)?,
                width: child.rect.width() as i32,
                height: child.rect.height() as i32,
            };
            let baseline = match child.baseline {
                Some(baseline) => i32::try_from(baseline).map_err(overflow)?,
                None => NO_WIDGET_BASELINE,
            };
            widget
                .size_allocate_with_baseline(allocation, baseline)
                .map_err(grid_class_error)?;
        }
        Ok(layout)
    }

    fn property_of(snapshot: &GridSnapshot, property: GridProperty) -> GridPropertyValue {
        match property {
            GridProperty::BaselineRow => GridPropertyValue::Row(snapshot.baseline_row),
            GridProperty::ColumnHomogeneous => {
                GridPropertyValue::Homogeneous(snapshot.column_homogeneous)
            }
            GridProperty::ColumnSpacing => GridPropertyValue::Spacing(snapshot.column_spacing),
            GridProperty::RowHomogeneous => {
                GridPropertyValue::Homogeneous(snapshot.row_homogeneous)
            }
            GridProperty::RowSpacing => GridPropertyValue::Spacing(snapshot.row_spacing),
            GridProperty::Orientation => GridPropertyValue::Orientation(snapshot.orientation),
        }
    }

    pub fn property(&self, property: GridProperty) -> GridPropertyValue {
        Self::property_of(&self.inner.state.borrow(), property)
    }

    pub fn set_property(
        &self,
        property: GridProperty,
        value: GridPropertyValue,
    ) -> Result<(), GridError> {
        match (property, value) {
            (GridProperty::BaselineRow, GridPropertyValue::Row(value)) => {
                self.set_baseline_row(value)
            }
            (GridProperty::ColumnHomogeneous, GridPropertyValue::Homogeneous(value)) => {
                self.set_column_homogeneous(value)
            }
            (GridProperty::ColumnSpacing, GridPropertyValue::Spacing(value)) => {
                return self.set_column_spacing(value);
            }
            (GridProperty::RowHomogeneous, GridPropertyValue::Homogeneous(value)) => {
                self.set_row_homogeneous(value)
            }
            (GridProperty::RowSpacing, GridPropertyValue::Spacing(value)) => {
                return self.set_row_spacing(value);
            }
            (GridProperty::Orientation, GridPropertyValue::Orientation(value)) => {
                self.set_orientation(value)
            }
            _ => return Err(GridError::WrongProperty),
        }
        Ok(())
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&GridPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.properties.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.inner.properties.disconnect(id)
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

    pub fn downgrade(&self) -> WeakGrid {
        WeakGrid {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> GridSnapshot {
        self.inner.state.borrow().clone()
    }

    fn live(&self) -> Result<(), GridError> {
        Ok(self.inner.widget.ensure_live()?)
    }

    fn child_position(&self, id: GridChildId) -> Result<usize, GridError> {
        if id.owner != self.inner.owner {
            return Err(GridError::ForeignChild);
        }
        self.inner
            .state
            .borrow()
            .children
            .iter()
            .position(|child| child.id == id)
            .ok_or(GridError::MissingChild)
    }

    fn emit_changed(&self, kind: GridChangeKind) {
        self.inner.changed.emit(&GridChange { kind });
    }

    // Updates one grid property, then queues a resize and notifies when it changed.
    fn set_value<V: PartialEq>(
        &self,
        property: GridProperty,
        value: V,
        field: fn(&mut GridSnapshot) -> &mut V,
    ) {
        // Terminal destroy: a destroyed grid keeps its last properties and notifies nothing.
        if self.inner.widget.is_destroyed() {
            return;
        }
        let changed = {
            let mut state = self.inner.state.borrow_mut();
            let slot = field(&mut state);
            let changed = *slot != value;
            *slot = value;
            changed
        };
        if !changed {
            return;
        }
        if property == GridProperty::Orientation {
            self.retain_orientation_style();
        } else if self.widget().is_visible() {
            let _ = self.widget().queue_resize();
        }
        self.emit_changed(GridChangeKind::PropertiesChanged);
        self.widget().notify_property(property.name());
        let value = self.property(property);
        self.inner
            .properties
            .emit(&GridPropertyNotification { property, value });
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.inner.state.borrow().orientation
    }

    /// gtk_grid_set_orientation: a change swaps the horizontal/vertical style classes and
    /// notifies orientation without queueing a resize; it only redirects later adds.
    pub fn set_orientation(&self, orientation: BoxOrientation) {
        self.set_value(GridProperty::Orientation, orientation, |state| {
            &mut state.orientation
        });
    }

    /// The last orientation style class failure, as for Box.
    pub fn take_style_error(&self) -> Option<crate::widget::WidgetStyleError> {
        self.inner.style_error.take()
    }

    // _gtk_orientable_set_style_classes; a failure is kept for take_style_error.
    fn retain_orientation_style(&self) {
        let orientation = self.orientation();
        let result = self
            .inner
            .orientation_style
            .synchronize(&self.widget(), orientation, || {
                self.orientation() == orientation
            });
        if let Err(error) = result {
            self.inner.style_error.replace(Some(error));
        }
    }

    /// Attach unparented live child state. Overlap is allowed; newest child wins lookup.
    pub fn attach(
        &self,
        widget: WidgetState,
        attachment: GridAttachment,
    ) -> Result<GridChildId, GridError> {
        self.live()?;
        let body = widget.capture_owning_body()?;
        self.attach_object(body, attachment)
    }

    /// Attach a complete concrete Rust widget object, retaining its class body.
    pub fn attach_object(
        &self,
        object: OwnedWidget,
        attachment: GridAttachment,
    ) -> Result<GridChildId, GridError> {
        self.attach_object_with_packing(object, attachment, |_| {})
    }

    // The deprecated Table stores its packing before parent callbacks run; this hook mutates
    // only the owning Table's storage.
    fn attach_object_with_packing(
        &self,
        object: OwnedWidget,
        attachment: GridAttachment,
        publish_packing: impl FnOnce(GridChildId),
    ) -> Result<GridChildId, GridError> {
        self.live()?;
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.widget()))?;
        widget.claim_container_parent(self.inner.owner, &self.inner.widget)?;
        let sequence = self.inner.next_id.get() + 1;
        self.inner.next_id.set(sequence);
        let id = GridChildId {
            owner: self.inner.owner,
            sequence,
        };
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(grid) = weak.upgrade() {
                    grid.remove_destroyed_child(id);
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
        self.inner.child_handlers.borrow_mut().insert(id, handler);
        self.inner.state.borrow_mut().children.insert(
            0,
            GridChildSnapshot {
                id,
                widget,
                object,
                attachment,
            },
        );
        publish_packing(id);
        transition.publish_now()?;
        self.widget().queue_resize()?;
        self.emit_changed(GridChangeKind::Attached(id));
        Ok(id)
    }

    /// Attach relative to a sibling or the zero-row/zero-column edge; edge search includes
    /// touching opposite-axis intervals as GTK3 does. Dimensions are validated first.
    pub fn attach_next_to(
        &self,
        widget: WidgetState,
        sibling: Option<GridChildId>,
        side: GridSide,
        width: u32,
        height: u32,
    ) -> Result<GridChildId, GridError> {
        self.live()?;
        let body = widget.capture_owning_body()?;
        self.attach_object_next_to(body, sibling, side, width, height)
    }

    pub fn attach_object_next_to(
        &self,
        object: OwnedWidget,
        sibling: Option<GridChildId>,
        side: GridSide,
        width: u32,
        height: u32,
    ) -> Result<GridChildId, GridError> {
        let checked = GridAttachment::new(0, 0, width, height)?;
        let (left, top) = if let Some(sibling) = sibling {
            let cell = self.child(sibling)?.attachment;
            match side {
                GridSide::Left => (subtract(cell.left, width)?, cell.top),
                GridSide::Right => (cell.right(), cell.top),
                GridSide::Top => (cell.left, subtract(cell.top, height)?),
                GridSide::Bottom => (cell.left, cell.bottom()),
            }
        } else {
            let state = self.inner.state.borrow();
            match side {
                GridSide::Left => (
                    subtract(
                        edge(&state, GridAxis::Columns, checked.height, false),
                        width,
                    )?,
                    0,
                ),
                GridSide::Right => (edge(&state, GridAxis::Columns, checked.height, true), 0),
                GridSide::Top => (
                    0,
                    subtract(edge(&state, GridAxis::Rows, checked.width, false), height)?,
                ),
                GridSide::Bottom => (0, edge(&state, GridAxis::Rows, checked.width, true)),
            }
        };
        self.attach_object(object, GridAttachment::new(left, top, width, height)?)
    }

    /// Find the newest attachment covering a cell; visibility does not filter lookup.
    pub fn get_child_at(&self, left: i32, top: i32) -> Option<GridChildSnapshot> {
        self.inner
            .state
            .borrow()
            .children
            .iter()
            .find(|child| {
                let cell = child.attachment;
                cell.left <= left && cell.right() > left && cell.top <= top && cell.bottom() > top
            })
            .cloned()
    }

    pub fn child(&self, id: GridChildId) -> Result<GridChildSnapshot, GridError> {
        let index = self.child_position(id)?;
        Ok(self.inner.state.borrow().children[index].clone())
    }

    // Removes the record, releases the parent claim and its destroy observer.
    fn detach(&self, id: GridChildId) -> Option<GridChildSnapshot> {
        let index = self.child_position(id).ok()?;
        let child = self.inner.state.borrow_mut().children.remove(index);
        child.widget.release_container_parent(self.inner.owner);
        let handler = self.inner.child_handlers.borrow_mut().remove(&id);
        if let Some(handler) = handler {
            child.widget.disconnect_changed(handler);
        }
        Some(child)
    }

    /// Remove a child and release its parent claim before callbacks; do not destroy it.
    pub fn remove(&self, id: GridChildId) -> Result<(), GridError> {
        self.live()?;
        let child = self.child(id)?;
        let transition = child.widget.prepare_parent_transition(None)?;
        self.detach(id);
        transition.publish_now()?;
        if child.widget.is_visible() && self.widget().is_visible() {
            self.widget().queue_resize()?;
        }
        self.emit_changed(GridChangeKind::Removed(id));
        Ok(())
    }

    fn remove_destroyed_child(&self, id: GridChildId) {
        if self.detach(id).is_some() {
            let _ = self.widget().queue_resize();
            self.emit_changed(GridChangeKind::Removed(id));
        }
    }

    /// Replace a validated attachment without changing child order.
    pub fn set_attachment(
        &self,
        id: GridChildId,
        attachment: GridAttachment,
    ) -> Result<(), GridError> {
        self.live()?;
        if self.set_child_attachment(id, attachment)? {
            let _ = self.widget().queue_resize();
            self.emit_changed(GridChangeKind::AttachmentChanged(id));
        }
        Ok(())
    }

    /// A child property ("left-attach", "top-attach", "width" or "height") of a child.
    pub fn child_property(&self, id: GridChildId, name: &str) -> Result<i32, GridError> {
        let cell = self.child(id)?.attachment;
        match name {
            "left-attach" => Ok(cell.left),
            "top-attach" => Ok(cell.top),
            "width" => Ok(cell.width as i32),
            "height" => Ok(cell.height as i32),
            _ => Err(GridError::WrongProperty),
        }
    }

    /// gtk_container_child_set_property: stores the value and emits child-notify for the
    /// property even when it is unchanged; spans below one are refused.
    pub fn set_child_property(
        &self,
        id: GridChildId,
        name: &str,
        value: i32,
    ) -> Result<(), GridError> {
        self.live()?;
        let cell = self.child(id)?.attachment;
        let span = || u32::try_from(value).map_err(|_| GridError::EmptySpan);
        let attachment = match name {
            "left-attach" => GridAttachment::new(value, cell.top, cell.width, cell.height)?,
            "top-attach" => GridAttachment::new(cell.left, value, cell.width, cell.height)?,
            "width" => GridAttachment::new(cell.left, cell.top, span()?, cell.height)?,
            "height" => GridAttachment::new(cell.left, cell.top, cell.width, span()?)?,
            _ => return Err(GridError::WrongProperty),
        };
        let widget = self.child(id)?.widget;
        if self.set_child_attachment(id, attachment)? {
            if widget.is_visible() && self.widget().is_visible() {
                widget.queue_resize()?;
            }
            self.emit_changed(GridChangeKind::AttachmentChanged(id));
        }
        Ok(widget.child_notify(name)?)
    }

    fn set_child_attachment(
        &self,
        id: GridChildId,
        attachment: GridAttachment,
    ) -> Result<bool, GridError> {
        let index = self.child_position(id)?;
        let mut state = self.inner.state.borrow_mut();
        let current = &mut state.children[index].attachment;
        let changed = *current != attachment;
        *current = attachment;
        Ok(changed)
    }

    fn child_ids(&self) -> Vec<GridChildId> {
        self.inner
            .state
            .borrow()
            .children
            .iter()
            .map(|child| child.id)
            .collect()
    }

    /// Shifts attachments at or after position and grows spans crossing it, notifying each
    /// changed child property; row baseline policies shift with rows.
    pub fn insert_line(&self, axis: GridAxis, position: i32) -> Result<(), GridError> {
        self.live()?;
        let (start_name, span_name) = child_property_names(axis);
        for id in self.child_ids() {
            let Ok(child) = self.child(id) else { continue };
            let (start, span) = child.attachment.axis(axis);
            let (attachment, property) = if start >= position {
                let start = start.checked_add(1).ok_or(GridError::CoordinateOverflow)?;
                (child.attachment.with_axis(axis, start, span)?, start_name)
            } else if i64::from(start) + i64::from(span) > i64::from(position) {
                let span = span.checked_add(1).ok_or(GridError::CoordinateOverflow)?;
                (child.attachment.with_axis(axis, start, span)?, span_name)
            } else {
                continue;
            };
            self.set_child_attachment(id, attachment)?;
            child.widget.child_notify(property)?;
        }
        if axis == GridAxis::Rows {
            let mut state = self.inner.state.borrow_mut();
            let mut baselines = BTreeMap::new();
            for (&row, &policy) in &state.row_baselines {
                let row = if row >= position {
                    row.checked_add(1).ok_or(GridError::CoordinateOverflow)?
                } else {
                    row
                };
                baselines.insert(row, policy);
            }
            state.row_baselines = baselines;
        }
        self.emit_changed(GridChangeKind::LineInserted { axis, position });
        Ok(())
    }

    /// Shrinks spans crossing position and shifts later attachments back; children whose span
    /// becomes zero are removed.
    pub fn remove_line(&self, axis: GridAxis, position: i32) -> Result<(), GridError> {
        self.live()?;
        let (start_name, span_name) = child_property_names(axis);
        for id in self.child_ids() {
            let Ok(child) = self.child(id) else { continue };
            let (start, span) = child.attachment.axis(axis);
            let overlaps =
                start <= position && i64::from(start) + i64::from(span) > i64::from(position);
            let span = span - u32::from(overlaps);
            if span == 0 {
                self.remove(id)?;
                continue;
            }
            let start = if start > position {
                start.checked_sub(1).ok_or(GridError::CoordinateOverflow)?
            } else {
                start
            };
            let attachment = child.attachment.with_axis(axis, start, span)?;
            child.widget.freeze_child_notify();
            let result = (|| -> Result<(), GridError> {
                self.set_child_attachment(id, attachment)?;
                if child.widget.is_visible() && self.widget().is_visible() {
                    child.widget.queue_resize()?;
                }
                child.widget.child_notify(span_name)?;
                Ok(child.widget.child_notify(start_name)?)
            })();
            let thawed = child.widget.thaw_child_notify();
            result?;
            thawed?;
        }
        self.emit_changed(GridChangeKind::LineRemoved { axis, position });
        Ok(())
    }

    /// Insert a line at the sibling's requested side using its current attachment.
    pub fn insert_next_to(&self, sibling: GridChildId, side: GridSide) -> Result<(), GridError> {
        let cell = self.child(sibling)?.attachment;
        match side {
            GridSide::Left => self.insert_line(GridAxis::Columns, cell.left),
            GridSide::Right => self.insert_line(GridAxis::Columns, cell.right()),
            GridSide::Top => self.insert_line(GridAxis::Rows, cell.top),
            GridSide::Bottom => self.insert_line(GridAxis::Rows, cell.bottom()),
        }
    }

    pub fn insert_row(&self, position: i32) -> Result<(), GridError> {
        self.insert_line(GridAxis::Rows, position)
    }

    pub fn insert_column(&self, position: i32) -> Result<(), GridError> {
        self.insert_line(GridAxis::Columns, position)
    }

    pub fn remove_row(&self, position: i32) -> Result<(), GridError> {
        self.remove_line(GridAxis::Rows, position)
    }

    pub fn remove_column(&self, position: i32) -> Result<(), GridError> {
        self.remove_line(GridAxis::Columns, position)
    }

    pub fn row_spacing(&self) -> u32 {
        self.inner.state.borrow().row_spacing
    }

    pub fn column_spacing(&self) -> u32 {
        self.inner.state.borrow().column_spacing
    }

    pub fn row_homogeneous(&self) -> bool {
        self.inner.state.borrow().row_homogeneous
    }

    pub fn column_homogeneous(&self) -> bool {
        self.inner.state.borrow().column_homogeneous
    }

    pub fn baseline_row(&self) -> i32 {
        self.inner.state.borrow().baseline_row
    }

    /// Change logical row spacing within GTK3's signed sixteen-bit bound.
    pub fn set_row_spacing(&self, spacing: u32) -> Result<(), GridError> {
        self.set_spacing(GridAxis::Rows, spacing)
    }

    /// Change logical column spacing within GTK3's signed sixteen-bit bound.
    pub fn set_column_spacing(&self, spacing: u32) -> Result<(), GridError> {
        self.set_spacing(GridAxis::Columns, spacing)
    }

    pub fn set_row_homogeneous(&self, homogeneous: bool) {
        self.set_homogeneous(GridAxis::Rows, homogeneous)
    }

    pub fn set_column_homogeneous(&self, homogeneous: bool) {
        self.set_homogeneous(GridAxis::Columns, homogeneous)
    }

    /// Read a row baseline policy; absent entries use Center.
    pub fn row_baseline_position(&self, row: i32) -> GridBaselinePosition {
        self.inner
            .state
            .borrow()
            .row_baselines
            .get(&row)
            .copied()
            .unwrap_or_default()
    }

    pub fn set_row_baseline_position(&self, row: i32, policy: GridBaselinePosition) {
        if self.inner.widget.is_destroyed() || self.row_baseline_position(row) == policy {
            return;
        }
        self.inner
            .state
            .borrow_mut()
            .row_baselines
            .insert(row, policy);
        let _ = self.widget().queue_resize();
        self.emit_changed(GridChangeKind::PropertiesChanged);
    }

    /// Store the global baseline row without changing attachments or row policies.
    pub fn set_baseline_row(&self, row: i32) {
        self.set_value(GridProperty::BaselineRow, row, |state| {
            &mut state.baseline_row
        });
    }

    pub fn set_spacing(&self, axis: GridAxis, spacing: u32) -> Result<(), GridError> {
        if spacing > MAX_GRID_SPACING {
            return Err(GridError::SpacingOutOfRange);
        }
        match axis {
            GridAxis::Columns => self.set_value(GridProperty::ColumnSpacing, spacing, |state| {
                &mut state.column_spacing
            }),
            GridAxis::Rows => self.set_value(GridProperty::RowSpacing, spacing, |state| {
                &mut state.row_spacing
            }),
        }
        Ok(())
    }

    pub fn set_homogeneous(&self, axis: GridAxis, homogeneous: bool) {
        match axis {
            GridAxis::Columns => {
                self.set_value(GridProperty::ColumnHomogeneous, homogeneous, |state| {
                    &mut state.column_homogeneous
                })
            }
            GridAxis::Rows => self.set_value(GridProperty::RowHomogeneous, homogeneous, |state| {
                &mut state.row_homogeneous
            }),
        }
    }

    /// Register committed transitions; capture WeakGrid to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&GridChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    fn destroy_children(&self) {
        let children = std::mem::take(&mut self.inner.state.borrow_mut().children);
        for child in &children {
            child.widget.release_container_parent(self.inner.owner);
            let handler = self.inner.child_handlers.borrow_mut().remove(&child.id);
            if let Some(handler) = handler {
                child.widget.disconnect_changed(handler);
            }
        }
        for child in &children {
            child.widget.destroy();
        }
        self.emit_changed(GridChangeKind::Destroyed);
    }
}

fn child_property_names(axis: GridAxis) -> (&'static str, &'static str) {
    match axis {
        GridAxis::Rows => ("top-attach", "height"),
        GridAxis::Columns => ("left-attach", "width"),
    }
}

fn subtract(start: i32, span: u32) -> Result<i32, GridError> {
    i32::try_from(i64::from(start) - i64::from(span)).map_err(|_| GridError::CoordinateOverflow)
}

fn edge(snapshot: &GridSnapshot, axis: GridAxis, opposite_span: u32, maximum: bool) -> i32 {
    let opposite = match axis {
        GridAxis::Columns => GridAxis::Rows,
        GridAxis::Rows => GridAxis::Columns,
    };
    let candidates = snapshot.children.iter().filter_map(|child| {
        let (other_start, other_span) = child.attachment.axis(opposite);
        let touches = i64::from(other_start) <= i64::from(opposite_span)
            && i64::from(other_start) + i64::from(other_span) >= 0;
        let (start, span) = child.attachment.axis(axis);
        touches.then(|| {
            if maximum {
                (i64::from(start) + i64::from(span)) as i32
            } else {
                start
            }
        })
    });
    if maximum {
        candidates.max()
    } else {
        candidates.min()
    }
    .unwrap_or(0)
}

impl crate::widget_object::WidgetObject for Grid {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_grid_add: one cell after the last child touching row 0 (horizontal) or column 0
    /// (vertical), by the grid's orientation.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        let side = match self.orientation() {
            BoxOrientation::Horizontal => GridSide::Right,
            BoxOrientation::Vertical => GridSide::Bottom,
        };
        self.attach_object_next_to(child.clone(), None, side, 1, 1)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        use crate::widget_object::WidgetChildRemovalError;
        let id = self
            .inner
            .state
            .borrow()
            .children
            .iter()
            .find(|entry| entry.widget.shares_state_with(&child.widget_state()))
            .map(|entry| entry.id)
            .ok_or(WidgetChildRemovalError::NotChild)?;
        self.remove(id).map_err(WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self
            .inner
            .state
            .borrow()
            .children
            .iter()
            .map(|child| child.object.clone())
            .collect())
    }
}

/// GTK limits a table to 65535 rows and columns.
pub const MAX_TABLE_TRACKS: u32 = u16::MAX as u32;
const TABLE_NOTIFY_DETAILS: &[&str] = &[
    "n-rows",
    "n-columns",
    "row-spacing",
    "column-spacing",
    "homogeneous",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TableAttachOptions {
    pub expand: bool,
    pub shrink: bool,
    pub fill: bool,
}

impl Default for TableAttachOptions {
    fn default() -> Self {
        Self {
            expand: true,
            shrink: false,
            fill: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TablePacking {
    pub horizontal: TableAttachOptions,
    pub vertical: TableAttachOptions,
    pub horizontal_padding: u16,
    pub vertical_padding: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableProperty {
    Rows,
    Columns,
    RowSpacing,
    ColumnSpacing,
    Homogeneous,
}

impl TableProperty {
    fn notify_name(self) -> &'static str {
        match self {
            Self::Rows => "n-rows",
            Self::Columns => "n-columns",
            Self::RowSpacing => "row-spacing",
            Self::ColumnSpacing => "column-spacing",
            Self::Homogeneous => "homogeneous",
        }
    }

    fn from_notify(name: &str) -> Option<Self> {
        Some(match name {
            "n-rows" => Self::Rows,
            "n-columns" => Self::Columns,
            "row-spacing" => Self::RowSpacing,
            "column-spacing" => Self::ColumnSpacing,
            "homogeneous" => Self::Homogeneous,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableValue {
    Count(u32),
    Spacing(u16),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TableNotification {
    pub property: TableProperty,
    pub value: TableValue,
}

#[derive(Clone, Debug)]
pub enum TableError {
    Grid(GridError),
    InvalidValue,
    /// A table extent does not fit the signed logical-pixel range.
    Overflow,
    WidgetClass,
}

impl From<GridError> for TableError {
    fn from(error: GridError) -> Self {
        Self::Grid(error)
    }
}

impl From<WidgetError> for TableError {
    fn from(error: WidgetError) -> Self {
        Self::Grid(GridError::Widget(error))
    }
}

impl std::fmt::Display for TableError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "table: {self:?}")
    }
}

impl std::error::Error for TableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Grid(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Eq, PartialEq)]
struct TableState {
    rows: Vec<u16>,
    columns: Vec<u16>,
    row_spacing: u16,
    column_spacing: u16,
    homogeneous: bool,
    packing: BTreeMap<GridChildId, TablePacking>,
}

struct TableInner {
    grid: Grid,
    state: RefCell<TableState>,
}

/// The deprecated table API shares Grid's child ownership but keeps unsigned extents, per-track
/// spacing and expand/shrink/fill allocation; child classes supply requests.
#[derive(Clone)]
pub struct Table(Rc<TableInner>);

struct TableWidgetClass(RefCell<Weak<TableInner>>);

impl TableWidgetClass {
    fn table(&self) -> Option<Table> {
        self.0.borrow().upgrade().map(Table)
    }

    fn preferred(&self, horizontal: bool) -> WidgetAxisSize {
        let size = self
            .table()
            .and_then(|table| table.measure().ok())
            .map_or(0, |request| {
                if horizontal {
                    request.width
                } else {
                    request.height
                }
            });
        WidgetAxisSize {
            minimum: size,
            natural: size,
        }
    }
}

impl WidgetClass for TableWidgetClass {
    // gtk_container_map and unmap: shown children map with the grid, realizing first.
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.preferred(true)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.preferred(false)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let table = self.table().ok_or(WidgetClassError::InvalidRequest)?;
        table
            .allocate_children(allocation)
            .map_err(|_| WidgetClassError::InvalidRequest)
    }
}

impl crate::widget_object::WidgetObject for Table {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        crate::widget_object::WidgetObject::show_all_children(&self.0.grid)
    }
}

impl Table {
    pub fn new(rows: u32, columns: u32, homogeneous: bool) -> Result<Self, TableError> {
        if rows > MAX_TABLE_TRACKS || columns > MAX_TABLE_TRACKS {
            return Err(TableError::InvalidValue);
        }
        let class = Rc::new(TableWidgetClass(RefCell::new(Weak::new())));
        let grid = Grid::with_widget(WidgetState::with_builtin_class(
            class.clone(),
            "GtkTable",
            "widget",
        ));
        let table = Self(Rc::new(TableInner {
            grid,
            state: RefCell::new(TableState {
                rows: vec![0; rows.max(1) as usize],
                columns: vec![0; columns.max(1) as usize],
                row_spacing: 0,
                column_spacing: 0,
                homogeneous,
                packing: BTreeMap::new(),
            }),
        }));
        class.0.replace(Rc::downgrade(&table.0));
        let weak = Rc::downgrade(&table.0);
        table.0.grid.connect_changed(move |change| {
            let Some(owner) = weak.upgrade() else { return };
            let mut state = owner.state.borrow_mut();
            match change.kind {
                GridChangeKind::Removed(id) => drop(state.packing.remove(&id)),
                GridChangeKind::Destroyed => state.packing.clear(),
                _ => {}
            }
        });
        Ok(table)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.grid.widget()
    }

    /// GtkContainer border-width: empty space the automatic size adjustment keeps around the
    /// children; changes notify border-width and queue a resize once realized.
    pub fn border_width(&self) -> u16 {
        self.widget().container_border_width()
    }

    pub fn set_border_width(&self, width: u16) -> Result<(), crate::widget::WidgetError> {
        self.widget().set_container_border_width(width)
    }

    pub fn get_size(&self) -> (u32, u32) {
        let state = self.0.state.borrow();
        (state.rows.len() as u32, state.columns.len() as u32)
    }

    pub fn get_homogeneous(&self) -> bool {
        self.0.state.borrow().homogeneous
    }

    pub fn get_default_row_spacing(&self) -> u16 {
        self.0.state.borrow().row_spacing
    }

    pub fn get_default_col_spacing(&self) -> u16 {
        self.0.state.borrow().column_spacing
    }

    pub fn get_row_spacing(&self, row: u32) -> Result<u16, TableError> {
        let state = self.0.state.borrow();
        if row as usize >= state.rows.len() - 1 {
            return Err(TableError::InvalidValue);
        }
        Ok(state.rows[row as usize])
    }

    pub fn get_col_spacing(&self, column: u32) -> Result<u16, TableError> {
        self.0
            .state
            .borrow()
            .columns
            .get(column as usize)
            .copied()
            .ok_or(TableError::InvalidValue)
    }

    // Applies an edit, queues a resize when invalidating and notifies the returned properties.
    fn edit(
        &self,
        invalidate: bool,
        edit: impl FnOnce(&mut TableState) -> Result<Option<TableProperty>, TableError>,
    ) -> Result<(), TableError> {
        // Terminal destroy: a destroyed table keeps its shape and notifies nothing.
        self.widget().ensure_live()?;
        let (property, changed) = {
            let mut state = self.0.state.borrow_mut();
            let before = state.clone();
            let property = edit(&mut state)?;
            (property, *state != before)
        };
        if invalidate && (changed || property.is_some()) && self.widget().is_visible() {
            self.widget().queue_resize()?;
        }
        if let Some(property) = property {
            self.widget().notify_property(property.notify_name());
        }
        Ok(())
    }

    /// Grows the requested size to cover every attachment; rows are stored and notified first.
    pub fn resize(&self, rows: u32, columns: u32) -> Result<(), TableError> {
        if rows == 0 || columns == 0 || rows > MAX_TABLE_TRACKS || columns > MAX_TABLE_TRACKS {
            return Err(TableError::InvalidValue);
        }
        let (rows, columns) = self.0.grid.inner.state.borrow().children.iter().fold(
            (rows, columns),
            |(rows, columns), child| {
                (
                    rows.max(child.attachment.bottom() as u32),
                    columns.max(child.attachment.right() as u32),
                )
            },
        );
        if rows as usize != self.0.state.borrow().rows.len() {
            self.edit(false, |state| {
                state.rows.resize(rows as usize, state.row_spacing);
                Ok(Some(TableProperty::Rows))
            })?;
        }
        if columns as usize != self.0.state.borrow().columns.len() {
            self.edit(false, |state| {
                state.columns.resize(columns as usize, state.column_spacing);
                Ok(Some(TableProperty::Columns))
            })?;
        }
        Ok(())
    }

    pub fn set_homogeneous(&self, homogeneous: bool) -> Result<(), TableError> {
        self.edit(true, |state| {
            if state.homogeneous == homogeneous {
                return Ok(None);
            }
            state.homogeneous = homogeneous;
            Ok(Some(TableProperty::Homogeneous))
        })
    }

    pub fn set_row_spacing(&self, row: u32, spacing: u16) -> Result<(), TableError> {
        self.edit(true, |state| {
            *state
                .rows
                .get_mut(row as usize)
                .ok_or(TableError::InvalidValue)? = spacing;
            Ok(None)
        })
    }

    pub fn set_col_spacing(&self, column: u32, spacing: u16) -> Result<(), TableError> {
        self.edit(true, |state| {
            *state
                .columns
                .get_mut(column as usize)
                .ok_or(TableError::InvalidValue)? = spacing;
            Ok(None)
        })
    }

    pub fn set_row_spacings(&self, spacing: u16) -> Result<(), TableError> {
        self.edit(true, |state| {
            state.row_spacing = spacing;
            state.rows.fill(spacing);
            Ok(Some(TableProperty::RowSpacing))
        })
    }

    pub fn set_col_spacings(&self, spacing: u16) -> Result<(), TableError> {
        self.edit(true, |state| {
            state.column_spacing = spacing;
            state.columns.fill(spacing);
            Ok(Some(TableProperty::ColumnSpacing))
        })
    }

    fn value(state: &TableState, property: TableProperty) -> TableValue {
        match property {
            TableProperty::Rows => TableValue::Count(state.rows.len() as u32),
            TableProperty::Columns => TableValue::Count(state.columns.len() as u32),
            TableProperty::RowSpacing => TableValue::Spacing(state.row_spacing),
            TableProperty::ColumnSpacing => TableValue::Spacing(state.column_spacing),
            TableProperty::Homogeneous => TableValue::Bool(state.homogeneous),
        }
    }

    pub fn property(&self, property: TableProperty) -> TableValue {
        Self::value(&self.0.state.borrow(), property)
    }

    pub fn set_property(
        &self,
        property: TableProperty,
        value: TableValue,
    ) -> Result<(), TableError> {
        self.widget().ensure_live()?;
        // GtkTable's properties lack G_PARAM_EXPLICIT_NOTIFY: g_object_set notifies the written
        // name even when nothing changed, merged with the setter's notifications.
        let freeze = self.widget().freeze_notify();
        let result = self.write_property(property, value);
        if result.is_ok() {
            self.widget().notify_property(property.notify_name());
        }
        freeze.finish();
        result
    }

    fn write_property(&self, property: TableProperty, value: TableValue) -> Result<(), TableError> {
        match (property, value) {
            (TableProperty::Rows, TableValue::Count(rows)) => self.resize(rows, self.get_size().1),
            (TableProperty::Columns, TableValue::Count(columns)) => {
                self.resize(self.get_size().0, columns)
            }
            (TableProperty::RowSpacing, TableValue::Spacing(spacing)) => {
                self.set_row_spacings(spacing)
            }
            (TableProperty::ColumnSpacing, TableValue::Spacing(spacing)) => {
                self.set_col_spacings(spacing)
            }
            (TableProperty::Homogeneous, TableValue::Bool(value)) => self.set_homogeneous(value),
            _ => Err(TableError::InvalidValue),
        }
    }

    /// Attaches over [left, right) x [top, bottom), growing the table to cover the cells.
    pub fn attach(
        &self,
        object: OwnedWidget,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
        packing: TablePacking,
    ) -> Result<GridChildId, TableError> {
        let widget = object.widget_state();
        widget.ensure_live()?;
        if widget.has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        if left >= right || top >= bottom || right > MAX_TABLE_TRACKS || bottom > MAX_TABLE_TRACKS {
            return Err(TableError::InvalidValue);
        }
        let (rows, columns) = self.get_size();
        if right >= columns {
            self.resize(rows, right)?;
        }
        let (rows, columns) = self.get_size();
        if bottom >= rows {
            self.resize(bottom, columns)?;
        }
        let attachment = GridAttachment::new(left as i32, top as i32, right - left, bottom - top)?;
        Ok(self
            .0
            .grid
            .attach_object_with_packing(object, attachment, |id| {
                self.0.state.borrow_mut().packing.insert(id, packing);
            })?)
    }

    pub fn attach_defaults(
        &self,
        object: OwnedWidget,
        left: u32,
        right: u32,
        top: u32,
        bottom: u32,
    ) -> Result<GridChildId, TableError> {
        self.attach(object, left, right, top, bottom, TablePacking::default())
    }

    pub fn remove(&self, id: GridChildId) -> Result<(), TableError> {
        self.0.grid.remove(id)?;
        self.0.state.borrow_mut().packing.remove(&id);
        Ok(())
    }

    pub fn connect_notify(&self, callback: impl Fn(&TableNotification) + 'static) -> HandlerId {
        let weak = Rc::downgrade(&self.0);
        self.widget()
            .connect_notify_details(TABLE_NOTIFY_DETAILS, move |event| {
                let (Some(owner), Some(property)) =
                    (weak.upgrade(), TableProperty::from_notify(event.name))
                else {
                    return;
                };
                let value = Self::value(&owner.state.borrow(), property);
                callback(&TableNotification { property, value });
            })
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.widget().disconnect_notify(id)
    }

    // Reads packing, class expansion and minimum sizes of every child once per layout pass.
    fn capture(&self) -> Result<TableCapture, TableError> {
        let state = self.0.state.borrow().clone();
        let grid = self.0.grid.snapshot();
        let class_error = |_| TableError::WidgetClass;
        let mut children = Vec::with_capacity(grid.children.len());
        // Explicit packing short-circuits class expansion callbacks, as in GTK.
        for child in grid.children {
            let packing = state.packing.get(&child.id).copied().unwrap_or_default();
            let widget = &child.widget;
            let horizontal_expand = child.attachment.width() == 1
                && !packing.horizontal.expand
                && widget
                    .compute_expand(WidgetLayoutAxis::Horizontal)
                    .map_err(class_error)?;
            let vertical_expand = child.attachment.height() == 1
                && !packing.vertical.expand
                && widget
                    .compute_expand(WidgetLayoutAxis::Vertical)
                    .map_err(class_error)?;
            let visible = widget.is_visible() && !widget.is_destroyed();
            children.push(TableMeasuredChild {
                child,
                packing,
                width: 0,
                height: 0,
                visible,
                horizontal_expand,
                vertical_expand,
            });
        }
        for child in children.iter_mut().filter(|child| child.visible) {
            let (minimum, _) = child.child.widget.preferred_size().map_err(class_error)?;
            child.width = i64::from(minimum.width.max(0));
            child.height = i64::from(minimum.height.max(0));
        }
        Ok(TableCapture { state, children })
    }

    pub fn measure(&self) -> Result<crate::widget_layout::Requisition, TableError> {
        let capture = self.capture()?;
        let columns = table_tracks(&capture, true)?;
        let rows = table_tracks(&capture, false)?;
        Ok(crate::widget_layout::Requisition {
            width: table_extent(&columns, &capture.state.columns) as i32,
            height: table_extent(&rows, &capture.state.rows) as i32,
        })
    }

    pub fn allocate(&self, allocation: GdkRectangle) -> Result<(), TableError> {
        self.widget()
            .size_allocate(allocation)
            .map_err(|_| TableError::WidgetClass)
    }

    fn allocate_children(&self, allocation: GdkRectangle) -> Result<(), TableError> {
        if allocation.width < 0 || allocation.height < 0 {
            return Err(TableError::InvalidValue);
        }
        let capture = self.capture()?;
        let mut columns = table_tracks(&capture, true)?;
        let mut rows = table_tracks(&capture, false)?;
        table_allocate_tracks(&capture, true, &mut columns, i64::from(allocation.width));
        table_allocate_tracks(&capture, false, &mut rows, i64::from(allocation.height));
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let pixel = |value: i64| i32::try_from(value).map_err(|_| TableError::Overflow);
        for child in capture.children.iter().filter(|child| child.visible) {
            let attachment = child.child.attachment;
            let (x, width) = table_child_axis(
                &columns,
                &capture.state.columns,
                attachment.left() as usize,
                attachment.right() as usize,
                child.width,
                child.packing.horizontal.fill,
                child.packing.horizontal_padding,
            );
            let (y, height) = table_child_axis(
                &rows,
                &capture.state.rows,
                attachment.top() as usize,
                attachment.bottom() as usize,
                child.height,
                child.packing.vertical.fill,
                child.packing.vertical_padding,
            );
            let x = if rtl {
                i64::from(allocation.width) - x - width
            } else {
                x
            };
            let rectangle = GdkRectangle {
                x: pixel(i64::from(allocation.x) + x)?,
                y: pixel(i64::from(allocation.y) + y)?,
                width: pixel(width)?,
                height: pixel(height)?,
            };
            child
                .child
                .widget
                .size_allocate(rectangle)
                .map_err(|_| TableError::WidgetClass)?;
        }
        Ok(())
    }
}

struct TableMeasuredChild {
    child: GridChildSnapshot,
    packing: TablePacking,
    width: i64,
    height: i64,
    visible: bool,
    horizontal_expand: bool,
    vertical_expand: bool,
}

struct TableCapture {
    state: TableState,
    children: Vec<TableMeasuredChild>,
}

#[derive(Clone, Copy, Default)]
struct TableTrack {
    request: i64,
    allocation: i64,
    expand: bool,
    shrink: bool,
    empty: bool,
    need_expand: bool,
    need_shrink: bool,
}

fn table_child_config(
    child: &TableMeasuredChild,
    horizontal: bool,
) -> (usize, usize, TableAttachOptions, i64, bool) {
    let attachment = child.child.attachment;
    if horizontal {
        (
            attachment.left() as usize,
            attachment.right() as usize,
            child.packing.horizontal,
            child.width + i64::from(child.packing.horizontal_padding) * 2,
            child.horizontal_expand,
        )
    } else {
        (
            attachment.top() as usize,
            attachment.bottom() as usize,
            child.packing.vertical,
            child.height + i64::from(child.packing.vertical_padding) * 2,
            child.vertical_expand,
        )
    }
}

fn table_tracks(capture: &TableCapture, horizontal: bool) -> Result<Vec<TableTrack>, TableError> {
    let spacing = if horizontal {
        &capture.state.columns
    } else {
        &capture.state.rows
    };
    let mut tracks = vec![TableTrack::default(); spacing.len()];
    for child in &capture.children {
        let (start, end, options, request, computed_expand) = table_child_config(child, horizontal);
        if end > tracks.len() {
            return Err(TableError::InvalidValue);
        }
        if end - start == 1 {
            tracks[start].expand |= options.expand || computed_expand;
            if child.visible {
                tracks[start].request = tracks[start].request.max(request);
            }
        }
    }
    if capture.state.homogeneous {
        table_equalize(&mut tracks);
    }
    for child in &capture.children {
        if !child.visible {
            continue;
        }
        let (start, end, _, request, _) = table_child_config(child, horizontal);
        if end - start < 2 {
            continue;
        }
        let extent = table_extent(&tracks[start..end], &spacing[start..end]);
        let mut deficit = request.saturating_sub(extent).max(0);
        let count = tracks[start..end]
            .iter()
            .filter(|track| track.expand)
            .count();
        let force = count == 0;
        let mut remaining = if force { end - start } else { count };
        for track in &mut tracks[start..end] {
            if force || track.expand {
                let extra = deficit / remaining as i64;
                track.request += extra;
                deficit -= extra;
                remaining -= 1;
            }
        }
    }
    if capture.state.homogeneous {
        table_equalize(&mut tracks);
    }
    if table_extent(&tracks, spacing) > i64::from(i32::MAX) {
        return Err(TableError::Overflow);
    }
    Ok(tracks)
}

fn table_equalize(tracks: &mut [TableTrack]) {
    let largest = tracks.iter().map(|track| track.request).max().unwrap_or(0);
    for track in tracks {
        track.request = largest;
    }
}

fn table_extent(tracks: &[TableTrack], spacing: &[u16]) -> i64 {
    tracks.iter().map(|track| track.request).sum::<i64>()
        + spacing
            .iter()
            .take(spacing.len().saturating_sub(1))
            .map(|value| i64::from(*value))
            .sum::<i64>()
}

fn table_allocate_tracks(
    capture: &TableCapture,
    horizontal: bool,
    tracks: &mut [TableTrack],
    available: i64,
) {
    let spacing = if horizontal {
        &capture.state.columns
    } else {
        &capture.state.rows
    };
    for track in tracks.iter_mut() {
        track.allocation = track.request;
        track.expand = false;
        track.shrink = true;
        track.empty = true;
        track.need_expand = false;
        track.need_shrink = true;
    }
    for child in &capture.children {
        if !child.visible {
            continue;
        }
        let (start, end, options, _, computed_expand) = table_child_config(child, horizontal);
        if end - start == 1 {
            tracks[start].expand |= options.expand || computed_expand;
            tracks[start].shrink &= options.shrink;
            tracks[start].empty = false;
        }
    }
    for child in &capture.children {
        if !child.visible {
            continue;
        }
        let (start, end, options, _, _) = table_child_config(child, horizontal);
        if end - start < 2 {
            continue;
        }
        let slice = &mut tracks[start..end];
        let expand = options.expand && !slice.iter().any(|track| track.expand);
        let no_shrink = !options.shrink && slice.iter().all(|track| track.shrink);
        for track in slice {
            track.empty = false;
            track.need_expand |= expand;
            track.need_shrink &= !no_shrink;
        }
    }
    for track in tracks.iter_mut() {
        if track.empty {
            track.expand = false;
            track.shrink = false;
        } else {
            track.expand |= track.need_expand;
            track.shrink &= track.need_shrink;
        }
    }
    if capture.state.homogeneous {
        if capture.children.is_empty() || tracks.iter().any(|track| track.expand) {
            let mut remaining = available
                - spacing
                    .iter()
                    .take(spacing.len() - 1)
                    .map(|value| i64::from(*value))
                    .sum::<i64>();
            let mut count = tracks.len();
            for track in tracks.iter_mut() {
                let extra = remaining / count as i64;
                track.allocation = extra.max(1);
                remaining -= extra;
                count -= 1;
            }
        }
        return;
    }
    let requested = table_extent(tracks, spacing);
    let mut extra = available - requested;
    if extra > 0 {
        let mut count = tracks.iter().filter(|track| track.expand).count();
        for track in tracks.iter_mut() {
            if track.expand {
                let amount = extra / count as i64;
                track.allocation += amount;
                extra -= amount;
                count -= 1;
            }
        }
    } else {
        let mut deficit = -extra;
        let mut total = tracks.iter().filter(|track| track.shrink).count();
        while deficit > 0 && total != 0 {
            let mut remaining = total;
            for track in tracks.iter_mut() {
                if track.shrink {
                    let previous = track.allocation;
                    track.allocation = (track.allocation - deficit / remaining as i64).max(1);
                    deficit -= previous - track.allocation;
                    remaining -= 1;
                    if track.allocation < 2 {
                        total -= 1;
                        track.shrink = false;
                    }
                }
            }
        }
    }
}

fn table_child_axis(
    tracks: &[TableTrack],
    spacing: &[u16],
    start: usize,
    end: usize,
    request: i64,
    fill: bool,
    padding: u16,
) -> (i64, i64) {
    let origin = tracks[..start]
        .iter()
        .map(|track| track.allocation)
        .sum::<i64>()
        + spacing[..start]
            .iter()
            .map(|value| i64::from(*value))
            .sum::<i64>();
    let extent = tracks[start..end]
        .iter()
        .map(|track| track.allocation)
        .sum::<i64>()
        + spacing[start..end - 1]
            .iter()
            .map(|value| i64::from(*value))
            .sum::<i64>();
    let size = if fill {
        (extent - i64::from(padding) * 2).max(1)
    } else {
        request
    };
    (origin + (extent - size) / 2, size)
}
