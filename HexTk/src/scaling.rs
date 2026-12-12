//! Module: hex_toolkit::scaling
//! Purpose: Convert logical integer geometry at exact fractional output scales.
//! Created: 2026-10-05
//! Architecture: Per-output render settings own this reduced rational scale.
//! Layout stays in logical units; rendering and native hit testing explicitly map
//! shared edges to physical pixels without discovering output settings.

use crate::geometry::{GeometryError, PixelRect};

/// A rejected fractional scale or mapped geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScalingError {
    ZeroRatio,
    GeometryOverflow,
    Geometry(GeometryError),
}

impl std::fmt::Display for ScalingError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "fractional scaling: {self:?}")
    }
}

impl std::error::Error for ScalingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

/// An exact positive logical-to-physical ratio in lowest terms, free of floating-point
/// accumulation. Specific to one output; it does not discover monitor settings.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ScaleFactor {
    numerator: u32,
    denominator: u32,
}

impl Default for ScaleFactor {
    fn default() -> Self {
        Self {
            numerator: 1,
            denominator: 1,
        }
    }
}

impl ScaleFactor {
    /// Validate and reduce a logical-to-physical scale ratio.
    pub fn new(numerator: u32, denominator: u32) -> Result<Self, ScalingError> {
        if numerator == 0 || denominator == 0 {
            return Err(ScalingError::ZeroRatio);
        }
        let mut divisor = numerator;
        let mut remainder = denominator;
        while remainder != 0 {
            (divisor, remainder) = (remainder, divisor % remainder);
        }
        Ok(Self {
            numerator: numerator / divisor,
            denominator: denominator / divisor,
        })
    }

    pub const fn numerator(self) -> u32 {
        self.numerator
    }

    pub const fn denominator(self) -> u32 {
        self.denominator
    }

    pub const fn inverse(self) -> Self {
        Self {
            numerator: self.denominator,
            denominator: self.numerator,
        }
    }

    /// Resolve a physical edge to the nearest logical integer with the same
    /// positive-infinity tie rule as forward layout snapping.
    pub fn unscale_edge(self, physical: i64) -> Result<i64, ScalingError> {
        self.inverse().snap_edge(physical)
    }

    /// Convert physical geometry between densities in one rounding step. The original
    /// physical value and its source ratio retain fractional logical detail.
    pub fn rescale_edge(self, physical: i64, target: Self) -> Result<i64, ScalingError> {
        let product =
            i128::from(physical) * i128::from(target.numerator) * i128::from(self.denominator);
        let divisor = i128::from(target.denominator) * i128::from(self.numerator);
        let floor = product.div_euclid(divisor);
        let remainder = product.rem_euclid(divisor);
        i64::try_from(floor + i128::from(remainder >= divisor - remainder))
            .map_err(|_| ScalingError::GeometryOverflow)
    }

    /// Map one shared edge to its nearest pixel; exact ties go toward positive infinity.
    /// Applying this to adjacent edges produces no rounding gaps or overlaps.
    pub fn snap_edge(self, logical: i64) -> Result<i64, ScalingError> {
        let product = i128::from(logical) * i128::from(self.numerator);
        let divisor = i128::from(self.denominator);
        let floor = product.div_euclid(divisor);
        let remainder = product.rem_euclid(divisor);
        let rounded = floor + i128::from(remainder >= divisor - remainder);
        i64::try_from(rounded).map_err(|_| ScalingError::GeometryOverflow)
    }

    /// Snap all edges consistently. PixelRect input coordinates are logical units
    /// here; the returned rectangle uses physical units. Tiny extents may become empty.
    pub fn snap_rect(self, logical: PixelRect) -> Result<PixelRect, ScalingError> {
        self.rect_from_edges(
            self.snap_edge(logical.x())?,
            self.snap_edge(logical.y())?,
            self.snap_edge(logical.right())?,
            self.snap_edge(logical.bottom())?,
        )
    }

    /// Expand nonempty damage outward so every touched physical pixel is covered.
    /// Empty axes remain empty. Adjacent outward damage may overlap intentionally.
    pub fn damage_rect(self, logical: PixelRect) -> Result<PixelRect, ScalingError> {
        let floor = |edge| self.directed_edge(edge, false);
        let ceil = |edge| self.directed_edge(edge, true);
        let left = floor(logical.x())?;
        let top = floor(logical.y())?;
        let right = if logical.width() == 0 {
            left
        } else {
            ceil(logical.right())?
        };
        let bottom = if logical.height() == 0 {
            top
        } else {
            ceil(logical.bottom())?
        };
        self.rect_from_edges(left, top, right, bottom)
    }

    /// Map an integer physical input coordinate to approximate logical units.
    /// This inverse is for input positions; geometry rounding uses exact integers.
    pub fn physical_to_logical(self, physical: i64) -> f64 {
        physical as f64 * f64::from(self.denominator) / f64::from(self.numerator)
    }

    fn directed_edge(self, edge: i64, upward: bool) -> Result<i64, ScalingError> {
        let product = i128::from(edge) * i128::from(self.numerator);
        let divisor = i128::from(self.denominator);
        let floor = product.div_euclid(divisor);
        let value = floor + i128::from(upward && product.rem_euclid(divisor) != 0);
        i64::try_from(value).map_err(|_| ScalingError::GeometryOverflow)
    }

    fn rect_from_edges(
        self,
        left: i64,
        top: i64,
        right: i64,
        bottom: i64,
    ) -> Result<PixelRect, ScalingError> {
        let width = u32::try_from(i128::from(right) - i128::from(left))
            .map_err(|_| ScalingError::GeometryOverflow)?;
        let height = u32::try_from(i128::from(bottom) - i128::from(top))
            .map_err(|_| ScalingError::GeometryOverflow)?;
        PixelRect::new(left, top, width, height).map_err(ScalingError::Geometry)
    }
}
