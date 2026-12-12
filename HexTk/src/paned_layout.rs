//! Module: hex_toolkit.paned_layout
//! Purpose: Port static GTK split-pane measurement, divider and clipped-child geometry.
//! Created: 2026-10-05
//! Architecture: Paned supplies measured requests/history; this pure service returns pane
//! viewports and overflowing content. Contextual measurement, clipping and presentation are
//! external.
//! Source provenance: GTK 3.24.52 gtkpaned.c, LGPL-2.0-or-later, GTK team and
//! the upstream attributed authors. No native window or CSS implementation is used.

use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{LayoutError, RequestedSize};
use crate::widget_layout::{WidgetLayoutAxis, WidgetLayoutDirection};
use std::fmt;

/// A split pane has exactly two possible child slots.
pub const PANED_CHILD_SLOTS: usize = 2;
/// GTK's floor for split-axis native viewports and available divider space.
pub const MIN_PANED_EXTENT: i32 = 1;
const DIVIDER_ROUNDING_OFFSET: f64 = 0.5;

/// Explicit child packing behavior; it affects division, not base visibility.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedChildPolicy {
    pub resize: bool,
    /// Whether the divider may give this child less than its minimum request.
    pub shrink: bool,
}

impl PanedChildPolicy {
    /// GTK add1 default: keep the first pane's request, permitting shrink.
    pub const FIRST_DEFAULT: Self = Self {
        resize: false,
        shrink: true,
    };
    /// GTK add2 default: grow the second pane, permitting shrink.
    pub const SECOND_DEFAULT: Self = Self {
        resize: true,
        shrink: true,
    };
}

/// Frozen noncontextual or caller-constrained measurements for one child.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedChildRequest {
    /// Whether the attached child is locally visible and live at capture.
    pub visible: bool,
    /// Matching complete horizontal request, including child margins.
    pub width: RequestedSize,
    /// Matching complete vertical request, including child margins.
    pub height: RequestedSize,
    pub policy: PanedChildPolicy,
}

impl PanedChildRequest {
    fn axis(self, axis: WidgetLayoutAxis) -> RequestedSize {
        match axis {
            WidgetLayoutAxis::Horizontal => self.width,
            WidgetLayoutAxis::Vertical => self.height,
        }
    }
}

/// Divider history used by GTK's resize computation. A nonpositive prior
/// allocation behaves like the first allocation, preserving the explicit position.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PanedPositionHistory {
    /// Last committed divider value, or an unclamped explicit setter value.
    pub position: i32,
    pub explicitly_set: bool,
    /// Last committed usable split-axis allocation, excluding the handle.
    pub last_allocation: Option<i32>,
}

/// GTK's computed divider range and value; a nonshrinkable minimum can exceed
/// available space. This is raw layout, not a guarantee of contained rectangles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedPosition {
    /// Child-one logical split-axis extent before the viewport floor.
    pub position: i32,
    /// Smallest permitted divider position under the first shrink flag.
    pub minimum: i32,
    /// Largest permitted divider position under the second shrink flag.
    pub maximum: i32,
    pub allocation: i32,
}

/// Frozen aggregate requests; shrinkable children contribute zero main minimum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedMeasurement {
    /// Aggregate logical horizontal minimum/natural size.
    pub width: RequestedSize,
    /// Aggregate logical vertical minimum/natural size.
    pub height: RequestedSize,
}

/// Pane viewport and full child allocation in the same parent coordinate space.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedChildAllocation {
    /// Native-pane-style clip viewport. One logical pixel remains when collapsed.
    pub viewport: PixelRect,
    /// Complete child content, which can extend outside this viewport.
    pub content: PixelRect,
    /// GTK child-visible result, independent of the child's own visibility flag.
    pub child_visible: bool,
}

/// Independent owned geometry with no retained child bodies or native effects.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedAllocation {
    /// Present only when both captured children are visible.
    pub position: Option<PanedPosition>,
    /// First pane allocation; None when its captured child is absent/hidden.
    pub first: Option<PanedChildAllocation>,
    /// Second pane allocation; None when its captured child is absent/hidden.
    pub second: Option<PanedChildAllocation>,
    /// Measured handle rectangle when both panes participate.
    pub handle: Option<PixelRect>,
}

/// Rejected layout input or checked geometry; output is always all-or-nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedLayoutError {
    /// Logical sizes exceed GTK's signed pixel range or explicit position is negative.
    InvalidSize,
    /// GTK-range intermediate arithmetic cannot be represented.
    ArithmeticOverflow,
    /// Aggregate minimum/natural request is not representable.
    Request(LayoutError),
    Geometry(GeometryError),
}

impl fmt::Display for PanedLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "paned layout error: {self:?}")
    }
}

impl std::error::Error for PanedLayoutError {}

impl From<GeometryError> for PanedLayoutError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<LayoutError> for PanedLayoutError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

fn narrow(value: i64) -> Result<i32, PanedLayoutError> {
    i32::try_from(value).map_err(|_| PanedLayoutError::ArithmeticOverflow)
}

/// Compute GTK's divider position without committing history or measuring widgets.
/// Allocation may be undersized; children must have nonnegative minimum requests.
pub fn compute_paned_position(
    allocation: i32,
    first_request: i32,
    second_request: i32,
    first_policy: PanedChildPolicy,
    second_policy: PanedChildPolicy,
    history: PanedPositionHistory,
) -> Result<PanedPosition, PanedLayoutError> {
    if first_request < 0 || second_request < 0 || (history.explicitly_set && history.position < 0) {
        return Err(PanedLayoutError::InvalidSize);
    }
    let minimum = if first_policy.shrink {
        0
    } else {
        first_request
    };
    let maximum = if second_policy.shrink {
        allocation
    } else {
        narrow(
            (i64::from(allocation) - i64::from(second_request)).max(i64::from(MIN_PANED_EXTENT)),
        )?
    }
    .max(minimum);

    fn ratio(allocation: i32, numerator: i32, denominator: i32) -> Result<i32, PanedLayoutError> {
        let value = (f64::from(allocation) * (f64::from(numerator) / f64::from(denominator))
            + DIVIDER_ROUNDING_OFFSET)
            .trunc();
        if value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
            return Err(PanedLayoutError::ArithmeticOverflow);
        }
        Ok(value as i32)
    }
    let position = if !history.explicitly_set {
        if first_policy.resize && !second_policy.resize {
            narrow((i64::from(allocation) - i64::from(second_request)).max(0))?
        } else if !first_policy.resize && second_policy.resize {
            first_request
        } else {
            let total = first_request
                .checked_add(second_request)
                .ok_or(PanedLayoutError::ArithmeticOverflow)?;
            if total != 0 {
                ratio(allocation, first_request, total)?
            } else {
                ratio(allocation, 1, PANED_CHILD_SLOTS as i32)?
            }
        }
    } else if let Some(previous) = history.last_allocation.filter(|value| *value > 0) {
        if first_policy.resize && !second_policy.resize {
            narrow(i64::from(history.position) + i64::from(allocation) - i64::from(previous))?
        } else if !first_policy.resize && second_policy.resize {
            history.position
        } else {
            ratio(allocation, history.position, previous)?
        }
    } else {
        history.position
    };
    Ok(PanedPosition {
        position: position.clamp(minimum, maximum),
        minimum,
        maximum,
        allocation,
    })
}

/// Static pane geometry with caller-measured handle size; CSS, contextual remeasurement and
/// baselines are external.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedLayout {
    axis: WidgetLayoutAxis,
    children: [Option<PanedChildRequest>; PANED_CHILD_SLOTS],
    handle_size: i32,
}

impl PanedLayout {
    /// Capture requests and one measured main-axis handle extent.
    pub fn new(
        axis: WidgetLayoutAxis,
        children: [Option<PanedChildRequest>; PANED_CHILD_SLOTS],
        handle_size: u32,
    ) -> Result<Self, PanedLayoutError> {
        let handle_size = i32::try_from(handle_size).map_err(|_| PanedLayoutError::InvalidSize)?;
        Ok(Self {
            axis,
            children,
            handle_size,
        })
    }

    fn visible(self, index: usize) -> Option<PanedChildRequest> {
        self.children[index].filter(|child| child.visible)
    }

    /// Sum main-axis requests and handle, or take cross-axis request maxima.
    pub fn measurement(self) -> Result<PanedMeasurement, PanedLayoutError> {
        let both = self.visible(0).is_some() && self.visible(1).is_some();
        let mut main_minimum = 0i32;
        let mut main_natural = 0i32;
        let mut cross_minimum = 0i32;
        let mut cross_natural = 0i32;
        let opposite = match self.axis {
            WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
            WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
        };
        for child in [self.visible(0), self.visible(1)].into_iter().flatten() {
            let main = child.axis(self.axis);
            let cross = child.axis(opposite);
            if !child.policy.shrink {
                main_minimum = main_minimum
                    .checked_add(main.minimum() as i32)
                    .ok_or(PanedLayoutError::ArithmeticOverflow)?;
            }
            main_natural = main_natural
                .checked_add(main.natural() as i32)
                .ok_or(PanedLayoutError::ArithmeticOverflow)?;
            cross_minimum = cross_minimum.max(cross.minimum() as i32);
            cross_natural = cross_natural.max(cross.natural() as i32);
        }
        if both {
            main_minimum = main_minimum
                .checked_add(self.handle_size)
                .ok_or(PanedLayoutError::ArithmeticOverflow)?;
            main_natural = main_natural
                .checked_add(self.handle_size)
                .ok_or(PanedLayoutError::ArithmeticOverflow)?;
        }
        let main = RequestedSize::new(main_minimum as u32, main_natural as u32)?;
        let cross = RequestedSize::new(cross_minimum as u32, cross_natural as u32)?;
        Ok(match self.axis {
            WidgetLayoutAxis::Horizontal => PanedMeasurement {
                width: main,
                height: cross,
            },
            WidgetLayoutAxis::Vertical => PanedMeasurement {
                width: cross,
                height: main,
            },
        })
    }

    /// Produce raw pane viewports/content. Undersized rectangles may overflow the
    /// parent. Final clipping, widget alignment and real native windows are separate.
    pub fn allocate(
        self,
        bounds: PixelRect,
        direction: WidgetLayoutDirection,
        history: PanedPositionHistory,
    ) -> Result<PanedAllocation, PanedLayoutError> {
        if bounds.width() > i32::MAX as u32 || bounds.height() > i32::MAX as u32 {
            return Err(PanedLayoutError::InvalidSize);
        }
        let (Some(first), Some(second)) = (self.visible(0), self.visible(1)) else {
            let child = PanedChildAllocation {
                viewport: bounds,
                content: bounds,
                child_visible: true,
            };
            return Ok(PanedAllocation {
                position: None,
                handle: None,
                first: self.visible(0).map(|_| child),
                second: self.visible(1).map(|_| child),
            });
        };
        let main = match self.axis {
            WidgetLayoutAxis::Horizontal => bounds.width(),
            WidgetLayoutAxis::Vertical => bounds.height(),
        } as i32;
        let available = (main - self.handle_size).max(MIN_PANED_EXTENT);
        let first_minimum = first.axis(self.axis).minimum() as i32;
        let second_minimum = second.axis(self.axis).minimum() as i32;
        let position = compute_paned_position(
            available,
            first_minimum,
            second_minimum,
            first.policy,
            second.policy,
            history,
        )?;
        let first_extent = position.position.max(MIN_PANED_EXTENT);
        let second_offset = i64::from(position.position) + i64::from(self.handle_size);
        let second_extent =
            narrow((i64::from(main) - second_offset).max(i64::from(MIN_PANED_EXTENT)))?;
        let mirror = self.axis == WidgetLayoutAxis::Horizontal
            && direction == WidgetLayoutDirection::RightToLeft;
        let rect = |offset: i64, extent: i32| -> Result<PixelRect, PanedLayoutError> {
            let offset = if mirror {
                i64::from(main) - offset - i64::from(extent)
            } else {
                offset
            };
            match self.axis {
                WidgetLayoutAxis::Horizontal => Ok(PixelRect::new(
                    bounds
                        .x()
                        .checked_add(offset)
                        .ok_or(PanedLayoutError::ArithmeticOverflow)?,
                    bounds.y(),
                    extent as u32,
                    bounds.height(),
                )?),
                WidgetLayoutAxis::Vertical => Ok(PixelRect::new(
                    bounds.x(),
                    bounds
                        .y()
                        .checked_add(offset)
                        .ok_or(PanedLayoutError::ArithmeticOverflow)?,
                    bounds.width(),
                    extent as u32,
                )?),
            }
        };
        let first_viewport = rect(0, first_extent)?;
        let second_viewport = rect(second_offset, second_extent)?;
        let handle = rect(i64::from(position.position), self.handle_size)?;
        let content = |viewport: PixelRect,
                       extent: i32,
                       minimum: i32,
                       shift: bool|
         -> Result<PixelRect, PanedLayoutError> {
            let desired = extent.max(minimum);
            let delta = if shift {
                i64::from(extent) - i64::from(desired)
            } else {
                0
            };
            match self.axis {
                WidgetLayoutAxis::Horizontal => Ok(PixelRect::new(
                    viewport
                        .x()
                        .checked_add(delta)
                        .ok_or(PanedLayoutError::ArithmeticOverflow)?,
                    viewport.y(),
                    desired as u32,
                    viewport.height(),
                )?),
                WidgetLayoutAxis::Vertical => Ok(PixelRect::new(
                    viewport.x(),
                    viewport
                        .y()
                        .checked_add(delta)
                        .ok_or(PanedLayoutError::ArithmeticOverflow)?,
                    viewport.width(),
                    desired as u32,
                )?),
            }
        };
        Ok(PanedAllocation {
            position: Some(position),
            handle: Some(handle),
            first: Some(PanedChildAllocation {
                viewport: first_viewport,
                content: content(first_viewport, first_extent, first_minimum, !mirror)?,
                child_visible: position.position != 0,
            }),
            second: Some(PanedChildAllocation {
                viewport: second_viewport,
                content: content(second_viewport, second_extent, second_minimum, mirror)?,
                child_visible: position.position != available,
            }),
        })
    }
}
