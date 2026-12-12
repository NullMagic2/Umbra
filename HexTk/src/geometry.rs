//! Module: hex_toolkit.geometry
//! Purpose: Validate pixel dimensions and overflow-safe clipping rectangles.
//! Created: 2026-10-05
//! Architecture: Rendering callers share these integer pixel contracts. This
//! module owns geometry only and does not allocate pixels or create windows.

use std::error::Error;
use std::fmt;

/// Maximum supported width or height, measured in physical pixels.
pub const MAX_PIXEL_DIMENSION: u32 = 16_384;

/// A rejected geometry representation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GeometryError {
    EmptyDimensions,
    DimensionTooLarge,
    CoordinateOverflow,
}

impl fmt::Display for GeometryError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::EmptyDimensions => "pixel dimensions must be nonzero",
            Self::DimensionTooLarge => "pixel dimensions exceed the supported side length",
            Self::CoordinateOverflow => "pixel coordinate arithmetic overflowed",
        })
    }
}

impl Error for GeometryError {}

/// Nonzero physical pixel dimensions bounded by MAX_PIXEL_DIMENSION per side.
/// Pixel counts use u64; bounds is the half-open rectangle at the origin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelDimensions {
    width: u32,
    height: u32,
}

impl PixelDimensions {
    pub fn new(width: u32, height: u32) -> Result<Self, GeometryError> {
        if width == 0 || height == 0 {
            return Err(GeometryError::EmptyDimensions);
        }
        if width > MAX_PIXEL_DIMENSION || height > MAX_PIXEL_DIMENSION {
            return Err(GeometryError::DimensionTooLarge);
        }
        Ok(Self { width, height })
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub const fn pixel_count(self) -> u64 {
        self.width as u64 * self.height as u64
    }

    pub fn bounds(self) -> PixelRect {
        PixelRect {
            x: 0,
            y: 0,
            width: self.width,
            height: self.height,
        }
    }
}

/// Half-open physical pixel rectangle with representable i64 endpoints; negative origins and empty
/// extents are valid. Right and bottom edges are excluded; implies no allocated storage.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PixelRect {
    x: i64,
    y: i64,
    width: u32,
    height: u32,
}

impl PixelRect {
    pub fn new(x: i64, y: i64, width: u32, height: u32) -> Result<Self, GeometryError> {
        x.checked_add(i64::from(width))
            .ok_or(GeometryError::CoordinateOverflow)?;
        y.checked_add(i64::from(height))
            .ok_or(GeometryError::CoordinateOverflow)?;
        Ok(Self {
            x,
            y,
            width,
            height,
        })
    }

    pub const fn x(self) -> i64 {
        self.x
    }

    pub const fn y(self) -> i64 {
        self.y
    }

    pub const fn width(self) -> u32 {
        self.width
    }

    pub const fn height(self) -> u32 {
        self.height
    }

    pub fn right(self) -> i64 {
        self.x + i64::from(self.width)
    }

    pub fn bottom(self) -> i64 {
        self.y + i64::from(self.height)
    }

    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }

    /// Intersect validated rectangles. Empty or touching rectangles return None.
    pub fn intersection(self, other: Self) -> Option<Self> {
        let left = self.x.max(other.x);
        let top = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if left >= right || top >= bottom {
            return None;
        }
        // Intersection extents cannot exceed either validated u32 extent.
        Some(Self {
            x: left,
            y: top,
            width: (right - left) as u32,
            height: (bottom - top) as u32,
        })
    }

    /// Translate both origins, rejecting coordinate or endpoint overflow.
    pub fn translated(self, offset_x: i64, offset_y: i64) -> Result<Self, GeometryError> {
        let x = self
            .x
            .checked_add(offset_x)
            .ok_or(GeometryError::CoordinateOverflow)?;
        let y = self
            .y
            .checked_add(offset_y)
            .ok_or(GeometryError::CoordinateOverflow)?;
        Self::new(x, y, self.width, self.height)
    }
}

/// GDK-compatible signed rectangle, distinct from validated renderer rectangles. Arithmetic widens
/// before checking; overflow is an error rather than upstream C's undefined behavior.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GdkRectangle {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl GdkRectangle {
    pub fn equal(&self, other: &Self) -> bool {
        self == other
    }

    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    fn from_edges(x: i32, y: i32, right: i64, bottom: i64) -> Result<Self, GeometryError> {
        let extent = |end: i64, start: i32| {
            i32::try_from(end - i64::from(start)).map_err(|_| GeometryError::CoordinateOverflow)
        };
        Ok(Self {
            x,
            y,
            width: extent(right, x)?,
            height: extent(bottom, y)?,
        })
    }

    pub fn intersect(&self, other: &Self) -> Result<Option<Self>, GeometryError> {
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        if right <= i64::from(x) || bottom <= i64::from(y) {
            return Ok(None);
        }
        Self::from_edges(x, y, right, bottom).map(Some)
    }

    pub fn intersect_into(
        &self,
        other: &Self,
        destination: &mut Self,
    ) -> Result<bool, GeometryError> {
        if let Some(intersection) = self.intersect(other)? {
            *destination = intersection;
            Ok(true)
        } else {
            destination.width = 0;
            destination.height = 0;
            Ok(false)
        }
    }

    pub fn union(&self, other: &Self) -> Result<Self, GeometryError> {
        Self::from_edges(
            self.x.min(other.x),
            self.y.min(other.y),
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        )
    }
}

/// Fractional application coordinates are distinct from integral physical pixels.
/// Backend conversion retains the exact positive rational scale until this view.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LogicalRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    pub fn from_native(rectangle: PixelRect, scale: crate::scaling::ScaleFactor) -> Self {
        Self {
            x: scale.physical_to_logical(rectangle.x()),
            y: scale.physical_to_logical(rectangle.y()),
            width: scale.physical_to_logical(i64::from(rectangle.width())),
            height: scale.physical_to_logical(i64::from(rectangle.height())),
        }
    }
}
