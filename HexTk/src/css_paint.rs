//! Module: hex_toolkit::css_paint
//! Purpose: Unified CSS box, border, rounded-corner, focus-outline, gadget-inset,
//! icon, and URL-image painting shared by all HexTk widgets.

use crate::cell_renderer::CellPaint;
use crate::color::{ProfiledColor, RgbProfile};
use crate::css::{CssBorderStyle, CssComputedStyle};
use crate::geometry::{GdkRectangle, GeometryError, LogicalRect, PixelDimensions, PixelRect};
use crate::image::ImagePixels;
use crate::style_context::StyleContextError;
use crate::surface::{AlphaBlurAxes, AlphaBlurKernel, AlphaMask, RgbaPixel};
use crate::vector_path::{
    FlattenedPath, FlattenOptions, PathBuilder, PathCommand, PathFillRule, PathPoint, PathSnapshot,
};
use crate::vector_render::{
    VectorClipRect, VectorClippedPaintFill, VectorCoverage, VectorFill, VectorImageExtend,
    VectorImageFilter, VectorImageInterpolation, VectorImagePaint, VectorPaint, VectorPaintFill,
    VectorScene,
};
use crate::vector_stroke::{StrokeCap, StrokeGeometry, StrokeJoin, StrokeOptions};
use crate::vector_transform::VectorTransform;
use crate::widget_paint::WidgetPaintPadding;
use std::fmt;
use std::path::Path;
use std::sync::Arc;

const BOX_SIDE_COUNT: usize = 4;
const QUARTER_ARC_KAPPA: f64 = 0.552_284_749_830_793_6;
const CSS_ARROW_DIRECTION_COUNT: i32 = 4;
const CSS_ICON_CLIP_ALIGNMENT: i64 = 2;
const CSS_GADGET_BORDER_PIXEL: f64 = 1.0;
const CSS_ARROW_STROKE_DIVISOR: f64 = 3.0;
const CSS_ARROW_CHEVRON_BASE: f64 = 0.25;
const CAIRO_TOLERANCE: f64 = 0.1;
const LIGHTNESS_MULTIPLIER: f64 = 1.3;
const DARKNESS_MULTIPLIER: f64 = 0.7;
const CSS_INDICATOR_PAD_DIVISOR: i64 = 9;
const CSS_INDICATOR_MINIMUM_INTERIOR: i64 = 7;
const CSS_INDICATOR_LINE_BASE: i64 = 3;
const CSS_INDICATOR_LINE_DIVISOR: i64 = 7;
const CSS_CHECK_MARK_UNITS: f64 = 7.0;
const CSS_CHECK_MARK_PATH: [&[f64]; 8] = [
    &[1.0, 3.0],
    &[0.0, 4.0],
    &[2.0, 6.0],
    &[7.0, 1.0],
    &[6.0, 0.0],
    &[2.0, 4.0],
    &[1.0, 3.0],
    &[1.0, 3.0],
];
const CSS_HANDLE_ROW_STEP: i64 = 3;
const CSS_HANDLE_COLUMN_STEP: i64 = 6;
const CSS_HANDLE_DOT_OFFSET: i64 = 3;

/// Errors produced while resolving or painting CSS boxes, gadgets, icons, and URL images.
#[derive(Debug)]
pub enum StylePaintError {
    Context(StyleContextError),
    Image(crate::vector_render::VectorImageError),
    Transform(crate::vector_transform::VectorTransformError),
    Geometry(GeometryError),
    Path(crate::vector_path::PathError),
    Stroke(crate::vector_stroke::StrokeError),
    AlphaMask(crate::surface::AlphaMaskError),
    Gradient(crate::css::CssGradientPaintError),
    Vector(crate::vector_render::VectorRenderError),
    Render(crate::renderer::RenderError),
    ImageLoad(crate::image::ImageError),
    ImageDiagnostic {
        load: Box<StylePaintError>,
        diagnostic: StyleContextError,
    },
    ImageLocation(Box<crate::file_chooser::FileChooserError>),
    InvalidGeometry,
    Source(String),
    Unsupported(&'static str),
}

impl fmt::Display for StylePaintError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "style paint: {self:?}")
    }
}

impl std::error::Error for StylePaintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Context(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Transform(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Stroke(error) => Some(error),
            Self::AlphaMask(error) => Some(error),
            Self::Gradient(error) => Some(error),
            Self::Vector(error) => Some(error),
            Self::Render(error) => Some(error),
            Self::ImageLoad(error) => Some(error),
            Self::ImageDiagnostic { load, .. } => Some(load.as_ref()),
            Self::ImageLocation(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<StyleContextError> for StylePaintError {
    fn from(value: StyleContextError) -> Self {
        Self::Context(value)
    }
}

impl From<GeometryError> for StylePaintError {
    fn from(value: GeometryError) -> Self {
        Self::Geometry(value)
    }
}

fn source(error: impl fmt::Display) -> StylePaintError {
    StylePaintError::Source(error.to_string())
}

// ============================================================================
// CSS Gadget Box Model & Clipping
// ============================================================================

/// CSS gadget extents: positive subpixel border widths round up to 1px, others down,
/// then add padding and signed margin.
pub(crate) fn css_gadget_insets(
    style: CssComputedStyle,
) -> Result<crate::css::CssInsets, StylePaintError> {
    let edge = |margin: i32, padding: u32, width: f64, border: CssBorderStyle| {
        if !width.is_finite() || width < 0.0 || width > f64::from(i32::MAX) {
            return Err(StylePaintError::InvalidGeometry);
        }
        let width = if matches!(border, CssBorderStyle::None | CssBorderStyle::Hidden) {
            0
        } else if width < CSS_GADGET_BORDER_PIXEL {
            width.ceil() as u32
        } else {
            width.floor() as u32
        };
        i32::try_from(i64::from(margin) + i64::from(padding) + i64::from(width))
            .map_err(|_| StylePaintError::InvalidGeometry)
    };
    Ok(crate::css::CssInsets {
        left: edge(
            style.margin.left,
            style.padding.left,
            style.border_widths.left,
            style.border_styles.left,
        )?,
        top: edge(
            style.margin.top,
            style.padding.top,
            style.border_widths.top,
            style.border_styles.top,
        )?,
        right: edge(
            style.margin.right,
            style.padding.right,
            style.border_widths.right,
            style.border_styles.right,
        )?,
        bottom: edge(
            style.margin.bottom,
            style.padding.bottom,
            style.border_widths.bottom,
            style.border_styles.bottom,
        )?,
    })
}

pub(crate) fn css_gadget_content(
    style: CssComputedStyle,
    allocation: GdkRectangle,
) -> Result<GdkRectangle, StylePaintError> {
    let insets = css_gadget_insets(style)?;
    let convert = |value: i64| i32::try_from(value).map_err(|_| StylePaintError::InvalidGeometry);
    Ok(GdkRectangle {
        x: convert(i64::from(allocation.x) + i64::from(insets.left))?,
        y: convert(i64::from(allocation.y) + i64::from(insets.top))?,
        width: convert(
            (i64::from(allocation.width) - i64::from(insets.left) - i64::from(insets.right)).max(0),
        )?,
        height: convert(
            (i64::from(allocation.height) - i64::from(insets.top) - i64::from(insets.bottom))
                .max(0),
        )?,
    })
}

fn css_outward_clip(bounds: LogicalRect) -> Result<GdkRectangle, StylePaintError> {
    let values = [
        bounds.x.floor(),
        bounds.y.floor(),
        (bounds.x + bounds.width).ceil(),
        (bounds.y + bounds.height).ceil(),
    ];
    let stored = [
        values[0],
        values[1],
        values[2] - values[0],
        values[3] - values[1],
    ];
    if values.iter().any(|value| !value.is_finite())
        || stored
            .iter()
            .any(|value| *value < f64::from(i32::MIN) || *value > f64::from(i32::MAX))
        || stored[2] < 0.0
        || stored[3] < 0.0
    {
        return Err(StylePaintError::InvalidGeometry);
    }
    Ok(GdkRectangle {
        x: stored[0] as i32,
        y: stored[1] as i32,
        width: stored[2] as i32,
        height: stored[3] as i32,
    })
}

pub(crate) fn css_icon_clip(
    style: CssComputedStyle,
    content: GdkRectangle,
) -> Result<GdkRectangle, StylePaintError> {
    if content.width < 0 || content.height < 0 {
        return Err(StylePaintError::InvalidGeometry);
    }
    let Some(matrix) = style.icon_transform.matrix() else {
        return Ok(content);
    };
    let matrix = matrix
        .then(
            VectorTransform::translation(
                f64::from(content.x) + f64::from(content.width) / CSS_ICON_CLIP_ALIGNMENT as f64,
                f64::from(content.y) + f64::from(content.height) / CSS_ICON_CLIP_ALIGNMENT as f64,
            )
            .map_err(StylePaintError::Transform)?,
        )
        .map_err(StylePaintError::Transform)?;
    let axis = |size: i32| {
        let half = (i64::from(size) + 1) / CSS_ICON_CLIP_ALIGNMENT;
        (-half as f64, half as f64)
    };
    let (left, right) = axis(content.width);
    let (top, bottom) = axis(content.height);
    let mut minimum = [f64::INFINITY; 2];
    let mut maximum = [f64::NEG_INFINITY; 2];
    for [x, y] in [[left, top], [right, top], [right, bottom], [left, bottom]] {
        let point = matrix
            .apply(PathPoint::new(x, y).map_err(StylePaintError::Path)?)
            .map_err(StylePaintError::Transform)?;
        minimum[0] = minimum[0].min(point.x());
        minimum[1] = minimum[1].min(point.y());
        maximum[0] = maximum[0].max(point.x());
        maximum[1] = maximum[1].max(point.y());
    }
    let mut clip = css_outward_clip(LogicalRect {
        x: minimum[0],
        y: minimum[1],
        width: maximum[0] - minimum[0],
        height: maximum[1] - minimum[1],
    })?;
    let shadow = style.icon_shadows.extents().map_err(source)?;
    clip.x = clip
        .x
        .checked_sub(shadow.left)
        .ok_or(StylePaintError::InvalidGeometry)?;
    clip.y = clip
        .y
        .checked_sub(shadow.top)
        .ok_or(StylePaintError::InvalidGeometry)?;
    clip.width = clip
        .width
        .checked_add(shadow.left)
        .and_then(|v| v.checked_add(shadow.right))
        .ok_or(StylePaintError::InvalidGeometry)?;
    clip.height = clip
        .height
        .checked_add(shadow.top)
        .and_then(|v| v.checked_add(shadow.bottom))
        .ok_or(StylePaintError::InvalidGeometry)?;
    Ok(clip)
}

pub(crate) fn css_gadget_clip(
    style: CssComputedStyle,
    allocation: GdkRectangle,
    content: Option<GdkRectangle>,
) -> Result<GdkRectangle, StylePaintError> {
    let shadow = style.box_shadows.extents().map_err(source)?;
    let frame = LogicalRect {
        x: f64::from(allocation.x) + f64::from(style.margin.left),
        y: f64::from(allocation.y) + f64::from(style.margin.top),
        width: f64::from(allocation.width)
            - f64::from(style.margin.left)
            - f64::from(style.margin.right),
        height: f64::from(allocation.height)
            - f64::from(style.margin.top)
            - f64::from(style.margin.bottom),
    };
    let mut clip = css_outward_clip(LogicalRect {
        x: frame.x - f64::from(shadow.left),
        y: frame.y - f64::from(shadow.top),
        width: (frame.width + f64::from(shadow.left) + f64::from(shadow.right)).max(0.0),
        height: (frame.height + f64::from(shadow.top) + f64::from(shadow.bottom)).max(0.0),
    })?;
    if let Some(content) = content.filter(|content| content.width > 0 && content.height > 0) {
        clip = clip.union(&content).map_err(source)?;
    }
    let outline = style.outline;
    if outline.width > 0.0 {
        let axis = |start: f64, extent: f64| {
            if extent <= -2.0 * outline.offset {
                (start + extent / 2.0 - outline.width, 2.0 * outline.width)
            } else {
                (
                    start - outline.offset - outline.width,
                    extent + 2.0 * (outline.offset + outline.width),
                )
            }
        };
        let (x, width) = axis(frame.x, frame.width);
        let (y, height) = axis(frame.y, frame.height);
        clip = clip
            .union(&css_outward_clip(LogicalRect {
                x,
                y,
                width,
                height,
            })?)
            .map_err(source)?;
    }
    Ok(clip)
}

// ============================================================================
// Unified CSS Box / Rounded-Rect / Border / Focus Outline Painter
// ============================================================================

/// A resolved CSS gadget holding computed style, signed insets, and border widths.
pub(crate) struct CssGadget {
    pub(crate) style: CssComputedStyle,
    #[allow(dead_code)]
    pub(crate) insets: WidgetPaintPadding,
    pub(crate) signed: crate::css::CssInsets,
}

impl CssGadget {
    pub(crate) fn new(style: CssComputedStyle) -> Result<Self, StylePaintError> {
        let signed = css_gadget_insets(style.clone())?;
        let side = |value: i32| value.max(0).unsigned_abs();
        let insets = WidgetPaintPadding {
            left: side(signed.left),
            top: side(signed.top),
            right: side(signed.right),
            bottom: side(signed.bottom),
        };
        Ok(Self {
            style,
            insets,
            signed,
        })
    }

    pub(crate) fn content(&self, margin_box: PixelRect) -> Result<PixelRect, StylePaintError> {
        Ok(self.signed.inner_box(margin_box)?)
    }

    /// Painted border widths, top/right/bottom/left: extents less margin and padding.
    pub(crate) fn border_widths(&self) -> [u32; BOX_SIDE_COUNT] {
        let style = &self.style;
        let side = |inset: i32, margin: i32, padding: u32| {
            (i64::from(inset) - i64::from(margin) - i64::from(padding))
                .clamp(0, i64::from(u32::MAX)) as u32
        };
        [
            side(self.signed.top, style.margin.top, style.padding.top),
            side(self.signed.right, style.margin.right, style.padding.right),
            side(
                self.signed.bottom,
                style.margin.bottom,
                style.padding.bottom,
            ),
            side(self.signed.left, style.margin.left, style.padding.left),
        ]
    }
}

/// A border box with resolved elliptical corner radii (top-left, top-right, bottom-right,
/// bottom-left), scaled down as CSS requires when adjacent radii exceed a side.
#[derive(Clone, Copy)]
struct RoundedBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radii: [[f64; 2]; BOX_SIDE_COUNT],
}

impl RoundedBox {
    fn new(rect: PixelRect, radii: crate::css::CssBorderRadii) -> Self {
        let width = f64::from(rect.width());
        let height = f64::from(rect.height());
        let corner = |radius: crate::css::CssCornerRadius| {
            [
                radius.x.resolve(width).max(0.0),
                radius.y.resolve(height).max(0.0),
            ]
        };
        let mut corners = [
            corner(radii.top_left),
            corner(radii.top_right),
            corner(radii.bottom_right),
            corner(radii.bottom_left),
        ];
        let mut factor: f64 = 1.0;
        for (sum, extent) in [
            (corners[0][0] + corners[1][0], width),
            (corners[3][0] + corners[2][0], width),
            (corners[0][1] + corners[3][1], height),
            (corners[1][1] + corners[2][1], height),
        ] {
            if sum > extent {
                factor = factor.min(extent / sum);
            }
        }
        for corner in &mut corners {
            corner[0] *= factor;
            corner[1] *= factor;
        }
        Self {
            x: rect.x() as f64,
            y: rect.y() as f64,
            width,
            height,
            radii: corners,
        }
    }

    fn circle(x: f64, y: f64, diameter: f64) -> Self {
        let r = diameter / 2.0;
        Self {
            x,
            y,
            width: diameter,
            height: diameter,
            radii: [[r, r]; BOX_SIDE_COUNT],
        }
    }

    fn inset(self, [top, right, bottom, left]: [u32; BOX_SIDE_COUNT]) -> Self {
        let [top, right, bottom, left] = [top, right, bottom, left].map(f64::from);
        let shrink = |[x, y]: [f64; 2], horizontal: f64, vertical: f64| {
            [(x - horizontal).max(0.0), (y - vertical).max(0.0)]
        };
        Self {
            x: self.x + left,
            y: self.y + top,
            width: (self.width - left - right).max(0.0),
            height: (self.height - top - bottom).max(0.0),
            radii: [
                shrink(self.radii[0], left, top),
                shrink(self.radii[1], right, top),
                shrink(self.radii[2], right, bottom),
                shrink(self.radii[3], left, bottom),
            ],
        }
    }

    fn append(self, path: &mut Vec<(f64, f64, PathCorner)>) {
        let (left, top) = (self.x, self.y);
        let (right, bottom) = (self.x + self.width, self.y + self.height);
        let [tl, tr, br, bl] = self.radii;
        path.push((left + tl[0], top, PathCorner::Start));
        path.push((right - tr[0], top, PathCorner::Line));
        path.push((right, top + tr[1], PathCorner::Arc(right, top)));
        path.push((right, bottom - br[1], PathCorner::Line));
        path.push((right - br[0], bottom, PathCorner::Arc(right, bottom)));
        path.push((left + bl[0], bottom, PathCorner::Line));
        path.push((left, bottom - bl[1], PathCorner::Arc(left, bottom)));
        path.push((left, top + tl[1], PathCorner::Line));
        path.push((left + tl[0], top, PathCorner::Arc(left, top)));
    }
}

#[derive(Clone, Copy)]
enum PathCorner {
    Start,
    Line,
    Arc(f64, f64),
}

fn contour_to_commands(contour: &[(f64, f64, PathCorner)]) -> Result<Vec<PathCommand>, StylePaintError> {
    let point = |x: f64, y: f64| PathPoint::new(x, y).map_err(StylePaintError::Path);
    let mut commands = Vec::with_capacity(contour.len() + 2);
    let mut previous = (0.0, 0.0);
    for &(x, y, corner) in contour {
        let command = match corner {
            PathCorner::Start => {
                if !commands.is_empty() {
                    commands.push(PathCommand::Close);
                }
                PathCommand::Move(point(x, y)?)
            }
            PathCorner::Line => PathCommand::Line(point(x, y)?),
            PathCorner::Arc(corner_x, corner_y) => PathCommand::Cubic {
                control_one: point(
                    previous.0 + (corner_x - previous.0) * QUARTER_ARC_KAPPA,
                    previous.1 + (corner_y - previous.1) * QUARTER_ARC_KAPPA,
                )?,
                control_two: point(
                    x + (corner_x - x) * QUARTER_ARC_KAPPA,
                    y + (corner_y - y) * QUARTER_ARC_KAPPA,
                )?,
                end: point(x, y)?,
            },
        };
        commands.push(command);
        previous = (x, y);
    }
    commands.push(PathCommand::Close);
    Ok(commands)
}

/// Shared collector of clipped vector paints in painter order for CSS boxes, borders, and outlines.
pub(crate) struct CssBoxPainter {
    clip: VectorClipRect,
    flatten: FlattenOptions,
    fills: Vec<VectorClippedPaintFill>,
}

impl CssBoxPainter {
    pub(crate) fn new(clip: PixelRect, flatten: FlattenOptions) -> Result<Self, StylePaintError> {
        Ok(Self {
            clip: VectorClipRect::from_rect(clip).map_err(StylePaintError::Vector)?,
            flatten,
            fills: Vec::new(),
        })
    }

    pub(crate) fn with_clip_rect(clip: VectorClipRect, flatten: FlattenOptions) -> Self {
        Self {
            clip,
            flatten,
            fills: Vec::new(),
        }
    }

    pub(crate) fn extend(&mut self, fills: Vec<VectorClippedPaintFill>) {
        self.fills.extend(fills);
    }

    pub(crate) fn into_fills(self) -> Vec<VectorClippedPaintFill> {
        self.fills
    }

    pub(crate) fn finish(
        self,
        context: &crate::widget::WidgetDrawContext,
    ) -> Result<(), StylePaintError> {
        context
            .paint_vector_paints(&self.fills)
            .map_err(source)
    }

    fn push(
        &mut self,
        contour: &[(f64, f64, PathCorner)],
        paint: VectorPaint,
        rule: PathFillRule,
    ) -> Result<(), StylePaintError> {
        let commands = contour_to_commands(contour)?;
        let mut builder = PathBuilder::new();
        for cmd in commands {
            builder.push(cmd).map_err(StylePaintError::Path)?;
        }
        let path = builder
            .snapshot()
            .flatten(self.flatten)
            .map_err(StylePaintError::Path)?;
        let fill = VectorPaintFill {
            path: Arc::new(path),
            paint,
            rule,
        };
        self.fills.push(fill.with_clip(self.clip));
        Ok(())
    }

    fn rectangle(x: f64, y: f64, width: f64, height: f64) -> Vec<(f64, f64, PathCorner)> {
        vec![
            (x, y, PathCorner::Start),
            (x + width, y, PathCorner::Line),
            (x + width, y + height, PathCorner::Line),
            (x, y + height, PathCorner::Line),
        ]
    }

    /// Paint a CSS gadget's background, background-image layers, and borders.
    pub(crate) fn gadget(
        &mut self,
        gadget: &CssGadget,
        margin_box: PixelRect,
    ) -> Result<(), StylePaintError> {
        let style = &gadget.style;
        let border_box = style.margin.inner_box(margin_box)?;
        self.paint_box(style, border_box, gadget.border_widths())
    }

    /// Convenience helper for controls painting one CSS box with uniform border width.
    pub(crate) fn rounded_fills(
        style: &CssComputedStyle,
        bounds: PixelRect,
        clip: PixelRect,
        border: u32,
    ) -> Result<Vec<VectorClippedPaintFill>, StylePaintError> {
        let mut painter = Self::new(clip, FlattenOptions::default())?;
        let border = border.min(bounds.width() / 2).min(bounds.height() / 2);
        painter.paint_box(style, bounds, [border; BOX_SIDE_COUNT])?;
        Ok(painter.fills)
    }

    /// Paint a CSS box (background color, background-image layers, and per-side/rounded borders).
    pub(crate) fn paint_box(
        &mut self,
        style: &CssComputedStyle,
        border_box: PixelRect,
        widths: [u32; BOX_SIDE_COUNT],
    ) -> Result<(), StylePaintError> {
        if border_box.is_empty() {
            return Ok(());
        }
        let outer = RoundedBox::new(border_box, style.border_radii);
        let mut contour = Vec::new();
        outer.append(&mut contour);
        if style.background.to_pixel().alpha != 0 {
            self.push(&contour, VectorPaint::Solid(style.background), PathFillRule::NonZero)?;
        }
        let area = LogicalRect {
            x: border_box.x() as f64,
            y: border_box.y() as f64,
            width: f64::from(border_box.width()),
            height: f64::from(border_box.height()),
        };
        let layers = style
            .background_image_layers(area)
            .map_err(StylePaintError::Gradient)?;
        for ink in layers {
            let layer_clip = crate::css_image::css_ink_clip(&ink).map_err(source)?;
            let clip = self.clip;
            self.clip = clip.intersection(layer_clip);
            let pushed = self.push(&contour, ink.paint, PathFillRule::NonZero);
            self.clip = clip;
            pushed?;
        }
        self.paint_border(style, outer, contour, widths)
    }

    fn paint_border(
        &mut self, style: &CssComputedStyle, outer: RoundedBox,
        mut contour: Vec<(f64, f64, PathCorner)>, widths: [u32; BOX_SIDE_COUNT],
    ) -> Result<(), StylePaintError> {
        if widths.iter().all(|width| *width == 0) {
            return Ok(());
        }
        let inner = outer.inset(widths);
        if !style.border_radii.is_right_angled() {
            inner.append(&mut contour);
            // Rounded outlines use a single ink. A bottom-only indicator
            // must use the visible edge's color, not the absent top edge.
            let side = widths.iter().position(|width| *width > 0).unwrap_or(0);
            return self.push(&contour, VectorPaint::Solid(style.border_colors()[side]), PathFillRule::EvenOdd);
        }
        let outer_corners = [
            (outer.x, outer.y),
            (outer.x + outer.width, outer.y),
            (outer.x + outer.width, outer.y + outer.height),
            (outer.x, outer.y + outer.height),
        ];
        let inner_corners = [
            (inner.x, inner.y),
            (inner.x + inner.width, inner.y),
            (inner.x + inner.width, inner.y + inner.height),
            (inner.x, inner.y + inner.height),
        ];
        for (side, color) in style.border_colors().into_iter().enumerate() {
            if widths[side] == 0 {
                continue;
            }
            let next = (side + 1) % BOX_SIDE_COUNT;
            let quad = [
                (outer_corners[side].0, outer_corners[side].1, PathCorner::Start),
                (outer_corners[next].0, outer_corners[next].1, PathCorner::Line),
                (inner_corners[next].0, inner_corners[next].1, PathCorner::Line),
                (inner_corners[side].0, inner_corners[side].1, PathCorner::Line),
            ];
            self.push(&quad, VectorPaint::Solid(color), PathFillRule::NonZero)?;
        }
        Ok(())
    }

    /// Paint a CSS focus outline around a border box, offset by `outline-offset`.
    pub(crate) fn paint_outline(
        &mut self,
        style: &CssComputedStyle,
        border_box: PixelRect,
    ) -> Result<(), StylePaintError> {
        let outline = style.outline;
        let hidden = matches!(outline.style, CssBorderStyle::None | CssBorderStyle::Hidden);
        if hidden || !outline.width.is_finite() || outline.width <= 0.0 || border_box.is_empty() {
            return Ok(());
        }
        let grow = |distance: f64| {
            (
                border_box.x() as f64 - distance,
                border_box.y() as f64 - distance,
                f64::from(border_box.width()) + 2.0 * distance,
                f64::from(border_box.height()) + 2.0 * distance,
            )
        };
        let (x, y, width, height) = grow(outline.offset + outline.width);
        let mut contour = Self::rectangle(x, y, width, height);
        let (x, y, width, height) = grow(outline.offset);
        if width > 0.0 && height > 0.0 {
            contour.extend(Self::rectangle(x, y, width, height));
        }
        self.push(
            &contour,
            VectorPaint::Solid(outline.color),
            PathFillRule::EvenOdd,
        )
    }

    pub(crate) fn outline(
        &mut self,
        gadget: &CssGadget,
        margin_box: PixelRect,
    ) -> Result<(), StylePaintError> {
        let border_box = gadget.style.margin.inner_box(margin_box)?;
        self.paint_outline(&gadget.style, border_box)
    }
}

/// Non-overlapping top, bottom, left, and right rectangular border strips of `bounds`.
pub(crate) fn border_strip_rects(
    bounds: PixelRect,
    border_width: u32,
) -> Result<[Option<PixelRect>; 4], GeometryError> {
    let border = border_width
        .min(bounds.width() / 2)
        .min(bounds.height() / 2);
    if border == 0 {
        return Ok([None; 4]);
    }
    let edge = i64::from(border);
    let inner_y = bounds.y() + edge;
    let inner_height = bounds.height() - border * 2;
    let make = |x: i64, y: i64, w: u32, h: u32| -> Result<Option<PixelRect>, GeometryError> {
        if w == 0 || h == 0 {
            Ok(None)
        } else {
            PixelRect::new(x, y, w, h).map(Some)
        }
    };
    Ok([
        make(bounds.x(), bounds.y(), bounds.width(), border)?,
        make(bounds.x(), bounds.bottom() - edge, bounds.width(), border)?,
        make(bounds.x(), inner_y, border, inner_height)?,
        make(bounds.right() - edge, inner_y, border, inner_height)?,
    ])
}

/// Unified CSS box painter: paints background color/image and uniform border (rounded or
/// rectangular) into a live `WidgetDrawContext` at `bounds`.
pub(crate) fn paint_css_box(
    style: &CssComputedStyle,
    context: &crate::widget::WidgetDrawContext,
    bounds: PixelRect,
) -> Result<(), StylePaintError> {
    let widths = style.border_widths.sides();
    let border_visible = widths.iter().zip(style.border_colors()).any(|(width, color)| {
        *width > 0.0 && color.alpha() > 0.0
    });
    if bounds.is_empty()
        || bounds.intersection(context.clip).is_none()
        || (style.background.alpha() <= 0.0 && style.background_image.is_none() && !border_visible)
    {
        return Ok(());
    }
    // Separators such as the menubar's bottom edge need the side-aware
    // painter. Rejecting them aborts presentation of the entire window.
    if matches!(style.check_uniform_border_paint(), Err(crate::css::CssError::AsymmetricBorderRequiresSidePaint)) {
        let mut painter = CssBoxPainter::new(context.clip, FlattenOptions::default())?;
        painter.paint_box(style, bounds, widths.map(|width| width.round() as u32))?;
        return painter.finish(context);
    }
    style
        .check_uniform_border_paint()
        .map_err(|error| StylePaintError::Source(error.to_string()))?;
    if !style.border_radii.is_right_angled() {
        if context
            .paint_rounded_css_box(bounds, style)
            .map_err(|error| StylePaintError::Source(error.to_string()))?
        {
            return Ok(());
        }
        let fills = CssBoxPainter::rounded_fills(style, bounds, context.clip, style.border_width)?;
        return context
            .paint_vector_paints(&fills)
            .map_err(|error| StylePaintError::Source(error.to_string()));
    }
    if !context
        .paint_opaque_background(bounds, style)
        .map_err(|error| StylePaintError::Source(error.to_string()))?
    {
        let clip = VectorClipRect::from_rect(bounds).map_err(StylePaintError::Vector)?;
        let paints = style
            .background_fills(bounds, Some(clip))
            .map_err(|error| StylePaintError::Source(error.to_string()))?;
        if !paints.is_empty() {
            context
                .paint_vector_paints(&paints)
                .map_err(|error| StylePaintError::Source(error.to_string()))?;
        }
    }
    if border_visible {
        let border_color = style.border.convert(RgbProfile::Srgb).color.to_pixel();
        for strip in border_strip_rects(bounds, style.border_width)?
            .into_iter()
            .flatten()
        {
            context
                .fill(strip, border_color)
                .map_err(|error| StylePaintError::Source(error.to_string()))?;
        }
    }
    Ok(())
}

/// Insets `allocation` by `style.margin` and paints its CSS background and border into `context`.
pub(crate) fn paint_css_box_in_allocation(
    style: &CssComputedStyle,
    context: &crate::widget::WidgetDrawContext,
    allocation: GdkRectangle,
) -> Result<(), StylePaintError> {
    let margin = style.margin;
    let width = i64::from(allocation.width) - i64::from(margin.left) - i64::from(margin.right);
    let height = i64::from(allocation.height) - i64::from(margin.top) - i64::from(margin.bottom);
    if width <= 0 || height <= 0 {
        return Ok(());
    }
    let bounds = PixelRect::new(
        i64::from(allocation.x) + i64::from(margin.left),
        i64::from(allocation.y) + i64::from(margin.top),
        width as u32,
        height as u32,
    )?;
    paint_css_box(style, context, bounds)
}

// ============================================================================
// CSS URL Image Loading & Builtin Icon Painting
// ============================================================================

pub(crate) fn css_image_namespace(
    resources: Option<&crate::image::ImageResourceNamespace>,
) -> crate::image::ImageResourceNamespace {
    resources
        .cloned()
        .unwrap_or_else(|| crate::resource_registry::ResourceRegistry::get_default().namespace())
}

pub(crate) fn load_css_image_url(
    url: &crate::css::CssImageUrl,
    resources: Option<&crate::image::ImageResourceNamespace>,
    options: crate::png::PngDecodeOptions,
) -> Result<Arc<ImagePixels>, StylePaintError> {
    match css_image_location(url)? {
        CssImageLocation::Resource(path) => {
            let provider = css_image_namespace(resources);
            crate::image::load_image_resource_pixels(&path, provider.provider(), options)
        }
        CssImageLocation::File(location) => {
            crate::image::load_image_file_pixels(location.path(), options)
        }
    }
    .map_err(StylePaintError::ImageLoad)
}

pub(crate) fn load_css_image_bytes(
    url: &crate::css::CssImageUrl,
    resources: Option<&crate::image::ImageResourceNamespace>,
    options: crate::png::PngDecodeOptions,
) -> Result<Vec<u8>, StylePaintError> {
    use std::io::Read;

    let reader: Box<dyn Read> = match css_image_location(url)? {
        CssImageLocation::Resource(path) => {
            use crate::image::ImageResourceProvider;
            css_image_namespace(resources).open(&path)
        }
        CssImageLocation::File(location) => {
            std::fs::File::open(location.path()).map(|file| Box::new(file) as Box<dyn Read>)
        }
    }
    .map_err(|error| StylePaintError::ImageLoad(error.into()))?;
    let mut bytes = Vec::new();
    reader
        .take((options.max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| StylePaintError::ImageLoad(error.into()))?;
    if bytes.len() > options.max_bytes {
        return Err(StylePaintError::ImageLoad(
            crate::image::ImageError::ByteLimit,
        ));
    }
    Ok(bytes)
}

pub(crate) fn css_url_pixels(
    url: &crate::css::CssImageUrl,
    resources: Option<&crate::image::ImageResourceNamespace>,
) -> Result<Option<Arc<ImagePixels>>, StylePaintError> {
    let options = crate::png::PngDecodeOptions::default();
    let resources = css_image_namespace(resources);
    match url
        .begin_load(Some(&resources), options)
        .map_err(StylePaintError::ImageLoad)?
    {
        crate::image::ImageCacheAdmission::Ready(pixels) => Ok(pixels),
        crate::image::ImageCacheAdmission::Load(lease) => {
            match load_css_image_url(url, Some(&resources), options) {
                Ok(pixels) => {
                    lease.complete(Some(Arc::clone(&pixels)));
                    Ok(Some(pixels))
                }
                Err(error) => {
                    lease.complete(None);
                    Err(error)
                }
            }
        }
    }
}

enum CssImageLocation {
    Resource(String),
    File(crate::file_chooser::FileLocation),
}

fn css_resource_path(value: &str, base: Option<&str>) -> Result<String, StylePaintError> {
    if value.contains('\0')
        || base.is_some_and(|base| base.contains('\0') || !base.starts_with('/'))
    {
        return Err(StylePaintError::Unsupported("CSS resource path or base"));
    }
    let mut components = Vec::new();
    let directory = if value.starts_with('/') {
        ""
    } else {
        base.and_then(|base| base.rsplit_once('/').map(|(parent, _)| parent))
            .unwrap_or("")
    };
    for component in directory.split('/').chain(value.split('/')) {
        match component {
            "" | "." => {}
            ".." => {
                components.pop();
            }
            _ => components.push(component),
        }
    }
    let mut path = String::new();
    if components.is_empty() {
        path.push('/');
    }
    for component in components {
        path.push('/');
        path.push_str(component);
    }
    Ok(path)
}

fn css_resource_uri_path(uri: &str) -> Result<String, StylePaintError> {
    let scheme = crate::css::css_uri_scheme(uri)
        .filter(|scheme| scheme.eq_ignore_ascii_case("resource"))
        .ok_or(StylePaintError::Unsupported("CSS resource URI scheme"))?;
    let suffix = &uri[scheme.len() + 1..];
    let bytes = crate::file_chooser::decode_uri_path(suffix)
        .map_err(|error| StylePaintError::ImageLocation(Box::new(error)))?;
    let path = String::from_utf8(bytes).map_err(|_| {
        StylePaintError::ImageLocation(Box::new(
            crate::file_chooser::FileChooserError::UnsupportedEncoding,
        ))
    })?;
    css_resource_path(&path, None)
}

fn css_image_location(url: &crate::css::CssImageUrl) -> Result<CssImageLocation, StylePaintError> {
    use crate::file_chooser::{FILE_URI_PREFIX, FileLocation};

    let value = url.url();
    let scheme = url.scheme();
    if url.is_resource() {
        let path = if scheme.is_some() {
            css_resource_uri_path(value)?
        } else {
            let base = url
                .base()
                .ok_or(StylePaintError::Unsupported("CSS resource image base"))?;
            let base = css_resource_uri_path(base)?;
            css_resource_path(value, Some(&base))?
        };
        return Ok(CssImageLocation::Resource(path));
    }
    let location = if let Some(scheme) = scheme {
        if !scheme.eq_ignore_ascii_case("file") {
            return Err(StylePaintError::Unsupported("CSS image URI scheme"));
        }
        let suffix = value[scheme.len()..]
            .strip_prefix("://")
            .ok_or(StylePaintError::Unsupported("CSS file URI form"))?;
        FileLocation::from_uri(&format!("{FILE_URI_PREFIX}{suffix}"))
    } else if Path::new(value).is_absolute() {
        FileLocation::from_path(Path::new(value))
    } else {
        let base = url.base().ok_or(StylePaintError::Unsupported(
            "relative CSS image has no document base",
        ))?;
        let directory = base.ends_with('/');
        let base = if base.starts_with(FILE_URI_PREFIX) {
            FileLocation::from_uri(base)
        } else {
            FileLocation::from_path(Path::new(base))
        }
        .map_err(|error| StylePaintError::ImageLocation(Box::new(error)))?;
        let parent = if directory {
            base.path()
        } else {
            base.path()
                .parent()
                .ok_or(StylePaintError::Unsupported("CSS image document parent"))?
        };
        FileLocation::from_path(&parent.join(value))
    }
    .map_err(|error| StylePaintError::ImageLocation(Box::new(error)))?;
    Ok(CssImageLocation::File(location))
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum CssBuiltinIcon {
    None,
    Check,
    CheckInconsistent,
    Option,
    OptionInconsistent,
    Handle,
}

pub(crate) struct CssIconPaintRequest {
    pub(crate) bounds: LogicalRect,
    pub(crate) clip: Option<VectorClipRect>,
    pub(crate) device_scale: crate::scaling::ScaleFactor,
    pub(crate) flatten: FlattenOptions,
    pub(crate) image_resources: Option<crate::image::ImageResourceNamespace>,
    pub(crate) image_decode_options: crate::png::PngDecodeOptions,
}

impl CssIconPaintRequest {
    fn css_icon_bounds(&self) -> Result<Option<LogicalRect>, StylePaintError> {
        let bounds = self.bounds;
        if [bounds.x, bounds.y, bounds.width, bounds.height]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        Ok((bounds.width > 0.0 && bounds.height > 0.0).then_some(bounds))
    }

    pub(crate) fn paint(
        &self,
        capture: &crate::style_context::StyleCapture,
    ) -> Result<CellPaint, StylePaintError> {
        let style = capture.computed();
        let paint = match style.icon_source {
            Some(crate::css::CssIconSource::Image(reference)) => {
                if style.icon_effect != crate::css::CssIconEffect::None {
                    return Err(StylePaintError::Unsupported("CSS builtin icon effect"));
                }
                self.paint_css_icon_image(capture, reference, &style.icon_transform)?
            }
            _ => CellPaint::default(),
        };
        paint_css_icon_shadows(paint, style.icon_shadows, self)
    }

    pub(crate) fn paint_toggle_indicator(
        &self,
        capture: &crate::style_context::StyleCapture,
        radio: bool,
        checked: bool,
        inconsistent: bool,
    ) -> Result<CellPaint, StylePaintError> {
        let icon = match (radio, inconsistent, checked) {
            (false, true, _) => CssBuiltinIcon::CheckInconsistent,
            (false, false, true) => CssBuiltinIcon::Check,
            (true, true, _) => CssBuiltinIcon::OptionInconsistent,
            (true, false, true) => CssBuiltinIcon::Option,
            (_, false, false) => CssBuiltinIcon::None,
        };
        self.paint_builtin(capture, icon)
    }

    pub(crate) fn paint_handle_icon(
        &self,
        capture: &crate::style_context::StyleCapture,
    ) -> Result<CellPaint, StylePaintError> {
        self.paint_builtin(capture, CssBuiltinIcon::Handle)
    }

    fn paint_builtin(
        &self,
        capture: &crate::style_context::StyleCapture,
        icon: CssBuiltinIcon,
    ) -> Result<CellPaint, StylePaintError> {
        let style = capture.computed();
        let Some(crate::css::CssIconSource::Builtin {
            foreground,
            background,
        }) = style.icon_source
        else {
            return self.paint(capture);
        };
        let Some(bounds) = self.css_icon_bounds()? else {
            return Ok(CellPaint::default());
        };
        let Some(matrix) = css_icon_transform(bounds, &style.icon_transform)? else {
            return Ok(CellPaint::default());
        };
        let mut paint = CellPaint::default();
        for fill in css_builtin_icon_ink(
            icon,
            [bounds.width, bounds.height],
            [foreground, background],
            self.flatten,
        )? {
            let fill = fill
                .transformed(matrix)
                .map_err(StylePaintError::Transform)?;
            paint.clipped_fills.push(match self.clip {
                Some(clip) => fill.with_clip(clip),
                None => fill.unclipped(),
            });
        }
        paint_css_icon_shadows(paint, style.icon_shadows, self)
    }


    pub(crate) fn paint_arrow_indicator(
        &self,
        capture: &crate::style_context::StyleCapture,
        angle: f64,
    ) -> Result<CellPaint, StylePaintError> {
        let style = capture.computed();
        let Some(crate::css::CssIconSource::Builtin { foreground, .. }) = style.icon_source else {
            return self.paint(capture);
        };
        let Some(bounds) = self.css_icon_bounds()? else {
            return Ok(CellPaint::default());
        };
        let rotation = css_arrow_rotation(angle)?;
        let Some(matrix) = css_icon_transform(bounds, &style.icon_transform)? else {
            return Ok(CellPaint::default());
        };
        let size = bounds.width.min(bounds.height);
        let line_width = size / CSS_ARROW_STROKE_DIVISOR / std::f64::consts::SQRT_2;
        let shrink = size / (size + line_width);
        let mut commands = Vec::new();
        for (index, [x, y]) in [
            [-size / 2.0, size * CSS_ARROW_CHEVRON_BASE],
            [0.0, -size * CSS_ARROW_CHEVRON_BASE],
            [size / 2.0, size * CSS_ARROW_CHEVRON_BASE],
        ]
        .into_iter()
        .enumerate()
        {
            let point = PathPoint::new(x, y).map_err(StylePaintError::Path)?;
            commands.push(if index == 0 {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            });
        }
        let path = PathSnapshot::from_commands(commands)
            .map_err(StylePaintError::Path)?
            .flatten(self.flatten)
            .map_err(StylePaintError::Path)?;
        let options = StrokeOptions {
            width: line_width,
            cap: StrokeCap::Round,
            join: StrokeJoin::Round,
            arc_tolerance: CAIRO_TOLERANCE,
            ..Default::default()
        };
        let fill = VectorFill::from_stroke(
            StrokeGeometry::prepare(&path, &options).map_err(StylePaintError::Stroke)?,
            foreground,
        );
        let transform = VectorTransform::translation(bounds.width / 2.0, bounds.height / 2.0)
            .and_then(|center| center.then(matrix))
            .and_then(|matrix| VectorTransform::rotation(rotation)?.then(matrix))
            .and_then(|matrix| VectorTransform::scaling(shrink, shrink)?.then(matrix))
            .map_err(StylePaintError::Transform)?;
        let fill = fill
            .transformed(transform)
            .map_err(StylePaintError::Transform)?;
        let mut paint = CellPaint::default();
        let fill = match self.clip {
            Some(clip) => fill.with_clip(clip),
            None => fill.unclipped(),
        };
        paint.clipped_fills.push(fill.into());
        paint_css_icon_shadows(paint, style.icon_shadows, self)
    }

    fn cached_css_image_url(
        &self,
        capture: &crate::style_context::StyleCapture,
        reference: crate::css::CssImageReference,
        url: &crate::css::CssImageUrl,
    ) -> Result<Option<Arc<ImagePixels>>, StylePaintError> {
        let resources = css_image_namespace(self.image_resources.as_ref());
        match url
            .begin_load(Some(&resources), self.image_decode_options)
            .map_err(StylePaintError::ImageLoad)?
        {
            crate::image::ImageCacheAdmission::Ready(pixels) => Ok(pixels),
            crate::image::ImageCacheAdmission::Load(lease) => {
                match load_css_image_url(url, Some(&resources), self.image_decode_options) {
                    Ok(pixels) => {
                        lease.complete(Some(Arc::clone(&pixels)));
                        Ok(Some(pixels))
                    }
                    Err(load) => {
                        lease.complete(None);
                        match capture.report_image_error(reference, url, &load) {
                            Ok(true) => Ok(None),
                            Ok(false) => Err(load),
                            Err(diagnostic) => Err(StylePaintError::ImageDiagnostic {
                                load: Box::new(load),
                                diagnostic,
                            }),
                        }
                    }
                }
            }
        }
    }

    fn paint_css_icon_image(
        &self,
        capture: &crate::style_context::StyleCapture,
        reference: crate::css::CssIconImageReference,
        icon_transform: &crate::css::CssIconTransform,
    ) -> Result<CellPaint, StylePaintError> {
        let Some(bounds) = self.css_icon_bounds()? else {
            return Ok(CellPaint::default());
        };
        let source = capture.icon_image_source(reference)?;
        let pixels = match &source {
            crate::css::CssImageSource::Url(reference) => {
                let url = capture.image_url(*reference)?;
                match self.cached_css_image_url(capture, *reference, &url)? {
                    Some(pixels) => Some(pixels),
                    None => return Ok(CellPaint::default()),
                }
            }
            _ => None,
        };
        let Some(transform) = css_icon_transform(bounds, icon_transform)? else {
            return Ok(CellPaint::default());
        };
        let local = LogicalRect {
            x: 0.0,
            y: 0.0,
            width: bounds.width,
            height: bounds.height,
        };
        let (area, paint) = match source {
            crate::css::CssImageSource::Gradient(gradient) => (
                local,
                gradient.paint(local).map_err(StylePaintError::Gradient)?,
            ),
            crate::css::CssImageSource::Image(mut image) => {
                image.attach_services(&capture.image_services());
                match image.draw(local).map_err(StylePaintError::Gradient)? {
                    Some(ink) => (ink.area, ink.paint),
                    None => return Ok(CellPaint::default()),
                }
            }
            crate::css::CssImageSource::Url(_) => {
                let pixels = pixels.expect("resolved CSS icon URL pixels");
                let dimensions = pixels.dimensions();
                let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())?;
                (
                    local,
                    VectorPaint::Image(
                        VectorImagePaint::new(
                            pixels,
                            crop,
                            VectorTransform::scaling(
                                local.width / f64::from(dimensions.width()),
                                local.height / f64::from(dimensions.height()),
                            )
                            .map_err(StylePaintError::Transform)?,
                            VectorImageExtend::Transparent,
                            VectorImageFilter::Bilinear,
                            VectorImageInterpolation::EncodedSource,
                        )
                        .map_err(StylePaintError::Image)?,
                    ),
                )
            }
        };
        let fill = VectorPaintFill {
            path: rectangular_path(area, self.flatten)?,
            paint,
            rule: PathFillRule::NonZero,
        }
        .transformed(transform)
        .map_err(StylePaintError::Transform)?;
        let mut paint = CellPaint::default();
        paint.clipped_fills.push(match self.clip {
            Some(clip) => fill.with_clip(clip),
            None => fill.unclipped(),
        });
        Ok(paint)
    }
}

fn rectangular_path(
    bounds: LogicalRect,
    flatten: FlattenOptions,
) -> Result<Arc<FlattenedPath>, StylePaintError> {
    let mut commands = Vec::new();
    css_rectangle_commands([bounds.x, bounds.y, bounds.width, bounds.height], &mut commands)?;
    let path = PathSnapshot::from_commands(commands)
        .map_err(StylePaintError::Path)?
        .flatten(flatten)
        .map_err(StylePaintError::Path)?;
    Ok(Arc::new(path))
}

fn css_rectangle_commands(
    [x, y, w, h]: [f64; 4],
    commands: &mut Vec<PathCommand>,
) -> Result<(), StylePaintError> {
    for (index, [px, py]) in [[x, y], [x + w, y], [x + w, y + h], [x, y + h]]
        .into_iter()
        .enumerate()
    {
        let point = PathPoint::new(px, py).map_err(StylePaintError::Path)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    commands.push(PathCommand::Close);
    Ok(())
}

fn css_arrow_rotation(angle: f64) -> Result<f64, StylePaintError> {
    let quarter = (2.0 * angle / std::f64::consts::PI).round();
    if !quarter.is_finite() || quarter < f64::from(i32::MIN) || quarter > f64::from(i32::MAX) {
        return Err(StylePaintError::InvalidGeometry);
    }
    let direction = (quarter as i32) & (CSS_ARROW_DIRECTION_COUNT - 1);
    Ok(f64::from(direction) * std::f64::consts::FRAC_PI_2)
}

fn css_icon_transform(
    bounds: LogicalRect,
    icon_transform: &crate::css::CssIconTransform,
) -> Result<Option<VectorTransform>, StylePaintError> {
    let Some(icon_matrix) = icon_transform.matrix() else {
        return Ok(None);
    };
    let center = VectorTransform::translation(bounds.width / 2.0, bounds.height / 2.0)
        .map_err(StylePaintError::Transform)?;
    let mut origin = icon_matrix
        .then(center)
        .map_err(StylePaintError::Transform)?;
    origin = VectorTransform::translation(-bounds.width / 2.0, -bounds.height / 2.0)
        .and_then(|translation| translation.then(origin))
        .map_err(StylePaintError::Transform)?;
    origin
        .then(VectorTransform::translation(bounds.x, bounds.y).map_err(StylePaintError::Transform)?)
        .map(Some)
        .map_err(StylePaintError::Transform)
}

fn css_shaded(color: ProfiledColor, factor: f64) -> Result<ProfiledColor, StylePaintError> {
    let [r, g, b] = color.channels();
    ProfiledColor::new(
        [
            (r * factor).clamp(0.0, 1.0),
            (g * factor).clamp(0.0, 1.0),
            (b * factor).clamp(0.0, 1.0),
        ],
        color.alpha(),
        color.profile(),
    )
    .map_err(source)
}

pub(crate) fn builtin_option_dot(
    style: &CssComputedStyle,
    content: GdkRectangle,
) -> Option<(PixelRect, f64, RgbaPixel)> {
    let Some(crate::css::CssIconSource::Builtin { foreground, .. }) = style.icon_source else {
        return None;
    };
    if !style.icon_shadows.is_empty()
        || style.icon_transform.matrix() != Some(VectorTransform::IDENTITY)
    {
        return None;
    }
    if content.width <= 0 || content.height <= 0 {
        return None;
    }
    let w = f64::from(content.width);
    let h = f64::from(content.height);
    let (exterior, pad, interior) = css_indicator_metrics(w, h, 2);
    let ox = (-(1.0 + exterior as f64 - w) / 2.0) as i64 + pad;
    let oy = (-(1.0 + exterior as f64 - h) / 2.0) as i64 + pad;
    let side = u32::try_from(interior).ok()?;
    let rect = PixelRect::new(i64::from(content.x) + ox, i64::from(content.y) + oy, side, side).ok()?;
    let color = foreground.convert(RgbProfile::Srgb).color.to_pixel();
    Some((rect, interior as f64 * 0.5, color))
}

fn css_indicator_metrics(width: f64, height: f64, pad_scale: i64) -> (i64, i64, i64) {
    let mut exterior = width.min(height) as i64;
    if exterior % 2 == 0 {
        exterior -= 1;
    }
    let mut pad = 1 + 1.max(pad_scale * (exterior - 2) / CSS_INDICATOR_PAD_DIVISOR);
    let interior = 1.max(exterior - 2 * pad);
    if interior < CSS_INDICATOR_MINIMUM_INTERIOR {
        pad = 0.max((exterior - interior) / 2);
    }
    (exterior, pad, interior)
}

fn css_indicator_line(interior: i64) -> i64 {
    1.max((CSS_INDICATOR_LINE_BASE + interior * 2) / CSS_INDICATOR_LINE_DIVISOR)
}

fn push_builtin_fill(
    fills: &mut Vec<VectorPaintFill>,
    commands: Vec<PathCommand>,
    color: ProfiledColor,
    clip: Option<&FlattenedPath>,
    flatten: FlattenOptions,
) -> Result<(), StylePaintError> {
    if commands.is_empty() {
        return Ok(());
    }
    let mut path = PathSnapshot::from_commands(commands)
        .map_err(StylePaintError::Path)?
        .flatten(flatten)
        .map_err(StylePaintError::Path)?;
    if let Some(clip) = clip {
        path = path
            .intersected_fill(clip, PathFillRule::NonZero, PathFillRule::NonZero)
            .map_err(StylePaintError::Path)?;
    }
    if path.fill_edge_count() > 0 {
        fills.push(
            VectorFill {
                path: Arc::new(path),
                color,
                rule: PathFillRule::NonZero,
            }
            .into(),
        );
    }
    Ok(())
}

fn css_builtin_icon_ink(
    icon: CssBuiltinIcon,
    [width, height]: [f64; 2],
    [foreground, background]: [ProfiledColor; 2],
    flatten: FlattenOptions,
) -> Result<Vec<VectorPaintFill>, StylePaintError> {
    let mut fills = Vec::new();
    match icon {
        CssBuiltinIcon::None => {}
        CssBuiltinIcon::Check | CssBuiltinIcon::CheckInconsistent => {
            let inconsistent = icon == CssBuiltinIcon::CheckInconsistent;
            let (exterior, pad, interior) = css_indicator_metrics(width, height, 1);
            let origin = [
                (-(1 + exterior - width as i64) / 2 + pad) as f64,
                (-(1 + exterior - height as i64) / 2 + pad) as f64,
            ];
            if inconsistent {
                let line = css_indicator_line(interior);
                let mut cmds = Vec::new();
                css_rectangle_commands(
                    [
                        origin[0],
                        origin[1] + ((1 + interior - line) / 2) as f64,
                        interior as f64,
                        line as f64,
                    ],
                    &mut cmds,
                )?;
                push_builtin_fill(&mut fills, cmds, foreground, None, flatten)?;
            } else {
                let scale = interior as f64 / CSS_CHECK_MARK_UNITS;
                let point = |values: &[f64], index: usize| {
                    PathPoint::new(
                        origin[0] + values[index] * scale,
                        origin[1] + values[index + 1] * scale,
                    )
                    .map_err(StylePaintError::Path)
                };
                let mut cmds = Vec::new();
                for (index, values) in CSS_CHECK_MARK_PATH.iter().enumerate() {
                    cmds.push(if index == 0 {
                        PathCommand::Move(point(values, 0)?)
                    } else if values.len() == 2 {
                        PathCommand::Line(point(values, 0)?)
                    } else {
                        PathCommand::Cubic {
                            control_one: point(values, 0)?,
                            control_two: point(values, 2)?,
                            end: point(values, 4)?,
                        }
                    });
                }
                let mut clip_cmds = Vec::new();
                css_rectangle_commands(
                    [
                        origin[0],
                        origin[1],
                        CSS_CHECK_MARK_UNITS * scale,
                        CSS_CHECK_MARK_UNITS * scale,
                    ],
                    &mut clip_cmds,
                )?;
                let clip = PathSnapshot::from_commands(clip_cmds)
                    .map_err(StylePaintError::Path)?
                    .flatten(flatten)
                    .map_err(StylePaintError::Path)?;
                push_builtin_fill(&mut fills, cmds, foreground, Some(&clip), flatten)?;
            }
        }
        CssBuiltinIcon::Option | CssBuiltinIcon::OptionInconsistent => {
            let inconsistent = icon == CssBuiltinIcon::OptionInconsistent;
            let (exterior, pad, interior) = css_indicator_metrics(width, height, 2);
            let origin = [
                ((-(1.0 + exterior as f64 - width) / 2.0) as i64 + pad) as f64,
                ((-(1.0 + exterior as f64 - height) / 2.0) as i64 + pad) as f64,
            ];
            let interior_f = interior as f64;
            if inconsistent {
                let line = css_indicator_line(interior) as f64;
                let mut cmds = Vec::new();
                css_rectangle_commands(
                    [origin[0], origin[1] + (interior_f - line) / 2.0, interior_f, line],
                    &mut cmds,
                )?;
                push_builtin_fill(&mut fills, cmds, foreground, None, flatten)?;
            } else {
                let mut contour = Vec::new();
                RoundedBox::circle(origin[0], origin[1], interior_f).append(&mut contour);
                let cmds = contour_to_commands(&contour)?;
                push_builtin_fill(&mut fills, cmds, foreground, None, flatten)?;
            }
        }
        CssBuiltinIcon::Handle => {
            let lighter = css_shaded(background, LIGHTNESS_MULTIPLIER)?;
            let _darker = css_shaded(background, DARKNESS_MULTIPLIER)?;
            let mut cmds = Vec::new();
            let mut y = 0;
            while (y as f64) < height {
                let mut x = 0;
                while (x as f64) < width {
                    css_rectangle_commands([x as f64, y as f64, 1.0, 1.0], &mut cmds)?;
                    css_rectangle_commands([(x + 1) as f64, (y + 1) as f64, 1.0, 1.0], &mut cmds)?;
                    css_rectangle_commands(
                        [(x + CSS_HANDLE_DOT_OFFSET) as f64, (y + 1) as f64, 1.0, 1.0],
                        &mut cmds,
                    )?;
                    css_rectangle_commands(
                        [(x + CSS_HANDLE_DOT_OFFSET + 1) as f64, (y + 2) as f64, 1.0, 1.0],
                        &mut cmds,
                    )?;
                    x += CSS_HANDLE_COLUMN_STEP;
                }
                y += CSS_HANDLE_ROW_STEP;
            }
            push_builtin_fill(&mut fills, cmds, lighter, None, flatten)?;
        }
    }
    Ok(fills)
}

#[derive(Clone, Copy)]
struct IconRasterBounds {
    x: f64,
    y: f64,
    dimensions: PixelDimensions,
}

impl IconRasterBounds {
    fn new([left, top, right, bottom]: [f64; 4]) -> Result<Self, StylePaintError> {
        let x = left.floor();
        let y = top.floor();
        let width = right.ceil() - x;
        let height = bottom.ceil() - y;
        if [x, y, width, height].iter().any(|value| !value.is_finite())
            || width <= 0.0
            || height <= 0.0
            || width > f64::from(u32::MAX)
            || height > f64::from(u32::MAX)
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        let dimensions = PixelDimensions::new(width as u32, height as u32)?;
        Ok(Self { x, y, dimensions })
    }

    fn rectangle(self) -> LogicalRect {
        LogicalRect {
            x: self.x,
            y: self.y,
            width: f64::from(self.dimensions.width()),
            height: f64::from(self.dimensions.height()),
        }
    }
}

fn css_icon_pixel_fill(
    pixels: Arc<ImagePixels>,
    x: f64,
    y: f64,
    area: LogicalRect,
    flatten: FlattenOptions,
) -> Result<VectorPaintFill, StylePaintError> {
    let dimensions = pixels.dimensions();
    let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())?;
    let transform = VectorTransform::translation(x, y).map_err(StylePaintError::Transform)?;
    let image = VectorImagePaint::new(
        pixels,
        crop,
        transform,
        VectorImageExtend::Transparent,
        VectorImageFilter::Bilinear,
        VectorImageInterpolation::EncodedSource,
    )
    .map_err(StylePaintError::Image)?;
    Ok(VectorPaintFill {
        path: rectangular_path(area, flatten)?,
        paint: VectorPaint::Image(image),
        rule: PathFillRule::NonZero,
    })
}

fn paint_css_icon_shadows(
    original: CellPaint,
    shadows: crate::css::CssIconShadows,
    request: &CssIconPaintRequest,
) -> Result<CellPaint, StylePaintError> {
    if shadows.is_empty() || original.clipped_fills.is_empty() {
        return Ok(original);
    }
    let mut extent: Option<[f64; 4]> = None;
    for fill in &original.clipped_fills {
        let Some(bounds) = fill.fill.path.bounds() else {
            continue;
        };
        let [mut left, mut top, mut right, mut bottom] = [
            bounds.minimum().x(),
            bounds.minimum().y(),
            bounds.maximum().x(),
            bounds.maximum().y(),
        ];
        if let Some(clip) = fill.clip {
            let [x, y, end_x, end_y] = clip.bounds();
            left = left.max(x);
            top = top.max(y);
            right = right.min(end_x);
            bottom = bottom.min(end_y);
        }
        if left >= right || top >= bottom {
            continue;
        }
        extent = Some(match extent {
            None => [left, top, right, bottom],
            Some(old) => [
                old[0].min(left),
                old[1].min(top),
                old[2].max(right),
                old[3].max(bottom),
            ],
        });
    }
    let Some(extent) = extent else {
        return Ok(original);
    };
    let scale = request.device_scale;
    let ratio = f64::from(scale.numerator()) / f64::from(scale.denominator());
    let to_physical = VectorTransform::from_scale(scale);
    let to_logical = VectorTransform::from_scale(scale.inverse());
    let group = IconRasterBounds::new(extent.map(|edge| edge * ratio))?;
    let group_area = group.rectangle();
    let mut plans = Vec::new();
    for shadow in shadows.shadows() {
        if shadow.color.to_pixel().alpha == 0 {
            continue;
        }
        let needs_blur = shadow.blur_radius > 1.0;
        let kernel = AlphaBlurKernel::new(if needs_blur {
            shadow.blur_radius * ratio
        } else {
            0.0
        })
        .map_err(StylePaintError::AlphaMask)?;
        let padding = if needs_blur {
            f64::from(
                AlphaBlurKernel::new(shadow.blur_radius)
                    .map_err(StylePaintError::AlphaMask)?
                    .padding(),
            ) * ratio
        } else {
            0.0
        };
        let source_x = group.x + shadow.horizontal_offset * ratio;
        let source_y = group.y + shadow.vertical_offset * ratio;
        let bounds = IconRasterBounds::new([
            source_x - padding,
            source_y - padding,
            source_x + group_area.width + padding,
            source_y + group_area.height + padding,
        ])?;
        plans.push((bounds, source_x, source_y, kernel, shadow.color));
    }
    let profile = match &original.clipped_fills[0].fill.paint {
        VectorPaint::Solid(color) => color.profile(),
        VectorPaint::Image(image) => image.pixels().profile(),
        _ => RgbProfile::Srgb,
    };
    let group_transform = to_physical
        .then(VectorTransform::translation(-group.x, -group.y).map_err(StylePaintError::Transform)?)
        .map_err(StylePaintError::Transform)?;
    let mut fills = Vec::new();
    for fill in &original.clipped_fills {
        fills.push(
            fill.transformed(group_transform)
                .map_err(StylePaintError::Transform)?,
        );
    }
    let scene = VectorScene::prepare_clipped_paints(
        group.dimensions,
        RgbaPixel::TRANSPARENT,
        profile,
        VectorCoverage::FourSamples,
        &fills,
    )
    .map_err(StylePaintError::Vector)?;
    let surface = crate::vector_cpu::render_vector_cpu(&scene).map_err(StylePaintError::Render)?;
    let pixels = Arc::new(ImagePixels::new(surface, profile));
    let mut result = CellPaint::default();
    for (bounds, source_x, source_y, kernel, color) in plans {
        let area = LogicalRect {
            x: 0.0,
            y: 0.0,
            width: f64::from(bounds.dimensions.width()),
            height: f64::from(bounds.dimensions.height()),
        };
        let fill = css_icon_pixel_fill(
            pixels.clone(),
            source_x - bounds.x,
            source_y - bounds.y,
            area,
            request.flatten,
        )?;
        let scene = VectorScene::prepare_paints(
            bounds.dimensions,
            RgbaPixel::TRANSPARENT,
            profile,
            VectorCoverage::Center,
            &[fill],
        )
        .map_err(StylePaintError::Vector)?;
        let frame =
            crate::vector_cpu::render_vector_cpu(&scene).map_err(StylePaintError::Render)?;
        let mask = AlphaMask::from_surface(&frame).blurred(kernel, AlphaBlurAxes::Both);
        let surface = mask
            .colored(color.to_pixel())
            .map_err(StylePaintError::AlphaMask)?;
        let shadow = Arc::new(ImagePixels::new(surface, color.profile()));
        let fill = css_icon_pixel_fill(
            shadow,
            bounds.x,
            bounds.y,
            bounds.rectangle(),
            request.flatten,
        )?
        .transformed(to_logical)
        .map_err(StylePaintError::Transform)?;
        result.clipped_fills.push(match request.clip {
            Some(clip) => fill.with_clip(clip),
            None => fill.unclipped(),
        });
    }
    let fill = css_icon_pixel_fill(pixels, group.x, group.y, group_area, request.flatten)?
        .transformed(to_logical)
        .map_err(StylePaintError::Transform)?;
    result.clipped_fills.push(match request.clip {
        Some(clip) => fill.with_clip(clip),
        None => fill.unclipped(),
    });
    Ok(result)
}

/// CSS parts painted independently by the calendar, notebook and icon view.
#[derive(Clone, Copy)]
pub(crate) enum StylePrimitive {
    Background,
    Frame,
    Focus,
    AngleArrow,
}

pub(crate) struct StyleRenderRequest {
    pub context: crate::cell_renderer::CellRenderContext,
    bounds: PixelRect,
    pub clip: Option<VectorClipRect>,
    pub angle: f64,
}

impl StyleRenderRequest {
    pub fn new(context: crate::cell_renderer::CellRenderContext, bounds: PixelRect) -> Self {
        Self { context, bounds, clip: None, angle: 0.0 }
    }

    pub fn paint_default(
        &self,
        primitive: StylePrimitive,
        context: Option<&crate::style_context::StyleContext>,
    ) -> Result<CellPaint, StylePaintError> {
        let context = context.ok_or(StylePaintError::InvalidGeometry)?;
        let bounds = self.bounds;
        let mut painter = match self.clip {
            Some(clip) => CssBoxPainter::with_clip_rect(clip, self.context.flatten),
            None => CssBoxPainter::new(bounds, self.context.flatten)?,
        };
        let style = context.computed_for_state(self.context.state).map_err(source)?;
        match primitive {
            StylePrimitive::Background => painter.paint_box(&style, bounds, [0; 4])?,
            StylePrimitive::Frame => {
                let outer = RoundedBox::new(bounds, style.border_radii);
                let mut contour = Vec::new();
                outer.append(&mut contour);
                let gadget = CssGadget::new(style)?;
                painter.paint_border(&gadget.style, outer, contour, gadget.border_widths())?;
            }
            StylePrimitive::Focus => painter.paint_outline(&style, bounds)?,
            StylePrimitive::AngleArrow => {
                let request = CssIconPaintRequest {
                    bounds: LogicalRect {
                        x: bounds.x() as f64,
                        y: bounds.y() as f64,
                        width: bounds.width().into(),
                        height: bounds.height().into(),
                    },
                    clip: self.clip,
                    device_scale: self.context.widget.get_scale_factor().map_err(source)?,
                    flatten: self.context.flatten,
                    image_resources: None,
                    image_decode_options: Default::default(),
                };
                return request.paint_arrow_indicator(&context.capture().map_err(source)?, self.angle);
            }
        }
        Ok(CellPaint { clipped_fills: painter.into_fills() })
    }
}
