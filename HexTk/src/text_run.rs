//! Module: hex_toolkit.text_run
//! Purpose: Own scalar or clustered glyph placements and prepare ordered fills.
//! Created: 2026-10-05
//! Architecture: Owned Font data supplies spans, metrics and quadratic/cubic curves; scalar mapping
//! and exact-font Rust shaping share checked profiled curve preparation with per-glyph overlap
//! compositing. Clustered positions keep signed font-unit motion; tabs, justification and spacing
//! keep engine units apart from layout. Font options select glyph grid fitting against measured
//! alignment zones, whole-pixel metrics and center or subpixel coverage. Bidi stays separate.

#![deny(unsafe_code)]

use crate::color::ProfiledColor;
use crate::font::{ColorGlyph, ColorGlyphBitmap, Font, FontError, GlyphId};
use crate::font_kerning::{FontKerningError, LegacyKerning};
use crate::scaling::ScaleFactor;
use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathBounds, PathBuilder, PathCommand, PathCoverageMask,
    PathError, PathFillRule, PathPoint, PathSnapshot, PathSubpixelOrder,
};
use crate::vector_render::VectorFill;
use crate::vector_transform::{VectorTransform, VectorTransformError};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;
use std::sync::Arc;

pub const TEXT_LAYOUT_UNITS: i32 = 1024;
const LETTER_SPACING_LIGATURE_TAGS: [[u8; 4]; 4] = [*b"liga", *b"clig", *b"dlig", *b"hlig"];
// Grid fitting: a tangent is aligned with an axis when its cross motion is at most 1/14 of its run
// (the autohinter's direction test); nearby candidates of one side merge into one edge.
const ALIGNED_EDGE_RATIO: f64 = 14.0;
const EDGE_MERGE_PIXELS: f64 = 1.0 / 16.0;
const MAX_STEM_EM: f64 = 0.25;
const HINT_ZONE_FUZZ_EM: f64 = 1.0 / 40.0;
const SUBPIXEL_STRIPES_PER_PIXEL: f64 = 3.0;
const X_AXIS: usize = 0;
const Y_AXIS: usize = 1;
/// The largest 8-bit channel value, mapping colour bytes to unit channels.
const CHANNEL_MAX: f64 = 255.0;
/// Output pixels one colour bitmap glyph may cover (a 1024 px em square).
const MAX_COLOR_BITMAP_OUTPUT_PIXELS: usize = 1024 * 1024;
// Pango unknown-glyph boxes (pangocairo hex box info and drawing): mini-font and pad divisors,
// rows and digit counts, the fallback box height, and frame and digit insets in pads.
pub(crate) const HEX_BOX_MINI_SIZE_DIVISOR: f64 = 2.2;
pub(crate) const HEX_BOX_SINGLE_ROW_MINI_SIZE: f64 = 6.0;
pub(crate) const HEX_BOX_PAD_DIVISOR: f64 = 43.0;
pub(crate) const HEX_BOX_HINT_EPSILON: f64 = 1.0e-9;
const HEX_BOX_FALLBACK_HEIGHT: f64 = 14.0;
pub(crate) const HEX_BOX_ROWS: usize = 2;
pub(crate) const HEX_BOX_BMP_DIGITS: usize = 4;
pub(crate) const HEX_BOX_SUPPLEMENTARY_DIGITS: usize = 6;
pub(crate) const HEX_BOX_DIGITS: &str = "0123456789ABCDEF";
pub(crate) const HEX_BOX_LOGICAL_PADS: f64 = 5.0;
pub(crate) const HEX_BOX_FRAME_INSET_PADS: f64 = 3.0;
pub(crate) const HEX_BOX_FRAME_LEFT_PADS: f64 = 1.5;
pub(crate) const HEX_BOX_FRAME_TOP_PADS: f64 = 0.5;
pub(crate) const HEX_BOX_DIGIT_LEFT_PADS: f64 = 3.0;
pub(crate) const HEX_BOX_DIGIT_BOTTOM_PADS: f64 = 2.0;
/// Family Pango requests for the hex box mini font.
pub const HEX_BOX_MONOSPACE_FAMILY: &str = "monospace";

/// Glyph antialiasing resolved from font options: Gray uses the scene's area sampling, None
/// samples pixel centers only and Subpixel filters stripe coverage into each color channel.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum GlyphAntialias {
    #[default]
    Gray,
    None,
    Subpixel(PathSubpixelOrder),
}

/// Outline grid fitting: Slight fits vertical positions only (FreeType's light target); Medium
/// and Full fit both axes, and Full fits a subpixel stripe axis in thirds (the LCD target).
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum GlyphHintStyle {
    #[default]
    None,
    Slight,
    Medium,
    Full,
}

/// Resolved glyph rasterization. hint_metrics rounds advances, horizontal offsets, glyph origins
/// and line metrics to whole output pixels; the default keeps unhinted fractional outlines.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct GlyphRasterOptions {
    pub antialias: GlyphAntialias,
    pub hint_style: GlyphHintStyle,
    pub hint_metrics: bool,
}

impl GlyphRasterOptions {
    pub const fn coverage_mask(self) -> PathCoverageMask {
        match self.antialias {
            GlyphAntialias::Gray => PathCoverageMask::Area,
            GlyphAntialias::None => PathCoverageMask::Center,
            GlyphAntialias::Subpixel(order) => PathCoverageMask::Subpixel(order),
        }
    }

    // Grid step per fitted axis [x, y]; the monochrome target hints both axes whenever hinting
    // is enabled, as FreeType's mono target does.
    fn grids(self) -> [Option<f64>; 2] {
        let style = match (self.antialias, self.hint_style) {
            (_, GlyphHintStyle::None) => return [None, None],
            (GlyphAntialias::None, _) => GlyphHintStyle::Full,
            (_, style) => style,
        };
        let third = 1.0 / SUBPIXEL_STRIPES_PER_PIXEL;
        let (x_grid, y_grid) = match (style, self.antialias) {
            (
                GlyphHintStyle::Full,
                GlyphAntialias::Subpixel(PathSubpixelOrder::Rgb | PathSubpixelOrder::Bgr),
            ) => (third, 1.0),
            (
                GlyphHintStyle::Full,
                GlyphAntialias::Subpixel(PathSubpixelOrder::Vrgb | PathSubpixelOrder::Vbgr),
            ) => (1.0, third),
            _ => (1.0, 1.0),
        };
        let fits_x = matches!(style, GlyphHintStyle::Medium | GlyphHintStyle::Full);
        [fits_x.then_some(x_grid), Some(y_grid)]
    }
}

/// Explicit handling of unmapped scalars or output glyph zero in the chosen font.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum MissingGlyphPolicy {
    /// Reject an unsupported scalar or shaped glyph-zero cluster before publication.
    #[default]
    Reject,
    /// Admit font-local glyph zero; scalar mapping reads its horizontal metrics.
    Notdef,
}

/// Explicit pair-spacing policy without changing scalar/glyph order.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextKerningPolicy {
    /// Preserve raw horizontal advances without reading ancillary layout tables.
    #[default]
    Disabled,
    /// Apply supported legacy horizontal kern data when present. Unsupported or
    /// malformed present tables fail; GPOS is not used as an implicit substitute.
    LegacyIfPresent,
}

/// Caller baseline, em size and mapping policy for a single left-to-right run.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextRunOptions {
    /// Logical baseline origin in screen-down coordinates.
    pub baseline: PathPoint,
    /// Nonnegative em size; zero retains placements but produces no ink.
    pub font_size: f64,
    pub missing_glyphs: MissingGlyphPolicy,
    pub kerning: TextKerningPolicy,
}

impl TextRunOptions {
    /// Construct explicit baseline/size policy with missing-glyph rejection and
    /// kerning disabled. TextRun construction validates the caller size.
    pub const fn new(baseline: PathPoint, font_size: f64) -> Self {
        Self {
            baseline,
            font_size,
            missing_glyphs: MissingGlyphPolicy::Reject,
            kerning: TextKerningPolicy::Disabled,
        }
    }
}

/// Rejected mapping, shaping, curve preparation or geometry.
#[derive(Debug)]
pub enum TextRunError {
    /// Font size is nonfinite or negative.
    InvalidSize,
    /// A control scalar requires an unsupported line/tab/control layout policy.
    ControlCharacter {
        /// Byte offset in the original UTF-8 string.
        byte_offset: usize,
        character: char,
    },
    /// The explicit Reject policy found no glyph in the chosen font.
    MissingGlyph {
        /// Byte offset in the original UTF-8 string.
        byte_offset: usize,
        character: char,
    },
    InvalidShapedOutput,
    /// Glyph zero remains in a shaped cluster under the explicit Reject policy.
    MissingGlyphCluster {
        /// Original UTF-8 byte cluster start; no scalar culprit is inferred.
        byte_start: usize,
    },
    ShapingConfiguration(&'static str),
    Shaping(harfrust::ShapeError),
    Tabs(Box<crate::text_layout::TextLayoutError>),
    ArithmeticOverflow,
    Font(FontError),
    Kerning(FontKerningError),
    Path(PathError),
    Transform(VectorTransformError),
}

impl fmt::Display for TextRunError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "text run rejected: {self:?}")
    }
}

impl From<PathError> for TextRunError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<FontError> for TextRunError {
    fn from(error: FontError) -> Self {
        Self::Font(error)
    }
}

impl From<FontKerningError> for TextRunError {
    fn from(error: FontKerningError) -> Self {
        Self::Kerning(error)
    }
}

impl From<VectorTransformError> for TextRunError {
    fn from(error: VectorTransformError) -> Self {
        Self::Transform(error)
    }
}

impl std::error::Error for TextRunError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Font(error) => Some(error),
            Self::Kerning(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Transform(error) => Some(error),
            Self::Shaping(error) => Some(error),
            Self::Tabs(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

/// One scalar mapping; byte spans are not shaping clusters or grapheme indices.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextGlyph {
    pub glyph: GlyphId,
    pub character: char,
    /// Inclusive start byte offset of this scalar.
    pub byte_start: usize,
    /// Exclusive end byte offset of this scalar.
    pub byte_end: usize,
    pub baseline: PathPoint,
    /// Logical horizontal advance; a collapsed wrapped final space is zero.
    pub advance: f64,
    /// Signed logical pair adjustment immediately before this glyph's baseline.
    pub kerning_before: f64,
    /// True only when the explicit Notdef policy substituted glyph zero.
    pub substituted: bool,
}

/// Scaled hhea line metrics, independent of ink bounds or shaped line layout.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextLineMetrics {
    /// Original signed font ascent scaled to logical coordinates.
    pub ascent: f64,
    /// Original signed font descent; usually negative, without forced normalization.
    pub descent: f64,
    /// Original signed font line gap in logical coordinates.
    pub line_gap: f64,
    /// Ascent minus descent plus line gap; no positive-stride policy is invented.
    pub baseline_stride: f64,
}

impl TextLineMetrics {
    /// Hinted metrics round ascent up, descent down and the gap to whole pixels, as FreeType's
    /// scaled size metrics do; other options return the metrics unchanged.
    pub fn hinted(self, raster: GlyphRasterOptions) -> Self {
        if !raster.hint_metrics {
            return self;
        }
        let (ascent, descent, line_gap) = (
            self.ascent.ceil(),
            self.descent.floor(),
            self.line_gap.round(),
        );
        Self {
            ascent,
            descent,
            line_gap,
            baseline_stride: ascent - descent + line_gap,
        }
    }
}

/// Immutable font/text ownership with scalar-order placements; outlines decode in vector_fills.
/// Collapsed wrapped spaces keep glyph identity and zero advance; no font file is opened.
pub struct TextRun {
    font: Arc<Font>,
    text: String,
    options: TextRunOptions,
    glyphs: Vec<TextGlyph>,
    font_to_logical: f64,
    advance: f64,
    empty_glyph: Option<usize>,
}

impl TextRun {
    /// Map literal scalars with cmap and raw unhinted hmtx, optionally with legacy pair spacing.
    /// Control scalars fail, empty input is valid; bidi and shaping are not inferred.
    pub fn from_text(
        font: Arc<Font>,
        text: &str,
        options: TextRunOptions,
    ) -> Result<Self, TextRunError> {
        let font_to_logical = font_scale(&font, options.font_size)?;
        let mut glyphs = Vec::with_capacity(text.len());
        let kerning = match options.kerning {
            TextKerningPolicy::Disabled => None,
            TextKerningPolicy::LegacyIfPresent => LegacyKerning::from_font(&font)?,
        };
        let mut previous_glyph = None;
        for (byte_start, character) in text.char_indices() {
            if character.is_control() {
                return Err(TextRunError::ControlCharacter {
                    byte_offset: byte_start,
                    character,
                });
            }
            let mapped = font.glyph_for_char(character)?;
            let (glyph, substituted) = match mapped {
                Some(glyph) => (glyph, false),
                None if options.missing_glyphs == MissingGlyphPolicy::Notdef => {
                    (GlyphId::new(0), true)
                }
                None => {
                    return Err(TextRunError::MissingGlyph {
                        byte_offset: byte_start,
                        character,
                    });
                }
            };
            let metrics = font.glyph_metrics(glyph)?;
            let glyph_advance = f64::from(metrics.advance_width) * font_to_logical;
            let kerning_before = match (kerning.as_ref(), previous_glyph) {
                (Some(table), Some(previous)) => {
                    f64::from(table.horizontal(previous, glyph)?) * font_to_logical
                }
                _ => 0.0,
            };
            glyphs.push(TextGlyph {
                glyph,
                character,
                byte_start,
                byte_end: byte_start + character.len_utf8(),
                baseline: options.baseline,
                advance: glyph_advance,
                kerning_before,
                substituted,
            });
            previous_glyph = Some(glyph);
        }
        let advance = place_scalar_glyphs(&mut glyphs, options.baseline)?;
        Ok(Self {
            font,
            text: text.to_owned(),
            options,
            glyphs,
            font_to_logical,
            advance,
            empty_glyph: None,
        })
    }

    pub fn font(&self) -> &Arc<Font> {
        &self.font
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub const fn options(&self) -> TextRunOptions {
        self.options
    }

    /// Consume and reposition the run by replaying retained advances in scalar order, with no new
    /// allocation. Geometry failure consumes the run without a partial result.
    pub fn reposition(mut self, baseline: PathPoint) -> Result<Self, TextRunError> {
        place_scalar_glyphs(&mut self.glyphs, baseline)?;
        self.options.baseline = baseline;
        Ok(self)
    }

    // Validated paragraph reuse for multiline layout. Reset the first pair
    // adjustment because it has no predecessor on its newly selected line.
    pub(crate) fn slice_for_layout(
        &self,
        range: std::ops::Range<usize>,
    ) -> Result<Self, TextRunError> {
        let text = self
            .text
            .get(range.clone())
            .ok_or(TextRunError::ArithmeticOverflow)?;
        let first = self
            .glyphs
            .partition_point(|glyph| glyph.byte_start < range.start);
        let last = self
            .glyphs
            .partition_point(|glyph| glyph.byte_end <= range.end);
        let selected = self
            .glyphs
            .get(first..last)
            .ok_or(TextRunError::ArithmeticOverflow)?;
        let mut glyphs = selected.to_vec();
        for glyph in &mut glyphs {
            glyph.byte_start -= range.start;
            glyph.byte_end -= range.start;
        }
        if let Some(first) = glyphs.first_mut() {
            first.kerning_before = 0.0;
        }
        let advance = place_scalar_glyphs(&mut glyphs, self.options.baseline)?;
        Ok(Self {
            font: self.font.clone(),
            text: text.to_owned(),
            options: self.options,
            glyphs,
            font_to_logical: self.font_to_logical,
            advance,
            empty_glyph: self
                .empty_glyph
                .filter(|index| *index >= first && *index < last)
                .map(|index| index - first),
        })
    }

    pub fn collapsed_space_glyph(&self) -> Option<usize> {
        self.empty_glyph
    }

    pub(crate) fn collapse_final_space_for_layout(mut self) -> Result<Self, TextRunError> {
        let Some(index) = self.glyphs.len().checked_sub(1) else {
            return Ok(self);
        };
        let glyph = &mut self.glyphs[index];
        if !glyph.character.is_whitespace() {
            return Ok(self);
        }
        self.advance -= glyph.advance;
        glyph.advance = 0.0;
        self.empty_glyph = Some(index);
        if !self.advance.is_finite() {
            return Err(TextRunError::ArithmeticOverflow);
        }
        Ok(self)
    }

    pub fn glyphs(&self) -> &[TextGlyph] {
        &self.glyphs
    }

    // Unhinted curves in positioned logical coordinates; bounds use the analytic binary64
    // estimator. Not certified outward bounds for conservative culling.
    pub fn ink_bounds(&self) -> Result<Option<PathBounds>, TextRunError> {
        self.glyph_range_ink_bounds(0..self.glyphs.len())
    }

    pub(crate) fn glyph_range_ink_bounds(
        &self,
        range: Range<usize>,
    ) -> Result<Option<PathBounds>, TextRunError> {
        let glyphs = self
            .glyphs
            .get(range.clone())
            .ok_or(TextRunError::InvalidShapedOutput)?;
        glyph_ink_bounds(
            glyphs
                .iter()
                .enumerate()
                .filter(|(index, _)| self.empty_glyph != Some(range.start + *index))
                .map(|(_, glyph)| {
                    (
                        self.font.as_ref(),
                        self.font_to_logical,
                        glyph.glyph,
                        glyph.baseline,
                    )
                }),
        )
    }

    /// Total logical horizontal pen movement; this is not an ink bounding box.
    pub const fn advance(&self) -> f64 {
        self.advance
    }

    /// Scale the font's raw hhea metrics. These are not glyph ink extents,
    /// OS/2 preferred metrics, a baseline-snapping rule or line-wrap measurement.
    pub fn line_metrics(&self) -> TextLineMetrics {
        let metrics = self.font.metrics();
        let ascent = f64::from(metrics.ascent) * self.font_to_logical;
        let descent = f64::from(metrics.descent) * self.font_to_logical;
        let line_gap = f64::from(metrics.line_gap) * self.font_to_logical;
        TextLineMetrics {
            ascent,
            descent,
            line_gap,
            baseline_stride: ascent - descent + line_gap,
        }
    }

    /// Transform glyph curves before logical-unit flattening; each nonempty glyph is a separate
    /// NonZero fill.
    pub fn vector_fills(
        &self,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        self.fills_at_scale(1.0, options, color)
    }

    pub(crate) fn vector_fills_with_colors(
        &self,
        options: FlattenOptions,
        colors: &[ProfiledColor],
    ) -> Result<Vec<VectorFill>, TextRunError> {
        if colors.len() != self.glyphs.len() {
            return Err(TextRunError::InvalidShapedOutput);
        }
        prepare_glyph_fills(
            self.glyphs
                .iter()
                .zip(colors)
                .enumerate()
                .filter(|(index, _)| self.empty_glyph != Some(*index))
                .map(|(_, (glyph, color))| {
                    let font = self.font.as_ref();
                    (
                        font,
                        self.font_to_logical,
                        glyph.glyph,
                        glyph.baseline,
                        *color,
                    )
                }),
            1.0,
            options,
            GlyphRasterOptions::default(),
        )
    }

    /// Scale baselines and curves before flattening in physical units;
    /// vertices feed VectorScene unscaled. Binary64 geometry approximates the rational scale.
    pub fn physical_vector_fills(
        &self,
        scale: ScaleFactor,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        let ratio = f64::from(scale.numerator()) / f64::from(scale.denominator());
        self.fills_at_scale(ratio, options, color)
    }

    fn fills_at_scale(
        &self,
        output_scale: f64,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        prepare_glyph_fills(
            self.glyphs
                .iter()
                .enumerate()
                .filter(|(index, _)| self.empty_glyph != Some(*index))
                .map(|(_, glyph)| {
                    let font = self.font.as_ref();
                    (
                        font,
                        self.font_to_logical,
                        glyph.glyph,
                        glyph.baseline,
                        color,
                    )
                }),
            output_scale,
            options,
            GlyphRasterOptions::default(),
        )
    }
}

// Replay pair adjustments and advances in scalar order, validating every pen position including
// the terminal one; returns the total advance.
fn place_scalar_glyphs(glyphs: &mut [TextGlyph], baseline: PathPoint) -> Result<f64, TextRunError> {
    let mut advance = 0.0;
    for glyph in glyphs {
        let current = advance + glyph.kerning_before;
        glyph.baseline = PathPoint::new(baseline.x() + current, baseline.y())?;
        advance = current + glyph.advance;
        if !advance.is_finite() {
            return Err(TextRunError::ArithmeticOverflow);
        }
    }
    PathPoint::new(baseline.x() + advance, baseline.y())?;
    Ok(advance)
}

fn font_scale(font: &Font, font_size: f64) -> Result<f64, TextRunError> {
    if !font_size.is_finite() || font_size < 0.0 {
        return Err(TextRunError::InvalidSize);
    }
    let font_to_logical = font_size / f64::from(font.units_per_em());
    if !font_to_logical.is_finite() {
        return Err(TextRunError::ArithmeticOverflow);
    }
    Ok(font_to_logical)
}

// Placements name each glyph's font and design-unit scale, so fallback glyphs use their own.
fn glyph_ink_bounds<'a>(
    placements: impl Iterator<Item = (&'a Font, f64, GlyphId, PathPoint)>,
) -> Result<Option<PathBounds>, TextRunError> {
    let mut bounds: Option<PathBounds> = None;
    for (font, font_to_logical, glyph, baseline) in placements {
        if font_to_logical == 0.0 {
            continue;
        }
        let pixel_size = font_to_logical * f64::from(font.units_per_em());
        if let Some(ink) = color_glyph_bounds(font, font_to_logical, glyph, baseline, pixel_size)? {
            bounds = Some(bounds.map_or(ink, |current| current.union(ink)));
            continue;
        }
        let outline = font.glyph_outline(glyph)?;
        let transform = VectorTransform::new(
            font_to_logical,
            0.0,
            0.0,
            -font_to_logical,
            baseline.x(),
            baseline.y(),
        )?;
        let ink = outline.path().transformed(transform)?.curve_bounds();
        if let Some(ink) = ink {
            bounds = Some(bounds.map_or(ink, |current| current.union(ink)));
        }
    }
    Ok(bounds)
}

// Each nonempty glyph (its own font and scale) becomes one NonZero fill with the coverage mask;
// hinting snaps origins to output pixels and fits outlines in that font's zones.
fn prepare_glyph_fills<'a>(
    placements: impl Iterator<Item = (&'a Font, f64, GlyphId, PathPoint, ProfiledColor)>,
    output_scale: f64,
    options: FlattenOptions,
    raster: GlyphRasterOptions,
) -> Result<Vec<VectorFill>, TextRunError> {
    options.validate()?;
    // A quarter-pixel polygon approximation is visible on small round letters.
    const GLYPH_FLATNESS: f64 = 1.0 / 64.0;
    let options = FlattenOptions {
        tolerance: options.tolerance.min(GLYPH_FLATNESS),
        ..options
    };
    let screen_grids = raster.grids();
    let mut fitting: Option<(*const Font, GlyphGridFitting)> = None;
    let mut fills = Vec::new();
    for (font, font_to_logical, glyph, baseline, color) in placements {
        if font_to_logical == 0.0 {
            continue;
        }
        let grids = if is_bold(font) && raster.antialias == GlyphAntialias::Gray {
            [None, None]
        } else {
            screen_grids
        };
        if grids != [None, None]
            && fitting
                .as_ref()
                .is_none_or(|(known, _)| !std::ptr::eq(*known, font))
        {
            fitting = Some((
                font,
                GlyphGridFitting {
                    grids,
                    zones: font.hint_zones(),
                    em: f64::from(font.units_per_em()),
                },
            ));
        }
        let unit_scale = font_to_logical * output_scale;
        let mut origin = [baseline.x() * output_scale, baseline.y() * output_scale];
        for (axis, grid) in grids.iter().enumerate() {
            if raster.hint_metrics || grid.is_some() {
                origin[axis] = origin[axis].round();
            }
        }
        let pixel_size = unit_scale * f64::from(font.units_per_em());
        let layers = match font.color_glyph(glyph, pixel_size)? {
            Some(ColorGlyph::Bitmap(bitmap)) => {
                fills.extend(color_bitmap_fills(&bitmap, origin, pixel_size, options)?);
                continue;
            }
            Some(ColorGlyph::Layers(layers)) => layers
                .into_iter()
                .map(|layer| Ok((layer.glyph, layer_color(layer.color, color)?)))
                .collect::<Result<Vec<_>, TextRunError>>()?,
            None => vec![(glyph, color)],
        };
        for (glyph, color) in layers {
            // Fitted or not, outlines of one glyph differ only by their pen position.
            // Decode, fit and flatten each once per size, then move the finished polygon.
            let Some(shape) = cached_glyph_shape(
                font,
                glyph,
                unit_scale,
                options,
                raster,
                fitting
                    .as_ref()
                    .filter(|_| grids != [None, None])
                    .map(|(_, fitting)| fitting),
            )?
            else {
                continue;
            };
            let path = shape.translated(origin[X_AXIS], origin[Y_AXIS])?;
            if path.fill_edge_count() == 0 {
                continue;
            }
            fills.push(VectorFill {
                path: Arc::new(path),
                color,
                rule: PathFillRule::NonZero,
            });
        }
    }
    Ok(fills)
}

// Bold text is drawn the macOS way: outlines keep their designed shape (no grid
// fitting, which squashes the arches of small bold letters) and stems grow by
// this many pixels per side in x and y, as antialiasing otherwise thins them.
const BOLD_DARKEN: [f64; 2] = [0.15, 0.05];
// Pixels per em up to which bold stems get the whole darkening, and where it ends.
const BOLD_DARKEN_FULL: f64 = 18.0;
const BOLD_DARKEN_END: f64 = 48.0;

fn is_bold(font: &Font) -> bool {
    font.weight_class().is_some_and(|weight| weight >= 600)
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct GlyphShapeKey {
    font: u64,
    glyph: GlyphId,
    scale: u64,
    tolerance: u64,
    depth: u8,
    mask: PathCoverageMask,
    hint: GlyphHintStyle,
}

// Bounded by distinct (face, glyph, size) triples on screen; a size sweep
// such as zooming cannot grow it without limit.
const GLYPH_SHAPE_CACHE_LIMIT: usize = 16_384;

thread_local! {
    static GLYPH_SHAPES: std::cell::RefCell<
        std::collections::HashMap<GlyphShapeKey, Option<Arc<FlattenedPath>>>,
    > = std::cell::RefCell::default();
}

// The flattened outline at pen (0, 0), or None for a glyph without ink.
fn cached_glyph_shape(
    font: &Font,
    glyph: GlyphId,
    unit_scale: f64,
    options: FlattenOptions,
    raster: GlyphRasterOptions,
    fitting: Option<&GlyphGridFitting>,
) -> Result<Option<Arc<FlattenedPath>>, TextRunError> {
    let mask = raster.coverage_mask();
    static NEXT_SHAPE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let key = GlyphShapeKey {
        font: font.id(),
        glyph,
        scale: unit_scale.to_bits(),
        tolerance: options.tolerance.to_bits(),
        depth: options.maximum_depth,
        mask,
        hint: raster.hint_style,
    };
    if let Some(known) = GLYPH_SHAPES.with(|shapes| shapes.borrow().get(&key).cloned()) {
        return Ok(known);
    }
    let outline = font.glyph_outline(glyph)?;
    let mut path = match fitting {
        Some(fitting) => fitting.fit(outline.path(), unit_scale, [0.0, 0.0])?,
        None => outline.path().transformed(VectorTransform::new(
            unit_scale,
            0.0,
            0.0,
            -unit_scale,
            0.0,
            0.0,
        )?)?,
    }
    .flatten(options)?
    .with_coverage_mask(mask);
    if raster.antialias == GlyphAntialias::Gray && is_bold(font) {
        let [dx, dy] = BOLD_DARKEN;
        let size = unit_scale * f64::from(font.units_per_em());
        let fade = ((BOLD_DARKEN_END - size) / (BOLD_DARKEN_END - BOLD_DARKEN_FULL)).clamp(0.0, 1.0);
        if fade > 0.0 && path.fill_edge_count() != 0 {
            path = path.emboldened(dx * fade, dy * fade)?;
        }
    }
    let shape = if path.fill_edge_count() == 0 {
        None
    } else {
        // Hinted or not, the same outline at the same subpixel phase paints the
        // same coverage, so every cached shape can share its rasterized mask.
        path.glyph_origin = Some(PathPoint::new(0.0, 0.0)?);
        path.glyph_shape = NEXT_SHAPE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Some(Arc::new(path))
    };
    GLYPH_SHAPES.with(|shapes| {
        let mut shapes = shapes.borrow_mut();
        if shapes.len() >= GLYPH_SHAPE_CACHE_LIMIT {
            shapes.clear();
        }
        shapes.insert(key, shape.clone());
    });
    Ok(shape)
}

// A COLR layer's palette colour, or the text colour for the foreground index.
fn layer_color(
    palette: Option<crate::surface::RgbaPixel>,
    text: ProfiledColor,
) -> Result<ProfiledColor, TextRunError> {
    let Some(pixel) = palette else {
        return Ok(text);
    };
    color_from_pixel(
        pixel.red,
        pixel.green,
        pixel.blue,
        f64::from(pixel.alpha) / CHANNEL_MAX,
    )
}

fn color_from_pixel(
    red: u8,
    green: u8,
    blue: u8,
    alpha: f64,
) -> Result<ProfiledColor, TextRunError> {
    ProfiledColor::new(
        [red, green, blue].map(|channel| f64::from(channel) / CHANNEL_MAX),
        alpha,
        crate::color::RgbProfile::Srgb,
    )
    .map_err(|_| TextRunError::InvalidShapedOutput)
}

// A colour glyph's ink in logical units: the scaled bitmap box, or the union of its layers.
fn color_glyph_bounds(
    font: &Font,
    font_to_logical: f64,
    glyph: GlyphId,
    baseline: PathPoint,
    pixel_size: f64,
) -> Result<Option<PathBounds>, TextRunError> {
    match font.color_glyph(glyph, pixel_size)? {
        None => Ok(None),
        Some(ColorGlyph::Bitmap(bitmap)) => {
            let scale = pixel_size / f64::from(bitmap.pixels_per_em.max(1));
            let left = baseline.x() + f64::from(bitmap.left) * scale;
            let top = baseline.y() - f64::from(bitmap.top) * scale;
            let right = left + f64::from(bitmap.dimensions.width()) * scale;
            let bottom = top + f64::from(bitmap.dimensions.height()) * scale;
            Ok(PathBounds::from_corners(
                PathPoint::new(left, top)?,
                PathPoint::new(right, bottom)?,
            ))
        }
        Some(ColorGlyph::Layers(layers)) => {
            let transform = VectorTransform::new(
                font_to_logical,
                0.0,
                0.0,
                -font_to_logical,
                baseline.x(),
                baseline.y(),
            )?;
            let mut bounds: Option<PathBounds> = None;
            for layer in layers {
                let outline = font.glyph_outline(layer.glyph)?;
                if let Some(ink) = outline.path().transformed(transform)?.curve_bounds() {
                    bounds = Some(bounds.map_or(ink, |current| current.union(ink)));
                }
            }
            Ok(bounds)
        }
    }
}

// A colour bitmap scaled to the pixel size (as cairo scales a strike) and box-filtered onto output
// pixels: one rectangle fill per row run of equal pixels, in its colour and coverage.
fn color_bitmap_fills(
    bitmap: &ColorGlyphBitmap,
    origin: [f64; 2],
    pixel_size: f64,
    options: FlattenOptions,
) -> Result<Vec<VectorFill>, TextRunError> {
    let scale = pixel_size / f64::from(bitmap.pixels_per_em.max(1));
    let (width, height) = (bitmap.dimensions.width(), bitmap.dimensions.height());
    if !scale.is_finite() || scale <= 0.0 || width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let left = origin[X_AXIS] + f64::from(bitmap.left) * scale;
    let top = origin[Y_AXIS] - f64::from(bitmap.top) * scale;
    let right = left + f64::from(width) * scale;
    let bottom = top + f64::from(height) * scale;
    let columns = (right.ceil() - left.floor()) as usize;
    let rows = (bottom.ceil() - top.floor()) as usize;
    if columns.saturating_mul(rows) > MAX_COLOR_BITMAP_OUTPUT_PIXELS {
        return Err(TextRunError::ArithmeticOverflow);
    }
    // Source pixel span overlapping one output cell along an axis, with overlap lengths.
    let span = |cell: f64, start: f64, count: u32| {
        let first = ((cell - start) / scale).floor().max(0.0) as u32;
        let last = (((cell + 1.0 - start) / scale).ceil().max(0.0) as u32).min(count);
        (first..last).map(move |index| {
            let low = (start + f64::from(index) * scale).max(cell);
            let high = (start + f64::from(index + 1) * scale).min(cell + 1.0);
            (index, (high - low).max(0.0))
        })
    };
    let mut fills = Vec::new();
    for row in 0..rows {
        let y = top.floor() + row as f64;
        let mut run: Option<(f64, [u8; 4])> = None;
        for column in 0..=columns {
            let x = left.floor() + column as f64;
            let cell = if column < columns {
                let mut sums = [0.0f64; 4];
                for (source_y, weight_y) in span(y, top, height) {
                    for (source_x, weight_x) in span(x, left, width) {
                        let pixel = bitmap.pixels[(source_y * width + source_x) as usize];
                        let weight = weight_x * weight_y * f64::from(pixel.alpha) / CHANNEL_MAX;
                        sums[0] += weight * f64::from(pixel.red);
                        sums[1] += weight * f64::from(pixel.green);
                        sums[2] += weight * f64::from(pixel.blue);
                        sums[3] += weight;
                    }
                }
                let alpha = sums[3].min(1.0);
                (alpha > 0.0).then(|| {
                    let channel = |sum: f64| (sum / sums[3]).round().clamp(0.0, CHANNEL_MAX) as u8;
                    let coverage = (alpha * CHANNEL_MAX).round() as u8;
                    [
                        channel(sums[0]),
                        channel(sums[1]),
                        channel(sums[2]),
                        coverage,
                    ]
                })
            } else {
                None
            };
            if run.is_some_and(|(_, value)| Some(value) != cell) {
                let (start, value) = run.take().expect("open bitmap run");
                fills.push(bitmap_run_fill(start, x, y, value, options)?);
            }
            if run.is_none() {
                run = cell.map(|value| (x, value));
            }
        }
    }
    Ok(fills)
}

fn bitmap_run_fill(
    start: f64,
    end: f64,
    y: f64,
    value: [u8; 4],
    options: FlattenOptions,
) -> Result<VectorFill, TextRunError> {
    let mut builder = PathBuilder::new();
    builder.push(PathCommand::Move(PathPoint::new(start, y)?))?;
    builder.push(PathCommand::Line(PathPoint::new(end, y)?))?;
    builder.push(PathCommand::Line(PathPoint::new(end, y + 1.0)?))?;
    builder.push(PathCommand::Line(PathPoint::new(start, y + 1.0)?))?;
    builder.push(PathCommand::Close)?;
    Ok(VectorFill {
        path: Arc::new(builder.snapshot().flatten(options)?),
        color: color_from_pixel(
            value[0],
            value[1],
            value[2],
            f64::from(value[3]) / CHANNEL_MAX,
        )?,
        rule: PathFillRule::NonZero,
    })
}

// One aligned outline edge on a fitting axis in output pixels from the glyph origin, with the
// glyph's material on the increasing (low edge) or decreasing side of the coordinate.
#[derive(Clone, Copy)]
struct GridEdge {
    position: f64,
    low: bool,
}

// Autohinter-style fitting of one glyph: aligned edges snap to the grid, zone edges to rounded
// zone heights (small overshoots suppressed), stems keep a rounded width of at least one step.
struct GlyphGridFitting {
    grids: [Option<f64>; 2],
    zones: crate::font::FontHintZones,
    em: f64,
}

impl GlyphGridFitting {
    // Every outline point, controls included, moves by the piecewise-linear map through its
    // axis edges; y is fitted upward from the origin, then flipped to screen-down output.
    fn fit(
        &self,
        outline: &PathSnapshot,
        scale: f64,
        origin: [f64; 2],
    ) -> Result<PathSnapshot, TextRunError> {
        let mut contours = outline_contours(outline);
        // Fit side-by-side components independently. For example, the dot in
        // an fi ligature must not move the inner curve of the f. Overlapping
        // contours (including counters) still share a grid.
        let left =
            |c: &Vec<(PathPoint, bool)>| c.iter().map(|(p, _)| p.x()).fold(f64::INFINITY, f64::min);
        contours.sort_by(|a, b| left(a).total_cmp(&left(b)));
        let mut remaining = contours.as_slice();
        let mut groups = Vec::new();
        while let Some(first) = remaining.first() {
            let start = left(first);
            let mut right = start;
            let mut count = 0;
            for contour in remaining {
                if left(contour) > right {
                    break;
                }
                right = contour
                    .iter()
                    .map(|(point, _)| point.x())
                    .fold(right, f64::max);
                count += 1;
            }
            let (component, rest) = remaining.split_at(count);
            remaining = rest;
            let clockwise = contour_area(component) <= 0.0;
            let fit = |axis: usize| {
                self.grids[axis].map_or_else(Vec::new, |grid| {
                    let edges = axis_edges(component, axis, scale, clockwise);
                    self.fit_axis(&edges, axis, grid, scale)
                })
            };
            groups.push((start, fit(X_AXIS), fit(Y_AXIS)));
        }
        let place = |point: PathPoint| {
            let index = groups.partition_point(|(left, ..)| *left <= point.x());
            let mut x = point.x() * scale;
            let mut y = point.y() * scale;
            if let Some((_, horizontal, vertical)) = groups[..index].last() {
                x = grid_map(horizontal, x);
                y = grid_map(vertical, y);
            }
            PathPoint::new(origin[X_AXIS] + x, origin[Y_AXIS] - y)
        };
        let mut commands = Vec::with_capacity(outline.commands().len());
        for command in outline.commands() {
            commands.push(match *command {
                PathCommand::Move(point) => PathCommand::Move(place(point)?),
                PathCommand::Line(point) => PathCommand::Line(place(point)?),
                PathCommand::Quadratic { control, end } => PathCommand::Quadratic {
                    control: place(control)?,
                    end: place(end)?,
                },
                PathCommand::Cubic {
                    control_one,
                    control_two,
                    end,
                } => PathCommand::Cubic {
                    control_one: place(control_one)?,
                    control_two: place(control_two)?,
                    end: place(end)?,
                },
                PathCommand::Close => PathCommand::Close,
            });
        }
        Ok(PathSnapshot::from_commands(commands)?)
    }

    // Zones first (vertical axis only), then stems anchored on a fitted edge or their rounded low
    // edge, then the remaining edges; fitted positions never reverse the original edge order.
    fn fit_axis(&self, edges: &[GridEdge], axis: usize, grid: f64, scale: f64) -> Vec<(f64, f64)> {
        let snap = |value: f64| (value / grid).round() * grid;
        let mut fitted: Vec<Option<f64>> = vec![None; edges.len()];
        if axis == Y_AXIS {
            let fuzz = HINT_ZONE_FUZZ_EM * self.em * scale;
            let zones = [
                Some((self.zones.baseline, false)),
                self.zones.x_height.map(|zone| (zone, true)),
                self.zones.cap_height.map(|zone| (zone, true)),
            ];
            for (edge, target) in edges.iter().zip(fitted.iter_mut()) {
                for (zone, top) in zones.iter().flatten() {
                    let reference = zone.reference * scale;
                    let reach = reference + zone.overshoot * scale;
                    let (low, high) = (reference.min(reach) - fuzz, reference.max(reach) + fuzz);
                    if edge.low != *top && (low..=high).contains(&edge.position) {
                        *target = Some(snap(reference) + snap(edge.position - reference));
                        break;
                    }
                }
            }
        }
        let max_stem = MAX_STEM_EM * self.em * scale;
        for index in 1..edges.len() {
            let (low, high) = (edges[index - 1], edges[index]);
            let width = high.position - low.position;
            if !low.low || high.low || width <= EDGE_MERGE_PIXELS || width > max_stem {
                continue;
            }
            let width = snap(width).max(grid);
            match (fitted[index - 1], fitted[index]) {
                (Some(start), None) => fitted[index] = Some(start + width),
                (None, Some(end)) => fitted[index - 1] = Some(end - width),
                (None, None) => {
                    let start = snap(low.position);
                    fitted[index - 1] = Some(start);
                    fitted[index] = Some(start + width);
                }
                (Some(_), Some(_)) => {}
            }
        }
        let mut pairs = Vec::with_capacity(edges.len());
        let mut floor = f64::NEG_INFINITY;
        for (edge, target) in edges.iter().zip(fitted) {
            let position = target.unwrap_or_else(|| snap(edge.position)).max(floor);
            floor = position;
            pairs.push((edge.position, position));
        }
        pairs
    }
}

// Contours as cyclic point lists with on-curve flags; move-only contours carry no edges.
fn outline_contours(outline: &PathSnapshot) -> Vec<Vec<(PathPoint, bool)>> {
    let mut contours = Vec::new();
    let mut current: Vec<(PathPoint, bool)> = Vec::new();
    let mut finish = |current: &mut Vec<(PathPoint, bool)>| {
        if current.len() > 1 {
            contours.push(std::mem::take(current));
        } else {
            current.clear();
        }
    };
    for command in outline.commands() {
        match *command {
            PathCommand::Move(point) => {
                finish(&mut current);
                current.push((point, true));
            }
            PathCommand::Line(point) => current.push((point, true)),
            PathCommand::Quadratic { control, end } => {
                current.extend([(control, false), (end, true)]);
            }
            PathCommand::Cubic {
                control_one,
                control_two,
                end,
            } => current.extend([(control_one, false), (control_two, false), (end, true)]),
            PathCommand::Close => finish(&mut current),
        }
    }
    finish(&mut current);
    contours
}

// Shoelace area of the control polygons in y-up font units; negative means clockwise outers.
fn contour_area(contours: &[Vec<(PathPoint, bool)>]) -> f64 {
    let mut twice = 0.0;
    for contour in contours {
        for (index, (point, _)) in contour.iter().enumerate() {
            let next = contour[(index + 1) % contour.len()].0;
            twice += point.x() * next.y() - next.x() * point.y();
        }
    }
    twice / 2.0
}

// On-curve points whose outgoing or incoming tangent is aligned with the other axis become edge
// candidates; tangent direction and outline orientation tell which side holds the material.
fn axis_edges(
    contours: &[Vec<(PathPoint, bool)>],
    axis: usize,
    scale: f64,
    clockwise: bool,
) -> Vec<GridEdge> {
    let coordinate = |point: PathPoint| if axis == X_AXIS { point.x() } else { point.y() };
    let mut candidates = Vec::new();
    for contour in contours {
        let count = contour.len() as isize;
        for (index, &(point, on_curve)) in contour.iter().enumerate() {
            if !on_curve {
                continue;
            }
            let neighbour = |step: isize| {
                (1..count)
                    .map(|distance| {
                        contour[(index as isize + step * distance).rem_euclid(count) as usize].0
                    })
                    .find(|other| *other != point)
            };
            let (Some(previous), Some(next)) = (neighbour(-1), neighbour(1)) else {
                continue;
            };
            let tangents = [
                [next.x() - point.x(), next.y() - point.y()],
                [point.x() - previous.x(), point.y() - previous.y()],
            ];
            let aligned = tangents.into_iter().find(|tangent| {
                let run = tangent[1 - axis].abs();
                run > 0.0 && tangent[axis].abs() * ALIGNED_EDGE_RATIO <= run
            });
            let Some(tangent) = aligned else {
                continue;
            };
            let run = tangent[1 - axis];
            let increasing = if axis == Y_AXIS { run < 0.0 } else { run > 0.0 };
            candidates.push(GridEdge {
                position: coordinate(point) * scale,
                low: increasing == clockwise,
            });
        }
    }
    candidates.sort_by(|a, b| a.position.total_cmp(&b.position));
    let mut edges: Vec<GridEdge> = Vec::with_capacity(candidates.len());
    for candidate in candidates {
        let duplicate = edges
            .iter()
            .rev()
            .take_while(|edge| candidate.position - edge.position <= EDGE_MERGE_PIXELS)
            .any(|edge| edge.low == candidate.low);
        if !duplicate {
            edges.push(candidate);
        }
    }
    edges
}

// Piecewise-linear interpolation through fitted edges; outside them the nearest edge's shift
// applies, and an unfitted axis keeps the value.
fn grid_map(pairs: &[(f64, f64)], value: f64) -> f64 {
    let (Some(first), Some(last)) = (pairs.first(), pairs.last()) else {
        return value;
    };
    if value <= first.0 {
        return value + first.1 - first.0;
    }
    if value >= last.0 {
        return value + last.1 - last.0;
    }
    let next = pairs.partition_point(|pair| pair.0 <= value);
    let (low, high) = (pairs[next - 1], pairs[next]);
    if high.0 == low.0 {
        return value + low.1 - low.0;
    }
    low.1 + (value - low.0) * (high.1 - low.1) / (high.0 - low.0)
}

/// Horizontal shaping direction determines the required monotone byte-cluster
/// order. It never reverses supplied glyphs or changes signed advances.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextShapeDirection {
    /// Ascending cluster starts, including repeated starts for one cluster.
    LeftToRight,
    /// Descending cluster starts, including repeated starts for one cluster.
    RightToLeft,
}

/// Engine output in unscaled font design units, in engine glyph order, for the exact retained Font.
/// Admission checks numeric membership and byte boundaries but cannot authenticate the producer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShapedGlyphInput {
    /// Index in the retained font, including explicit glyph zero.
    pub glyph: GlyphId,
    /// Original UTF-8 byte cluster start, without normalization or scalar indexing.
    pub byte_cluster: usize,
    /// Signed horizontal pen motion in font units.
    pub x_advance: i32,
    /// Signed upward pen motion in font units.
    pub y_advance: i32,
    /// Signed horizontal placement relative to the current pen, in font units.
    pub x_offset: i32,
    /// Signed upward placement relative to the current pen, in font units.
    pub y_offset: i32,
    /// Producer-supplied cluster break metadata, retained without proof of safety.
    pub unsafe_to_break: bool,
}

/// Explicit baseline, em size, direction and glyph-zero policy. Geometry uses
/// screen-down logical coordinates; raw engine y coordinates point upward.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedTextRunOptions {
    /// Logical baseline origin.
    pub baseline: PathPoint,
    /// Nonnegative finite em size.
    pub font_size: f64,
    /// Required monotone cluster order; no bidi itemization is inferred.
    pub direction: TextShapeDirection,
    /// Reject output glyph zero or explicitly retain its font-local outline.
    pub missing_glyphs: MissingGlyphPolicy,
}

impl ShapedTextRunOptions {
    /// Construct explicit geometry and direction with output glyph-zero rejection.
    pub const fn new(baseline: PathPoint, font_size: f64, direction: TextShapeDirection) -> Self {
        Self {
            baseline,
            font_size,
            direction,
            missing_glyphs: MissingGlyphPolicy::Reject,
        }
    }
}

/// One engine glyph with checked logical placement; cluster end is the next distinct cluster start.
/// A byte-coverage convention, not a grapheme boundary; tab ordinals are inert zero glyphs.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedTextGlyph {
    /// Original font-unit glyph, cluster, offsets, advances and producer flags.
    pub source: ShapedGlyphInput,
    /// Exclusive derived cluster byte end.
    pub byte_end: usize,
    /// Logical glyph baseline after signed offsets and y-axis conversion.
    pub baseline: PathPoint,
}

#[derive(Clone, Copy, Default)]
struct GlyphSpacing {
    advance: f64,
    offset: f64,
}

/// Original text, fonts and engine-order placements (in primary units); glyph_faces names each
/// glyph's font (0 primary, n fallback_fonts[n - 1], empty: all primary). Outlines decode lazily.
pub struct ShapedTextRun {
    font: Arc<Font>,
    fallback_fonts: Vec<Arc<Font>>,
    glyph_faces: Vec<u16>,
    text: String,
    options: ShapedTextRunOptions,
    glyphs: Vec<ShapedTextGlyph>,
    font_to_logical: f64,
    advance_units: [i64; 2],
    shaping: Option<TextShapingConfig>,
    spacing: Vec<GlyphSpacing>,
    letter_adjustments: Vec<GlyphSpacing>,
    empty_glyph: Option<usize>,
    tab_glyphs: Vec<usize>,
    inert: Option<InertRun>,
}

// A run whose glyphs are all inert: one tab whose advance the layout sets, or unknown scalars
// drawn as Pango hex boxes.
enum InertRun {
    Tab,
    HexBoxes(Arc<TextHexBoxMetrics>),
}

/// Pango hex box geometry (pangocairo hex box info): mini font at size / 2.2, one row below 6 px,
/// pads of height / 43 and the largest digit ink; hinted metrics round values up to whole pixels.
pub struct TextHexBoxMetrics {
    mini_font: Arc<Font>,
    mini_scale: f64,
    rows: usize,
    pad: f64,
    digit_width: f64,
    digit_height: f64,
    box_height: f64,
    box_descent: f64,
    raster: GlyphRasterOptions,
}

impl TextHexBoxMetrics {
    pub fn new(
        font: &Font,
        font_size: f64,
        mini_font: Arc<Font>,
        raster: GlyphRasterOptions,
    ) -> Result<Self, TextRunError> {
        let hint = |value: f64| {
            if raster.hint_metrics {
                (value - HEX_BOX_HINT_EPSILON).ceil()
            } else {
                value
            }
        };
        let mut mini_size = hint(font_size / HEX_BOX_MINI_SIZE_DIVISOR);
        let mut rows = HEX_BOX_ROWS;
        if raster.hint_metrics && mini_size < HEX_BOX_SINGLE_ROW_MINI_SIZE {
            rows = 1;
            mini_size = (font_size - 1.0).clamp(0.0, HEX_BOX_SINGLE_ROW_MINI_SIZE);
        }
        let mini_scale = font_scale(&mini_font, mini_size)?;
        let origin = PathPoint::new(0.0, 0.0)?;
        let (mut digit_width, mut digit_height) = (0.0f64, 0.0f64);
        for digit in HEX_BOX_DIGITS.chars() {
            let Some(glyph) = mini_font.glyph_for_char(digit)? else {
                continue;
            };
            let placement = (mini_font.as_ref(), mini_scale, glyph, origin);
            let ink = glyph_ink_bounds(std::iter::once(placement))?;
            if let Some(ink) = ink {
                digit_width = digit_width.max(ink.maximum().x() - ink.minimum().x());
                digit_height = digit_height.max(ink.maximum().y() - ink.minimum().y());
            }
        }
        let scale = font_scale(font, font_size)?;
        let metrics = font.metrics();
        let line = TextLineMetrics {
            ascent: f64::from(metrics.ascent) * scale,
            descent: f64::from(metrics.descent) * scale,
            line_gap: 0.0,
            baseline_stride: 0.0,
        }
        .hinted(raster);
        let (mut ascent, mut descent) = (line.ascent, -line.descent);
        if ascent + descent <= 0.0 {
            (ascent, descent) = (HEX_BOX_FALLBACK_HEIGHT, 0.0);
        }
        let height = ascent + descent;
        let pad = hint((height / HEX_BOX_PAD_DIVISOR).min(mini_size));
        let (digit_width, digit_height) = (hint(digit_width), hint(digit_height));
        let box_height = 3.0 * pad + rows as f64 * (pad + digit_height);
        let box_descent = if rows == 1 || box_height <= ascent {
            2.0 * pad
        } else if box_height <= height - 2.0 * pad {
            2.0 * pad + box_height - ascent
        } else {
            descent * box_height / height
        };
        if !box_height.is_finite() || !box_descent.is_finite() {
            return Err(TextRunError::ArithmeticOverflow);
        }
        Ok(Self {
            mini_font,
            mini_scale,
            rows,
            pad,
            digit_width,
            digit_height,
            box_height,
            box_descent,
            raster,
        })
    }

    fn label(&self, character: char) -> (String, usize, usize) {
        hex_box_label(character, self.rows)
    }

    /// Logical advance of the box drawn for one scalar.
    pub fn width(&self, character: char) -> f64 {
        let (_, _, columns) = self.label(character);
        HEX_BOX_LOGICAL_PADS * self.pad + columns as f64 * (self.digit_width + self.pad)
    }

    // Frame rectangle (x, y, width, height) of a box whose glyph origin is the baseline point.
    fn frame(&self, baseline: PathPoint, width: f64) -> [f64; 4] {
        [
            baseline.x() + HEX_BOX_FRAME_LEFT_PADS * self.pad,
            baseline.y() + self.box_descent - self.box_height + HEX_BOX_FRAME_TOP_PADS * self.pad,
            width - HEX_BOX_FRAME_INSET_PADS * self.pad,
            self.box_height - self.pad,
        ]
    }

    // A frame stroked one pad wide (outer minus inner rectangle, even-odd), then the mini-font
    // characters with their baselines in rows ending two pads above the box bottom.
    fn fills(
        &self,
        character: char,
        baseline: PathPoint,
        width: f64,
        output_scale: f64,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        let [x, y, frame_width, frame_height] = self.frame(baseline, width);
        let half = self.pad / 2.0;
        let mut path = crate::vector_path::PathBuilder::new();
        for [left, top, right, bottom] in [
            [
                x - half,
                y - half,
                x + frame_width + half,
                y + frame_height + half,
            ],
            [
                x + half,
                y + half,
                x + frame_width - half,
                y + frame_height - half,
            ],
        ] {
            if right <= left || bottom <= top {
                continue;
            }
            let point = |x: f64, y: f64| PathPoint::new(x * output_scale, y * output_scale);
            for command in [
                PathCommand::Move(point(left, top)?),
                PathCommand::Line(point(right, top)?),
                PathCommand::Line(point(right, bottom)?),
                PathCommand::Line(point(left, bottom)?),
                PathCommand::Close,
            ] {
                path.push(command)?;
            }
        }
        let mut fills = Vec::new();
        let frame = path.snapshot().flatten(options)?;
        if frame.fill_edge_count() != 0 {
            fills.push(VectorFill {
                path: Arc::new(frame),
                color,
                rule: PathFillRule::EvenOdd,
            });
        }
        let (label, rows, columns) = self.label(character);
        let left = baseline.x() + HEX_BOX_DIGIT_LEFT_PADS * self.pad;
        let bottom = baseline.y() + self.box_descent - HEX_BOX_DIGIT_BOTTOM_PADS * self.pad;
        let mut placements = Vec::with_capacity(label.len());
        for (index, digit) in label.chars().enumerate() {
            let Some(glyph) = self.mini_font.glyph_for_char(digit)? else {
                continue;
            };
            let (row, column) = (index / columns, index % columns);
            let origin = PathPoint::new(
                left + column as f64 * (self.digit_width + self.pad),
                bottom - (rows - 1 - row) as f64 * (self.digit_height + self.pad),
            )?;
            placements.push((
                self.mini_font.as_ref(),
                self.mini_scale,
                glyph,
                origin,
                color,
            ));
        }
        fills.extend(prepare_glyph_fills(
            placements.into_iter(),
            output_scale,
            options,
            self.raster,
        )?);
        Ok(fills)
    }
}

/// Box text as Pango chooses it: LS and PS name the separators, other scalars show four or six
/// hex digits in rows; returns the text with its rows and columns.
pub(crate) fn hex_box_label(character: char, rows: usize) -> (String, usize, usize) {
    match character {
        '\u{2028}' => ("LS".to_owned(), 1, 2),
        '\u{2029}' => ("PS".to_owned(), 1, 2),
        _ if u32::from(character) > u32::from(u16::MAX) => (
            format!("{:06X}", u32::from(character)),
            rows,
            HEX_BOX_SUPPLEMENTARY_DIGITS / rows,
        ),
        _ => (
            format!("{:04X}", u32::from(character)),
            rows,
            HEX_BOX_BMP_DIGITS / rows,
        ),
    }
}

impl ShapedTextRun {
    /// Admit font-local output with monotone original UTF-8 clusters; control scalars
    /// reject. Empty output for nonempty text is allowed; failure publishes no partial run.
    pub fn from_glyphs(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextRunOptions,
        output: &[ShapedGlyphInput],
    ) -> Result<Self, TextRunError> {
        Self::from_face_glyphs(font, FallbackGlyphs::default(), text, options, output)
    }

    // from_glyphs where fallback.faces (when not empty) names each glyph's font.
    fn from_face_glyphs(
        font: Arc<Font>,
        fallback: FallbackGlyphs,
        text: &str,
        options: ShapedTextRunOptions,
        output: &[ShapedGlyphInput],
    ) -> Result<Self, TextRunError> {
        let font_to_logical = font_scale(&font, options.font_size)?;
        reject_controls(text)?;
        if !fallback.faces.is_empty() && fallback.faces.len() != output.len() {
            return Err(TextRunError::InvalidShapedOutput);
        }
        let mut previous = None;
        for (index, glyph) in output.iter().enumerate() {
            let glyph_font = match fallback.faces.get(index).copied().unwrap_or(0) {
                0 => &font,
                face => fallback
                    .fonts
                    .get(usize::from(face) - 1)
                    .ok_or(TextRunError::InvalidShapedOutput)?,
            };
            if glyph.glyph.value() >= glyph_font.glyph_count()
                || glyph.byte_cluster >= text.len()
                || !text.is_char_boundary(glyph.byte_cluster)
            {
                return Err(TextRunError::InvalidShapedOutput);
            }
            if let Some(cluster) = previous {
                let ordered = match options.direction {
                    TextShapeDirection::LeftToRight => cluster <= glyph.byte_cluster,
                    TextShapeDirection::RightToLeft => cluster >= glyph.byte_cluster,
                };
                if !ordered {
                    return Err(TextRunError::InvalidShapedOutput);
                }
            }
            if glyph.glyph.value() == 0 && options.missing_glyphs == MissingGlyphPolicy::Reject {
                return Err(TextRunError::MissingGlyphCluster {
                    byte_start: glyph.byte_cluster,
                });
            }
            previous = Some(glyph.byte_cluster);
        }
        let mut clusters: Vec<usize> = output.iter().map(|glyph| glyph.byte_cluster).collect();
        clusters.sort_unstable();
        clusters.dedup();
        let mut glyphs = Vec::with_capacity(output.len());
        let mut pen = [0i64; 2];
        for source in output.iter().copied() {
            let baseline = shaped_baseline(options.baseline, pen, source, font_to_logical)?;
            advance_shaped_pen(&mut pen, source)?;
            validate_shaped_pen(options.baseline, pen, font_to_logical)?;
            let next = clusters.partition_point(|cluster| *cluster <= source.byte_cluster);
            let byte_end = clusters.get(next).copied().unwrap_or(text.len());
            glyphs.push(ShapedTextGlyph {
                source,
                byte_end,
                baseline,
            });
        }
        Ok(Self {
            font,
            fallback_fonts: fallback.fonts,
            glyph_faces: fallback.faces,
            text: text.to_owned(),
            options,
            glyphs,
            font_to_logical,
            advance_units: pen,
            shaping: None,
            spacing: Vec::new(),
            letter_adjustments: Vec::new(),
            empty_glyph: None,
            tab_glyphs: Vec::new(),
            inert: None,
        })
    }

    /// Shape one itemized horizontal run with the pure Rust engine; script and direction are
    /// required. No bidi, fallback or discovery; table parsing is fail-soft.
    pub fn from_text(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextRunOptions,
        configuration: &TextShapingConfig,
    ) -> Result<Self, TextRunError> {
        Self::from_text_with_context(font, text, "", "", options, configuration)
    }

    // Tabs break shaping contexts and own inert glyph ordinals with logical advances.
    // RTL reverses fragments for visual glyph storage, keeping monotone byte clusters.
    pub(crate) fn from_text_with_tabs(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextRunOptions,
        configuration: &TextShapingConfig,
        tabs: &crate::text_layout::TextTabStops,
        indent: f64,
        normalize_spacing: bool,
    ) -> Result<Self, TextRunError> {
        enum Fragment {
            Text { start: usize, run: ShapedTextRun },
            Tab { byte: usize, advance: f64 },
        }
        let font_to_logical = font_scale(&font, options.font_size)?;
        configuration.prepare(text)?;
        let mut fragments = Vec::new();
        let mut start = 0usize;
        let mut pen = 0.0;
        let mut tab_index = 0;
        let mut pending_tab: Option<(usize, crate::text_layout::TextTabField)> = None;
        for end in text
            .match_indices('\t')
            .map(|(byte, _)| byte)
            .chain(std::iter::once(text.len()))
        {
            if start < end {
                let local =
                    crate::text_layout::copy_shaping_configuration(configuration, text, start..end)
                        .map_err(|error| TextRunError::Tabs(Box::new(error)))?;
                let mut run = Self::from_text_with_context(
                    font.clone(),
                    &text[start..end],
                    &text[..start],
                    &text[end..],
                    options,
                    &local,
                )
                .map_err(|error| crate::text_layout::source_error(error, start))?;
                run.retain_item_letter_spacing(text, start)?;
                let advance = run.advance();
                if advance[1] != 0.0 || !advance[0].is_finite() {
                    return Err(TextRunError::InvalidShapedOutput);
                }
                if let Some((index, field)) = pending_tab.as_mut() {
                    let adjustment = field
                        .push_run(&run)
                        .map_err(|error| TextRunError::Tabs(Box::new(error)))?;
                    let Some(Fragment::Tab { advance, .. }) = fragments.get_mut(*index) else {
                        return Err(TextRunError::InvalidShapedOutput);
                    };
                    *advance = adjustment.after;
                    pen += adjustment.after - adjustment.before;
                }
                pen += advance[0];
                fragments.push(Fragment::Text { start, run });
            }
            if end < text.len() {
                let placement = tabs
                    .placement(pen, indent, tab_index)
                    .map_err(|error| TextRunError::Tabs(Box::new(error)))?;
                let field = crate::text_layout::TextTabField::new(placement)
                    .map_err(|error| TextRunError::Tabs(Box::new(error)))?;
                pen += placement.advance;
                tab_index = placement.index;
                pending_tab = Some((fragments.len(), field));
                fragments.push(Fragment::Tab {
                    byte: end,
                    advance: placement.advance,
                });
                start = end + 1;
            }
        }
        if options.direction == TextShapeDirection::RightToLeft {
            fragments.reverse();
        }
        let mut glyphs = Vec::new();
        let mut spacing = Vec::new();
        let mut letter_adjustments = Vec::new();
        let mut tab_glyphs = Vec::new();
        let mut advance_units = [0i64; 2];
        let mut fallback = FallbackGlyphs::default();
        for fragment in fragments {
            match fragment {
                Fragment::Text { start, run } => {
                    for index in 0..run.glyphs.len() {
                        let face = match run.glyph_faces.get(index).copied().unwrap_or(0) {
                            0 => 0,
                            _ => {
                                let used = run.glyph_font(index);
                                let position = fallback
                                    .fonts
                                    .iter()
                                    .position(|known| Arc::ptr_eq(known, used))
                                    .unwrap_or_else(|| {
                                        fallback.fonts.push(used.clone());
                                        fallback.fonts.len() - 1
                                    });
                                u16::try_from(position + 1)
                                    .map_err(|_| TextRunError::ArithmeticOverflow)?
                            }
                        };
                        fallback.faces.push(face);
                    }
                    for (index, mut glyph) in run.glyphs.into_iter().enumerate() {
                        glyph.source.byte_cluster += start;
                        glyph.byte_end += start;
                        advance_shaped_pen(&mut advance_units, glyph.source)?;
                        glyphs.push(glyph);
                        spacing.push(run.spacing.get(index).copied().unwrap_or_default());
                        letter_adjustments.push(
                            run.letter_adjustments
                                .get(index)
                                .copied()
                                .unwrap_or_default(),
                        );
                    }
                }
                Fragment::Tab { byte, advance } => {
                    fallback.faces.push(0);
                    tab_glyphs.push(glyphs.len());
                    glyphs.push(ShapedTextGlyph {
                        source: ShapedGlyphInput {
                            glyph: GlyphId::new(0),
                            byte_cluster: byte,
                            x_advance: 0,
                            y_advance: 0,
                            x_offset: 0,
                            y_offset: 0,
                            unsafe_to_break: false,
                        },
                        byte_end: byte + 1,
                        baseline: options.baseline,
                    });
                    spacing.push(GlyphSpacing {
                        advance,
                        offset: 0.0,
                    });
                    letter_adjustments.push(GlyphSpacing::default());
                }
            }
        }
        if fallback.fonts.is_empty() {
            fallback.faces.clear();
        }
        let mut run = Self {
            font,
            fallback_fonts: fallback.fonts,
            glyph_faces: fallback.faces,
            text: text.to_owned(),
            options,
            glyphs,
            font_to_logical,
            advance_units,
            shaping: Some(configuration.clone()),
            spacing,
            letter_adjustments,
            empty_glyph: None,
            tab_glyphs,
            inert: None,
        }
        .reposition(options.baseline)?;
        if normalize_spacing {
            space_shaped_line(
                text,
                &mut [TextLineItem::Glyphs {
                    run: &mut run,
                    source_byte: 0,
                }],
                options.direction,
            )?;
        }
        Ok(run)
    }

    pub fn glyph_is_tab(&self, ordinal: usize) -> bool {
        self.tab_glyphs.binary_search(&ordinal).is_ok()
            || matches!(self.inert, Some(InertRun::Tab)) && ordinal < self.glyphs.len()
    }

    // Glyphs without outline ink: collapsed spaces, tabs and hex boxes (drawn separately).
    fn glyph_is_inert(&self, ordinal: usize) -> bool {
        self.empty_glyph == Some(ordinal) || self.glyph_is_tab(ordinal) || self.inert.is_some()
    }

    /// One inert glyph per scalar: a tab (boxes None) whose advance the layout sets, or unknown
    /// scalars drawn as Pango hex boxes. Line metrics come from font; raster from the context.
    pub fn inert(
        font: Arc<Font>,
        text: &str,
        options: ShapedTextRunOptions,
        raster: GlyphRasterOptions,
        boxes: Option<Arc<TextHexBoxMetrics>>,
    ) -> Result<Self, TextRunError> {
        let font_to_logical = font_scale(&font, options.font_size)?;
        if text.is_empty() || boxes.is_none() && text != "\t" {
            return Err(TextRunError::InvalidShapedOutput);
        }
        let mut scalars: Vec<(usize, char)> = text.char_indices().collect();
        if options.direction == TextShapeDirection::RightToLeft {
            scalars.reverse();
        }
        let mut glyphs = Vec::with_capacity(scalars.len());
        let mut spacing = Vec::with_capacity(scalars.len());
        for (byte, character) in scalars {
            glyphs.push(ShapedTextGlyph {
                source: ShapedGlyphInput {
                    glyph: GlyphId::new(0),
                    byte_cluster: byte,
                    x_advance: 0,
                    y_advance: 0,
                    x_offset: 0,
                    y_offset: 0,
                    unsafe_to_break: false,
                },
                byte_end: byte + character.len_utf8(),
                baseline: options.baseline,
            });
            spacing.push(GlyphSpacing {
                advance: boxes.as_ref().map_or(0.0, |boxes| boxes.width(character)),
                offset: 0.0,
            });
        }
        let mut shaping = TextShapingConfig::new(*b"Zyyy");
        shaping.raster = raster;
        let mut run = Self {
            font,
            fallback_fonts: Vec::new(),
            glyph_faces: Vec::new(),
            text: text.to_owned(),
            options,
            letter_adjustments: vec![GlyphSpacing::default(); glyphs.len()],
            glyphs,
            font_to_logical,
            advance_units: [0, 0],
            shaping: Some(shaping),
            spacing,
            empty_glyph: None,
            tab_glyphs: Vec::new(),
            inert: Some(match boxes {
                Some(boxes) => InertRun::HexBoxes(boxes),
                None => InertRun::Tab,
            }),
        };
        run.replay_positions(options.baseline)?;
        Ok(run)
    }

    // A layout widens an inert tab run to reach its stop.
    pub(crate) fn widen_inert_tab(&mut self, advance: f64) -> Result<(), TextRunError> {
        if !matches!(self.inert, Some(InertRun::Tab)) || !advance.is_finite() {
            return Err(TextRunError::InvalidShapedOutput);
        }
        if let Some(spacing) = self.spacing.first_mut() {
            spacing.advance += advance;
        }
        let baseline = self.options.baseline;
        self.replay_positions(baseline)
    }

    pub fn is_inert_tab(&self) -> bool {
        matches!(self.inert, Some(InertRun::Tab))
    }

    // Hex box fills of an inert box run, each box at its glyph origin and advance.
    fn hex_box_fills(
        &self,
        output_scale: f64,
        options: FlattenOptions,
        colors: &mut dyn Iterator<Item = ProfiledColor>,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        let Some(InertRun::HexBoxes(boxes)) = &self.inert else {
            return Ok(Vec::new());
        };
        let mut fills = Vec::new();
        for (index, glyph) in self.glyphs.iter().enumerate() {
            let color = colors.next().ok_or(TextRunError::InvalidShapedOutput)?;
            let character = self.text[glyph.source.byte_cluster..]
                .chars()
                .next()
                .ok_or(TextRunError::InvalidShapedOutput)?;
            let width = self.glyph_advance(index).map_or(0.0, |advance| advance[0]);
            fills.extend(boxes.fills(
                character,
                glyph.baseline,
                width,
                output_scale,
                options,
                color,
            )?);
        }
        Ok(fills)
    }

    /// Shape local cluster offsets using neighboring text for joining context. The context
    /// is borrowed and must be supplied again to reshape; repositioning keeps the glyphs.
    pub fn from_text_with_context(
        font: Arc<Font>,
        text: &str,
        before: &str,
        after: &str,
        options: ShapedTextRunOptions,
        configuration: &TextShapingConfig,
    ) -> Result<Self, TextRunError> {
        font_scale(&font, options.font_size)?;
        reject_controls(text)?;
        let context = ShapingContext {
            text,
            before,
            after,
            direction: options.direction,
            configuration,
        };
        let output = context.shape(&font, 0..text.len())?;
        let missing = output.iter().any(|glyph| glyph.glyph.value() == 0)
            || configuration.fallback.is_some()
                && text.chars().any(|character| {
                    crate::text_boundaries::emoji_presentation_cluster(
                        character.encode_utf8(&mut [0; 4]),
                    )
                });
        let mut run = match &configuration.fallback {
            Some(fallback) if missing => {
                let (output, fallback) = context.fallback(&font, fallback, output)?;
                Self::from_face_glyphs(font, fallback, text, options, &output)?
            }
            _ => Self::from_glyphs(font, text, options, &output)?,
        };
        #[cfg(feature = "optical-kerning")]
        run.optical_spacing(configuration)?;
        if let Some(spacing) = configuration.letter_spacing {
            run = run.with_letter_spacing(spacing, before.is_empty(), after.is_empty())?;
        }
        run.shaping = Some(configuration.clone());
        if configuration.raster.hint_metrics {
            run.round_glyph_metrics()?;
        }
        Ok(run)
    }

    /// The font drawing one glyph: the primary font, or the fallback font covering its cluster.
    pub fn glyph_font(&self, index: usize) -> &Arc<Font> {
        match self.glyph_faces.get(index).copied().unwrap_or(0) {
            0 => &self.font,
            face => &self.fallback_fonts[usize::from(face) - 1],
        }
    }

    /// The fallback fonts some glyphs use, in first-use order; empty when the primary drew all.
    pub fn fallback_fonts(&self) -> &[Arc<Font>] {
        &self.fallback_fonts
    }

    // A glyph's font and its design-unit to logical scale; placements are in primary units.
    fn glyph_scale(&self, index: usize) -> (&Font, f64) {
        let font = self.glyph_font(index);
        if Arc::ptr_eq(font, &self.font) {
            (font, self.font_to_logical)
        } else {
            (
                font,
                self.options.font_size / f64::from(font.units_per_em()),
            )
        }
    }

    fn raster(&self) -> GlyphRasterOptions {
        self.shaping
            .as_ref()
            .map_or_else(GlyphRasterOptions::default, |shaping| shaping.raster)
    }

    // Only adjust plain proportional Latin pairs left unpositioned by the shaper.
    // Keep original font units intact. Replaying spacing updates measurement, caret
    // positions and paint together, including when a wrapped line is reshaped.
    #[cfg(feature = "optical-kerning")]
    fn optical_spacing(&mut self, config: &TextShapingConfig) -> Result<(), TextRunError> {
        if self.options.direction != TextShapeDirection::LeftToRight
            || self.glyphs.len() < 2
            || !self.glyph_faces.is_empty()
            || config.letter_spacing.is_some()
            || config.raster.hint_metrics
            || config.features.iter().any(|f| f.tag == *b"kern")
            || !self.text.bytes().any(|c| c.is_ascii_uppercase())
        {
            return Ok(());
        }
        let width = |c| {
            self.font
                .glyph_for_char(c)
                .ok()
                .flatten()
                .and_then(|id| self.font.glyph_metrics(id).ok())
                .map(|m| m.advance_width)
        };
        if width('i') == width('W') {
            return Ok(());
        }
        let simple = |g: &ShapedTextGlyph| {
            let s = g.source;
            let bytes = &self.text.as_bytes()[s.byte_cluster..g.byte_end];
            bytes.len() == 1
                && bytes[0].is_ascii_alphabetic()
                && s.x_offset == 0
                && s.y_offset == 0
                && s.y_advance == 0
                && !s.unsafe_to_break
                && self
                    .font
                    .glyph_metrics(s.glyph)
                    .is_ok_and(|m| i32::from(m.advance_width) == s.x_advance)
        };
        let em = f64::from(self.font.units_per_em());
        let mut adjustments = std::collections::HashMap::new();
        for (i, pair) in self.glyphs.windows(2).enumerate() {
            let left = pair[0].source;
            let right = pair[1].source;
            if !self.text.as_bytes()[left.byte_cluster].is_ascii_uppercase()
                || !simple(&pair[0])
                || !simple(&pair[1])
                || pair[0].byte_end != right.byte_cluster
                || (i > 0 && self.glyphs[i - 1].source.byte_cluster == left.byte_cluster)
                || self
                    .glyphs
                    .get(i + 2)
                    .is_some_and(|g| g.source.byte_cluster == right.byte_cluster)
            {
                continue;
            }
            let shift = *adjustments
                .entry((left.glyph.value(), right.glyph.value()))
                .or_insert_with(|| optical_tuck(&self.font, left, right, em).unwrap_or_default());
            if shift > 0.0 {
                self.spacing
                    .resize(self.glyphs.len(), GlyphSpacing::default());
                self.spacing[i].advance -= shift * self.font_to_logical;
            }
        }
        if !self.spacing.is_empty() {
            self.replay_positions(self.options.baseline)?;
        }
        Ok(())
    }

    // Hinted metrics: each glyph's advance and horizontal offset become whole logical pixels
    // through the additive spacing record, as a hinted font reports integer advances.
    fn round_glyph_metrics(&mut self) -> Result<(), TextRunError> {
        self.spacing
            .resize(self.glyphs.len(), GlyphSpacing::default());
        for (glyph, spacing) in self.glyphs.iter().zip(self.spacing.iter_mut()) {
            let advance = f64::from(glyph.source.x_advance) * self.font_to_logical;
            let offset = f64::from(glyph.source.x_offset) * self.font_to_logical;
            spacing.advance += advance.round() - advance;
            spacing.offset += offset.round() - offset;
        }
        let baseline = self.options.baseline;
        self.replay_positions(baseline)
    }

    /// Scaled hhea line metrics, hinted when the retained raster options hint metrics. Fallback
    /// fonts widen them as a Pango line box unites the logical extents of its runs' fonts.
    pub fn line_metrics(&self) -> TextLineMetrics {
        let metrics = self.font.metrics();
        let scale = |value: i16| f64::from(value) * self.font_to_logical;
        let (mut ascent, mut descent, mut line_gap) = (
            scale(metrics.ascent),
            scale(metrics.descent),
            scale(metrics.line_gap),
        );
        for font in &self.fallback_fonts {
            let metrics = font.metrics();
            let scale = |value: i16| {
                f64::from(value) * self.options.font_size / f64::from(font.units_per_em())
            };
            ascent = ascent.max(scale(metrics.ascent));
            descent = descent.min(scale(metrics.descent));
            line_gap = line_gap.max(scale(metrics.line_gap));
        }
        TextLineMetrics {
            ascent,
            descent,
            line_gap,
            baseline_stride: ascent - descent + line_gap,
        }
        .hinted(self.raster())
    }

    pub fn font(&self) -> &Arc<Font> {
        &self.font
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub const fn options(&self) -> ShapedTextRunOptions {
        self.options
    }

    /// Retained explicit engine request; None identifies caller-supplied glyphs.
    /// This is provenance of the request, not ancillary-table validity or parity.
    pub fn shaping_configuration(&self) -> Option<&TextShapingConfig> {
        self.shaping.as_ref()
    }

    pub fn collapsed_space_glyph(&self) -> Option<usize> {
        self.empty_glyph
    }

    pub(crate) fn collapse_final_space_for_layout(mut self) -> Result<Self, TextRunError> {
        self.collapse_final_space_in_place()?;
        Ok(self)
    }

    pub(crate) fn collapse_final_space_in_place(&mut self) -> Result<(), TextRunError> {
        let Some(index) = self.final_space_glyph()? else {
            return Ok(());
        };
        let glyph = &self.glyphs[index];
        if self.spacing.len() < self.glyphs.len() {
            self.spacing
                .resize(self.glyphs.len(), GlyphSpacing::default());
        }
        self.spacing[index].advance = -f64::from(glyph.source.x_advance) * self.font_to_logical;
        if let Some(spacing) = self.letter_adjustments.get_mut(index) {
            spacing.advance = 0.0;
        }
        self.empty_glyph = Some(index);
        let baseline = self.options.baseline;
        self.replay_positions(baseline)
    }

    // Measurement and committed soft-line collapse must select the same actual
    // independent final-space glyph, including RTL order and signed advances.
    pub(crate) fn final_space_advance(&self) -> Result<f64, TextRunError> {
        Ok(self
            .final_space_glyph()?
            .and_then(|index| self.glyph_advance(index))
            .map_or(0.0, |advance| advance[0]))
    }

    fn final_space_glyph(&self) -> Result<Option<usize>, TextRunError> {
        let Some((last_byte, scalar)) = self.text.char_indices().next_back() else {
            return Ok(None);
        };
        let boxed = matches!(self.inert, Some(InertRun::HexBoxes(_)));
        if !scalar.is_whitespace() || self.glyphs.is_empty() || boxed {
            return Ok(None);
        }
        let index = if self.options.direction == TextShapeDirection::RightToLeft {
            0
        } else {
            self.glyphs.len() - 1
        };
        let glyph = &self.glyphs[index];
        let adjacent = if index == 0 {
            self.glyphs.get(1)
        } else {
            self.glyphs.get(index - 1)
        };
        if glyph.source.byte_cluster != last_byte
            || glyph.byte_end != self.text.len()
            || adjacent.is_some_and(|other| other.source.byte_cluster == glyph.source.byte_cluster)
        {
            return Ok(None);
        }
        if glyph.source.y_advance != 0 {
            return Err(TextRunError::InvalidShapedOutput);
        }
        Ok(Some(index))
    }

    pub fn glyphs(&self) -> &[ShapedTextGlyph] {
        &self.glyphs
    }

    pub fn ink_bounds(&self) -> Result<Option<PathBounds>, TextRunError> {
        self.glyph_range_ink_bounds(0..self.glyphs.len())
    }

    pub(crate) fn glyph_range_ink_bounds(
        &self,
        range: Range<usize>,
    ) -> Result<Option<PathBounds>, TextRunError> {
        let glyphs = self
            .glyphs
            .get(range.clone())
            .ok_or(TextRunError::InvalidShapedOutput)?;
        let mut bounds = glyph_ink_bounds(
            glyphs
                .iter()
                .enumerate()
                .filter(|(index, _)| !self.glyph_is_inert(range.start + *index))
                .map(|(index, glyph)| {
                    let (font, scale) = self.glyph_scale(range.start + index);
                    (font, scale, glyph.source.glyph, glyph.baseline)
                }),
        )?;
        if let Some(InertRun::HexBoxes(boxes)) = &self.inert {
            for (offset, glyph) in glyphs.iter().enumerate() {
                let width = self
                    .glyph_advance(range.start + offset)
                    .map_or(0.0, |advance| advance[0]);
                let [x, y, frame_width, frame_height] = boxes.frame(glyph.baseline, width);
                let half = boxes.pad / 2.0;
                let frame = PathBounds::from_corners(
                    PathPoint::new(x - half, y - half)?,
                    PathPoint::new(x + frame_width + half, y + frame_height + half)?,
                );
                if let Some(frame) = frame {
                    bounds = Some(bounds.map_or(frame, |current| current.union(frame)));
                }
            }
        }
        Ok(bounds)
    }

    /// Signed total pen motion in original upward font design units.
    pub const fn advance_units(&self) -> [i64; 2] {
        self.advance_units
    }

    /// Signed total motion in screen-down logical coordinates, without ink bounds.
    pub fn advance(&self) -> [f64; 2] {
        [
            self.advance_units[0] as f64 * self.font_to_logical
                + self.spacing.iter().map(|value| value.advance).sum::<f64>(),
            -(self.advance_units[1] as f64) * self.font_to_logical,
        ]
    }

    /// Consume and replay raw signed positions at another logical origin, without reshaping.
    /// Failure consumes the run and publishes no partially repositioned value.
    pub fn reposition(mut self, baseline: PathPoint) -> Result<Self, TextRunError> {
        self.replay_positions(baseline)?;
        Ok(self)
    }

    fn replay_positions(&mut self, baseline: PathPoint) -> Result<(), TextRunError> {
        let mut pen = [0i64; 2];
        let mut spacing_pen = 0.0;
        for (index, glyph) in self.glyphs.iter_mut().enumerate() {
            let original = shaped_baseline(baseline, pen, glyph.source, self.font_to_logical)?;
            let spacing = self.spacing.get(index).copied().unwrap_or_default();
            glyph.baseline =
                PathPoint::new(original.x() + spacing_pen + spacing.offset, original.y())?;
            spacing_pen += spacing.advance;
            if !spacing_pen.is_finite() {
                return Err(TextRunError::ArithmeticOverflow);
            }
            advance_shaped_pen(&mut pen, glyph.source)?;
            validate_shaped_pen(baseline, pen, self.font_to_logical)?;
            PathPoint::new(
                baseline.x() + pen[0] as f64 * self.font_to_logical + spacing_pen,
                baseline.y() - pen[1] as f64 * self.font_to_logical,
            )?;
        }
        self.options.baseline = baseline;
        Ok(())
    }

    pub fn glyph_advance(&self, index: usize) -> Option<[f64; 2]> {
        let glyph = self.glyphs.get(index)?;
        let spacing = self.spacing.get(index).copied().unwrap_or_default();
        Some([
            f64::from(glyph.source.x_advance) * self.font_to_logical + spacing.advance,
            -f64::from(glyph.source.y_advance) * self.font_to_logical,
        ])
    }

    // Pango divides a cluster's signed layout-unit advance among its scalars, residue to the first.
    // Decimal tabs stop at half the decimal scalar's logical width, independent of glyph order.
    pub(crate) fn decimal_prefix(&self, decimal: char) -> Result<TextDecimalPrefix, TextRunError> {
        let bytes = scalar_bytes(&self.text);
        let mut widths = vec![0i64; bytes.len() - 1];
        let mut first = 0;
        while first < self.glyphs.len() {
            let byte = self.glyphs[first].source.byte_cluster;
            let mut end = first + 1;
            while end < self.glyphs.len() && self.glyphs[end].source.byte_cluster == byte {
                end += 1;
            }
            let start_scalar = bytes
                .binary_search(&byte)
                .map_err(|_| TextRunError::InvalidShapedOutput)?;
            let end_scalar = bytes
                .binary_search(&self.glyphs[first].byte_end)
                .map_err(|_| TextRunError::InvalidShapedOutput)?;
            let scalar_count = end_scalar
                .checked_sub(start_scalar)
                .filter(|count| *count != 0)
                .ok_or(TextRunError::InvalidShapedOutput)? as i64;
            let mut width = 0i64;
            for index in first..end {
                let value = self
                    .glyph_advance(index)
                    .ok_or(TextRunError::InvalidShapedOutput)?[0];
                width = width
                    .checked_add(text_layout_units(value)?)
                    .ok_or(TextRunError::ArithmeticOverflow)?;
            }
            let each = width / scalar_count;
            widths[start_scalar..end_scalar].fill(each);
            widths[start_scalar] += width - each * scalar_count;
            first = end;
        }
        let mut advance = 0i64;
        for (scalar, width) in self.text.chars().zip(widths) {
            advance = advance
                .checked_add(if scalar == decimal { width / 2 } else { width })
                .ok_or(TextRunError::ArithmeticOverflow)?;
            if scalar == decimal {
                return Ok(TextDecimalPrefix {
                    advance: advance as f64 / f64::from(TEXT_LAYOUT_UNITS),
                    found: true,
                });
            }
        }
        Ok(TextDecimalPrefix {
            advance: advance as f64 / f64::from(TEXT_LAYOUT_UNITS),
            found: false,
        })
    }

    // Pango cluster-edge halves apply in logical layout units, keeping font-unit output intact.
    // Zero-width non-cursor glyphs get offset repair only.
    fn with_letter_spacing(
        mut self,
        spacing: i32,
        beginning: bool,
        ending: bool,
    ) -> Result<Self, TextRunError> {
        let cursor = cursor_map(&self.text)?;
        let bytes = scalar_bytes(&self.text);
        self.apply_line_letter_spacing(&cursor, &bytes, 0, spacing)?;
        let [left, right] = letter_spacing_halves(spacing);
        let rtl = self.options.direction == TextShapeDirection::RightToLeft;
        if if rtl { ending } else { beginning } {
            self.pad_letter_side(true, -left);
        }
        if if rtl { beginning } else { ending } {
            self.pad_letter_side(false, -right);
        }
        let baseline = self.options.baseline;
        self.reposition(baseline)
    }

    fn apply_line_letter_spacing(
        &mut self,
        cursor: &crate::text_boundaries::TextCursorMap,
        bytes: &[usize],
        source_byte: usize,
        spacing: i32,
    ) -> Result<(), TextRunError> {
        for (index, previous) in self.letter_adjustments.iter().enumerate() {
            self.spacing[index].advance -= previous.advance;
            self.spacing[index].offset -= previous.offset;
        }
        self.spacing
            .resize(self.glyphs.len(), GlyphSpacing::default());
        self.letter_adjustments.clear();
        self.letter_adjustments
            .resize(self.glyphs.len(), GlyphSpacing::default());
        let [left, right] = letter_spacing_halves(spacing);
        let rtl = self.options.direction == TextShapeDirection::RightToLeft;
        let tabs: Vec<usize> = self
            .text
            .match_indices('\t')
            .map(|(byte, _)| byte)
            .collect();
        let mut first = 0;
        while first < self.glyphs.len() {
            if self.glyph_is_tab(first) {
                first += 1;
                continue;
            }
            let start = self.glyphs[first].source.byte_cluster;
            let end_byte = self.glyphs[first].byte_end;
            let fragment = tabs.partition_point(|byte| *byte < start);
            let fragment_start = fragment.checked_sub(1).map_or(0, |index| tabs[index] + 1);
            let fragment_end = tabs.get(fragment).copied().unwrap_or(self.text.len());
            let mut end = first + 1;
            while end < self.glyphs.len() && self.glyphs[end].source.byte_cluster == start {
                end += 1;
            }
            let logical_first = if rtl { end - 1 } else { first };
            let scalar = bytes
                .binary_search(&(source_byte + start))
                .map_err(|_| TextRunError::InvalidShapedOutput)?;
            if !cursor
                .is_cursor_position(scalar)
                .map_err(|_| TextRunError::InvalidShapedOutput)?
            {
                if self.glyphs[logical_first].source.x_advance == 0 {
                    self.letter_adjustments[logical_first].offset +=
                        if rtl { left } else { -right };
                }
            } else if rtl {
                if start > fragment_start {
                    self.letter_adjustments[end - 1].advance += right;
                }
                if end_byte < fragment_end {
                    self.letter_adjustments[first].advance += left;
                    self.letter_adjustments[first].offset += left;
                }
            } else {
                if start > fragment_start {
                    self.letter_adjustments[first].advance += left;
                    self.letter_adjustments[first].offset += left;
                }
                if end_byte < fragment_end {
                    self.letter_adjustments[end - 1].advance += right;
                }
            }
            first = end;
        }
        let mut first = 0;
        while first < self.glyphs.len() {
            if self.glyph_is_tab(first) {
                first += 1;
                continue;
            }
            let mut end = first + 1;
            while end < self.glyphs.len() && !self.glyph_is_tab(end) {
                end += 1;
            }
            self.letter_adjustments[first].advance += left;
            self.letter_adjustments[first].offset += left;
            let last = end - 1;
            self.letter_adjustments[last].advance += right;
            first = end;
        }
        for (index, spacing) in self.letter_adjustments.iter_mut().enumerate() {
            if self.empty_glyph == Some(index) {
                spacing.advance = 0.0;
            }
            self.spacing[index].advance += spacing.advance;
            self.spacing[index].offset += spacing.offset;
        }
        Ok(())
    }

    pub(crate) fn retain_item_letter_spacing(
        &mut self,
        text: &str,
        source_byte: usize,
    ) -> Result<(), TextRunError> {
        let Some(spacing) = self.shaping.as_ref().and_then(|shape| shape.letter_spacing) else {
            return Ok(());
        };
        let end = source_byte
            .checked_add(self.text.len())
            .ok_or(TextRunError::InvalidShapedOutput)?;
        if text.get(source_byte..end) != Some(self.text.as_str()) || !self.tab_glyphs.is_empty() {
            return Err(TextRunError::InvalidShapedOutput);
        }
        let cursor = cursor_map(text)?;
        self.apply_line_letter_spacing(&cursor, &scalar_bytes(text), source_byte, spacing)?;
        self.replay_positions(self.options.baseline)
    }

    fn pad_letter_side(&mut self, left: bool, adjustment: f64) {
        self.pad_letter_range(0..self.glyphs.len(), left, adjustment);
    }

    fn pad_letter_range(&mut self, range: Range<usize>, left: bool, adjustment: f64) {
        let nonzero = |index| {
            self.glyph_advance(index)
                .is_some_and(|advance| advance[0] != 0.0)
        };
        let index = if left {
            range.clone().find(|&index| nonzero(index))
        } else {
            range.rev().find(|&index| nonzero(index))
        };
        let Some(index) = index else { return };
        let adjustment = if left {
            adjustment
        } else {
            adjustment.max(-self.glyph_advance(index).expect("selected glyph")[0])
        };
        self.spacing[index].advance += adjustment;
        self.letter_adjustments[index].advance += adjustment;
        if left {
            self.spacing[index].offset += adjustment;
            self.letter_adjustments[index].offset += adjustment;
        }
    }

    fn normalize_tabbed_letter_spacing(
        &mut self,
        cursor: &crate::text_boundaries::TextCursorMap,
        bytes: &[usize],
        source_byte: usize,
    ) -> Result<(), TextRunError> {
        let Some(spacing) = self.shaping.as_ref().and_then(|shape| shape.letter_spacing) else {
            return Ok(());
        };
        self.apply_line_letter_spacing(cursor, bytes, source_byte, spacing)?;
        let mut parts = Vec::new();
        let mut first = 0;
        while first < self.glyphs.len() {
            let mut end = first + 1;
            if !self.glyph_is_tab(first) {
                while end < self.glyphs.len() && !self.glyph_is_tab(end) {
                    end += 1;
                }
            }
            parts.push(first..end);
            first = end;
        }
        let [left, right] = letter_spacing_halves(spacing);
        let mut correction = 0.0;
        for step in 0..parts.len() {
            let index = if self.options.direction == TextShapeDirection::RightToLeft {
                parts.len() - 1 - step
            } else {
                step
            };
            let range = parts[index].clone();
            if self.glyph_is_tab(range.start) {
                self.pad_letter_range(range, false, correction);
                correction = 0.0;
            } else {
                let left_zero = self
                    .glyph_advance(range.start)
                    .is_some_and(|advance| advance[0] == 0.0);
                self.pad_letter_range(range.clone(), true, -left);
                if !left_zero {
                    correction += left;
                }
                let right_zero = self
                    .glyph_advance(range.end - 1)
                    .is_some_and(|advance| advance[0] == 0.0);
                self.pad_letter_range(range, false, -right);
                if !right_zero {
                    correction += right;
                }
            }
        }
        Ok(())
    }

    /// Prepare ordered logical-unit NonZero fills through the same checked path
    /// as scalar text. Glyph overlap and caller profile identity stay intact.
    pub fn vector_fills(
        &self,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        self.fills_at_scale(1.0, options, color)
    }

    pub(crate) fn vector_fills_with_colors(
        &self,
        options: FlattenOptions,
        colors: &[ProfiledColor],
    ) -> Result<Vec<VectorFill>, TextRunError> {
        if colors.len() != self.glyphs.len() {
            return Err(TextRunError::InvalidShapedOutput);
        }
        let mut fills = prepare_glyph_fills(
            self.glyphs
                .iter()
                .zip(colors)
                .enumerate()
                .filter(|(index, _)| !self.glyph_is_inert(*index))
                .map(|(index, (glyph, color))| {
                    let (font, scale) = self.glyph_scale(index);
                    (font, scale, glyph.source.glyph, glyph.baseline, *color)
                }),
            1.0,
            options,
            self.raster(),
        )?;
        fills.extend(self.hex_box_fills(1.0, options, &mut colors.iter().copied())?);
        Ok(fills)
    }

    /// Apply fractional output scale to glyph curves and baselines before physical
    /// flattening. Destination scene packing and capacity checks still apply.
    pub fn physical_vector_fills(
        &self,
        scale: ScaleFactor,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        let ratio = f64::from(scale.numerator()) / f64::from(scale.denominator());
        self.fills_at_scale(ratio, options, color)
    }

    fn fills_at_scale(
        &self,
        output_scale: f64,
        options: FlattenOptions,
        color: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextRunError> {
        let mut fills = prepare_glyph_fills(
            self.glyphs
                .iter()
                .enumerate()
                .filter(|(index, _)| !self.glyph_is_inert(*index))
                .map(|(index, glyph)| {
                    let (font, scale) = self.glyph_scale(index);
                    (font, scale, glyph.source.glyph, glyph.baseline, color)
                }),
            output_scale,
            options,
            self.raster(),
        )?;
        fills.extend(self.hex_box_fills(output_scale, options, &mut std::iter::repeat(color))?);
        Ok(fills)
    }
}

/// Control scalars Pango draws as hex boxes: every Cc scalar except tab, LF and CR, which lay out
/// as tab stops and paragraph separators.
pub fn is_boxed_control(character: char) -> bool {
    character.is_control() && !matches!(character, '\t' | '\n' | '\r')
}

fn reject_controls(text: &str) -> Result<(), TextRunError> {
    match text
        .char_indices()
        .find(|(_, character)| character.is_control())
    {
        Some((byte_offset, character)) => Err(TextRunError::ControlCharacter {
            byte_offset,
            character,
        }),
        None => Ok(()),
    }
}

// Scalar start offsets plus the terminal text length, for binary searches by byte.
fn scalar_bytes(text: &str) -> Vec<usize> {
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(text.len()))
        .collect()
}

fn cursor_map(text: &str) -> Result<crate::text_boundaries::TextCursorMap, TextRunError> {
    crate::text_boundaries::TextCursorMap::for_gtk_paragraph(text, usize::MAX)
        .map_err(|_| TextRunError::ShapingConfiguration("cursor profile rejected"))
}

// Only unpublished line workspaces call this mutating helper. Source offsets
// refer to one paragraph, so a run boundary cannot invent a grapheme boundary.
pub(crate) struct TextDecimalPrefix {
    pub advance: f64,
    pub found: bool,
}

pub(crate) fn text_layout_units(value: f64) -> Result<i64, TextRunError> {
    let units = (value * f64::from(TEXT_LAYOUT_UNITS)).round();
    if !units.is_finite() || units <= i64::MIN as f64 || units >= i64::MAX as f64 {
        Err(TextRunError::ArithmeticOverflow)
    } else {
        Ok(units as i64)
    }
}

fn letter_spacing_halves(spacing: i32) -> [f64; 2] {
    let units = i64::from(TEXT_LAYOUT_UNITS);
    let mut left = i64::from(spacing / 2);
    if i64::from(spacing) & (units - 1) == 0 {
        left = (left + units / 2) & !(units - 1);
    }
    [
        left as f64 / units as f64,
        (i64::from(spacing) - left) as f64 / units as f64,
    ]
}

pub(crate) enum TextLineItem<'a> {
    Glyphs {
        run: &'a mut ShapedTextRun,
        source_byte: usize,
    },
    Object {
        width: &'a mut f64,
        offset: &'a mut f64,
        source_byte: usize,
        letter_spacing: Option<i32>,
    },
}

impl TextLineItem<'_> {
    fn source_byte(&self) -> usize {
        match self {
            Self::Glyphs { source_byte, .. } | Self::Object { source_byte, .. } => *source_byte,
        }
    }

    fn glyph_count(&self) -> usize {
        match self {
            Self::Glyphs { run, .. } => run.glyphs.len(),
            Self::Object { .. } => 1,
        }
    }

    fn glyph_run(&self) -> Option<&ShapedTextRun> {
        match self {
            Self::Glyphs { run, .. } => Some(run),
            Self::Object { .. } => None,
        }
    }

    fn letter_spacing(&self) -> Option<i32> {
        match self {
            Self::Glyphs { run, .. } => run.shaping.as_ref().and_then(|shape| shape.letter_spacing),
            Self::Object { letter_spacing, .. } => *letter_spacing,
        }
    }

    fn edge_width(&self, left: bool) -> Option<f64> {
        match self {
            Self::Glyphs { run, .. } => {
                let index = if left {
                    0
                } else {
                    run.glyphs.len().checked_sub(1)?
                };
                Some(run.glyph_advance(index)?[0])
            }
            Self::Object { width, .. } => Some(**width),
        }
    }

    fn pad_letter_side(&mut self, left: bool, adjustment: f64) {
        match self {
            Self::Glyphs { run, .. } => run.pad_letter_side(left, adjustment),
            Self::Object { width, offset, .. } if **width != 0.0 => {
                let adjustment = if left {
                    adjustment
                } else {
                    adjustment.max(-**width)
                };
                **width += adjustment;
                if left {
                    **offset += adjustment;
                }
            }
            Self::Object { .. } => (),
        }
    }

    fn replay(&mut self) -> Result<(), TextRunError> {
        match self {
            Self::Glyphs { run, .. } => run.replay_positions(run.options.baseline),
            Self::Object { width, offset, .. } => {
                if width.is_finite() && offset.is_finite() {
                    Ok(())
                } else {
                    Err(TextRunError::ArithmeticOverflow)
                }
            }
        }
    }
}

// Pinned Pango item spacing adds grapheme halves and an outer item pair, then trims line/tab edges.
// Recorded components let this pass replace earlier spacing, keeping tab and justification data.
pub(crate) fn space_shaped_line(
    text: &str,
    items: &mut [TextLineItem<'_>],
    direction: TextShapeDirection,
) -> Result<(), TextRunError> {
    if items.iter().all(|item| item.glyph_count() == 0) {
        return Ok(());
    }
    let cursor = cursor_map(text)?;
    let bytes = scalar_bytes(text);
    let mut tabs = Vec::with_capacity(items.len());
    let mut active = Vec::with_capacity(items.len());
    for (index, item) in items.iter_mut().enumerate() {
        if item.glyph_count() != 0 {
            active.push(index);
        }
        let source = item.source_byte();
        let tail = text
            .get(source..)
            .ok_or(TextRunError::InvalidShapedOutput)?;
        let tab = tail.starts_with('\t');
        tabs.push(tab);
        let spacing = item.letter_spacing();
        match item {
            TextLineItem::Glyphs { run, .. } => {
                let end = source
                    .checked_add(run.text.len())
                    .ok_or(TextRunError::InvalidShapedOutput)?;
                if text.get(source..end) != Some(run.text.as_str()) {
                    return Err(TextRunError::InvalidShapedOutput);
                }
                if !run.tab_glyphs.is_empty() {
                    run.normalize_tabbed_letter_spacing(&cursor, &bytes, source)?;
                } else if let Some(spacing) = spacing {
                    run.apply_line_letter_spacing(&cursor, &bytes, source, spacing)?;
                }
            }
            TextLineItem::Object { width, offset, .. } if !tab => {
                if !width.is_finite() || !offset.is_finite() || tail.is_empty() {
                    return Err(TextRunError::InvalidShapedOutput);
                }
                if let Some(spacing) = spacing {
                    let [left, right] = letter_spacing_halves(spacing);
                    **width += left + right;
                    **offset += left;
                }
            }
            _ => (),
        }
    }
    let reversed =
        direction == TextShapeDirection::RightToLeft && active.iter().any(|&index| tabs[index]);
    let mut tab_adjustment = 0.0;
    for step in 0..active.len() {
        let position = if reversed {
            active.len() - 1 - step
        } else {
            step
        };
        let index = active[position];
        let item = &mut items[index];
        // Combined tab runs own their fragment-boundary correction above.
        if item
            .glyph_run()
            .is_some_and(|run| !run.tab_glyphs.is_empty())
        {
            continue;
        }
        if tabs[index] {
            item.pad_letter_side(false, tab_adjustment);
            tab_adjustment = 0.0;
            continue;
        }
        let Some(spacing) = item.letter_spacing() else {
            continue;
        };
        let [left, right] = letter_spacing_halves(spacing);
        if item.edge_width(true) == Some(0.0) {
            item.pad_letter_side(true, -left);
        } else if position == 0 || tabs[active[position - 1]] {
            item.pad_letter_side(true, -left);
            tab_adjustment += left;
        }
        if item.edge_width(false) == Some(0.0) {
            item.pad_letter_side(false, -right);
        } else if position + 1 == active.len() || tabs[active[position + 1]] {
            item.pad_letter_side(false, -right);
            tab_adjustment += right;
        }
    }
    for item in items {
        item.replay()?;
    }
    Ok(())
}

fn pad_justification_item(item: &mut TextLineItem<'_>, glyph: usize, advance: i64, offset: i64) {
    let units = f64::from(TEXT_LAYOUT_UNITS);
    match item {
        TextLineItem::Object {
            width,
            offset: leading,
            ..
        } => {
            **width += advance as f64 / units;
            **leading += offset as f64 / units;
        }
        TextLineItem::Glyphs { run, .. } => {
            run.spacing[glyph].advance += advance as f64 / units;
            run.spacing[glyph].offset += offset as f64 / units;
        }
    }
}

struct JustificationCluster {
    run: usize,
    glyphs: Range<usize>,
    cursor: bool,
}

struct JustificationSpace {
    run: usize,
    glyph: usize,
    width: i64,
}

// Pinned Pango 1.56.3 justification expands SPACE/NBSP by cumulative width, else cursor clusters.
// Original font-unit data is intact.
pub(crate) fn justify_shaped_line(
    text: &str,
    runs: &mut [TextLineItem<'_>],
    remaining: f64,
) -> Result<(), TextRunError> {
    if !remaining.is_finite() {
        return Err(TextRunError::ArithmeticOverflow);
    }
    if remaining <= 0.0 {
        return Ok(());
    }
    let units = i64::from(TEXT_LAYOUT_UNITS);
    // Fractional caller boxes need not land on Pango's layout-unit grid. Keep
    // their sub-unit remainder outside the expansion so strict fit stays valid.
    let remaining_units = (remaining * units as f64).floor();
    if remaining_units > i64::MAX as f64 || remaining_units < 0.0 {
        return Err(TextRunError::ArithmeticOverflow);
    }
    let remaining = remaining_units as i64;
    if remaining == 0 {
        return Ok(());
    }
    let hinted = remaining % units == 0;
    let round = |value: i64| -> Result<i64, TextRunError> {
        if hinted {
            value
                .checked_add(units / 2)
                .map(|value| value & !(units - 1))
                .ok_or(TextRunError::ArithmeticOverflow)
        } else {
            Ok(value)
        }
    };
    let cursor = cursor_map(text)?;
    let bytes = scalar_bytes(text);
    let mut clusters = Vec::new();
    let mut spaces = Vec::new();
    let mut total_space = 0i64;
    for (run_index, item) in runs.iter_mut().enumerate() {
        let source_byte = item.source_byte();
        if let TextLineItem::Object { width, offset, .. } = item {
            if !width.is_finite() || !offset.is_finite() {
                return Err(TextRunError::InvalidShapedOutput);
            }
            let scalar = bytes
                .binary_search(&source_byte)
                .map_err(|_| TextRunError::InvalidShapedOutput)?;
            if scalar == cursor.scalar_count() {
                return Err(TextRunError::InvalidShapedOutput);
            }
            if (**width * units as f64).round() != 0.0 {
                clusters.push(JustificationCluster {
                    run: run_index,
                    glyphs: 0..1,
                    cursor: cursor
                        .is_cursor_position(scalar)
                        .map_err(|_| TextRunError::InvalidShapedOutput)?,
                });
            }
            continue;
        }
        let TextLineItem::Glyphs { run, .. } = item else {
            unreachable!()
        };
        let source_end = source_byte
            .checked_add(run.text.len())
            .ok_or(TextRunError::InvalidShapedOutput)?;
        if text.get(source_byte..source_end) != Some(run.text.as_str()) {
            return Err(TextRunError::InvalidShapedOutput);
        }
        if run.spacing.len() < run.glyphs.len() {
            run.spacing
                .resize(run.glyphs.len(), GlyphSpacing::default());
        }
        let mut first = 0;
        while first < run.glyphs.len() {
            let byte = run.glyphs[first].source.byte_cluster;
            let mut end = first + 1;
            while end < run.glyphs.len() && run.glyphs[end].source.byte_cluster == byte {
                end += 1;
            }
            let source = source_byte + byte;
            let scalar = bytes
                .binary_search(&source)
                .map_err(|_| TextRunError::InvalidShapedOutput)?;
            let expandable = matches!(text[source..].chars().next(), Some(' ' | '\u{00a0}'));
            let mut cluster_width = 0i64;
            for glyph in first..end {
                if run.glyphs[glyph].source.y_advance != 0 {
                    return Err(TextRunError::InvalidShapedOutput);
                }
                let width = run
                    .glyph_advance(glyph)
                    .ok_or(TextRunError::InvalidShapedOutput)?[0];
                let width = (width * units as f64).round();
                if !width.is_finite() || width <= i64::MIN as f64 || width >= i64::MAX as f64 {
                    return Err(TextRunError::InvalidShapedOutput);
                }
                let width = width as i64;
                cluster_width = cluster_width
                    .checked_add(width)
                    .ok_or(TextRunError::ArithmeticOverflow)?;
                if expandable && width != 0 && !run.glyph_is_tab(glyph) {
                    total_space = total_space
                        .checked_add(width)
                        .ok_or(TextRunError::ArithmeticOverflow)?;
                    spaces.push(JustificationSpace {
                        run: run_index,
                        glyph,
                        width,
                    });
                }
            }
            if cluster_width != 0 {
                clusters.push(JustificationCluster {
                    run: run_index,
                    glyphs: first..end,
                    cursor: cursor
                        .is_cursor_position(scalar)
                        .map_err(|_| TextRunError::InvalidShapedOutput)?,
                });
            }
            first = end;
        }
    }
    if total_space != 0 {
        // Word expansion follows logical cluster order inside each visual run.
        // Cluster-gap fallback below instead follows physical left-to-right order.
        spaces.sort_unstable_by(|left, right| {
            left.run.cmp(&right.run).then_with(|| {
                let run = runs[left.run]
                    .glyph_run()
                    .expect("space source is a glyph run");
                run.glyphs[left.glyph]
                    .source
                    .byte_cluster
                    .cmp(&run.glyphs[right.glyph].source.byte_cluster)
                    .then_with(|| {
                        if run.options.direction == TextShapeDirection::RightToLeft {
                            right.glyph.cmp(&left.glyph)
                        } else {
                            left.glyph.cmp(&right.glyph)
                        }
                    })
            })
        });
        let mut widths = 0i64;
        let mut added = 0i64;
        for space in spaces {
            widths = widths
                .checked_add(space.width)
                .ok_or(TextRunError::ArithmeticOverflow)?;
            let adjustment = if widths < 0 || total_space < 0 {
                // Pango promotes a negative cumulative width to guint64 here,
                // then stores the low signed int bits of the quotient delta.
                let desired = (widths as u64).wrapping_mul(remaining as u64) / total_space as u64;
                i64::from(desired.wrapping_sub(added as u64) as i32)
            } else {
                i64::try_from(i128::from(widths) * i128::from(remaining) / i128::from(total_space))
                    .map_err(|_| TextRunError::ArithmeticOverflow)?
                    .checked_sub(added)
                    .ok_or(TextRunError::ArithmeticOverflow)?
            };
            let adjustment = round(adjustment)?;
            pad_justification_item(&mut runs[space.run], space.glyph, adjustment, 0);
            added = added
                .checked_add(adjustment)
                .ok_or(TextRunError::ArithmeticOverflow)?;
        }
    } else {
        let count = clusters.iter().filter(|cluster| cluster.cursor).count();
        if count < 2 {
            return Ok(());
        }
        let gaps = (count - 1) as i64;
        let mut residual = 0i64;
        let mut index = 0;
        for cluster in clusters.into_iter().filter(|cluster| cluster.cursor) {
            let raw = (remaining / gaps)
                .checked_add(residual)
                .ok_or(TextRunError::ArithmeticOverflow)?;
            let adjustment = round(raw)?;
            residual = raw - adjustment;
            let mut left = adjustment / 2;
            if adjustment & (units - 1) == 0 {
                left = left
                    .checked_add(units / 2)
                    .map(|value| value & !(units - 1))
                    .ok_or(TextRunError::ArithmeticOverflow)?;
            }
            let right = adjustment - left;
            if index != 0 {
                pad_justification_item(&mut runs[cluster.run], cluster.glyphs.start, left, left);
            }
            if index + 1 != count {
                pad_justification_item(&mut runs[cluster.run], cluster.glyphs.end - 1, right, 0);
            }
            index += 1;
        }
    }
    for item in runs {
        item.replay()?;
    }
    Ok(())
}

/// One feature override: None covers the whole run, Some a half-open range of UTF-8 byte
/// boundaries. Caller order is kept; overlapping values are not sorted or merged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextShapeFeature {
    /// Exact four printable ASCII OpenType tag bytes, including spaces.
    pub tag: [u8; 4],
    /// Engine feature value; zero disables the selected feature.
    pub value: u32,
    /// Original byte range or explicit whole-run selection.
    pub bytes: Option<Range<usize>>,
}

/// Standalone-run engine policy using the engine's default buffer budgets. Font functions are
/// private checked adapters; no application callbacks run during shaping.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextShapingConfig {
    /// Four ASCII letters naming an ISO15924 script; aliases/case use engine rules.
    pub script: [u8; 4],
    /// Optional ASCII language bytes; an empty tag has no language.
    pub language: Option<String>,
    /// Ordered byte-range feature overrides.
    pub features: Vec<TextShapeFeature>,
    /// Signed layout units; Some(0) still disables optional ligatures.
    pub letter_spacing: Option<i32>,
    /// Glyph rasterization from the context's font options; runs retain it for metrics and fills.
    pub raster: GlyphRasterOptions,
    /// Fonts for characters the primary font lacks; None keeps notdef or refuses them.
    pub fallback: Option<TextFontFallback>,
}

/// The font drawing a character a run's primary font shaped as notdef, as Pango takes the first
/// covering face of the sorted fontset; None when no font covers it. Sources cache decisions.
pub trait TextFallbackSource: Send + Sync {
    fn covering_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>>;

    /// The font for an emoji-presentation character (Pango's und-zsye language may sort a colour
    /// font first even where the primary covers it); None keeps the primary.
    fn emoji_font(&self, primary: &Arc<Font>, character: char) -> Option<Arc<Font>> {
        let _ = (primary, character);
        None
    }
}

/// A shared fallback source; two handles are equal when they name the same source.
#[derive(Clone)]
pub struct TextFontFallback(pub Arc<dyn TextFallbackSource>);

impl PartialEq for TextFontFallback {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(Arc::as_ptr(&self.0), Arc::as_ptr(&other.0))
    }
}

impl Eq for TextFontFallback {}

impl fmt::Debug for TextFontFallback {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("TextFontFallback")
    }
}

impl TextShapingConfig {
    pub fn new(script: [u8; 4]) -> Self {
        Self {
            script,
            language: None,
            features: Vec::new(),
            letter_spacing: None,
            raster: GlyphRasterOptions::default(),
            fallback: None,
        }
    }

    // A copy for a byte range of the run text: feature ranges clamp to it and rebase.
    fn for_range(&self, range: Range<usize>) -> Self {
        let mut local = self.clone();
        for feature in &mut local.features {
            if let Some(bytes) = &mut feature.bytes {
                let start = bytes.start.clamp(range.start, range.end) - range.start;
                let end = bytes.end.clamp(range.start, range.end) - range.start;
                *bytes = start..end;
            }
        }
        local
    }

    fn prepare(
        &self,
        text: &str,
    ) -> Result<
        (
            harfrust::Script,
            Option<harfrust::Language>,
            Vec<harfrust::Feature>,
        ),
        TextRunError,
    > {
        if !self.script.iter().all(u8::is_ascii_alphabetic) {
            return Err(TextRunError::ShapingConfiguration(
                "script must contain four ASCII letters",
            ));
        }
        let script = harfrust::Script::from_iso15924_tag(harfrust::Tag::new(&self.script))
            .ok_or(TextRunError::ShapingConfiguration("script tag rejected"))?;
        let language = if let Some(language) = &self.language {
            if !language
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            {
                return Err(TextRunError::ShapingConfiguration(
                    "invalid ASCII language bytes",
                ));
            }
            harfrust::Language::new(language.as_bytes())
        } else {
            None
        };
        let mut features = Vec::with_capacity(self.features.len());
        for feature in &self.features {
            if !feature
                .tag
                .iter()
                .all(|byte| byte.is_ascii_graphic() || *byte == b' ')
            {
                return Err(TextRunError::ShapingConfiguration(
                    "feature tag must be printable ASCII",
                ));
            }
            let (start, end) = if let Some(bytes) = &feature.bytes {
                if bytes.start > bytes.end
                    || bytes.end > text.len()
                    || !text.is_char_boundary(bytes.start)
                    || !text.is_char_boundary(bytes.end)
                {
                    return Err(TextRunError::ShapingConfiguration(
                        "feature range is not an original UTF8 byte range",
                    ));
                }
                (
                    u32::try_from(bytes.start).map_err(|_| TextRunError::ArithmeticOverflow)?,
                    u32::try_from(bytes.end).map_err(|_| TextRunError::ArithmeticOverflow)?,
                )
            } else {
                (0, u32::MAX)
            };
            features.push(harfrust::Feature {
                tag: harfrust::Tag::new(&feature.tag),
                value: feature.value,
                start,
                end,
            });
        }
        if self.letter_spacing.is_some() {
            for tag in LETTER_SPACING_LIGATURE_TAGS {
                features.push(harfrust::Feature {
                    tag: harfrust::Tag::new(&tag),
                    value: 0,
                    start: 0,
                    end: u32::MAX,
                });
            }
        }
        Ok((script, language, features))
    }
}

/// Glyph fonts of a run with fallback: fonts in first-use order and one face per glyph, zero for
/// the primary font and n for fonts[n - 1]; both empty when the primary drew every glyph.
#[derive(Default)]
struct FallbackGlyphs {
    fonts: Vec<Arc<Font>>,
    faces: Vec<u16>,
}

/// One run's shaping request: text, its surrounding context, direction and policy.
struct ShapingContext<'a> {
    text: &'a str,
    before: &'a str,
    after: &'a str,
    direction: TextShapeDirection,
    configuration: &'a TextShapingConfig,
}

impl ShapingContext<'_> {
    // Engine output for one byte range of the text in one font, in that font's design units with
    // run-relative clusters; the rest of the text and the run context stay shaping context.
    fn shape(
        &self,
        font: &Font,
        range: Range<usize>,
    ) -> Result<Vec<ShapedGlyphInput>, TextRunError> {
        let local;
        let configuration = if range == (0..self.text.len()) {
            self.configuration
        } else {
            local = self.configuration.for_range(range.clone());
            &local
        };
        let text = &self.text[range.clone()];
        let before = if range.start == 0 {
            self.before
        } else {
            &self.text[..range.start]
        };
        let after = if range.end == self.text.len() {
            self.after
        } else {
            &self.text[range.end..]
        };
        let (script, language, features) = configuration.prepare(text)?;
        let engine_font = font
            .shaping_face
            .get_or_init(|| {
                let bytes = Arc::new(ShapingBytes(font.source_bytes()));
                harfrust::Font::new(harfrust::font::Blob::Shared(bytes), 0)
            })
            .as_ref()
            .ok_or(TextRunError::ShapingConfiguration(
                "engine rejected static font bytes",
            ))?;
        if engine_font.num_glyphs() != u32::from(font.glyph_count())
            || engine_font.units_per_em() != font.units_per_em()
        {
            return Err(TextRunError::ShapingConfiguration(
                "engine font identity/metrics mismatch",
            ));
        }
        let callbacks = ShapingFont {
            font,
            failure: Cell::new(None),
            failed: Cell::new(false),
            extents: RefCell::new(Vec::new()),
        };
        let engine = harfrust::ShaperFont::new(engine_font).with_font_funcs(Some(&callbacks));
        let mut buffer = harfrust::Buffer::new();
        buffer.set_direction(match self.direction {
            TextShapeDirection::LeftToRight => harfrust::Direction::LeftToRight,
            TextShapeDirection::RightToLeft => harfrust::Direction::RightToLeft,
        });
        buffer.set_script(Some(script));
        buffer.set_language(language);
        buffer.set_cluster_level(harfrust::ClusterLevel::MonotoneGraphemes);
        let mut flags = harfrust::BufferFlags::empty();
        if before.is_empty() {
            flags |= harfrust::BufferFlags::BEGINNING_OF_TEXT;
        }
        if after.is_empty() {
            flags |= harfrust::BufferFlags::END_OF_TEXT;
        }
        buffer.set_flags(flags);
        buffer.set_pre_context(before);
        buffer.set_post_context(after);
        buffer.push_str(text);
        let shaped = harfrust::shape(
            &engine,
            &mut buffer,
            harfrust::ShapeOptions::new().features(&features),
        );
        if let Some(error) = callbacks.failure.take() {
            return Err(TextRunError::Font(error));
        }
        shaped.map_err(TextRunError::Shaping)?;
        if let Some(failure) = buffer.failure() {
            return Err(TextRunError::Shaping(harfrust::ShapeError::BufferFailure(
                failure,
            )));
        }
        if !buffer.allocation_successful()
            || buffer.content_type() != Some(harfrust::ContentType::Glyphs)
            || buffer.glyph_infos().len() != buffer.glyph_positions().len()
            || buffer.len() != buffer.glyph_infos().len()
        {
            return Err(TextRunError::InvalidShapedOutput);
        }
        let mut output = Vec::with_capacity(buffer.len());
        for (info, position) in buffer.glyph_infos().iter().zip(buffer.glyph_positions()) {
            let glyph =
                u16::try_from(info.glyph_id).map_err(|_| TextRunError::InvalidShapedOutput)?;
            let cluster =
                usize::try_from(info.cluster).map_err(|_| TextRunError::InvalidShapedOutput)?;
            output.push(ShapedGlyphInput {
                glyph: GlyphId::new(glyph),
                byte_cluster: cluster + range.start,
                x_advance: position.x_advance,
                y_advance: position.y_advance,
                x_offset: position.x_offset,
                y_offset: position.y_offset,
                unsafe_to_break: info.unsafe_to_break(),
            });
        }
        Ok(output)
    }

    // Pango itemizes by font: emoji clusters take the source's emoji font, notdef clusters the font
    // covering their first missing scalar; neighbours of one font reshape together, primary units.
    fn fallback(
        &self,
        font: &Arc<Font>,
        source: &TextFontFallback,
        output: Vec<ShapedGlyphInput>,
    ) -> Result<(Vec<ShapedGlyphInput>, FallbackGlyphs), TextRunError> {
        let mut starts: Vec<usize> = output.iter().map(|glyph| glyph.byte_cluster).collect();
        starts.sort_unstable();
        starts.dedup();
        let mut missing: Vec<usize> = output
            .iter()
            .filter(|glyph| glyph.glyph.value() == 0)
            .map(|glyph| glyph.byte_cluster)
            .collect();
        missing.sort_unstable();
        missing.dedup();
        let mut fallback = FallbackGlyphs::default();
        let mut groups: Vec<(Range<usize>, u16)> = Vec::new();
        for (position, &start) in starts.iter().enumerate() {
            let end = starts.get(position + 1).copied().unwrap_or(self.text.len());
            let cluster = &self.text[start..end];
            let emoji = crate::text_boundaries::emoji_presentation_cluster(cluster)
                .then(|| cluster.chars().next())
                .flatten()
                .and_then(|character| source.0.emoji_font(font, character));
            let lacking = || {
                missing
                    .binary_search(&start)
                    .ok()
                    .and_then(|_| {
                        cluster
                            .chars()
                            .find(|character| matches!(font.glyph_for_char(*character), Ok(None)))
                    })
                    .and_then(|character| source.0.covering_font(font, character))
            };
            let Some(covering) = emoji.or_else(lacking) else {
                continue;
            };
            if Arc::ptr_eq(&covering, font) {
                continue;
            }
            let face = match fallback
                .fonts
                .iter()
                .position(|known| Arc::ptr_eq(known, &covering))
            {
                Some(position) => position,
                None if fallback.fonts.len() < usize::from(u16::MAX) => {
                    fallback.fonts.push(covering);
                    fallback.fonts.len() - 1
                }
                None => continue,
            };
            let face = u16::try_from(face + 1).map_err(|_| TextRunError::ArithmeticOverflow)?;
            match groups.last_mut() {
                Some((range, previous)) if range.end == start && *previous == face => {
                    range.end = end;
                }
                _ => groups.push((start..end, face)),
            }
        }
        if groups.is_empty() {
            return Ok((output, FallbackGlyphs::default()));
        }
        let mut replacements = Vec::with_capacity(groups.len());
        for (range, face) in &groups {
            let covering = &fallback.fonts[usize::from(*face) - 1];
            let ratio = f64::from(font.units_per_em()) / f64::from(covering.units_per_em());
            let scale = |value: i32| {
                let scaled = (f64::from(value) * ratio).round();
                if scaled < f64::from(i32::MIN) || scaled > f64::from(i32::MAX) {
                    return Err(TextRunError::ArithmeticOverflow);
                }
                Ok(scaled as i32)
            };
            let mut glyphs = self.shape(covering, range.clone())?;
            for glyph in &mut glyphs {
                glyph.x_advance = scale(glyph.x_advance)?;
                glyph.y_advance = scale(glyph.y_advance)?;
                glyph.x_offset = scale(glyph.x_offset)?;
                glyph.y_offset = scale(glyph.y_offset)?;
            }
            replacements.push(Some(glyphs));
        }
        let mut spliced = Vec::with_capacity(output.len());
        for glyph in output {
            let group = groups
                .partition_point(|(range, _)| range.end <= glyph.byte_cluster)
                .min(groups.len() - 1);
            let (range, face) = &groups[group];
            if !range.contains(&glyph.byte_cluster) {
                spliced.push(glyph);
                fallback.faces.push(0);
            } else if let Some(glyphs) = replacements[group].take() {
                fallback
                    .faces
                    .extend(std::iter::repeat_n(*face, glyphs.len()));
                spliced.extend(glyphs);
            }
        }
        Ok((spliced, fallback))
    }
}

struct ShapingBytes(Arc<[u8]>);

impl AsRef<[u8]> for ShapingBytes {
    fn as_ref(&self) -> &[u8] {
        self.0.as_ref()
    }
}

struct ShapingFont<'a> {
    font: &'a Font,
    failure: Cell<Option<FontError>>,
    failed: Cell<bool>,
    extents: RefCell<Vec<(GlyphId, Option<[i32; 4]>)>>,
}

impl ShapingFont<'_> {
    fn record<T>(&self, value: Result<T, FontError>) -> Option<T> {
        match value {
            Ok(value) => Some(value),
            Err(error) => {
                self.failed.set(true);
                let previous = self.failure.take();
                self.failure.set(previous.or(Some(error)));
                None
            }
        }
    }

    fn glyph(&self, glyph: harfrust::GlyphId) -> Option<GlyphId> {
        self.record(
            u16::try_from(glyph.to_u32())
                .map(GlyphId::new)
                .map_err(|_| FontError::InvalidGlyph),
        )
    }
}

impl harfrust::FontFuncs for ShapingFont<'_> {
    fn nominal_glyph(
        &self,
        _engine: &harfrust::ShaperFont,
        codepoint: u32,
    ) -> Option<harfrust::GlyphId> {
        let character = char::from_u32(codepoint)?;
        self.record(self.font.glyph_for_char(character))?
            .map(|glyph| harfrust::GlyphId::new(u32::from(glyph.value())))
    }

    fn variation_glyph(
        &self,
        _engine: &harfrust::ShaperFont,
        codepoint: u32,
        selector: u32,
    ) -> Option<harfrust::GlyphId> {
        let character = char::from_u32(codepoint)?;
        let selector = char::from_u32(selector)?;
        self.record(self.font.glyph_for_variation(character, selector))?
            .map(|glyph| harfrust::GlyphId::new(u32::from(glyph.value())))
    }

    fn glyph_h_advance(&self, _engine: &harfrust::ShaperFont, glyph: harfrust::GlyphId) -> i32 {
        self.glyph(glyph)
            .and_then(|glyph| self.record(self.font.glyph_metrics(glyph)))
            .map_or(0, |metrics| i32::from(metrics.advance_width))
    }

    fn glyph_extents(
        &self,
        _engine: &harfrust::ShaperFont,
        glyph: harfrust::GlyphId,
    ) -> Option<harfrust::GlyphExtents> {
        if self.failed.get() {
            return None;
        }
        let glyph = self.glyph(glyph)?;
        let index = self
            .extents
            .borrow()
            .binary_search_by_key(&glyph.value(), |(glyph, _)| glyph.value());
        let bounds = match index {
            Ok(index) => self.extents.borrow()[index].1,
            Err(index) => {
                let mut work = usize::MAX;
                let bounds = self.record(self.font.glyph_shaping_extents(glyph, &mut work))?;
                self.extents.borrow_mut().insert(index, (glyph, bounds));
                bounds
            }
        }?;
        Some(harfrust::GlyphExtents {
            x_bearing: bounds[0],
            y_bearing: bounds[1],
            width: bounds[2],
            height: bounds[3],
        })
    }
}

fn shaped_baseline(
    origin: PathPoint,
    pen: [i64; 2],
    glyph: ShapedGlyphInput,
    scale: f64,
) -> Result<PathPoint, TextRunError> {
    let x = pen[0]
        .checked_add(i64::from(glyph.x_offset))
        .ok_or(TextRunError::ArithmeticOverflow)?;
    let y = pen[1]
        .checked_add(i64::from(glyph.y_offset))
        .ok_or(TextRunError::ArithmeticOverflow)?;
    PathPoint::new(origin.x() + x as f64 * scale, origin.y() - y as f64 * scale)
        .map_err(TextRunError::Path)
}

fn advance_shaped_pen(pen: &mut [i64; 2], glyph: ShapedGlyphInput) -> Result<(), TextRunError> {
    pen[0] = pen[0]
        .checked_add(i64::from(glyph.x_advance))
        .ok_or(TextRunError::ArithmeticOverflow)?;
    pen[1] = pen[1]
        .checked_add(i64::from(glyph.y_advance))
        .ok_or(TextRunError::ArithmeticOverflow)?;
    Ok(())
}

fn validate_shaped_pen(origin: PathPoint, pen: [i64; 2], scale: f64) -> Result<(), TextRunError> {
    PathPoint::new(
        origin.x() + pen[0] as f64 * scale,
        origin.y() - pen[1] as f64 * scale,
    )
    .map(|_| ())
    .map_err(TextRunError::Path)
}

// Compare the facing contours across the cap height. Only tucked shapes with
// excess inner space qualify. A straight pair retains its original bearings.
#[cfg(feature = "optical-kerning")]
fn optical_tuck(
    font: &Font,
    left: ShapedGlyphInput,
    right: ShapedGlyphInput,
    em: f64,
) -> Option<f64> {
    const ROWS: usize = 32;
    const KEEP_GAP_EM: f64 = 0.085;
    const MAX_TUCK_EM: f64 = 0.04;
    const FLATNESS_EM: f64 = 1.0 / 256.0;
    let outline = |glyph| {
        font.glyph_outline(glyph)
            .ok()?
            .path()
            .flatten(FlattenOptions {
                tolerance: em * FLATNESS_EM,
                ..Default::default()
            })
            .ok()
    };
    let a = outline(left.glyph)?;
    let b = outline(right.glyph)?;
    let advance = f64::from(left.x_advance);
    let box_gap = advance + b.bounds()?.minimum().x() - a.bounds()?.maximum().x();
    let mut gap = f64::INFINITY;
    for row in 0..ROWS {
        let y = (row as f64 + 0.5) * em / ROWS as f64;
        let crossing = |edge: crate::vector_path::PathEdge| {
            let (p, q) = (edge.start, edge.end);
            ((p.y() <= y) != (q.y() <= y))
                .then(|| p.x() + (q.x() - p.x()) * (y - p.y()) / (q.y() - p.y()))
        };
        let end = a
            .fill_edges()
            .filter_map(crossing)
            .fold(f64::NEG_INFINITY, f64::max);
        let start = b
            .fill_edges()
            .filter_map(crossing)
            .fold(f64::INFINITY, f64::min);
        gap = gap.min(advance + start - end);
    }
    if !gap.is_finite() {
        return None;
    }
    Some((gap - box_gap.max(KEEP_GAP_EM * em)).clamp(0.0, MAX_TUCK_EM * em))
}
