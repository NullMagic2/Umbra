//! Module: hex_toolkit.widget_box_measure
//! Purpose: Orchestrate actual contextual Box requests and allocations.
//! Created: 2026-10-05
//! Architecture: WidgetBox owns the layout capture and signed slot planning; this module asks
//! a caller provider for child content requests outside box borrows and caches them per
//! operation. WidgetLayoutProperties applies counterpart margins/alignment/overrides; outer
//! owner CSS/class dispatch is external.
//! Behavioral provenance: GTK 3.24.52 gtkbox.c, gtkcontainer.c and
//! gtksizerequest.c, GTK team, LGPL-2.0-or-later; independent Rust translation.

#![deny(unsafe_code)]

use crate::box_layout::{BOX_PADDING_EDGES, BoxOrientation};
use crate::geometry::PixelRect;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::widget_box::{
    WidgetBox, WidgetBoxAllocation, WidgetBoxChildId, WidgetBoxChildRequest, WidgetBoxError,
    WidgetBoxLayoutCapture, WidgetBoxMeasurement, WidgetBoxPack, WidgetBoxSnapshot,
};
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines,
    WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use std::collections::BTreeMap;
use std::fmt;

/// One advertised capability per admission, including hidden children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxChildMeasureSpec {
    pub id: WidgetBoxChildId,
    pub mode: WidgetRequestMode,
    /// Resolved child direction for shared alignment/margin constraint adjustment.
    pub direction: WidgetLayoutDirection,
    /// Caller-computed automatic subtree expansion, before the base override.
    pub horizontal_expand: bool,
    pub vertical_expand: bool,
}

/// Application content query after shared counterpart adjustment/minimum clamping.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxMeasureQuery {
    pub id: WidgetBoxChildId,
    pub axis: WidgetLayoutAxis,
    pub mode: WidgetRequestMode,
    pub for_size: Option<u32>,
}

/// Caller content response before shared base request/baseline adjustments. Baselines are
/// paired content-height values, discarded for horizontal or non-baseline-aligned queries.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxChildMeasurement {
    pub size: RequestedSize,
    pub baselines: Option<WidgetBaselines>,
}

#[derive(Debug)]
pub enum WidgetBoxMeasureError {
    Box(WidgetBoxError),
    WidgetLayout(WidgetLayoutError),
    Request(LayoutError),
    DuplicateChild,
    /// An admitted child lacks its capability, including a hidden child.
    MissingChild,
    UnknownChild,
    /// An explicit counterpart extent is below symmetric owner insets.
    BelowOuterPadding,
    /// Baselines are negative, unpaired or outside matching adjusted heights.
    UnsupportedBaseline,
    /// Checked logical size or intermediate is outside the signed pixel domain.
    ArithmeticOverflow,
    CallbackRejected(String),
}

impl From<WidgetBoxError> for WidgetBoxMeasureError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<WidgetLayoutError> for WidgetBoxMeasureError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::WidgetLayout(error)
    }
}

impl From<LayoutError> for WidgetBoxMeasureError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl fmt::Display for WidgetBoxMeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "box contextual measurement error: {self:?}")
    }
}

impl std::error::Error for WidgetBoxMeasureError {}

/// Raw core request before the owner outer base adjustment, keeping natural below minimum
/// and paired baselines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBoxAxisMeasurement {
    pub size: WidgetAxisSize,
    pub baselines: Option<WidgetBaselines>,
}

type ProviderResult = Result<WidgetBoxChildMeasurement, WidgetBoxMeasureError>;

type Provider<'a> = dyn FnMut(&WidgetBoxMeasureQuery) -> ProviderResult + 'a;

/// Layout capture plus one spec per admission. Hidden child mode votes count and
/// height-for-width wins ties. A box change during measurement makes results obsolete.
pub struct WidgetBoxMeasureContext {
    capture: WidgetBoxLayoutCapture,
    specs: Vec<WidgetBoxChildMeasureSpec>,
    mode: WidgetRequestMode,
}

impl WidgetBoxMeasureContext {
    pub fn new(
        widget_box: &WidgetBox,
        specs: &[WidgetBoxChildMeasureSpec],
    ) -> Result<Self, WidgetBoxMeasureError> {
        let capture = widget_box.capture_layout()?;
        let mut supplied = BTreeMap::new();
        for spec in specs {
            if supplied.insert(spec.id, *spec).is_some() {
                return Err(WidgetBoxMeasureError::DuplicateChild);
            }
        }
        let ordered = capture
            .snapshot()
            .children
            .iter()
            .map(|child| {
                supplied
                    .remove(&child.id)
                    .ok_or(WidgetBoxMeasureError::MissingChild)
            })
            .collect::<Result<Vec<_>, _>>()?;
        if !supplied.is_empty() {
            return Err(WidgetBoxMeasureError::UnknownChild);
        }
        if capture.snapshot().spacing < 0 {
            return Err(WidgetBoxError::NegativeSpacingUnsupported.into());
        }
        let votes = |mode| ordered.iter().filter(|spec| spec.mode == mode).count();
        let hfw = votes(WidgetRequestMode::HeightForWidth);
        let wfh = votes(WidgetRequestMode::WidthForHeight);
        let mode = if hfw == 0 && wfh == 0 {
            WidgetRequestMode::ConstantSize
        } else if wfh > hfw {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        };
        Ok(Self {
            capture,
            specs: ordered,
            mode,
        })
    }

    pub fn snapshot(&self) -> &WidgetBoxSnapshot {
        self.capture.snapshot()
    }

    pub fn request_mode(&self) -> WidgetRequestMode {
        self.mode
    }

    pub(crate) fn set_native_direction(&mut self, direction: WidgetLayoutDirection) {
        self.capture.set_native_direction(direction);
    }

    pub fn check_current(&self) -> Result<(), WidgetBoxMeasureError> {
        Ok(self.capture.check_current()?)
    }

    /// Source box-core query; the counterpart includes symmetric outer_padding. Constrained
    /// cross-axis queries plan main slots first and treat a center as an ordinary child (GTK).
    pub fn measure_axis(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        outer_padding: u32,
        provider: &mut Provider<'_>,
    ) -> Result<WidgetBoxAxisMeasurement, WidgetBoxMeasureError> {
        validate_extent(for_size)?;
        let counterpart = for_size
            .map(|extent| interior_extent(extent, outer_padding))
            .transpose()?;
        let mut operation = Operation::new(self, provider);
        let main = main_axis(self.snapshot().orientation);
        let mut requests = operation.blank_requests()?;
        if axis == main || counterpart.is_none() {
            for index in self.visible_indices() {
                let measured = operation.query(index, axis, counterpart)?;
                assign_axis(&mut requests[index], axis, measured, axis != main);
            }
        } else {
            for index in self.visible_indices() {
                let measured = operation.query(index, main, None)?;
                assign_axis(&mut requests[index], main, measured, false);
            }
            let extent = for_size.unwrap_or_default();
            // Narrow requests keep raw signed slots; undersized rectangles are never committed.
            let plan = self.capture.main_plan(&requests, extent, outer_padding)?;
            for index in self.packing_indices() {
                let measured =
                    operation.query(index, axis, Some(self.slot_extent(&plan, index)?))?;
                assign_axis(&mut requests[index], axis, measured, true);
            }
        }
        // Aggregate only the queried dimension, so an unrelated natural sum cannot reject
        // a valid opposing-axis request.
        let zero = RequestedSize::new(0, 0)?;
        for request in &mut requests {
            match axis {
                WidgetLayoutAxis::Horizontal => {
                    request.vertical = zero;
                    request.baselines = None;
                }
                WidgetLayoutAxis::Vertical => request.horizontal = zero,
            }
        }
        let measured = if for_size.is_some() {
            self.capture.measure_ordinary(&requests, outer_padding)?
        } else {
            self.capture.measure(&requests, outer_padding)?
        };
        self.check_current()?;
        Ok(axis_measurement(measured, axis))
    }

    /// Measure main requests for the parent cross interior, derive final extents with the
    /// allocation planner, then commit. Undersized/outside rectangles reject.
    pub fn allocate(
        &self,
        rectangle: PixelRect,
        outer_padding: u32,
        parent_baseline: Option<i32>,
        provider: &mut Provider<'_>,
    ) -> Result<WidgetBoxAllocation, WidgetBoxMeasureError> {
        validate_extent(Some(rectangle.width()))?;
        validate_extent(Some(rectangle.height()))?;
        if parent_baseline.is_some_and(|baseline| baseline < 0) {
            return Err(WidgetBoxError::InvalidBaseline.into());
        }
        let main = main_axis(self.snapshot().orientation);
        let cross = opposite_axis(main);
        let (main_extent, cross_extent) = match main {
            WidgetLayoutAxis::Horizontal => (rectangle.width(), rectangle.height()),
            WidgetLayoutAxis::Vertical => (rectangle.height(), rectangle.width()),
        };
        let cross_interior = interior_extent(cross_extent, outer_padding)?;
        let mut operation = Operation::new(self, provider);
        let mut requests = operation.blank_requests()?;
        for index in self.visible_indices() {
            let measured = operation.query(index, main, Some(cross_interior))?;
            assign_axis(&mut requests[index], main, measured, false);
        }
        let plan = self
            .capture
            .allocation_plan(&requests, main_extent, outer_padding)?;
        let snapshot = self.snapshot();
        let center = snapshot
            .center
            .and_then(|center| {
                snapshot
                    .children
                    .iter()
                    .position(|child| child.id == center)
            })
            .filter(|index| snapshot.children[*index].visible);
        let packing_order = self.packing_indices();
        // GTK queries baseline-aligned side children of a horizontal box first.
        if main == WidgetLayoutAxis::Horizontal {
            for &index in &packing_order {
                let layout = snapshot.children[index].layout;
                if Some(index) == center
                    || layout.vertical_alignment_with_baseline() != WidgetAlignment::Baseline
                {
                    continue;
                }
                let measured =
                    operation.query(index, cross, Some(self.slot_extent(&plan, index)?))?;
                assign_axis(&mut requests[index], cross, measured, true);
            }
        }
        let counterpart_order = packing_order
            .into_iter()
            .filter(|index| Some(*index) != center)
            .chain(center);
        for index in counterpart_order {
            let measured = operation.query(index, cross, Some(self.slot_extent(&plan, index)?))?;
            assign_axis(&mut requests[index], cross, measured, true);
        }
        Ok(self
            .capture
            .allocate(&requests, rectangle, outer_padding, parent_baseline)?)
    }

    fn slot_extent(
        &self,
        plan: &crate::widget_box::WidgetBoxMainPlan,
        index: usize,
    ) -> Result<u32, WidgetBoxMeasureError> {
        plan.slots
            .iter()
            .find(|slot| slot.id == self.specs[index].id)
            .map(|slot| slot.content_extent)
            .ok_or(WidgetBoxMeasureError::MissingChild)
    }

    fn visible_indices(&self) -> Vec<usize> {
        self.snapshot()
            .children
            .iter()
            .enumerate()
            .filter_map(|(index, child)| child.visible.then_some(index))
            .collect()
    }

    fn packing_indices(&self) -> Vec<usize> {
        let mut indices = Vec::new();
        for pack in [WidgetBoxPack::Start, WidgetBoxPack::End] {
            indices.extend(self.snapshot().children.iter().enumerate().filter_map(
                |(index, child)| (child.visible && child.packing.pack == pack).then_some(index),
            ));
        }
        indices
    }
}

/// One measurement pass; repeated child queries are answered from its cache.
struct Operation<'a, 'p> {
    context: &'a WidgetBoxMeasureContext,
    provider: &'a mut Provider<'p>,
    cache: BTreeMap<(WidgetBoxChildId, bool, Option<u32>), WidgetBoxChildMeasurement>,
}

impl<'a, 'p> Operation<'a, 'p> {
    fn new(context: &'a WidgetBoxMeasureContext, provider: &'a mut Provider<'p>) -> Self {
        Self {
            context,
            provider,
            cache: BTreeMap::new(),
        }
    }

    fn blank_requests(&self) -> Result<Vec<WidgetBoxChildRequest>, WidgetBoxMeasureError> {
        let zero = RequestedSize::new(0, 0)?;
        let main = main_axis(self.context.snapshot().orientation);
        let children = &self.context.snapshot().children;
        Ok(self
            .context
            .specs
            .iter()
            .zip(children)
            .map(|(spec, child)| {
                let automatic = if main == WidgetLayoutAxis::Horizontal {
                    spec.horizontal_expand
                } else {
                    spec.vertical_expand
                };
                WidgetBoxChildRequest {
                    id: spec.id,
                    horizontal: zero,
                    vertical: zero,
                    computed_expand: child.layout.expansion(main).resolve(automatic),
                    baselines: None,
                }
            })
            .collect())
    }

    /// A constrained query first measures the opposite axis unconstrained so the child's
    /// margins and alignment can reduce the constraint to its content extent.
    fn query(
        &mut self,
        index: usize,
        axis: WidgetLayoutAxis,
        constraint: Option<u32>,
    ) -> Result<WidgetBoxChildMeasurement, WidgetBoxMeasureError> {
        let spec = self.context.specs[index];
        let properties = self.context.snapshot().children[index].layout;
        let constraint = constraint.filter(|_| spec.mode != WidgetRequestMode::ConstantSize);
        validate_extent(constraint)?;
        let key = (spec.id, axis == WidgetLayoutAxis::Vertical, constraint);
        if let Some(measurement) = self.cache.get(&key) {
            return Ok(*measurement);
        }
        let content_constraint = match constraint {
            Some(extent) => {
                let opposite = opposite_axis(axis);
                let counterpart = self.query(index, opposite, None)?.size;
                let adjusted = properties.adjust_size_allocation(
                    opposite,
                    spec.direction,
                    WidgetAxisAllocation {
                        request: signed_size(counterpart),
                        position: 0,
                        size: extent as i32,
                    },
                )?;
                let content = adjusted.size.max(adjusted.request.minimum);
                Some(
                    u32::try_from(content)
                        .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?,
                )
            }
            None => None,
        };
        let raw = (self.provider)(&WidgetBoxMeasureQuery {
            id: spec.id,
            axis,
            mode: spec.mode,
            for_size: content_constraint,
        })?;
        let raw_size = signed_size(raw.size);
        let adjusted = properties.adjust_size_request(axis, raw_size)?;
        // Source outer queries decline base adjustments that shrink a request or invert the pair,
        // so negative margins never yield a preferred request below the raw measurement.
        let adjusted = if adjusted.minimum < raw_size.minimum
            || adjusted.natural < raw_size.natural
            || adjusted.minimum > adjusted.natural
        {
            raw_size
        } else {
            adjusted
        };
        let size = RequestedSize::new(
            u32::try_from(adjusted.minimum)
                .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?,
            u32::try_from(adjusted.natural)
                .map_err(|_| WidgetBoxMeasureError::ArithmeticOverflow)?,
        )?;
        let baseline_aligned = axis == WidgetLayoutAxis::Vertical
            && properties.vertical_alignment_with_baseline() == WidgetAlignment::Baseline;
        let mut baselines = None;
        if let Some(pair) = raw.baselines.filter(|_| baseline_aligned) {
            validate_baselines(pair, raw.size)?;
            let pair = properties.adjust_baseline_request(pair)?;
            if pair.minimum != NO_WIDGET_BASELINE || pair.natural != NO_WIDGET_BASELINE {
                validate_baselines(pair, size)?;
                baselines = Some(pair);
            }
        }
        let measured = WidgetBoxChildMeasurement { size, baselines };
        self.cache.insert(key, measured);
        Ok(measured)
    }
}

fn assign_axis(
    request: &mut WidgetBoxChildRequest,
    axis: WidgetLayoutAxis,
    measured: WidgetBoxChildMeasurement,
    include_baseline: bool,
) {
    match axis {
        WidgetLayoutAxis::Horizontal => request.horizontal = measured.size,
        WidgetLayoutAxis::Vertical => {
            request.vertical = measured.size;
            request.baselines = measured.baselines.filter(|_| include_baseline);
        }
    }
}

fn signed_size(size: RequestedSize) -> WidgetAxisSize {
    WidgetAxisSize {
        minimum: size.minimum() as i32,
        natural: size.natural() as i32,
    }
}

fn axis_measurement(
    measurement: WidgetBoxMeasurement,
    axis: WidgetLayoutAxis,
) -> WidgetBoxAxisMeasurement {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetBoxAxisMeasurement {
            size: signed_size(measurement.horizontal),
            baselines: None,
        },
        WidgetLayoutAxis::Vertical => WidgetBoxAxisMeasurement {
            size: WidgetAxisSize {
                minimum: measurement.vertical_minimum as i32,
                natural: measurement.vertical_natural as i32,
            },
            baselines: measurement.baselines,
        },
    }
}

fn main_axis(orientation: BoxOrientation) -> WidgetLayoutAxis {
    match orientation {
        BoxOrientation::Horizontal => WidgetLayoutAxis::Horizontal,
        BoxOrientation::Vertical => WidgetLayoutAxis::Vertical,
    }
}

fn opposite_axis(axis: WidgetLayoutAxis) -> WidgetLayoutAxis {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    }
}

fn validate_extent(extent: Option<u32>) -> Result<(), WidgetBoxMeasureError> {
    if extent.is_some_and(|extent| extent > MAX_PIXEL_COUNT) {
        Err(WidgetBoxMeasureError::ArithmeticOverflow)
    } else {
        Ok(())
    }
}

fn interior_extent(extent: u32, outer_padding: u32) -> Result<u32, WidgetBoxMeasureError> {
    let padding = outer_padding
        .checked_mul(BOX_PADDING_EDGES)
        .ok_or(WidgetBoxMeasureError::ArithmeticOverflow)?;
    validate_extent(Some(padding))?;
    extent
        .checked_sub(padding)
        .ok_or(WidgetBoxMeasureError::BelowOuterPadding)
}

fn validate_baselines(
    pair: WidgetBaselines,
    size: RequestedSize,
) -> Result<(), WidgetBoxMeasureError> {
    if pair.minimum < 0
        || pair.natural < 0
        || pair.minimum as u32 > size.minimum()
        || pair.natural as u32 > size.natural()
    {
        Err(WidgetBoxMeasureError::UnsupportedBaseline)
    } else {
        Ok(())
    }
}
