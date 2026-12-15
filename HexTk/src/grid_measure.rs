//! Module: hex_toolkit.grid_measure
//! Purpose: Orchestrate contextual grid requests through explicit Rust measurement.
//! Created: 2026-10-05
//! Architecture: Grid owns attachments, WidgetState base policy and GridLayout tracks.
//! Providers run outside borrows; each operation caches child results by query.
//! Behavioral provenance: GTK 3.24.52 gtkgrid.c, gtkcontainer.c, gtksizerequest.c
//! and gtkwidget.c, GTK team, LGPL-2.0-or-later; independent Rust translation.
//! No CSS gadget, font engine, size groups, native widget class, persistent request
//! cache or outer widget size-allocation virtual dispatch is implemented here.

use crate::geometry::PixelRect;
use crate::grid::{Grid, GridAxis, GridChildId, GridSnapshot};
use crate::grid_layout::{
    GridAllocation, GridChildBaselines, GridChildRequest, GridLayout, GridLayoutDirection,
    GridLayoutError, GridMeasurement, GridRequestedSize, GridTrackAllocation,
};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::widget::{WidgetError, WidgetState};
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines,
    WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError, WidgetLayoutProperties,
};
use std::collections::BTreeMap;
use std::fmt;

/// Shared child request mode, retained under the grid API's established name.
pub use crate::widget_layout::WidgetRequestMode as GridRequestMode;

/// Child capabilities: exactly one entry per attachment, including invisible children.
/// GTK container request-mode voting includes these children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChildMeasureSpec {
    pub id: GridChildId,
    pub mode: GridRequestMode,
    /// Caller-computed automatic/subtree horizontal expansion, before local override.
    pub horizontal_expand: bool,
    pub vertical_expand: bool,
    /// Already-resolved child direction for margin/alignment constraint adjustment.
    pub direction: WidgetLayoutDirection,
}

/// One measurement query at the child virtual-measurement boundary; the optional constraint is
/// a content extent after margin/alignment removal. Return sizes before base adjustment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridMeasureQuery {
    pub id: GridChildId,
    /// Columns query width; Rows query height and optional paired baselines.
    pub axis: GridAxis,
    pub mode: GridRequestMode,
    pub for_size: Option<u32>,
}

/// Valid child content request returned by the caller, before shared widget policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridChildMeasurement {
    pub size: RequestedSize,
    /// Optional vertical baselines relative to the content height; horizontal results and
    /// non-baseline-aligned children discard these.
    pub baselines: Option<GridChildBaselines>,
}

#[derive(Debug)]
pub enum GridMeasureError {
    Widget(WidgetError),
    Layout(GridLayoutError),
    WidgetLayout(WidgetLayoutError),
    /// A measurement cannot be represented as a valid child request.
    ChildRequest(LayoutError),
    DuplicateChild,
    MissingChild,
    UnknownChild,
    /// A negative span violates GTK's constrained-query precondition. Vertical
    /// height queries retain GTK's special minus-one unconstrained width sentinel.
    NegativeConstraint,
    UnsupportedBaseline,
    /// Signed logical integer arithmetic or geometry cannot be represented.
    ArithmeticOverflow,
    /// Application-owned measurement declined a query without fabricating a size.
    CallbackRejected(String),
    /// The grid structure or a child's policy changed since the capture (even transiently,
    /// even inside a provider); a guarded operation returns no result.
    Obsolete,
}

impl fmt::Display for GridMeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "grid measurement error: {self:?}")
    }
}

impl std::error::Error for GridMeasureError {}

impl From<WidgetError> for GridMeasureError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<GridLayoutError> for GridMeasureError {
    fn from(error: GridLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<WidgetLayoutError> for GridMeasureError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::WidgetLayout(error)
    }
}

impl From<LayoutError> for GridMeasureError {
    fn from(error: LayoutError) -> Self {
        Self::ChildRequest(error)
    }
}

/// Requested axis from an independent or source-derived contextual pass.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridAxisMeasurement {
    pub mode: GridRequestMode,
    pub axis: GridAxis,
    /// Raw minimum/natural sizes, preserving any grid-core natural/minimum reversal.
    pub size: GridRequestedSize,
    /// Minimum-height baseline, absent for a width measurement.
    pub minimum_baseline: Option<u32>,
    pub natural_baseline: Option<u32>,
}

/// Contextual requests and grid rectangles before outer widget allocation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GridMeasuredAllocation {
    /// Aggregate mode used to choose the independent axis first.
    pub mode: GridRequestMode,
    /// Final static track measurement after the dependent pass.
    pub measurement: GridMeasurement,
    pub requests: Vec<GridChildRequest>,
    /// Grid-assigned rectangles, possibly outside undersized parent bounds.
    pub allocation: GridAllocation,
}

struct CapturedChild {
    spec: GridChildMeasureSpec,
    properties: WidgetLayoutProperties,
    participates: bool,
}

/// Grid structure, child capabilities and base layout policy for one measurement or
/// allocation; providers run outside borrows, hidden owners' children are still measured.
pub struct GridMeasureContext {
    snapshot: GridSnapshot,
    children: Vec<CapturedChild>,
    mode: GridRequestMode,
    direction: GridLayoutDirection,
    watch: GridWatch,
}

// Dirty latch installed at capture: grid structure changes and any child or grid widget
// change, destruction or reparent latch it; the grid itself is only held weakly.
struct GridWatch {
    grid: crate::grid::WeakGrid,
    handler: Option<crate::signal::HandlerId>,
    latch: crate::widget_object::WidgetChangeLatch,
}

impl Drop for GridWatch {
    fn drop(&mut self) {
        if let (Some(grid), Some(handler)) = (self.grid.upgrade(), self.handler) {
            grid.disconnect_changed(handler);
        }
    }
}

impl GridMeasureContext {
    /// Children vote by advertised mode even when hidden (WFH needs a strict majority).
    pub fn new(
        grid: &Grid,
        specs: &[GridChildMeasureSpec],
        direction: GridLayoutDirection,
    ) -> Result<Self, GridMeasureError> {
        let snapshot = grid.snapshot();
        let mut capabilities = BTreeMap::new();
        for spec in specs {
            if capabilities.insert(spec.id, *spec).is_some() {
                return Err(GridMeasureError::DuplicateChild);
            }
        }
        let mut children = Vec::with_capacity(snapshot.children.len());
        let (mut hfw, mut wfh) = (0usize, 0usize);
        for child in &snapshot.children {
            let spec = capabilities
                .remove(&child.id)
                .ok_or(GridMeasureError::MissingChild)?;
            match spec.mode {
                GridRequestMode::HeightForWidth => hfw += 1,
                GridRequestMode::WidthForHeight => wfh += 1,
                GridRequestMode::ConstantSize => {}
            }
            children.push(CapturedChild {
                spec,
                properties: child.widget.layout_properties(),
                participates: child.widget.is_visible() && !child.widget.is_destroyed(),
            });
        }
        if !capabilities.is_empty() {
            return Err(GridMeasureError::UnknownChild);
        }
        let mode = if hfw == 0 && wfh == 0 {
            GridRequestMode::ConstantSize
        } else if wfh > hfw {
            GridRequestMode::WidthForHeight
        } else {
            GridRequestMode::HeightForWidth
        };
        let mut latch = crate::widget_object::WidgetChangeLatch::new();
        latch.watch(&grid.widget());
        for child in &snapshot.children {
            latch.watch(&child.widget);
        }
        let flag = latch.flag();
        let handler = grid.connect_changed(move |_| flag.set(true));
        Ok(Self {
            snapshot,
            children,
            mode,
            direction,
            watch: GridWatch {
                grid: grid.downgrade(),
                handler: Some(handler),
                latch,
            },
        })
    }

    /// True once the grid or a captured child changed after this capture, even if the change
    /// was reverted.
    pub fn is_obsolete(&self) -> bool {
        self.watch.latch.is_latched() || self.watch.grid.upgrade().is_none()
    }

    /// measure, refused before and after its providers if the capture is obsolete.
    pub fn measure_current(
        &self,
        axis: GridAxis,
        for_size: Option<u32>,
        allocated_baseline: Option<u32>,
        callback: &mut impl FnMut(&GridMeasureQuery) -> Result<GridChildMeasurement, GridMeasureError>,
    ) -> Result<GridAxisMeasurement, GridMeasureError> {
        self.admit()?;
        let measurement = self.measure(axis, for_size, allocated_baseline, callback)?;
        self.admit()?;
        Ok(measurement)
    }

    /// allocate under the same guard.
    pub fn allocate_current(
        &self,
        bounds: PixelRect,
        baseline: Option<u32>,
        callback: &mut impl FnMut(&GridMeasureQuery) -> Result<GridChildMeasurement, GridMeasureError>,
    ) -> Result<GridMeasuredAllocation, GridMeasureError> {
        self.admit()?;
        let allocation = self.allocate(bounds, baseline, callback)?;
        self.admit()?;
        Ok(allocation)
    }

    fn admit(&self) -> Result<(), GridMeasureError> {
        if self.is_obsolete() {
            Err(GridMeasureError::Obsolete)
        } else {
            Ok(())
        }
    }

    pub(crate) fn child_widget(&self, id: GridChildId) -> Result<WidgetState, GridMeasureError> {
        self.snapshot
            .children
            .iter()
            .find(|child| child.id == id)
            .map(|child| child.widget.clone())
            .ok_or(GridMeasureError::UnknownChild)
    }

    pub const fn request_mode(&self) -> GridRequestMode {
        self.mode
    }

    /// Measures via GTK's mode-dependent pipeline: a dependent-axis query first measures the
    /// opposite axis at least at its minimum (None uses it). Callback errors return no result.
    pub fn measure(
        &self,
        axis: GridAxis,
        for_size: Option<u32>,
        allocated_baseline: Option<u32>,
        callback: &mut impl FnMut(&GridMeasureQuery) -> Result<GridChildMeasurement, GridMeasureError>,
    ) -> Result<GridAxisMeasurement, GridMeasureError> {
        validate_extent(for_size)?;
        validate_extent(allocated_baseline)?;
        let mut operation = Operation::new(self, callback)?;
        let dependent = matches!(
            (self.mode, axis),
            (GridRequestMode::HeightForWidth, GridAxis::Rows)
                | (GridRequestMode::WidthForHeight, GridAxis::Columns)
        );
        if dependent {
            let opposite = opposite_axis(axis);
            operation.run_pass(opposite, None)?;
            let partial = operation.layout()?;
            let minimum = axis_request(partial.measurement(), opposite).minimum();
            let extent = for_size.unwrap_or(0).max(minimum);
            let allocation = partial.allocate_with_baseline(
                axis_bounds(opposite, extent)?,
                self.direction,
                allocated_baseline,
            )?;
            let constraints = operation.constraints(opposite, &allocation)?;
            operation.run_pass(axis, Some(&constraints))?;
        } else {
            operation.run_pass(axis, None)?;
        }
        let measurement = operation.layout()?.measurement();
        let rows = axis == GridAxis::Rows;
        Ok(GridAxisMeasurement {
            mode: self.mode,
            axis,
            size: axis_request(measurement, axis),
            minimum_baseline: measurement.minimum_baseline.filter(|_| rows),
            natural_baseline: measurement.natural_baseline.filter(|_| rows),
        })
    }

    /// Measures the first axis, allocates it at the parent extent, then measures the dependent
    /// axis against raw child spans; parent size is not raised to its minimum.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        baseline: Option<u32>,
        callback: &mut impl FnMut(&GridMeasureQuery) -> Result<GridChildMeasurement, GridMeasureError>,
    ) -> Result<GridMeasuredAllocation, GridMeasureError> {
        validate_extent(Some(bounds.width()))?;
        validate_extent(Some(bounds.height()))?;
        validate_extent(baseline)?;
        let first = if self.mode == GridRequestMode::WidthForHeight {
            GridAxis::Rows
        } else {
            GridAxis::Columns
        };
        let mut operation = Operation::new(self, callback)?;
        operation.run_pass(first, None)?;
        let extent = if first == GridAxis::Columns {
            bounds.width()
        } else {
            bounds.height()
        };
        let allocation = operation.layout()?.allocate_with_baseline(
            axis_bounds(first, extent)?,
            self.direction,
            baseline,
        )?;
        let constraints = operation.constraints(first, &allocation)?;
        operation.run_pass(opposite_axis(first), Some(&constraints))?;
        let layout = operation.layout()?;
        let allocation = layout.allocate_with_baseline(bounds, self.direction, baseline)?;
        Ok(GridMeasuredAllocation {
            mode: self.mode,
            measurement: layout.measurement(),
            requests: operation.requests,
            allocation,
        })
    }

    fn empty_requests(&self) -> Result<Vec<GridChildRequest>, GridMeasureError> {
        let zero = RequestedSize::new(0, 0)?;
        let expand = |child: &CapturedChild, axis, computed| {
            child.participates && child.properties.expansion(axis).resolve(computed)
        };
        Ok(self
            .children
            .iter()
            .map(|child| GridChildRequest {
                id: child.spec.id,
                width: zero,
                height: zero,
                baselines: None,
                horizontal_expand: expand(
                    child,
                    WidgetLayoutAxis::Horizontal,
                    child.spec.horizontal_expand,
                ),
                vertical_expand: expand(
                    child,
                    WidgetLayoutAxis::Vertical,
                    child.spec.vertical_expand,
                ),
            })
            .collect())
    }
}

struct Operation<'a, F> {
    context: &'a GridMeasureContext,
    callback: &'a mut F,
    cache: BTreeMap<(GridChildId, bool, Option<u32>), GridChildMeasurement>,
    requests: Vec<GridChildRequest>,
}

impl<'a, F> Operation<'a, F>
where
    F: FnMut(&GridMeasureQuery) -> Result<GridChildMeasurement, GridMeasureError>,
{
    fn new(context: &'a GridMeasureContext, callback: &'a mut F) -> Result<Self, GridMeasureError> {
        Ok(Self {
            context,
            callback,
            cache: BTreeMap::new(),
            requests: context.empty_requests()?,
        })
    }

    fn layout(&self) -> Result<GridLayout, GridMeasureError> {
        Ok(GridLayout::new(&self.context.snapshot, &self.requests)?)
    }

    fn run_pass(
        &mut self,
        axis: GridAxis,
        constraints: Option<&[Option<u32>]>,
    ) -> Result<(), GridMeasureError> {
        // GTK requests nonspanning children first, then spanning children, in each
        // group's attachment order. Homogeneous track passes are owned by GridLayout.
        for nonspanning in [true, false] {
            for index in 0..self.context.children.len() {
                if !self.context.children[index].participates {
                    continue;
                }
                let attachment = self.context.snapshot.children[index].attachment;
                let span = if axis == GridAxis::Columns {
                    attachment.width()
                } else {
                    attachment.height()
                };
                if (span == 1) != nonspanning {
                    continue;
                }
                let for_size = constraints.and_then(|values| values[index]);
                let measurement = self.query(index, axis, for_size)?;
                match axis {
                    GridAxis::Columns => self.requests[index].width = measurement.size,
                    GridAxis::Rows => {
                        self.requests[index].height = measurement.size;
                        self.requests[index].baselines = measurement.baselines;
                    }
                }
            }
        }
        Ok(())
    }

    fn query(
        &mut self,
        index: usize,
        axis: GridAxis,
        for_size: Option<u32>,
    ) -> Result<GridChildMeasurement, GridMeasureError> {
        let child = &self.context.children[index];
        let spec = child.spec;
        let properties = child.properties;
        let for_size = for_size.filter(|_| spec.mode != GridRequestMode::ConstantSize);
        let key = (spec.id, axis == GridAxis::Rows, for_size);
        if let Some(measurement) = self.cache.get(&key) {
            return Ok(*measurement);
        }
        let content_constraint = if let Some(extent) = for_size {
            let opposite = opposite_axis(axis);
            let request = self.query(index, opposite, None)?.size;
            let allocation = properties.adjust_size_allocation(
                widget_axis(opposite),
                spec.direction,
                WidgetAxisAllocation {
                    request: WidgetAxisSize {
                        minimum: request.minimum() as i32,
                        natural: request.natural() as i32,
                    },
                    position: 0,
                    size: extent as i32,
                },
            )?;
            let content = allocation.size.max(allocation.request.minimum);
            Some(u32::try_from(content).map_err(|_| GridMeasureError::NegativeConstraint)?)
        } else {
            None
        };
        let raw = (self.callback)(&GridMeasureQuery {
            id: spec.id,
            axis,
            mode: spec.mode,
            for_size: content_constraint,
        })?;
        let raw_size = WidgetAxisSize {
            minimum: raw.size.minimum() as i32,
            natural: raw.size.natural() as i32,
        };
        let adjusted = properties.adjust_size_request(widget_axis(axis), raw_size)?;
        // GTK's outer query ignores base adjustments that decrease requests. In
        // particular, negative margins must not silently reduce preferred sizes.
        let adjusted = if adjusted.minimum < raw_size.minimum
            || adjusted.natural < raw_size.natural
            || adjusted.minimum > adjusted.natural
        {
            raw_size
        } else {
            adjusted
        };
        let size = RequestedSize::new(
            u32::try_from(adjusted.minimum).map_err(|_| GridMeasureError::ArithmeticOverflow)?,
            u32::try_from(adjusted.natural).map_err(|_| GridMeasureError::ArithmeticOverflow)?,
        )?;
        let baselines = adjust_baselines(axis, properties, raw.baselines, raw.size, size)?;
        let measurement = GridChildMeasurement { size, baselines };
        self.cache.insert(key, measurement);
        Ok(measurement)
    }

    fn constraints(
        &self,
        axis: GridAxis,
        allocation: &GridAllocation,
    ) -> Result<Vec<Option<u32>>, GridMeasureError> {
        let (tracks, spacing) = if axis == GridAxis::Columns {
            (&allocation.columns, self.context.snapshot.column_spacing)
        } else {
            (&allocation.rows, self.context.snapshot.row_spacing)
        };
        let mut result = vec![None; self.context.children.len()];
        for (index, child) in self.context.children.iter().enumerate() {
            if !child.participates {
                continue;
            }
            let attachment = self.context.snapshot.children[index].attachment;
            let (position, span) = if axis == GridAxis::Columns {
                (attachment.left(), attachment.width())
            } else {
                (attachment.top(), attachment.height())
            };
            let extent = raw_span_extent(tracks, position, span, spacing)?;
            // Height-and-baseline-for-width accepts -1 as a noncontextual query;
            // width-for-height has no corresponding negative-size sentinel.
            if extent != i64::from(NO_WIDGET_BASELINE) || opposite_axis(axis) != GridAxis::Rows {
                result[index] =
                    Some(u32::try_from(extent).map_err(|_| GridMeasureError::NegativeConstraint)?);
            }
        }
        Ok(result)
    }
}

fn adjust_baselines(
    axis: GridAxis,
    properties: WidgetLayoutProperties,
    baselines: Option<GridChildBaselines>,
    raw: RequestedSize,
    adjusted: RequestedSize,
) -> Result<Option<GridChildBaselines>, GridMeasureError> {
    if axis != GridAxis::Rows
        || properties.vertical_alignment_with_baseline() != WidgetAlignment::Baseline
    {
        return Ok(None);
    }
    let Some(baselines) = baselines else {
        return Ok(None);
    };
    if baselines.minimum > raw.minimum() || baselines.natural > raw.natural() {
        return Err(GridMeasureError::UnsupportedBaseline);
    }
    let baselines = properties.adjust_baseline_request(WidgetBaselines {
        minimum: baselines.minimum as i32,
        natural: baselines.natural as i32,
    })?;
    if baselines.minimum == NO_WIDGET_BASELINE && baselines.natural == NO_WIDGET_BASELINE {
        return Ok(None);
    }
    let minimum =
        u32::try_from(baselines.minimum).map_err(|_| GridMeasureError::UnsupportedBaseline)?;
    let natural =
        u32::try_from(baselines.natural).map_err(|_| GridMeasureError::UnsupportedBaseline)?;
    if minimum > adjusted.minimum() || natural > adjusted.natural() {
        return Err(GridMeasureError::UnsupportedBaseline);
    }
    Ok(Some(GridChildBaselines { minimum, natural }))
}

fn raw_span_extent(
    tracks: &[GridTrackAllocation],
    position: i32,
    span: u32,
    spacing: u32,
) -> Result<i64, GridMeasureError> {
    let start = tracks
        .first()
        .ok_or(GridMeasureError::ArithmeticOverflow)?
        .index;
    let first = usize::try_from(i64::from(position) - i64::from(start))
        .map_err(|_| GridMeasureError::ArithmeticOverflow)?;
    let last = first
        .checked_add(span as usize)
        .ok_or(GridMeasureError::ArithmeticOverflow)?;
    let tracks = tracks
        .get(first..last)
        .ok_or(GridMeasureError::ArithmeticOverflow)?;
    let mut extent = i64::from(span - 1) * i64::from(spacing);
    for track in tracks {
        extent += track.size;
    }
    if extent < i64::from(i32::MIN) || extent > i64::from(MAX_PIXEL_COUNT) {
        return Err(GridMeasureError::ArithmeticOverflow);
    }
    Ok(extent)
}

fn widget_axis(axis: GridAxis) -> WidgetLayoutAxis {
    match axis {
        GridAxis::Columns => WidgetLayoutAxis::Horizontal,
        GridAxis::Rows => WidgetLayoutAxis::Vertical,
    }
}

fn opposite_axis(axis: GridAxis) -> GridAxis {
    match axis {
        GridAxis::Columns => GridAxis::Rows,
        GridAxis::Rows => GridAxis::Columns,
    }
}

fn axis_request(measurement: GridMeasurement, axis: GridAxis) -> GridRequestedSize {
    match axis {
        GridAxis::Columns => measurement.width,
        GridAxis::Rows => measurement.height,
    }
}

fn axis_bounds(axis: GridAxis, extent: u32) -> Result<PixelRect, GridMeasureError> {
    let (width, height) = if axis == GridAxis::Columns {
        (extent, 0)
    } else {
        (0, extent)
    };
    PixelRect::new(0, 0, width, height).map_err(|_| GridMeasureError::ArithmeticOverflow)
}

fn validate_extent(extent: Option<u32>) -> Result<(), GridMeasureError> {
    if extent.is_some_and(|value| value > MAX_PIXEL_COUNT) {
        return Err(GridMeasureError::ArithmeticOverflow);
    }
    Ok(())
}
