//! Module: hex_toolkit.revealer_layout
//! Purpose: Port reveal-axis measurement and constrained child geometry.
//! Created: 2026-10-05
//! Architecture: Caller base-adjusted requests and resolved padding/border metrics produce
//! reveal-axis core geometry; a measure context queries the child through a caller provider and
//! commits the allocation to its Revealer. Widget/CSS dispatch, windows and drawing are external.
//! Source provenance: GTK 3.24.52 gtkrevealer.c, gtkbin.c and gtksizerequest.c,
//! Red Hat/GTK team, LGPL-2.0-or-later; independent Rust translation.

use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::revealer::{
    Revealer, RevealerChildId, RevealerError, RevealerSnapshot, RevealerTransitionType,
    WeakRevealer,
};
use crate::widget_layout::{
    WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutProperties, WidgetRequestMode,
};
use crate::widget_object::WeakOwnedWidget;
use std::fmt;

/// GTK's signed-short resolved nonnegative CSS padding boundary.
pub const MAX_REVEALER_PADDING: u16 = i16::MAX as u16;
const BIN_BORDER_EDGES: u32 = 2;

/// Caller-resolved logical CSS padding; fields beyond GTK's signed-short domain are rejected.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RevealerPadding {
    pub left: u16,
    pub right: u16,
    pub top: u16,
    pub bottom: u16,
}

impl RevealerPadding {
    fn validate(self) -> Result<(), RevealerLayoutError> {
        let fields = [self.left, self.right, self.top, self.bottom];
        if fields.iter().any(|value| *value > MAX_REVEALER_PADDING) {
            Err(RevealerLayoutError::PaddingOutOfRange)
        } else {
            Ok(())
        }
    }

    fn axis(self, axis: WidgetLayoutAxis) -> u32 {
        match axis {
            WidgetLayoutAxis::Horizontal => u32::from(self.left) + u32::from(self.right),
            WidgetLayoutAxis::Vertical => u32::from(self.top) + u32::from(self.bottom),
        }
    }
}

/// GtkBin border width affects inherited requests while Revealer's allocation helper uses CSS
/// padding only; this source asymmetry is preserved.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RevealerLayoutStyle {
    pub padding: RevealerPadding,
    pub bin_border_width: u16,
}

/// Transition/control values for one layout operation. Position and opacity are finite in
/// [0,1]; mapped is the caller's mapping policy, not physical mapping evidence.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RevealerLayoutPolicy {
    /// Stored transition before direction mirroring.
    pub transition: RevealerTransitionType,
    pub direction: WidgetLayoutDirection,
    pub position: f64,
    pub opacity: f64,
    pub mapped: bool,
    pub child_visible: bool,
}

impl RevealerLayoutPolicy {
    pub fn from_snapshot(snapshot: &RevealerSnapshot) -> Self {
        Self {
            transition: snapshot.transition,
            direction: snapshot.direction,
            position: snapshot.position,
            opacity: snapshot.opacity,
            mapped: snapshot.mapped,
            child_visible: snapshot.child_visible,
        }
    }
}

/// Child query required by the source allocation helper; for_size is the counterpart
/// extent after CSS padding subtraction and a zero floor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevealerAllocationQuery {
    pub axis: WidgetLayoutAxis,
    pub for_size: u32,
}

/// Source virtual-window geometry: bin is viewport-relative (negative for Down/Right), child sits
/// at bin origin, content_clip is geometric only and opacity is consumer metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct RevealerAllocation {
    pub viewport: PixelRect,
    pub bin: PixelRect,
    pub child: Option<PixelRect>,
    pub child_in_parent: Option<PixelRect>,
    pub content_clip: Option<PixelRect>,
    pub view_visible: bool,
    /// Source-resolved transition after RTL mirroring.
    pub effective_transition: RevealerTransitionType,
    pub query: RevealerAllocationQuery,
    pub opacity: f64,
    pub child_visible: bool,
}

/// Input/arithmetic failure returning no partial request or geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RevealerLayoutError {
    InvalidPosition,
    PaddingOutOfRange,
    /// A signed GTK coordinate/extent/request intermediate cannot be represented.
    ArithmeticOverflow,
    MissingChildRequest,
    Request(LayoutError),
    Geometry(GeometryError),
}

impl From<LayoutError> for RevealerLayoutError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for RevealerLayoutError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for RevealerLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "revealer layout error: {self:?}")
    }
}

impl std::error::Error for RevealerLayoutError {}

fn signed(value: i64) -> Result<i32, RevealerLayoutError> {
    i32::try_from(value).map_err(|_| RevealerLayoutError::ArithmeticOverflow)
}

fn validate_bounds(bounds: PixelRect) -> Result<(), RevealerLayoutError> {
    for edge in [bounds.x(), bounds.y(), bounds.right(), bounds.bottom()] {
        signed(edge)?;
    }
    if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
        return Err(RevealerLayoutError::ArithmeticOverflow);
    }
    Ok(())
}

/// Static source layout core; child requests are supplied by the caller.
#[derive(Clone, Copy)]
pub struct RevealerLayout {
    policy: RevealerLayoutPolicy,
    style: RevealerLayoutStyle,
}

impl RevealerLayout {
    pub fn new(
        policy: RevealerLayoutPolicy,
        style: RevealerLayoutStyle,
    ) -> Result<Self, RevealerLayoutError> {
        style.padding.validate()?;
        let unit = 0.0..=1.0;
        if !unit.contains(&policy.position) || !unit.contains(&policy.opacity) {
            return Err(RevealerLayoutError::InvalidPosition);
        }
        Ok(Self { policy, style })
    }

    fn transition(&self) -> RevealerTransitionType {
        self.policy.transition.effective(self.policy.direction)
    }

    /// Inherited GtkBin request plus padding, scaled only along the active slide axis (both for
    /// None, neither for Crossfade). Rounding is ties-away-from-zero.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        child: Option<RequestedSize>,
    ) -> Result<RequestedSize, RevealerLayoutError> {
        let child = child.unwrap_or(RequestedSize::new(0, 0)?);
        let extra = BIN_BORDER_EDGES * u32::from(self.style.bin_border_width)
            + self.style.padding.axis(axis);
        let grow = |value: u32| {
            value
                .checked_add(extra)
                .filter(|value| *value <= MAX_PIXEL_COUNT)
                .ok_or(RevealerLayoutError::ArithmeticOverflow)
        };
        let minimum = grow(child.minimum())?;
        let natural = grow(child.natural())?;
        let scaled = matches!(
            (axis, self.transition()),
            (_, RevealerTransitionType::None)
                | (
                    WidgetLayoutAxis::Horizontal,
                    RevealerTransitionType::SlideLeft | RevealerTransitionType::SlideRight
                )
                | (
                    WidgetLayoutAxis::Vertical,
                    RevealerTransitionType::SlideUp | RevealerTransitionType::SlideDown
                )
        );
        let scale = if scaled { self.policy.position } else { 1.0 };
        let minimum = (f64::from(minimum) * scale).round() as u32;
        let natural = (f64::from(natural) * scale).round() as u32;
        Ok(RequestedSize::new(minimum.min(natural), natural)?)
    }

    /// Select the natural-axis allocation query. Padding participates; GtkBin border width is
    /// deliberately absent from this source helper.
    pub fn allocation_query(
        &self,
        bounds: PixelRect,
    ) -> Result<RevealerAllocationQuery, RevealerLayoutError> {
        validate_bounds(bounds)?;
        let padding = self.style.padding;
        let horizontal = matches!(
            self.transition(),
            RevealerTransitionType::SlideLeft | RevealerTransitionType::SlideRight
        );
        Ok(if horizontal {
            RevealerAllocationQuery {
                axis: WidgetLayoutAxis::Horizontal,
                for_size: bounds
                    .height()
                    .saturating_sub(padding.axis(WidgetLayoutAxis::Vertical)),
            }
        } else {
            RevealerAllocationQuery {
                axis: WidgetLayoutAxis::Vertical,
                for_size: bounds
                    .width()
                    .saturating_sub(padding.axis(WidgetLayoutAxis::Horizontal)),
            }
        })
    }

    /// Allocate the fixed natural child size inside an animated viewport; a locally visible
    /// child requires its request. Native size_allocate and clipping are absent.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        child_request: Option<RequestedSize>,
        child_locally_visible: bool,
    ) -> Result<RevealerAllocation, RevealerLayoutError> {
        let query = self.allocation_query(bounds)?;
        let padding = self.style.padding;
        let requested = if child_locally_visible {
            child_request
                .ok_or(RevealerLayoutError::MissingChildRequest)?
                .natural()
        } else {
            0
        };
        let mut width = bounds
            .width()
            .saturating_sub(padding.axis(WidgetLayoutAxis::Horizontal));
        let mut height = bounds
            .height()
            .saturating_sub(padding.axis(WidgetLayoutAxis::Vertical));
        match query.axis {
            WidgetLayoutAxis::Horizontal => width = width.max(requested),
            WidgetLayoutAxis::Vertical => height = height.max(requested),
        }
        let transition = self.transition();
        let (bin_x, bin_y) = match transition {
            RevealerTransitionType::SlideDown => (
                i64::from(padding.left),
                i64::from(bounds.height()) - i64::from(height) - i64::from(padding.bottom),
            ),
            RevealerTransitionType::SlideRight => (
                i64::from(bounds.width()) - i64::from(width) - i64::from(padding.right),
                i64::from(padding.top),
            ),
            _ => (i64::from(padding.left), i64::from(padding.top)),
        };
        signed(bin_x)?;
        signed(bin_y)?;
        let bin = PixelRect::new(bin_x, bin_y, width, height)?;
        let child = if child_locally_visible {
            Some(PixelRect::new(0, 0, width, height)?)
        } else {
            None
        };
        let child_in_parent = match child {
            Some(_) => Some(bin.translated(bounds.x(), bounds.y())?),
            None => None,
        };
        let shown = self.policy.mapped && self.policy.child_visible;
        let content_clip = child_in_parent
            .filter(|_| shown)
            .and_then(|child| child.intersection(bounds));
        Ok(RevealerAllocation {
            viewport: bounds,
            bin,
            child,
            child_in_parent,
            content_clip,
            view_visible: self.policy.mapped && !bounds.is_empty(),
            effective_transition: transition,
            query,
            opacity: self.policy.opacity,
            child_visible: self.policy.child_visible,
        })
    }
}

/// Advertised request mode of one current child admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RevealerChildMeasureSpec {
    pub id: RevealerChildId,
    pub mode: WidgetRequestMode,
}

/// Child query handed to the caller provider. for_size is None when unconstrained or when
/// the child has constant size; layout holds the child's current base properties.
#[derive(Clone)]
pub struct RevealerMeasureQuery {
    pub id: RevealerChildId,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    pub mode: WidgetRequestMode,
    pub layout: WidgetLayoutProperties,
}

/// Provider or preparation failure returning no partial geometry or request.
#[derive(Debug)]
pub enum RevealerMeasureError {
    Revealer(RevealerError),
    Layout(RevealerLayoutError),
    /// The weak Revealer owner was dropped.
    TargetDropped,
    UnknownChild,
    /// The current child has no measure spec.
    MissingChild,
    /// Caller constraint is outside the source domain after GtkBin border subtraction.
    InvalidConstraint {
        value: i64,
    },
    ProviderRejected(String),
}

impl From<RevealerError> for RevealerMeasureError {
    fn from(error: RevealerError) -> Self {
        Self::Revealer(error)
    }
}

impl From<RevealerLayoutError> for RevealerMeasureError {
    fn from(error: RevealerLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl fmt::Display for RevealerMeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "revealer measurement error: {self:?}")
    }
}

impl std::error::Error for RevealerMeasureError {}

type ProviderResult = Result<RequestedSize, RevealerMeasureError>;

/// Child-query orchestration over a weak Revealer, a child spec and resolved style. Recreate it
/// after child replacement or style changes. Mapping, clocks and child allocation are external.
pub struct RevealerMeasureContext {
    revealer: WeakRevealer,
    spec: Option<RevealerChildMeasureSpec>,
    style: RevealerLayoutStyle,
}

impl RevealerMeasureContext {
    pub fn new(
        revealer: &Revealer,
        spec: Option<RevealerChildMeasureSpec>,
        style: RevealerLayoutStyle,
    ) -> Result<Self, RevealerMeasureError> {
        style.padding.validate()?;
        let context = Self {
            revealer: revealer.downgrade(),
            spec,
            style,
        };
        context.prepare()?;
        Ok(context)
    }

    fn prepare(&self) -> Result<(Revealer, RevealerSnapshot), RevealerMeasureError> {
        let revealer = self
            .revealer
            .upgrade()
            .ok_or(RevealerMeasureError::TargetDropped)?;
        let snapshot = revealer.snapshot();
        match (&snapshot.child, self.spec) {
            (None, None) => {}
            (Some(child), Some(spec)) if child.id == spec.id => {}
            (Some(_), None) => return Err(RevealerMeasureError::MissingChild),
            _ => return Err(RevealerMeasureError::UnknownChild),
        }
        Ok((revealer, snapshot))
    }

    fn query(
        &self,
        snapshot: &RevealerSnapshot,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&RevealerMeasureQuery) -> ProviderResult,
    ) -> Result<Option<RequestedSize>, RevealerMeasureError> {
        let (Some(child), Some(spec)) = (&snapshot.child, self.spec) else {
            return Ok(None);
        };
        if !child_visible(snapshot) {
            return Ok(None);
        }
        let for_size = for_size.filter(|_| spec.mode != WidgetRequestMode::ConstantSize);
        let query = RevealerMeasureQuery {
            id: child.id,
            object: child.object.downgrade(),
            axis,
            for_size,
            mode: spec.mode,
            layout: child.widget.layout_properties(),
        };
        provider(&query).map(Some)
    }

    /// Query the child with only the GtkBin border subtracted from the constraint, then add
    /// border and padding before rounding; negative post-border constraints fail.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&RevealerMeasureQuery) -> ProviderResult,
    ) -> Result<RequestedSize, RevealerMeasureError> {
        let (_, snapshot) = self.prepare()?;
        let layout =
            RevealerLayout::new(RevealerLayoutPolicy::from_snapshot(&snapshot), self.style)?;
        let border = i64::from(BIN_BORDER_EDGES * u32::from(self.style.bin_border_width));
        let constraint = match for_size.filter(|_| child_visible(&snapshot)) {
            Some(size) => {
                let adjusted = i64::from(size) - border;
                let value = u32::try_from(adjusted)
                    .ok()
                    .filter(|value| *value <= MAX_PIXEL_COUNT);
                Some(value.ok_or(RevealerMeasureError::InvalidConstraint { value: adjusted })?)
            }
            None => None,
        };
        let child = self.query(&snapshot, axis, constraint, provider)?;
        Ok(layout.measure(axis, child)?)
    }

    /// Query the fixed natural child axis at the padded cross extent and commit the resulting
    /// allocation to the Revealer. Provider panics propagate.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&RevealerMeasureQuery) -> ProviderResult,
    ) -> Result<RevealerAllocation, RevealerMeasureError> {
        let (revealer, snapshot) = self.prepare()?;
        let layout =
            RevealerLayout::new(RevealerLayoutPolicy::from_snapshot(&snapshot), self.style)?;
        let query = layout.allocation_query(bounds)?;
        let child = self.query(&snapshot, query.axis, Some(query.for_size), provider)?;
        let allocation = layout.allocate(bounds, child, child_visible(&snapshot))?;
        revealer.commit_allocation(snapshot.revision, allocation.clone())?;
        Ok(allocation)
    }
}

fn child_visible(snapshot: &RevealerSnapshot) -> bool {
    snapshot
        .child
        .as_ref()
        .is_some_and(|child| child.widget.is_visible() && !child.widget.is_destroyed())
}
