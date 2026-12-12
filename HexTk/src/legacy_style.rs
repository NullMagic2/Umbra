//! Module: hex_toolkit.legacy_style
//! Purpose: Dispatch legacy style and theming paint operations to owned Rust geometry.
//! Created: 2026-10-27
//! Architecture: Style contexts supply CSS and typed state values; render requests retain font,
//! image, clip and geometry inputs, classes can replace primitive painters, and owned vector
//! output feeds the CPU or Vulkan renderer. No native theme, Cairo context or global engine.
//! Provenance: GTK3.24.52 gtkstyle.c, gtkthemingengine.c, gtkrender.c, gtkrendericon.c and
//! gtkstylecontext.c cursor drawing, GTK contributors, LGPL-2.0-or-later. Chevrons follow
//! gtkcssimagebuiltin.c, copyright 2012 Red Hat Inc., Benjamin Otte, LGPL-2.1-or-later;
//! see the reference notice.

use crate::cell_renderer::{CellPaint, CellRenderContext};
use crate::color::ProfiledColor;
use crate::css::{
    CSS_BORDER_IMAGE_AXES, CssBorderRadii, CssBorderStyle, CssOutline, Side as CssSide,
};
use crate::geometry::{LogicalRect, PixelRect};
use crate::image::{Image, ImagePixels};
use crate::signal::{HandlerId, Signal};
use crate::style_context::{
    LegacyStyleState, StyleContext, StyleContextError, StyleDirection, StyleJunctionSides,
};
use crate::style_values::{StyleProperties, StylePropertyRegistry, StyleValue};
use crate::vector_path::{FlattenedPath, PathCommand, PathFillRule, PathPoint, PathSnapshot};
use crate::vector_render::{VectorClipRect, VectorFill};
use crate::vector_stroke::{StrokeCap, StrokeDash, StrokeGeometry, StrokeJoin, StrokeOptions};
use crate::widget_layout::{Border, WidgetLayoutDirection};
use crate::widget_paint::{WidgetIndicatorKind, WidgetPaint, WidgetPaintSnapshot};
use crate::widget_path::{WidgetPath, WidgetPathRegionFlags, WidgetPathState};
use std::cell::{Cell, RefCell};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

const CSS_BORDER_MINIMUM_VISIBLE_WIDTH: f64 = 1.0 / 1024.0;
const CSS_BORDER_SIDES: usize = 4;
const CSS_BORDER_IMAGE_PARTS: usize = 3;
const CSS_BORDER_IMAGE_CENTER: usize = 1;
const CSS_BORDER_DOUBLE_BANDS: f64 = 3.0;
const CSS_BORDER_SHADE_FACTOR: f64 = 1.8;
const CSS_BORDER_DASH_GAP_RATIO: f64 = 2.0;
const CSS_BORDER_DASH_PERIOD: f64 = 1.0 + CSS_BORDER_DASH_GAP_RATIO;
const CSS_BORDER_FALLBACK_DOT_SPACING: f64 = 2.0;
const CSS_ARROW_DIRECTION_COUNT: i32 = 4;
const CSS_ICON_CLIP_ALIGNMENT: i64 = 2;
const CSS_GADGET_BORDER_PIXEL: f64 = 1.0;
const CSS_ARROW_STROKE_DIVISOR: f64 = 3.0;
const CSS_ARROW_CHEVRON_BASE: f64 = 0.25;
const DEFAULT_FOCUS_DASH: [f64; 2] = [1.0, 1.0];
const DEFAULT_HANDLE_DOTS: u32 = 3;
const DEFAULT_HANDLE_STEP: u32 = 3;
const DEFAULT_GRIP_LINES: u32 = 3;
const DEFAULT_GRIP_STEP: u32 = 4;
const LEGACY_LIGHTNESS_MULTIPLIER: f64 = 1.3;
const LEGACY_DARKNESS_MULTIPLIER: f64 = 0.7;
const LEGACY_CAIRO_LINE_WIDTH: f64 = 2.0;
const LEGACY_CAIRO_TOLERANCE: f64 = 0.1;
const LEGACY_STROKE_PIXEL_CENTER: f64 = 0.5;
const LEGACY_DIAMOND_INNER_INSET: i64 = 2;
const LEGACY_DIAMOND_MIDDLE_INSET: i64 = 1;
const LEGACY_TAB_INDICATOR_WIDTH: i64 = 7;
const LEGACY_TAB_ARROW_SPACE: i64 = 4;
const LEGACY_TAB_EMBOSS_OFFSET: f64 = 1.0;
const LEGACY_STYLE_COLOR_STATES: usize = 5;
const LEGACY_STYLE_COLOR_FLAGS: [WidgetPathState; LEGACY_STYLE_COLOR_STATES] = [
    WidgetPathState::NORMAL,
    WidgetPathState::ACTIVE,
    WidgetPathState::PRELIGHT,
    WidgetPathState::SELECTED,
    WidgetPathState::INSENSITIVE,
];
const LEGACY_BACKGROUND_DEFAULTS: [[u16; 3]; LEGACY_STYLE_COLOR_STATES] = [
    [0xdcdc, 0xdada, 0xd5d5],
    [0xc4c4, 0xc2c2, 0xbdbd],
    [0xeeee, 0xebeb, 0xe7e7],
    [0x4b4b, 0x6969, 0x8383],
    [0xdcdc, 0xdada, 0xd5d5],
];
const LEGACY_FOREGROUND_DEFAULTS: [[u16; 3]; LEGACY_STYLE_COLOR_STATES] =
    [[0; 3], [0; 3], [0; 3], [u16::MAX; 3], [0x7530; 3]];
// gtk_style_init: text follows fg except active/selected white; base is white except these.
const LEGACY_TEXT_DEFAULTS: [[u16; 3]; LEGACY_STYLE_COLOR_STATES] =
    [[0; 3], [u16::MAX; 3], [0; 3], [u16::MAX; 3], [0x7530; 3]];
const LEGACY_BASE_DEFAULTS: [[u16; 3]; LEGACY_STYLE_COLOR_STATES] = [
    [u16::MAX; 3],
    [0x9494, 0xa1a1, 0xadad],
    [u16::MAX; 3],
    [0x4b4b, 0x6969, 0x8383],
    [0xeeee, 0xebeb, 0xe7e7],
];
const LEGACY_DEFAULT_FONT: &str = "Sans 10";
const LEGACY_DEFAULT_THICKNESS: i32 = 2;
const LEGACY_WIDGET_TYPE: &str = "GtkWidget";
const LEGACY_COLOR_MIN_ALPHA: f64 = 0.01;
const LEGACY_STYLE_ENTRY_CLASS: &str = "entry";
const LEGACY_STYLE_FALLBACK_CLASS: &str = "gtkstyle-fallback";

// Builtin image geometry follows gtkcssimagebuiltin.c; shadows blur only above one pixel.
const CSS_SHADOW_BLUR_THRESHOLD: f64 = 1.0;
const CSS_INDICATOR_PAD_DIVISOR: i64 = 9;
const CSS_INDICATOR_MINIMUM_INTERIOR: i64 = 7;
const CSS_INDICATOR_LINE_BASE: i64 = 3;
const CSS_INDICATOR_LINE_DIVISOR: i64 = 7;
const CSS_CHECK_MARK_UNITS: f64 = 7.0;
const CSS_CHECK_MARK_PATH: [&[f64]; 8] = [
    &[7.0, 0.0],
    &[7.5, 1.0],
    &[5.3, 2.0, 4.3, 4.0, 3.5, 7.0],
    &[3.0, 5.7, 1.3, 4.7, 0.0, 4.7],
    &[0.2, 3.5],
    &[1.1, 3.5, 2.3, 4.3, 3.0, 5.0],
    &[1.0, 3.9, 2.4, 4.1, 3.2, 4.9],
    &[3.5, 3.1, 5.2, 2.0, 7.0, 0.0],
];
const CSS_EXPANDER_LINE_WIDTH: i64 = 1;
const CSS_EXPANDER_MINIMUM_DIAMETER: f64 = 3.0;
const CSS_EXPANDER_OVERSHOOT_ANGLE: f64 = std::f64::consts::PI / 8.0;
const CSS_BUILTIN_LINE_WIDTH: f64 = 1.0;
const CSS_GRIP_STEP: i64 = 3;
const CSS_DOT_SMALL: i64 = 2;
const CSS_DOT_LARGE: i64 = 3;
const CSS_PANE_DOT_SPAN: i64 = 15;
const CSS_PANE_DOT_STEP: i64 = 5;
const CSS_HANDLE_ROW_STEP: i64 = 3;
const CSS_HANDLE_COLUMN_STEP: i64 = 6;
const CSS_HANDLE_DOT_OFFSET: i64 = 3;
const LEGACY_EXPANDER_DEFAULT_SIZE: i32 = 12;
const LEGACY_EXPANDER_SIZE_PROPERTY: &str = "expander-size";
const CSS_STYLE_CLASS_GRIP: &str = "grip";
const CSS_STYLE_CLASS_PANE_SEPARATOR: &str = "pane-separator";
const CSS_STYLE_CLASS_EXPANDER: &str = "expander";
const CSS_STYLE_CLASS_HORIZONTAL: &str = "horizontal";

#[derive(Debug)]
pub enum StylePaintError {
    Context(StyleContextError),
    Image(crate::vector_render::VectorImageError),
    Transform(crate::vector_transform::VectorTransformError),
    Geometry(crate::geometry::GeometryError),
    Path(crate::vector_path::PathError),
    Stroke(crate::vector_stroke::StrokeError),
    AlphaMask(crate::surface::AlphaMaskError),
    Gradient(crate::css::CssGradientPaintError),
    Vector(crate::vector_render::VectorRenderError),
    Render(crate::renderer::RenderError),
    Text(crate::text_layout::TextClipError),
    ImageLoad(crate::image::ImageError),
    ImageDiagnostic {
        load: Box<StylePaintError>,
        diagnostic: StyleContextError,
    },
    ImageLocation(Box<crate::file_chooser::FileChooserError>),
    Icon(Box<crate::icon_set::IconRenderError>),
    Window(Box<crate::gdk_window::GdkWindowError>),
    InvalidGeometry,
    Source(String),
    Unsupported(&'static str),
}

impl std::fmt::Display for StylePaintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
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
            Self::Text(error) => Some(error),
            Self::ImageLoad(error) => Some(error),
            Self::ImageDiagnostic { load, .. } => Some(load.as_ref()),
            Self::ImageLocation(error) => Some(error.as_ref()),
            Self::Icon(error) => Some(error.as_ref()),
            Self::Window(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<StyleContextError> for StylePaintError {
    fn from(value: StyleContextError) -> Self {
        Self::Context(value)
    }
}

fn source(error: impl std::fmt::Display) -> StylePaintError {
    StylePaintError::Source(error.to_string())
}

fn legacy_rgb16_color(color: [u16; 3], alpha: f64) -> Result<ProfiledColor, StylePaintError> {
    ProfiledColor::new(
        color.map(|channel| f64::from(channel) / f64::from(u16::MAX)),
        alpha,
        crate::color::RgbProfile::Srgb,
    )
    .map_err(source)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StyleSide {
    Top,
    Right,
    Bottom,
    Left,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct StyleFrameGap {
    pub side: StyleSide,
    pub start: f64,
    pub end: f64,
}

/// GtkExpanderStyle for legacy expander painting; only Expanded changes the drawn state.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LegacyExpanderStyle {
    #[default]
    Collapsed,
    SemiCollapsed,
    SemiExpanded,
    Expanded,
}

/// GdkWindowEdge for legacy resize grips; the edge selects the grip junction sides.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum LegacyWindowEdge {
    NorthWest,
    North,
    NorthEast,
    West,
    East,
    SouthWest,
    South,
    #[default]
    SouthEast,
}

impl LegacyWindowEdge {
    fn junction_sides(self) -> StyleJunctionSides {
        match self {
            Self::NorthWest => StyleJunctionSides::TOP_LEFT,
            Self::North => StyleJunctionSides::TOP,
            Self::NorthEast => StyleJunctionSides::TOP_RIGHT,
            Self::West => StyleJunctionSides::LEFT,
            Self::East => StyleJunctionSides::RIGHT,
            Self::SouthWest => StyleJunctionSides::BOTTOM_LEFT,
            Self::South => StyleJunctionSides::BOTTOM,
            Self::SouthEast => StyleJunctionSides::BOTTOM_RIGHT,
        }
    }
}

// Builtin CSS image types drawn by check, option, expander, handle and activity rendering.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CssBuiltinIcon {
    None,
    Check,
    CheckInconsistent,
    Option,
    OptionInconsistent,
    Expander {
        horizontal: bool,
        rtl: bool,
        expanded: bool,
    },
    Grip(CssGrip),
    PaneSeparator,
    Handle,
    Spinner,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CssGrip {
    TopLeft,
    Top,
    TopRight,
    Right,
    BottomRight,
    Bottom,
    BottomLeft,
    Left,
}

impl CssGrip {
    // Full corner masks win in source order, then any bit of a side; empty selects bottom-right.
    fn from_junction(sides: StyleJunctionSides) -> Self {
        let any = |side: StyleJunctionSides| sides.bits() & side.bits() != 0;
        if sides.contains(StyleJunctionSides::BOTTOM_RIGHT) {
            Self::BottomRight
        } else if sides.contains(StyleJunctionSides::TOP_RIGHT) {
            Self::TopRight
        } else if sides.contains(StyleJunctionSides::BOTTOM_LEFT) {
            Self::BottomLeft
        } else if sides.contains(StyleJunctionSides::TOP_LEFT) {
            Self::TopLeft
        } else if any(StyleJunctionSides::RIGHT) {
            Self::Right
        } else if any(StyleJunctionSides::BOTTOM) {
            Self::Bottom
        } else if any(StyleJunctionSides::TOP) {
            Self::Top
        } else if any(StyleJunctionSides::LEFT) {
            Self::Left
        } else {
            Self::BottomRight
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StylePrimitive {
    Arrow,
    AngleArrow,
    Box,
    BoxGap,
    Check,
    Diamond,
    Expander,
    Extension,
    FlatBox,
    Focus,
    Handle,
    Hline,
    Layout,
    Option,
    ResizeGrip,
    Shadow,
    ShadowGap,
    Slider,
    Spinner,
    Tab,
    Vline,
    Background,
    Frame,
    FrameGap,
    Line,
    Icon,
}

// Font-independent CSS icon painting shared by arrow primitives and builtin-icon gadgets;
// a gadget without a builtin glyph still honors custom images, transforms and shadows.
pub(crate) struct CssIconPaintRequest {
    pub(crate) bounds: LogicalRect,
    pub(crate) clip: Option<VectorClipRect>,
    pub(crate) device_scale: crate::scaling::ScaleFactor,
    pub(crate) flatten: crate::vector_path::FlattenOptions,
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

    /// Check or option builtin-icon gadget ink for a captured indicator node (menu indicators);
    /// custom image sources take the generic path; transform and icon shadows apply.
    pub(crate) fn paint_toggle_indicator(
        &self,
        capture: &crate::style_context::StyleCapture,
        radio: bool,
        checked: bool,
        inconsistent: bool,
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
        let icon = match (radio, inconsistent, checked) {
            (false, true, _) => CssBuiltinIcon::CheckInconsistent,
            (false, false, true) => CssBuiltinIcon::Check,
            (true, true, _) => CssBuiltinIcon::OptionInconsistent,
            (true, false, true) => CssBuiltinIcon::Option,
            (_, false, false) => CssBuiltinIcon::None,
        };
        let mut paint = CellPaint::default();
        for fill in css_builtin_icon_ink(
            icon,
            [bounds.width, bounds.height],
            [foreground, background],
            self.flatten,
            LEGACY_CAIRO_TOLERANCE,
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

    /// GTK_CSS_IMAGE_BUILTIN_HANDLE ink, the icon gtk_render_handle draws over its box for a
    /// captured node; custom image sources take the generic path; transform and shadows apply.
    pub(crate) fn paint_handle_icon(
        &self,
        capture: &crate::style_context::StyleCapture,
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
            CssBuiltinIcon::Handle,
            [bounds.width, bounds.height],
            [foreground, background],
            self.flatten,
            LEGACY_CAIRO_TOLERANCE,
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

    /// GTK_CSS_IMAGE_BUILTIN_ARROW ink of a captured arrow gadget turned by angle radians from
    /// up: a round-capped chevron stroke; custom image sources take the generic path.
    pub(crate) fn paint_arrow_indicator(
        &self,
        capture: &crate::style_context::StyleCapture,
        angle: f64,
    ) -> Result<CellPaint, StylePaintError> {
        use crate::vector_transform::VectorTransform;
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
            arc_tolerance: LEGACY_CAIRO_TOLERANCE,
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
                        // Publish the empty cache entry before callbacks so recursive
                        // painting observes no ink without reporting the failure twice.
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
        use crate::vector_render::{
            VectorImageExtend, VectorImageFilter, VectorImageInterpolation, VectorImagePaint,
            VectorPaint, VectorPaintFill,
        };
        use crate::vector_transform::VectorTransform;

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
                let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())
                    .map_err(StylePaintError::Geometry)?;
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

/// The namespace CSS resource images decode from: the caller's, else the thread's registered
/// resources (which include the builtin libgtk resources).
pub(crate) fn css_image_namespace(
    resources: Option<&crate::image::ImageResourceNamespace>,
) -> crate::image::ImageResourceNamespace {
    resources
        .cloned()
        .unwrap_or_else(|| crate::resource_registry::ResourceRegistry::get_default().namespace())
}

/// Decode a CSS url() image from its resource path or file.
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

/// Encoded bytes of a CSS url() image under the decode byte limit, for loaders that render
/// the source themselves (symbolic SVG recoloring).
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

enum CssImageLocation {
    Resource(String),
    File(crate::file_chooser::FileLocation),
}

// Resource URLs (or relative URLs of a resource document) name a resource path; file URLs and
// paths resolve against the document base, where a base ending in a slash is the directory.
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

/// Pixels of a CSS url() through the declaring sheet's cache; a failed load is cached as None
/// (GTK's invalid image) and the error returned once.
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

#[derive(Clone)]
pub struct StyleRenderRequest {
    pub context: CellRenderContext,
    /// Destination logical-to-physical scale for intermediate icon masks; callers supply the actual
    /// target scale (offscreen included), not the monitor scale. Default is unity.
    pub device_scale: crate::scaling::ScaleFactor,
    pub bounds: PixelRect,
    /// Fractional CSS primitive geometry for focus, frames and angle arrows. Other default
    /// primitives explicitly refuse it rather than snapping it.
    pub logical_bounds: Option<LogicalRect>,
    pub clip: Option<VectorClipRect>,
    pub arrow: crate::misc::ArrowType,
    pub angle: f64,
    pub gap: Option<StyleFrameGap>,
    pub text: Option<String>,
    pub text_services: Option<crate::cell_renderer::CellTextServices>,
    /// Resolved icon pixels or a border-image surface for frames, combined with computed longhands;
    /// absent input uses a computed gradient or captured CSS URL source.
    pub image: Option<Arc<ImagePixels>>,
    /// Optional complete resolved override, taking precedence over image and CSS.
    /// Numerical values share their definitions with the CSS cascade.
    pub border_image: Option<StyleBorderImage>,
    /// Optional namespace for CSS resource URLs; clones share cached results, a new identity
    /// separates services. Unmarked legacy RGB is tagged sRGB unless None keeps the refusal.
    pub image_resources: Option<crate::image::ImageResourceNamespace>,
    pub image_decode_options: crate::png::PngDecodeOptions,
    pub line: Option<[[f64; 2]; 2]>,
    pub horizontal: bool,
    pub filled: bool,
    pub frame: u32,
    pub shadow: crate::frame::FrameShadowType,
    pub legacy_state: LegacyStyleState,
    /// Optional source widget and detail for legacy arrow/focus dispatch. A missing
    /// widget selects the LegacyStyle context; detail mutates only a saved node.
    pub legacy_widget: Option<crate::widget::WidgetState>,
    pub legacy_detail: Option<String>,
    pub stroke: StrokeOptions,
    /// Optional signed geometry for legacy arrow/diamond/tab/spinner calls. Arrow,
    /// tab and spinner preserve negative extents; other painters use bounds.
    pub legacy_bounds: Option<crate::geometry::GdkRectangle>,
    /// Legacy expander state; the expander origin is its center and its size a style property.
    pub expander_style: LegacyExpanderStyle,
    /// Window edge whose junction sides select the legacy resize grip.
    pub edge: LegacyWindowEdge,
    /// The PangoLayout argument of render_layout and paint_layout; when present the Layout
    /// primitive draws it instead of text in bounds.
    pub layout: Option<StyleLayout>,
}

/// A retained layout drawn as pango_cairo_show_layout at the point (x, y): layout coordinates
/// are offset by (x, y) and its own width, wrap and alignment options are kept.
#[derive(Clone)]
pub struct StyleLayout {
    pub layout: crate::widget::WidgetTextLayout,
    pub x: f64,
    pub y: f64,
}

/// Source 16-bit legacy bevel colors. Context changes regenerate the palette
/// from its retained background; explicit overrides last until that refresh.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LegacyBevelColors {
    pub background: [u16; 3],
    pub light: [u16; 3],
    pub dark: [u16; 3],
    pub black: [u16; 3],
}

impl LegacyBevelColors {
    pub fn from_background(background: [u16; 3]) -> Self {
        let [red, green, blue] = background.map(|channel| f64::from(channel) / f64::from(u16::MAX));
        let color = crate::color::GdkRgba::new(red, green, blue, 1.0);
        let shade = |factor| {
            let color = crate::style_values::shade(color, factor);
            [color.red, color.green, color.blue]
                .map(|channel| (channel * f64::from(u16::MAX)).trunc() as u16)
        };
        Self {
            background,
            light: shade(LEGACY_LIGHTNESS_MULTIPLIER),
            dark: shade(LEGACY_DARKNESS_MULTIPLIER),
            black: [0; 3],
        }
    }
}

pub use crate::css::{
    CssBorderImageRepeat as StyleBorderImageRepeat, CssBorderImageSlice as StyleBorderImageSlice,
    CssBorderImageWidth as StyleBorderImageWidth,
};

/// One resolved immutable image surface with border-image values (top/right/bottom/left arrays);
/// callers may override or combine request pixels with computed longhands. Center is omitted.
#[derive(Clone, Debug)]
pub struct StyleBorderImage {
    image: Arc<ImagePixels>,
    slices: [StyleBorderImageSlice; CSS_BORDER_SIDES],
    widths: [StyleBorderImageWidth; CSS_BORDER_SIDES],
    repeat: [StyleBorderImageRepeat; CSS_BORDER_IMAGE_AXES],
}

impl StyleBorderImage {
    fn from_css(
        image: Arc<ImagePixels>,
        values: crate::css::CssBorderImageValues,
    ) -> Result<Self, StylePaintError> {
        Self::new(image, values.slices, values.widths, values.repeat)
    }

    pub fn new(
        image: Arc<ImagePixels>,
        slices: [StyleBorderImageSlice; CSS_BORDER_SIDES],
        widths: [StyleBorderImageWidth; CSS_BORDER_SIDES],
        repeat: [StyleBorderImageRepeat; CSS_BORDER_IMAGE_AXES],
    ) -> Result<Self, StylePaintError> {
        if slices
            .into_iter()
            .map(StyleBorderImageSlice::value)
            .chain(widths.into_iter().map(StyleBorderImageWidth::value))
            .any(|value| {
                !value.is_finite() || value < 0.0 || value > f64::from(crate::css::MAX_CSS_LENGTH)
            })
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        Ok(Self {
            image,
            slices,
            widths,
            repeat,
        })
    }

    pub fn image(&self) -> &Arc<ImagePixels> {
        &self.image
    }

    pub const fn slices(&self) -> [StyleBorderImageSlice; CSS_BORDER_SIDES] {
        self.slices
    }

    pub const fn widths(&self) -> [StyleBorderImageWidth; CSS_BORDER_SIDES] {
        self.widths
    }

    pub const fn repeat(&self) -> [StyleBorderImageRepeat; CSS_BORDER_IMAGE_AXES] {
        self.repeat
    }

    fn paint(
        &self,
        request: &StyleRenderRequest,
        bounds: LogicalRect,
        border: [f64; CSS_BORDER_SIDES],
    ) -> Result<CellPaint, StylePaintError> {
        let source_size = self.image.dimensions();
        let horizontal = BorderImageSourcePart::axis(
            source_size.width(),
            self.slices[CssSide::Left.index()].pixels(source_size.width()),
            self.slices[CssSide::Right.index()].pixels(source_size.width()),
        );
        let vertical = BorderImageSourcePart::axis(
            source_size.height(),
            self.slices[CssSide::Top.index()].pixels(source_size.height()),
            self.slices[CssSide::Bottom.index()].pixels(source_size.height()),
        );
        let target_x = BorderImageTargetPart::axis(
            bounds.x,
            bounds.width,
            self.widths[CssSide::Left.index()].resolve(bounds.width, border[CssSide::Left.index()]),
            self.widths[CssSide::Right.index()]
                .resolve(bounds.width, border[CssSide::Right.index()]),
        )?;
        let target_y = BorderImageTargetPart::axis(
            bounds.y,
            bounds.height,
            self.widths[CssSide::Top.index()].resolve(bounds.height, border[CssSide::Top.index()]),
            self.widths[CssSide::Bottom.index()]
                .resolve(bounds.height, border[CssSide::Bottom.index()]),
        )?;
        let mut paint = CellPaint::default();
        for v in 0..CSS_BORDER_IMAGE_PARTS {
            for h in 0..CSS_BORDER_IMAGE_PARTS {
                if (v == CSS_BORDER_IMAGE_CENTER && h == CSS_BORDER_IMAGE_CENTER)
                    || horizontal[h].length == 0
                    || vertical[v].length == 0
                    || target_x[h].length <= 0.0
                    || target_y[v].length <= 0.0
                {
                    continue;
                }
                let crop = PixelRect::new(
                    i64::from(horizontal[h].offset),
                    i64::from(vertical[v].offset),
                    horizontal[h].length,
                    vertical[v].length,
                )
                .map_err(source)?;
                let repeat = [
                    if h == CSS_BORDER_IMAGE_CENTER {
                        self.repeat[0]
                    } else {
                        StyleBorderImageRepeat::Stretch
                    },
                    if v == CSS_BORDER_IMAGE_CENTER {
                        self.repeat[1]
                    } else {
                        StyleBorderImageRepeat::Stretch
                    },
                ];
                self.paint_slice(
                    &mut paint,
                    request,
                    crop,
                    LogicalRect {
                        x: target_x[h].offset,
                        y: target_y[v].offset,
                        width: target_x[h].length,
                        height: target_y[v].length,
                    },
                    repeat,
                )?;
            }
        }
        Ok(paint)
    }

    fn paint_slice(
        &self,
        paint: &mut CellPaint,
        request: &StyleRenderRequest,
        crop: PixelRect,
        mut area: LogicalRect,
        repeat: [StyleBorderImageRepeat; CSS_BORDER_IMAGE_AXES],
    ) -> Result<(), StylePaintError> {
        use crate::vector_render::{
            VectorImageExtend, VectorImageFilter, VectorImageInterpolation, VectorImagePaint,
            VectorPaint, VectorPaintFill,
        };
        use crate::vector_transform::VectorTransform;

        let source_width = f64::from(crop.width());
        let source_height = f64::from(crop.height());
        let mut scale = [area.width / source_width, area.height / source_height];
        let mut step = [area.width, area.height];
        let mut extend = VectorImageExtend::Pad;
        match repeat[0] {
            StyleBorderImageRepeat::Stretch => {}
            StyleBorderImageRepeat::Repeat => {
                extend = VectorImageExtend::Repeat;
                scale[0] = scale[1];
            }
            StyleBorderImageRepeat::Round => {
                extend = VectorImageExtend::Repeat;
                scale[0] = area.width
                    / (source_width * (area.width / (source_width * scale[1])).round().max(1.0));
            }
            StyleBorderImageRepeat::Space => {
                extend = VectorImageExtend::Transparent;
                scale[0] = scale[1];
                step[0] = scale[0] * source_width;
                let count = (area.width / step[0]).floor();
                let gap = (area.width - count * step[0]) / (count + 1.0);
                step[0] += gap;
                area.x += gap;
                area.width -= 2.0 * gap;
            }
        }
        match repeat[1] {
            StyleBorderImageRepeat::Stretch => {}
            StyleBorderImageRepeat::Repeat => {
                extend = VectorImageExtend::Repeat;
                scale[1] = scale[0];
            }
            StyleBorderImageRepeat::Round => {
                extend = VectorImageExtend::Repeat;
                scale[1] = area.height
                    / (source_height * (area.height / (source_height * scale[0])).round().max(1.0));
            }
            StyleBorderImageRepeat::Space => {
                extend = VectorImageExtend::Transparent;
                scale[1] = scale[0];
                step[1] = scale[1] * source_height;
                let count = (area.height / step[1]).floor();
                let gap = (area.height - count * step[1]) / (count + 1.0);
                step[1] += gap;
                area.y += gap;
                area.height -= 2.0 * gap;
            }
        }
        if [area.x, area.y, area.width, area.height]
            .into_iter()
            .chain(scale)
            .chain(step)
            .any(|value| !value.is_finite())
            || scale.into_iter().chain(step).any(|value| value <= 0.0)
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        if area.width <= 0.0 || area.height <= 0.0 {
            return Ok(());
        }
        let offset = [
            if repeat[0] == StyleBorderImageRepeat::Repeat {
                area.width / 2.0 - scale[0] * source_width / 2.0
            } else {
                0.0
            },
            if repeat[1] == StyleBorderImageRepeat::Repeat {
                area.height / 2.0 - scale[1] * source_height / 2.0
            } else {
                0.0
            },
        ];
        let mut y = 0.0;
        while y < area.height {
            let mut x = 0.0;
            while x < area.width {
                let origin = [area.x + x, area.y + y];
                let image_to_path = VectorTransform::scaling(scale[0], scale[1])
                    .map_err(StylePaintError::Transform)?
                    .then(
                        VectorTransform::translation(origin[0] + offset[0], origin[1] + offset[1])
                            .map_err(StylePaintError::Transform)?,
                    )
                    .map_err(StylePaintError::Transform)?;
                let image = VectorImagePaint::new(
                    self.image.clone(),
                    crop,
                    image_to_path,
                    extend,
                    VectorImageFilter::Bilinear,
                    VectorImageInterpolation::EncodedSource,
                )
                .map_err(StylePaintError::Image)?;
                let path = rectangular_path(
                    LogicalRect {
                        x: origin[0],
                        y: origin[1],
                        width: step[0],
                        height: step[1],
                    },
                    request.context.flatten,
                )?;
                let fill = VectorPaintFill {
                    path,
                    paint: VectorPaint::Image(image),
                    rule: PathFillRule::NonZero,
                };
                paint.clipped_fills.push(match request.clip {
                    Some(clip) => fill.with_clip(clip),
                    None => fill.unclipped(),
                });
                let next = x + step[0];
                if next <= x {
                    return Err(StylePaintError::InvalidGeometry);
                }
                x = next;
            }
            let next = y + step[1];
            if next <= y {
                return Err(StylePaintError::InvalidGeometry);
            }
            y = next;
        }
        Ok(())
    }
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
            _ => {
                components.push(component);
            }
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

// Border-image sources raster at their concrete size with the border box as the default size,
// truncated to whole pixels; the raster is an owned source and clipping applies after.
fn border_image_pixels(
    image: &crate::css::CssImage,
    bounds: LogicalRect,
) -> Result<Option<Arc<ImagePixels>>, StylePaintError> {
    let [width, height] = image.concrete_size([0.0, 0.0], [bounds.width, bounds.height]);
    let (width, height) = (width.trunc(), height.trunc());
    if !(width >= 1.0 && height >= 1.0) {
        return Ok(None);
    }
    let rect = LogicalRect {
        x: 0.0,
        y: 0.0,
        width,
        height,
    };
    image
        .rasterize(width as u32, height as u32, rect)
        .map_err(StylePaintError::Gradient)
}

fn rectangular_path(
    bounds: LogicalRect,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<Arc<FlattenedPath>, StylePaintError> {
    let mut commands = Vec::new();
    for (index, [x, y]) in [
        [bounds.x, bounds.y],
        [bounds.x + bounds.width, bounds.y],
        [bounds.x + bounds.width, bounds.y + bounds.height],
        [bounds.x, bounds.y + bounds.height],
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
    commands.push(PathCommand::Close);
    let path = PathSnapshot::from_commands(commands)
        .map_err(StylePaintError::Path)?
        .flatten(flatten)
        .map_err(StylePaintError::Path)?;
    Ok(Arc::new(path))
}

fn css_arrow_rotation(angle: f64) -> Result<f64, StylePaintError> {
    // The source rounds before its signed-int conversion and low-bit mask.
    // Out-of-range/nonfinite C conversion has no defined direction to reproduce.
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
) -> Result<Option<crate::vector_transform::VectorTransform>, StylePaintError> {
    use crate::vector_transform::VectorTransform;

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

// CSS gadgets round positive subpixel border widths up to one pixel and others down, then add
// padding and the signed margin, independent of whether the border can currently be painted.
pub(crate) fn css_gadget_insets(
    style: crate::css::CssComputedStyle,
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
    style: crate::css::CssComputedStyle,
    allocation: crate::geometry::GdkRectangle,
) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
    let insets = css_gadget_insets(style)?;
    let convert = |value: i64| i32::try_from(value).map_err(|_| StylePaintError::InvalidGeometry);
    Ok(crate::geometry::GdkRectangle {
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

fn css_outward_clip(bounds: LogicalRect) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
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
    Ok(crate::geometry::GdkRectangle {
        x: values[0] as i32,
        y: values[1] as i32,
        width: stored[2] as i32,
        height: stored[3] as i32,
    })
}

// Icon clip queries round each span to an even centered rectangle, transform all four corners,
// then expand by shadows; a missing transform returns the content rectangle.
pub(crate) fn css_icon_clip(
    style: crate::css::CssComputedStyle,
    content: crate::geometry::GdkRectangle,
) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
    use crate::vector_transform::VectorTransform;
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
            .apply(PathPoint::new(x, y).map_err(source)?)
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

// Gadget allocation includes frame shadows, custom content and the outline's
// conservative clip even when the gadget does not request drawing that outline.
pub(crate) fn css_gadget_clip(
    style: crate::css::CssComputedStyle,
    allocation: crate::geometry::GdkRectangle,
    content: Option<crate::geometry::GdkRectangle>,
) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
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

#[derive(Clone, Copy)]
struct IconRasterBounds {
    x: f64,
    y: f64,
    dimensions: crate::geometry::PixelDimensions,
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
        let dimensions = crate::geometry::PixelDimensions::new(width as u32, height as u32)
            .map_err(StylePaintError::Geometry)?;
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

struct IconShadowRaster {
    bounds: IconRasterBounds,
    source_x: f64,
    source_y: f64,
    kernel: crate::surface::AlphaBlurKernel,
    color: ProfiledColor,
}

fn css_icon_pixel_fill(
    pixels: Arc<ImagePixels>,
    x: f64,
    y: f64,
    area: LogicalRect,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<crate::vector_render::VectorPaintFill, StylePaintError> {
    use crate::vector_render::{
        VectorImageExtend, VectorImageFilter, VectorImageInterpolation, VectorImagePaint,
        VectorPaint, VectorPaintFill,
    };
    let dimensions = pixels.dimensions();
    let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())
        .map_err(StylePaintError::Geometry)?;
    let transform = crate::vector_transform::VectorTransform::translation(x, y)
        .map_err(StylePaintError::Transform)?;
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
    use crate::color::RgbProfile;
    use crate::surface::{AlphaBlurAxes, AlphaBlurKernel, AlphaMask, RgbaPixel};
    use crate::vector_render::{VectorCoverage, VectorPaint, VectorScene};
    use crate::vector_transform::VectorTransform;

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
        // GTK gates blur in logical units before scaling the kernel. Padding
        // rounds the logical radius before mapping into physical storage.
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
        plans.push(IconShadowRaster {
            bounds,
            source_x,
            source_y,
            kernel,
            color: shadow.color,
        });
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
    // Icon shadows paint in source list order. Each fractional offset enters
    // the raw mask before blur; the original clipped group is painted last.
    for plan in plans {
        let area = LogicalRect {
            x: 0.0,
            y: 0.0,
            width: f64::from(plan.bounds.dimensions.width()),
            height: f64::from(plan.bounds.dimensions.height()),
        };
        let fill = css_icon_pixel_fill(
            pixels.clone(),
            plan.source_x - plan.bounds.x,
            plan.source_y - plan.bounds.y,
            area,
            request.flatten,
        )?;
        let scene = VectorScene::prepare_paints(
            plan.bounds.dimensions,
            RgbaPixel::TRANSPARENT,
            profile,
            VectorCoverage::Center,
            &[fill],
        )
        .map_err(StylePaintError::Vector)?;
        let frame =
            crate::vector_cpu::render_vector_cpu(&scene).map_err(StylePaintError::Render)?;
        let mask = AlphaMask::from_surface(&frame).blurred(plan.kernel, AlphaBlurAxes::Both);
        let surface = mask
            .colored(plan.color.to_pixel())
            .map_err(StylePaintError::AlphaMask)?;
        let shadow = Arc::new(ImagePixels::new(surface, plan.color.profile()));
        let fill = css_icon_pixel_fill(
            shadow,
            plan.bounds.x,
            plan.bounds.y,
            plan.bounds.rectangle(),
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

#[derive(Clone, Copy)]
struct BorderImageSourcePart {
    offset: u32,
    length: u32,
}

impl BorderImageSourcePart {
    fn axis(extent: u32, start: u32, end: u32) -> [Self; CSS_BORDER_IMAGE_PARTS] {
        let start = start.min(extent);
        let end = end.min(extent);
        [
            Self {
                offset: 0,
                length: start,
            },
            Self {
                offset: start,
                length: extent.saturating_sub(start + end),
            },
            Self {
                offset: extent - end,
                length: end,
            },
        ]
    }
}

#[derive(Clone, Copy)]
struct BorderImageTargetPart {
    offset: f64,
    length: f64,
}

impl BorderImageTargetPart {
    fn axis(
        origin: f64,
        extent: f64,
        mut start: f64,
        mut end: f64,
    ) -> Result<[Self; CSS_BORDER_IMAGE_PARTS], StylePaintError> {
        if [origin, extent, start, end]
            .into_iter()
            .any(|value| !value.is_finite())
            || start < 0.0
            || end < 0.0
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        // Keep GTK's sequential denominator update, including its possible
        // negative center. Replacing this with one common factor changes corners.
        if !(start + end).is_finite() {
            return Err(StylePaintError::InvalidGeometry);
        }
        if start + end > extent {
            start = start * extent / (start + end);
            end = end * extent / (start + end);
        }
        let parts = [
            Self {
                offset: origin,
                length: start,
            },
            Self {
                offset: origin + start,
                length: extent - start - end,
            },
            Self {
                offset: origin + extent - end,
                length: end,
            },
        ];
        if parts
            .iter()
            .any(|part| !part.offset.is_finite() || !part.length.is_finite())
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        Ok(parts)
    }
}

impl StyleRenderRequest {
    pub fn new(mut context: CellRenderContext, bounds: PixelRect) -> Self {
        if let Ok(flags) = WidgetPathState::from_bits(context.widget.get_state_flags().bits()) {
            context.state = context.state.union(flags);
        }
        let legacy_state = if context.state.contains(WidgetPathState::INSENSITIVE) {
            LegacyStyleState::Insensitive
        } else if context.state.contains(WidgetPathState::SELECTED) {
            LegacyStyleState::Selected
        } else if context.state.contains(WidgetPathState::PRELIGHT) {
            LegacyStyleState::Prelight
        } else if context.state.contains(WidgetPathState::ACTIVE) {
            LegacyStyleState::Active
        } else {
            LegacyStyleState::Normal
        };
        Self {
            context,
            device_scale: crate::scaling::ScaleFactor::default(),
            bounds,
            logical_bounds: None,
            clip: None,
            arrow: crate::misc::ArrowType::Down,
            angle: 0.0,
            gap: None,
            text: None,
            text_services: None,
            image: None,
            border_image: None,
            image_resources: None,
            image_decode_options: crate::png::PngDecodeOptions {
                unmarked_profile: Some(crate::color::RgbProfile::Srgb),
                ..crate::png::PngDecodeOptions::default()
            },
            line: None,
            horizontal: true,
            filled: true,
            frame: 0,
            shadow: crate::frame::FrameShadowType::None,
            legacy_state,
            legacy_widget: None,
            legacy_detail: None,
            stroke: StrokeOptions {
                width: LEGACY_CAIRO_LINE_WIDTH,
                arc_tolerance: LEGACY_CAIRO_TOLERANCE,
                ..Default::default()
            },
            legacy_bounds: None,
            expander_style: LegacyExpanderStyle::default(),
            edge: LegacyWindowEdge::default(),
            layout: None,
        }
    }

    fn style(
        &self,
        context: Option<&StyleContext>,
    ) -> Result<crate::widget_paint::WidgetPaintStyle, StylePaintError> {
        let Some(context) = context else {
            return Ok(self.context.style);
        };
        Ok(context
            .computed_for_state(self.context.state)?
            .apply_to_paint(self.context.style)
            .map_err(StyleContextError::from)?)
    }

    fn palette(
        &self,
        style: crate::widget_paint::WidgetPaintStyle,
    ) -> crate::widget_paint::WidgetPaintPalette {
        let disabled = self.context.state.contains(WidgetPathState::INSENSITIVE)
            || !self.context.widget.is_effectively_sensitive();
        let active = self.context.state.contains(WidgetPathState::ACTIVE)
            || self.context.state.contains(WidgetPathState::CHECKED);
        match (disabled, active) {
            (false, false) => style.normal,
            (false, true) => style.active,
            (true, false) => style.disabled,
            (true, true) => style.active_disabled,
        }
    }

    fn paint_legacy_diamond(&self, style: &LegacyStyle) -> Result<CellPaint, StylePaintError> {
        use crate::frame::FrameShadowType;

        let bounds = self.legacy_rectangle()?;
        if bounds.width < 0 || bounds.height < 0 {
            return Err(StylePaintError::InvalidGeometry);
        }
        if self.shadow == FrameShadowType::None {
            return Ok(CellPaint::default());
        }
        let colors = style.get_bevel_colors(self.legacy_state)?;
        let (south, north) = match self.shadow {
            FrameShadowType::In => (
                [colors.background, colors.light, colors.light],
                [colors.black, colors.dark, colors.dark],
            ),
            FrameShadowType::Out => (
                [colors.dark, colors.dark, colors.black],
                [colors.background, colors.light, colors.light],
            ),
            FrameShadowType::EtchedIn => (
                [colors.background, colors.dark, colors.light],
                [colors.background, colors.light, colors.dark],
            ),
            FrameShadowType::EtchedOut => (
                [colors.background, colors.light, colors.dark],
                [colors.background, colors.dark, colors.light],
            ),
            FrameShadowType::None => return Ok(CellPaint::default()),
        };
        let x = i64::from(bounds.x);
        let y = i64::from(bounds.y);
        let width = i64::from(bounds.width);
        let height = i64::from(bounds.height);
        let half_width = width / 2;
        let half_height = height / 2;
        let options = StrokeOptions {
            width: self.stroke.width,
            cap: StrokeCap::Square,
            dash: self.stroke.dash.clone(),
            ..Default::default()
        };
        let mut paint = CellPaint::default();
        for (bottom, layers) in [(true, south), (false, north)] {
            for (inset, color) in [LEGACY_DIAMOND_INNER_INSET, LEGACY_DIAMOND_MIDDLE_INSET, 0]
                .into_iter()
                .zip(layers)
            {
                let apex_y = if bottom {
                    y + height - inset
                } else {
                    y + inset
                };
                let center_y = y + half_height;
                let apex_x = x + half_width;
                let color = legacy_rgb16_color(color, 1.0)?;
                for [start, end] in [
                    [[x + inset, center_y], [apex_x, apex_y]],
                    [[apex_x, apex_y], [x + width - inset, center_y]],
                ] {
                    let point = |[x, y]: [i64; 2]| {
                        PathPoint::new(
                            x as f64 + LEGACY_STROKE_PIXEL_CENTER,
                            y as f64 + LEGACY_STROKE_PIXEL_CENTER,
                        )
                        .map_err(source)
                    };
                    let fill = VectorFill::from_stroke(
                        StrokeGeometry::prepare_cairo_line(point(start)?, point(end)?, &options)
                            .map_err(source)?,
                        color,
                    );
                    paint.clipped_fills.push(
                        (match self.clip {
                            Some(clip) => fill.with_clip(clip),
                            None => fill.unclipped(),
                        })
                        .into(),
                    );
                }
            }
        }
        Ok(paint)
    }

    fn paint_legacy_tab(&self, style: &LegacyStyle) -> Result<CellPaint, StylePaintError> {
        let bounds = self.legacy_rectangle()?;
        let width = LEGACY_TAB_INDICATOR_WIDTH + (LEGACY_TAB_INDICATOR_WIDTH % 2) - 1;
        let arrow_height = width / 2 + 1;
        let horizontal = bounds
            .width
            .checked_sub(width as i32)
            .ok_or(StylePaintError::InvalidGeometry)?
            / 2;
        let vertical = bounds
            .height
            .checked_sub((2 * arrow_height + LEGACY_TAB_ARROW_SPACE) as i32)
            .ok_or(StylePaintError::InvalidGeometry)?
            / 2;
        let x = bounds
            .x
            .checked_add(horizontal)
            .ok_or(StylePaintError::InvalidGeometry)?;
        let y = bounds
            .y
            .checked_add(vertical)
            .ok_or(StylePaintError::InvalidGeometry)?;
        let foreground = style.get_foreground_color(self.legacy_state)?;
        let white = if self.legacy_state == LegacyStyleState::Insensitive {
            Some(style.get_white_color()?)
        } else {
            None
        };
        let mut paint = CellPaint::default();
        let mut pair = |offset: f64, color: [u16; 3]| -> Result<(), StylePaintError> {
            let x = x as f64 + offset;
            let y = y as f64 + offset;
            let width = width as f64;
            let height = arrow_height as f64;
            for points in [
                [
                    [x, y + height],
                    [x + width / 2.0, y],
                    [x + width, y + height],
                ],
                [
                    [x, y + height + LEGACY_TAB_ARROW_SPACE as f64],
                    [x + width, y + height + LEGACY_TAB_ARROW_SPACE as f64],
                    [
                        x + width / 2.0,
                        y + 2.0 * height + LEGACY_TAB_ARROW_SPACE as f64,
                    ],
                ],
            ] {
                let mut commands = Vec::new();
                for (index, [x, y]) in points.into_iter().enumerate() {
                    let point = PathPoint::new(x, y).map_err(source)?;
                    commands.push(if index == 0 {
                        PathCommand::Move(point)
                    } else {
                        PathCommand::Line(point)
                    });
                }
                commands.push(PathCommand::Close);
                let path = PathSnapshot::from_commands(commands)
                    .map_err(source)?
                    .flatten(Default::default())
                    .map_err(source)?;
                let fill = VectorFill {
                    path: Arc::new(path),
                    color: legacy_rgb16_color(color, 1.0)?,
                    rule: PathFillRule::NonZero,
                };
                paint.clipped_fills.push(
                    (match self.clip {
                        Some(clip) => fill.with_clip(clip),
                        None => fill.unclipped(),
                    })
                    .into(),
                );
            }
            Ok(())
        };
        if let Some(white) = white {
            pair(LEGACY_TAB_EMBOSS_OFFSET, white)?;
        }
        pair(0.0, foreground)?;
        Ok(paint)
    }

    // Fractional CSS geometry, defaulting to the integer bounds.
    fn logical_rect(&self) -> LogicalRect {
        self.logical_bounds.unwrap_or(LogicalRect {
            x: self.bounds.x() as f64,
            y: self.bounds.y() as f64,
            width: f64::from(self.bounds.width()),
            height: f64::from(self.bounds.height()),
        })
    }

    fn legacy_rectangle(&self) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
        match self.legacy_bounds {
            Some(bounds) => Ok(bounds),
            None => rectangle(self.bounds),
        }
    }

    fn paint_legacy_spinner(&self, style: &LegacyStyle) -> Result<CellPaint, StylePaintError> {
        let bounds = self.legacy_rectangle()?;
        let color = style.get_foreground_color(self.legacy_state)?;
        let x = i64::from(bounds.x);
        let y = i64::from(bounds.y);
        let right = x + i64::from(bounds.width);
        let bottom = y + i64::from(bounds.height);
        let clip = VectorClipRect::new(
            x.min(right) as f64,
            y.min(bottom) as f64,
            x.max(right) as f64,
            y.max(bottom) as f64,
        )
        .map_err(source)?;
        let clip = self.clip.map_or(clip, |caller| clip.intersection(caller));
        if clip.is_empty() {
            return Ok(CellPaint::default());
        }
        let center_x = f64::from(bounds.width / 2);
        let center_y = f64::from(bounds.height / 2);
        let radius = f64::from((bounds.width / 2).min(bounds.height / 2));
        let inset = (crate::spinner::SPINNER_INSET_FRACTION * radius).trunc();
        let steps = crate::spinner::SPINNER_SPOKE_COUNT as u32;
        let step = self.frame % steps;
        let half = f64::from(steps / 2);
        let options = StrokeOptions {
            width: crate::spinner::SPINNER_SPOKE_WIDTH,
            cap: self.stroke.cap,
            dash: self.stroke.dash.clone(),
            arc_tolerance: self.stroke.arc_tolerance,
            ..Default::default()
        };
        let mut paint = CellPaint::default();
        for index in 0..steps {
            let angle = f64::from(index) * std::f64::consts::PI / half;
            let cos = angle.cos();
            let sin = angle.sin();
            let point = |distance: f64| {
                PathPoint::new(
                    x as f64 + (center_x + distance * cos),
                    y as f64 + (center_y + distance * sin),
                )
                .map_err(source)
            };
            let stroke = StrokeGeometry::prepare_cairo_line(
                point(radius - inset)?,
                point(radius)?,
                &options,
            )
            .map_err(source)?;
            let alpha = f64::from((index + steps - step) % steps) / f64::from(steps);
            paint.clipped_fills.push(
                (VectorFill::from_stroke(stroke, legacy_rgb16_color(color, alpha)?)
                    .with_clip(clip))
                .into(),
            );
        }
        Ok(paint)
    }

    fn css_icon_bounds(&self) -> Result<Option<LogicalRect>, StylePaintError> {
        let bounds = self.logical_rect();
        if [bounds.x, bounds.y, bounds.width, bounds.height]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            return Ok(None);
        }
        Ok(Some(bounds))
    }

    fn paint_builtin_arrow(
        &self,
        color: ProfiledColor,
        icon_transform: &crate::css::CssIconTransform,
    ) -> Result<CellPaint, StylePaintError> {
        let Some(bounds) = self.css_icon_bounds()? else {
            return Ok(CellPaint::default());
        };
        let rotation = css_arrow_rotation(self.angle)?;
        let Some(mut matrix) = css_icon_transform(bounds, icon_transform)? else {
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
            .flatten(self.context.flatten)
            .map_err(StylePaintError::Path)?;
        let options = StrokeOptions {
            width: line_width,
            cap: StrokeCap::Round,
            join: StrokeJoin::Round,
            arc_tolerance: self.stroke.arc_tolerance,
            dash: self.stroke.dash.clone(),
            ..Default::default()
        };
        // Stroke in source units before applying the CTM, so inherited dash
        // intervals and round caps shrink together with the chevron path.
        let fill = VectorFill::from_stroke(
            StrokeGeometry::prepare(&path, &options).map_err(StylePaintError::Stroke)?,
            color,
        );
        use crate::vector_transform::{VectorTransform, VectorTransformError};

        let transform = (|| -> Result<VectorTransform, VectorTransformError> {
            let center = VectorTransform::translation(bounds.width / 2.0, bounds.height / 2.0)?;
            // Keep the source CTM composition order, including its temporary
            // center translations, rather than cancelling them algebraically.
            matrix = center.then(matrix)?;
            matrix = VectorTransform::rotation(rotation)?.then(matrix)?;
            VectorTransform::scaling(shrink, shrink)?.then(matrix)
        })()
        .map_err(StylePaintError::Transform)?;
        let fill = fill
            .transformed(transform)
            .map_err(StylePaintError::Transform)?;
        let mut paint = CellPaint::default();
        paint.clipped_fills.push(
            crate::vector_render::VectorClippedFill {
                fill,
                clip: self.clip,
            }
            .into(),
        );
        Ok(paint)
    }

    fn css_icon_request(&self) -> CssIconPaintRequest {
        CssIconPaintRequest {
            bounds: self.logical_rect(),
            clip: self.clip,
            device_scale: self.device_scale,
            flatten: self.context.flatten,
            image_resources: self.image_resources.clone(),
            image_decode_options: self.image_decode_options,
        }
    }

    fn cached_css_image_url(
        &self,
        capture: &crate::style_context::StyleCapture,
        reference: crate::css::CssImageReference,
        url: &crate::css::CssImageUrl,
    ) -> Result<Option<Arc<ImagePixels>>, StylePaintError> {
        self.css_icon_request()
            .cached_css_image_url(capture, reference, url)
    }

    fn paint_css_icon_image(
        &self,
        capture: &crate::style_context::StyleCapture,
        reference: crate::css::CssIconImageReference,
        icon_transform: &crate::css::CssIconTransform,
    ) -> Result<CellPaint, StylePaintError> {
        if self.css_icon_bounds()?.is_none() {
            return Ok(CellPaint::default());
        }
        // The public arrow validates direction even for a custom CSS image.
        css_arrow_rotation(self.angle)?;
        self.css_icon_request()
            .paint_css_icon_image(capture, reference, icon_transform)
    }

    fn paint_css_arrow(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let captured = context.capture()?;
        let computed = context.computed_for_state(self.context.state)?;
        let result = match computed.icon_source {
            Some(crate::css::CssIconSource::Builtin { foreground, .. }) => {
                self.paint_builtin_arrow(foreground, &computed.icon_transform)
            }
            Some(crate::css::CssIconSource::Image(reference)) => {
                self.paint_css_icon_image(&captured, reference, &computed.icon_transform)
            }
            None => {
                if self.css_icon_bounds()?.is_some() {
                    css_arrow_rotation(self.angle)?;
                }
                Ok(CellPaint::default())
            }
        };
        result.and_then(|paint| {
            paint_css_icon_shadows(paint, computed.icon_shadows, &self.css_icon_request())
        })
    }

    fn paint_css_focus(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let outline = context.computed_for_state(self.context.state)?.outline;
        let bounds = self.logical_rect();
        if [bounds.x, bounds.y, bounds.width, bounds.height]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        if outline.width <= 0.0
            || matches!(outline.style, CssBorderStyle::None | CssBorderStyle::Hidden)
            || bounds.width <= 0.0
            || bounds.height <= 0.0
        {
            Ok(CellPaint::default())
        } else {
            let outer = CssRoundedBox::new(bounds, outline)?;
            let clip = self.clip;
            let mut paint = CellPaint::default();
            let style = if outline.width < CSS_BORDER_MINIMUM_VISIBLE_WIDTH {
                CssBorderStyle::Solid
            } else {
                outline.style
            };
            match style {
                CssBorderStyle::Solid => {
                    outer.append_ring(&mut paint, outline.width, outline.color, self, clip)?
                }
                CssBorderStyle::Double => {
                    let band = outline.width / CSS_BORDER_DOUBLE_BANDS;
                    outer.append_ring(&mut paint, band, outline.color, self, clip)?;
                    outer.inset(2.0 * band).append_ring(
                        &mut paint,
                        band,
                        outline.color,
                        self,
                        clip,
                    )?;
                }
                CssBorderStyle::Dashed | CssBorderStyle::Dotted => {
                    outer.append_pattern(
                        &mut paint,
                        outline.width,
                        outline.color,
                        style == CssBorderStyle::Dotted,
                        self,
                        clip,
                    )?;
                }
                CssBorderStyle::Inset | CssBorderStyle::Outset => {
                    outer.append_shaded_ring(
                        &mut paint,
                        outline.width,
                        outline.color,
                        style == CssBorderStyle::Outset,
                        self,
                        clip,
                    )?;
                }
                CssBorderStyle::Groove | CssBorderStyle::Ridge => {
                    let band = outline.width / 2.0;
                    let raised = style == CssBorderStyle::Ridge;
                    outer.append_shaded_ring(
                        &mut paint,
                        band,
                        outline.color,
                        raised,
                        self,
                        clip,
                    )?;
                    outer.inset(band).append_shaded_ring(
                        &mut paint,
                        band,
                        outline.color,
                        !raised,
                        self,
                        clip,
                    )?;
                }
                CssBorderStyle::None | CssBorderStyle::Hidden => {}
            }
            Ok(paint)
        }
    }

    // CSS border with explicit junction corners; hidden sides keep zero width and no ink, while
    // a border image ignores hiding as GTK does.
    fn paint_css_border(
        &self,
        context: &StyleContext,
        junction: StyleJunctionSides,
        hidden: [bool; CSS_BORDER_SIDES],
    ) -> Result<CellPaint, StylePaintError> {
        let captured = context.capture()?;
        let computed = context.computed_for_state(self.context.state)?;
        let bounds = self.logical_rect();
        let widths = computed.border_widths.sides();
        if [bounds.x, bounds.y, bounds.width, bounds.height]
            .iter()
            .chain(widths.iter())
            .any(|value| !value.is_finite())
            || widths.iter().any(|width| *width < 0.0)
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        if bounds.width <= 0.0 || bounds.height <= 0.0 {
            Ok(CellPaint::default())
        } else if let Some(image) = &self.border_image {
            image.paint(self, bounds, widths)
        } else if let Some(image) = &self.image {
            StyleBorderImage::from_css(Arc::clone(image), computed.border_image)?
                .paint(self, bounds, widths)
        } else if let Some(source) = &computed.border_image_source {
            let image = match source {
                crate::css::CssBorderImageSource::Gradient(gradient) => {
                    border_image_pixels(&crate::css::CssImage::Linear(gradient.clone()), bounds)?
                }
                crate::css::CssBorderImageSource::Image(image) => {
                    let mut image = image.clone();
                    image.attach_services(&captured.image_services());
                    border_image_pixels(&image, bounds)?
                }
                crate::css::CssBorderImageSource::Url(reference) => {
                    let url = captured.image_url(*reference)?;
                    self.cached_css_image_url(&captured, *reference, &url)?
                }
            };
            match image {
                Some(image) => StyleBorderImage::from_css(image, computed.border_image)?
                    .paint(self, bounds, widths),
                None => Ok(CellPaint::default()),
            }
        } else if widths.iter().all(|width| *width == 0.0) {
            Ok(CellPaint::default())
        } else {
            let outer = CssRoundedBox::from_bounds(bounds, computed.border_radii, junction)?;
            let mut paint = CellPaint::default();
            let mut widths = widths;
            for (width, hidden) in widths.iter_mut().zip(hidden) {
                if hidden {
                    *width = 0.0;
                }
            }
            outer.append_border(
                &mut paint,
                widths,
                computed.border_colors(),
                computed.border_styles.sides(),
                hidden,
                self,
                self.clip,
            )?;
            Ok(paint)
        }
    }

    // Positive finite CSS box, or None for the empty extents the public renderers skip.
    fn css_box(&self) -> Result<Option<LogicalRect>, StylePaintError> {
        let bounds = self.logical_rect();
        if [bounds.x, bounds.y, bounds.width, bounds.height]
            .iter()
            .any(|value| !value.is_finite())
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        Ok((bounds.width > 0.0 && bounds.height > 0.0).then_some(bounds))
    }

    // CSS icon rendering: no source draws nothing, an image source draws for every builtin
    // type, builtin ink follows the type; the icon transform and icon shadows always apply.
    fn paint_css_builtin_icon(
        &self,
        context: &StyleContext,
        icon: CssBuiltinIcon,
    ) -> Result<CellPaint, StylePaintError> {
        let Some(bounds) = self.css_box()? else {
            return Ok(CellPaint::default());
        };
        let captured = context.capture()?;
        let computed = context.computed_for_state(self.context.state)?;
        let request = self.css_icon_request();
        let paint = match computed.icon_source {
            None => return Ok(CellPaint::default()),
            Some(crate::css::CssIconSource::Image(reference)) => {
                request.paint_css_icon_image(&captured, reference, &computed.icon_transform)?
            }
            Some(crate::css::CssIconSource::Builtin {
                foreground,
                background,
            }) => {
                let Some(matrix) = css_icon_transform(bounds, &computed.icon_transform)? else {
                    return Ok(CellPaint::default());
                };
                let mut paint = CellPaint::default();
                for fill in css_builtin_icon_ink(
                    icon,
                    [bounds.width, bounds.height],
                    [foreground, background],
                    self.context.flatten,
                    self.stroke.arc_tolerance,
                )? {
                    let fill = fill
                        .transformed(matrix)
                        .map_err(StylePaintError::Transform)?;
                    paint.clipped_fills.push(match self.clip {
                        Some(clip) => fill.with_clip(clip),
                        None => fill.unclipped(),
                    });
                }
                paint
            }
        };
        paint_css_icon_shadows(paint, computed.icon_shadows, &request)
    }

    // Pixel icon at the request origin with its natural size, then icon transform and shadows.
    fn paint_css_icon(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let Some(pixels) = &self.image else {
            return Err(StylePaintError::Unsupported("missing icon source"));
        };
        let origin = self.logical_rect();
        let dimensions = pixels.dimensions();
        let bounds = LogicalRect {
            x: origin.x,
            y: origin.y,
            width: f64::from(dimensions.width()),
            height: f64::from(dimensions.height()),
        };
        if !bounds.x.is_finite() || !bounds.y.is_finite() {
            return Err(StylePaintError::InvalidGeometry);
        }
        let computed = context.computed_for_state(self.context.state)?;
        let Some(matrix) = css_icon_transform(bounds, &computed.icon_transform)? else {
            return Ok(CellPaint::default());
        };
        let fill = css_icon_pixel_fill(
            Arc::clone(pixels),
            0.0,
            0.0,
            LogicalRect {
                x: 0.0,
                y: 0.0,
                width: bounds.width,
                height: bounds.height,
            },
            self.context.flatten,
        )?
        .transformed(matrix)
        .map_err(StylePaintError::Transform)?;
        let mut paint = CellPaint::default();
        paint.clipped_fills.push(match self.clip {
            Some(clip) => fill.with_clip(clip),
            None => fill.unclipped(),
        });
        let mut request = self.css_icon_request();
        request.bounds = bounds;
        paint_css_icon_shadows(paint, computed.icon_shadows, &request)
    }

    // One box shadow: outset ink fills outside the border box, inset ink inside the padding
    // box. Blur above one pixel rasterizes the shape with its padding before region clipping.
    fn append_css_box_shadow(
        &self,
        paint: &mut CellPaint,
        shadow: &crate::css::CssBoxShadow,
        area: CssRoundedBox,
    ) -> Result<(), StylePaintError> {
        if shadow.color.to_pixel().alpha == 0 {
            return Ok(());
        }
        let blur = shadow.blur_radius > CSS_SHADOW_BLUR_THRESHOLD;
        let clip_radius = if blur {
            f64::from(
                crate::surface::AlphaBlurKernel::new(shadow.blur_radius)
                    .map_err(StylePaintError::AlphaMask)?
                    .padding(),
            )
        } else {
            0.0
        };
        let moved = CssRoundedBox {
            x: area.x + shadow.horizontal_offset,
            y: area.y + shadow.vertical_offset,
            ..area
        };
        let rectangle = |amount: f64| {
            let grown = area.inset(-amount);
            [grown.x, grown.y, grown.width, grown.height]
        };
        let mut shape = Vec::new();
        let mut region = Vec::new();
        let (shape_rule, region_rule) = if shadow.inset {
            moved.inset(shadow.spread).append_path(&mut shape)?;
            css_rectangle_commands(rectangle(clip_radius), &mut shape)?;
            area.append_path(&mut region)?;
            (PathFillRule::EvenOdd, PathFillRule::NonZero)
        } else {
            moved.inset(-shadow.spread).append_path(&mut shape)?;
            area.append_path(&mut region)?;
            let outside = shadow.spread
                + clip_radius
                + shadow
                    .horizontal_offset
                    .abs()
                    .max(shadow.vertical_offset.abs());
            css_rectangle_commands(rectangle(outside), &mut region)?;
            (PathFillRule::NonZero, PathFillRule::EvenOdd)
        };
        let flatten = |commands| -> Result<Arc<FlattenedPath>, StylePaintError> {
            Ok(Arc::new(
                PathSnapshot::from_commands(commands)
                    .map_err(StylePaintError::Path)?
                    .flatten(self.context.flatten)
                    .map_err(StylePaintError::Path)?,
            ))
        };
        let shape = flatten(shape)?;
        let region = flatten(region)?;
        if !blur {
            let path = shape
                .intersected_fill(&region, shape_rule, region_rule)
                .map_err(StylePaintError::Path)?;
            return CssRoundedBox::append_flat_fill(
                paint,
                path,
                shadow.color,
                PathFillRule::NonZero,
                self.clip,
            );
        }
        if let Some(fill) = css_blurred_shadow_fill(
            (shape, shape_rule),
            (region, region_rule),
            shadow.blur_radius,
            shadow.color,
            self.device_scale,
        )? {
            paint.clipped_fills.push(match self.clip {
                Some(clip) => fill.with_clip(clip),
                None => fill.unclipped(),
            });
        }
        Ok(())
    }

    // CSS background: outset shadows on the border box, then the color and every image layer,
    // each clipped to the rounded shape of its background-clip box, then inset shadows.
    fn paint_css_background(
        &self,
        context: &StyleContext,
        junction: StyleJunctionSides,
    ) -> Result<CellPaint, StylePaintError> {
        use crate::vector_render::VectorPaintFill;

        let Some(bounds) = self.css_box()? else {
            return Ok(CellPaint::default());
        };
        let computed = context.computed_for_state(self.context.state)?;
        let shadows = computed.box_shadows;
        if computed.background.to_pixel().alpha == 0
            && computed.background_image.is_none()
            && shadows.is_empty()
        {
            return Ok(CellPaint::default());
        }
        let widths = computed.border_widths.sides();
        if widths
            .iter()
            .any(|width| !width.is_finite() || *width < 0.0)
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        let border_box = CssRoundedBox::from_bounds(bounds, computed.border_radii, junction)?;
        let padding_box = border_box.inset_sides(widths);
        let padding = computed.padding;
        let content_box = padding_box
            .inset_sides([padding.top, padding.right, padding.bottom, padding.left].map(f64::from));
        let mut paint = CellPaint::default();
        for shadow in shadows.shadows().iter().filter(|shadow| !shadow.inset) {
            self.append_css_box_shadow(&mut paint, shadow, border_box)?;
        }
        for ink in computed
            .background_layers(bounds)
            .map_err(StylePaintError::Gradient)?
        {
            let shape = match ink.clip {
                crate::css::CssBackgroundBox::Border => border_box,
                crate::css::CssBackgroundBox::Padding => padding_box,
                crate::css::CssBackgroundBox::Content => content_box,
            };
            let mut commands = Vec::new();
            shape.append_path(&mut commands)?;
            let area = crate::css_image::css_ink_clip(&ink).map_err(StylePaintError::Gradient)?;
            let fill = VectorPaintFill {
                path: Arc::new(
                    PathSnapshot::from_commands(commands)
                        .map_err(StylePaintError::Path)?
                        .flatten(self.context.flatten)
                        .map_err(StylePaintError::Path)?,
                ),
                paint: ink.paint,
                rule: PathFillRule::NonZero,
            };
            paint.clipped_fills.push(fill.with_clip(match self.clip {
                Some(clip) => clip.intersection(area),
                None => area,
            }));
        }
        for shadow in shadows.shadows().iter().filter(|shadow| shadow.inset) {
            self.append_css_box_shadow(&mut paint, shadow, padding_box)?;
        }
        Ok(paint)
    }

    fn paint_css_frame(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        self.paint_css_border(
            context,
            context.get_junction_sides(),
            [false; CSS_BORDER_SIDES],
        )
    }

    // Background then frame with the context junction, shared by box, slider and handle.
    fn paint_css_box(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let mut paint = self.paint_css_background(context, context.get_junction_sides())?;
        paint
            .clipped_fills
            .extend(self.paint_css_frame(context)?.clipped_fills);
        Ok(paint)
    }

    // Extension: the gap side becomes the junction and its border side is hidden.
    fn paint_css_extension(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let side = self
            .gap
            .map(|gap| gap.side)
            .ok_or(StylePaintError::Unsupported("extension gap side"))?;
        let (junction, index) = match side {
            StyleSide::Top => (StyleJunctionSides::TOP, 0),
            StyleSide::Right => (StyleJunctionSides::RIGHT, 1),
            StyleSide::Bottom => (StyleJunctionSides::BOTTOM, 2),
            StyleSide::Left => (StyleJunctionSides::LEFT, 3),
        };
        let mut hidden = [false; CSS_BORDER_SIDES];
        hidden[index] = true;
        let mut paint = self.paint_css_background(context, junction)?;
        paint.clipped_fills.extend(
            self.paint_css_border(context, junction, hidden)?
                .clipped_fills,
        );
        Ok(paint)
    }

    // Frame gap: the truncated narrowest border width sizes the gap rectangle, corners under
    // the gap join squarely, and the border is clipped by the four rectangles around the gap.
    fn paint_css_frame_gap(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let gap = self
            .gap
            .ok_or(StylePaintError::Unsupported("frame gap side"))?;
        if !self.gap_is_valid() {
            return Err(StylePaintError::InvalidGeometry);
        }
        let Some(bounds) = self.css_box()? else {
            return Ok(CellPaint::default());
        };
        let LogicalRect {
            x,
            y,
            width,
            height,
        } = bounds;
        let vertical = matches!(gap.side, StyleSide::Left | StyleSide::Right);
        if gap.end > if vertical { height } else { width } {
            return Err(StylePaintError::InvalidGeometry);
        }
        let computed = context.computed_for_state(self.context.state)?;
        let widths = computed.border_widths;
        let border = widths
            .top
            .min(widths.bottom)
            .min(widths.left.min(widths.right))
            .trunc();
        let radii = computed.border_radii;
        let span = (gap.end - gap.start - 2.0 * border).max(0.0);
        let mut junction = context.get_junction_sides();
        let mut join = |condition: bool, corner| {
            if condition {
                junction = junction.union(corner);
            }
        };
        let (xc, yc, wc, hc) = match gap.side {
            StyleSide::Top | StyleSide::Bottom => {
                let (first, last, corners, yc) = if gap.side == StyleSide::Top {
                    (
                        radii.top_left,
                        radii.top_right,
                        [StyleJunctionSides::TOP_LEFT, StyleJunctionSides::TOP_RIGHT],
                        y,
                    )
                } else {
                    (
                        radii.bottom_left,
                        radii.bottom_right,
                        [
                            StyleJunctionSides::BOTTOM_LEFT,
                            StyleJunctionSides::BOTTOM_RIGHT,
                        ],
                        y + height - border,
                    )
                };
                join(gap.start < first.x.resolve(width), corners[0]);
                join(gap.end > width - last.x.resolve(width), corners[1]);
                (x + gap.start + border, yc, span, border)
            }
            StyleSide::Left | StyleSide::Right => {
                let (first, last, corners, xc) = if gap.side == StyleSide::Left {
                    (
                        radii.top_left,
                        radii.bottom_left,
                        [
                            StyleJunctionSides::TOP_LEFT,
                            StyleJunctionSides::BOTTOM_LEFT,
                        ],
                        x,
                    )
                } else {
                    (
                        radii.top_right,
                        radii.bottom_right,
                        [
                            StyleJunctionSides::TOP_RIGHT,
                            StyleJunctionSides::BOTTOM_RIGHT,
                        ],
                        x + width - border,
                    )
                };
                join(gap.start < first.y.resolve(height), corners[0]);
                join(gap.end > height - last.y.resolve(height), corners[1]);
                (xc, y + gap.start + border, border, span)
            }
        };
        let border_paint = self.paint_css_border(context, junction, [false; CSS_BORDER_SIDES])?;
        if wc <= 0.0 || hc <= 0.0 {
            return Ok(border_paint);
        }
        let [left, top, right, bottom] = [x, y, x + width, y + height];
        let mut regions = Vec::new();
        for [x0, y0, x1, y1] in [
            [left, top, right, yc],
            [left, yc, xc, yc + hc],
            [xc + wc, yc, right, yc + hc],
            [left, yc + hc, right, bottom],
        ] {
            if x1 > x0 && y1 > y0 {
                regions.push(VectorClipRect::new(x0, y0, x1, y1).map_err(source)?);
            }
        }
        let mut paint = CellPaint::default();
        for fill in border_paint.clipped_fills {
            for region in &regions {
                paint.clipped_fills.push(fill.clone().with_clip(*region));
            }
        }
        Ok(paint)
    }

    fn paint_css_handle(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        let icon = if context.has_class(CSS_STYLE_CLASS_GRIP) {
            CssBuiltinIcon::Grip(CssGrip::from_junction(context.get_junction_sides()))
        } else if context.has_class(CSS_STYLE_CLASS_PANE_SEPARATOR) {
            CssBuiltinIcon::PaneSeparator
        } else {
            CssBuiltinIcon::Handle
        };
        let mut paint = self.paint_css_box(context)?;
        paint
            .clipped_fills
            .extend(self.paint_css_builtin_icon(context, icon)?.clipped_fills);
        Ok(paint)
    }

    // Check, option and expander types come from the request state and horizontal class.
    fn css_state_icon(&self, primitive: StylePrimitive, context: &StyleContext) -> CssBuiltinIcon {
        let state = self.context.state;
        let inconsistent = state.contains(WidgetPathState::INCONSISTENT);
        let checked = state.contains(WidgetPathState::CHECKED);
        match primitive {
            StylePrimitive::Check if inconsistent => CssBuiltinIcon::CheckInconsistent,
            StylePrimitive::Check if checked => CssBuiltinIcon::Check,
            StylePrimitive::Option if inconsistent => CssBuiltinIcon::OptionInconsistent,
            StylePrimitive::Option if checked => CssBuiltinIcon::Option,
            StylePrimitive::Expander => CssBuiltinIcon::Expander {
                horizontal: context.has_class(CSS_STYLE_CLASS_HORIZONTAL),
                rtl: state.contains(WidgetPathState::DIR_RTL),
                expanded: checked,
            },
            _ => CssBuiltinIcon::None,
        }
    }

    // Text layout in the request bounds with the resolved paint style and context font.
    fn paint_text(
        &self,
        context: Option<&StyleContext>,
        style: crate::widget_paint::WidgetPaintStyle,
        clip: VectorClipRect,
    ) -> Result<CellPaint, StylePaintError> {
        let text = crate::cell_renderer::CellRendererText::new();
        text.set_text(self.text.as_deref()).map_err(source)?;
        if let Some(services) = &self.text_services {
            let font = context
                .map(|context| context.get_font_for_render(self.context.state))
                .transpose()?
                .flatten();
            text.set_text_services(Some(
                services
                    .clone()
                    .with_base_description(font)
                    .map_err(source)?,
            ));
        }
        let mut render_context = self.context.clone();
        render_context.style = style;
        let mut paint = text
            .renderer()
            .render(
                &render_context,
                self.bounds,
                self.bounds,
                crate::cell_renderer::CellRendererFlags::default(),
            )
            .map_err(source)?;
        for fill in &mut paint.clipped_fills {
            fill.clip = Some(
                fill.clip
                    .map_or(clip, |previous| previous.intersection(clip)),
            );
        }
        Ok(paint)
    }

    // The retained layout's glyph fills offset to the requested point; only the caller clip
    // limits them, as gtk_render_layout draws through the current Cairo clip.
    fn paint_retained_layout(
        &self,
        layout: &StyleLayout,
        color: ProfiledColor,
    ) -> Result<CellPaint, StylePaintError> {
        let prepared = layout.layout.prepare().map_err(source)?;
        let offset = crate::vector_transform::VectorTransform::translation(layout.x, layout.y)
            .map_err(source)?;
        let fills = prepared
            .layout
            .vector_fills(self.context.flatten, color)
            .map_err(source)?
            .iter()
            .map(|fill| fill.transformed(offset).map_err(source))
            .collect::<Result<Vec<_>, _>>()?;
        let mut paint = CellPaint::from_fills(fills);
        if let Some(clip) = self.clip {
            for fill in &mut paint.clipped_fills {
                fill.clip = Some(clip);
            }
        }
        Ok(paint)
    }

    // CSS layout: text in the context color, preceded by its blurred text shadows.
    fn paint_css_layout(&self, context: &StyleContext) -> Result<CellPaint, StylePaintError> {
        if let Some(layout) = &self.layout {
            let computed = context.computed_for_state(self.context.state)?;
            let paint = self.paint_retained_layout(layout, computed.color)?;
            return paint_css_icon_shadows(paint, computed.text_shadows, &self.css_icon_request());
        }
        if self.logical_bounds.is_some() {
            return Err(StylePaintError::Unsupported(
                "fractional geometry for this primitive",
            ));
        }
        if self.bounds.is_empty() {
            return Ok(CellPaint::default());
        }
        let clip = VectorClipRect::from_rect(self.bounds).map_err(source)?;
        let clip = self.clip.map_or(clip, |caller| clip.intersection(caller));
        let paint = self.paint_text(Some(context), self.style(Some(context))?, clip)?;
        let shadows = context.computed_for_state(self.context.state)?.text_shadows;
        paint_css_icon_shadows(paint, shadows, &self.css_icon_request())
    }

    // CSS renderer for one primitive with an explicit context, as the gtk_render functions draw
    // it; None leaves primitives without a CSS renderer to the palette painter.
    fn paint_css_primitive(
        &self,
        primitive: StylePrimitive,
        context: &StyleContext,
    ) -> Result<Option<CellPaint>, StylePaintError> {
        let paint = match primitive {
            StylePrimitive::Background | StylePrimitive::FlatBox => {
                self.paint_css_background(context, context.get_junction_sides())?
            }
            StylePrimitive::Box | StylePrimitive::Slider => self.paint_css_box(context)?,
            StylePrimitive::Shadow => self.paint_css_frame(context)?,
            StylePrimitive::FrameGap | StylePrimitive::ShadowGap => {
                self.paint_css_frame_gap(context)?
            }
            StylePrimitive::BoxGap => {
                let mut paint = self.paint_css_background(context, context.get_junction_sides())?;
                match self.paint_css_frame_gap(context) {
                    Ok(frame) => paint.clipped_fills.extend(frame.clipped_fills),
                    Err(StylePaintError::InvalidGeometry) => {}
                    Err(error) => return Err(error),
                }
                paint
            }
            StylePrimitive::Extension => self.paint_css_extension(context)?,
            StylePrimitive::Handle | StylePrimitive::ResizeGrip => {
                self.paint_css_handle(context)?
            }
            StylePrimitive::Check | StylePrimitive::Option | StylePrimitive::Expander => {
                self.paint_css_builtin_icon(context, self.css_state_icon(primitive, context))?
            }
            StylePrimitive::Icon => self.paint_css_icon(context)?,
            StylePrimitive::Layout => self.paint_css_layout(context)?,
            _ => return Ok(None),
        };
        Ok(Some(paint))
    }

    // gtk_render_frame_gap's guards: finite, non-negative and ordered gap ends.
    fn gap_is_valid(&self) -> bool {
        self.gap.is_none_or(|gap| {
            gap.start.is_finite() && gap.end.is_finite() && gap.start >= 0.0 && gap.end >= gap.start
        })
    }

    pub fn paint_default(
        &self,
        primitive: StylePrimitive,
        context: Option<&StyleContext>,
    ) -> Result<CellPaint, StylePaintError> {
        if primitive == StylePrimitive::AngleArrow {
            return match context {
                Some(context) => self.paint_css_arrow(context),
                None => self.paint_builtin_arrow(
                    self.palette(self.context.style).text,
                    &crate::css::CssIconTransform::default(),
                ),
            };
        }
        if primitive == StylePrimitive::Focus {
            if let Some(context) = context {
                return self.paint_css_focus(context);
            }
        }
        if primitive == StylePrimitive::Frame {
            if let Some(context) = context {
                return self.paint_css_frame(context);
            }
        }
        if primitive == StylePrimitive::Arrow {
            return LegacyStyle::with_class(context, Rc::new(DefaultLegacyStyleClass))
                .draw_arrow(self);
        }
        // gtk_paint_box_gap still draws the background when gtk_render_frame_gap refuses the gap.
        if primitive != StylePrimitive::BoxGap && !self.gap_is_valid() {
            return Err(StylePaintError::InvalidGeometry);
        }
        if let Some(context) = context {
            if let Some(paint) = self.paint_css_primitive(primitive, context)? {
                return Ok(paint);
            }
        }
        if !self.gap_is_valid() {
            return Err(StylePaintError::InvalidGeometry);
        }
        if let Some(layout) = self
            .layout
            .as_ref()
            .filter(|_| primitive == StylePrimitive::Layout)
        {
            let text = self.palette(self.style(context)?).text;
            return self.paint_retained_layout(layout, text);
        }
        if self.logical_bounds.is_some() {
            return Err(StylePaintError::Unsupported(
                "fractional geometry for this primitive",
            ));
        }
        if primitive == StylePrimitive::Diamond {
            return LegacyStyle::with_class(context, Rc::new(DefaultLegacyStyleClass))
                .draw_diamond(self);
        }
        if primitive == StylePrimitive::Tab {
            return LegacyStyle::with_class(context, Rc::new(DefaultLegacyStyleClass))
                .draw_tab(self);
        }
        if primitive == StylePrimitive::Spinner {
            return LegacyStyle::with_class(context, Rc::new(DefaultLegacyStyleClass))
                .draw_spinner(self);
        }
        if self.bounds.is_empty() {
            return Ok(CellPaint::default());
        }
        if !self.angle.is_finite() {
            return Err(StylePaintError::InvalidGeometry);
        }
        let style = self.style(context)?;
        let palette = self.palette(style);
        let clip = VectorClipRect::from_rect(self.bounds).map_err(source)?;
        let clip = self.clip.map_or(clip, |caller| clip.intersection(caller));
        let mut paint = CellPaint::default();
        let x = self.bounds.x() as f64;
        let y = self.bounds.y() as f64;
        let width = f64::from(self.bounds.width());
        let height = f64::from(self.bounds.height());
        let thickness = f64::from(style.border_width)
            .min(width / 2.0)
            .min(height / 2.0);
        match primitive {
            StylePrimitive::FlatBox | StylePrimitive::Background => append_polygon(
                &mut paint,
                &[
                    [x, y],
                    [x + width, y],
                    [x + width, y + height],
                    [x, y + height],
                ],
                palette.background,
                self,
                clip,
                false,
            )?,
            StylePrimitive::Box
            | StylePrimitive::Slider
            | StylePrimitive::BoxGap
            | StylePrimitive::Extension => {
                append_polygon(
                    &mut paint,
                    &[
                        [x, y],
                        [x + width, y],
                        [x + width, y + height],
                        [x, y + height],
                    ],
                    palette.background,
                    self,
                    clip,
                    false,
                )?;
                append_frame(
                    &mut paint,
                    self,
                    palette.border,
                    thickness,
                    clip,
                    matches!(
                        primitive,
                        StylePrimitive::BoxGap | StylePrimitive::Extension
                    ),
                )?;
            }
            StylePrimitive::Shadow
            | StylePrimitive::Frame
            | StylePrimitive::ShadowGap
            | StylePrimitive::FrameGap => append_frame(
                &mut paint,
                self,
                palette.border,
                thickness,
                clip,
                matches!(
                    primitive,
                    StylePrimitive::ShadowGap | StylePrimitive::FrameGap
                ),
            )?,
            StylePrimitive::Diamond => unreachable!("legacy diamond dispatched before CSS paint"),
            StylePrimitive::AngleArrow => unreachable!("CSS arrow dispatched before generic paint"),
            StylePrimitive::Tab => unreachable!("legacy tab dispatched before CSS paint"),
            StylePrimitive::Arrow => unreachable!("legacy arrow dispatched before generic paint"),
            StylePrimitive::Expander => {
                let direction = if self.context.state.contains(WidgetPathState::CHECKED) {
                    crate::misc::ArrowType::Down
                } else if self.context.direction == WidgetLayoutDirection::RightToLeft {
                    crate::misc::ArrowType::Left
                } else {
                    crate::misc::ArrowType::Right
                };
                let arrow = crate::misc::Arrow::new(direction, crate::frame::FrameShadowType::None);
                arrow
                    .set_metrics(crate::misc::ArrowMetrics {
                        scaling: 1.0,
                        border: [0; 4],
                    })
                    .map_err(source)?;
                let allocation = rectangle(self.bounds)?;
                if let Some(fill) = arrow
                    .paint(allocation, palette.text, self.context.flatten)
                    .map_err(source)?
                {
                    paint.clipped_fills.push((fill.with_clip(clip)).into());
                }
            }
            StylePrimitive::Check | StylePrimitive::Option => {
                let check = crate::check_button::CheckButton::new("");
                check.widget().show().map_err(source)?;
                check
                    .widget()
                    .set_sensitive(!self.context.state.contains(WidgetPathState::INSENSITIVE))
                    .map_err(source)?;
                check
                    .set_active(
                        self.context.state.contains(WidgetPathState::CHECKED)
                            || self.context.state.contains(WidgetPathState::ACTIVE),
                    )
                    .map_err(source)?;
                check
                    .set_inconsistent(self.context.state.contains(WidgetPathState::INCONSISTENT))
                    .map_err(source)?;
                let captured = WidgetPaintSnapshot::capture_check_indicator(
                    &check,
                    self.bounds,
                    self.context.indicator,
                    if primitive == StylePrimitive::Check {
                        WidgetIndicatorKind::Check
                    } else {
                        WidgetIndicatorKind::Radio
                    },
                )
                .map_err(source)?;
                append_widget(
                    &mut paint,
                    captured
                        .paint(self.context.font.clone(), style, self.context.flatten)
                        .map_err(source)?,
                    clip,
                )?;
            }
            StylePrimitive::Hline | StylePrimitive::Vline | StylePrimitive::Line => {
                let points = self.line.unwrap_or_else(|| {
                    if primitive == StylePrimitive::Vline {
                        [[x + width / 2.0, y], [x + width / 2.0, y + height]]
                    } else {
                        [[x, y + height / 2.0], [x + width, y + height / 2.0]]
                    }
                });
                // gtk_render_line: 1 px through the pixel centres (+0.5) with square caps;
                // explicit end points are not bounded by the request rectangle.
                let centred = points.map(|[px, py]| [px + 0.5, py + 0.5]);
                // Cairo draws no square cap on a degenerate sub-path (its orientation is
                // indeterminate), so a zero-length line paints nothing.
                if centred[0] == centred[1] {
                    return Ok(paint);
                }
                let clip = match self.line {
                    Some(_) => line_clip(&centred, self.clip)?,
                    None => clip,
                };
                append_render_line(&mut paint, &centred, palette.text, self, clip)?;
            }
            StylePrimitive::Focus => {
                append_polygon(
                    &mut paint,
                    &[
                        [x + thickness / 2.0, y + thickness / 2.0],
                        [x + width - thickness / 2.0, y + thickness / 2.0],
                        [x + width - thickness / 2.0, y + height - thickness / 2.0],
                        [x + thickness / 2.0, y + height - thickness / 2.0],
                        [x + thickness / 2.0, y + thickness / 2.0],
                    ],
                    palette.text,
                    self,
                    clip,
                    true,
                )?;
            }
            StylePrimitive::Handle => {
                for dot in 0..DEFAULT_HANDLE_DOTS {
                    let offset = f64::from(dot) * f64::from(DEFAULT_HANDLE_STEP);
                    let (dx, dy) = if self.horizontal {
                        (
                            x + width / 2.0 - f64::from(DEFAULT_HANDLE_STEP),
                            y + height / 2.0 + offset - f64::from(DEFAULT_HANDLE_STEP),
                        )
                    } else {
                        (
                            x + width / 2.0 + offset - f64::from(DEFAULT_HANDLE_STEP),
                            y + height / 2.0 - f64::from(DEFAULT_HANDLE_STEP),
                        )
                    };
                    append_polygon(
                        &mut paint,
                        &[
                            [dx, dy],
                            [dx + thickness, dy],
                            [dx + thickness, dy + thickness],
                            [dx, dy + thickness],
                        ],
                        palette.text,
                        self,
                        clip,
                        false,
                    )?;
                }
            }
            StylePrimitive::ResizeGrip => {
                for index in 0..DEFAULT_GRIP_LINES {
                    let offset = f64::from(index + 1) * f64::from(DEFAULT_GRIP_STEP);
                    append_polygon(
                        &mut paint,
                        &[
                            [x + width - offset, y + height],
                            [x + width, y + height - offset],
                        ],
                        palette.border,
                        self,
                        clip,
                        true,
                    )?;
                }
            }
            StylePrimitive::Layout => paint = self.paint_text(context, style, clip)?,
            StylePrimitive::Icon => {
                let Some(pixels) = &self.image else {
                    return Err(StylePaintError::Unsupported("missing icon source"));
                };
                let image = Image::new_from_pixels(pixels.clone());
                image.widget().show().map_err(source)?;
                append_widget(
                    &mut paint,
                    WidgetPaintSnapshot::capture_image(&image, self.bounds)
                        .map_err(source)?
                        .paint_image_clipped(self.bounds, self.context.flatten)
                        .map_err(source)?,
                    clip,
                )?;
            }
            StylePrimitive::Spinner => unreachable!("legacy spinner dispatched before CSS paint"),
        }
        Ok(paint)
    }
}

fn rectangle(bounds: PixelRect) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
    Ok(crate::geometry::GdkRectangle {
        x: i32::try_from(bounds.x()).map_err(source)?,
        y: i32::try_from(bounds.y()).map_err(source)?,
        width: i32::try_from(bounds.width()).map_err(source)?,
        height: i32::try_from(bounds.height()).map_err(source)?,
    })
}

fn append_widget(
    result: &mut CellPaint,
    paint: WidgetPaint,
    clip: VectorClipRect,
) -> Result<(), StylePaintError> {
    let clips = paint.clips();
    for (index, fill) in paint.fills().iter().enumerate() {
        result.clipped_fills.push(
            (fill.clone().with_clip(
                clips
                    .and_then(|clips| clips[index])
                    .map_or(clip, |old| old.intersection(clip)),
            ))
            .into(),
        );
    }
    Ok(())
}

// GTK rounded geometry keeps fractional sides and elliptical corners; outline expansion can
// collapse a negative offset, while frame insets use the source proportional collapse.
#[derive(Clone, Copy)]
struct CssRoundedBox {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    radii: [[f64; 2]; CSS_BORDER_SIDES],
}

impl CssRoundedBox {
    fn new(bounds: LogicalRect, outline: CssOutline) -> Result<Self, StylePaintError> {
        let axis = |origin: f64, extent: f64| {
            if extent <= -2.0 * outline.offset {
                (origin + extent / 2.0 - outline.width, 2.0 * outline.width)
            } else {
                (
                    origin - outline.offset - outline.width,
                    extent + 2.0 * (outline.offset + outline.width),
                )
            }
        };
        let (x, width) = axis(bounds.x, bounds.width);
        let (y, height) = axis(bounds.y, bounds.height);
        Self::from_bounds(
            LogicalRect {
                x,
                y,
                width,
                height,
            },
            outline.radii,
            StyleJunctionSides::NONE,
        )
    }

    fn from_bounds(
        bounds: LogicalRect,
        corners: CssBorderRadii,
        junction: StyleJunctionSides,
    ) -> Result<Self, StylePaintError> {
        let LogicalRect {
            x,
            y,
            width,
            height,
        } = bounds;
        let mut radii = [
            corners.top_left,
            corners.top_right,
            corners.bottom_right,
            corners.bottom_left,
        ]
        .map(|corner| [corner.x.resolve(width), corner.y.resolve(height)]);
        for (radius, corner) in radii.iter_mut().zip([
            StyleJunctionSides::TOP_LEFT,
            StyleJunctionSides::TOP_RIGHT,
            StyleJunctionSides::BOTTOM_RIGHT,
            StyleJunctionSides::BOTTOM_LEFT,
        ]) {
            if junction.contains(corner) {
                *radius = [0.0; 2];
            }
        }
        if [x, y, width, height]
            .iter()
            .chain(radii.iter().flatten())
            .any(|value| !value.is_finite())
            || width < 0.0
            || height < 0.0
            || radii.iter().flatten().any(|value| *value < 0.0)
        {
            return Err(StylePaintError::InvalidGeometry);
        }
        Ok(Self {
            x,
            y,
            width,
            height,
            radii,
        }
        .normalized())
    }

    fn normalized(mut self) -> Self {
        let mut factor: f64 = 1.0;
        for (extent, sum) in [
            (self.width, self.radii[0][0] + self.radii[1][0]),
            (self.width, self.radii[3][0] + self.radii[2][0]),
            (self.height, self.radii[0][1] + self.radii[3][1]),
            (self.height, self.radii[1][1] + self.radii[2][1]),
        ] {
            if sum > 0.0 {
                factor = factor.min(extent / sum);
            }
        }
        for radius in self.radii.iter_mut().flatten() {
            *radius *= factor;
        }
        self
    }

    fn inset(self, amount: f64) -> Self {
        self.inset_sides([amount; CSS_BORDER_SIDES])
    }

    fn inset_sides(self, [top, right, bottom, left]: [f64; CSS_BORDER_SIDES]) -> Self {
        let shrink_axis = |origin: f64, extent: f64, before: f64, after: f64| {
            // gtk_rounded_box_shrink: an overshrunk axis collapses at the proportional point.
            if extent - before - after < 0.0 {
                (origin + before * extent / (before + after), 0.0)
            } else {
                (origin + before, extent - before - after)
            }
        };
        let (x, width) = shrink_axis(self.x, self.width, left, right);
        let (y, height) = shrink_axis(self.y, self.height, top, bottom);
        let mut radii = self.radii;
        for (radius, [horizontal, vertical]) in
            radii
                .iter_mut()
                .zip([[left, top], [right, top], [right, bottom], [left, bottom]])
        {
            if radius[0] != 0.0 {
                radius[0] -= horizontal;
            }
            if radius[1] != 0.0 {
                radius[1] -= vertical;
            }
            if radius[0] <= 0.0 || radius[1] <= 0.0 {
                *radius = [0.0; 2];
            }
        }
        Self {
            x,
            y,
            width,
            height,
            radii,
        }
    }

    fn append_border(
        self,
        paint: &mut CellPaint,
        widths: [f64; CSS_BORDER_SIDES],
        mut colors: [ProfiledColor; CSS_BORDER_SIDES],
        styles: [CssBorderStyle; CSS_BORDER_SIDES],
        mut hidden: [bool; CSS_BORDER_SIDES],
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        for side in 0..CSS_BORDER_SIDES {
            if hidden[side] || widths[side] < CSS_BORDER_MINIMUM_VISIBLE_WIDTH {
                continue;
            }
            match styles[side] {
                CssBorderStyle::None | CssBorderStyle::Hidden | CssBorderStyle::Solid => {}
                CssBorderStyle::Inset | CssBorderStyle::Outset => {
                    let top_left = side == 0 || side == CSS_BORDER_SIDES - 1;
                    if top_left == (styles[side] == CssBorderStyle::Outset) {
                        colors[side] = css_border_bright_color(colors[side])?;
                    }
                }
                CssBorderStyle::Dotted | CssBorderStyle::Dashed => {
                    let mut excluded = hidden;
                    for other in 0..CSS_BORDER_SIDES {
                        if styles[other] == styles[side] {
                            hidden[other] = true;
                        } else {
                            excluded[other] = true;
                        }
                    }
                    self.append_border_pattern(
                        paint,
                        widths,
                        colors,
                        excluded,
                        styles[side] == CssBorderStyle::Dotted,
                        request,
                        clip,
                    )?;
                }
                CssBorderStyle::Double => {
                    let mut excluded = hidden;
                    for other in 0..CSS_BORDER_SIDES {
                        if styles[other] == CssBorderStyle::Double {
                            hidden[other] = true;
                        } else {
                            excluded[other] = true;
                        }
                    }
                    let bands = widths.map(|width| width / CSS_BORDER_DOUBLE_BANDS);
                    self.append_border_fill(paint, bands, colors, excluded, request, clip)?;
                    self.inset_sides(bands.map(|width| 2.0 * width))
                        .append_border_fill(paint, bands, colors, excluded, request, clip)?;
                }
                CssBorderStyle::Groove | CssBorderStyle::Ridge => {
                    let mut excluded = hidden;
                    let mut inner_colors = colors;
                    for other in 0..CSS_BORDER_SIDES {
                        let top_left = other == 0 || other == CSS_BORDER_SIDES - 1;
                        if top_left ^ (styles[other] == CssBorderStyle::Ridge) {
                            inner_colors[other] = css_border_bright_color(inner_colors[other])?;
                        } else {
                            colors[other] = css_border_bright_color(colors[other])?;
                        }
                        if matches!(
                            styles[other],
                            CssBorderStyle::Groove | CssBorderStyle::Ridge
                        ) {
                            hidden[other] = true;
                        } else {
                            excluded[other] = true;
                        }
                    }
                    let bands = widths.map(|width| width / 2.0);
                    self.append_border_fill(paint, bands, colors, excluded, request, clip)?;
                    self.inset_sides(bands).append_border_fill(
                        paint,
                        bands,
                        inner_colors,
                        excluded,
                        request,
                        clip,
                    )?;
                }
            }
        }
        self.append_border_fill(paint, widths, colors, hidden, request, clip)
    }

    fn append_border_pattern(
        self,
        paint: &mut CellPaint,
        widths: [f64; CSS_BORDER_SIDES],
        colors: [ProfiledColor; CSS_BORDER_SIDES],
        hidden: [bool; CSS_BORDER_SIDES],
        dotted: bool,
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        if hidden.iter().all(|hidden| !hidden)
            && widths.iter().all(|width| *width == widths[0])
            && colors.iter().all(|color| *color == colors[0])
        {
            return self.append_pattern(paint, widths[0], colors[0], dotted, request, clip);
        }
        let center = self.inset_sides(widths.map(|width| width / 2.0));
        let inner = self.inset_sides(widths);
        for side in 0..CSS_BORDER_SIDES {
            if hidden[side] || widths[side] == 0.0 {
                continue;
            }
            let mut commands = Vec::new();
            self.append_side(inner, side, &mut commands)?;
            let wedge = PathSnapshot::from_commands(commands)
                .map_err(source)?
                .flatten(request.context.flatten)
                .map_err(source)?;
            let next = (side + 1) % CSS_BORDER_SIDES;
            let start =
                -3.0 * std::f64::consts::FRAC_PI_4 + side as f64 * std::f64::consts::FRAC_PI_2;
            let middle = start + std::f64::consts::FRAC_PI_4;
            let end = middle + std::f64::consts::FRAC_PI_4;
            let mut commands = Vec::new();
            center.append_arc(side, start, middle, true, &mut commands)?;
            center.append_arc(next, middle, end, false, &mut commands)?;
            let center_path = PathSnapshot::from_commands(commands)
                .map_err(source)?
                .flatten(request.context.flatten)
                .map_err(source)?;
            let axis = usize::from(side & 1 != 0);
            let straight = if axis == 0 {
                center.width
            } else {
                center.height
            } - center.radii[side][axis]
                - center.radii[next][axis];
            let length = straight
                + std::f64::consts::PI / 8.0
                    * (center.radii[side].iter().sum::<f64>()
                        + center.radii[next].iter().sum::<f64>());
            let path = Self::pattern_path(&center_path, length, widths[side], dotted, request)?;
            let path = path
                .intersected_fill(&wedge, PathFillRule::NonZero, PathFillRule::EvenOdd)
                .map_err(source)?;
            Self::append_flat_fill(paint, path, colors[side], PathFillRule::NonZero, clip)?;
        }
        Ok(())
    }

    fn append_border_fill(
        self,
        paint: &mut CellPaint,
        widths: [f64; CSS_BORDER_SIDES],
        colors: [ProfiledColor; CSS_BORDER_SIDES],
        hidden: [bool; CSS_BORDER_SIDES],
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        let inner = self.inset_sides(widths);
        if hidden.iter().all(|hidden| !hidden) && colors.iter().all(|color| *color == colors[0]) {
            let mut commands = Vec::new();
            self.append_path(&mut commands)?;
            inner.append_path(&mut commands)?;
            return Self::append_fill(
                paint,
                commands,
                colors[0],
                PathFillRule::EvenOdd,
                request,
                clip,
            );
        }
        // Equal colors share one operation so touching corners do not receive
        // multiple alpha applications. Hidden sides participate in neither path.
        for side in 0..CSS_BORDER_SIDES {
            if hidden[side]
                || (0..side).any(|previous| !hidden[previous] && colors[previous] == colors[side])
            {
                continue;
            }
            let mut commands = Vec::new();
            for other in side..CSS_BORDER_SIDES {
                if !hidden[other] && colors[other] == colors[side] {
                    self.append_side(inner, other, &mut commands)?;
                }
            }
            Self::append_fill(
                paint,
                commands,
                colors[side],
                PathFillRule::EvenOdd,
                request,
                clip,
            )?;
        }
        Ok(())
    }

    fn append_path(self, commands: &mut Vec<PathCommand>) -> Result<(), StylePaintError> {
        // An inset axis may collapse while retaining a corner arc. Keep the
        // source path even then; dropping that inner path changes its ring.
        self.append_arc(
            0,
            std::f64::consts::PI,
            3.0 * std::f64::consts::FRAC_PI_2,
            true,
            commands,
        )?;
        self.append_arc(1, -std::f64::consts::FRAC_PI_2, 0.0, false, commands)?;
        self.append_arc(2, 0.0, std::f64::consts::FRAC_PI_2, false, commands)?;
        self.append_arc(
            3,
            std::f64::consts::FRAC_PI_2,
            std::f64::consts::PI,
            false,
            commands,
        )?;
        commands.push(PathCommand::Close);
        Ok(())
    }

    fn guessed_length(self) -> f64 {
        2.0 * (self.width + self.height)
            + (std::f64::consts::FRAC_PI_4 - 1.0) * self.radii.iter().flatten().sum::<f64>()
    }

    fn append_pattern(
        self,
        paint: &mut CellPaint,
        width: f64,
        color: ProfiledColor,
        dotted: bool,
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        let center = self.inset(width / 2.0);
        let mut commands = Vec::new();
        center.append_path(&mut commands)?;
        let flattened = PathSnapshot::from_commands(commands)
            .map_err(source)?
            .flatten(request.context.flatten)
            .map_err(source)?;
        let path = Self::pattern_path(&flattened, center.guessed_length(), width, dotted, request)?;
        Self::append_flat_fill(paint, path, color, PathFillRule::NonZero, clip)
    }

    fn pattern_path(
        flattened: &FlattenedPath,
        length: f64,
        width: f64,
        dotted: bool,
        request: &StyleRenderRequest,
    ) -> Result<FlattenedPath, StylePaintError> {
        if !dotted {
            let count = length / width;
            let dash = if count.fract() == 0.0 {
                width
            } else {
                let count = (count / CSS_BORDER_DASH_PERIOD).round();
                if count == 0.0 {
                    1.0
                } else {
                    length / (CSS_BORDER_DASH_PERIOD * count)
                }
            };
            let options = StrokeOptions {
                width,
                cap: StrokeCap::Square,
                join: StrokeJoin::Miter,
                dash: Some(
                    StrokeDash::new(&[dash, CSS_BORDER_DASH_GAP_RATIO * dash], 0.0)
                        .map_err(source)?,
                ),
                ..Default::default()
            };
            return Ok(StrokeGeometry::prepare(flattened, &options)
                .map_err(source)?
                .into_flattened());
        }
        let count = (0.5 * length / width).round();
        let spacing = if count == 0.0 {
            CSS_BORDER_FALLBACK_DOT_SPACING
        } else {
            length / count
        };
        if !spacing.is_finite() || spacing <= 0.0 {
            return Err(StylePaintError::InvalidGeometry);
        }
        let options = StrokeOptions {
            width,
            cap: StrokeCap::Round,
            ..Default::default()
        };
        let mut commands = Vec::new();
        let mut travelled = 0.0;
        let mut ordinal = 0;
        let mut target = 0.0;
        for edge in flattened.drawing_edges() {
            let dx = edge.end.x() - edge.start.x();
            let dy = edge.end.y() - edge.start.y();
            let distance = dx.hypot(dy);
            while target <= travelled + distance {
                let ratio = if distance == 0.0 {
                    0.0
                } else {
                    ((target - travelled) / distance).clamp(0.0, 1.0)
                };
                let point =
                    PathPoint::new(edge.start.x() + ratio * dx, edge.start.y() + ratio * dy)
                        .map_err(source)?;
                let dot =
                    StrokeGeometry::prepare_cairo_line(point, point, &options).map_err(source)?;
                let next = dot.path().commands();
                commands.extend_from_slice(next);
                ordinal += 1;
                target = ordinal as f64 * spacing;
            }
            travelled += distance;
        }
        PathSnapshot::from_commands(commands)
            .map_err(source)?
            .flatten(request.context.flatten)
            .map_err(source)
    }

    fn append_shaded_ring(
        self,
        paint: &mut CellPaint,
        width: f64,
        color: ProfiledColor,
        raised: bool,
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        let bright_color = css_border_bright_color(color)?;
        if bright_color == color {
            return self.append_ring(paint, width, color, request, clip);
        }
        let inner = self.inset(width);
        for bright in [false, true] {
            let mut commands = Vec::new();
            for side in 0..CSS_BORDER_SIDES {
                let top_left = side == 0 || side == CSS_BORDER_SIDES - 1;
                if (top_left == raised) == bright {
                    self.append_side(inner, side, &mut commands)?;
                }
            }
            Self::append_fill(
                paint,
                commands,
                if bright { bright_color } else { color },
                PathFillRule::EvenOdd,
                request,
                clip,
            )?;
        }
        Ok(())
    }

    fn append_side(
        self,
        inner: Self,
        side: usize,
        commands: &mut Vec<PathCommand>,
    ) -> Result<(), StylePaintError> {
        let next = (side + 1) % CSS_BORDER_SIDES;
        let same = [
            self.y == inner.y,
            self.x + self.width == inner.x + inner.width,
            self.y + self.height == inner.y + inner.height,
            self.x == inner.x,
        ];
        if same[side] {
            return Ok(());
        }
        let middle = -std::f64::consts::FRAC_PI_2 + side as f64 * std::f64::consts::FRAC_PI_2;
        let start = middle
            - if same[(side + CSS_BORDER_SIDES - 1) % CSS_BORDER_SIDES] {
                std::f64::consts::FRAC_PI_2
            } else {
                std::f64::consts::FRAC_PI_4
            };
        let end = middle
            + if same[next] {
                std::f64::consts::FRAC_PI_2
            } else {
                std::f64::consts::FRAC_PI_4
            };
        self.append_arc(side, start, middle, true, commands)?;
        self.append_arc(next, middle, end, false, commands)?;
        inner.append_arc(next, end, middle, false, commands)?;
        inner.append_arc(side, middle, start, false, commands)?;
        commands.push(PathCommand::Close);
        Ok(())
    }

    fn append_arc(
        self,
        corner: usize,
        start: f64,
        end: f64,
        first: bool,
        commands: &mut Vec<PathCommand>,
    ) -> Result<(), StylePaintError> {
        let [rx, ry] = self.radii[corner];
        let x = if corner == 0 || corner == CSS_BORDER_SIDES - 1 {
            self.x + rx
        } else {
            self.x + self.width - rx
        };
        let y = if corner < CSS_BORDER_SIDES / 2 {
            self.y + ry
        } else {
            self.y + self.height - ry
        };
        if rx <= 0.0 || ry <= 0.0 {
            let point = PathPoint::new(x, y).map_err(source)?;
            commands.push(if first {
                PathCommand::Move(point)
            } else {
                PathCommand::Line(point)
            });
            return Ok(());
        }
        let k = 4.0 / 3.0 * ((end - start) / 4.0).tan();
        let (sine_start, cosine_start) = start.sin_cos();
        let (sine_end, cosine_end) = end.sin_cos();
        let begin = PathPoint::new(x + rx * cosine_start, y + ry * sine_start).map_err(source)?;
        let finish = PathPoint::new(x + rx * cosine_end, y + ry * sine_end).map_err(source)?;
        commands.push(if first {
            PathCommand::Move(begin)
        } else {
            PathCommand::Line(begin)
        });
        commands.push(PathCommand::Cubic {
            control_one: PathPoint::new(
                begin.x() - k * rx * sine_start,
                begin.y() + k * ry * cosine_start,
            )
            .map_err(source)?,
            control_two: PathPoint::new(
                finish.x() + k * rx * sine_end,
                finish.y() - k * ry * cosine_end,
            )
            .map_err(source)?,
            end: finish,
        });
        Ok(())
    }

    fn append_fill(
        paint: &mut CellPaint,
        commands: Vec<PathCommand>,
        color: ProfiledColor,
        rule: PathFillRule,
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        if commands.is_empty() {
            return Ok(());
        }
        let path = PathSnapshot::from_commands(commands)
            .map_err(source)?
            .flatten(request.context.flatten)
            .map_err(source)?;
        Self::append_flat_fill(paint, path, color, rule, clip)
    }

    fn append_flat_fill(
        paint: &mut CellPaint,
        path: FlattenedPath,
        color: ProfiledColor,
        rule: PathFillRule,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        if path.fill_edge_count() == 0 {
            return Ok(());
        }
        let fill = VectorFill {
            path: Arc::new(path),
            color,
            rule,
        };
        paint.clipped_fills.push(
            (match clip {
                Some(clip) => fill.with_clip(clip),
                None => fill.unclipped(),
            })
            .into(),
        );
        Ok(())
    }

    fn append_ring(
        self,
        paint: &mut CellPaint,
        width: f64,
        color: ProfiledColor,
        request: &StyleRenderRequest,
        clip: Option<VectorClipRect>,
    ) -> Result<(), StylePaintError> {
        let mut commands = Vec::new();
        self.append_path(&mut commands)?;
        self.inset(width).append_path(&mut commands)?;
        Self::append_fill(paint, commands, color, PathFillRule::EvenOdd, request, clip)
    }
}

fn css_border_bright_color(color: ProfiledColor) -> Result<ProfiledColor, StylePaintError> {
    css_shaded(color, CSS_BORDER_SHADE_FACTOR)
}

fn css_shaded(color: ProfiledColor, factor: f64) -> Result<ProfiledColor, StylePaintError> {
    let [red, green, blue] = color.channels();
    let shaded = crate::style_values::shade(
        crate::color::GdkRgba::new(red, green, blue, color.alpha()),
        factor,
    );
    ProfiledColor::new(
        [shaded.red, shaded.green, shaded.blue],
        shaded.alpha,
        color.profile(),
    )
    .map_err(source)
}

fn css_rectangle_commands(
    [x, y, width, height]: [f64; 4],
    commands: &mut Vec<PathCommand>,
) -> Result<(), StylePaintError> {
    for (index, [px, py]) in [
        [x, y],
        [x + width, y],
        [x + width, y + height],
        [x, y + height],
    ]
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

// Solid builtin-image ink in icon-local logical units; fills use Cairo's default winding rule.
struct CssBuiltinInk {
    fills: Vec<crate::vector_render::VectorPaintFill>,
    flatten: crate::vector_path::FlattenOptions,
    tolerance: f64,
}

impl CssBuiltinInk {
    fn fill(
        &mut self,
        commands: Vec<PathCommand>,
        color: ProfiledColor,
        clip: Option<&FlattenedPath>,
    ) -> Result<(), StylePaintError> {
        if commands.is_empty() {
            return Ok(());
        }
        let mut path = PathSnapshot::from_commands(commands)
            .map_err(StylePaintError::Path)?
            .flatten(self.flatten)
            .map_err(StylePaintError::Path)?;
        if let Some(clip) = clip {
            path = path
                .intersected_fill(clip, PathFillRule::NonZero, PathFillRule::NonZero)
                .map_err(StylePaintError::Path)?;
        }
        if path.fill_edge_count() > 0 {
            self.fills.push(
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

    fn rectangles(
        &mut self,
        rectangles: &[[f64; 4]],
        color: ProfiledColor,
    ) -> Result<(), StylePaintError> {
        let mut commands = Vec::new();
        for rectangle in rectangles {
            css_rectangle_commands(*rectangle, &mut commands)?;
        }
        self.fill(commands, color, None)
    }

    fn line(
        &mut self,
        start: [f64; 2],
        end: [f64; 2],
        width: f64,
        color: ProfiledColor,
    ) -> Result<(), StylePaintError> {
        let options = StrokeOptions {
            width,
            arc_tolerance: self.tolerance,
            ..Default::default()
        };
        let point = |[x, y]: [f64; 2]| PathPoint::new(x, y).map_err(StylePaintError::Path);
        let stroke = StrokeGeometry::prepare_cairo_line(point(start)?, point(end)?, &options)
            .map_err(StylePaintError::Stroke)?;
        self.fills
            .push(VectorFill::from_stroke(stroke, color).into());
        Ok(())
    }

    // Pixel-grid line: horizontal and vertical lines move to pixel centers and gain one pixel.
    fn grid_line(
        &mut self,
        [mut x1, mut y1]: [f64; 2],
        [mut x2, mut y2]: [f64; 2],
        color: ProfiledColor,
    ) -> Result<(), StylePaintError> {
        if y1 == y2 {
            y1 += LEGACY_STROKE_PIXEL_CENTER;
            y2 += LEGACY_STROKE_PIXEL_CENTER;
            x2 += 1.0;
        } else if x1 == x2 {
            x1 += LEGACY_STROKE_PIXEL_CENTER;
            x2 += LEGACY_STROKE_PIXEL_CENTER;
            y2 += 1.0;
        }
        self.line([x1, y1], [x2, y2], CSS_BUILTIN_LINE_WIDTH, color)
    }

    fn dot(
        &mut self,
        [lighter, darker]: [ProfiledColor; 2],
        x: f64,
        y: f64,
        size: i64,
    ) -> Result<(), StylePaintError> {
        if size.clamp(CSS_DOT_SMALL, CSS_DOT_LARGE) == CSS_DOT_SMALL {
            self.rectangles(&[[x, y, 1.0, 1.0], [x + 1.0, y + 1.0, 1.0, 1.0]], lighter)
        } else {
            self.rectangles(&[[x, y, 2.0, 1.0], [x, y, 1.0, 2.0]], lighter)?;
            self.rectangles(
                &[[x + 1.0, y + 1.0, 2.0, 1.0], [x + 2.0, y, 1.0, 2.0]],
                darker,
            )
        }
    }
}

// Exterior size is the truncated smaller side forced odd; pad and interior use integer math.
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

fn css_builtin_check(
    ink: &mut CssBuiltinInk,
    width: f64,
    height: f64,
    inconsistent: bool,
    color: ProfiledColor,
) -> Result<(), StylePaintError> {
    let (exterior, pad, interior) = css_indicator_metrics(width, height, 1);
    let x = -(1 + exterior - width as i64) / 2;
    let y = -(1 + exterior - height as i64) / 2;
    let origin = [(x + pad) as f64, (y + pad) as f64];
    if inconsistent {
        let line = css_indicator_line(interior);
        return ink.rectangles(
            &[[
                origin[0],
                origin[1] + ((1 + interior - line) / 2) as f64,
                interior as f64,
                line as f64,
            ]],
            color,
        );
    }
    let scale = interior as f64 / CSS_CHECK_MARK_UNITS;
    let point = |values: &[f64], index: usize| {
        PathPoint::new(
            origin[0] + values[index] * scale,
            origin[1] + values[index + 1] * scale,
        )
        .map_err(StylePaintError::Path)
    };
    let mut commands = Vec::new();
    for (index, values) in CSS_CHECK_MARK_PATH.iter().enumerate() {
        commands.push(if index == 0 {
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
    let mut clip = Vec::new();
    css_rectangle_commands(
        [
            origin[0],
            origin[1],
            CSS_CHECK_MARK_UNITS * scale,
            CSS_CHECK_MARK_UNITS * scale,
        ],
        &mut clip,
    )?;
    let clip = PathSnapshot::from_commands(clip)
        .map_err(StylePaintError::Path)?
        .flatten(ink.flatten)
        .map_err(StylePaintError::Path)?;
    ink.fill(commands, color, Some(&clip))
}

fn css_builtin_option(
    ink: &mut CssBuiltinInk,
    width: f64,
    height: f64,
    inconsistent: bool,
    color: ProfiledColor,
) -> Result<(), StylePaintError> {
    let (exterior, pad, interior) = css_indicator_metrics(width, height, 2);
    let x = (-(1.0 + exterior as f64 - width) / 2.0) as i64;
    let y = (-(1.0 + exterior as f64 - height) / 2.0) as i64;
    let origin = [(x + pad) as f64, (y + pad) as f64];
    let interior = interior as f64;
    if inconsistent {
        let line = css_indicator_line(interior as i64) as f64;
        return ink.rectangles(
            &[[
                origin[0],
                origin[1] + (interior - line) / 2.0,
                interior,
                line,
            ]],
            color,
        );
    }
    let radius = interior / 2.0;
    let circle = CssRoundedBox {
        x: origin[0],
        y: origin[1],
        width: interior,
        height: interior,
        radii: [[radius; 2]; CSS_BORDER_SIDES],
    };
    let mut commands = Vec::new();
    circle.append_path(&mut commands)?;
    ink.fill(commands, color, None)
}

fn css_builtin_expander(
    ink: &mut CssBuiltinInk,
    width: f64,
    height: f64,
    [horizontal, rtl, expanded]: [bool; 3],
    color: ProfiledColor,
) -> Result<(), StylePaintError> {
    use std::f64::consts::{FRAC_PI_2, PI};

    let progress = if expanded { 1.0 } else { 0.0 };
    let angle = match (horizontal, rtl) {
        (false, false) => FRAC_PI_2 * progress,
        (false, true) => PI - FRAC_PI_2 * progress,
        (true, false) => FRAC_PI_2 - FRAC_PI_2 * progress,
        (true, true) => FRAC_PI_2 + FRAC_PI_2 * progress,
    };
    let line_width = CSS_EXPANDER_LINE_WIDTH as f64;
    let mut overshoot = line_width / 2.0 * (1.0 / CSS_EXPANDER_OVERSHOOT_ANGLE.tan());
    overshoot = if CSS_EXPANDER_LINE_WIDTH % 2 == 1 {
        (LEGACY_STROKE_PIXEL_CENTER + overshoot).ceil() - LEGACY_STROKE_PIXEL_CENTER
    } else {
        overshoot.ceil()
    };
    let mut diameter = CSS_EXPANDER_MINIMUM_DIAMETER.max(width - 2.0 * overshoot) as i64;
    diameter -= 1 - (diameter + CSS_EXPANDER_LINE_WIDTH) % 2;
    let radius = diameter as f64 / 2.0;
    let half = (radius + line_width) / 2.0;
    let vertical = [
        (width / 2.0 - half).floor() + half,
        height / 2.0 - LEGACY_STROKE_PIXEL_CENTER,
    ];
    let horizontal_center = [
        width / 2.0 - LEGACY_STROKE_PIXEL_CENTER,
        (height / 2.0 - half).floor() + half,
    ];
    let center = [
        vertical[0] * (1.0 - progress) + horizontal_center[0] * progress,
        vertical[1] * (1.0 - progress) + horizontal_center[1] * progress,
    ];
    let (sin, cos) = angle.sin_cos();
    let mut commands = Vec::new();
    for (index, [px, py]) in [
        [-radius / 2.0, -radius],
        [radius / 2.0, 0.0],
        [-radius / 2.0, radius],
    ]
    .into_iter()
    .enumerate()
    {
        let point = PathPoint::new(
            center[0] + px * cos - py * sin,
            center[1] + px * sin + py * cos,
        )
        .map_err(StylePaintError::Path)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    commands.push(PathCommand::Close);
    ink.fill(commands, color, None)
}

// Grips square the drawing area against the connected side, then draw shaded diagonal or
// straight one-pixel lines in the source order and colors.
fn css_builtin_grip(
    ink: &mut CssBuiltinInk,
    mut width: f64,
    mut height: f64,
    grip: CssGrip,
    shades: [ProfiledColor; 2],
) -> Result<(), StylePaintError> {
    let [lighter, darker] = shades;
    let mut dx = 0.0;
    let mut dy = 0.0;
    let to_bottom = matches!(
        grip,
        CssGrip::BottomLeft | CssGrip::BottomRight | CssGrip::Bottom
    );
    let to_right = matches!(
        grip,
        CssGrip::Right | CssGrip::TopRight | CssGrip::BottomRight
    );
    let fit_width = !matches!(grip, CssGrip::Top | CssGrip::Bottom);
    let fit_height = !matches!(grip, CssGrip::Left | CssGrip::Right);
    if fit_height && width < height {
        if to_bottom {
            dy = height - width;
        }
        height = width;
    } else if fit_width && height < width {
        if to_right {
            dx = width - height;
        }
        width = height;
    }
    let mut line = |[x1, y1]: [f64; 2], [x2, y2]: [f64; 2], color| {
        ink.grid_line([x1 + dx, y1 + dy], [x2 + dx, y2 + dy], color)
    };
    match grip {
        CssGrip::Left | CssGrip::Right => {
            let mut xi = 0;
            while (xi as f64) < width {
                line([0.0, 0.0], [0.0, height], lighter)?;
                xi += 1;
                line([xi as f64, 0.0], [xi as f64, height], darker)?;
                xi += 2;
            }
        }
        CssGrip::Top | CssGrip::Bottom => {
            let mut yi = 0;
            while (yi as f64) < height {
                line([0.0, yi as f64], [width, yi as f64], lighter)?;
                yi += 1;
                line([0.0, yi as f64], [width, yi as f64], darker)?;
                yi += 2;
            }
        }
        CssGrip::TopLeft | CssGrip::BottomLeft => {
            let top = grip == CssGrip::TopLeft;
            let mut xi = width as i64;
            let mut yi = if top { height as i64 } else { 0 };
            let step = if top { -1 } else { 1 };
            while xi > CSS_GRIP_STEP {
                for color in [darker, darker, lighter] {
                    let (x, y) = (xi as f64, yi as f64);
                    if top {
                        line([x, 0.0], [0.0, y], color)?;
                    } else {
                        line([0.0, y], [x, height], color)?;
                    }
                    xi -= 1;
                    yi += step;
                }
                xi -= CSS_GRIP_STEP - 1;
                yi += step * (CSS_GRIP_STEP - 1);
            }
        }
        CssGrip::TopRight | CssGrip::BottomRight => {
            let top = grip == CssGrip::TopRight;
            let mut xi: i64 = 0;
            let mut yi = if top { height as i64 } else { 0 };
            let step = if top { -1 } else { 1 };
            while (xi as f64) < width - CSS_GRIP_STEP as f64 {
                for color in [lighter, darker, darker] {
                    let (x, y) = (xi as f64, yi as f64);
                    let start = if top { [x, 0.0] } else { [x, height] };
                    line(start, [width, y], color)?;
                    xi += 1;
                    yi += step;
                }
                xi += CSS_GRIP_STEP - 1;
                yi += step * (CSS_GRIP_STEP - 1);
            }
        }
    }
    Ok(())
}

fn css_builtin_icon_ink(
    icon: CssBuiltinIcon,
    [width, height]: [f64; 2],
    [foreground, background]: [ProfiledColor; 2],
    flatten: crate::vector_path::FlattenOptions,
    tolerance: f64,
) -> Result<Vec<crate::vector_render::VectorPaintFill>, StylePaintError> {
    let mut ink = CssBuiltinInk {
        fills: Vec::new(),
        flatten,
        tolerance,
    };
    let shades = [
        css_shaded(background, LEGACY_LIGHTNESS_MULTIPLIER)?,
        css_shaded(background, LEGACY_DARKNESS_MULTIPLIER)?,
    ];
    match icon {
        CssBuiltinIcon::None => {}
        CssBuiltinIcon::Check | CssBuiltinIcon::CheckInconsistent => css_builtin_check(
            &mut ink,
            width,
            height,
            icon == CssBuiltinIcon::CheckInconsistent,
            foreground,
        )?,
        CssBuiltinIcon::Option | CssBuiltinIcon::OptionInconsistent => css_builtin_option(
            &mut ink,
            width,
            height,
            icon == CssBuiltinIcon::OptionInconsistent,
            foreground,
        )?,
        CssBuiltinIcon::Expander {
            horizontal,
            rtl,
            expanded,
        } => css_builtin_expander(
            &mut ink,
            width,
            height,
            [horizontal, rtl, expanded],
            foreground,
        )?,
        CssBuiltinIcon::Grip(grip) => css_builtin_grip(&mut ink, width, height, grip, shades)?,
        CssBuiltinIcon::PaneSeparator => {
            let (along, across) = if width > height {
                (width, height)
            } else {
                (height, width)
            };
            let mut position = (along / 2.0 - CSS_PANE_DOT_SPAN as f64) as i64;
            while position as f64 <= along / 2.0 + CSS_PANE_DOT_SPAN as f64 {
                let cross = across / 2.0 - 1.0;
                let (x, y) = if width > height {
                    (position as f64, cross)
                } else {
                    (cross, position as f64)
                };
                ink.dot(shades, x, y, CSS_DOT_LARGE)?;
                position += CSS_PANE_DOT_STEP;
            }
        }
        CssBuiltinIcon::Handle => {
            let mut y = 0;
            while (y as f64) < height {
                let mut x = 0;
                while (x as f64) < width {
                    ink.dot(shades, x as f64, y as f64, CSS_DOT_SMALL)?;
                    ink.dot(
                        shades,
                        (x + CSS_HANDLE_DOT_OFFSET) as f64,
                        (y + 1) as f64,
                        CSS_DOT_SMALL,
                    )?;
                    x += CSS_HANDLE_COLUMN_STEP;
                }
                y += CSS_HANDLE_ROW_STEP;
            }
        }
        CssBuiltinIcon::Spinner => {
            let steps = crate::spinner::SPINNER_SPOKE_COUNT as u32;
            let half = f64::from(steps / 2);
            let radius = (width / 2.0).min(height / 2.0);
            let center = [width / 2.0, height / 2.0];
            for index in 0..steps {
                let inset = (crate::spinner::SPINNER_INSET_FRACTION * radius).trunc();
                let alpha = 1.0 - f64::from(index) / f64::from(steps);
                let angle = f64::from(index) * std::f64::consts::PI / half;
                let scale = [-angle.sin(), -angle.cos()];
                let color = ProfiledColor::new(
                    foreground.channels(),
                    foreground.alpha() * alpha,
                    foreground.profile(),
                )
                .map_err(source)?;
                ink.line(
                    [
                        center[0] + (radius - inset) * scale[0],
                        center[1] + (radius - inset) * scale[1],
                    ],
                    [center[0] + radius * scale[0], center[1] + radius * scale[1]],
                    crate::spinner::SPINNER_SPOKE_WIDTH,
                    color,
                )?;
            }
        }
    }
    Ok(ink.fills)
}

// Rasterizes a shadow shape at the destination scale, blurs its coverage and returns an
// image fill limited to the region path; the blur padding follows the logical radius.
fn css_blurred_shadow_fill(
    shape: (Arc<FlattenedPath>, PathFillRule),
    region: (Arc<FlattenedPath>, PathFillRule),
    blur_radius: f64,
    color: ProfiledColor,
    scale: crate::scaling::ScaleFactor,
) -> Result<Option<crate::vector_render::VectorPaintFill>, StylePaintError> {
    use crate::surface::{AlphaBlurAxes, AlphaBlurKernel, AlphaMask, RgbaPixel};
    use crate::vector_render::{
        VectorCoverage, VectorImageExtend, VectorImageFilter, VectorImageInterpolation,
        VectorImagePaint, VectorPaint, VectorPaintFill, VectorScene,
    };
    use crate::vector_transform::VectorTransform;

    let Some(bounds) = shape.0.bounds() else {
        return Ok(None);
    };
    let ratio = f64::from(scale.numerator()) / f64::from(scale.denominator());
    let kernel = AlphaBlurKernel::new(blur_radius * ratio).map_err(StylePaintError::AlphaMask)?;
    let padding = f64::from(
        AlphaBlurKernel::new(blur_radius)
            .map_err(StylePaintError::AlphaMask)?
            .padding(),
    ) * ratio;
    let raster = IconRasterBounds::new([
        bounds.minimum().x() * ratio - padding,
        bounds.minimum().y() * ratio - padding,
        bounds.maximum().x() * ratio + padding,
        bounds.maximum().y() * ratio + padding,
    ])?;
    let to_raster = VectorTransform::from_scale(scale)
        .then(
            VectorTransform::translation(-raster.x, -raster.y)
                .map_err(StylePaintError::Transform)?,
        )
        .map_err(StylePaintError::Transform)?;
    let opaque = ProfiledColor::from_pixel(RgbaPixel::BLACK, crate::color::RgbProfile::Srgb);
    let fill = VectorPaintFill {
        path: shape.0,
        paint: VectorPaint::Solid(opaque),
        rule: shape.1,
    }
    .transformed(to_raster)
    .map_err(StylePaintError::Transform)?;
    let scene = VectorScene::prepare_paints(
        raster.dimensions,
        RgbaPixel::TRANSPARENT,
        crate::color::RgbProfile::Srgb,
        VectorCoverage::FourSamples,
        &[fill],
    )
    .map_err(StylePaintError::Vector)?;
    let frame = crate::vector_cpu::render_vector_cpu(&scene).map_err(StylePaintError::Render)?;
    let surface = AlphaMask::from_surface(&frame)
        .blurred(kernel, AlphaBlurAxes::Both)
        .colored(color.to_pixel())
        .map_err(StylePaintError::AlphaMask)?;
    let pixels = Arc::new(ImagePixels::new(surface, color.profile()));
    let crop = PixelRect::new(0, 0, raster.dimensions.width(), raster.dimensions.height())
        .map_err(StylePaintError::Geometry)?;
    let image_to_path = VectorTransform::translation(raster.x, raster.y)
        .and_then(|translation| translation.then(VectorTransform::from_scale(scale.inverse())))
        .map_err(StylePaintError::Transform)?;
    let image = VectorImagePaint::new(
        pixels,
        crop,
        image_to_path,
        VectorImageExtend::Transparent,
        VectorImageFilter::Bilinear,
        VectorImageInterpolation::EncodedSource,
    )
    .map_err(StylePaintError::Image)?;
    Ok(Some(VectorPaintFill {
        path: region.0,
        paint: VectorPaint::Image(image),
        rule: region.1,
    }))
}

fn append_polygon(
    result: &mut CellPaint,
    points: &[[f64; 2]],
    color: ProfiledColor,
    request: &StyleRenderRequest,
    clip: VectorClipRect,
    stroke: bool,
) -> Result<(), StylePaintError> {
    if points.is_empty() {
        return Ok(());
    }
    let mut commands = Vec::with_capacity(points.len() + 1);
    for (index, point) in points.iter().enumerate() {
        let point = PathPoint::new(point[0], point[1]).map_err(source)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    if !stroke {
        commands.push(PathCommand::Close);
    }
    let path = PathSnapshot::from_commands(commands)
        .map_err(source)?
        .flatten(request.context.flatten)
        .map_err(source)?;
    let fill = if stroke {
        let options = StrokeOptions {
            width: 1.0,
            dash: if request.context.state.contains(WidgetPathState::FOCUSED) && points.len() > 2 {
                Some(StrokeDash::new(&DEFAULT_FOCUS_DASH, 0.0).map_err(source)?)
            } else {
                None
            },
            ..Default::default()
        };
        VectorFill::from_stroke(
            StrokeGeometry::prepare(&path, &options).map_err(source)?,
            color,
        )
    } else {
        VectorFill {
            path: Arc::new(path),
            color,
            rule: PathFillRule::NonZero,
        }
    };
    result.clipped_fills.push((fill.with_clip(clip)).into());
    Ok(())
}

// The pixels a line through these points can touch, limited by the caller clip.
fn line_clip(
    points: &[[f64; 2]; 2],
    caller: Option<VectorClipRect>,
) -> Result<VectorClipRect, StylePaintError> {
    let [[x0, y0], [x1, y1]] = *points;
    let left = (x0.min(x1) - 1.0).floor();
    let top = (y0.min(y1) - 1.0).floor();
    let width = ((x0.max(x1) + 1.0).ceil() - left) as u32;
    let height = ((y0.max(y1) + 1.0).ceil() - top) as u32;
    let rect = PixelRect::new(left as i64, top as i64, width, height).map_err(source)?;
    let clip = VectorClipRect::from_rect(rect).map_err(source)?;
    Ok(caller.map_or(clip, |caller| clip.intersection(caller)))
}

fn append_render_line(
    result: &mut CellPaint,
    points: &[[f64; 2]; 2],
    color: ProfiledColor,
    request: &StyleRenderRequest,
    clip: VectorClipRect,
) -> Result<(), StylePaintError> {
    // The square caps extend each end by half the 1 px width along the line.
    let [[x0, y0], [x1, y1]] = *points;
    let length = (x1 - x0).hypot(y1 - y0);
    let (dx, dy) = if length > 0.0 {
        ((x1 - x0) / length * 0.5, (y1 - y0) / length * 0.5)
    } else {
        (0.5, 0.0)
    };
    let start = PathPoint::new(x0 - dx, y0 - dy).map_err(source)?;
    let end = PathPoint::new(x1 + dx, y1 + dy).map_err(source)?;
    let path = PathSnapshot::from_commands(vec![PathCommand::Move(start), PathCommand::Line(end)])
        .map_err(source)?
        .flatten(request.context.flatten)
        .map_err(source)?;
    let options = StrokeOptions {
        width: 1.0,
        ..Default::default()
    };
    let fill = VectorFill::from_stroke(
        StrokeGeometry::prepare(&path, &options).map_err(source)?,
        color,
    );
    result.clipped_fills.push((fill.with_clip(clip)).into());
    Ok(())
}

fn append_frame(
    result: &mut CellPaint,
    request: &StyleRenderRequest,
    color: ProfiledColor,
    width: f64,
    clip: VectorClipRect,
    gapped: bool,
) -> Result<(), StylePaintError> {
    let x = request.bounds.x() as f64;
    let y = request.bounds.y() as f64;
    let w = f64::from(request.bounds.width());
    let h = f64::from(request.bounds.height());
    for (side, [ax, ay, bx, by]) in [
        (StyleSide::Top, [x, y, x + w, y + width]),
        (StyleSide::Bottom, [x, y + h - width, x + w, y + h]),
        (StyleSide::Left, [x, y + width, x + width, y + h - width]),
        (
            StyleSide::Right,
            [x + w - width, y + width, x + w, y + h - width],
        ),
    ] {
        let gap = request.gap.filter(|gap| gapped && gap.side == side);
        if let Some(gap) = gap {
            if matches!(side, StyleSide::Top | StyleSide::Bottom) {
                for (left, right) in [
                    (ax, (x + gap.start).clamp(ax, bx)),
                    ((x + gap.end).clamp(ax, bx), bx),
                ] {
                    append_polygon(
                        result,
                        &[[left, ay], [right, ay], [right, by], [left, by]],
                        color,
                        request,
                        clip,
                        false,
                    )?;
                }
            } else {
                for (top, bottom) in [
                    (ay, (y + gap.start).clamp(ay, by)),
                    ((y + gap.end).clamp(ay, by), by),
                ] {
                    append_polygon(
                        result,
                        &[[ax, top], [bx, top], [bx, bottom], [ax, bottom]],
                        color,
                        request,
                        clip,
                        false,
                    )?;
                }
            }
        } else {
            append_polygon(
                result,
                &[[ax, ay], [bx, ay], [bx, by], [ax, by]],
                color,
                request,
                clip,
                false,
            )?;
        }
    }
    Ok(())
}

// Default class painters forward a primitive to the CSS painter with the owner's context.
macro_rules! default_primitive_painters {
    ($owner:ident: $type:ty => $context:expr; $($name:ident => $primitive:ident),* $(,)?) => {$(
        fn $name(
            &self,
            $owner: $type,
            request: &StyleRenderRequest,
        ) -> Result<CellPaint, StylePaintError> {
            request.paint_default(StylePrimitive::$primitive, $context)
        }
    )*};
}

// Default legacy class painters apply the gtkstyle.c state and detail rules before CSS.
macro_rules! legacy_primitive_painters {
    ($($name:ident => $primitive:ident),* $(,)?) => {$(
        fn $name(
            &self,
            style: &LegacyStyle,
            request: &StyleRenderRequest,
        ) -> Result<CellPaint, StylePaintError> {
            style.draw_css_default(StylePrimitive::$primitive, request)
        }
    )*};
}

// Public painters dispatch to the overridable class method of the same name.
macro_rules! dispatch_to_class {
    ($($name:ident),* $(,)?) => {$(
        pub fn $name(&self, request: &StyleRenderRequest) -> Result<CellPaint, StylePaintError> {
            self.0.class.$name(self, request)
        }
    )*};
}

pub struct LegacyStyleIconRequest<'a> {
    pub source: &'a crate::icon_set::IconSource,
    pub direction: crate::icon_set::IconDirection,
    pub state: crate::icon_set::IconState,
    pub size: crate::icon_set::IconSize,
    pub sizes: &'a crate::icon_set::IconSizes,
    pub widget: Option<&'a crate::widget::WidgetState>,
    pub detail: Option<&'a str>,
}

/// Renders pixels from an existing IconSource and an explicit semantic-size registry; wildcard
/// policy belongs to the source and no widget, file loading or theme fallback is needed.
pub struct StyleIconPixbufRequest<'a> {
    pub source: &'a crate::icon_set::IconSource,
    pub size: crate::icon_set::IconSize,
    pub sizes: &'a crate::icon_set::IconSizes,
}

pub trait LegacyStyleClass {
    fn realize(&self, _style: &LegacyStyle) {}

    fn unrealize(&self, _style: &LegacyStyle) {}

    fn init_from_rc(&self, _style: &LegacyStyle, _rc_style: &RcStyle) {}

    fn set_background(
        &self,
        style: &LegacyStyle,
        window: &crate::gdk_window::GdkWindow,
        state: LegacyStyleState,
    ) -> Result<(), StylePaintError> {
        style.set_background_default(window, state)
    }

    fn render_icon(
        &self,
        style: &LegacyStyle,
        request: &LegacyStyleIconRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        style.render_icon_default(request)
    }

    fn draw_arrow(
        &self,
        style: &LegacyStyle,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        style.draw_arrow_default(request)
    }

    legacy_primitive_painters! {
        draw_box => Box,
        draw_box_gap => BoxGap,
        draw_check => Check,
        draw_expander => Expander,
        draw_extension => Extension,
        draw_flat_box => FlatBox,
        draw_handle => Handle,
        draw_hline => Hline,
        draw_layout => Layout,
        draw_option => Option,
        draw_resize_grip => ResizeGrip,
        draw_shadow => Shadow,
        draw_shadow_gap => ShadowGap,
        draw_slider => Slider,
        draw_vline => Vline,
    }

    fn draw_diamond(
        &self,
        style: &LegacyStyle,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_diamond(style)
    }

    fn draw_focus(
        &self,
        style: &LegacyStyle,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        style.draw_focus_default(request)
    }

    fn draw_spinner(
        &self,
        style: &LegacyStyle,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_spinner(style)
    }

    fn draw_tab(
        &self,
        style: &LegacyStyle,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_tab(style)
    }

    fn clone_style(&self, style: &LegacyStyle) -> Result<LegacyStyle, StylePaintError> {
        style.copy_default()
    }

    fn copy(&self, source: &LegacyStyle, destination: &LegacyStyle) -> Result<(), StylePaintError> {
        destination.copy_values_from(source)
    }
}

struct DefaultLegacyStyleClass;
impl LegacyStyleClass for DefaultLegacyStyleClass {}

// Saved style node for a temporary legacy detail or state; dropping it restores the context.
struct SavedStyle(StyleContext);

impl SavedStyle {
    fn new(context: StyleContext) -> Self {
        context.save();
        Self(context)
    }
}

impl Drop for SavedStyle {
    fn drop(&mut self) {
        let _ = self.0.restore();
    }
}

impl std::ops::Deref for SavedStyle {
    type Target = StyleContext;

    fn deref(&self) -> &StyleContext {
        &self.0
    }
}

fn apply_legacy_detail(context: &StyleContext, detail: &str) -> Result<(), StylePaintError> {
    let classes: &[&str] = match detail {
        "arrow" => &["arrow"],
        "button" => &["button"],
        "buttondefault" => &["button", "default"],
        "calendar" => &["calendar"],
        "cellcheck" => &["cell", "check"],
        "cellradio" => &["cell", "radio"],
        "checkbutton" => &["check"],
        "check" => &["check", "menu"],
        "radiobutton" => &["radio"],
        "option" => &["radio", "menu"],
        "entry" | "entry_bg" => &["entry"],
        "expander" => &["expander"],
        "tooltip" => &["tooltip"],
        "frame" => &["frame"],
        "scrolled_window" => &["scrolled-window"],
        "viewport" | "viewportbin" => &["viewport"],
        name if name.starts_with("trough") => &["trough"],
        "spinbutton" => &["spinbutton"],
        "spinbutton_up" | "spinbutton_down" => &["spinbutton", "button"],
        name if name
            .strip_prefix('h')
            .or_else(|| name.strip_prefix('v'))
            .is_some_and(|suffix| suffix.starts_with("scrollbar_")) =>
        {
            &["button", "scrollbar"]
        }
        "slider" => &["slider", "scrollbar"],
        "vscale" | "hscale" => &["slider", "scale"],
        "menuitem" => &["menuitem", "menu"],
        "menu" => &["popup", "menu"],
        "accellabel" => &["accelerator"],
        "menubar" => &["menubar"],
        "base" => &["background"],
        "bar" | "progressbar" => &["progressbar"],
        "toolbar" => &["toolbar"],
        "handlebox_bin" => &["dock"],
        "notebook" | "tab" => &["notebook"],
        name if name.starts_with("cell") => &["cell"],
        _ => &[],
    };
    for class in classes {
        context.add_class(class)?;
    }
    match detail {
        "spinbutton_up" => {
            context.set_junction_sides(StyleJunctionSides::BOTTOM);
        }
        "spinbutton_down" => {
            context.set_junction_sides(StyleJunctionSides::TOP);
        }
        "tab" => {
            context.add_region("tab", WidgetPathRegionFlags::default())?;
        }
        "cellcheck" | "cellradio" => {}
        name if name.starts_with("cell") => {
            let mut row = WidgetPathRegionFlags::default();
            let mut column = WidgetPathRegionFlags::default();
            let mut ruled = false;
            for token in name.split('_') {
                match token {
                    "even" => row = row.union(WidgetPathRegionFlags::EVEN),
                    "odd" => row = row.union(WidgetPathRegionFlags::ODD),
                    "start" => column = column.union(WidgetPathRegionFlags::FIRST),
                    "end" => column = column.union(WidgetPathRegionFlags::LAST),
                    "sorted" => column = column.union(WidgetPathRegionFlags::SORTED),
                    "ruled" => ruled = true,
                    _ => {}
                }
            }
            if !ruled {
                row = WidgetPathRegionFlags::default();
            }
            context.add_region("row", row)?;
            context.add_region("column", column)?;
        }
        _ => {}
    }
    Ok(())
}

// Select the widget's context (or the style's own) with an optional legacy detail applied.
fn detailed_context(
    style: &LegacyStyle,
    widget: Option<&crate::widget::WidgetState>,
    detail: Option<&str>,
    missing: &'static str,
) -> Result<SavedStyle, StylePaintError> {
    let context = match widget {
        Some(widget) => widget.get_style_context().map_err(source)?,
        None => style
            .get_context()
            .ok_or(StylePaintError::Unsupported(missing))?,
    };
    let saved = SavedStyle::new(context);
    if let Some(detail) = detail {
        apply_legacy_detail(&saved, detail)?;
    }
    Ok(saved)
}

struct LegacyBackgroundBinding {
    context: StyleContext,
    handler: HandlerId,
}

impl Drop for LegacyBackgroundBinding {
    fn drop(&mut self) {
        self.context.disconnect_changed(self.handler);
    }
}

fn legacy_color_index(state: LegacyStyleState) -> Result<usize, StylePaintError> {
    match state {
        LegacyStyleState::Normal => Ok(0),
        LegacyStyleState::Active => Ok(1),
        LegacyStyleState::Prelight => Ok(2),
        LegacyStyleState::Selected => Ok(3),
        LegacyStyleState::Insensitive => Ok(4),
        LegacyStyleState::Inconsistent | LegacyStyleState::Focused => {
            Err(StylePaintError::Unsupported("legacy style color state"))
        }
    }
}

fn legacy_average(first: [u16; 3], second: [u16; 3]) -> [u16; 3] {
    std::array::from_fn(|index| ((u32::from(first[index]) + u32::from(second[index])) / 2) as u16)
}

fn legacy_rgb16(color: ProfiledColor) -> [u16; 3] {
    color
        .convert(crate::color::RgbProfile::Srgb)
        .color
        .channels()
        .map(|channel| (channel * f64::from(u16::MAX)).trunc() as u16)
}

type LegacyPalette<T> = [T; LEGACY_STYLE_COLOR_STATES];

struct LegacyStyleInner {
    context: RefCell<Option<StyleContext>>,
    backgrounds: RefCell<LegacyPalette<Option<crate::gdk_window::GdkBackgroundPattern>>>,
    background_colors: Cell<LegacyPalette<[u16; 3]>>,
    bevel_colors: Cell<LegacyPalette<LegacyBevelColors>>,
    foreground_colors: Cell<LegacyPalette<[u16; 3]>>,
    base_colors: Cell<LegacyPalette<[u16; 3]>>,
    text_colors: Cell<LegacyPalette<[u16; 3]>>,
    font: RefCell<Option<crate::text_attributes::TextFontDescription>>,
    thickness: Cell<[i32; 2]>,
    white_color: Cell<[u16; 3]>,
    // The context's values changed (or were never read) since the last palette refresh.
    stale: Cell<bool>,
    background_binding: RefCell<Option<LegacyBackgroundBinding>>,
    properties: RefCell<StyleProperties>,
    class: Rc<dyn LegacyStyleClass>,
    realize: Signal<LegacyStyle>,
    unrealize: Signal<LegacyStyle>,
}

#[derive(Clone)]
pub struct LegacyStyle(Rc<LegacyStyleInner>);

impl Default for LegacyStyle {
    fn default() -> Self {
        Self::new()
    }
}

struct LegacyStyleDefaultsInner {
    fallback: LegacyStyle,
    screens: RefCell<Vec<(crate::gdk_desktop::GdkScreen, LegacyStyle)>>,
    selected: RefCell<Option<crate::gdk_desktop::GdkScreen>>,
    manager: Option<crate::gdk_desktop::GdkNativeDisplayManager>,
    environment: RefCell<Option<crate::style_context::StyleEnvironment>>,
    types: crate::widget_path::WidgetPathTypes,
}

// One explicit runtime authority replaces the process mutable singleton; screen keys use display
// identity plus screen number. No screen/theme discovery or I/O occurs here.
#[derive(Clone)]
pub struct LegacyStyleDefaults(Rc<LegacyStyleDefaultsInner>);

impl Default for LegacyStyleDefaults {
    fn default() -> Self {
        Self::new()
    }
}

impl LegacyStyleDefaults {
    pub fn new() -> Self {
        Self::with_manager(None)
    }

    pub fn with_display_manager(manager: &crate::gdk_desktop::GdkNativeDisplayManager) -> Self {
        Self::with_manager(Some(manager.clone()))
    }

    pub(crate) fn font_resolution(&self) -> Option<f64> {
        self.0
            .manager
            .as_ref()?
            .get_default_screen()
            .map(|screen| screen.get_resolution())
    }

    fn with_manager(manager: Option<crate::gdk_desktop::GdkNativeDisplayManager>) -> Self {
        Self(Rc::new(LegacyStyleDefaultsInner {
            fallback: LegacyStyle::new(),
            screens: RefCell::new(Vec::new()),
            selected: RefCell::new(None),
            manager,
            environment: RefCell::new(None),
            types: crate::widget_path::WidgetPathTypes::new(),
        }))
    }

    /// The environment that admits each screen's providers to new styles; GtkInitialization
    /// installs its own, so styles see the settings theme and application providers.
    pub fn set_style_environment(
        &self,
        environment: Option<&crate::style_context::StyleEnvironment>,
    ) {
        self.0.environment.replace(environment.cloned());
    }

    /// gtk_style_new: a style whose context has the path [GtkWidget] on the default screen (the
    /// selected one, else the display manager's), so its fields follow that screen's providers.
    pub fn style_new(&self) -> Result<LegacyStyle, StylePaintError> {
        let screen = self
            .0
            .selected
            .borrow()
            .clone()
            .or_else(|| {
                self.0.manager.as_ref().and_then(|manager| {
                    manager.get_default_screen().map(|screen| screen.identity())
                })
            })
            .filter(|screen| !screen.display().is_closed());
        let types = &self.0.types;
        let widget_type = match types.lookup(LEGACY_WIDGET_TYPE) {
            Some(type_) => type_,
            None => types.register(LEGACY_WIDGET_TYPE, None).map_err(source)?,
        };
        let path = WidgetPath::new();
        path.append_type(&widget_type).map_err(source)?;
        let context = StyleContext::new_standalone()?;
        if let Some(screen) = &screen {
            context.set_screen(Some(screen), self.0.environment.borrow().as_ref());
        }
        context.set_path(&path)?;
        Ok(LegacyStyle::with_context(&context))
    }

    pub fn set_default_screen(
        &self,
        screen: Option<&crate::gdk_desktop::GdkScreen>,
    ) -> Result<(), StylePaintError> {
        if screen.is_some_and(|screen| screen.display().is_closed()) {
            return Err(StylePaintError::Unsupported("closed default screen"));
        }
        self.0.selected.replace(screen.cloned());
        Ok(())
    }

    pub fn get_default_style(&self) -> LegacyStyle {
        let screen = self
            .0
            .selected
            .borrow()
            .clone()
            .or_else(|| {
                self.0.manager.as_ref().and_then(|manager| {
                    manager.get_default_screen().map(|screen| screen.identity())
                })
            })
            .filter(|screen| !screen.display().is_closed());
        let Some(screen) = screen else {
            return self.0.fallback.clone();
        };
        let screens = self.0.screens.borrow();
        if let Some((_, style)) = screens
            .iter()
            .find(|(key, _)| key.display() == screen.display() && key.number() == screen.number())
        {
            return style.clone();
        }
        drop(screens);
        // gtk_widget_get_default_style: one gtk_style_new per screen, so it has a context.
        let style = self.style_new().unwrap_or_else(|_| LegacyStyle::new());
        self.0.screens.borrow_mut().push((screen, style.clone()));
        style
    }

    pub fn shares_service_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn owns_style(&self, style: &LegacyStyle) -> bool {
        Rc::ptr_eq(&self.0.fallback.0, &style.0)
            || self
                .0
                .screens
                .borrow()
                .iter()
                .any(|(_, own)| Rc::ptr_eq(&own.0, &style.0))
    }
}

pub fn widget_get_default_style(defaults: &LegacyStyleDefaults) -> LegacyStyle {
    defaults.get_default_style()
}

impl LegacyStyle {
    pub fn shares_style_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// A context-less style (no context property): gtk_style_init palette, Sans 10, thickness 2.
    /// LegacyStyleDefaults::style_new is gtk_style_new, with a default-screen context.
    pub fn new() -> Self {
        Self::with_class(None, Rc::new(DefaultLegacyStyleClass))
    }

    pub fn with_context(context: &StyleContext) -> Self {
        Self::with_class(Some(context), Rc::new(DefaultLegacyStyleClass))
    }

    pub fn with_class(context: Option<&StyleContext>, class: Rc<dyn LegacyStyleClass>) -> Self {
        Self(Rc::new(LegacyStyleInner {
            context: RefCell::new(context.cloned()),
            backgrounds: RefCell::new(std::array::from_fn(|_| None)),
            background_colors: Cell::new(LEGACY_BACKGROUND_DEFAULTS),
            bevel_colors: Cell::new(
                LEGACY_BACKGROUND_DEFAULTS.map(LegacyBevelColors::from_background),
            ),
            foreground_colors: Cell::new(LEGACY_FOREGROUND_DEFAULTS),
            base_colors: Cell::new(LEGACY_BASE_DEFAULTS),
            text_colors: Cell::new(LEGACY_TEXT_DEFAULTS),
            font: RefCell::new(
                crate::text_attributes::TextFontDescriptionValue::from_string(LEGACY_DEFAULT_FONT)
                    .ok()
                    .map(|value| value.description),
            ),
            thickness: Cell::new([LEGACY_DEFAULT_THICKNESS; 2]),
            white_color: Cell::new([u16::MAX; 3]),
            stale: Cell::new(context.is_some()),
            background_binding: RefCell::new(None),
            properties: RefCell::new(StyleProperties::new(
                StylePropertyRegistry::with_paint_properties(),
            )),
            class,
            realize: Signal::new(),
            unrealize: Signal::new(),
        }))
    }

    pub fn get_context(&self) -> Option<StyleContext> {
        self.0.context.borrow().clone()
    }

    pub fn has_context(&self) -> bool {
        self.0.context.borrow().is_some()
    }

    // Refresh the palette from the context when its values changed since the last read, so
    // explicit field writes last until the next context change.
    fn synchronize(&self) -> Result<(), StylePaintError> {
        if self.0.stale.get() {
            self.refresh_background_patterns()?;
        }
        Ok(())
    }

    fn update_palette<T: Copy>(
        &self,
        cell: &Cell<LegacyPalette<T>>,
        state: LegacyStyleState,
        value: T,
    ) -> Result<(), StylePaintError> {
        let index = legacy_color_index(state)?;
        self.synchronize()?;
        let mut palette = cell.get();
        palette[index] = value;
        cell.set(palette);
        Ok(())
    }

    fn read_palette<T: Copy>(
        &self,
        cell: &Cell<LegacyPalette<T>>,
        state: LegacyStyleState,
    ) -> Result<T, StylePaintError> {
        let index = legacy_color_index(state)?;
        self.synchronize()?;
        Ok(cell.get()[index])
    }

    pub fn get_bevel_colors(
        &self,
        state: LegacyStyleState,
    ) -> Result<LegacyBevelColors, StylePaintError> {
        self.read_palette(&self.0.bevel_colors, state)
    }

    pub fn set_bevel_colors(
        &self,
        state: LegacyStyleState,
        colors: LegacyBevelColors,
    ) -> Result<(), StylePaintError> {
        self.update_palette(&self.0.bevel_colors, state, colors)
    }

    /// Raw legacy fields copy with the style. Context refresh updates foregrounds
    /// and restores white.
    pub fn get_foreground_color(
        &self,
        state: LegacyStyleState,
    ) -> Result<[u16; 3], StylePaintError> {
        self.read_palette(&self.0.foreground_colors, state)
    }

    pub fn set_foreground_color(
        &self,
        state: LegacyStyleState,
        color: [u16; 3],
    ) -> Result<(), StylePaintError> {
        self.update_palette(&self.0.foreground_colors, state, color)
    }

    pub fn get_white_color(&self) -> Result<[u16; 3], StylePaintError> {
        self.synchronize()?;
        Ok(self.0.white_color.get())
    }

    pub fn set_white_color(&self, color: [u16; 3]) -> Result<(), StylePaintError> {
        self.synchronize()?;
        self.0.white_color.set(color);
        Ok(())
    }

    pub fn set_background(
        &self,
        window: &crate::gdk_window::GdkWindow,
        state: LegacyStyleState,
    ) -> Result<(), StylePaintError> {
        self.0.class.set_background(self, window, state)
    }

    pub fn get_background_pattern(
        &self,
        state: LegacyStyleState,
    ) -> Result<Option<crate::gdk_window::GdkBackgroundPattern>, StylePaintError> {
        let index = legacy_color_index(state)?;
        self.synchronize()?;
        Ok(self.0.backgrounds.borrow()[index].clone())
    }

    pub fn set_background_pattern(
        &self,
        state: LegacyStyleState,
        pattern: Option<crate::gdk_window::GdkBackgroundPattern>,
    ) -> Result<(), StylePaintError> {
        let index = legacy_color_index(state)?;
        self.synchronize()?;
        self.0.backgrounds.borrow_mut()[index] = pattern;
        Ok(())
    }

    // Observe value changes of the current context; a replaced context drops the old observer.
    fn bind_background_context(&self) -> Result<(), StylePaintError> {
        let context = self.get_context();
        if self
            .0
            .background_binding
            .borrow()
            .as_ref()
            .map(|binding| binding.context.id())
            == context.as_ref().map(StyleContext::id)
        {
            return Ok(());
        }
        let binding = match context {
            Some(context) => {
                let weak = Rc::downgrade(&self.0);
                let handler = context.connect_changed(move |_| {
                    if let Some(inner) = weak.upgrade() {
                        inner.stale.set(true);
                    }
                });
                Some(LegacyBackgroundBinding { context, handler })
            }
            None => None,
        };
        self.0.background_binding.replace(binding);
        Ok(())
    }

    /// gtk_style_update_from_context: bg/fg without the entry class, base/text with it, a near
    /// transparent color from the gtkstyle-fallback query; font and padding use the context state.
    pub fn refresh_background_patterns(&self) -> Result<(), StylePaintError> {
        self.bind_background_context()?;
        let Some(context) = self.get_context() else {
            self.0.stale.set(false);
            return Ok(());
        };
        let source = context.capture()?;
        let query = |flags: WidgetPathState,
                     remove: &[&str],
                     add: &[&str]|
         -> Result<[[u16; 3]; 2], StylePaintError> {
            let ordinary = source.computed_for_state_classes(flags, remove, add)?;
            let mut fallback_classes = add.to_vec();
            fallback_classes.push(LEGACY_STYLE_FALLBACK_CLASS);
            let fallback = |pick: fn(&crate::css::CssComputedStyle) -> ProfiledColor| {
                let color = pick(&ordinary);
                if color.alpha() > LEGACY_COLOR_MIN_ALPHA {
                    return Ok(legacy_rgb16(color));
                }
                let style = source.computed_for_state_classes(flags, remove, &fallback_classes)?;
                Ok::<_, StylePaintError>(legacy_rgb16(pick(&style)))
            };
            Ok([
                fallback(|style| style.background)?,
                fallback(|style| style.color)?,
            ])
        };
        let mut colors = [[0; 3]; LEGACY_STYLE_COLOR_STATES];
        let mut foregrounds = colors;
        let mut bases = colors;
        let mut texts = colors;
        for (index, flags) in LEGACY_STYLE_COLOR_FLAGS.into_iter().enumerate() {
            [colors[index], foregrounds[index]] = query(flags, &[LEGACY_STYLE_ENTRY_CLASS], &[])?;
            [bases[index], texts[index]] = query(flags, &[], &[LEGACY_STYLE_ENTRY_CLASS])?;
        }
        let state = context.get_state();
        let font = context.get_font(state)?;
        let padding = context.get_padding(state)?;
        self.0.background_colors.set(colors);
        self.0.foreground_colors.set(foregrounds);
        self.0.base_colors.set(bases);
        self.0.text_colors.set(texts);
        if font.is_some() {
            self.0.font.replace(font);
        }
        self.0
            .thickness
            .set([i32::from(padding.left), i32::from(padding.top)]);
        self.0.white_color.set([u16::MAX; 3]);
        self.0
            .bevel_colors
            .set(colors.map(LegacyBevelColors::from_background));
        self.0.backgrounds.replace(colors.map(|[red, green, blue]| {
            Some(crate::gdk_window::GdkBackgroundPattern::rgb16(
                red, green, blue,
            ))
        }));
        self.0.stale.set(false);
        Ok(())
    }

    pub fn get_base_color(&self, state: LegacyStyleState) -> Result<[u16; 3], StylePaintError> {
        self.read_palette(&self.0.base_colors, state)
    }

    pub fn set_base_color(
        &self,
        state: LegacyStyleState,
        color: [u16; 3],
    ) -> Result<(), StylePaintError> {
        self.update_palette(&self.0.base_colors, state, color)
    }

    pub fn get_text_color(&self, state: LegacyStyleState) -> Result<[u16; 3], StylePaintError> {
        self.read_palette(&self.0.text_colors, state)
    }

    pub fn set_text_color(
        &self,
        state: LegacyStyleState,
        color: [u16; 3],
    ) -> Result<(), StylePaintError> {
        self.update_palette(&self.0.text_colors, state, color)
    }

    /// The text_aa field: the channel average of text and base, as the context refresh sets it.
    pub fn get_text_aa_color(&self, state: LegacyStyleState) -> Result<[u16; 3], StylePaintError> {
        let text = self.get_text_color(state)?;
        let base = self.get_base_color(state)?;
        Ok(legacy_average(text, base))
    }

    /// The mid field: the channel average of the light and dark bevel colors.
    pub fn get_mid_color(&self, state: LegacyStyleState) -> Result<[u16; 3], StylePaintError> {
        let bevel = self.get_bevel_colors(state)?;
        Ok(legacy_average(bevel.light, bevel.dark))
    }

    /// The font_desc field: Sans 10 until a context supplies its font.
    pub fn get_font(
        &self,
    ) -> Result<Option<crate::text_attributes::TextFontDescription>, StylePaintError> {
        self.synchronize()?;
        Ok(self.0.font.borrow().clone())
    }

    /// The xthickness and ythickness fields: 2 until a context supplies its left and top padding.
    pub fn get_thickness(&self) -> Result<[i32; 2], StylePaintError> {
        self.synchronize()?;
        Ok(self.0.thickness.get())
    }

    pub fn set_background_default(
        &self,
        window: &crate::gdk_window::GdkWindow,
        state: LegacyStyleState,
    ) -> Result<(), StylePaintError> {
        let pattern = self.get_background_pattern(state)?;
        window
            .set_background_pattern(pattern.as_ref())
            .map_err(|error| StylePaintError::Window(Box::new(error)))
    }

    pub fn render_icon(
        &self,
        request: &LegacyStyleIconRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        self.0.class.render_icon(self, request)
    }

    pub fn render_icon_default(
        &self,
        request: &LegacyStyleIconRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        let saved = detailed_context(self, request.widget, request.detail, "icon style context")?;
        let flags = match request.state {
            crate::icon_set::IconState::Prelight => WidgetPathState::PRELIGHT,
            crate::icon_set::IconState::Insensitive => WidgetPathState::INSENSITIVE,
            _ => WidgetPathState::NORMAL,
        };
        saved.set_state_flags(flags);
        request
            .source
            .render_icon_pixbuf(&saved, request.size, request.sizes)
            .map_err(source)
    }

    pub fn properties(&self) -> StyleProperties {
        self.get_context().map_or_else(
            || self.0.properties.borrow().clone(),
            |context| context.style_properties(),
        )
    }

    pub fn get_style_property(
        &self,
        property: &str,
        state: WidgetPathState,
    ) -> Result<StyleValue, StylePaintError> {
        // gtk_style_get peeks widget style properties through the context's cascade, CSS
        // -Owner-name declarations included; other names stay legacy StyleProperties.
        if let Some(context) = self.get_context() {
            let installed = context.widget().is_some_and(|widget| {
                widget
                    .style_class()
                    .style_property_owner(property)
                    .is_some()
            });
            if installed {
                return context
                    .get_style_property(property)
                    .map_err(StylePaintError::from);
            }
        }
        self.properties()
            .get_property(property, state)
            .map_err(source)
    }

    pub fn get(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<StyleValue>, StylePaintError> {
        properties
            .iter()
            .map(|property| self.get_style_property(property, state))
            .collect()
    }

    pub fn get_valist(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<StyleValue>, StylePaintError> {
        self.get(state, properties)
    }

    /// gtk_style_lookup_color asks the style context; a context-less style its own colours.
    pub fn lookup_color(&self, name: &str) -> Result<Option<ProfiledColor>, StylePaintError> {
        if let Some(context) = self.get_context() {
            return context.lookup_color(name).map_err(StylePaintError::from);
        }
        let properties = self.properties();
        properties
            .lookup_color(name)
            .map(|color| {
                color
                    .resolve(Some(&properties))
                    .map_err(source)?
                    .to_profiled(crate::color::RgbProfile::Srgb)
                    .map_err(source)
            })
            .transpose()
    }

    pub fn lookup_icon_set(
        &self,
        stock_id: &str,
    ) -> Result<Option<crate::icon_set::IconSet>, StylePaintError> {
        Ok(self
            .get_context()
            .and_then(|context| context.lookup_icon_set(stock_id)))
    }

    fn copy_default(&self) -> Result<Self, StylePaintError> {
        Ok(Self::with_class(
            self.get_context().as_ref(),
            self.0.class.clone(),
        ))
    }

    fn copy_values_from(&self, source_style: &LegacyStyle) -> Result<(), StylePaintError> {
        if self.shares_style_with(source_style) {
            return Ok(());
        }
        let properties = StyleProperties::new(StylePropertyRegistry::with_paint_properties());
        properties
            .merge(&source_style.properties(), true)
            .map_err(source)?;
        let from = &source_style.0;
        self.0.properties.replace(properties);
        self.0.context.replace(source_style.get_context());
        self.0
            .backgrounds
            .replace(from.backgrounds.borrow().clone());
        self.0.background_colors.set(from.background_colors.get());
        self.0.bevel_colors.set(from.bevel_colors.get());
        self.0.foreground_colors.set(from.foreground_colors.get());
        self.0.base_colors.set(from.base_colors.get());
        self.0.text_colors.set(from.text_colors.get());
        self.0.font.replace(from.font.borrow().clone());
        self.0.thickness.set(from.thickness.get());
        self.0.white_color.set(from.white_color.get());
        self.0.stale.set(from.stale.get());
        self.bind_background_context()
    }

    /// gtk_style_apply_default_background: background[state], else bg[state], fills the window
    /// rectangle (GTK's parent recursion keeps style and state, ending in that same fill).
    pub fn apply_default_background(
        &self,
        _window: &crate::gdk_window::GdkWindow,
        state: LegacyStyleState,
        area: crate::geometry::GdkRectangle,
        clip: Option<VectorClipRect>,
        flatten: crate::vector_path::FlattenOptions,
    ) -> Result<CellPaint, StylePaintError> {
        use crate::vector_render::{
            VectorImageExtend, VectorImageFilter, VectorImageInterpolation, VectorImagePaint,
            VectorPaint, VectorPaintFill,
        };

        if area.width == 0 || area.height == 0 {
            return Ok(CellPaint::default());
        }
        let (x, width) = (f64::from(area.x), f64::from(area.width));
        let (y, height) = (f64::from(area.y), f64::from(area.height));
        let bounds = LogicalRect {
            x: x.min(x + width),
            y: y.min(y + height),
            width: width.abs(),
            height: height.abs(),
        };
        let paint = match self.get_background_pattern(state)? {
            None => VectorPaint::Solid(legacy_rgb16_color(
                self.read_palette(&self.0.background_colors, state)?,
                1.0,
            )?),
            Some(pattern) => match (pattern.rgba_color(), pattern.surface_source()) {
                (Some(color), _) => VectorPaint::Solid(
                    ProfiledColor::new(
                        [color.red, color.green, color.blue],
                        color.alpha,
                        crate::color::RgbProfile::Srgb,
                    )
                    .map_err(source)?,
                ),
                (None, Some((surface, pattern_to_window, extend))) => {
                    let dimensions = surface.dimensions();
                    if dimensions.width() == 0 || dimensions.height() == 0 {
                        return Ok(CellPaint::default());
                    }
                    let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())
                        .map_err(source)?;
                    let extend = match extend {
                        crate::gdk_window::GdkPatternExtend::None => VectorImageExtend::Transparent,
                        crate::gdk_window::GdkPatternExtend::Pad => VectorImageExtend::Pad,
                        crate::gdk_window::GdkPatternExtend::Repeat => VectorImageExtend::Repeat,
                        crate::gdk_window::GdkPatternExtend::Reflect => VectorImageExtend::Reflect,
                    };
                    VectorPaint::Image(
                        VectorImagePaint::new(
                            Arc::new(ImagePixels::new(
                                surface.clone(),
                                crate::color::RgbProfile::Srgb,
                            )),
                            crop,
                            pattern_to_window,
                            extend,
                            VectorImageFilter::Bilinear,
                            VectorImageInterpolation::EncodedSource,
                        )
                        .map_err(StylePaintError::Image)?,
                    )
                }
                (None, None) => return Err(StylePaintError::Unsupported("background pattern")),
            },
        };
        let fill = VectorPaintFill {
            path: rectangular_path(bounds, flatten)?,
            paint,
            rule: PathFillRule::NonZero,
        };
        Ok(CellPaint {
            clipped_fills: vec![match clip {
                Some(clip) => fill.with_clip(clip),
                None => fill.unclipped(),
            }],
        })
    }

    pub fn copy(&self) -> Result<Self, StylePaintError> {
        let result = self.0.class.clone_style(self)?;
        self.copy_into(&result)?;
        Ok(result)
    }

    pub fn attach(&self, _window: &crate::gdk_window::GdkWindow) -> Self {
        self.clone()
    }

    pub fn detach(&self) {}

    /// Run the class realize handler, then the realize signal.
    pub fn realize(&self) {
        self.0.class.realize(self);
        self.0.realize.emit(self);
    }

    pub fn unrealize(&self) {
        self.0.class.unrealize(self);
        self.0.unrealize.emit(self);
    }

    pub fn init_from_rc(&self, rc_style: &RcStyle) {
        self.0.class.init_from_rc(self, rc_style);
    }

    pub fn connect_realize(&self, callback: impl Fn(&LegacyStyle) + 'static) -> HandlerId {
        self.0.realize.connect(callback)
    }

    pub fn connect_unrealize(&self, callback: impl Fn(&LegacyStyle) + 'static) -> HandlerId {
        self.0.unrealize.connect(callback)
    }

    pub fn disconnect_realize(&self, id: HandlerId) -> bool {
        self.0.realize.disconnect(id)
    }

    pub fn disconnect_unrealize(&self, id: HandlerId) -> bool {
        self.0.unrealize.disconnect(id)
    }

    pub fn copy_into(&self, destination: &LegacyStyle) -> Result<(), StylePaintError> {
        self.0.class.copy(self, destination)
    }

    dispatch_to_class! {
        draw_arrow,
        draw_box,
        draw_box_gap,
        draw_check,
        draw_expander,
        draw_extension,
        draw_flat_box,
        draw_focus,
        draw_handle,
        draw_hline,
        draw_layout,
        draw_option,
        draw_resize_grip,
        draw_shadow,
        draw_shadow_gap,
        draw_slider,
    }

    pub fn draw_arrow_default(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        use crate::misc::ArrowType;

        if request.arrow == ArrowType::None {
            return Ok(CellPaint::default());
        }
        if request.logical_bounds.is_some() {
            return Err(StylePaintError::Unsupported(
                "fractional legacy arrow coordinates",
            ));
        }
        let bounds = request.legacy_rectangle()?;
        let (angle, size) = match request.arrow {
            ArrowType::Up => (0.0, bounds.width),
            ArrowType::Right => (std::f64::consts::FRAC_PI_2, bounds.height),
            ArrowType::Down => (std::f64::consts::PI, bounds.width),
            ArrowType::Left => (
                std::f64::consts::PI + std::f64::consts::FRAC_PI_2,
                bounds.height,
            ),
            ArrowType::None => unreachable!("empty legacy arrow returned before context selection"),
        };
        let saved = detailed_context(
            self,
            request.legacy_widget.as_ref(),
            request.legacy_detail.as_deref(),
            "legacy arrow style context",
        )?;
        let flags = match request.legacy_state {
            LegacyStyleState::Active => WidgetPathState::ACTIVE,
            LegacyStyleState::Prelight => WidgetPathState::PRELIGHT,
            LegacyStyleState::Selected => WidgetPathState::SELECTED,
            LegacyStyleState::Insensitive => WidgetPathState::INSENSITIVE,
            _ => WidgetPathState::NORMAL,
        };
        saved.set_state_flags(flags);
        let mut drawing = request.clone();
        drawing.angle = angle;
        drawing.context.state = flags;
        // The source chooses one allocation dimension by direction and
        // passes a square at the original origin, ignoring fill and shadow.
        drawing.logical_bounds = Some(LogicalRect {
            x: f64::from(bounds.x),
            y: f64::from(bounds.y),
            width: f64::from(size),
            height: f64::from(size),
        });
        drawing.paint_css_arrow(&saved)
    }

    /// GTK3 default legacy painter: detail classes, state and shadow flags reach the widget or
    /// style context before the CSS renderer draws; without a context the palette paints.
    pub fn draw_css_default(
        &self,
        primitive: StylePrimitive,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        use crate::frame::FrameShadowType;

        if matches!(primitive, StylePrimitive::Hline | StylePrimitive::Vline) {
            return request.paint_default(primitive, self.get_context().as_ref());
        }
        if request.legacy_widget.is_none() && !self.has_context() {
            return request.paint_default(primitive, None);
        }
        let gapped_shadow = matches!(
            primitive,
            StylePrimitive::Shadow | StylePrimitive::ShadowGap
        );
        if gapped_shadow && request.shadow == FrameShadowType::None {
            return Ok(CellPaint::default());
        }
        if request.logical_bounds.is_some() {
            return Err(StylePaintError::Unsupported(
                "fractional legacy primitive coordinates",
            ));
        }
        let saved = detailed_context(
            self,
            request.legacy_widget.as_ref(),
            request.legacy_detail.as_deref(),
            "legacy style context",
        )?;
        let mut bounds = request.legacy_rectangle()?;
        let state = request.legacy_state;
        let state_flags = |active: bool, focused: bool| match state {
            LegacyStyleState::Active if active => WidgetPathState::ACTIVE,
            LegacyStyleState::Prelight => WidgetPathState::PRELIGHT,
            LegacyStyleState::Selected => WidgetPathState::SELECTED,
            LegacyStyleState::Insensitive => WidgetPathState::INSENSITIVE,
            LegacyStyleState::Focused if focused => WidgetPathState::FOCUSED,
            _ => WidgetPathState::NORMAL,
        };
        let flags = match primitive {
            StylePrimitive::Shadow => None,
            StylePrimitive::FlatBox => Some(state_flags(true, true)),
            StylePrimitive::Box if request.shadow == FrameShadowType::In => {
                Some(state_flags(true, false).union(WidgetPathState::ACTIVE))
            }
            StylePrimitive::Box
            | StylePrimitive::BoxGap
            | StylePrimitive::ShadowGap
            | StylePrimitive::Extension => Some(state_flags(true, false)),
            StylePrimitive::Check | StylePrimitive::Option => {
                Some(state_flags(false, false).union(match request.shadow {
                    FrameShadowType::In => WidgetPathState::ACTIVE,
                    FrameShadowType::EtchedIn => WidgetPathState::INCONSISTENT,
                    _ => WidgetPathState::NORMAL,
                }))
            }
            StylePrimitive::Expander => {
                saved.add_class(CSS_STYLE_CLASS_EXPANDER)?;
                let size = match (
                    &request.legacy_widget,
                    saved.get_style_property(LEGACY_EXPANDER_SIZE_PROPERTY),
                ) {
                    (Some(_), Ok(StyleValue::Number(size)))
                        if size.is_finite()
                            && size >= f64::from(i32::MIN)
                            && size <= f64::from(i32::MAX) =>
                    {
                        size as i32
                    }
                    _ => LEGACY_EXPANDER_DEFAULT_SIZE,
                };
                let offset = |origin: i32| {
                    origin
                        .checked_sub(size / 2)
                        .ok_or(StylePaintError::InvalidGeometry)
                };
                bounds = crate::geometry::GdkRectangle {
                    x: offset(bounds.x)?,
                    y: offset(bounds.y)?,
                    width: size,
                    height: size,
                };
                Some(state_flags(false, false).union(
                    if request.expander_style == LegacyExpanderStyle::Expanded {
                        WidgetPathState::ACTIVE
                    } else {
                        WidgetPathState::NORMAL
                    },
                ))
            }
            StylePrimitive::ResizeGrip => {
                saved.add_class(CSS_STYLE_CLASS_GRIP)?;
                saved.set_junction_sides(request.edge.junction_sides());
                Some(state_flags(false, false))
            }
            _ => Some(state_flags(false, false)),
        };
        if let Some(flags) = flags {
            saved.set_state_flags(flags);
        }
        let mut drawing = request.clone();
        drawing.context.state = saved.get_state();
        if primitive != StylePrimitive::Layout {
            drawing.logical_bounds = Some(LogicalRect {
                x: f64::from(bounds.x),
                y: f64::from(bounds.y),
                width: f64::from(bounds.width),
                height: f64::from(bounds.height),
            });
        }
        let box_frame = request.shadow != FrameShadowType::None;
        match primitive {
            StylePrimitive::Box if !box_frame => {
                drawing.paint_css_background(&saved, saved.get_junction_sides())
            }
            StylePrimitive::BoxGap if !box_frame => {
                drawing.paint_css_background(&saved, saved.get_junction_sides())
            }
            _ => drawing.paint_default(primitive, Some(&saved)),
        }
    }

    pub fn draw_diamond(&self, request: &StyleRenderRequest) -> Result<CellPaint, StylePaintError> {
        let bounds = request.legacy_rectangle()?;
        if bounds.width < 0 || bounds.height < 0 {
            return Err(StylePaintError::InvalidGeometry);
        }
        self.0.class.draw_diamond(self, request)
    }

    pub fn draw_diamond_default(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_diamond(self)
    }

    pub fn draw_focus_default(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        if request.logical_bounds.is_some() {
            return Err(StylePaintError::Unsupported(
                "fractional legacy focus coordinates",
            ));
        }
        let bounds = request.legacy_rectangle()?;
        let saved = detailed_context(
            self,
            request.legacy_widget.as_ref(),
            request.legacy_detail.as_deref(),
            "legacy focus style context",
        )?;
        let mut drawing = request.clone();
        // The original painter ignores state_type; its selected context's
        // current flags and temporary detail determine the outline style.
        drawing.context.state = saved.get_state();
        drawing.logical_bounds = Some(LogicalRect {
            x: f64::from(bounds.x),
            y: f64::from(bounds.y),
            width: f64::from(bounds.width),
            height: f64::from(bounds.height),
        });
        drawing.paint_css_focus(&saved)
    }

    pub fn draw_spinner(&self, request: &StyleRenderRequest) -> Result<CellPaint, StylePaintError> {
        request.legacy_rectangle()?;
        self.0.class.draw_spinner(self, request)
    }

    pub fn draw_spinner_default(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_spinner(self)
    }

    pub fn draw_tab(&self, request: &StyleRenderRequest) -> Result<CellPaint, StylePaintError> {
        request.legacy_rectangle()?;
        self.0.class.draw_tab(self, request)
    }

    pub fn draw_tab_default(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_legacy_tab(self)
    }

    pub fn draw_vline(&self, request: &StyleRenderRequest) -> Result<CellPaint, StylePaintError> {
        self.0.class.draw_vline(self, request)
    }
}

// GTK's gtk_paint_* entry points dispatch to the style class.
macro_rules! legacy_paint_functions {
    ($($name:ident => $method:ident),* $(,)?) => {$(
        pub fn $name(
            style: &LegacyStyle,
            request: &StyleRenderRequest,
        ) -> Result<CellPaint, StylePaintError> {
            style.$method(request)
        }
    )*};
}

legacy_paint_functions! {
    paint_box => draw_box,
    paint_check => draw_check,
    paint_expander => draw_expander,
    paint_hline => draw_hline,
    paint_layout => draw_layout,
    paint_option => draw_option,
    paint_resize_grip => draw_resize_grip,
    paint_spinner => draw_spinner,
    paint_tab => draw_tab,
    paint_vline => draw_vline,
}

// The gtk_paint_* entry points that g_return_if_fail on a negative width or height before
// dispatching (gtkstyle.c), so the style class never sees those extents.
macro_rules! guarded_legacy_paint_functions {
    ($($name:ident => $method:ident),* $(,)?) => {$(
        pub fn $name(
            style: &LegacyStyle,
            request: &StyleRenderRequest,
        ) -> Result<CellPaint, StylePaintError> {
            refuse_negative_extent(request)?;
            style.$method(request)
        }
    )*};
}

guarded_legacy_paint_functions! {
    paint_arrow => draw_arrow,
    paint_box_gap => draw_box_gap,
    paint_diamond => draw_diamond,
    paint_extension => draw_extension,
    paint_flat_box => draw_flat_box,
    paint_focus => draw_focus,
    paint_handle => draw_handle,
    paint_shadow => draw_shadow,
    paint_shadow_gap => draw_shadow_gap,
    paint_slider => draw_slider,
}

fn refuse_negative_extent(request: &StyleRenderRequest) -> Result<(), StylePaintError> {
    let bounds = request.legacy_rectangle()?;
    if bounds.width < 0 || bounds.height < 0 {
        return Err(StylePaintError::InvalidGeometry);
    }
    Ok(())
}

pub trait ThemingEngineClass {
    fn render_activity(
        &self,
        engine: &ThemingEngine,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        // The builtin spinner draws the same twelve spokes for every state and frame time;
        // animation comes from CSS icon transforms.
        request.paint_css_builtin_icon(&engine.context(), CssBuiltinIcon::Spinner)
    }

    default_primitive_painters! {
        engine: &ThemingEngine => Some(&engine.context());
        render_arrow => AngleArrow,
        render_background => Background,
        render_check => Check,
        render_expander => Expander,
        render_extension => Extension,
        render_focus => Focus,
        render_frame => Frame,
        render_frame_gap => FrameGap,
        render_handle => Handle,
        render_icon => Icon,
        render_icon_surface => Icon,
        render_layout => Layout,
        render_line => Line,
        render_option => Option,
    }

    fn render_icon_pixbuf(
        &self,
        engine: &ThemingEngine,
        request: &StyleIconPixbufRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        engine.render_icon_pixbuf_default(request)
    }

    fn render_slider(
        &self,
        engine: &ThemingEngine,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        request.paint_default(StylePrimitive::Slider, Some(&engine.context()))
    }
}

struct DefaultThemingEngineClass;
impl ThemingEngineClass for DefaultThemingEngineClass {}

struct ThemingEngineInner {
    name: Option<String>,
    context: StyleContext,
    class: Rc<dyn ThemingEngineClass>,
}

#[derive(Clone)]
pub struct ThemingEngine(Rc<ThemingEngineInner>);

impl ThemingEngine {
    pub fn new(
        name: Option<&str>,
        context: &StyleContext,
        class: Rc<dyn ThemingEngineClass>,
    ) -> Result<Self, StylePaintError> {
        if name.is_some_and(str::is_empty) {
            return Err(StylePaintError::Unsupported("empty theming engine name"));
        }
        Ok(Self(Rc::new(ThemingEngineInner {
            name: name.map(str::to_owned),
            context: context.clone(),
            class,
        })))
    }

    pub fn context(&self) -> StyleContext {
        self.0.context.clone()
    }

    pub fn name(&self) -> Option<String> {
        self.0.name.clone()
    }

    pub fn get_state(&self) -> WidgetPathState {
        self.0.context.get_state()
    }

    /// gtk_theming_engine_get_path: GTK's context answers NULL for an empty widget path.
    pub fn get_path(&self) -> Option<WidgetPath> {
        self.0.context.get_path().filter(|path| path.length() > 0)
    }

    pub fn get_direction(&self) -> StyleDirection {
        self.0.context.get_direction()
    }

    pub fn get_junction_sides(&self) -> StyleJunctionSides {
        self.0.context.get_junction_sides()
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.0.context.has_class(class)
    }

    pub fn has_region(&self, region: &str) -> Option<WidgetPathRegionFlags> {
        self.0.context.has_region(region)
    }

    pub fn state_is_running(&self, state: LegacyStyleState) -> Result<bool, StylePaintError> {
        Ok(self.0.context.state_is_running(state))
    }

    pub fn get_color(&self, state: WidgetPathState) -> Result<ProfiledColor, StylePaintError> {
        self.0
            .context
            .get_color(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_background_color(
        &self,
        state: WidgetPathState,
    ) -> Result<ProfiledColor, StylePaintError> {
        self.0
            .context
            .get_background_color(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_border_color(
        &self,
        state: WidgetPathState,
    ) -> Result<ProfiledColor, StylePaintError> {
        self.0
            .context
            .get_border_color(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_border(&self, state: WidgetPathState) -> Result<Border, StylePaintError> {
        self.0
            .context
            .get_border(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_padding(&self, state: WidgetPathState) -> Result<Border, StylePaintError> {
        self.0
            .context
            .get_padding(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_margin(&self, state: WidgetPathState) -> Result<Border, StylePaintError> {
        self.0
            .context
            .get_margin(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_font(
        &self,
        state: WidgetPathState,
    ) -> Result<Option<crate::text_attributes::TextFontDescription>, StylePaintError> {
        self.0
            .context
            .get_font(state)
            .map_err(StylePaintError::from)
    }

    pub fn get_screen(&self) -> Option<crate::gdk_desktop::GdkScreen> {
        self.0.context.get_screen()
    }

    pub fn get_property(
        &self,
        property: &str,
        state: WidgetPathState,
    ) -> Result<crate::style_context::StylePropertyValue, StylePaintError> {
        self.0
            .context
            .get_property(property, state)
            .map_err(StylePaintError::from)
    }

    pub fn get(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<crate::style_context::StylePropertyValue>, StylePaintError> {
        self.0
            .context
            .get(state, properties)
            .map_err(StylePaintError::from)
    }

    pub fn get_valist(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<crate::style_context::StylePropertyValue>, StylePaintError> {
        self.get(state, properties)
    }

    pub fn get_style_property(&self, property: &str) -> Result<StyleValue, StylePaintError> {
        self.0
            .context
            .get_style_property(property)
            .map_err(StylePaintError::from)
    }

    pub fn get_style(&self, properties: &[&str]) -> Result<Vec<StyleValue>, StylePaintError> {
        self.0
            .context
            .get_style(properties)
            .map_err(StylePaintError::from)
    }

    pub fn get_style_valist(
        &self,
        properties: &[&str],
    ) -> Result<Vec<StyleValue>, StylePaintError> {
        self.get_style(properties)
    }

    pub fn lookup_color(&self, name: &str) -> Result<Option<ProfiledColor>, StylePaintError> {
        self.0
            .context
            .lookup_color(name)
            .map_err(StylePaintError::from)
    }

    dispatch_to_class! {
        render_activity,
        render_arrow,
        render_background,
        render_check,
        render_expander,
        render_extension,
        render_focus,
        render_frame,
        render_frame_gap,
        render_handle,
        render_icon,
        render_icon_surface,
        render_layout,
        render_line,
        render_option,
    }

    pub fn render_icon_pixbuf(
        &self,
        request: &StyleIconPixbufRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        self.0.class.render_icon_pixbuf(self, request)
    }

    pub fn render_icon_pixbuf_default(
        &self,
        request: &StyleIconPixbufRequest<'_>,
    ) -> Result<Arc<ImagePixels>, StylePaintError> {
        request
            .source
            .render_icon_pixbuf(&self.0.context, request.size, request.sizes)
            .map_err(|error| StylePaintError::Icon(Box::new(error)))
    }

    pub fn render_slider(
        &self,
        request: &StyleRenderRequest,
    ) -> Result<CellPaint, StylePaintError> {
        self.0.class.render_slider(self, request)
    }
}

/// Logical cursor location; width is ignored and the stem or arrow may extend outside it.
/// Only an explicit caller clip limits the owned output; direction is concrete (no GTK NONE).
#[derive(Clone, Copy, Debug)]
pub struct InsertionCursorRequest {
    pub location: crate::geometry::GdkRectangle,
    pub is_primary: bool,
    pub direction: WidgetLayoutDirection,
    pub draw_arrow: bool,
    pub clip: Option<VectorClipRect>,
}

/// Measured strong/weak layout positions in fixed text units with a fractional origin, for
/// callers that already hold layout positions and the text and keymap directions.
#[derive(Clone, Copy, Debug)]
pub struct LayoutInsertionCursorRequest {
    pub strong: crate::text_layout::TextCursorRectangle,
    pub weak: crate::text_layout::TextCursorRectangle,
    pub origin: PathPoint,
    pub direction: WidgetLayoutDirection,
    pub keymap_direction: crate::gdk_keymap::GdkKeymapDirection,
    pub clip: Option<VectorClipRect>,
}

/// The layout, byte index and text direction of gtk_render_insertion_cursor; the layout is
/// drawn at its StyleLayout point and only the caller clip limits the carets.
#[derive(Clone)]
pub struct StyleLayoutCursor {
    pub layout: StyleLayout,
    pub index: usize,
    pub direction: WidgetLayoutDirection,
    pub clip: Option<VectorClipRect>,
}

/// gtk_render_insertion_cursor: pango_layout_get_cursor_pos positions of the retained layout,
/// split-cursor from settings and the direction of the display keymap of the settings screen.
pub async fn render_insertion_cursor(
    context: &StyleContext,
    settings: &crate::settings::Settings,
    keymap: &crate::gdk_keymap::GdkKeymap,
    cursor: &StyleLayoutCursor,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<CellPaint, StylePaintError> {
    if keymap.get_display() != *settings.screen().display() {
        return Err(StylePaintError::Unsupported("keymap of another display"));
    }
    let keymap_direction = keymap.get_direction().await.map_err(source)?;
    let prepared = cursor.layout.layout.prepare().map_err(source)?;
    let [strong, weak] = layout_cursor_positions(&prepared.layout, cursor.index)?;
    let origin = PathPoint::new(cursor.layout.x, cursor.layout.y).map_err(source)?;
    render_measured_insertion_cursor(
        context,
        settings,
        LayoutInsertionCursorRequest {
            strong,
            weak,
            origin,
            direction: cursor.direction,
            keymap_direction,
            clip: cursor.clip,
        },
        flatten,
    )
}

// Strong and weak caret positions of a prepared layout at a layout byte index.
fn layout_cursor_positions(
    layout: &crate::widget::WidgetPreparedTextLayout,
    index: usize,
) -> Result<[crate::text_layout::TextCursorRectangle; 2], StylePaintError> {
    match layout {
        crate::widget::WidgetPreparedTextLayout::Itemized(layout) => {
            layout.get_cursor_pos(index).map_err(StylePaintError::Text)
        }
        crate::widget::WidgetPreparedTextLayout::Shaped(layout) => {
            let mut found = None;
            for (number, line) in layout.lines().iter().enumerate() {
                let source = line.source_range();
                if source.start > index {
                    break;
                }
                found = Some(number);
                if source.end > index {
                    break;
                }
            }
            let line = found.ok_or(StylePaintError::InvalidGeometry)?;
            layout
                .line_cursor_positions(line, index)
                .and_then(|geometry| geometry.cursor_rectangles())
                .map_err(StylePaintError::Text)
        }
    }
}

/// Paint measured layout carets with current screen settings and CSS colors.
/// The request owns numerical observations rather than borrowing a live layout.
pub fn render_measured_insertion_cursor(
    context: &StyleContext,
    settings: &crate::settings::Settings,
    request: LayoutInsertionCursorRequest,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<CellPaint, StylePaintError> {
    if context
        .get_screen()
        .is_some_and(|screen| screen != settings.screen())
    {
        return Err(StylePaintError::Unsupported(
            "cursor settings screen mismatch",
        ));
    }
    let capture = context.capture()?;
    let aspect = cursor_aspect(context, settings)?;
    let split = match settings
        .get(crate::settings::SPLIT_CURSOR_SETTING)
        .map_err(source)?
    {
        crate::settings::SettingValue::Boolean(value) => value,
        _ => return Err(StylePaintError::Unsupported("split cursor setting type")),
    };
    let computed = capture.computed();
    let differs = request.strong.x != request.weak.x || request.strong.y != request.weak.y;
    let same_direction = matches!(
        (request.direction, request.keymap_direction),
        (
            WidgetLayoutDirection::LeftToRight,
            crate::gdk_keymap::GdkKeymapDirection::LeftToRight
        ) | (
            WidgetLayoutDirection::RightToLeft,
            crate::gdk_keymap::GdkKeymapDirection::RightToLeft
        )
    );
    let primary = if split || same_direction {
        request.strong
    } else {
        request.weak
    };
    let paint_cursor = |position: crate::text_layout::TextCursorRectangle, primary, direction| {
        let rectangle = position.pixels().map_err(StylePaintError::Text)?;
        insertion_cursor_shape(
            request.origin.x() + f64::from(rectangle.x),
            request.origin.y() + f64::from(rectangle.y),
            f64::from(rectangle.height),
            aspect,
            direction,
            split && differs,
            if primary {
                computed.caret_color
            } else {
                computed.secondary_caret_color
            },
            request.clip,
            flatten,
        )
    };
    let mut paint = paint_cursor(primary, true, request.direction)?;
    if split && differs {
        let direction = match request.direction {
            WidgetLayoutDirection::LeftToRight => WidgetLayoutDirection::RightToLeft,
            WidgetLayoutDirection::RightToLeft => WidgetLayoutDirection::LeftToRight,
        };
        let secondary = paint_cursor(request.weak, false, direction)?;
        paint.clipped_fills.extend(secondary.clipped_fills);
    }
    Ok(paint)
}

/// Draws the source cursor shape with CSS caret colors and the screen's settings; the legacy
/// aspect ratio applies only while the setting equals 0.04f. Output needs no live widget.
pub fn draw_insertion_cursor(
    context: &StyleContext,
    settings: &crate::settings::Settings,
    request: InsertionCursorRequest,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<CellPaint, StylePaintError> {
    if context
        .get_screen()
        .is_some_and(|screen| screen != settings.screen())
    {
        return Err(StylePaintError::Unsupported(
            "cursor settings screen mismatch",
        ));
    }
    let capture = context.capture()?;
    let aspect = cursor_aspect(context, settings)?;
    let computed = capture.computed();
    let color = if request.is_primary {
        computed.caret_color
    } else {
        computed.secondary_caret_color
    };
    insertion_cursor_shape(
        f64::from(request.location.x),
        f64::from(request.location.y),
        f64::from(request.location.height),
        aspect,
        request.direction,
        request.draw_arrow,
        color,
        request.clip,
        flatten,
    )
}

fn cursor_aspect(
    context: &StyleContext,
    settings: &crate::settings::Settings,
) -> Result<f32, StylePaintError> {
    let aspect = match settings
        .get(crate::settings::CURSOR_ASPECT_RATIO_SETTING)
        .map_err(source)?
    {
        crate::settings::SettingValue::Float(value) => value,
        crate::settings::SettingValue::Double(value) => value as f32,
        _ => return Err(StylePaintError::Unsupported("cursor aspect ratio type")),
    };
    let aspect = if aspect == crate::settings::DEFAULT_CURSOR_ASPECT_RATIO {
        match context.style_property_for_spec(&crate::style_values::StylePropertySpec {
            name: "cursor-aspect-ratio".to_owned(),
            default: StyleValue::Number(f64::from(crate::settings::DEFAULT_CURSOR_ASPECT_RATIO)),
        }) {
            StyleValue::Number(value) => value as f32,
            _ => {
                return Err(StylePaintError::Unsupported(
                    "cursor style aspect ratio type",
                ));
            }
        }
    } else {
        aspect
    };
    if !aspect.is_finite() || !(0.0..=1.0).contains(&aspect) {
        return Err(StylePaintError::InvalidGeometry);
    }
    Ok(aspect)
}

fn cursor_integer(value: f64) -> Result<i32, StylePaintError> {
    let value = value.trunc();
    if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
        return Err(StylePaintError::InvalidGeometry);
    }
    Ok(value as i32)
}

fn insertion_cursor_shape(
    x: f64,
    y: f64,
    height: f64,
    aspect: f32,
    direction: WidgetLayoutDirection,
    draw_arrow: bool,
    color: ProfiledColor,
    clip: Option<VectorClipRect>,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<CellPaint, StylePaintError> {
    let stem_width = cursor_integer(height * f64::from(aspect) + 1.0)?;
    let offset = match direction {
        WidgetLayoutDirection::LeftToRight => stem_width / 2,
        WidgetLayoutDirection::RightToLeft => stem_width - stem_width / 2,
    };
    let left = x - f64::from(offset);
    let mut paint = CellPaint::default();
    if height != 0.0 && stem_width != 0 {
        let right = left + f64::from(stem_width);
        append_cursor_polygon(
            &mut paint,
            &[
                [left, y],
                [right, y],
                [right, y + height],
                [left, y + height],
            ],
            color,
            clip,
            flatten,
        )?;
    }
    if draw_arrow {
        let arrow_width = stem_width
            .checked_add(1)
            .ok_or(StylePaintError::InvalidGeometry)?;
        let tail = arrow_width
            .checked_mul(CURSOR_ARROW_HEIGHT_UNITS)
            .ok_or(StylePaintError::InvalidGeometry)?;
        let right_to_left = direction == WidgetLayoutDirection::RightToLeft;
        // The source converts these two coordinates to signed integers before
        // constructing arrow vertices, while the stem keeps fractional origins.
        let ax = cursor_integer(if right_to_left {
            left - 1.0
        } else {
            x + f64::from(stem_width - offset)
        })?;
        let ay = cursor_integer(y + height - f64::from(tail) + 1.0)?;
        let ax = f64::from(ax);
        let ay = f64::from(ay);
        let width = f64::from(arrow_width);
        append_cursor_polygon(
            &mut paint,
            &[
                [ax, ay + 1.0],
                [ax + if right_to_left { -width } else { width }, ay + width],
                [ax, ay + f64::from(CURSOR_ARROW_SIDES) * width],
            ],
            color,
            clip,
            flatten,
        )?;
    }
    Ok(paint)
}

const CURSOR_ARROW_HEIGHT_UNITS: i32 = 3;
const CURSOR_ARROW_SIDES: u32 = 2;

fn append_cursor_polygon(
    paint: &mut CellPaint,
    points: &[[f64; 2]],
    color: ProfiledColor,
    clip: Option<VectorClipRect>,
    flatten: crate::vector_path::FlattenOptions,
) -> Result<(), StylePaintError> {
    let mut commands = Vec::new();
    for (index, [x, y]) in points.iter().copied().enumerate() {
        let point = PathPoint::new(x, y).map_err(source)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    commands.push(PathCommand::Close);
    let path = PathSnapshot::from_commands(commands)
        .map_err(source)?
        .flatten(flatten)
        .map_err(source)?;
    paint.clipped_fills.push(
        (crate::vector_render::VectorClippedFill {
            fill: VectorFill {
                path: Arc::new(path),
                color,
                rule: PathFillRule::NonZero,
            },
            clip,
        })
        .into(),
    );
    Ok(())
}

// GTK's gtk_render_* entry points dispatch to the theming engine class.
macro_rules! theming_render_functions {
    ($($name:ident),* $(,)?) => {$(
        pub fn $name(
            engine: &ThemingEngine,
            request: &StyleRenderRequest,
        ) -> Result<CellPaint, StylePaintError> {
            engine.$name(request)
        }
    )*};
}

theming_render_functions! {
    render_activity,
    render_background,
    render_check,
    render_expander,
    render_extension,
    render_frame_gap,
    render_handle,
    render_icon,
    render_icon_surface,
    render_layout,
    render_line,
    render_option,
    render_slider,
}

pub fn render_arrow(
    engine: &ThemingEngine,
    request: &StyleRenderRequest,
) -> Result<CellPaint, StylePaintError> {
    request.paint_css_arrow(&engine.0.context)
}

/// Background clip uses floor(origin) and ceil(size) independently, as GTK specifies; outer
/// shadow extents expand it even for transparent colors, inset shadows never do.
pub fn render_background_get_clip(
    context: &StyleContext,
    x: f64,
    y: f64,
    width: f64,
    height: f64,
) -> Result<crate::geometry::GdkRectangle, StylePaintError> {
    let shadow = context
        .capture()?
        .computed()
        .box_shadows
        .extents()
        .map_err(source)?;
    let integer = |value: f64| -> Result<i32, StylePaintError> {
        if value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX) {
            Ok(value as i32)
        } else {
            Err(StylePaintError::InvalidGeometry)
        }
    };
    Ok(crate::geometry::GdkRectangle {
        x: integer(x.floor() - f64::from(shadow.left))?,
        y: integer(y.floor() - f64::from(shadow.top))?,
        width: integer(width.ceil() + f64::from(shadow.left) + f64::from(shadow.right))?,
        height: integer(height.ceil() + f64::from(shadow.top) + f64::from(shadow.bottom))?,
    })
}

pub fn render_focus(
    engine: &ThemingEngine,
    request: &StyleRenderRequest,
) -> Result<CellPaint, StylePaintError> {
    // GTK's public focus helper renders CSS directly. The engine supplies its
    // retained context here; only the engine method dispatches custom classes.
    request.paint_default(StylePrimitive::Focus, Some(&engine.context()))
}

pub fn render_frame(
    engine: &ThemingEngine,
    request: &StyleRenderRequest,
) -> Result<CellPaint, StylePaintError> {
    request.paint_css_frame(&engine.0.context)
}

pub fn render_icon_pixbuf(
    engine: &ThemingEngine,
    request: &StyleIconPixbufRequest<'_>,
) -> Result<Arc<ImagePixels>, StylePaintError> {
    engine.render_icon_pixbuf_default(request)
}

#[derive(Clone, Default)]
pub struct ThemingEngines(Rc<RefCell<Vec<ThemingEngine>>>);

impl ThemingEngines {
    /// Register an engine, replacing one with the same name.
    pub fn register(&self, engine: &ThemingEngine) {
        let mut engines = self.0.borrow_mut();
        match engines
            .iter()
            .position(|existing| existing.name() == engine.name())
        {
            Some(index) => engines[index] = engine.clone(),
            None => engines.push(engine.clone()),
        }
    }

    pub fn load(
        &self,
        name: Option<&str>,
        context: &StyleContext,
    ) -> Result<Option<ThemingEngine>, StylePaintError> {
        if let Some(engine) = self
            .0
            .borrow()
            .iter()
            .find(|engine| engine.name().as_deref() == name)
        {
            return Ok(Some(engine.clone()));
        }
        if name.is_some() {
            return Ok(None);
        }
        let engine = ThemingEngine::new(None, context, Rc::new(DefaultThemingEngineClass))?;
        self.register(&engine);
        Ok(Some(engine))
    }

    pub fn register_property(
        &self,
        registry: &StylePropertyRegistry,
        namespace: &str,
        spec: crate::style_values::StylePropertySpec,
        parser: Option<crate::style_values::StylePropertyParser>,
    ) -> Result<(), StylePaintError> {
        if namespace.is_empty() {
            return Err(StylePaintError::Unsupported(
                "empty style property namespace",
            ));
        }
        let mut spec = spec;
        spec.name = format!("-{namespace}-{}", spec.name);
        registry
            .register_property_with_parser(spec, parser)
            .map_err(source)
    }
}

// Legacy providers keep an explicit Rust class and receive the concrete path and owner type;
// returned values are owned across callbacks and applying commits to an existing context.
pub trait StyleProviderClass {
    fn get_style(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
    ) -> Result<Option<StyleProperties>, StylePaintError> {
        Ok(None)
    }

    fn get_icon_factory(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
    ) -> Result<Option<crate::icon_set::IconFactory>, StylePaintError> {
        Ok(None)
    }

    fn get_style_property(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
        _state: WidgetPathState,
        _property: &crate::style_values::StylePropertySpec,
    ) -> Result<Option<StyleValue>, StylePaintError> {
        Ok(None)
    }
}

struct EmptyStyleProviderClass;

impl StyleProviderClass for EmptyStyleProviderClass {}

struct ValuesStyleProviderClass {
    values: StyleProperties,
    icons: Option<crate::icon_set::IconFactory>,
}

impl StyleProviderClass for ValuesStyleProviderClass {
    fn get_style(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
    ) -> Result<Option<StyleProperties>, StylePaintError> {
        Ok(Some(self.values.clone()))
    }

    fn get_icon_factory(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
    ) -> Result<Option<crate::icon_set::IconFactory>, StylePaintError> {
        Ok(self.icons.clone())
    }

    fn get_style_property(
        &self,
        _provider: &StyleProvider,
        _path: &WidgetPath,
        state: WidgetPathState,
        property: &crate::style_values::StylePropertySpec,
    ) -> Result<Option<StyleValue>, StylePaintError> {
        match self.values.get_property(&property.name, state) {
            Ok(value) => Ok(Some(value)),
            Err(crate::style_values::StyleValueError::UnknownProperty(_)) => Ok(None),
            Err(error) => Err(source(error)),
        }
    }
}

#[derive(Clone)]
pub struct StyleProvider(Rc<dyn StyleProviderClass>);

impl Default for StyleProvider {
    fn default() -> Self {
        Self::with_class(Rc::new(EmptyStyleProviderClass))
    }
}

impl StyleProvider {
    pub fn with_class(class: Rc<dyn StyleProviderClass>) -> Self {
        Self(class)
    }

    pub fn with_values(
        values: StyleProperties,
        icons: Option<crate::icon_set::IconFactory>,
    ) -> Self {
        Self::with_class(Rc::new(ValuesStyleProviderClass { values, icons }))
    }

    pub fn get_style(&self, path: &WidgetPath) -> Result<Option<StyleProperties>, StylePaintError> {
        self.0.get_style(self, path)
    }

    pub fn get_icon_factory(
        &self,
        path: &WidgetPath,
    ) -> Result<Option<crate::icon_set::IconFactory>, StylePaintError> {
        self.0.get_icon_factory(self, path)
    }

    pub fn get_style_property(
        &self,
        path: &WidgetPath,
        state: WidgetPathState,
        owner_type: &crate::widget_path::WidgetPathType,
        property: &crate::style_values::StylePropertySpec,
    ) -> Result<Option<StyleValue>, StylePaintError> {
        if !path
            .get_object_type()
            .is_some_and(|actual| actual.is_a(owner_type))
        {
            return Err(StylePaintError::Source(
                "style property owner does not match path".into(),
            ));
        }
        property.default.validate().map_err(source)?;
        let value = self.0.get_style_property(self, path, state, property)?;
        if let Some(value) = &value {
            value.validate().map_err(source)?;
            if value.kind() != property.default.kind() {
                return Err(StylePaintError::Source(
                    "style property value type mismatch".into(),
                ));
            }
        }
        Ok(value)
    }

    pub fn apply_to_context(
        &self,
        context: &StyleContext,
        path: &WidgetPath,
    ) -> Result<(), StylePaintError> {
        let values = self.get_style(path)?;
        let icons = self.get_icon_factory(path)?;
        if let Some(values) = values {
            context.set_style_properties(&values);
        }
        if let Some(icons) = icons {
            context.icon_factories().add(&icons);
        }
        Ok(())
    }
}

pub const RC_STYLE_STATE_COUNT: usize = 5;
pub const RC_STYLE_COLOR_COUNT: usize = 4;

#[derive(Clone, Debug)]
pub struct RcStyleProperty {
    pub value: StyleValue,
    pub origin: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RcStyleData {
    pub name: Option<String>,
    pub background_pixmaps: [Option<String>; RC_STYLE_STATE_COUNT],
    pub colors: [[Option<crate::gdk_values::GdkColor>; RC_STYLE_COLOR_COUNT]; RC_STYLE_STATE_COUNT],
    pub x_thickness: i32,
    pub y_thickness: i32,
    pub font: Option<crate::style_values::StyleFontValue>,
    pub properties: std::collections::BTreeMap<(String, String), RcStyleProperty>,
}

impl Default for RcStyleData {
    fn default() -> Self {
        Self {
            name: None,
            background_pixmaps: std::array::from_fn(|_| None),
            colors: [[None; RC_STYLE_COLOR_COUNT]; RC_STYLE_STATE_COUNT],
            x_thickness: -1,
            y_thickness: -1,
            font: None,
            properties: std::collections::BTreeMap::new(),
        }
    }
}

impl RcStyleData {
    fn validate(&self) -> Result<(), StylePaintError> {
        if let Some(font) = &self.font {
            StyleValue::Font(font.clone()).validate().map_err(source)?;
        }
        for ((owner, name), property) in &self.properties {
            if owner.is_empty() || name.is_empty() {
                return Err(StylePaintError::InvalidGeometry);
            }
            property.value.validate().map_err(source)?;
        }
        Ok(())
    }
}

pub trait RcStyleClass {
    fn create_rc_style(&self, style: &RcStyle) -> Result<RcStyle, StylePaintError> {
        Ok(RcStyle::with_class(style.0.class.clone()))
    }

    /// gtk_rc_style_real_create_style: gtk_style_new(), a style bound to a fresh context whose
    /// path is one GtkWidget (no display is known here, so the context has no screen).
    fn create_style(&self, _style: &RcStyle) -> Result<LegacyStyle, StylePaintError> {
        LegacyStyleDefaults::new().style_new()
    }

    fn merge(&self, destination: &RcStyle, source: &RcStyle) -> Result<(), StylePaintError> {
        destination.merge_default(source)
    }

    /// The parse class method: an engine reads its style block from the scanner, returning Ok
    /// or the expected token. GTK3's base class leaves it NULL (its RC parser is gone): None.
    fn parse(
        &self,
        _style: &RcStyle,
        _settings: Option<&crate::settings::Settings>,
        _scanner: &mut crate::style_values::RcScanner,
    ) -> Option<Result<(), crate::style_values::RcParseError>> {
        None
    }
}

struct DefaultRcStyleClass;

impl RcStyleClass for DefaultRcStyleClass {}

struct RcStyleInner {
    data: RefCell<RcStyleData>,
    class: Rc<dyn RcStyleClass>,
}

#[derive(Clone)]
pub struct RcStyle(Rc<RcStyleInner>);

impl Default for RcStyle {
    fn default() -> Self {
        Self::new()
    }
}

impl RcStyle {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultRcStyleClass))
    }

    pub fn with_class(class: Rc<dyn RcStyleClass>) -> Self {
        Self(Rc::new(RcStyleInner {
            data: RefCell::new(RcStyleData::default()),
            class,
        }))
    }

    pub fn data(&self) -> RcStyleData {
        self.0.data.borrow().clone()
    }

    pub fn set_data(&self, data: RcStyleData) -> Result<(), StylePaintError> {
        data.validate()?;
        self.0.data.replace(data);
        Ok(())
    }

    pub fn create_rc_style(&self) -> Result<Self, StylePaintError> {
        self.0.class.create_rc_style(self)
    }

    pub fn create_style(&self) -> Result<LegacyStyle, StylePaintError> {
        self.0.class.create_style(self)
    }

    /// Run the class parse method; None when the class has none, as for GTK's base RcStyle.
    pub fn parse(
        &self,
        settings: Option<&crate::settings::Settings>,
        scanner: &mut crate::style_values::RcScanner,
    ) -> Option<Result<(), crate::style_values::RcParseError>> {
        self.0.class.parse(self, settings, scanner)
    }

    pub fn merge(&self, source: &Self) -> Result<(), StylePaintError> {
        self.0.class.merge(self, source)
    }

    pub fn copy(&self) -> Result<Self, StylePaintError> {
        let copy = self.create_rc_style()?;
        copy.merge(self)?;
        Ok(copy)
    }

    pub fn merge_default(&self, source: &Self) -> Result<(), StylePaintError> {
        let incoming = source.data();
        let mut merged = self.data();
        for state in 0..RC_STYLE_STATE_COUNT {
            if merged.background_pixmaps[state].is_none() {
                merged.background_pixmaps[state] = incoming.background_pixmaps[state].clone();
            }
            for color in 0..RC_STYLE_COLOR_COUNT {
                if merged.colors[state][color].is_none() {
                    merged.colors[state][color] = incoming.colors[state][color];
                }
            }
        }
        if merged.x_thickness < 0 && incoming.x_thickness >= 0 {
            merged.x_thickness = incoming.x_thickness;
        }
        if merged.y_thickness < 0 && incoming.y_thickness >= 0 {
            merged.y_thickness = incoming.y_thickness;
        }
        if let Some(font) = &incoming.font {
            merged
                .font
                .get_or_insert_with(Default::default)
                .merge(font, false);
        }
        for (key, value) in &incoming.properties {
            merged
                .properties
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        self.set_data(merged)
    }

    pub fn apply_to_context(&self, context: &StyleContext) -> Result<(), StylePaintError> {
        let data = self.data();
        let values = StyleProperties::new(StylePropertyRegistry::with_paint_properties());
        const STATES: [WidgetPathState; RC_STYLE_STATE_COUNT] = [
            WidgetPathState::NORMAL,
            WidgetPathState::ACTIVE,
            WidgetPathState::PRELIGHT,
            WidgetPathState::SELECTED,
            WidgetPathState::INSENSITIVE,
        ];
        for (index, state) in STATES.into_iter().enumerate() {
            for (color_index, name) in [(0, "color"), (1, "background-color")] {
                if let Some(color) = data.colors[index][color_index] {
                    let color = crate::color::GdkRgba::new(
                        f64::from(color.red) / f64::from(u16::MAX),
                        f64::from(color.green) / f64::from(u16::MAX),
                        f64::from(color.blue) / f64::from(u16::MAX),
                        1.0,
                    );
                    values
                        .set_property(
                            name,
                            state,
                            StyleValue::Color(crate::style_values::SymbolicColor::new_literal(
                                color,
                            )),
                        )
                        .map_err(source)?;
                }
            }
        }
        if let Some(font) = &data.font {
            values
                .set_property(
                    "font",
                    WidgetPathState::from_bits(0).map_err(source)?,
                    StyleValue::Font(font.clone()),
                )
                .map_err(source)?;
        }
        context.set_style_properties(&values);
        Ok(())
    }
}

// Deprecated entry points that intentionally do nothing, as in the pinned GTK3; they must not
// revive GTK2 resource-file loading or mutate settings.
pub fn rc_add_default_file(_filename: &std::path::Path) {}

pub fn rc_set_default_files(_filenames: &[std::path::PathBuf]) {}

pub fn rc_get_default_files() -> Option<Vec<std::path::PathBuf>> {
    None
}

pub fn rc_parse(_filename: &std::path::Path) {}

pub fn rc_parse_string(_source: &str) {}

pub fn rc_reparse_all() -> bool {
    false
}

pub fn rc_reparse_all_for_settings(
    _settings: &crate::settings::Settings,
    _force_load: bool,
) -> bool {
    false
}

pub fn rc_reset_styles(
    environment: &crate::style_context::StyleEnvironment,
    settings: &crate::settings::Settings,
) -> Result<(), StylePaintError> {
    environment.reset_widgets(&settings.screen());
    Ok(())
}

/// Installation values are explicit, not guessed from a host GTK package; environment overrides
/// are captured once per context and no path query loads a module or changes settings.
#[derive(Clone, Debug)]
pub struct RcInstallation {
    pub library_directory: PathBuf,
    pub data_prefix: PathBuf,
    pub binary_version: OsString,
    pub host: OsString,
    pub module_suffix: OsString,
    pub home_directory: PathBuf,
    pub im_module_file: Option<PathBuf>,
}

#[derive(Clone, Debug, Default)]
pub struct RcPathEnvironment {
    pub gtk_path: Option<OsString>,
    pub gtk_exe_prefix: Option<PathBuf>,
    pub gtk_data_prefix: Option<PathBuf>,
    pub gtk_im_module_file: Option<PathBuf>,
}

impl RcPathEnvironment {
    pub fn capture() -> Self {
        Self {
            gtk_path: std::env::var_os("GTK_PATH"),
            gtk_exe_prefix: std::env::var_os("GTK_EXE_PREFIX").map(PathBuf::from),
            gtk_data_prefix: std::env::var_os("GTK_DATA_PREFIX").map(PathBuf::from),
            gtk_im_module_file: std::env::var_os("GTK_IM_MODULE_FILE").map(PathBuf::from),
        }
    }
}

#[derive(Clone, Debug)]
pub struct RcPaths {
    installation: RcInstallation,
    environment: RcPathEnvironment,
}

impl RcPaths {
    pub fn new(installation: RcInstallation, environment: RcPathEnvironment) -> Self {
        Self {
            installation,
            environment,
        }
    }

    fn module_base(&self) -> PathBuf {
        let library = self.environment.gtk_exe_prefix.as_ref().map_or_else(
            || self.installation.library_directory.clone(),
            |prefix| prefix.join("lib"),
        );
        library.join("gtk-3.0")
    }

    fn default_directory(&self, kind: &str) -> PathBuf {
        self.module_base()
            .join(&self.installation.binary_version)
            .join(kind)
    }

    pub fn module_search_paths(&self, kind: &str) -> Result<Vec<PathBuf>, StylePaintError> {
        let mut roots = match &self.environment.gtk_path {
            Some(paths) => rc_split_file_list(paths, &self.installation.home_directory)?,
            None => Vec::new(),
        };
        roots.extend(rc_split_file_list(
            self.module_base().as_os_str(),
            &self.installation.home_directory,
        )?);
        let mut paths = Vec::new();
        for root in roots {
            paths.push(
                root.join(&self.installation.binary_version)
                    .join(&self.installation.host)
                    .join(kind),
            );
            paths.push(root.join(&self.installation.binary_version).join(kind));
            paths.push(root.join(&self.installation.host).join(kind));
            paths.push(root.join(kind));
        }
        Ok(paths)
    }
}

#[cfg(unix)]
fn rc_split_file_list(paths: &OsStr, home: &Path) -> Result<Vec<PathBuf>, StylePaintError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(paths
        .as_bytes()
        .split(|byte| *byte == b':')
        .filter_map(|part| {
            let first = part.iter().position(|byte| !rc_path_space(*byte))?;
            let last = part.iter().rposition(|byte| !rc_path_space(*byte))? + 1;
            let part = &part[first..last];
            if part == b"~" {
                Some(home.to_path_buf())
            } else if let Some(tail) = part.strip_prefix(b"~/") {
                // Concatenation preserves the source's doubled separator after '~'.
                let mut expanded = home.as_os_str().to_os_string();
                expanded.push("/");
                expanded.push(OsStr::from_bytes(tail));
                Some(PathBuf::from(expanded))
            } else {
                Some(PathBuf::from(OsStr::from_bytes(part)))
            }
        })
        .collect())
}

#[cfg(windows)]
fn rc_split_file_list(paths: &OsStr, _home: &Path) -> Result<Vec<PathBuf>, StylePaintError> {
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    let units: Vec<u16> = paths.encode_wide().collect();
    Ok(units
        .split(|unit| *unit == u16::from(b';'))
        .filter_map(|part| {
            let is_space = |unit: &u16| u8::try_from(*unit).is_ok_and(rc_path_space);
            let first = part.iter().position(|unit| !is_space(unit))?;
            let last = part.iter().rposition(|unit| !is_space(unit))? + 1;
            Some(PathBuf::from(OsString::from_wide(&part[first..last])))
        })
        .collect())
}

#[cfg(not(any(unix, windows)))]
fn rc_split_file_list(_paths: &OsStr, _home: &Path) -> Result<Vec<PathBuf>, StylePaintError> {
    Err(StylePaintError::Unsupported("native RC search-path syntax"))
}

fn rc_path_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

pub fn rc_get_im_module_path(paths: &RcPaths) -> Result<OsString, StylePaintError> {
    #[cfg(windows)]
    const SEPARATOR: &str = ";";
    #[cfg(not(windows))]
    const SEPARATOR: &str = ":";
    let mut result = OsString::new();
    for (index, path) in paths.module_search_paths("immodules")?.iter().enumerate() {
        if index != 0 {
            result.push(SEPARATOR);
        }
        result.push(path);
    }
    Ok(result)
}

pub fn rc_get_im_module_file(paths: &RcPaths) -> PathBuf {
    paths
        .environment
        .gtk_im_module_file
        .clone()
        .or_else(|| paths.installation.im_module_file.clone())
        .unwrap_or_else(|| paths.default_directory("immodules.cache"))
}

pub fn rc_get_theme_dir(paths: &RcPaths) -> PathBuf {
    paths
        .environment
        .gtk_data_prefix
        .as_ref()
        .unwrap_or(&paths.installation.data_prefix)
        .join("share")
        .join("themes")
}

pub fn rc_get_module_dir(paths: &RcPaths) -> PathBuf {
    paths.default_directory("engines")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RcPixmapLookup {
    pub filename: Option<PathBuf>,
    pub warning: String,
}

/// GTK3 no longer searches the old pixmap path. Return its diagnostic with the
/// absent filename so callers can route warnings through their own logging API.
pub fn rc_find_pixmap_in_path(
    _settings: &crate::settings::Settings,
    pixmap_file: &Path,
) -> RcPixmapLookup {
    RcPixmapLookup {
        filename: None,
        warning: format!(
            "Unable to locate image file in pixmap_path: \"{}\"",
            pixmap_file.display()
        ),
    }
}

pub fn rc_get_style(widget: &crate::widget::WidgetState) -> Result<LegacyStyle, StylePaintError> {
    widget.ensure_style().map_err(source)?;
    widget.get_style().map_err(source)
}

/// Only the class path affects this deprecated lookup (GTK3 compares each name with itself); a
/// missing class path adds one supplied type, an empty one none. Registries replace globals.
pub fn rc_get_style_by_paths(
    settings: &crate::settings::Settings,
    environment: Option<&crate::style_context::StyleEnvironment>,
    types: &crate::widget_path::WidgetPathTypes,
    _widget_path: Option<&str>,
    class_path: Option<&str>,
    type_: Option<&crate::widget_path::WidgetPathType>,
) -> Result<LegacyStyle, StylePaintError> {
    let widget_type = match types.lookup("GtkWidget") {
        Some(type_) => type_,
        None => types.register("GtkWidget", None).map_err(source)?,
    };
    let path = WidgetPath::new();
    match class_path {
        None => {
            path.append_type(type_.unwrap_or(&widget_type))
                .map_err(source)?;
        }
        Some("") => {}
        Some(classes) => {
            for name in classes.strip_prefix('.').unwrap_or(classes).split('.') {
                let type_ = types.lookup(name).unwrap_or_else(|| widget_type.clone());
                path.append_type(&type_).map_err(source)?;
            }
        }
    }
    let context = StyleContext::new_standalone()?;
    context.set_screen(Some(&settings.screen()), environment);
    context.set_path(&path)?;
    Ok(LegacyStyle::with_context(&context))
}

fn rc_module_filename(paths: &RcPaths, name: &OsStr) -> OsString {
    let bytes = name.as_encoded_bytes();
    #[cfg(windows)]
    if bytes.len() > b".dll".len()
        && bytes[bytes.len() - b".dll".len()..].eq_ignore_ascii_case(b".dll")
    {
        return name.to_os_string();
    }
    let mut filename = OsString::new();
    if !bytes.starts_with(b"lib") {
        filename.push("lib");
    }
    filename.push(name);
    #[cfg(windows)]
    filename.push(".dll");
    #[cfg(not(windows))]
    if !bytes.starts_with(b"lib") {
        filename.push(".");
        filename.push(&paths.installation.module_suffix);
    }
    #[cfg(windows)]
    let _ = paths;
    filename
}

/// Absolute names return unchanged even when absent; relative lookups probe the platform name
/// then its libtool spelling per directory; a match is an observation, never loaded as code.
pub fn rc_find_module_in_path(
    paths: &RcPaths,
    module_file: &Path,
) -> Result<Option<PathBuf>, StylePaintError> {
    if module_file.is_absolute() {
        return Ok(Some(module_file.to_path_buf()));
    }
    let filename = rc_module_filename(paths, module_file.as_os_str());
    let archive = if module_file
        .as_os_str()
        .as_encoded_bytes()
        .starts_with(b"lib")
    {
        module_file.as_os_str().to_os_string()
    } else {
        let mut archive = OsString::from("lib");
        archive.push(module_file);
        archive.push(".la");
        archive
    };
    for directory in paths.module_search_paths("engines")? {
        for name in [&filename, &archive] {
            let candidate = directory.join(name);
            if candidate.exists() {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}
