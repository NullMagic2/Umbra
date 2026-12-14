//! Module: hex_toolkit.widget_layout
//! Purpose: Share checked base-widget alignment, margins, requests and expansion policy.
//! Created: 2026-10-05
//! Architecture: WidgetState stores Copy base policies and committed snapshots; containers
//! consume them explicitly. CSS, resize queues, inherited direction and native dispatch are
//! external.

use crate::widget::WidgetError;
use std::fmt;

/// GTK's signed representation for an explicitly unset size-request dimension.
pub const UNSET_WIDGET_SIZE_REQUEST: i32 = -1;
/// Smallest explicit minimum request; GTK normalizes an explicit zero to this.
pub const MIN_WIDGET_SIZE_REQUEST: i32 = 1;
/// GTK's raw baseline sentinel; outer request logic owns validity interpretation.
pub const NO_WIDGET_BASELINE: i32 = -1;

/// All non-None variants share border styling; None applies the border flat class.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FrameShadowType {
    None,
    In,
    Out,
    #[default]
    EtchedIn,
    EtchedOut,
}

/// Signed border widths are owned values; copying retains all four raw fields,
/// including negative widths. Layout callers decide whether negative borders apply.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Border {
    pub left: i16,
    pub right: i16,
    pub top: i16,
    pub bottom: i16,
}

impl Border {
    pub const fn new() -> Self {
        Self {
            left: 0,
            right: 0,
            top: 0,
            bottom: 0,
        }
    }
}

/// Raw signed desired-size values are independent of validated allocations.
/// Copies preserve both fields exactly; default/new initialize both to zero.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Requisition {
    pub width: i32,
    pub height: i32,
}

impl Requisition {
    pub const fn new() -> Self {
        Self {
            width: 0,
            height: 0,
        }
    }
}

/// One logical layout dimension.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetLayoutAxis {
    Horizontal,
    Vertical,
}

/// Shared advertised child measurement mode for contextual container algorithms.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WidgetRequestMode {
    #[default]
    ConstantSize,
    /// Height is measured after allocating width.
    HeightForWidth,
    /// Width is measured after allocating height.
    WidthForHeight,
}

/// Requested placement within allocated extra space; baseline is vertical only.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WidgetAlignment {
    #[default]
    Fill,
    /// Place at the direction-dependent leading edge.
    Start,
    /// Place at the direction-dependent trailing edge.
    End,
    Center,
    Baseline,
}

/// Explicit direction supplied for resolving logical start/end margin access.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetLayoutDirection {
    LeftToRight,
    RightToLeft,
}

/// Signed logical-pixel margins. Negative values preserve GTK's direct-property
/// representation; this value does not promise nonnegative content geometry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetMargins {
    pub left: i16,
    pub right: i16,
    pub top: i16,
    pub bottom: i16,
}

impl WidgetMargins {
    /// Read the leading margin using the caller's already-resolved direction.
    pub const fn start(self, direction: WidgetLayoutDirection) -> i16 {
        match direction {
            WidgetLayoutDirection::LeftToRight => self.left,
            WidgetLayoutDirection::RightToLeft => self.right,
        }
    }

    /// Read the trailing margin using the caller's already-resolved direction.
    pub const fn end(self, direction: WidgetLayoutDirection) -> i16 {
        match direction {
            WidgetLayoutDirection::LeftToRight => self.right,
            WidgetLayoutDirection::RightToLeft => self.left,
        }
    }

    /// Replace one logical leading margin without changing the other edges.
    pub fn with_start(mut self, direction: WidgetLayoutDirection, margin: i16) -> Self {
        match direction {
            WidgetLayoutDirection::LeftToRight => self.left = margin,
            WidgetLayoutDirection::RightToLeft => self.right = margin,
        }
        self
    }

    /// Replace one logical trailing margin without changing the other edges.
    pub fn with_end(mut self, direction: WidgetLayoutDirection, margin: i16) -> Self {
        match direction {
            WidgetLayoutDirection::LeftToRight => self.right = margin,
            WidgetLayoutDirection::RightToLeft => self.left = margin,
        }
        self
    }
}

/// Exact optional logical minimum-size overrides. GTK's -1 means unset and its
/// explicit zero is normalized to one; positive values span the complete i32 range.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetSizeRequest {
    width: Option<u32>,
    height: Option<u32>,
}

impl WidgetSizeRequest {
    /// Validate both dimensions atomically; reject integers less than -1.
    pub fn new(width: i32, height: i32) -> Result<Self, WidgetLayoutError> {
        fn dimension(value: i32) -> Result<Option<u32>, WidgetLayoutError> {
            match value {
                UNSET_WIDGET_SIZE_REQUEST => Ok(None),
                0 => Ok(Some(MIN_WIDGET_SIZE_REQUEST as u32)),
                value if value >= MIN_WIDGET_SIZE_REQUEST => Ok(Some(value as u32)),
                _ => Err(WidgetLayoutError::InvalidSizeRequest),
            }
        }
        Ok(Self {
            width: dimension(width)?,
            height: dimension(height)?,
        })
    }

    pub const fn width(self) -> Option<u32> {
        self.width
    }

    pub const fn height(self) -> Option<u32> {
        self.height
    }

    /// Return GTK's signed unset/value representation; narrowing is validated.
    pub fn as_signed(self) -> (i32, i32) {
        (
            self.width
                .map_or(UNSET_WIDGET_SIZE_REQUEST, |value| value as i32),
            self.height
                .map_or(UNSET_WIDGET_SIZE_REQUEST, |value| value as i32),
        )
    }
}

/// One explicit expansion flag and whether it overrides container computation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetExpansion {
    /// Local desire to consume extra space; independent of computed descendants.
    pub requested: bool,
    pub explicitly_set: bool,
}

impl WidgetExpansion {
    /// Resolve against caller-computed subtree expansion. Visibility and native
    /// container virtual methods remain the caller's responsibility.
    pub const fn resolve(self, child_expansion: bool) -> bool {
        if self.explicitly_set {
            self.requested
        } else {
            child_expansion
        }
    }
}

/// Complete committed local layout properties. Fields are read-only externally;
/// WidgetState owns their mutation and source callback ordering.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetLayoutProperties {
    pub(crate) horizontal: WidgetAlignment,
    pub(crate) vertical: WidgetAlignment,
    pub(crate) margins: WidgetMargins,
    pub(crate) size_request: WidgetSizeRequest,
    pub(crate) horizontal_expansion: WidgetExpansion,
    pub(crate) vertical_expansion: WidgetExpansion,
}

/// Raw logical request for one axis. Signed values preserve GTK's intermediate
/// margin adjustments; this is not a validated surface dimension.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetAxisSize {
    /// Minimum logical extent before/after the identified adjustment stage.
    pub minimum: i32,
    /// Natural logical extent; base request adjustment raises it to minimum.
    pub natural: i32,
}

/// Raw axis allocation and matching margin-inclusive size requests. Negative
/// adjusted sizes are possible; outer widget allocation owns any final floor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetAxisAllocation {
    /// Matching raw minimum/natural request values.
    pub request: WidgetAxisSize,
    pub position: i32,
    pub size: i32,
}

/// Raw paired logical baselines. Minus one is GTK's no-baseline sentinel; these
/// base-vfunc source ports preserve arithmetic on raw values where GTK does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetBaselines {
    /// Baseline for the minimum request.
    pub minimum: i32,
    pub natural: i32,
}

impl WidgetLayoutProperties {
    /// Legacy horizontal getter maps Baseline to Fill, matching GTK3 behavior.
    pub const fn horizontal_alignment(self) -> WidgetAlignment {
        match self.horizontal {
            WidgetAlignment::Baseline => WidgetAlignment::Fill,
            other => other,
        }
    }

    /// Legacy vertical getter maps Baseline to Fill; use the baseline-aware read
    /// when a container actually implements baseline placement.
    pub const fn vertical_alignment(self) -> WidgetAlignment {
        match self.vertical {
            WidgetAlignment::Baseline => WidgetAlignment::Fill,
            other => other,
        }
    }

    pub const fn vertical_alignment_with_baseline(self) -> WidgetAlignment {
        self.vertical
    }

    /// Read the stored property on either axis, including horizontal Baseline.
    /// Horizontal baseline has no implemented allocation semantics.
    pub const fn stored_alignment(self, axis: WidgetLayoutAxis) -> WidgetAlignment {
        match axis {
            WidgetLayoutAxis::Horizontal => self.horizontal,
            WidgetLayoutAxis::Vertical => self.vertical,
        }
    }

    pub const fn margins(self) -> WidgetMargins {
        self.margins
    }

    pub const fn size_request(self) -> WidgetSizeRequest {
        self.size_request
    }

    /// Read the local expansion flag and override bit on one axis.
    pub const fn expansion(self, axis: WidgetLayoutAxis) -> WidgetExpansion {
        match axis {
            WidgetLayoutAxis::Horizontal => self.horizontal_expansion,
            WidgetLayoutAxis::Vertical => self.vertical_expansion,
        }
    }

    fn axis_margins(self, axis: WidgetLayoutAxis) -> (i32, i32) {
        match axis {
            WidgetLayoutAxis::Horizontal => {
                (i32::from(self.margins.left), i32::from(self.margins.right))
            }
            WidgetLayoutAxis::Vertical => {
                (i32::from(self.margins.top), i32::from(self.margins.bottom))
            }
        }
    }

    /// Port GTK's base request adjustment: raise minimum to an explicit override, normalize natural
    /// to minimum, then add signed margins. Raw signed output; no request-cache normalization.
    pub fn adjust_size_request(
        self,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetLayoutError> {
        let explicit = match axis {
            WidgetLayoutAxis::Horizontal => self.size_request.width,
            WidgetLayoutAxis::Vertical => self.size_request.height,
        };
        let minimum = explicit.map_or(request.minimum, |value| request.minimum.max(value as i32));
        let natural = request.natural.max(minimum);
        let (start, end) = self.axis_margins(axis);
        let margin = start + end;
        Ok(WidgetAxisSize {
            minimum: minimum
                .checked_add(margin)
                .ok_or(WidgetLayoutError::ArithmeticOverflow)?,
            natural: natural
                .checked_add(margin)
                .ok_or(WidgetLayoutError::ArithmeticOverflow)?,
        })
    }

    /// Remove physical margins from margin-inclusive requests, then apply horizontal direction and
    /// vertical alignment. Signed output may escape the parent; callers own clipping and baselines.
    pub fn adjust_size_allocation(
        self,
        axis: WidgetLayoutAxis,
        direction: WidgetLayoutDirection,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
        let (start, end) = self.axis_margins(axis);
        let margin = i64::from(start + end);
        let minimum = i64::from(allocation.request.minimum) - margin;
        let natural = i64::from(allocation.request.natural) - margin;
        let mut position = i64::from(allocation.position) + i64::from(start);
        let mut size = i64::from(allocation.size) - margin;
        let mut alignment = self.stored_alignment(axis);
        if axis == WidgetLayoutAxis::Horizontal && direction == WidgetLayoutDirection::RightToLeft {
            alignment = match alignment {
                WidgetAlignment::Start => WidgetAlignment::End,
                WidgetAlignment::End => WidgetAlignment::Start,
                other => other,
            };
        }
        match alignment {
            WidgetAlignment::Fill | WidgetAlignment::Baseline => {}
            WidgetAlignment::Start => size = size.min(natural),
            WidgetAlignment::End if size > natural => {
                position += size - natural;
                size = natural;
            }
            WidgetAlignment::Center if size > natural => {
                position += (size - natural) / 2;
                size = natural;
            }
            WidgetAlignment::End | WidgetAlignment::Center => {}
        }

        fn narrow(value: i64) -> Result<i32, WidgetLayoutError> {
            i32::try_from(value).map_err(|_| WidgetLayoutError::ArithmeticOverflow)
        }
        Ok(WidgetAxisAllocation {
            request: WidgetAxisSize {
                minimum: narrow(minimum)?,
                natural: narrow(natural)?,
            },
            position: narrow(position)?,
            size: narrow(size)?,
        })
    }

    /// Explicit height suppresses both baselines; otherwise add the top margin to both raw values
    /// (including a minus-one sentinel), as GTK's base vfunc does. Pair validity is outside.
    pub fn adjust_baseline_request(
        self,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetLayoutError> {
        if self.size_request.height.is_some() {
            return Ok(WidgetBaselines {
                minimum: NO_WIDGET_BASELINE,
                natural: NO_WIDGET_BASELINE,
            });
        }
        let top = i32::from(self.margins.top);
        Ok(WidgetBaselines {
            minimum: baselines
                .minimum
                .checked_add(top)
                .ok_or(WidgetLayoutError::ArithmeticOverflow)?,
            natural: baselines
                .natural
                .checked_add(top)
                .ok_or(WidgetLayoutError::ArithmeticOverflow)?,
        })
    }

    /// Remove top margin only from a nonnegative allocated baseline. A resulting
    /// negative value is preserved rather than being silently turned into None.
    pub fn adjust_baseline_allocation(self, baseline: i32) -> Result<i32, WidgetLayoutError> {
        if baseline < 0 {
            return Ok(baseline);
        }
        baseline
            .checked_sub(i32::from(self.margins.top))
            .ok_or(WidgetLayoutError::ArithmeticOverflow)
    }
}

/// Rejected base-widget layout mutation; no partial property changes occur.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetLayoutError {
    InvalidAlignment,
    Widget(WidgetError),
    /// Width/height request is below GTK's -1 unset sentinel.
    InvalidSizeRequest,
    /// Checked raw logical adjustment exceeded GTK's signed integer range.
    ArithmeticOverflow,
}

impl From<WidgetError> for WidgetLayoutError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl fmt::Display for WidgetLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "widget layout error: {self:?}")
    }
}

impl std::error::Error for WidgetLayoutError {}
