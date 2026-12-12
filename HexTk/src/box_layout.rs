//! Module: hex_toolkit.box_layout
//! Purpose: Measure and allocate bounded local boxes in physical pixels.
//! Created: 2026-10-05
//! Architecture: Containers supply immutable requests; layout distributes natural growth and
//! geometry checks endpoints. Packing is insertion-order only, without native widgets or
//! contextual measurement.

use crate::geometry::{GeometryError, PixelRect};
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize, distribute_natural_allocation};
use std::error::Error;
use std::fmt;

/// Number of edges contributing symmetric padding to an axis.
pub const BOX_PADDING_EDGES: u32 = 2;

/// Insertion-order packing runs left to right horizontally or top to bottom vertically.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoxOrientation {
    Horizontal,
    Vertical,
}

/// Rejected configuration, arithmetic or allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BoxLayoutError {
    SizeOutOfRange,
    SizeOverflow,
    BelowMinimum,
    Request(LayoutError),
    Geometry(GeometryError),
}

impl fmt::Display for BoxLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SizeOutOfRange => formatter.write_str("box size exceeds the signed pixel range"),
            Self::SizeOverflow => formatter.write_str("box measurement overflows the pixel range"),
            Self::BelowMinimum => {
                formatter.write_str("box allocation is below its measured minimum")
            }
            Self::Request(error) => write!(formatter, "box request rejected: {error:?}"),
            Self::Geometry(error) => error.fmt(formatter),
        }
    }
}

impl Error for BoxLayoutError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GeometryError> for BoxLayoutError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<LayoutError> for BoxLayoutError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

/// Immutable child snapshot; padding is symmetric on the main axis only, hidden children take no
/// space. Expand shares space left after natural requests; Fill applies to the main axis only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoxChild {
    horizontal: RequestedSize,
    vertical: RequestedSize,
    padding: u32,
    visible: bool,
    expand: bool,
    fill: bool,
}

impl BoxChild {
    /// Combined request-plus-padding limits are checked during measurement.
    pub fn new(
        horizontal: RequestedSize,
        vertical: RequestedSize,
        padding: u32,
        visible: bool,
        expand: bool,
        fill: bool,
    ) -> Result<Self, BoxLayoutError> {
        validate_size(padding)?;
        Ok(Self {
            horizontal,
            vertical,
            padding,
            visible,
            expand,
            fill,
        })
    }

    pub const fn horizontal(self) -> RequestedSize {
        self.horizontal
    }

    pub const fn vertical(self) -> RequestedSize {
        self.vertical
    }

    pub const fn padding(self) -> u32 {
        self.padding
    }

    pub const fn is_visible(self) -> bool {
        self.visible
    }

    pub const fn expands(self) -> bool {
        self.expand
    }

    pub const fn fills(self) -> bool {
        self.fill
    }

    fn axes(self, orientation: BoxOrientation) -> (RequestedSize, RequestedSize) {
        match orientation {
            BoxOrientation::Horizontal => (self.horizontal, self.vertical),
            BoxOrientation::Vertical => (self.vertical, self.horizontal),
        }
    }
}

/// Physical pixel requests include outer padding and main-axis inter-child spacing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoxMeasurement {
    pub horizontal: RequestedSize,
    pub vertical: RequestedSize,
}

/// Visible child geometry inside its parent: slot includes main-axis padding
/// and fills the cross axis; content removes padding and centers non-fill children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChildAllocation {
    pub slot: PixelRect,
    pub content: PixelRect,
}

/// Owned input-order allocation; hidden children retain None positions.
/// Unused main-axis pixels trail all slots, gaps and padding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BoxAllocation {
    pub children: Vec<Option<ChildAllocation>>,
    pub unused_main: u32,
}

/// Validated stateless insertion-order box config; sizes and summed requests stay within
/// MAX_PIXEL_COUNT. Outer padding is equal on all edges; no start/end packing or RTL mirroring.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BoxLayout {
    orientation: BoxOrientation,
    spacing: u32,
    outer_padding: u32,
    homogeneous: bool,
}

impl BoxLayout {
    /// Summed limits are checked when measuring; zero-child boxes consume no spacing.
    pub fn new(
        orientation: BoxOrientation,
        spacing: u32,
        outer_padding: u32,
        homogeneous: bool,
    ) -> Result<Self, BoxLayoutError> {
        validate_size(spacing)?;
        validate_size(outer_padding)?;
        Ok(Self {
            orientation,
            spacing,
            outer_padding,
            homogeneous,
        })
    }

    /// Sum visible main requests (or maximum times count when homogeneous); cross takes the
    /// maximum. Hidden children take nothing, empty boxes request outer padding, overflow rejects.
    pub fn measure(&self, children: &[BoxChild]) -> Result<BoxMeasurement, BoxLayoutError> {
        let mut main_minimum = 0;
        let mut main_natural = 0;
        let mut cross_minimum = 0;
        let mut cross_natural = 0;
        let mut count: u32 = 0;
        for child in children.iter().copied().filter(|child| child.visible) {
            let (main, cross) = child.axes(self.orientation);
            let padding = checked_multiply(child.padding, BOX_PADDING_EDGES)?;
            let minimum = checked_add(main.minimum(), padding)?;
            let natural = checked_add(main.natural(), padding)?;
            if self.homogeneous {
                main_minimum = main_minimum.max(minimum);
                main_natural = main_natural.max(natural);
            } else {
                main_minimum = checked_add(main_minimum, minimum)?;
                main_natural = checked_add(main_natural, natural)?;
            }
            cross_minimum = cross_minimum.max(cross.minimum());
            cross_natural = cross_natural.max(cross.natural());
            count += 1;
        }
        if self.homogeneous {
            main_minimum = checked_multiply(main_minimum, count)?;
            main_natural = checked_multiply(main_natural, count)?;
        }
        let spacing = checked_multiply(self.spacing, count.saturating_sub(1))?;
        let padding = checked_multiply(self.outer_padding, BOX_PADDING_EDGES)?;
        let overhead = checked_add(spacing, padding)?;
        let main = RequestedSize::new(
            checked_add(main_minimum, overhead)?,
            checked_add(main_natural, overhead)?,
        )?;
        let cross = RequestedSize::new(
            checked_add(cross_minimum, padding)?,
            checked_add(cross_natural, padding)?,
        )?;
        Ok(match self.orientation {
            BoxOrientation::Horizontal => BoxMeasurement {
                horizontal: main,
                vertical: cross,
            },
            BoxOrientation::Vertical => BoxMeasurement {
                horizontal: cross,
                vertical: main,
            },
        })
    }

    /// Allocate without changing inputs; undersized or unsupported extents reject. Natural size
    /// first; expanders share surplus (homogeneous: all space); earlier children get remainders.
    pub fn allocate(
        &self,
        children: &[BoxChild],
        rectangle: PixelRect,
    ) -> Result<BoxAllocation, BoxLayoutError> {
        validate_size(rectangle.width())?;
        validate_size(rectangle.height())?;
        let measured = self.measure(children)?;
        if rectangle.width() < measured.horizontal.minimum()
            || rectangle.height() < measured.vertical.minimum()
        {
            return Err(BoxLayoutError::BelowMinimum);
        }
        let visible: Vec<_> = children
            .iter()
            .enumerate()
            .filter(|(_, child)| child.visible)
            .collect();
        let count = visible.len() as u32;
        let padding = checked_multiply(self.outer_padding, BOX_PADDING_EDGES)?;
        let (main_extent, cross_extent) = match self.orientation {
            BoxOrientation::Horizontal => (rectangle.width(), rectangle.height()),
            BoxOrientation::Vertical => (rectangle.height(), rectangle.width()),
        };
        let interior_main = main_extent - padding;
        let interior_cross = cross_extent - padding;
        let gaps = checked_multiply(self.spacing, count.saturating_sub(1))?;
        let available = interior_main - gaps;
        let mut slots = Vec::with_capacity(visible.len());
        let mut unused_main = available;
        if count > 0 && self.homogeneous {
            for position in 0..count {
                slots.push(available / count + u32::from(position < available % count));
            }
            unused_main = 0;
        } else if count > 0 {
            let mut requests = Vec::with_capacity(visible.len());
            let mut minimum_sum = 0;
            for (_, child) in &visible {
                let (main, _) = child.axes(self.orientation);
                let child_padding = checked_multiply(child.padding, BOX_PADDING_EDGES)?;
                let minimum = checked_add(main.minimum(), child_padding)?;
                minimum_sum = checked_add(minimum_sum, minimum)?;
                requests.push(RequestedSize::new(
                    minimum,
                    checked_add(main.natural(), child_padding)?,
                )?);
            }
            unused_main = distribute_natural_allocation(available - minimum_sum, &mut requests)?;
            slots.extend(requests.iter().map(|request| request.minimum()));
            let expandable = visible.iter().filter(|(_, child)| child.expand).count() as u32;
            if expandable > 0 {
                let share = unused_main / expandable;
                let remainder = unused_main % expandable;
                let mut position = 0;
                for (slot, (_, child)) in slots.iter_mut().zip(&visible) {
                    if child.expand {
                        *slot = checked_add(*slot, share + u32::from(position < remainder))?;
                        position += 1;
                    }
                }
                unused_main = 0;
            }
        }
        let mut allocations = vec![None; children.len()];
        let mut cursor = self.outer_padding;
        for (position, ((index, child), slot_extent)) in visible.iter().zip(slots).enumerate() {
            let (main, _) = child.axes(self.orientation);
            let content_available =
                slot_extent - checked_multiply(child.padding, BOX_PADDING_EDGES)?;
            let content_extent = if child.fill {
                content_available
            } else {
                main.natural().min(content_available)
            };
            let content_offset =
                child.padding + (content_available - content_extent) / BOX_PADDING_EDGES;
            let slot = self.axis_rectangle(rectangle, cursor, slot_extent, interior_cross)?;
            let content = self.axis_rectangle(
                rectangle,
                checked_add(cursor, content_offset)?,
                content_extent,
                interior_cross,
            )?;
            allocations[*index] = Some(ChildAllocation { slot, content });
            cursor = checked_add(cursor, slot_extent)?;
            // Do not add a trailing gap, particularly at the maximum extent.
            if position + 1 < visible.len() {
                cursor = checked_add(cursor, self.spacing)?;
            }
        }
        Ok(BoxAllocation {
            children: allocations,
            unused_main,
        })
    }

    fn axis_rectangle(
        &self,
        parent: PixelRect,
        main_offset: u32,
        main_extent: u32,
        cross_extent: u32,
    ) -> Result<PixelRect, BoxLayoutError> {
        let (offset_x, offset_y, width, height) = match self.orientation {
            BoxOrientation::Horizontal => {
                (main_offset, self.outer_padding, main_extent, cross_extent)
            }
            BoxOrientation::Vertical => {
                (self.outer_padding, main_offset, cross_extent, main_extent)
            }
        };
        let overflow = GeometryError::CoordinateOverflow;
        let x = parent
            .x()
            .checked_add(i64::from(offset_x))
            .ok_or(overflow)?;
        let y = parent
            .y()
            .checked_add(i64::from(offset_y))
            .ok_or(overflow)?;
        Ok(PixelRect::new(x, y, width, height)?)
    }
}

fn validate_size(value: u32) -> Result<(), BoxLayoutError> {
    if value > MAX_PIXEL_COUNT {
        Err(BoxLayoutError::SizeOutOfRange)
    } else {
        Ok(())
    }
}

fn bounded(value: Option<u32>) -> Result<u32, BoxLayoutError> {
    value
        .filter(|value| *value <= MAX_PIXEL_COUNT)
        .ok_or(BoxLayoutError::SizeOverflow)
}

fn checked_add(left: u32, right: u32) -> Result<u32, BoxLayoutError> {
    bounded(left.checked_add(right))
}

fn checked_multiply(left: u32, right: u32) -> Result<u32, BoxLayoutError> {
    bounded(left.checked_mul(right))
}

// Shared orientation dispatch uses each concrete control's existing layout policy,
// so changing the interface property also invalidates actual concrete geometry.
pub trait Orientable {
    type Error;

    fn get_orientation(&self) -> BoxOrientation;

    fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), Self::Error>;
}

impl Orientable for crate::widget_box::WidgetBox {
    type Error = crate::widget_box::WidgetBoxError;

    fn get_orientation(&self) -> BoxOrientation {
        self.snapshot().orientation
    }

    fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), Self::Error> {
        crate::widget_box::WidgetBox::set_orientation(self, orientation).map(|_| ())
    }
}

impl Orientable for crate::separator::Separator {
    type Error = crate::separator::SeparatorError;

    fn get_orientation(&self) -> BoxOrientation {
        self.orientation()
    }

    fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), Self::Error> {
        crate::separator::Separator::set_orientation(self, orientation).map(|_| ())
    }
}
