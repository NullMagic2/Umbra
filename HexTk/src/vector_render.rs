//! Module: hex_toolkit.vector_render
//! Purpose: Prepare immutable ordered vector fills for a compute renderer.
//! Created: 2026-10-05
//! Architecture: Packs flattened geometry and destination-linear paints for CPU/GPU
//! rasterizers. Quantized GPU geometry is approximate; exact path math stays in vector_path.
//! Affine clips keep their source rectangle and inverse map per sample. Shared CPU/Vulkan packing
//! qualifies rounded coefficients. Immutable image crops pack premultiplied texels with explicit
//! affine, filter, extension and interpolation policies.

#![deny(unsafe_code)]

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{PixelDimensions, PixelRect};
use crate::surface::{MAX_SURFACE_PIXELS, RgbaPixel};
use crate::vector_path::{
    FlattenedPath, PathCoverageMask, PathFillRule, PathPoint, PathSubpixelOrder,
};
use crate::vector_transform::{VectorTransform, VectorTransformError};
use std::fmt;
use std::sync::Arc;

/// Maximum ordered path fills; the packed job prefix reserves this many records.
pub const MAX_VECTOR_FILL_JOBS: usize = 1024;
/// Maximum fill edges retained across all jobs, including closure/degenerate edges.
pub const MAX_VECTOR_GPU_EDGES: usize = 32_768;
/// Maximum absolute path coordinate accepted before f32 GPU conversion.
pub const MAX_VECTOR_GPU_COORDINATE: f64 = 65_536.0;
/// Maximum destination-primary linear paint component magnitude.
pub const MAX_VECTOR_LINEAR_COMPONENT: f64 = 16.0;
/// Pixel extent of ordered candidate bins; winding edges remain whole.
pub const VECTOR_TILE_SIDE: u32 = 32;
/// Maximum tile records prepared before selecting the flat execution path.
pub const MAX_VECTOR_TILES: usize = 16_384;
/// Maximum ordered job references across all tiles before selecting the flat path.
pub const MAX_VECTOR_TILE_REFERENCES: usize = 65_536;
// A legacy gradient may need two synthetic endpoint stops after normalization.
pub const MAX_VECTOR_GRADIENT_STOPS: usize = 4098;
pub const MAX_VECTOR_SCENE_GRADIENT_STOPS: usize = MAX_VECTOR_GRADIENT_STOPS;
/// Maximum copied crop texels per scene; repeated crops are charged separately.
pub const MAX_VECTOR_IMAGE_TEXELS: usize = 1024 * 1024;
// The image header starts with VectorTransform's six inverse coefficients,
// followed by crop dimensions and policy words; texels are premultiplied RGBA.
pub(crate) const VECTOR_IMAGE_FLAG: u32 = 32;
pub(crate) const VECTOR_IMAGE_XX_WORD: usize = 0;
pub(crate) const VECTOR_IMAGE_XY_WORD: usize = VECTOR_IMAGE_XX_WORD + 1;
pub(crate) const VECTOR_IMAGE_YX_WORD: usize = VECTOR_IMAGE_XY_WORD + 1;
pub(crate) const VECTOR_IMAGE_YY_WORD: usize = VECTOR_IMAGE_YX_WORD + 1;
pub(crate) const VECTOR_IMAGE_DX_WORD: usize = VECTOR_IMAGE_YY_WORD + 1;
pub(crate) const VECTOR_IMAGE_DY_WORD: usize = VECTOR_IMAGE_DX_WORD + 1;
pub(crate) const VECTOR_IMAGE_WIDTH_WORD: usize = VECTOR_IMAGE_DY_WORD + 1;
pub(crate) const VECTOR_IMAGE_HEIGHT_WORD: usize = VECTOR_IMAGE_WIDTH_WORD + 1;
pub(crate) const VECTOR_IMAGE_EXTEND_WORD: usize = VECTOR_IMAGE_HEIGHT_WORD + 1;
pub(crate) const VECTOR_IMAGE_FILTER_WORD: usize = VECTOR_IMAGE_EXTEND_WORD + 1;
pub(crate) const VECTOR_IMAGE_INTERPOLATION_WORD: usize = VECTOR_IMAGE_FILTER_WORD + 1;
pub(crate) const VECTOR_IMAGE_SOURCE_P3_WORD: usize = VECTOR_IMAGE_INTERPOLATION_WORD + 1;
pub(crate) const VECTOR_IMAGE_HEADER_WORDS: usize = VECTOR_IMAGE_SOURCE_P3_WORD + 1;
pub(crate) const VECTOR_IMAGE_TEXEL_WORDS: usize = 4;
pub(crate) const VECTOR_IMAGE_PAD: u32 = 0;
pub(crate) const VECTOR_IMAGE_TRANSPARENT: u32 = 1;
pub(crate) const VECTOR_IMAGE_REPEAT: u32 = 2;
pub(crate) const VECTOR_IMAGE_REFLECT: u32 = 3;
pub(crate) const VECTOR_RULE_MASK: u32 = 1;
pub(crate) const VECTOR_GRADIENT_FLAG: u32 = 2;
pub(crate) const VECTOR_GRADIENT_HEADER_WORDS: usize = 5;
pub(crate) const VECTOR_RADIAL_GRADIENT_FLAG: u32 = 4;
pub(crate) const VECTOR_RADIAL_AXIS_X_WORD: usize = VECTOR_GRADIENT_HEADER_WORDS;
pub(crate) const VECTOR_RADIAL_AXIS_Y_WORD: usize = VECTOR_RADIAL_AXIS_X_WORD + 1;
pub(crate) const VECTOR_RADIAL_HEADER_WORDS: usize = VECTOR_RADIAL_AXIS_Y_WORD + 1;
pub(crate) const VECTOR_TWO_CIRCLE_FLAG: u32 = 8;
pub(crate) const VECTOR_ENCODED_GRADIENT_FLAG: u32 = 16;
// Per-path coverage policy bits: center-only sampling, or a subpixel stripe order code
// (1 RGB, 2 BGR, 3 VRGB, 4 VBGR) shifted into the rule word.
pub(crate) const VECTOR_CENTER_COVERAGE_FLAG: u32 = 64;
pub(crate) const VECTOR_SUBPIXEL_SHIFT: u32 = 7;
pub(crate) const VECTOR_SUBPIXEL_MASK: u32 = 7 << VECTOR_SUBPIXEL_SHIFT;
pub(crate) const VECTOR_SUBPIXEL_RGB: u32 = 1;
pub(crate) const VECTOR_SUBPIXEL_BGR: u32 = 2;
pub(crate) const VECTOR_SUBPIXEL_VRGB: u32 = 3;
pub(crate) const VECTOR_SUBPIXEL_VBGR: u32 = 4;
/// Stripes per pixel along the subpixel axis.
pub(crate) const VECTOR_SUBPIXEL_STRIPES: usize = 3;
/// FreeType's default five-tap LCD filter (8, 77, 86, 77, 8 out of 256) over stripe coverage.
pub(crate) const VECTOR_SUBPIXEL_FILTER: [f64; 5] = [
    8.0 / 256.0,
    77.0 / 256.0,
    86.0 / 256.0,
    77.0 / 256.0,
    8.0 / 256.0,
];
/// Cross-axis sample positions within a pixel for each stripe coverage query.
pub(crate) const VECTOR_SUBPIXEL_CROSS_SAMPLES: [f64; 2] = [0.25, 0.75];
/// Pixels a filtered subpixel path may color beyond its geometry along the stripe axis.
const VECTOR_SUBPIXEL_REACH: f32 = 2.0;
pub(crate) const VECTOR_CIRCLE_DELTA_X_WORD: usize = VECTOR_RADIAL_HEADER_WORDS;
pub(crate) const VECTOR_CIRCLE_DELTA_Y_WORD: usize = VECTOR_CIRCLE_DELTA_X_WORD + 1;
pub(crate) const VECTOR_CIRCLE_RADIUS_WORD: usize = VECTOR_CIRCLE_DELTA_Y_WORD + 1;
pub(crate) const VECTOR_CIRCLE_RADIUS_DELTA_WORD: usize = VECTOR_CIRCLE_RADIUS_WORD + 1;
pub(crate) const VECTOR_TWO_CIRCLE_HEADER_WORDS: usize = VECTOR_CIRCLE_RADIUS_DELTA_WORD + 1;
pub(crate) const VECTOR_GRADIENT_STOP_WORDS: usize = 5;
pub(crate) const VECTOR_GRADIENT_ORIGIN_X_WORD: usize = 0;
pub(crate) const VECTOR_GRADIENT_ORIGIN_Y_WORD: usize = 1;
pub(crate) const VECTOR_GRADIENT_AXIS_X_WORD: usize = 2;
pub(crate) const VECTOR_GRADIENT_AXIS_Y_WORD: usize = 3;
pub(crate) const VECTOR_GRADIENT_SPREAD_WORD: usize = 4;
pub(crate) const VECTOR_GRADIENT_OFFSET_WORD: usize = 0;
pub(crate) const VECTOR_GRADIENT_RED_WORD: usize = 1;
pub(crate) const VECTOR_GRADIENT_GREEN_WORD: usize = 2;
pub(crate) const VECTOR_GRADIENT_BLUE_WORD: usize = 3;
pub(crate) const VECTOR_GRADIENT_ALPHA_WORD: usize = 4;
pub(crate) const VECTOR_RULE_WORD: usize = 6;
pub(crate) const VECTOR_PAINT_FIRST_WORD: usize = 7;
pub(crate) const VECTOR_GRADIENT_PAD: u32 = 0;
pub(crate) const VECTOR_GRADIENT_REPEAT: u32 = 1;
pub(crate) const VECTOR_GRADIENT_REFLECT: u32 = 2;
const VECTOR_QUADRATIC_ROUNDING_FACTOR: f64 = 16.0;
pub(crate) const VECTOR_BIN_MODE_WORD: usize = 0;
pub(crate) const VECTOR_BIN_COLUMNS_WORD: usize = 1;
const VECTOR_BIN_TOTAL_TILES_WORD: usize = 2;
const VECTOR_BIN_TOTAL_REFERENCES_WORD: usize = 3;
pub(crate) const VECTOR_BIN_HEADER_WORDS: usize = VECTOR_BIN_TOTAL_REFERENCES_WORD + 1;
pub(crate) const VECTOR_BIN_START_WORD: usize = 0;
pub(crate) const VECTOR_BIN_COUNT_WORD: usize = 1;
pub(crate) const VECTOR_BIN_TILE_WORDS: usize = VECTOR_BIN_COUNT_WORD + 1;
pub(crate) const VECTOR_BIN_ENABLED: u32 = 1;
pub(crate) const VECTOR_LINEAR_SAMPLES: u32 = 2;
pub(crate) const FIRST_EDGE_WORD: usize = 4;
pub(crate) const EDGE_COUNT_WORD: usize = 5;
const OPACITY_WORD: usize = 10;
// The fixed job prefix retains legacy paint/edge offsets. Its suffix owns six
// inverse coefficients and four original clip edges shared by CPU and Vulkan.
pub(crate) const VECTOR_AFFINE_CLIP_START: usize = 12;
pub(crate) const VECTOR_AFFINE_CLIP_MATRIX_WORDS: usize = 6;
pub(crate) const VECTOR_AFFINE_CLIP_WORDS: usize = VECTOR_AFFINE_CLIP_MATRIX_WORDS + 4;
pub(crate) const VECTOR_JOB_WORDS: usize = VECTOR_AFFINE_CLIP_START + VECTOR_AFFINE_CLIP_WORDS;
const MAX_VECTOR_AFFINE_PROJECTION: f64 = f32::MAX as f64 / 4.0;
/// Clip flags precede the optional affine inverse and original rectangle payload.
pub(crate) const VECTOR_CLIP_POLICY_WORD: usize = 11;
pub(crate) const VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE: u32 = 1;
pub(crate) const VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE: u32 = 2;
pub(crate) const VECTOR_CLIP_EMPTY: u32 = 4;
pub(crate) const VECTOR_CLIP_AFFINE: u32 = 8;
/// Packed edge consists of start x/y and end x/y binary32 words.
pub(crate) const VECTOR_EDGE_WORDS: usize = 4;
/// Prefix reserved for jobs so all edge addresses are independent of job count.
pub(crate) const VECTOR_JOB_PREFIX_WORDS: usize = MAX_VECTOR_FILL_JOBS * VECTOR_JOB_WORDS;
const RULE_NONZERO: u32 = 0;
const RULE_EVENODD: u32 = 1;

pub(crate) const VECTOR_CENTER_SAMPLES: [[f64; 2]; 1] = [[0.5, 0.5]];
pub(crate) const VECTOR_FOUR_SAMPLES: [[f64; 2]; 4] =
    [[0.25, 0.25], [0.75, 0.25], [0.25, 0.75], [0.75, 0.75]];

/// Explicit sample coverage in physical pixel coordinates, without guessing scale.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorCoverage {
    /// One query at each pixel center; binary coverage, without antialiasing.
    #[default]
    Center,
    /// Four fixed samples at quarter/three-quarter pixel positions.
    FourSamples,
}

impl VectorCoverage {
    pub(crate) const fn offsets(self) -> &'static [[f64; 2]] {
        match self {
            Self::Center => &VECTOR_CENTER_SAMPLES,
            Self::FourSamples => &VECTOR_FOUR_SAMPLES,
        }
    }

    /// Number of deterministic shader point queries per output pixel and path.
    pub const fn samples(self) -> u32 {
        match self {
            Self::Center => 1,
            Self::FourSamples => 4,
        }
    }
}

/// Ordered compositing policy, independent of geometry sampling and tile admission. LinearSamples
/// keeps premultiplied working-primary values per sample until one final resolve.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorCompositing {
    /// Average each layer's coverage and encode that layer to eight bits.
    #[default]
    QuantizedLayers,
    /// Composite each covered sample in linear light and encode once per pixel.
    LinearSamples,
}

/// Fractional axis-aligned half-open sample clip in path units: minimum edges include samples,
/// maximum edges exclude; empty rectangles keep none. Not a curved/CSS clip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorClipRect {
    bounds: [f64; 4],
}

impl VectorClipRect {
    /// Validate minimum x/y and maximum x/y without rounding or integer snapping.
    /// Reversed/nonfinite edges reject; equal edges describe an empty rectangle.
    pub fn new(
        minimum_x: f64,
        minimum_y: f64,
        maximum_x: f64,
        maximum_y: f64,
    ) -> Result<Self, VectorRenderError> {
        let bounds = [minimum_x, minimum_y, maximum_x, maximum_y];
        if bounds.iter().any(|coordinate| !coordinate.is_finite())
            || minimum_x > maximum_x
            || minimum_y > maximum_y
        {
            return Err(VectorRenderError::InvalidClipBounds);
        }
        if bounds
            .iter()
            .any(|coordinate| coordinate.abs() > MAX_VECTOR_GPU_COORDINATE)
        {
            return Err(VectorRenderError::CoordinateLimit);
        }
        Ok(Self { bounds })
    }

    /// Retain the exact integer rectangle edges within the bounded clip domain.
    pub fn from_rect(rectangle: PixelRect) -> Result<Self, VectorRenderError> {
        Self::new(
            rectangle.x() as f64,
            rectangle.y() as f64,
            rectangle.right() as f64,
            rectangle.bottom() as f64,
        )
    }

    pub const fn bounds(self) -> [f64; 4] {
        self.bounds
    }

    pub const fn is_empty(self) -> bool {
        self.bounds[0] == self.bounds[2] || self.bounds[1] == self.bounds[3]
    }

    /// Intersect clips without dropping an empty intersection or inventing an
    /// unclipped result. Finite admitted endpoints stay within the shared domain.
    pub fn intersection(self, other: Self) -> Self {
        let minimum_x = self.bounds[0].max(other.bounds[0]);
        let minimum_y = self.bounds[1].max(other.bounds[1]);
        Self {
            bounds: [
                minimum_x,
                minimum_y,
                self.bounds[2].min(other.bounds[2]).max(minimum_x),
                self.bounds[3].min(other.bounds[3]).max(minimum_y),
            ],
        }
    }

    /// Half-open binary64 containment for caller geometry/input policy. Prepared
    /// CPU/GPU rasterization instead uses the explicitly quantized stored edges.
    pub fn contains(self, x: f64, y: f64) -> bool {
        x >= self.bounds[0] && y >= self.bounds[1] && x < self.bounds[2] && y < self.bounds[3]
    }
}

// The original half-open rectangle stays authoritative under reflection, shear or rotation;
// sampling uses its inverse map. Quantized at scene preparation; unsafe projections fail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorAffineClip {
    rectangle: VectorClipRect,
    transform: VectorTransform,
    inverse: VectorTransform,
}

impl VectorAffineClip {
    pub fn new(
        rectangle: VectorClipRect,
        transform: VectorTransform,
    ) -> Result<Self, VectorTransformError> {
        Ok(Self {
            rectangle,
            transform,
            inverse: transform.inverse()?,
        })
    }

    pub const fn rectangle(self) -> VectorClipRect {
        self.rectangle
    }

    pub const fn transform(self) -> VectorTransform {
        self.transform
    }

    fn axis_rectangle(self) -> Option<VectorClipRect> {
        self.transform.apply_clip(self.rectangle).ok()
    }

    pub const fn inverse(self) -> VectorTransform {
        self.inverse
    }

    pub fn contains(self, point: PathPoint) -> bool {
        let [xx, xy, yx, yy, dx, dy] = self.inverse.coefficients();
        self.rectangle.contains(
            xx * point.x() + xy * point.y() + dx,
            yx * point.x() + yy * point.y() + dy,
        )
    }
}

/// One immutable flattened path and straight encoded, profile-tagged fill color.
#[derive(Clone, Debug)]
pub struct VectorFill {
    pub path: Arc<FlattenedPath>,
    pub color: ProfiledColor,
    pub rule: PathFillRule,
}

impl VectorFill {
    /// Copies transformed immutable path geometry preserving paint and winding. A failed
    /// transformation publishes nothing and leaves this fill unchanged.
    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        if transform == VectorTransform::IDENTITY {
            return Ok(self.clone());
        }
        Ok(Self {
            path: Arc::new(self.path.transformed(transform)?),
            color: self.color,
            rule: self.rule,
        })
    }

    /// Attach a fractional per-sample rectangle without modifying the owned path.
    pub fn with_clip(self, clip: VectorClipRect) -> VectorClippedFill {
        VectorClippedFill {
            fill: self,
            clip: Some(clip),
        }
    }

    /// Explicitly adapt this existing fill to a clipping-aware scene without a clip.
    pub fn unclipped(self) -> VectorClippedFill {
        VectorClippedFill {
            fill: self,
            clip: None,
        }
    }

    /// Consumes owned stroke geometry as one NonZero fill, avoiding repeated alpha where pieces
    /// overlap; VectorScene checks GPU limits later. EvenOdd would cancel overlapping pieces.
    pub fn from_stroke(stroke: crate::vector_stroke::StrokeGeometry, color: ProfiledColor) -> Self {
        Self {
            path: Arc::new(stroke.into_flattened()),
            color,
            rule: PathFillRule::NonZero,
        }
    }
}

/// Explicit user-space linear paint, independent of CSS/SVG parsing: stops nondecreasing in [0,1],
/// last coincident stop wins. Subnormal gaps refused. Conventions: W3C SVG2 paint servers.
#[derive(Clone, Debug)]
pub struct VectorLinearGradient {
    origin: [f64; 2],
    axis: [f64; 2],
    spread: VectorGradientSpread,
    stops: Arc<[VectorGradientStop]>,
    interpolation: VectorGradientInterpolation,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct VectorGradientStop {
    pub offset: f64,
    pub color: ProfiledColor,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorGradientSpread {
    Pad,
    Repeat,
    Reflect,
}

/// EncodedSrgb interpolates encoded channels and alpha independently, then decodes and
/// premultiplies; LinearLight keeps the renderer's premultiplied working-space policy.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorGradientInterpolation {
    #[default]
    LinearLight,
    EncodedSrgb,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorGradientError {
    StopLimit,
    InvalidStops,
    InvalidLine,
    InvalidRadial,
    ProjectionLimit,
    InterpolationProfile,
}

impl fmt::Display for VectorGradientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector gradient rejected: {self:?}")
    }
}

impl std::error::Error for VectorGradientError {}

fn gradient_transform_error(error: VectorGradientError) -> VectorTransformError {
    VectorTransformError::Preparation(VectorRenderError::Gradient(error))
}

// Map a gradient origin and inverse-transform its parameter rows into the destination space.
fn transform_gradient_rows<const N: usize>(
    origin: [f64; 2],
    rows: [[f64; 2]; N],
    transform: VectorTransform,
) -> Result<([f64; 2], [[f64; 2]; N]), VectorTransformError> {
    let [xx, xy, yx, yy, _, _] = transform.inverse()?.coefficients();
    let point = transform
        .apply(PathPoint::new(origin[0], origin[1]).map_err(VectorTransformError::Path)?)?;
    Ok((
        [point.x(), point.y()],
        rows.map(|row| [row[0] * xx + row[1] * yx, row[0] * xy + row[1] * yy]),
    ))
}

impl VectorLinearGradient {
    pub fn new(
        start: PathPoint,
        end: PathPoint,
        spread: VectorGradientSpread,
        stops: Vec<VectorGradientStop>,
    ) -> Result<Self, VectorGradientError> {
        validate_gradient_stops(&stops)?;
        let origin = [start.x(), start.y()];
        let direction = [end.x() - start.x(), end.y() - start.y()];
        let length_squared = direction[0] * direction[0] + direction[1] * direction[1];
        if !length_squared.is_finite()
            || length_squared == 0.0
            || [start.x(), start.y(), end.x(), end.y()]
                .into_iter()
                .any(|value| value.abs() > MAX_VECTOR_GPU_COORDINATE)
        {
            return Err(VectorGradientError::InvalidLine);
        }
        let axis = direction.map(|value| value / length_squared);
        validate_gradient_axis(origin, axis)?;
        Ok(Self {
            origin,
            axis,
            spread,
            stops: stops.into(),
            interpolation: VectorGradientInterpolation::LinearLight,
        })
    }

    pub fn stops(&self) -> &[VectorGradientStop] {
        &self.stops
    }

    pub const fn spread(&self) -> VectorGradientSpread {
        self.spread
    }

    pub const fn interpolation(&self) -> VectorGradientInterpolation {
        self.interpolation
    }

    pub fn with_interpolation(
        mut self,
        interpolation: VectorGradientInterpolation,
    ) -> Result<Self, VectorGradientError> {
        validate_interpolation(&self.stops, interpolation)?;
        self.interpolation = interpolation;
        Ok(self)
    }

    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let (origin, [axis]) = transform_gradient_rows(self.origin, [self.axis], transform)?;
        validate_gradient_axis(origin, axis).map_err(gradient_transform_error)?;
        Ok(Self {
            origin,
            axis,
            ..self.clone()
        })
    }
}

fn validate_gradient_stops(stops: &[VectorGradientStop]) -> Result<(), VectorGradientError> {
    if stops.len() < 2 || stops.len() > MAX_VECTOR_GRADIENT_STOPS {
        return Err(VectorGradientError::StopLimit);
    }
    if stops.first().is_none_or(|stop| stop.offset != 0.0)
        || stops.last().is_none_or(|stop| stop.offset != 1.0)
        || stops
            .iter()
            .any(|stop| !stop.offset.is_finite() || !(0.0..=1.0).contains(&stop.offset))
        || stops.windows(2).any(|pair| {
            pair[0].offset > pair[1].offset
                || (pair[0].offset < pair[1].offset
                    && (pair[1].offset as f32 - pair[0].offset as f32) < f32::MIN_POSITIVE)
        })
    {
        return Err(VectorGradientError::InvalidStops);
    }
    Ok(())
}

fn validate_interpolation(
    stops: &[VectorGradientStop],
    interpolation: VectorGradientInterpolation,
) -> Result<(), VectorGradientError> {
    if interpolation == VectorGradientInterpolation::EncodedSrgb
        && stops
            .iter()
            .any(|stop| stop.color.profile() != RgbProfile::Srgb)
    {
        return Err(VectorGradientError::InterpolationProfile);
    }
    Ok(())
}

/// Radial paint owns one centered circle or two interpolated circles. Inverse axes preserve affine
/// ellipses and shear; two-circle roots need a nonnegative radius. EncodedSrgb is explicit legacy.
#[derive(Clone, Debug)]
pub struct VectorRadialGradient {
    origin: [f64; 2],
    axes: [[f64; 2]; 2],
    spread: VectorGradientSpread,
    stops: Arc<[VectorGradientStop]>,
    circles: Option<[f64; 4]>,
    interpolation: VectorGradientInterpolation,
}

impl VectorRadialGradient {
    pub fn new(
        center: PathPoint,
        radius: f64,
        spread: VectorGradientSpread,
        stops: Vec<VectorGradientStop>,
    ) -> Result<Self, VectorGradientError> {
        validate_gradient_stops(&stops)?;
        if !radius.is_finite() || radius <= 0.0 || radius > MAX_VECTOR_GPU_COORDINATE {
            return Err(VectorGradientError::InvalidRadial);
        }
        let origin = [center.x(), center.y()];
        let inverse_radius = radius.recip();
        let axes = [[inverse_radius, 0.0], [0.0, inverse_radius]];
        validate_radial_axes(origin, axes)?;
        Ok(Self {
            origin,
            axes,
            spread,
            stops: stops.into(),
            circles: None,
            interpolation: VectorGradientInterpolation::LinearLight,
        })
    }

    /// Both circles share one pattern space; normalization bounds the quadratic coefficients. Equal
    /// circles have no root. Root selection follows Pixman 0.46.4 (MIT, Pixman contributors).
    pub fn new_two_circle(
        start: PathPoint,
        start_radius: f64,
        end: PathPoint,
        end_radius: f64,
        spread: VectorGradientSpread,
        stops: Vec<VectorGradientStop>,
    ) -> Result<Self, VectorGradientError> {
        validate_gradient_stops(&stops)?;
        if [start_radius, end_radius]
            .into_iter()
            .any(|r| !r.is_finite() || r < 0.0 || r > MAX_VECTOR_GPU_COORDINATE)
            || [end.x(), end.y()]
                .into_iter()
                .any(|v| v.abs() > MAX_VECTOR_GPU_COORDINATE)
        {
            return Err(VectorGradientError::InvalidRadial);
        }
        let origin = [start.x(), start.y()];
        let delta = [end.x() - start.x(), end.y() - start.y()];
        let scale = delta[0]
            .abs()
            .max(delta[1].abs())
            .max(start_radius)
            .max(end_radius);
        let scale = if scale == 0.0 { 1.0 } else { scale };
        let axes = [[scale.recip(), 0.0], [0.0, scale.recip()]];
        validate_radial_axes(origin, axes)?;
        Ok(Self {
            origin,
            axes,
            spread,
            stops: stops.into(),
            circles: Some([
                delta[0] / scale,
                delta[1] / scale,
                start_radius / scale,
                (end_radius - start_radius) / scale,
            ]),
            interpolation: VectorGradientInterpolation::LinearLight,
        })
    }

    pub fn stops(&self) -> &[VectorGradientStop] {
        &self.stops
    }

    pub const fn spread(&self) -> VectorGradientSpread {
        self.spread
    }

    pub const fn interpolation(&self) -> VectorGradientInterpolation {
        self.interpolation
    }

    pub fn with_interpolation(
        mut self,
        interpolation: VectorGradientInterpolation,
    ) -> Result<Self, VectorGradientError> {
        validate_interpolation(&self.stops, interpolation)?;
        self.interpolation = interpolation;
        Ok(self)
    }

    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let (origin, axes) = transform_gradient_rows(self.origin, self.axes, transform)?;
        validate_radial_axes(origin, axes).map_err(gradient_transform_error)?;
        Ok(Self {
            origin,
            axes,
            ..self.clone()
        })
    }
}

fn validate_radial_axes(origin: [f64; 2], axes: [[f64; 2]; 2]) -> Result<(), VectorGradientError> {
    for axis in axes {
        validate_gradient_axis(origin, axis).map_err(|_| VectorGradientError::InvalidRadial)?;
    }
    let original_determinant = axes[0][0] * axes[1][1] - axes[0][1] * axes[1][0];
    if !original_determinant.is_finite() || original_determinant == 0.0 {
        return Err(VectorGradientError::InvalidRadial);
    }
    let packed = axes.map(|row| row.map(|value| value as f32));
    let determinant = packed[0][0] * packed[1][1] - packed[0][1] * packed[1][0];
    if !determinant.is_finite() || determinant.abs() < f32::MIN_POSITIVE {
        return Err(VectorGradientError::InvalidRadial);
    }
    Ok(())
}

fn validate_gradient_axis(origin: [f64; 2], axis: [f64; 2]) -> Result<(), VectorGradientError> {
    if origin
        .iter()
        .any(|value| !value.is_finite() || value.abs() > MAX_VECTOR_GPU_COORDINATE)
        || axis.iter().any(|value| {
            !value.is_finite()
                || value.abs() > MAX_VECTOR_GPU_COORDINATE
                || (*value != 0.0 && (*value as f32).abs() < f32::MIN_POSITIVE)
        })
        || axis == [0.0; 2]
    {
        return Err(VectorGradientError::InvalidLine);
    }
    Ok(())
}

fn validate_circle_spread(
    circles: [f32; 4],
    maximum_projection: f64,
    spread: VectorGradientSpread,
) -> Result<(), VectorGradientError> {
    if spread == VectorGradientSpread::Pad {
        return Ok(());
    }
    let [dx, dy, radius, dr] = circles.map(f64::from);
    let squared_delta = dx * dx + dy * dy;
    let a = squared_delta - dr * dr;
    let margin =
        (squared_delta + dr * dr) * f64::from(f32::EPSILON) * VECTOR_QUADRATIC_ROUNDING_FACTOR;
    let minimum_a = a.abs() - margin;
    if minimum_a <= 0.0 {
        return Err(VectorGradientError::ProjectionLimit);
    }
    let b = maximum_projection * squared_delta.sqrt() + (radius * dr).abs();
    let c = maximum_projection * maximum_projection + radius * radius;
    let maximum_parameter = (b + (b * b + (a.abs() + margin) * c).sqrt()) / minimum_a;
    if !maximum_parameter.is_finite() || maximum_parameter > MAX_VECTOR_GPU_COORDINATE {
        return Err(VectorGradientError::ProjectionLimit);
    }
    Ok(())
}
/// Per-axis image boundary policy. Transparent extension applies to individual
/// filter taps, so bilinear samples retain partial coverage at an image edge.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorImageExtend {
    #[default]
    Pad,
    Transparent,
    Repeat,
    Reflect,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorImageFilter {
    Nearest,
    #[default]
    Bilinear,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum VectorImageInterpolation {
    #[default]
    LinearLight,
    EncodedSource,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum VectorImageError {
    InvalidCrop,
    Transform(VectorTransformError),
}

impl fmt::Display for VectorImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector image rejected: {self:?}")
    }
}

impl std::error::Error for VectorImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Transform(error) => Some(error),
            _ => None,
        }
    }
}

/// Immutable image crop with pixel-edge coordinates in path space, (0,0) at its top-left edge.
/// Cropping is a true sampling boundary, not a geometry clip; work is checked at preparation.
#[derive(Clone, Debug)]
pub struct VectorImagePaint {
    pixels: Arc<crate::image::ImagePixels>,
    crop: PixelRect,
    inverse: VectorTransform,
    extend: VectorImageExtend,
    filter: VectorImageFilter,
    interpolation: VectorImageInterpolation,
}

impl VectorImagePaint {
    pub fn new(
        pixels: Arc<crate::image::ImagePixels>,
        crop: PixelRect,
        image_to_path: VectorTransform,
        extend: VectorImageExtend,
        filter: VectorImageFilter,
        interpolation: VectorImageInterpolation,
    ) -> Result<Self, VectorImageError> {
        let dimensions = pixels.dimensions();
        if crop.is_empty()
            || crop.x() < 0
            || crop.y() < 0
            || crop.right() > i64::from(dimensions.width())
            || crop.bottom() > i64::from(dimensions.height())
        {
            return Err(VectorImageError::InvalidCrop);
        }
        let inverse = image_to_path
            .inverse()
            .map_err(VectorImageError::Transform)?;
        Ok(Self {
            pixels,
            crop,
            inverse,
            extend,
            filter,
            interpolation,
        })
    }

    pub fn pixels(&self) -> &Arc<crate::image::ImagePixels> {
        &self.pixels
    }

    pub const fn crop(&self) -> PixelRect {
        self.crop
    }

    pub const fn extend(&self) -> VectorImageExtend {
        self.extend
    }

    pub const fn filter(&self) -> VectorImageFilter {
        self.filter
    }

    pub const fn interpolation(&self) -> VectorImageInterpolation {
        self.interpolation
    }

    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let inverse = transform.inverse()?.then(self.inverse)?;
        Ok(Self {
            inverse,
            ..self.clone()
        })
    }
}

#[derive(Clone, Debug)]
pub enum VectorPaint {
    Solid(ProfiledColor),
    Image(VectorImagePaint),
    LinearGradient(VectorLinearGradient),
    RadialGradient(VectorRadialGradient),
}

#[derive(Clone, Debug)]
pub struct VectorPaintFill {
    pub path: Arc<FlattenedPath>,
    pub paint: VectorPaint,
    pub rule: PathFillRule,
}

impl From<VectorFill> for VectorPaintFill {
    fn from(fill: VectorFill) -> Self {
        Self {
            path: fill.path,
            paint: VectorPaint::Solid(fill.color),
            rule: fill.rule,
        }
    }
}

impl VectorPaintFill {
    pub fn with_clip(self, clip: VectorClipRect) -> VectorClippedPaintFill {
        VectorClippedPaintFill {
            fill: self,
            clip: Some(clip),
        }
    }

    pub fn unclipped(self) -> VectorClippedPaintFill {
        VectorClippedPaintFill {
            fill: self,
            clip: None,
        }
    }

    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let paint = match &self.paint {
            VectorPaint::Solid(color) => VectorPaint::Solid(*color),
            VectorPaint::Image(image) => VectorPaint::Image(image.transformed(transform)?),
            VectorPaint::LinearGradient(gradient) => {
                VectorPaint::LinearGradient(gradient.transformed(transform)?)
            }
            VectorPaint::RadialGradient(gradient) => {
                VectorPaint::RadialGradient(gradient.transformed(transform)?)
            }
        };
        Ok(Self {
            path: Arc::new(self.path.transformed(transform)?),
            paint,
            rule: self.rule,
        })
    }
}

#[derive(Clone, Debug)]
pub struct VectorClippedPaintFill {
    pub fill: VectorPaintFill,
    pub clip: Option<VectorClipRect>,
}

impl From<VectorClippedFill> for VectorClippedPaintFill {
    fn from(fill: VectorClippedFill) -> Self {
        Self {
            fill: fill.fill.into(),
            clip: fill.clip,
        }
    }
}

impl VectorClippedPaintFill {
    pub fn transformed_affine(
        &self,
        transform: VectorTransform,
    ) -> Result<VectorTransformedPaintFill, VectorTransformError> {
        let clip = self
            .clip
            .map(|clip| VectorAffineClip::new(clip, transform))
            .transpose()?;
        Ok(VectorTransformedPaintFill {
            fill: self.fill.transformed(transform)?,
            clip,
        })
    }

    pub fn with_clip(mut self, clip: VectorClipRect) -> Self {
        self.clip = Some(
            self.clip
                .map_or(clip, |previous| previous.intersection(clip)),
        );
        self
    }

    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let clip = self
            .clip
            .map(|clip| transform.apply_clip(clip))
            .transpose()?;
        Ok(Self {
            fill: self.fill.transformed(transform)?,
            clip,
        })
    }
}

#[derive(Clone, Debug)]
pub struct VectorTransformedPaintFill {
    pub fill: VectorPaintFill,
    pub clip: Option<VectorAffineClip>,
}

/// Immutable fill plus optional rectangular sample admission: None is identity clipping,
/// Some(empty) paints nothing, all edges stay for winding. Clipping joins path coverage per sample.
#[derive(Clone, Debug)]
pub struct VectorClippedFill {
    pub fill: VectorFill,
    /// Clip in the same logical or physical units as the retained path.
    pub clip: Option<VectorClipRect>,
}

impl VectorClippedFill {
    /// Apply another nested rectangular clip by intersection, retaining explicit
    /// emptiness and the existing fill/color/order without geometry trimming.
    pub fn with_clip(mut self, clip: VectorClipRect) -> Self {
        self.clip = Some(
            self.clip
                .map_or(clip, |previous| previous.intersection(clip)),
        );
        self
    }

    /// Maps path and optional clip together without mutation. Unclipped geometry allows any affine
    /// transform; attached clips allow only apply_clip's half-open-preserving subset.
    pub fn transformed(&self, transform: VectorTransform) -> Result<Self, VectorTransformError> {
        let clip = self
            .clip
            .map(|clip| transform.apply_clip(clip))
            .transpose()?;
        Ok(Self {
            fill: self.fill.transformed(transform)?,
            clip,
        })
    }
}

/// Explicit preparation failures, without a partially published scene.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VectorRenderError {
    PixelLimit,
    JobLimit,
    EdgeLimit,
    /// A finite path coordinate exceeds the narrower GPU f32 policy.
    CoordinateLimit,
    /// Rectangular clip edges are nonfinite or reversed.
    InvalidClipBounds,
    /// Paint conversion exceeds the linear shader range or GPU-safe alpha policy.
    PaintUnsupported,
    Gradient(VectorGradientError),
    GradientStopLimit,
    ImageTexelLimit,
}

impl fmt::Display for VectorRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "vector scene rejected: {self:?}")
    }
}

impl std::error::Error for VectorRenderError {}

/// Immutable GPU-ready fill storage, with private validated packed fields.
/// No original paths or colors are borrowed after preparation returns.
#[derive(Debug, PartialEq)]
pub struct VectorScene {
    dimensions: PixelDimensions,
    background: RgbaPixel,
    output_profile: RgbProfile,
    coverage: VectorCoverage,
    compositing: VectorCompositing,
    jobs: usize,
    edges: usize,
    words: Arc<Vec<u32>>,
}

impl VectorScene {
    /// Preserves fill order while validating edges and paint payloads; coordinates are physical
    /// pixels, background output-encoded. Atomic; opacity risking a GPU subnormal is rejected.
    pub fn prepare(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorFill],
    ) -> Result<Self, VectorRenderError> {
        let fills = fills.iter().map(|fill| PrepareFill {
            path: &fill.path,
            rule: fill.rule,
            clip: None,
            affine_clip: None,
            paint: PaintRef::Solid(fill.color),
        });
        Self::prepare_entries(dimensions, background, output_profile, coverage, fills)
    }

    /// Preserves ordered fills with half-open fractional per-sample clipping; quantized bounds
    /// decide edge inclusion alike in CPU and GPU. Empty clip skips paint; coverage is approximate.
    pub fn prepare_clipped(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorClippedFill],
    ) -> Result<Self, VectorRenderError> {
        let fills = fills.iter().map(|fill| PrepareFill {
            path: &fill.fill.path,
            rule: fill.fill.rule,
            clip: fill.clip,
            affine_clip: None,
            paint: PaintRef::Solid(fill.fill.color),
        });
        Self::prepare_entries(dimensions, background, output_profile, coverage, fills)
    }

    /// Mixed solid/gradient fills keep caller order and solid-scene policies. QuantizedLayers
    /// averages samples per layer, LinearSamples per sample. Inputs unchanged on refusal.
    pub fn prepare_paints(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorPaintFill],
    ) -> Result<Self, VectorRenderError> {
        let fills = fills.iter().map(|fill| PrepareFill {
            path: &fill.path,
            rule: fill.rule,
            clip: None,
            affine_clip: None,
            paint: PaintRef::from(&fill.paint),
        });
        Self::prepare_entries(dimensions, background, output_profile, coverage, fills)
    }

    pub fn prepare_clipped_paints(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorClippedPaintFill],
    ) -> Result<Self, VectorRenderError> {
        let fills = fills.iter().map(|fill| PrepareFill {
            path: &fill.fill.path,
            rule: fill.fill.rule,
            clip: fill.clip,
            affine_clip: None,
            paint: PaintRef::from(&fill.fill.paint),
        });
        Self::prepare_entries(dimensions, background, output_profile, coverage, fills)
    }

    pub fn prepare_transformed_paints(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: &[VectorTransformedPaintFill],
    ) -> Result<Self, VectorRenderError> {
        let fills = fills.iter().map(|fill| {
            let axis = fill.clip.and_then(VectorAffineClip::axis_rectangle);
            PrepareFill {
                path: &fill.fill.path,
                paint: PaintRef::from(&fill.fill.paint),
                rule: fill.fill.rule,
                clip: axis,
                affine_clip: fill.clip.filter(|_| axis.is_none()),
            }
        });
        Self::prepare_entries(dimensions, background, output_profile, coverage, fills)
    }

    fn prepare_entries<'fill>(
        dimensions: PixelDimensions,
        background: RgbaPixel,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
        fills: impl Iterator<Item = PrepareFill<'fill>>,
    ) -> Result<Self, VectorRenderError> {
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(VectorRenderError::PixelLimit);
        }
        let mut fills: Vec<PrepareFill<'_>> = fills.collect();
        if fills.len() > MAX_VECTOR_FILL_JOBS {
            return Err(VectorRenderError::JobLimit);
        }
        // Offscreen scenes (including rich text and transformed labels) use
        // the same device masks as direct widget draws. Keep the original clips,
        // compositing and order by submitting each as a nearest-filtered image.
        let mut glyphs = Vec::new();
        let mut texels = 0;
        for (i, fill) in fills.iter().enumerate() {
            if let PaintRef::Solid(color) = fill.paint
                && let Some((rect, mask)) = crate::text_renderer::glyph(fill.path, [1.0, 1.0, 0.0, 0.0])
            {
                texels += mask.coverage.len();
                if texels > MAX_VECTOR_IMAGE_TEXELS {
                    return Err(VectorRenderError::ImageTexelLimit);
                }
                let image = glyph_image(rect, color, &mask.coverage)?;
                let quad = crate::widget_paint::rectangle_fill(rect, color, Default::default())
                    .map_err(|_| VectorRenderError::CoordinateLimit)?;
                glyphs.push((i, quad.path, image));
            }
        }
        for (i, path, image) in &glyphs {
            fills[*i].path = path;
            fills[*i].paint = PaintRef::Image(image);
        }
        let edges: usize = fills.iter().map(|fill| fill.path.fill_edge_count()).sum();
        if edges > MAX_VECTOR_GPU_EDGES {
            return Err(VectorRenderError::EdgeLimit);
        }
        let paint_size = |gradient: bool| -> usize {
            fills
                .iter()
                .map(|fill| match fill.paint {
                    PaintRef::Gradient(paint) if gradient => paint.stops.len(),
                    PaintRef::Image(image) if !gradient => {
                        image.crop.width() as usize * image.crop.height() as usize
                    }
                    _ => 0,
                })
                .sum()
        };
        if paint_size(true) > MAX_VECTOR_SCENE_GRADIENT_STOPS {
            return Err(VectorRenderError::GradientStopLimit);
        }
        if paint_size(false) > MAX_VECTOR_IMAGE_TEXELS {
            return Err(VectorRenderError::ImageTexelLimit);
        }
        let output_p3 = u32::from(output_profile == RgbProfile::DisplayP3);
        let mut words = vec![0; VECTOR_JOB_PREFIX_WORDS];
        let mut paint_data = Vec::new();
        let mut first_edge = 0;
        for (index, fill) in fills.iter().enumerate() {
            let first_paint = paint_data.len() as u32;
            let (paint_flags, paint_words, alpha) = match fill.paint {
                PaintRef::Solid(color) => {
                    let (linear, alpha) = prepare_color(color, output_profile, coverage)?;
                    (0, linear.map(f32::to_bits), alpha)
                }
                PaintRef::Image(image) => {
                    let alpha = prepare_image(
                        image,
                        dimensions,
                        output_profile,
                        coverage,
                        &mut paint_data,
                    )?;
                    let texels = image.crop.width() * image.crop.height();
                    (VECTOR_IMAGE_FLAG, [first_paint, texels, output_p3], alpha)
                }
                PaintRef::Gradient(gradient) => {
                    let (flags, alpha) = prepare_gradient(
                        gradient,
                        dimensions,
                        output_profile,
                        coverage,
                        &mut paint_data,
                    )?;
                    let stops = gradient.stops.len() as u32;
                    (flags, [first_paint, stops, output_p3], alpha)
                }
            };
            let mut bounds: Option<[f32; 4]> = None;
            for edge in fill.path.fill_edges() {
                let original = [edge.start.x(), edge.start.y(), edge.end.x(), edge.end.y()];
                if original
                    .iter()
                    .any(|coordinate| coordinate.abs() > MAX_VECTOR_GPU_COORDINATE)
                {
                    return Err(VectorRenderError::CoordinateLimit);
                }
                let packed = original.map(|coordinate| coordinate as f32);
                for [x, y] in [[packed[0], packed[1]], [packed[2], packed[3]]] {
                    bounds = Some(match bounds {
                        Some([x0, y0, x1, y1]) => [x0.min(x), y0.min(y), x1.max(x), y1.max(y)],
                        None => [x, y, x, y],
                    });
                }
                words.extend(packed.map(f32::to_bits));
            }
            let coverage_flags = match fill.path.coverage_mask() {
                PathCoverageMask::Area => 0,
                PathCoverageMask::Center => VECTOR_CENTER_COVERAGE_FLAG,
                PathCoverageMask::Subpixel(order) => {
                    let (code, horizontal) = match order {
                        PathSubpixelOrder::Rgb => (VECTOR_SUBPIXEL_RGB, true),
                        PathSubpixelOrder::Bgr => (VECTOR_SUBPIXEL_BGR, true),
                        PathSubpixelOrder::Vrgb => (VECTOR_SUBPIXEL_VRGB, false),
                        PathSubpixelOrder::Vbgr => (VECTOR_SUBPIXEL_VBGR, false),
                    };
                    let axis = if horizontal { 0 } else { 1 };
                    if let Some(bounds) = bounds.as_mut() {
                        bounds[axis] -= VECTOR_SUBPIXEL_REACH;
                        bounds[axis + 2] += VECTOR_SUBPIXEL_REACH;
                    }
                    code << VECTOR_SUBPIXEL_SHIFT
                }
            };
            let mut clip_policy = fill.clip.map_or(0, |clip| clip_policy(clip, &mut bounds));
            let mut affine_words = [0u32; VECTOR_AFFINE_CLIP_WORDS];
            if let Some(clip) = fill.affine_clip {
                affine_words = prepare_affine_clip(clip, dimensions)?;
                clip_policy |= VECTOR_CLIP_AFFINE;
                let first = VECTOR_AFFINE_CLIP_MATRIX_WORDS;
                let packed = |offset: usize| f32::from_bits(affine_words[first + offset]);
                if clip.rectangle.is_empty() || packed(0) >= packed(2) || packed(1) >= packed(3) {
                    clip_policy |= VECTOR_CLIP_EMPTY;
                }
            }
            let bounds = bounds.unwrap_or([0.0; 4]);
            let edge_count = fill.path.fill_edge_count();
            let rule = match fill.rule {
                PathFillRule::NonZero => RULE_NONZERO,
                PathFillRule::EvenOdd => RULE_EVENODD,
            };
            let prefix = [
                bounds[0].to_bits(),
                bounds[1].to_bits(),
                bounds[2].to_bits(),
                bounds[3].to_bits(),
                first_edge as u32,
                edge_count as u32,
                rule | paint_flags | coverage_flags,
                paint_words[0],
                paint_words[1],
                paint_words[2],
                alpha.to_bits(),
                clip_policy,
            ];
            let base = index * VECTOR_JOB_WORDS;
            words[base..base + VECTOR_AFFINE_CLIP_START].copy_from_slice(&prefix);
            words[base + VECTOR_AFFINE_CLIP_START..base + VECTOR_JOB_WORDS]
                .copy_from_slice(&affine_words);
            first_edge += edge_count;
        }
        let bins = prepare_bins(dimensions, fills.len(), &words);
        words.extend(bins);
        let paint_data_base = words.len() as u32;
        for index in 0..fills.len() {
            let base = index * VECTOR_JOB_WORDS;
            if words[base + VECTOR_RULE_WORD] & (VECTOR_GRADIENT_FLAG | VECTOR_IMAGE_FLAG) != 0 {
                words[base + VECTOR_PAINT_FIRST_WORD] += paint_data_base;
            }
        }
        words.extend(paint_data);
        Ok(Self {
            dimensions,
            background,
            output_profile,
            coverage,
            compositing: VectorCompositing::QuantizedLayers,
            jobs: fills.len(),
            edges,
            words: Arc::new(words),
        })
    }

    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    /// Already output-encoded background, including transparent hidden RGB.
    pub const fn background(&self) -> RgbaPixel {
        self.background
    }

    /// Primaries/transfer convention used by prepared paint and output pixels.
    pub const fn output_profile(&self) -> RgbProfile {
        self.output_profile
    }

    pub const fn coverage(&self) -> VectorCoverage {
        self.coverage
    }

    /// Ordered fill jobs, including empty and fully clipped ones.
    pub const fn jobs(&self) -> usize {
        self.jobs
    }

    /// Packed fill edges across all jobs, including closure/degenerate edges.
    pub const fn edges(&self) -> usize {
        self.edges
    }

    /// Immutable packed storage length, excluding driver or readback allocations.
    pub fn storage_bytes(&self) -> usize {
        self.words.len() * std::mem::size_of::<u32>()
    }

    fn bin_footer(&self) -> usize {
        VECTOR_JOB_PREFIX_WORDS + self.edges * VECTOR_EDGE_WORDS
    }

    /// Selects a compositing policy without changing geometry, order or ownership;
    /// default QuantizedLayers. An uncovered same-profile background keeps its bytes.
    pub fn with_compositing(mut self, compositing: VectorCompositing) -> Self {
        let footer = self.bin_footer();
        let mode = &mut Arc::make_mut(&mut self.words)[footer + VECTOR_BIN_MODE_WORD];
        *mode &= !VECTOR_LINEAR_SAMPLES;
        if compositing == VectorCompositing::LinearSamples {
            *mode |= VECTOR_LINEAR_SAMPLES;
        }
        self.compositing = compositing;
        self
    }

    pub const fn compositing(&self) -> VectorCompositing {
        self.compositing
    }

    pub(crate) fn words(&self) -> &[u32] {
        &self.words
    }

    // Rasterizers borrow source-ordered candidate jobs for one pixel's tile.
    pub(crate) fn tile_jobs(&self, x: u32, y: u32) -> Option<&[u32]> {
        let footer = self.bin_footer();
        if self.words[footer + VECTOR_BIN_MODE_WORD] & VECTOR_BIN_ENABLED == 0 {
            return None;
        }
        let columns = self.words[footer + VECTOR_BIN_COLUMNS_WORD] as usize;
        let tile = (y / VECTOR_TILE_SIDE) as usize * columns + (x / VECTOR_TILE_SIDE) as usize;
        let record = footer + VECTOR_BIN_HEADER_WORDS + tile * VECTOR_BIN_TILE_WORDS;
        let start = self.words[record + VECTOR_BIN_START_WORD] as usize;
        let count = self.words[record + VECTOR_BIN_COUNT_WORD] as usize;
        Some(&self.words[start..start + count])
    }
}

#[derive(Clone, Copy)]
enum PaintRef<'a> {
    Solid(ProfiledColor),
    Image(&'a VectorImagePaint),
    Gradient(GradientRef<'a>),
}

#[derive(Clone, Copy)]
struct GradientRef<'a> {
    origin: [f64; 2],
    axis: [f64; 2],
    second_axis: Option<[f64; 2]>,
    spread: VectorGradientSpread,
    stops: &'a [VectorGradientStop],
    circles: Option<[f64; 4]>,
    interpolation: VectorGradientInterpolation,
}

impl<'a> From<&'a VectorPaint> for PaintRef<'a> {
    fn from(paint: &'a VectorPaint) -> Self {
        match paint {
            VectorPaint::Solid(color) => Self::Solid(*color),
            VectorPaint::Image(image) => Self::Image(image),
            VectorPaint::LinearGradient(gradient) => Self::Gradient(GradientRef {
                origin: gradient.origin,
                axis: gradient.axis,
                second_axis: None,
                spread: gradient.spread,
                stops: &gradient.stops,
                circles: None,
                interpolation: gradient.interpolation,
            }),
            VectorPaint::RadialGradient(gradient) => Self::Gradient(GradientRef {
                origin: gradient.origin,
                axis: gradient.axes[0],
                second_axis: Some(gradient.axes[1]),
                spread: gradient.spread,
                stops: &gradient.stops,
                circles: gradient.circles,
                interpolation: gradient.interpolation,
            }),
        }
    }
}

#[derive(Clone, Copy)]
struct PrepareFill<'a> {
    path: &'a FlattenedPath,
    paint: PaintRef<'a>,
    rule: PathFillRule,
    clip: Option<VectorClipRect>,
    affine_clip: Option<VectorAffineClip>,
}

// Intersect the quantized clip with quantized path bounds. Exclusive maxima are decided against
// both boxes: a path boundary strictly inside the clip stays included.
fn clip_policy(clip: VectorClipRect, bounds: &mut Option<[f32; 4]>) -> u32 {
    let packed = clip.bounds().map(|coordinate| coordinate as f32);
    let Some(bounds) = bounds
        .as_mut()
        .filter(|_| packed[0] < packed[2] && packed[1] < packed[3])
    else {
        return VECTOR_CLIP_EMPTY;
    };
    let mut policy = 0;
    if packed[2] <= bounds[2] {
        policy |= VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE;
    }
    if packed[3] <= bounds[3] {
        policy |= VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE;
    }
    bounds[0] = bounds[0].max(packed[0]);
    bounds[1] = bounds[1].max(packed[1]);
    bounds[2] = bounds[2].min(packed[2]);
    bounds[3] = bounds[3].min(packed[3]);
    if bounds[0] > bounds[2]
        || bounds[1] > bounds[3]
        || (bounds[0] == bounds[2] && policy & VECTOR_CLIP_MAXIMUM_X_EXCLUSIVE != 0)
        || (bounds[1] == bounds[3] && policy & VECTOR_CLIP_MAXIMUM_Y_EXCLUSIVE != 0)
    {
        policy |= VECTOR_CLIP_EMPTY;
    }
    policy
}

fn prepare_gradient(
    gradient: GradientRef<'_>,
    dimensions: PixelDimensions,
    output: RgbProfile,
    coverage: VectorCoverage,
    data: &mut Vec<u32>,
) -> Result<(u32, f32), VectorRenderError> {
    let encoded = gradient.interpolation == VectorGradientInterpolation::EncodedSrgb;
    let mut flags = VECTOR_GRADIENT_FLAG;
    if encoded {
        flags |= VECTOR_ENCODED_GRADIENT_FLAG;
    }
    if gradient.second_axis.is_some() {
        flags |= VECTOR_RADIAL_GRADIENT_FLAG;
    }
    if gradient.circles.is_some() {
        flags |= VECTOR_TWO_CIRCLE_FLAG;
    }
    let origin = gradient.origin.map(|value| value as f32);
    let axis = gradient.axis.map(|value| value as f32);
    // Qualify the actual rounded projection over the entire frame.
    // Restrict repeat/reflect magnitude before shader floor arithmetic.
    let projection_bound = |row: [f32; 2]| {
        (f64::from(dimensions.width()) + f64::from(origin[0].abs())) * f64::from(row[0].abs())
            + (f64::from(dimensions.height()) + f64::from(origin[1].abs()))
                * f64::from(row[1].abs())
    };
    let second_axis = gradient
        .second_axis
        .map(|row| row.map(|value| value as f32));
    let first_maximum = projection_bound(axis);
    let maximum = second_axis.map_or(first_maximum, |row| {
        first_maximum.hypot(projection_bound(row))
    });
    if !maximum.is_finite() || maximum > MAX_VECTOR_GPU_COORDINATE {
        return Err(VectorRenderError::Gradient(
            VectorGradientError::ProjectionLimit,
        ));
    }
    data.extend(origin.into_iter().chain(axis).map(f32::to_bits));
    data.push(match gradient.spread {
        VectorGradientSpread::Pad => VECTOR_GRADIENT_PAD,
        VectorGradientSpread::Repeat => VECTOR_GRADIENT_REPEAT,
        VectorGradientSpread::Reflect => VECTOR_GRADIENT_REFLECT,
    });
    if let Some(row) = second_axis {
        data.extend(row.map(f32::to_bits));
    }
    if let Some(circles) = gradient.circles {
        let packed = circles.map(|value| value as f32);
        if circles.into_iter().zip(packed).any(|(value, rounded)| {
            !rounded.is_finite() || (value != 0.0 && rounded.abs() < f32::MIN_POSITIVE)
        }) {
            return Err(VectorRenderError::Gradient(
                VectorGradientError::InvalidRadial,
            ));
        }
        validate_circle_spread(packed, maximum, gradient.spread)
            .map_err(VectorRenderError::Gradient)?;
        data.extend(packed.map(f32::to_bits));
    }
    let mut maximum_alpha = 0.0f32;
    for stop in gradient.stops {
        let (linear, alpha) = prepare_color(stop.color, output, coverage)?;
        maximum_alpha = maximum_alpha.max(alpha);
        data.push((stop.offset as f32).to_bits());
        let components = if encoded {
            stop.color.channels().map(|value| value as f32)
        } else {
            linear.map(|value| value * alpha)
        };
        data.extend(components.map(f32::to_bits));
        data.push(alpha.to_bits());
    }
    Ok((flags, maximum_alpha))
}

fn prepare_affine_clip(
    clip: VectorAffineClip,
    dimensions: PixelDimensions,
) -> Result<[u32; VECTOR_AFFINE_CLIP_WORDS], VectorRenderError> {
    let inverse = clip.inverse.coefficients();
    let rectangle = clip.rectangle.bounds();
    let mut words = [0u32; VECTOR_AFFINE_CLIP_WORDS];
    for (index, value) in inverse.into_iter().chain(rectangle).enumerate() {
        let rounded = value as f32;
        if !rounded.is_finite()
            || (index < VECTOR_AFFINE_CLIP_MATRIX_WORDS
                && value != 0.0
                && (rounded == 0.0 || rounded.is_subnormal()))
        {
            return Err(VectorRenderError::CoordinateLimit);
        }
        words[index] = rounded.to_bits();
    }
    let values = words.map(|word| f64::from(f32::from_bits(word)));
    let determinant = values[0] * values[3] - values[1] * values[2];
    if determinant == 0.0 || !determinant.is_finite() {
        return Err(VectorRenderError::InvalidClipBounds);
    }
    if !projection_fits(values, dimensions, MAX_VECTOR_AFFINE_PROJECTION) {
        return Err(VectorRenderError::CoordinateLimit);
    }
    Ok(words)
}

// Check that an inverse affine map keeps every frame pixel within the given magnitude.
fn projection_fits(matrix: [f64; 10], dimensions: PixelDimensions, limit: f64) -> bool {
    [
        (matrix[0], matrix[1], matrix[4]),
        (matrix[2], matrix[3], matrix[5]),
    ]
    .into_iter()
    .all(|(a, b, translation)| {
        let bound = a.abs() * f64::from(dimensions.width())
            + b.abs() * f64::from(dimensions.height())
            + translation.abs();
        bound.is_finite() && bound <= limit
    })
}

fn glyph_image(
    rect: PixelRect,
    color: ProfiledColor,
    coverage: &[u8],
) -> Result<VectorImagePaint, VectorRenderError> {
    let size = PixelDimensions::new(rect.width(), rect.height())
        .map_err(|_| VectorRenderError::PixelLimit)?;
    let mut pixel = color.to_pixel();
    let pixels = coverage
        .iter()
        .map(|&ink| {
            pixel.alpha = (f64::from(ink) * color.alpha()).round() as u8;
            pixel
        })
        .collect();
    let surface = crate::surface::CpuSurface::from_pixels(size, pixels)
        .map_err(|_| VectorRenderError::PixelLimit)?;
    let offset = VectorTransform::translation(rect.x() as f64, rect.y() as f64)
        .map_err(|_| VectorRenderError::CoordinateLimit)?;
    VectorImagePaint::new(
        Arc::new(crate::image::ImagePixels::new(surface, color.profile())),
        size.bounds(),
        offset,
        VectorImageExtend::Transparent,
        VectorImageFilter::Nearest,
        VectorImageInterpolation::LinearLight,
    )
    .map_err(|_| VectorRenderError::PaintUnsupported)
}

fn prepare_image(
    image: &VectorImagePaint,
    dimensions: PixelDimensions,
    output: RgbProfile,
    coverage: VectorCoverage,
    words: &mut Vec<u32>,
) -> Result<f32, VectorRenderError> {
    let inverse = image.inverse.coefficients().map(|value| value as f32);
    if inverse
        .iter()
        .any(|value| !value.is_finite() || (*value != 0.0 && value.abs() < f32::MIN_POSITIVE))
    {
        return Err(VectorRenderError::PaintUnsupported);
    }
    let matrix = inverse.map(f64::from);
    let determinant = matrix[0] * matrix[3] - matrix[1] * matrix[2];
    if !determinant.is_finite() || determinant == 0.0 {
        return Err(VectorRenderError::PaintUnsupported);
    }
    let mut padded = [0.0; 10];
    padded[..6].copy_from_slice(&matrix);
    if !projection_fits(padded, dimensions, MAX_VECTOR_GPU_COORDINATE) {
        return Err(VectorRenderError::CoordinateLimit);
    }
    let encoded = image.interpolation == VectorImageInterpolation::EncodedSource;
    words.extend(inverse.map(f32::to_bits));
    words.extend([
        image.crop.width(),
        image.crop.height(),
        match image.extend {
            VectorImageExtend::Pad => VECTOR_IMAGE_PAD,
            VectorImageExtend::Transparent => VECTOR_IMAGE_TRANSPARENT,
            VectorImageExtend::Repeat => VECTOR_IMAGE_REPEAT,
            VectorImageExtend::Reflect => VECTOR_IMAGE_REFLECT,
        },
        u32::from(image.filter == VectorImageFilter::Bilinear),
        u32::from(encoded),
        u32::from(image.pixels.profile() == RgbProfile::DisplayP3),
    ]);
    let mut maximum_alpha = 0.0_f32;
    for y in image.crop.y()..image.crop.bottom() {
        for x in image.crop.x()..image.crop.right() {
            let pixel = image
                .pixels
                .surface()
                .pixel(x as u32, y as u32)
                .ok_or(VectorRenderError::PaintUnsupported)?;
            let color = ProfiledColor::from_pixel(pixel, image.pixels.profile());
            let (linear, alpha) = prepare_color(color, output, coverage)?;
            let components = if encoded {
                color.channels().map(|channel| channel as f32 * alpha)
            } else {
                linear.map(|channel| channel * alpha)
            };
            maximum_alpha = maximum_alpha.max(alpha);
            words.extend(components.map(f32::to_bits));
            words.push(alpha.to_bits());
        }
    }
    Ok(maximum_alpha)
}

// Convert one color to destination-linear binary32 channels plus alpha.
fn prepare_color(
    color: ProfiledColor,
    output: RgbProfile,
    coverage: VectorCoverage,
) -> Result<([f32; 3], f32), VectorRenderError> {
    let linear = color.linear_in(output);
    let alpha = color.alpha() as f32;
    let minimum_alpha = f32::MIN_POSITIVE * coverage.samples() as f32;
    if linear
        .iter()
        .any(|component| !component.is_finite() || component.abs() > MAX_VECTOR_LINEAR_COMPONENT)
        || (color.alpha() > 0.0 && alpha < minimum_alpha)
    {
        return Err(VectorRenderError::PaintUnsupported);
    }
    Ok((linear.map(|value| value as f32), alpha))
}

#[derive(Clone, Copy)]
struct CandidateTiles {
    first_column: u32,
    end_column: u32,
    first_row: u32,
    end_row: u32,
}

// Candidate pixel bounds include upper-bound pixels even for an exclusive clip; sample offsets lie
// strictly inside each pixel, so this is conservative for all sampling modes.
fn candidate_tiles(
    dimensions: PixelDimensions,
    words: &[u32],
    job: usize,
) -> Option<CandidateTiles> {
    let base = job * VECTOR_JOB_WORDS;
    if words[base + VECTOR_CLIP_POLICY_WORD] & VECTOR_CLIP_EMPTY != 0
        || words[base + EDGE_COUNT_WORD] == 0
        || f32::from_bits(words[base + OPACITY_WORD]) == 0.0
    {
        return None;
    }
    let span = |minimum: usize, maximum: usize, extent: u32| {
        let limit = f64::from(extent);
        let start = f64::from(f32::from_bits(words[base + minimum]))
            .floor()
            .clamp(0.0, limit) as u32;
        let end = (f64::from(f32::from_bits(words[base + maximum])).floor() + 1.0).clamp(0.0, limit)
            as u32;
        (start, end)
    };
    let (first_x, end_x) = span(0, 2, dimensions.width());
    let (first_y, end_y) = span(1, 3, dimensions.height());
    if first_x >= end_x || first_y >= end_y {
        return None;
    }
    Some(CandidateTiles {
        first_column: first_x / VECTOR_TILE_SIDE,
        end_column: end_x.div_ceil(VECTOR_TILE_SIDE),
        first_row: first_y / VECTOR_TILE_SIDE,
        end_row: end_y.div_ceil(VECTOR_TILE_SIDE),
    })
}

// Build the bin footer: ordered per-tile job lists, or a disabled header when tiling would not
// reduce flat traversal. Only offsets change; no edge is removed, reordered or clipped.
fn prepare_bins(dimensions: PixelDimensions, jobs: usize, geometry: &[u32]) -> Vec<u32> {
    let flat = vec![0; VECTOR_BIN_HEADER_WORDS];
    let columns = dimensions.width().div_ceil(VECTOR_TILE_SIDE);
    let rows = dimensions.height().div_ceil(VECTOR_TILE_SIDE);
    let tiles = columns as usize * rows as usize;
    if jobs == 0 || tiles > MAX_VECTOR_TILES {
        return flat;
    }
    let ranges: Vec<_> = (0..jobs)
        .map(|job| candidate_tiles(dimensions, geometry, job))
        .collect();
    let mut counts = vec![0u32; tiles];
    for range in ranges.iter().flatten() {
        for row in range.first_row..range.end_row {
            for column in range.first_column..range.end_column {
                counts[(row * columns + column) as usize] += 1;
            }
        }
    }
    let references: usize = counts.iter().map(|count| *count as usize).sum();
    if references > MAX_VECTOR_TILE_REFERENCES {
        return flat;
    }
    let mut tiled_queries = 0u64;
    for row in 0..rows {
        let height = VECTOR_TILE_SIDE.min(dimensions.height() - row * VECTOR_TILE_SIDE);
        for column in 0..columns {
            let width = VECTOR_TILE_SIDE.min(dimensions.width() - column * VECTOR_TILE_SIDE);
            let count = counts[(row * columns + column) as usize];
            tiled_queries += u64::from(width) * u64::from(height) * u64::from(count);
        }
    }
    if tiled_queries >= dimensions.pixel_count() * jobs as u64 {
        return flat;
    }
    let table_words = VECTOR_BIN_HEADER_WORDS + tiles * VECTOR_BIN_TILE_WORDS;
    let mut words = vec![0; table_words + references];
    words[VECTOR_BIN_MODE_WORD] = VECTOR_BIN_ENABLED;
    words[VECTOR_BIN_COLUMNS_WORD] = columns;
    words[VECTOR_BIN_TOTAL_TILES_WORD] = tiles as u32;
    words[VECTOR_BIN_TOTAL_REFERENCES_WORD] = references as u32;
    let mut cursor = table_words;
    let mut next = vec![0usize; tiles];
    for (tile, count) in counts.iter().enumerate() {
        let record = VECTOR_BIN_HEADER_WORDS + tile * VECTOR_BIN_TILE_WORDS;
        words[record + VECTOR_BIN_START_WORD] = (geometry.len() + cursor) as u32;
        words[record + VECTOR_BIN_COUNT_WORD] = *count;
        next[tile] = cursor;
        cursor += *count as usize;
    }
    for (job, range) in ranges.iter().enumerate() {
        let Some(range) = range else {
            continue;
        };
        for row in range.first_row..range.end_row {
            for column in range.first_column..range.end_column {
                let tile = (row * columns + column) as usize;
                words[next[tile]] = job as u32;
                next[tile] += 1;
            }
        }
    }
    words
}
