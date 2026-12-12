//! Module: hex_toolkit.vector_transform
//! Purpose: Apply explicit affine geometry and rational output scale to vector scenes.
//! Created: 2026-10-05
//! Architecture: Maps immutable paths without pixel snapping and applies exact rational
//! frame scaling before GPU packing. Binary64 affine arithmetic remains approximate.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::scaling::{ScaleFactor, ScalingError};
use crate::vector_path::{PathError, PathPoint};
use crate::vector_render::{
    VectorClipRect, VectorClippedFill, VectorClippedPaintFill, VectorCompositing, VectorCoverage,
    VectorFill, VectorPaintFill, VectorRenderError, VectorScene,
};
use std::fmt;

const AFFINE_COMPONENT_COUNT: usize = 6;

/// Checked matrix, transformed-coordinate, size or preparation failure.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VectorTransformError {
    NonFinite,
    /// Binary64 matrix arithmetic overflowed or cannot express an inverse.
    ArithmeticOverflow,
    /// Rounded determinant is zero; no pseudoinverse is invented.
    Singular,
    /// A rectangular clip cannot preserve half-open edges through this transform.
    /// Rotation, shear, reflection and axis exchange are explicitly unsupported.
    ClipTransformUnsupported,
    Path(PathError),
    Scaling(ScalingError),
    Geometry(GeometryError),
    Preparation(VectorRenderError),
}

impl fmt::Display for VectorTransformError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector transform rejected: {self:?}")
    }
}

impl std::error::Error for VectorTransformError {}

/// Binary64 affine transform mapping x'=xx*x+xy*y+dx, y'=yx*x+yy*y+dy.
/// Coefficients are finite; each composition/application validates its result.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorTransform {
    xx: f64,
    xy: f64,
    yx: f64,
    yy: f64,
    dx: f64,
    dy: f64,
}

impl Default for VectorTransform {
    fn default() -> Self {
        Self::IDENTITY
    }
}

impl VectorTransform {
    pub const IDENTITY: Self = Self {
        xx: 1.0,
        xy: 0.0,
        yx: 0.0,
        yy: 1.0,
        dx: 0.0,
        dy: 0.0,
    };

    /// Validate all six coefficients, including singular/reflecting matrices.
    pub fn new(
        xx: f64,
        xy: f64,
        yx: f64,
        yy: f64,
        dx: f64,
        dy: f64,
    ) -> Result<Self, VectorTransformError> {
        if [xx, xy, yx, yy, dx, dy]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(VectorTransformError::NonFinite);
        }
        Ok(Self {
            xx,
            xy,
            yx,
            yy,
            dx,
            dy,
        })
    }

    /// Owned coefficients in documented xx/xy/yx/yy/dx/dy order.
    pub const fn coefficients(self) -> [f64; AFFINE_COMPONENT_COUNT] {
        [self.xx, self.xy, self.yx, self.yy, self.dx, self.dy]
    }

    /// Construct finite translation in caller path units.
    pub fn translation(dx: f64, dy: f64) -> Result<Self, VectorTransformError> {
        Self::new(1.0, 0.0, 0.0, 1.0, dx, dy)
    }

    /// Construct independent axis scaling; zero collapse and reflection are explicit.
    pub fn scaling(x: f64, y: f64) -> Result<Self, VectorTransformError> {
        Self::new(x, 0.0, 0.0, y, 0.0, 0.0)
    }

    /// Construct Cartesian counterclockwise rotation from finite radians.
    /// Screen-down coordinates interpret the visible direction differently.
    pub fn rotation(radians: f64) -> Result<Self, VectorTransformError> {
        if !radians.is_finite() {
            return Err(VectorTransformError::NonFinite);
        }
        let (sine, cosine) = radians.sin_cos();
        Self::new(cosine, -sine, sine, cosine, 0.0, 0.0)
    }

    /// Approximate the existing exact rational scale as a geometry matrix.
    /// Frame edge snapping remains handled separately by ScaleFactor.
    pub fn from_scale(scale: ScaleFactor) -> Self {
        let ratio = f64::from(scale.numerator()) / f64::from(scale.denominator());
        Self {
            xx: ratio,
            yy: ratio,
            ..Self::IDENTITY
        }
    }

    /// Apply this transform first and next second; checked approximate composition.
    pub fn then(self, next: Self) -> Result<Self, VectorTransformError> {
        Self::new(
            next.xx * self.xx + next.xy * self.yx,
            next.xx * self.xy + next.xy * self.yy,
            next.yx * self.xx + next.yy * self.yx,
            next.yx * self.xy + next.yy * self.yy,
            next.xx * self.dx + next.xy * self.dy + next.dx,
            next.yx * self.dx + next.yy * self.dy + next.dy,
        )
        .map_err(|_| VectorTransformError::ArithmeticOverflow)
    }

    /// Invert the rounded binary64 matrix; underflowed determinant is explicitly singular.
    /// This provides no condition-number or exact inverse accuracy guarantee.
    pub fn inverse(self) -> Result<Self, VectorTransformError> {
        let determinant = self.xx * self.yy - self.xy * self.yx;
        if !determinant.is_finite() {
            return Err(VectorTransformError::ArithmeticOverflow);
        }
        if determinant == 0.0 {
            return Err(VectorTransformError::Singular);
        }
        Self::new(
            self.yy / determinant,
            -self.xy / determinant,
            -self.yx / determinant,
            self.xx / determinant,
            (self.xy * self.dy - self.yy * self.dx) / determinant,
            (self.yx * self.dx - self.xx * self.dy) / determinant,
        )
        .map_err(|_| VectorTransformError::ArithmeticOverflow)
    }

    /// Map one stored point and reject nonfinite/out-of-domain results.
    pub fn apply(self, point: PathPoint) -> Result<PathPoint, VectorTransformError> {
        PathPoint::new(
            self.xx * point.x() + self.xy * point.y() + self.dx,
            self.yx * point.x() + self.yy * point.y() + self.dy,
        )
        .map_err(VectorTransformError::Path)
    }

    /// Map a half-open rectangle through translation and nonnegative axis scales; zero scales give
    /// an empty clip. Other affine transforms reject instead of using a bounding box.
    pub fn apply_clip(self, clip: VectorClipRect) -> Result<VectorClipRect, VectorTransformError> {
        if self.xy != 0.0 || self.yx != 0.0 || self.xx < 0.0 || self.yy < 0.0 {
            return Err(VectorTransformError::ClipTransformUnsupported);
        }
        let [minimum_x, minimum_y, maximum_x, maximum_y] = clip.bounds();
        let minimum =
            self.apply(PathPoint::new(minimum_x, minimum_y).map_err(VectorTransformError::Path)?)?;
        let maximum =
            self.apply(PathPoint::new(maximum_x, maximum_y).map_err(VectorTransformError::Path)?)?;
        VectorClipRect::new(minimum.x(), minimum.y(), maximum.x(), maximum.y())
            .map_err(VectorTransformError::Preparation)
    }

    // Transform all four endpoints before outward integer rounding. This is a
    // conservative query/allocation box, not a replacement for the sample clip.
    pub fn pixel_bounds(self, rectangle: PixelRect) -> Result<PixelRect, VectorTransformError> {
        let mut minimum = [f64::INFINITY; 2];
        let mut maximum = [f64::NEG_INFINITY; 2];
        for [x, y] in [
            [rectangle.x(), rectangle.y()],
            [rectangle.right(), rectangle.y()],
            [rectangle.x(), rectangle.bottom()],
            [rectangle.right(), rectangle.bottom()],
        ] {
            let point = self
                .apply(PathPoint::new(x as f64, y as f64).map_err(VectorTransformError::Path)?)?;
            minimum[0] = minimum[0].min(point.x());
            minimum[1] = minimum[1].min(point.y());
            maximum[0] = maximum[0].max(point.x());
            maximum[1] = maximum[1].max(point.y());
        }
        let x = minimum[0].floor() as i64;
        let y = minimum[1].floor() as i64;
        if rectangle.is_empty() {
            return PixelRect::new(x, y, 0, 0).map_err(VectorTransformError::Geometry);
        }
        let width = u32::try_from(maximum[0].ceil() as i64 - x)
            .map_err(|_| VectorTransformError::ArithmeticOverflow)?;
        let height = u32::try_from(maximum[1].ceil() as i64 - y)
            .map_err(|_| VectorTransformError::ArithmeticOverflow)?;
        PixelRect::new(x, y, width, height).map_err(VectorTransformError::Geometry)
    }

    pub(crate) fn deviation_scale(self) -> Result<f64, VectorTransformError> {
        let bound = self.xx.hypot(self.xy).hypot(self.yx.hypot(self.yy));
        if !bound.is_finite() {
            return Err(VectorTransformError::ArithmeticOverflow);
        }
        Ok(bound)
    }
}

/// Owned logical-to-physical scene preparation with explicit scale/profile diagnostics.
#[derive(Debug)]
pub struct LogicalVectorScene {
    pub scene: VectorScene,
    /// Exact rational ratio used for frame edges; vertices use its f64 approximation.
    pub scale: ScaleFactor,
    pub logical_dimensions: PixelDimensions,
    /// Background conversion required destination gamut clipping before painting.
    pub background_gamut_clipped: bool,
}

impl LogicalVectorScene {
    /// Select sample compositing on this prepared physical scene; geometry is unchanged.
    pub fn with_compositing(mut self, compositing: VectorCompositing) -> Self {
        self.scene = self.scene.with_compositing(compositing);
        self
    }

    /// Scale each immutable logical path before GPU quantization without snapping vertices.
    pub fn prepare(
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorFill],
    ) -> Result<Self, VectorTransformError> {
        let fills = fills
            .iter()
            .map(|fill| (VectorPaintFill::from(fill.clone()), None));
        Self::prepare_entries(
            logical_dimensions,
            background,
            scale,
            output_profile,
            coverage,
            fills,
        )
    }

    /// Scale fractional half-open clips with the path vertices; only frame edges use rational
    /// nearest-edge snapping. No per-layer CPU cropping is introduced.
    pub fn prepare_clipped(
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorClippedFill],
    ) -> Result<Self, VectorTransformError> {
        let fills = fills
            .iter()
            .map(|fill| (VectorPaintFill::from(fill.fill.clone()), fill.clip));
        Self::prepare_entries(
            logical_dimensions,
            background,
            scale,
            output_profile,
            coverage,
            fills,
        )
    }

    /// Scale gradient parameter fields with the paths, not endpoint-only scaling.
    pub fn prepare_paints(
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorPaintFill],
    ) -> Result<Self, VectorTransformError> {
        let fills = fills.iter().map(|fill| (fill.clone(), None));
        Self::prepare_entries(
            logical_dimensions,
            background,
            scale,
            output_profile,
            coverage,
            fills,
        )
    }

    pub fn prepare_clipped_paints(
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorClippedPaintFill],
    ) -> Result<Self, VectorTransformError> {
        let fills = fills.iter().map(|fill| (fill.fill.clone(), fill.clip));
        Self::prepare_entries(
            logical_dimensions,
            background,
            scale,
            output_profile,
            coverage,
            fills,
        )
    }

    fn prepare_entries(
        logical_dimensions: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: impl Iterator<Item = (VectorPaintFill, Option<VectorClipRect>)>,
    ) -> Result<Self, VectorTransformError> {
        let snap = |edge: u32| {
            let edge = scale
                .snap_edge(i64::from(edge))
                .map_err(VectorTransformError::Scaling)?;
            u32::try_from(edge).map_err(|_| VectorTransformError::ArithmeticOverflow)
        };
        let dimensions = PixelDimensions::new(
            snap(logical_dimensions.width())?,
            snap(logical_dimensions.height())?,
        )
        .map_err(VectorTransformError::Geometry)?;
        let transform = VectorTransform::from_scale(scale);
        let physical = fills
            .map(|(fill, clip)| {
                Ok(VectorClippedPaintFill {
                    fill: fill.transformed(transform)?,
                    clip: clip.map(|clip| transform.apply_clip(clip)).transpose()?,
                })
            })
            .collect::<Result<Vec<_>, VectorTransformError>>()?;
        let conversion = background.convert(output_profile);
        let scene = VectorScene::prepare_clipped_paints(
            dimensions,
            conversion.color.to_pixel(),
            output_profile,
            coverage,
            &physical,
        )
        .map_err(VectorTransformError::Preparation)?;
        Ok(Self {
            scene,
            scale,
            logical_dimensions,
            background_gamut_clipped: conversion.gamut_clipped,
        })
    }
}
