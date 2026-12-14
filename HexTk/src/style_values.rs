//! Module: hex_toolkit::style_values
//! Purpose: Own symbolic colors, shared gradient descriptions and state-qualified style values.
//! Created: 2026-10-25
//! Architecture: Resolves owned legacy style expressions into the profiled vector paint and
//! widget paint services. Explicit registries replace process-global property registration;
//! Windows system/theme color reads use a private loader/handle boundary;
//! font-engine values remain separate. No native theme implementation is bundled.
//! Value, state precedence and HSL shading semantics follow GTK 3.24.52 deprecated styling
//! sources and gtkcsscolorvalue.c/gtkhsla.c (GTK contributors, LGPL-2.0-or-later).

use crate::color::{GdkRgba, ProfiledColor, RgbProfile, ascii_double_to_string};
use crate::style_context::StyleContext;
use crate::vector_path::{FlattenedPath, PathFillRule, PathPoint};
use crate::vector_render::{
    VectorGradientInterpolation, VectorGradientSpread, VectorGradientStop, VectorLinearGradient,
    VectorPaint, VectorPaintFill, VectorRadialGradient,
};
use crate::widget_paint::{WidgetPaintPalette, WidgetPaintStyle};
use crate::widget_path::WidgetPathState;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::Rc;
use std::sync::Arc;

const DEFAULT_STYLE_FONT_SIZE: f64 = 16.0;
const HUE_SECTOR: f64 = 60.0;
const HUE_FULL_CIRCLE: f64 = 360.0;
const HUE_GREEN_OFFSET: f64 = 120.0;
const HUE_BLUE_OFFSET: f64 = 240.0;
const DEFAULT_CURRENT_COLOR: GdkRgba = GdkRgba::new(1.0, 0.5, 0.5, 1.0);
const LEGACY_GRADIENT_DEGENERACY: f64 = f64::EPSILON;

// GTK non-Windows system-color fallback and canonical serialization names; native Windows
// theme queries are a separate backend, and these are the pinned Unix values, not a live palette.
const WIN32_SYSTEM_COLOR_NAMES: [&str; 31] = [
    "scrollbar",
    "background",
    "activecaption",
    "inactivecaption",
    "menu",
    "window",
    "windowframe",
    "menutext",
    "windowtext",
    "captiontext",
    "activeborder",
    "inactiveborder",
    "appworkspace",
    "highlight",
    "highlighttext",
    "btnface",
    "btnshadow",
    "graytext",
    "btntext",
    "inactivecaptiontext",
    "btnhighlight",
    "3ddkshadow",
    "3dlight",
    "infotext",
    "infobk",
    "alternatebtnface",
    "hotlight",
    "gradientactivecaption",
    "gradientinactivecaption",
    "menuhilight",
    "menubar",
];
#[cfg(not(windows))]
const WIN32_FALLBACK_RGB: [[u8; 3]; WIN32_SYSTEM_COLOR_NAMES.len()] = [
    [212, 208, 200],
    [58, 110, 165],
    [10, 36, 106],
    [128, 128, 128],
    [212, 208, 200],
    [255, 255, 255],
    [0, 0, 0],
    [0, 0, 0],
    [0, 0, 0],
    [255, 255, 255],
    [212, 208, 200],
    [212, 208, 200],
    [128, 128, 128],
    [10, 36, 106],
    [255, 255, 255],
    [212, 208, 200],
    [128, 128, 128],
    [128, 128, 128],
    [0, 0, 0],
    [212, 208, 200],
    [255, 255, 255],
    [64, 64, 64],
    [212, 208, 200],
    [0, 0, 0],
    [255, 255, 225],
    [181, 181, 181],
    [0, 0, 200],
    [166, 202, 240],
    [192, 192, 192],
    [10, 36, 106],
    [212, 208, 200],
];

pub(crate) fn win32_system_color_id(name: &str) -> Option<i32> {
    WIN32_SYSTEM_COLOR_NAMES
        .iter()
        .position(|known| known.eq_ignore_ascii_case(name))
        .and_then(|index| i32::try_from(index).ok())
}

fn win32_system_color_name(id: i32) -> Option<&'static str> {
    usize::try_from(id)
        .ok()
        .and_then(|id| WIN32_SYSTEM_COLOR_NAMES.get(id))
        .copied()
}

pub(crate) fn win32_theme_color(class: &str, id: i32) -> Result<GdkRgba, StyleValueError> {
    #[cfg(not(windows))]
    {
        let _ = class;
        let rgb = usize::try_from(id)
            .ok()
            .and_then(|id| WIN32_FALLBACK_RGB.get(id))
            .copied()
            .unwrap_or([0, 0, 0]);
        let [red, green, blue] = rgb.map(|value| f64::from(value) / f64::from(u8::MAX));
        Ok(GdkRgba::new(red, green, blue, 1.0))
    }
    #[cfg(windows)]
    {
        win32::color(class, id)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StyleValueError {
    InvalidName,
    InvalidNumber,
    UnknownProperty(String),
    DuplicateProperty(String),
    TypeMismatch(String),
    MissingColor(String),
    ColorCycle(String),
    Unsupported(&'static str),
    ColorDomain,
    GradientDomain,
    Context(String),
}

impl fmt::Display for StyleValueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "style value: {self:?}")
    }
}

impl std::error::Error for StyleValueError {}

#[derive(Clone, Debug)]
pub struct SymbolicColor(Rc<ColorExpression>);

#[derive(Debug)]
enum ColorExpression {
    Literal(GdkRgba),
    Name(String),
    Alpha(SymbolicColor, f64),
    Shade(SymbolicColor, f64),
    Mix(SymbolicColor, SymbolicColor, f64),
    Win32(String, i32),
    Current,
}

impl SymbolicColor {
    fn from_expression(expression: ColorExpression) -> Self {
        Self(Rc::new(expression))
    }

    pub fn new_literal(color: GdkRgba) -> Self {
        Self::from_expression(ColorExpression::Literal(color))
    }

    pub fn new_name(name: &str) -> Result<Self, StyleValueError> {
        validate_text(name)?;
        Ok(Self::from_expression(ColorExpression::Name(
            name.to_owned(),
        )))
    }

    pub fn new_alpha(color: &Self, factor: f64) -> Self {
        Self::from_expression(ColorExpression::Alpha(color.clone(), factor))
    }

    pub fn new_shade(color: &Self, factor: f64) -> Self {
        Self::from_expression(ColorExpression::Shade(color.clone(), factor))
    }

    pub fn new_mix(first: &Self, second: &Self, factor: f64) -> Self {
        Self::from_expression(ColorExpression::Mix(first.clone(), second.clone(), factor))
    }

    pub fn new_win32(class: &str, id: i32) -> Result<Self, StyleValueError> {
        validate_text(class)?;
        Ok(Self::from_expression(ColorExpression::Win32(
            class.to_ascii_lowercase(),
            id,
        )))
    }

    /// Converts a CSS @define-color expression (lighter and darker are shade 1.3 and 0.7).
    pub(crate) fn from_css(expr: &crate::css::CssColorExpr) -> Self {
        use crate::css::CssColorExpr;
        Self::from_expression(match expr {
            CssColorExpr::Fixed(color) => {
                let color = color.convert(RgbProfile::Srgb).color;
                let [red, green, blue] = color.channels();
                ColorExpression::Literal(GdkRgba::new(red, green, blue, color.alpha()))
            }
            CssColorExpr::Current => ColorExpression::Current,
            CssColorExpr::Name(name) => ColorExpression::Name(name.clone()),
            CssColorExpr::Shade(inner, factor) => {
                ColorExpression::Shade(Self::from_css(inner), *factor)
            }
            CssColorExpr::Alpha(inner, factor) => {
                ColorExpression::Alpha(Self::from_css(inner), *factor)
            }
            CssColorExpr::Mix(first, second, factor) => {
                ColorExpression::Mix(Self::from_css(first), Self::from_css(second), *factor)
            }
            CssColorExpr::Win32(class, id) => ColorExpression::Win32(class.clone(), *id),
        })
    }

    pub fn current_color() -> Self {
        Self::from_expression(ColorExpression::Current)
    }

    pub fn reference(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {}

    pub fn resolve(
        &self,
        properties: Option<&StyleProperties>,
    ) -> Result<GdkRgba, StyleValueError> {
        let colors = properties
            .map(|props| props.0.borrow().colors.clone())
            .unwrap_or_default();
        self.resolve_with(&colors, DEFAULT_CURRENT_COLOR, &mut BTreeSet::new())
    }

    fn resolve_with(
        &self,
        colors: &BTreeMap<String, SymbolicColor>,
        current: GdkRgba,
        visiting: &mut BTreeSet<String>,
    ) -> Result<GdkRgba, StyleValueError> {
        Ok(match self.0.as_ref() {
            ColorExpression::Literal(color) => *color,
            ColorExpression::Current => current,
            ColorExpression::Name(name) => {
                if !visiting.insert(name.clone()) {
                    return Err(StyleValueError::ColorCycle(name.clone()));
                }
                let result = colors
                    .get(name)
                    .ok_or_else(|| StyleValueError::MissingColor(name.clone()))?
                    .resolve_with(colors, current, visiting);
                visiting.remove(name);
                result?
            }
            ColorExpression::Alpha(color, factor) => {
                let mut color = color.resolve_with(colors, current, visiting)?;
                color.alpha = unit(color.alpha * factor);
                color
            }
            ColorExpression::Shade(color, factor) => {
                shade(color.resolve_with(colors, current, visiting)?, *factor)
            }
            ColorExpression::Mix(first, second, factor) => {
                let first = first.resolve_with(colors, current, visiting)?;
                let second = second.resolve_with(colors, current, visiting)?;
                let mix = |a: f64, b: f64| unit(a + (b - a) * factor);
                GdkRgba::new(
                    mix(first.red, second.red),
                    mix(first.green, second.green),
                    mix(first.blue, second.blue),
                    mix(first.alpha, second.alpha),
                )
            }
            ColorExpression::Win32(class, id) => win32_theme_color(class, *id)?,
        })
    }

    pub fn to_css_string(&self) -> Result<String, StyleValueError> {
        let mut output = String::new();
        self.append_css(&mut output)?;
        Ok(output)
    }

    fn append_css(&self, output: &mut String) -> Result<(), StyleValueError> {
        match self.0.as_ref() {
            ColorExpression::Literal(color) => output.push_str(
                &color
                    .to_string()
                    .map_err(|_| StyleValueError::ColorDomain)?,
            ),
            ColorExpression::Name(name) => {
                output.push('@');
                output.push_str(name);
            }
            ColorExpression::Current => output.push_str("currentColor"),
            ColorExpression::Alpha(color, factor) | ColorExpression::Shade(color, factor) => {
                output.push_str(if matches!(self.0.as_ref(), ColorExpression::Alpha(_, _)) {
                    "alpha("
                } else {
                    "shade("
                });
                color.append_css(output)?;
                output.push_str(", ");
                output.push_str(&ascii_double_to_string(*factor));
                output.push(')');
            }
            ColorExpression::Mix(first, second, factor) => {
                output.push_str("mix(");
                first.append_css(output)?;
                output.push_str(", ");
                second.append_css(output)?;
                output.push_str(", ");
                output.push_str(&ascii_double_to_string(*factor));
                output.push(')');
            }
            ColorExpression::Win32(class, id) => {
                output.push_str("-gtk-win32-color(");
                output.push_str(class);
                output.push_str(", ");
                match win32_system_color_name(*id) {
                    Some(name) => output.push_str(name),
                    None => output.push_str(&id.to_string()),
                }
                output.push(')');
            }
        }
        Ok(())
    }
}

fn unit(value: f64) -> f64 {
    value.clamp(0.0, 1.0)
}

pub(crate) fn shade(color: GdkRgba, factor: f64) -> GdkRgba {
    // Preserve the source comparison order for raw doubles. f64 min/max ignore
    // individual NaNs and therefore cannot select the same HSLA components.
    let (maximum, minimum) = if color.red > color.green {
        (
            if color.red > color.blue {
                color.red
            } else {
                color.blue
            },
            if color.green < color.blue {
                color.green
            } else {
                color.blue
            },
        )
    } else {
        (
            if color.green > color.blue {
                color.green
            } else {
                color.blue
            },
            if color.red < color.blue {
                color.red
            } else {
                color.blue
            },
        )
    };
    let lightness = (maximum + minimum) / 2.0;
    let delta = maximum - minimum;
    let saturation = if maximum == minimum {
        0.0
    } else if lightness <= 0.5 {
        delta / (maximum + minimum)
    } else {
        delta / (2.0 - maximum - minimum)
    };
    let mut hue = if maximum == minimum {
        0.0
    } else if color.red == maximum {
        (color.green - color.blue) / delta
    } else if color.green == maximum {
        2.0 + (color.blue - color.red) / delta
    } else if color.blue == maximum {
        4.0 + (color.red - color.green) / delta
    } else {
        0.0
    } * HUE_SECTOR;
    if hue < 0.0 {
        hue += HUE_FULL_CIRCLE;
    }
    let lightness = unit(lightness * factor);
    let saturation = unit(saturation * factor);
    if saturation == 0.0 {
        return GdkRgba::new(lightness, lightness, lightness, color.alpha);
    }
    let m2 = if lightness <= 0.5 {
        lightness * (1.0 + saturation)
    } else {
        lightness + saturation - lightness * saturation
    };
    let m1 = 2.0 * lightness - m2;
    let channel = |offset: f64| {
        let mut h = hue + offset;
        if h > HUE_FULL_CIRCLE {
            h -= HUE_FULL_CIRCLE;
        }
        if h < 0.0 {
            h += HUE_FULL_CIRCLE;
        }
        if h < HUE_SECTOR {
            m1 + (m2 - m1) * h / HUE_SECTOR
        } else if h < HUE_GREEN_OFFSET + HUE_SECTOR {
            m2
        } else if h < HUE_BLUE_OFFSET {
            m1 + (m2 - m1) * (HUE_BLUE_OFFSET - h) / HUE_SECTOR
        } else {
            m1
        }
    };
    GdkRgba::new(
        channel(HUE_GREEN_OFFSET),
        channel(0.0),
        channel(-HUE_GREEN_OFFSET),
        color.alpha,
    )
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GradientGeometry {
    pub start: [f64; 2],
    pub end: [f64; 2],
    pub start_radius: f64,
    pub end_radius: f64,
}

#[derive(Clone, Debug)]
pub struct Gradient(Rc<RefCell<GradientData>>);

#[derive(Clone, Debug)]
struct GradientData {
    geometry: GradientGeometry,
    stops: Vec<(f64, SymbolicColor)>,
}

#[derive(Clone, Debug)]
pub struct ResolvedGradient {
    pub geometry: GradientGeometry,
    pub stops: Vec<(f64, GdkRgba)>,
}

impl Gradient {
    pub fn new_linear(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self::new_radial(x0, y0, 0.0, x1, y1, 0.0)
    }

    pub fn new_radial(x0: f64, y0: f64, radius0: f64, x1: f64, y1: f64, radius1: f64) -> Self {
        Self(Rc::new(RefCell::new(GradientData {
            geometry: GradientGeometry {
                start: [x0, y0],
                end: [x1, y1],
                start_radius: radius0,
                end_radius: radius1,
            },
            stops: Vec::new(),
        })))
    }

    pub fn add_color_stop(&self, offset: f64, color: &SymbolicColor) {
        self.0.borrow_mut().stops.push((offset, color.clone()));
    }

    pub fn reference(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {}

    pub fn resolve(
        &self,
        properties: &StyleProperties,
    ) -> Result<ResolvedGradient, StyleValueError> {
        self.resolve_colors(&properties.named_colors(), DEFAULT_CURRENT_COLOR, false)
    }

    pub fn resolve_for_context(
        &self,
        context: &StyleContext,
    ) -> Result<ResolvedGradient, StyleValueError> {
        let color = context
            .get_color(context.get_state())
            .map_err(|e| StyleValueError::Context(e.to_string()))?;
        if color.profile() != RgbProfile::Srgb {
            return Err(StyleValueError::Unsupported(
                "non-sRGB legacy current color",
            ));
        }
        let [red, green, blue] = color.channels();
        let colors = context.legacy_named_colors();
        self.resolve_colors(&colors, GdkRgba::new(red, green, blue, color.alpha()), true)
    }

    fn resolve_colors(
        &self,
        colors: &BTreeMap<String, SymbolicColor>,
        current: GdkRgba,
        transparent_on_failure: bool,
    ) -> Result<ResolvedGradient, StyleValueError> {
        let data = self.0.borrow();
        let mut stops = Vec::with_capacity(data.stops.len());
        for (offset, color) in &data.stops {
            let color = color.resolve_with(colors, current, &mut BTreeSet::new());
            let color = match color {
                Ok(color) => color,
                Err(_) if transparent_on_failure => GdkRgba::new(0.0, 0.0, 0.0, 0.0),
                Err(error) => return Err(error),
            };
            stops.push((*offset, color));
        }
        Ok(ResolvedGradient {
            geometry: data.geometry,
            stops,
        })
    }

    pub fn to_css_string(&self) -> Result<String, StyleValueError> {
        let data = self.0.borrow();
        let geometry = data.geometry;
        let mut output = String::from("-gtk-gradient (");
        let point = |p: [f64; 2]| {
            format!(
                "{} {}",
                coordinate(p[0], ["left", "center", "right"]),
                coordinate(p[1], ["top", "center", "bottom"]),
            )
        };
        if geometry.start_radius == 0.0 && geometry.end_radius == 0.0 {
            output.push_str(&format!(
                "linear, {}, {}",
                point(geometry.start),
                point(geometry.end)
            ));
        } else {
            output.push_str(&format!(
                "radial, {}, {}, {}, {}",
                point(geometry.start),
                ascii_double_to_string(geometry.start_radius),
                point(geometry.end),
                ascii_double_to_string(geometry.end_radius)
            ));
        }
        for (offset, color) in &data.stops {
            output.push_str(", ");
            if *offset == 0.0 {
                output.push_str("from (");
            } else if *offset == 1.0 {
                output.push_str("to (");
            } else {
                output.push_str(&format!(
                    "color-stop ({}, ",
                    ascii_double_to_string(*offset)
                ));
            }
            color.append_css(&mut output)?;
            output.push(')');
        }
        output.push(')');
        Ok(output)
    }
}

impl ResolvedGradient {
    pub fn into_vector_paint(&self) -> Result<VectorPaint, StyleValueError> {
        self.into_vector_paint_with_interpolation(VectorGradientInterpolation::EncodedSrgb)
    }

    pub fn into_vector_paint_with_interpolation(
        &self,
        interpolation: VectorGradientInterpolation,
    ) -> Result<VectorPaint, StyleValueError> {
        let geometry = self.geometry;
        if geometry
            .start
            .into_iter()
            .chain(geometry.end)
            .chain([geometry.start_radius, geometry.end_radius])
            .any(|v| !v.is_finite())
            || geometry.start_radius < 0.0
            || geometry.end_radius < 0.0
        {
            return Err(StyleValueError::GradientDomain);
        }
        let mut stops = Vec::with_capacity(self.stops.len());
        for (offset, color) in &self.stops {
            if !offset.is_finite() {
                return Err(StyleValueError::GradientDomain);
            }
            stops.push(VectorGradientStop {
                offset: if *offset <= 0.0 {
                    0.0
                } else if *offset >= 1.0 {
                    1.0
                } else {
                    *offset
                },
                color: ProfiledColor::new(
                    [unit(color.red), unit(color.green), unit(color.blue)],
                    unit(color.alpha),
                    RgbProfile::Srgb,
                )
                .map_err(|_| StyleValueError::ColorDomain)?,
            });
        }
        if stops.is_empty() {
            return Ok(VectorPaint::Solid(transparent()?));
        }
        stops.sort_by(|a, b| a.offset.total_cmp(&b.offset));
        let linear = geometry.start_radius == 0.0 && geometry.end_radius == 0.0;
        let delta = [
            geometry.end[0] - geometry.start[0],
            geometry.end[1] - geometry.start[1],
        ];
        if linear
            && delta
                .into_iter()
                .all(|value| value.abs() < LEGACY_GRADIENT_DEGENERACY)
        {
            // Cairo's PAD degeneration averages the first and last straight
            // stops, including alpha; inner stops carry no weight.
            let first = stops[0].color;
            let last = stops.last().ok_or(StyleValueError::GradientDomain)?.color;
            let channels = std::array::from_fn(|index| {
                (first.channels()[index] + last.channels()[index]) * 0.5
            });
            let color = ProfiledColor::new(
                channels,
                (first.alpha() + last.alpha()) * 0.5,
                RgbProfile::Srgb,
            )
            .map_err(|_| StyleValueError::ColorDomain)?;
            return Ok(VectorPaint::Solid(color));
        }
        if !linear
            && (geometry.end_radius - geometry.start_radius).abs() < LEGACY_GRADIENT_DEGENERACY
            && (geometry.start_radius.min(geometry.end_radius) < LEGACY_GRADIENT_DEGENERACY
                || delta
                    .into_iter()
                    .all(|value| value.abs() < 2.0 * LEGACY_GRADIENT_DEGENERACY))
        {
            return Ok(VectorPaint::Solid(transparent()?));
        }
        if stops.len() == 1 {
            let color = stops[0].color;
            stops = vec![
                VectorGradientStop { offset: 0.0, color },
                VectorGradientStop { offset: 1.0, color },
            ];
        }
        if stops[0].offset > 0.0 {
            stops.insert(
                0,
                VectorGradientStop {
                    offset: 0.0,
                    color: stops[0].color,
                },
            );
        }
        let last = *stops.last().ok_or(StyleValueError::GradientDomain)?;
        if last.offset < 1.0 {
            stops.push(VectorGradientStop {
                offset: 1.0,
                color: last.color,
            });
        }
        let start = PathPoint::new(geometry.start[0], geometry.start[1])
            .map_err(|_| StyleValueError::GradientDomain)?;
        let end = PathPoint::new(geometry.end[0], geometry.end[1])
            .map_err(|_| StyleValueError::GradientDomain)?;
        if linear {
            VectorLinearGradient::new(start, end, VectorGradientSpread::Pad, stops)
                .map_err(|_| StyleValueError::GradientDomain)?
                .with_interpolation(interpolation)
                .map(VectorPaint::LinearGradient)
                .map_err(|_| StyleValueError::GradientDomain)
        } else {
            VectorRadialGradient::new_two_circle(
                start,
                geometry.start_radius,
                end,
                geometry.end_radius,
                VectorGradientSpread::Pad,
                stops,
            )
            .map_err(|_| StyleValueError::GradientDomain)?
            .with_interpolation(interpolation)
            .map(VectorPaint::RadialGradient)
            .map_err(|_| StyleValueError::GradientDomain)
        }
    }

    pub fn paint_fill(
        &self,
        path: Arc<FlattenedPath>,
        rule: PathFillRule,
    ) -> Result<VectorPaintFill, StyleValueError> {
        Ok(VectorPaintFill {
            path,
            paint: self.into_vector_paint()?,
            rule,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StyleValueKind {
    Number,
    Bool,
    Text,
    Color,
    Gradient,
    Numbers,
    Font,
    Object(std::any::TypeId),
    Objects,
}

#[derive(Clone, Debug)]
pub enum StyleValue {
    Number(f64),
    Bool(bool),
    Text(String),
    Color(SymbolicColor),
    Gradient(Gradient),
    Numbers(Vec<f64>),
    Font(StyleFontValue),
    Object(StyleObject),
    Objects(Vec<StyleObject>),
}

impl StyleValue {
    pub fn kind(&self) -> StyleValueKind {
        match self {
            Self::Number(_) => StyleValueKind::Number,
            Self::Bool(_) => StyleValueKind::Bool,
            Self::Text(_) => StyleValueKind::Text,
            Self::Color(_) => StyleValueKind::Color,
            Self::Gradient(_) => StyleValueKind::Gradient,
            Self::Numbers(_) => StyleValueKind::Numbers,
            Self::Font(_) => StyleValueKind::Font,
            Self::Object(value) => StyleValueKind::Object(value.as_any().type_id()),
            Self::Objects(_) => StyleValueKind::Objects,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), StyleValueError> {
        match self {
            Self::Number(value) if !value.is_finite() => Err(StyleValueError::InvalidNumber),
            Self::Numbers(values) if values.iter().any(|v| !v.is_finite()) => {
                Err(StyleValueError::InvalidNumber)
            }
            Self::Text(text) => validate_text(text),
            Self::Font(font) => font.validate(),
            _ => Ok(()),
        }
    }
}

// Readable, non-construct typed class specifications. Values and parser owners
// remain Rust-owned; class shadows get distinct identities and live parent lookup.
#[derive(Clone, Debug)]
pub struct StylePropertySpec {
    pub name: String,
    pub default: StyleValue,
}

#[derive(Clone, Debug, Default)]
pub struct StylePropertyRegistry(Rc<StylePropertyRegistryData>);

#[derive(Debug, Default)]
struct StylePropertyRegistryData {
    // Shared between registries made by `sharing` until one of them installs a property.
    local: RefCell<Rc<BTreeMap<String, RegisteredStyleProperty>>>,
    parent: Option<StylePropertyRegistry>,
}

fn canonical_style_property_name(name: &str) -> String {
    name.replace('_', "-")
}

impl StylePropertyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_property(
        &self,
        specification: StylePropertySpec,
    ) -> Result<(), StyleValueError> {
        self.register_property_with_parser(specification, None)
    }

    pub fn register_property_with_parser(
        &self,
        mut specification: StylePropertySpec,
        parser: Option<StylePropertyParser>,
    ) -> Result<(), StyleValueError> {
        validate_text(&specification.name)?;
        if specification.name.is_empty() {
            return Err(StyleValueError::InvalidName);
        }
        specification.name = canonical_style_property_name(&specification.name);
        specification.default.validate()?;
        let mut registry = self.0.local.borrow_mut();
        if registry.contains_key(&specification.name) {
            return Err(StyleValueError::DuplicateProperty(specification.name));
        }
        Rc::make_mut(&mut registry).insert(
            specification.name.clone(),
            RegisteredStyleProperty {
                identity: crate::identity::OwnerId::new(),
                specification,
                parser,
            },
        );
        Ok(())
    }

    fn qualified_property(&self, name: &str) -> Option<RegisteredStyleProperty> {
        let name = canonical_style_property_name(name);
        let mut current = Some(self.clone());
        while let Some(registry) = current {
            if let Some(property) = registry.0.local.borrow().get(&name).cloned() {
                return Some(property);
            }
            current = registry.0.parent.clone();
        }
        None
    }

    pub fn lookup_property(&self, name: &str) -> Option<StylePropertySpec> {
        self.qualified_property(name)
            .map(|property| property.specification)
    }

    /// The specification installed on this registry itself (not a parent), with its parser:
    /// GTK names a CSS style property after the class that installed it.
    pub(crate) fn local_property_with_parser(
        &self,
        name: &str,
    ) -> Option<(StylePropertySpec, Option<StylePropertyParser>)> {
        let name = canonical_style_property_name(name);
        self.0
            .local
            .borrow()
            .get(&name)
            .map(|property| (property.specification.clone(), property.parser.clone()))
    }

    pub fn lookup_property_with_parser(
        &self,
        name: &str,
    ) -> Option<(StylePropertySpec, Option<StylePropertyParser>)> {
        self.qualified_property(name)
            .map(|property| (property.specification, property.parser))
    }

    pub fn list_properties(&self) -> Vec<StylePropertySpec> {
        let mut properties = BTreeMap::new();
        let mut current = Some(self.clone());
        while let Some(registry) = current {
            for (name, property) in registry.0.local.borrow().iter() {
                properties
                    .entry(name.clone())
                    .or_insert_with(|| property.specification.clone());
            }
            current = registry.0.parent.clone();
        }
        properties.into_values().collect()
    }

    pub fn inherited_copy(&self) -> Self {
        let copied = Self::new();
        let mut current = Some(self.clone());
        while let Some(registry) = current {
            for (name, property) in registry.0.local.borrow().iter() {
                Rc::make_mut(&mut copied.0.local.borrow_mut())
                    .entry(name.clone())
                    .or_insert_with(|| property.clone());
            }
            current = registry.0.parent.clone();
        }
        copied
    }

    pub(crate) fn inherited(&self) -> Self {
        Self(Rc::new(StylePropertyRegistryData {
            local: RefCell::default(),
            parent: Some(self.clone()),
        }))
    }

    /// A registry of its own that starts with this one's properties.
    pub(crate) fn sharing(&self) -> Self {
        Self(Rc::new(StylePropertyRegistryData {
            local: RefCell::new(self.0.local.borrow().clone()),
            parent: self.0.parent.clone(),
        }))
    }

    pub fn with_paint_properties() -> Self {
        let registry = Self::new();
        let literal = |color| StyleValue::Color(SymbolicColor::new_literal(color));
        let defaults = [
            ("color", literal(GdkRgba::new(0.0, 0.0, 0.0, 1.0))),
            (
                "background-color",
                literal(GdkRgba::new(0.0, 0.0, 0.0, 0.0)),
            ),
            (
                "border-color",
                StyleValue::Color(SymbolicColor::current_color()),
            ),
            ("border-width", StyleValue::Number(0.0)),
            ("font-size", StyleValue::Number(DEFAULT_STYLE_FONT_SIZE)),
            (
                "cursor-aspect-ratio",
                StyleValue::Number(f64::from(crate::settings::DEFAULT_CURSOR_ASPECT_RATIO)),
            ),
            ("font", StyleValue::Font(StyleFontValue::default())),
            (
                "cursor-color",
                StyleValue::Object(StyleObject::new(None::<crate::gdk_values::GdkColor>)),
            ),
            (
                "secondary-cursor-color",
                StyleValue::Object(StyleObject::new(None::<crate::gdk_values::GdkColor>)),
            ),
            ("padding-left", StyleValue::Number(0.0)),
            ("padding-top", StyleValue::Number(0.0)),
            ("padding-right", StyleValue::Number(0.0)),
            ("padding-bottom", StyleValue::Number(0.0)),
        ];
        for (name, default) in defaults {
            Rc::make_mut(&mut registry.0.local.borrow_mut()).insert(
                name.to_owned(),
                RegisteredStyleProperty {
                    identity: crate::identity::OwnerId::new(),
                    specification: StylePropertySpec {
                        name: name.to_owned(),
                        default,
                    },
                    parser: None,
                },
            );
        }
        registry
    }
}

#[derive(Clone, Debug)]
pub struct StyleProperties(Rc<RefCell<StylePropertiesData>>);

#[derive(Clone, Copy, Default)]
pub(crate) struct StyleValueOverrides {
    pub foreground: Option<ProfiledColor>,
    pub background: Option<ProfiledColor>,
    pub font_size: Option<f64>,
}

// Stored values remember which registered specification they were set for, so an inherited
// class shadow never silently adopts values typed for the property it shadows.
#[derive(Debug)]
struct StylePropertiesData {
    registry: StylePropertyRegistry,
    colors: BTreeMap<String, SymbolicColor>,
    properties: BTreeMap<String, BTreeMap<u32, StyleValue>>,
    property_sources: BTreeMap<String, crate::identity::OwnerId>,
}

impl StyleProperties {
    pub fn new(registry: StylePropertyRegistry) -> Self {
        Self(Rc::new(RefCell::new(StylePropertiesData {
            registry,
            colors: BTreeMap::new(),
            properties: BTreeMap::new(),
            property_sources: BTreeMap::new(),
        })))
    }

    /// True while no color is mapped and no property value is stored: such values change no
    /// computed style, whatever their registry holds.
    pub(crate) fn is_empty(&self) -> bool {
        let data = self.0.borrow();
        data.colors.is_empty() && data.properties.values().all(BTreeMap::is_empty)
    }

    pub fn lookup_color(&self, name: &str) -> Option<SymbolicColor> {
        self.0.borrow().colors.get(name).cloned()
    }

    pub(crate) fn named_colors(&self) -> BTreeMap<String, SymbolicColor> {
        self.0.borrow().colors.clone()
    }

    pub fn map_color(&self, name: &str, color: &SymbolicColor) -> Result<(), StyleValueError> {
        validate_text(name)?;
        self.0
            .borrow_mut()
            .colors
            .insert(name.to_owned(), color.clone());
        Ok(())
    }

    pub fn unmap_color(&self, name: &str) -> bool {
        self.0.borrow_mut().colors.remove(name).is_some()
    }

    pub fn clear(&self) {
        let retired = {
            let mut data = self.0.borrow_mut();
            data.property_sources.clear();
            std::mem::take(&mut data.properties)
        };
        drop(retired);
    }

    pub fn get_property(
        &self,
        name: &str,
        state: WidgetPathState,
    ) -> Result<StyleValue, StyleValueError> {
        let canonical_name = canonical_style_property_name(name);
        let name = canonical_name.as_str();
        let data = self.0.borrow();
        let property = data
            .registry
            .qualified_property(name)
            .ok_or_else(|| StyleValueError::UnknownProperty(name.to_owned()))?;
        // An inherited class shadow is a distinct specification. Previously
        // stored values must not silently migrate into its new type/default.
        let stored = (data.property_sources.get(name) == Some(&property.identity))
            .then(|| data.properties.get(name))
            .flatten();
        Ok(stored
            .and_then(|states| select_stored_style_value(name, states, state.bits()))
            .unwrap_or(property.specification.default))
    }

    pub fn explicit_property(&self, name: &str, state: WidgetPathState) -> Option<StyleValue> {
        let data = self.0.borrow();
        if data.properties.is_empty() {
            return None;
        }
        let canonical_name = canonical_style_property_name(name);
        let name = canonical_name.as_str();
        let property = data.registry.qualified_property(name)?;
        if data.property_sources.get(name) != Some(&property.identity) {
            return None;
        }
        data.properties
            .get(name)
            .and_then(|states| select_stored_style_value(name, states, state.bits()))
    }

    pub fn set_property(
        &self,
        name: &str,
        state: WidgetPathState,
        value: StyleValue,
    ) -> Result<(), StyleValueError> {
        let canonical_name = canonical_style_property_name(name);
        let name = canonical_name.as_str();
        value.validate()?;
        let mut data = self.0.borrow_mut();
        let property = data
            .registry
            .qualified_property(name)
            .ok_or_else(|| StyleValueError::UnknownProperty(name.to_owned()))?;
        if property.specification.default.kind() != value.kind() {
            return Err(StyleValueError::TypeMismatch(name.to_owned()));
        }
        let same_source = data.property_sources.get(name) == Some(&property.identity);
        let value = if let StyleValue::Font(incoming) = &value {
            if let Some(StyleValue::Font(previous)) = data
                .properties
                .get(name)
                .filter(|_| same_source)
                .and_then(|states| states.get(&state.bits()))
            {
                let mut merged = previous.clone();
                merged.merge(incoming, true);
                StyleValue::Font(merged)
            } else {
                value
            }
        } else {
            value
        };
        let retired_source = if same_source {
            None
        } else {
            data.properties.remove(name)
        };
        data.property_sources
            .insert(name.to_owned(), property.identity);
        let retired = data
            .properties
            .entry(name.to_owned())
            .or_default()
            .insert(state.bits(), value);
        drop(data);
        drop((retired_source, retired));
        Ok(())
    }

    pub fn set_property_from_text(
        &self,
        name: &str,
        state: WidgetPathState,
        text: &str,
    ) -> Result<(), StyleValueError> {
        let canonical_name = canonical_style_property_name(name);
        let name = canonical_name.as_str();
        validate_text(text)?;
        let registry = self.0.borrow().registry.clone();
        let property = registry
            .qualified_property(name)
            .ok_or_else(|| StyleValueError::UnknownProperty(name.to_owned()))?;
        let parser = property.parser.ok_or(StyleValueError::Unsupported(
            "property has no registered text parser",
        ))?;
        let value = parser.parse(text)?;
        self.set_property(name, state, value)
    }

    pub fn unset_property(
        &self,
        name: &str,
        state: WidgetPathState,
    ) -> Result<(), StyleValueError> {
        let canonical_name = canonical_style_property_name(name);
        let name = canonical_name.as_str();
        let mut data = self.0.borrow_mut();
        let property = data
            .registry
            .qualified_property(name)
            .ok_or_else(|| StyleValueError::UnknownProperty(name.to_owned()))?;
        let retired = if data.property_sources.get(name) == Some(&property.identity) {
            data.properties
                .get_mut(name)
                .and_then(|states| states.remove(&state.bits()))
        } else {
            None
        };
        drop(data);
        drop(retired);
        Ok(())
    }

    pub fn get(
        &self,
        state: WidgetPathState,
        names: &[&str],
    ) -> Result<Vec<StyleValue>, StyleValueError> {
        names
            .iter()
            .map(|name| self.get_property(name, state))
            .collect()
    }

    pub fn get_valist(
        &self,
        state: WidgetPathState,
        names: &[&str],
    ) -> Result<Vec<StyleValue>, StyleValueError> {
        self.get(state, names)
    }

    /// Sets values in order; an error leaves the earlier values applied.
    pub fn set(
        &self,
        state: WidgetPathState,
        values: &[(&str, StyleValue)],
    ) -> Result<(), StyleValueError> {
        values
            .iter()
            .try_for_each(|(name, value)| self.set_property(name, state, value.clone()))
    }

    pub fn set_valist(
        &self,
        state: WidgetPathState,
        values: &[(&str, StyleValue)],
    ) -> Result<(), StyleValueError> {
        self.set(state, values)
    }

    pub fn merge(&self, source: &Self, replace: bool) -> Result<(), StyleValueError> {
        let (colors, properties) = {
            let source = source.0.borrow();
            let properties = source
                .properties
                .iter()
                .filter(|(name, _)| {
                    source
                        .registry
                        .qualified_property(name)
                        .is_some_and(|property| {
                            source.property_sources.get(*name) == Some(&property.identity)
                        })
                })
                .map(|(name, states)| (name.clone(), states.clone()))
                .collect::<BTreeMap<_, _>>();
            (source.colors.clone(), properties)
        };
        let mut target = self.0.borrow_mut();
        let mut merged_colors = target.colors.clone();
        let mut merged_properties = target
            .properties
            .iter()
            .filter(|(name, _)| {
                target
                    .registry
                    .qualified_property(name)
                    .is_some_and(|property| {
                        target.property_sources.get(*name) == Some(&property.identity)
                    })
            })
            .map(|(name, states)| (name.clone(), states.clone()))
            .collect::<BTreeMap<_, _>>();
        let mut merged_sources = target
            .property_sources
            .iter()
            .filter(|(name, _)| merged_properties.contains_key(*name))
            .map(|(name, identity)| (name.clone(), *identity))
            .collect::<BTreeMap<_, _>>();
        for (name, color) in colors {
            if replace || !merged_colors.contains_key(&name) {
                merged_colors.insert(name, color);
            }
        }
        for (name, states) in properties {
            let property = target
                .registry
                .qualified_property(&name)
                .ok_or_else(|| StyleValueError::UnknownProperty(name.clone()))?;
            let specification = property.specification;
            merged_sources.insert(name.clone(), property.identity);
            let merged = merged_properties.entry(name.clone()).or_default();
            for (state, value) in states {
                if replace && state == 0 && matches!(&value, StyleValue::Font(_)) {
                    merged.clear();
                }
                if specification.default.kind() != value.kind() {
                    return Err(StyleValueError::TypeMismatch(name));
                }
                if let (Some(StyleValue::Font(existing)), StyleValue::Font(incoming)) =
                    (merged.get_mut(&state), &value)
                {
                    existing.merge(incoming, replace);
                } else if let (Some(StyleValue::Objects(existing)), StyleValue::Objects(incoming)) =
                    (merged.get_mut(&state), &value)
                {
                    existing.extend(incoming.iter().cloned());
                } else if let (Some(StyleValue::Numbers(existing)), StyleValue::Numbers(incoming)) =
                    (merged.get_mut(&state), &value)
                {
                    existing.extend(incoming.iter().copied());
                } else if replace || !merged.contains_key(&state) {
                    merged.insert(state, value);
                }
            }
        }
        target.colors = merged_colors;
        target.property_sources = merged_sources;
        let retired = std::mem::replace(&mut target.properties, merged_properties);
        drop(target);
        drop(retired);
        Ok(())
    }

    pub fn apply_to_paint(
        &self,
        state: WidgetPathState,
        mut paint: WidgetPaintStyle,
    ) -> Result<WidgetPaintStyle, StyleValueError> {
        let colors = self.0.borrow().colors.clone();
        let color = self.resolve_paint_color("color", state, &colors, DEFAULT_CURRENT_COLOR)?;
        let current = GdkRgba::new(
            color.channels()[0],
            color.channels()[1],
            color.channels()[2],
            color.alpha(),
        );
        let background = self.resolve_paint_color("background-color", state, &colors, current)?;
        let border = self.resolve_paint_color("border-color", state, &colors, current)?;
        let palette = WidgetPaintPalette {
            text: color,
            background,
            border,
        };
        paint.normal = palette;
        paint.disabled = palette;
        paint.active = palette;
        paint.active_disabled = palette;
        paint.font_size = self.number_property("font-size", state)?;
        if paint.font_size <= 0.0 {
            return Err(StyleValueError::InvalidNumber);
        }
        paint.border_width = self.rounded_pixel_property("border-width", state)?;
        paint.padding.left = self.rounded_pixel_property("padding-left", state)?;
        paint.padding.top = self.rounded_pixel_property("padding-top", state)?;
        paint.padding.right = self.rounded_pixel_property("padding-right", state)?;
        paint.padding.bottom = self.rounded_pixel_property("padding-bottom", state)?;
        Ok(paint)
    }

    fn explicit_palette(
        &self,
        state: WidgetPathState,
        mut palette: WidgetPaintPalette,
        overrides: StyleValueOverrides,
    ) -> Result<WidgetPaintPalette, StyleValueError> {
        let colors = self.0.borrow().colors.clone();
        let rgba = |color: ProfiledColor| {
            let channels = color.channels();
            GdkRgba::new(channels[0], channels[1], channels[2], color.alpha())
        };
        if let Some(foreground) = overrides.foreground {
            palette.text = foreground;
        } else if self.explicit_property("color", state).is_some() {
            palette.text = self.resolve_paint_color("color", state, &colors, rgba(palette.text))?;
        }
        let current = rgba(palette.text);
        for (name, target) in [
            ("background-color", &mut palette.background),
            ("border-color", &mut palette.border),
        ] {
            if name == "background-color" {
                if let Some(background) = overrides.background {
                    *target = background;
                    continue;
                }
            }
            if self.explicit_property(name, state).is_some() {
                *target = self.resolve_paint_color(name, state, &colors, current)?;
            }
        }
        Ok(palette)
    }

    pub(crate) fn apply_to_computed(
        &self,
        state: WidgetPathState,
        mut computed: crate::css::CssComputedStyle,
        overrides: StyleValueOverrides,
    ) -> Result<crate::css::CssComputedStyle, StyleValueError> {
        let palette = self.explicit_palette(
            state,
            WidgetPaintPalette {
                text: computed.color,
                background: computed.background,
                border: computed.border,
            },
            overrides,
        )?;
        computed.color = palette.text;
        computed.background = palette.background;
        if self.explicit_property("border-color", state).is_some() {
            computed.set_uniform_border_color(palette.border);
        }
        if let Some(font_size) = overrides.font_size {
            computed.font_size = font_size;
        } else if self.explicit_property("font-size", state).is_some() {
            let size = self.number_property("font-size", state)?;
            if size < 0.0 {
                return Err(StyleValueError::InvalidNumber);
            }
            computed.font_size = size;
        }
        if self.explicit_property("border-width", state).is_some() {
            computed.set_uniform_border_width(self.rounded_pixel_property("border-width", state)?);
        }
        for (name, target) in [
            ("padding-left", &mut computed.padding.left),
            ("padding-top", &mut computed.padding.top),
            ("padding-right", &mut computed.padding.right),
            ("padding-bottom", &mut computed.padding.bottom),
        ] {
            if self.explicit_property(name, state).is_some() {
                *target = self.rounded_pixel_property(name, state)?;
            }
        }
        Ok(computed)
    }

    pub fn resolve_text_style(
        &self,
        state: WidgetPathState,
        base: &crate::text_attributes::TextFontDescription,
        provider: &dyn crate::text_attributes::TextAttributeFontProvider,
        language: Option<&str>,
        fallback: bool,
        dpi: f64,
        paint: WidgetPaintStyle,
    ) -> Result<(Arc<crate::font::Font>, WidgetPaintStyle), StyleValueError> {
        const POINTS_PER_INCH: f64 = 72.0;
        if !dpi.is_finite() || dpi <= 0.0 {
            return Err(StyleValueError::InvalidNumber);
        }
        if let Some(language) = language {
            validate_text(language)?;
        }
        let mut paint = self.apply_to_paint(state, paint)?;
        let StyleValue::Font(font) = self.get_property("font", state)? else {
            return Err(StyleValueError::TypeMismatch("font".to_owned()));
        };
        let mut merged = StyleFontValue {
            description: base.clone(),
            fields: BTreeSet::new(),
        };
        merged.merge(&font, true);
        if merged.fields.contains(&StyleFontField::Size) {
            paint.font_size = f64::from(merged.description.size)
                / f64::from(crate::text_attributes::TEXT_FONT_SCALE)
                * if merged.description.absolute_size {
                    1.0
                } else {
                    dpi / POINTS_PER_INCH
                };
            if paint.font_size <= 0.0 {
                return Err(StyleValueError::InvalidNumber);
            }
        }
        let font = provider
            .font(Some(&merged.description), language, fallback)
            .map_err(|error| StyleValueError::Context(error.to_string()))?;
        Ok((font, paint))
    }

    pub fn background_fill(
        &self,
        state: WidgetPathState,
        name: &str,
        path: Arc<FlattenedPath>,
        rule: PathFillRule,
    ) -> Result<VectorPaintFill, StyleValueError> {
        match self.get_property(name, state)? {
            StyleValue::Gradient(gradient) => gradient.resolve(self)?.paint_fill(path, rule),
            _ => Err(StyleValueError::TypeMismatch(name.to_owned())),
        }
    }

    fn number_property(&self, name: &str, state: WidgetPathState) -> Result<f64, StyleValueError> {
        match self.get_property(name, state)? {
            StyleValue::Number(value) => Ok(value),
            _ => Err(StyleValueError::TypeMismatch(name.to_owned())),
        }
    }

    pub(crate) fn explicit_pixel_property(
        &self,
        name: &str,
        state: WidgetPathState,
    ) -> Result<Option<u32>, StyleValueError> {
        if self.explicit_property(name, state).is_some() {
            self.rounded_pixel_property(name, state).map(Some)
        } else {
            Ok(None)
        }
    }

    fn rounded_pixel_property(
        &self,
        name: &str,
        state: WidgetPathState,
    ) -> Result<u32, StyleValueError> {
        let value = self.number_property(name, state)?;
        let rounded = value.round();
        if !value.is_finite() || value < 0.0 || rounded > f64::from(u32::MAX) {
            return Err(StyleValueError::InvalidNumber);
        }
        Ok(rounded as u32)
    }

    fn resolve_paint_color(
        &self,
        name: &str,
        state: WidgetPathState,
        colors: &BTreeMap<String, SymbolicColor>,
        current: GdkRgba,
    ) -> Result<ProfiledColor, StyleValueError> {
        match self.get_property(name, state)? {
            StyleValue::Color(color) => color
                .resolve_with(colors, current, &mut BTreeSet::new())?
                .to_profiled(RgbProfile::Srgb)
                .map_err(|_| StyleValueError::ColorDomain),
            _ => Err(StyleValueError::TypeMismatch(name.to_owned())),
        }
    }
}

fn validate_text(value: &str) -> Result<(), StyleValueError> {
    if value.contains('\0') {
        return Err(StyleValueError::InvalidName);
    }
    Ok(())
}

fn coordinate(value: f64, names: [&str; 3]) -> String {
    if value == 0.0 {
        names[0].to_owned()
    } else if value == 0.5 {
        names[1].to_owned()
    } else if value == 1.0 {
        names[2].to_owned()
    } else {
        ascii_double_to_string(value)
    }
}

fn transparent() -> Result<ProfiledColor, StyleValueError> {
    GdkRgba::new(0.0, 0.0, 0.0, 0.0)
        .to_profiled(RgbProfile::Srgb)
        .map_err(|_| StyleValueError::ColorDomain)
}

#[derive(Clone)]
pub struct StyleObject(Rc<dyn std::any::Any>);

impl fmt::Debug for StyleObject {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_tuple("StyleObject")
            .field(&self.as_any().type_id())
            .finish()
    }
}

impl StyleObject {
    pub fn new<T: 'static>(value: T) -> Self {
        Self(Rc::new(value))
    }

    pub fn as_any(&self) -> &dyn std::any::Any {
        self.0.as_ref()
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum StyleFontField {
    Family,
    Style,
    Variant,
    Weight,
    Stretch,
    Size,
}

pub(crate) const STYLE_FONT_DEFAULT_DPI: f64 = 96.0;
pub(crate) const STYLE_FONT_POINTS_PER_INCH: f64 = 72.0;

fn select_stored_style_value(
    name: &str,
    states: &BTreeMap<u32, StyleValue>,
    state: u32,
) -> Option<StyleValue> {
    let mut candidates = states.iter().rev().filter(|(candidate, _)| {
        **candidate == 0 || (**candidate & state != 0 && **candidate & !state == 0)
    });
    let (_, first) = candidates.next()?;
    let StyleValue::Font(first_font) = first else {
        return Some(first.clone());
    };
    if name != "font" {
        return Some(first.clone());
    }
    let mut font = first_font.clone();
    for (_, value) in candidates {
        if let StyleValue::Font(incoming) = value {
            font.merge(incoming, false);
        }
    }
    Some(StyleValue::Font(font))
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyleFontValue {
    pub description: crate::text_attributes::TextFontDescription,
    pub fields: BTreeSet<StyleFontField>,
}

impl StyleFontValue {
    pub(crate) fn css_properties(&self) -> crate::css::CssFontProperties {
        crate::css::CssFontProperties {
            family: self
                .fields
                .contains(&StyleFontField::Family)
                .then(|| self.description.family.clone())
                .flatten(),
            style: self
                .fields
                .contains(&StyleFontField::Style)
                .then_some(self.description.style),
            variant: self
                .fields
                .contains(&StyleFontField::Variant)
                .then_some(self.description.variant),
            weight: self
                .fields
                .contains(&StyleFontField::Weight)
                .then_some(self.description.weight),
            stretch: self
                .fields
                .contains(&StyleFontField::Stretch)
                .then_some(self.description.stretch),
            relative_weight: None,
            inherited_fields: 0,
        }
    }

    pub(crate) fn from_description(
        value: &crate::text_attributes::TextFontDescriptionValue,
    ) -> Self {
        use crate::text_attributes::TextAttributeKey as Key;
        let fields = [
            (Key::Family, StyleFontField::Family),
            (Key::Style, StyleFontField::Style),
            (Key::Variant, StyleFontField::Variant),
            (Key::Weight, StyleFontField::Weight),
            (Key::Stretch, StyleFontField::Stretch),
            (Key::Size, StyleFontField::Size),
        ]
        .into_iter()
        .filter_map(|(key, field)| value.is_set(key).then_some(field))
        .collect();
        Self {
            description: value.description.clone(),
            fields,
        }
    }

    pub(crate) fn css_size(&self, dpi: f64) -> Result<Option<f64>, StyleValueError> {
        self.validate()?;
        if !self.fields.contains(&StyleFontField::Size) {
            return Ok(None);
        }
        if !dpi.is_finite() || dpi <= 0.0 {
            return Err(StyleValueError::InvalidNumber);
        }
        // GTK3's font shorthand divides the integers before storing the double
        // CSS size. Direct shaping descriptions keep their own precision.
        let size = f64::from(self.description.size / crate::text_attributes::TEXT_FONT_SCALE);
        Ok(Some(if self.description.absolute_size {
            size
        } else {
            size * dpi / STYLE_FONT_POINTS_PER_INCH
        }))
    }

    fn validate(&self) -> Result<(), StyleValueError> {
        if let Some(family) = &self.description.family {
            validate_text(family)?;
        }
        if self.description.size < 0 || self.description.weight < 0 {
            return Err(StyleValueError::InvalidNumber);
        }
        Ok(())
    }

    pub(crate) fn merge(&mut self, incoming: &Self, replace: bool) {
        for field in &incoming.fields {
            if !replace && self.fields.contains(field) {
                continue;
            }
            match field {
                StyleFontField::Family => {
                    self.description.family = incoming.description.family.clone()
                }
                StyleFontField::Style => self.description.style = incoming.description.style,
                StyleFontField::Variant => self.description.variant = incoming.description.variant,
                StyleFontField::Weight => self.description.weight = incoming.description.weight,
                StyleFontField::Stretch => self.description.stretch = incoming.description.stretch,
                StyleFontField::Size => {
                    self.description.size = incoming.description.size;
                    self.description.absolute_size = incoming.description.absolute_size;
                }
            }
            self.fields.insert(*field);
        }
    }
}

pub type StyleParseCallback = dyn Fn(&str) -> Result<StyleValue, StyleValueError>;

#[derive(Clone)]
pub struct StylePropertyParser(Rc<StyleParseCallback>);

impl fmt::Debug for StylePropertyParser {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("StylePropertyParser")
    }
}

impl StylePropertyParser {
    pub(crate) fn for_default_value(value: &StyleValue) -> Option<Self> {
        match value {
            StyleValue::Color(_) => Some(Self::new(Rc::new(|text| {
                let color = rc_property_parse_color(text)?;
                let maximum = f64::from(u16::MAX);
                Ok(StyleValue::Color(SymbolicColor::new_literal(GdkRgba::new(
                    f64::from(color.red) / maximum,
                    f64::from(color.green) / maximum,
                    f64::from(color.blue) / maximum,
                    1.0,
                ))))
            }))),
            _ => None,
        }
    }

    pub fn new(callback: Rc<StyleParseCallback>) -> Self {
        Self(callback)
    }

    pub fn parse(&self, text: &str) -> Result<StyleValue, StyleValueError> {
        validate_text(text)?;
        let parsed = (self.0)(text)?;
        parsed.validate()?;
        Ok(parsed)
    }
}

#[derive(Clone, Debug)]
struct RegisteredStyleProperty {
    identity: crate::identity::OwnerId,
    specification: StylePropertySpec,
    parser: Option<StylePropertyParser>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RcEnumValue {
    pub value: i32,
    pub name: String,
    pub nickname: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RcFlagsValue {
    pub value: u32,
    pub name: String,
    pub nickname: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RcRequisition {
    pub width: i32,
    pub height: i32,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RcToken {
    Integer(u64),
    Float(f64),
    Identifier(String),
    Text(String),
    ByteText(Vec<u8>),
    Punctuation(u8),
    Error(StyleValueError),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum RcPathPriority {
    Lowest = 0,
    Gtk = 4,
    Application = 8,
    Theme = 10,
    Rc = 12,
    Highest = 15,
}

#[derive(Clone, Debug, PartialEq)]
pub enum RcExpected {
    Character(u8),
    State,
    Priority,
    Color,
    FloatingPoint,
    Identifier,
    End,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RcParseError {
    pub expected: RcExpected,
    pub actual: Option<RcToken>,
    pub token_index: usize,
    pub scope: u32,
    pub cause: Option<StyleValueError>,
}

/// Owned RC token stream. State/priority parsing leaves scope zero selected on
/// failure (source protocol); color parsing consumes one expression, leaving any suffix.
#[derive(Clone, Debug, Default)]
pub struct RcScanner {
    input: String,
    byte_index: usize,
    cached: Option<RcToken>,
    cursor: usize,
    scope: u32,
    last: Option<RcToken>,
    last_index: usize,
    binding_dialect: bool,
}

impl RcScanner {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn for_binding(input: &str) -> Result<Self, StyleValueError> {
        let mut scanner = Self::new();
        scanner.binding_dialect = true;
        scanner.input_text(input.split('\0').next().unwrap_or_default())?;
        Ok(scanner)
    }

    pub fn input_text(&mut self, input: &str) -> Result<(), StyleValueError> {
        validate_text(input)?;
        self.input = input.to_owned();
        self.byte_index = 0;
        self.cached = None;
        self.cursor = 0;
        self.last = None;
        self.last_index = 0;
        Ok(())
    }

    pub fn scope(&self) -> u32 {
        self.scope
    }

    pub fn set_scope(&mut self, scope: u32) -> u32 {
        std::mem::replace(&mut self.scope, scope)
    }

    pub fn peek_token(&mut self) -> Option<&RcToken> {
        if self.cached.is_none() && self.byte_index < self.input.len() {
            let result = rc_scan_token_prefix(
                &self.input.as_bytes()[self.byte_index..],
                false,
                Some(1),
                self.binding_dialect,
            );
            match result {
                Ok((tokens, consumed)) => {
                    self.byte_index += consumed;
                    self.cached = tokens.into_iter().next();
                }
                Err(error) => {
                    self.byte_index = self.input.len();
                    self.cached = Some(RcToken::Error(error));
                }
            }
        }
        self.cached.as_ref()
    }

    pub fn next_token(&mut self) -> Option<RcToken> {
        let token = self.peek_token().cloned();
        self.cached = None;
        self.last = token.clone();
        self.last_index = self.cursor;
        if token.is_some() {
            self.cursor += 1;
        }
        token
    }

    pub fn token_index(&self) -> usize {
        self.cursor
    }

    fn error(&self, expected: RcExpected, cause: Option<StyleValueError>) -> RcParseError {
        RcParseError {
            expected,
            actual: self.last.clone(),
            token_index: self.last_index,
            scope: self.scope,
            cause: cause.or_else(|| match self.last.as_ref() {
                Some(RcToken::Error(error)) => Some(error.clone()),
                _ => None,
            }),
        }
    }

    fn expect(&mut self, character: u8) -> Result<(), RcParseError> {
        if self.next_token() == Some(RcToken::Punctuation(character)) {
            Ok(())
        } else {
            Err(self.error(RcExpected::Character(character), None))
        }
    }

    pub fn parse_state(&mut self) -> Result<crate::style_context::LegacyStyleState, RcParseError> {
        let saved = self.set_scope(0);
        self.expect(b'[')?;
        let state = match self.next_token() {
            Some(RcToken::Identifier(name)) => match name.as_str() {
                "NORMAL" => crate::style_context::LegacyStyleState::Normal,
                "ACTIVE" => crate::style_context::LegacyStyleState::Active,
                "PRELIGHT" => crate::style_context::LegacyStyleState::Prelight,
                "SELECTED" => crate::style_context::LegacyStyleState::Selected,
                "INSENSITIVE" => crate::style_context::LegacyStyleState::Insensitive,
                _ => return Err(self.error(RcExpected::State, None)),
            },
            _ => return Err(self.error(RcExpected::State, None)),
        };
        self.expect(b']')?;
        self.set_scope(saved);
        Ok(state)
    }

    pub fn parse_priority(&mut self) -> Result<RcPathPriority, RcParseError> {
        let saved = self.set_scope(0);
        self.expect(b':')?;
        let priority = match self.next_token() {
            Some(RcToken::Identifier(name)) => match name.as_str() {
                "lowest" => RcPathPriority::Lowest,
                "gtk" => RcPathPriority::Gtk,
                "application" => RcPathPriority::Application,
                "theme" => RcPathPriority::Theme,
                "rc" => RcPathPriority::Rc,
                "highest" => RcPathPriority::Highest,
                _ => return Err(self.error(RcExpected::Priority, None)),
            },
            _ => return Err(self.error(RcExpected::Priority, None)),
        };
        self.set_scope(saved);
        Ok(priority)
    }

    pub fn parse_color(&mut self) -> Result<crate::gdk_values::GdkColor, RcParseError> {
        self.parse_color_full(&BTreeMap::new())
    }

    pub fn parse_color_full(
        &mut self,
        named: &BTreeMap<String, crate::gdk_values::GdkColor>,
    ) -> Result<crate::gdk_values::GdkColor, RcParseError> {
        self.parse_color_expression(named)
    }

    fn color_channel(&mut self) -> Result<u16, RcParseError> {
        match self.next_token() {
            Some(RcToken::Integer(value)) => {
                Ok((value as i32).clamp(0, i32::from(u16::MAX)) as u16)
            }
            Some(RcToken::Float(value)) => Ok((value * f64::from(u16::MAX))
                .trunc()
                .clamp(0.0, f64::from(u16::MAX))
                as u16),
            _ => Err(self.error(RcExpected::FloatingPoint, None)),
        }
    }

    fn color_factor(&mut self) -> Result<f64, RcParseError> {
        let negative = self.peek_token() == Some(&RcToken::Punctuation(b'-'));
        if negative {
            self.next_token();
        }
        match self.next_token() {
            Some(RcToken::Float(value)) => Ok(if negative { -value } else { value }),
            _ => Err(self.error(RcExpected::FloatingPoint, None)),
        }
    }

    fn parse_color_expression(
        &mut self,
        named: &BTreeMap<String, crate::gdk_values::GdkColor>,
    ) -> Result<crate::gdk_values::GdkColor, RcParseError> {
        use crate::gdk_values::GdkColor;
        match self.next_token() {
            Some(RcToken::Punctuation(b'{')) => {
                let red = self.color_channel()?;
                self.expect(b',')?;
                let green = self.color_channel()?;
                self.expect(b',')?;
                let blue = self.color_channel()?;
                self.expect(b'}')?;
                Ok(GdkColor {
                    pixel: 0,
                    red,
                    green,
                    blue,
                })
            }
            Some(RcToken::Text(value)) => GdkColor::parse(value.split('\0').next().unwrap_or(""))
                .map_err(|_| self.error(RcExpected::Color, Some(StyleValueError::InvalidName))),
            Some(RcToken::ByteText(value)) => {
                let end = value
                    .iter()
                    .position(|byte| *byte == 0)
                    .unwrap_or(value.len());
                let value = std::str::from_utf8(&value[..end]).map_err(|_| {
                    self.error(RcExpected::Color, Some(StyleValueError::InvalidName))
                })?;
                GdkColor::parse(value)
                    .map_err(|_| self.error(RcExpected::Color, Some(StyleValueError::InvalidName)))
            }
            Some(RcToken::Punctuation(b'@')) => {
                let Some(RcToken::Identifier(name)) = self.next_token() else {
                    return Err(self.error(RcExpected::Identifier, None));
                };
                named
                    .get(&name)
                    .copied()
                    .map(|color| GdkColor { pixel: 0, ..color })
                    .ok_or_else(|| {
                        self.error(
                            RcExpected::Identifier,
                            Some(StyleValueError::MissingColor(name)),
                        )
                    })
            }
            Some(RcToken::Identifier(name))
                if matches!(name.as_str(), "mix" | "shade" | "lighter" | "darker") =>
            {
                self.expect(b'(')?;
                let factor = match name.as_str() {
                    "lighter" => RC_LIGHTER_FACTOR,
                    "darker" => RC_DARKER_FACTOR,
                    _ => {
                        let value = self.color_factor()?;
                        self.expect(b',')?;
                        value
                    }
                };
                let first = self.parse_color_expression(named)?;
                if name == "mix" {
                    self.expect(b',')?;
                    let second = self.parse_color_expression(named)?;
                    self.expect(b')')?;
                    let channel = |a: u16, b: u16| -> Result<u16, RcParseError> {
                        let value = factor * f64::from(a) + (1.0 - factor) * f64::from(b);
                        if !value.is_finite()
                            || value < f64::from(i32::MIN)
                            || value > f64::from(i32::MAX)
                        {
                            return Err(
                                self.error(RcExpected::Color, Some(StyleValueError::ColorDomain))
                            );
                        }
                        Ok(value.trunc() as i32 as u16)
                    };
                    Ok(GdkColor {
                        pixel: 0,
                        red: channel(first.red, second.red)?,
                        green: channel(first.green, second.green)?,
                        blue: channel(first.blue, second.blue)?,
                    })
                } else {
                    self.expect(b')')?;
                    let unit = f64::from(u16::MAX);
                    let color = shade(
                        GdkRgba::new(
                            f64::from(first.red) / unit,
                            f64::from(first.green) / unit,
                            f64::from(first.blue) / unit,
                            1.0,
                        ),
                        factor,
                    );
                    Ok(GdkColor {
                        pixel: 0,
                        red: (color.red * unit) as u16,
                        green: (color.green * unit) as u16,
                        blue: (color.blue * unit) as u16,
                    })
                }
            }
            _ => Err(self.error(RcExpected::Color, None)),
        }
    }
}

const RC_LIGHTER_FACTOR: f64 = 1.3;
const RC_DARKER_FACTOR: f64 = 0.7;

pub fn rc_scanner_new() -> RcScanner {
    RcScanner::new()
}

pub fn rc_parse_state(
    scanner: &mut RcScanner,
) -> Result<crate::style_context::LegacyStyleState, RcParseError> {
    scanner.parse_state()
}

pub fn rc_parse_priority(scanner: &mut RcScanner) -> Result<RcPathPriority, RcParseError> {
    scanner.parse_priority()
}

pub fn rc_parse_color(
    scanner: &mut RcScanner,
) -> Result<crate::gdk_values::GdkColor, RcParseError> {
    scanner.parse_color()
}

pub fn rc_parse_color_full(
    scanner: &mut RcScanner,
    named: &BTreeMap<String, crate::gdk_values::GdkColor>,
) -> Result<crate::gdk_values::GdkColor, RcParseError> {
    scanner.parse_color_full(named)
}

// The RC scanner accepts unsigned decimal, binary, octal, hex and dollar-hex; minus is separate.
// Border/requisition parsers stop at the closing brace; enum/flags/color need EOF.
fn rc_tokens(input: &str) -> Result<Vec<RcToken>, StyleValueError> {
    rc_scan_tokens(input, false)
}

fn rc_scan_tokens(input: &str, stop_at_brace: bool) -> Result<Vec<RcToken>, StyleValueError> {
    rc_scan_token_prefix(input.as_bytes(), stop_at_brace, None, false).map(|(tokens, _)| tokens)
}

const SCANNER_OCTAL_RADIX: u16 = 8;
const SCANNER_OCTAL_DIGITS: usize = 3;

/// Shared GScanner quoted-byte rules: single quotes are literal; double quotes decode byte
/// escapes (up to three octal digits, NUL and non-UTF8 included). Index is after the closing quote.
pub(crate) fn scan_quoted_bytes(
    input: &[u8],
    start: usize,
) -> Result<(Vec<u8>, usize), StyleValueError> {
    let quote = *input
        .get(start)
        .filter(|quote| matches!(**quote, b'\'' | b'"'))
        .ok_or(StyleValueError::InvalidName)?;
    let mut index = start + 1;
    let mut text = Vec::new();
    loop {
        let mut next = *input.get(index).ok_or(StyleValueError::InvalidName)?;
        index += 1;
        if next == quote {
            return Ok((text, index));
        }
        if next == b'\\' && quote == b'"' {
            let escaped = *input.get(index).ok_or(StyleValueError::InvalidName)?;
            index += 1;
            next = if (b'0'..=b'7').contains(&escaped) {
                let mut value = u16::from(escaped - b'0');
                for _ in 1..SCANNER_OCTAL_DIGITS {
                    let Some(digit) = input
                        .get(index)
                        .copied()
                        .filter(|digit| (b'0'..=b'7').contains(digit))
                    else {
                        break;
                    };
                    value = value * SCANNER_OCTAL_RADIX + u16::from(digit - b'0');
                    index += 1;
                }
                value as u8
            } else {
                match escaped {
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'b' => 8,
                    b'f' => 12,
                    other => other,
                }
            };
        }
        text.push(next);
    }
}

fn scanner_unsigned_integer(input: &str, radix: u32, binding_dialect: bool) -> Option<u64> {
    match u64::from_str_radix(input, radix) {
        Ok(value) => Some(value),
        Err(error) if binding_dialect && *error.kind() == std::num::IntErrorKind::PosOverflow => {
            Some(u64::MAX)
        }
        Err(_) => None,
    }
}

/// Scans up to token_limit tokens (all when None), returning them and the consumed byte count.
fn rc_scan_token_prefix(
    input: &[u8],
    stop_at_brace: bool,
    token_limit: Option<usize>,
    binding_dialect: bool,
) -> Result<(Vec<RcToken>, usize), StyleValueError> {
    if input.contains(&0) {
        return Err(StyleValueError::InvalidName);
    }
    let mut tokens = Vec::new();
    let bytes = input;
    let mut index = 0;
    while index < bytes.len() {
        if token_limit == Some(tokens.len()) {
            break;
        }
        match bytes[index] {
            b' ' | b'\t' | b'\r' | b'\n' => index += 1,
            b'#' => {
                while index < bytes.len() && bytes[index] != b'\n' {
                    index += 1;
                }
            }
            b'/' if bytes.get(index + 1) == Some(&b'*') => {
                let rest = &input[index + 2..];
                let end = rest
                    .windows(2)
                    .position(|pair| pair == b"*/")
                    .ok_or(StyleValueError::InvalidName)?;
                index += end + 4;
            }
            b'\'' | b'"' => {
                let (text, consumed) = scan_quoted_bytes(input, index)?;
                index = consumed;
                tokens.push(match String::from_utf8(text) {
                    Ok(text) => RcToken::Text(text),
                    Err(error) => RcToken::ByteText(error.into_bytes()),
                });
            }
            first if first.is_ascii_alphabetic() || first == b'_' => {
                let start = index;
                index += 1;
                while bytes.get(index).is_some_and(|next| {
                    next.is_ascii_alphanumeric() || matches!(*next, b'-' | b'_')
                }) {
                    index += 1;
                }
                if index - start == 1 {
                    tokens.push(RcToken::Punctuation(first));
                } else {
                    let name = std::str::from_utf8(&input[start..index])
                        .map_err(|_| StyleValueError::InvalidName)?;
                    tokens.push(RcToken::Identifier(name.to_owned()));
                }
            }
            first
                if first.is_ascii_digit()
                    || first == b'$' && !binding_dialect
                    || first == b'.' && bytes.get(index + 1).is_some_and(u8::is_ascii_digit) =>
            {
                let start = index;
                index += 1;
                while bytes.get(index).is_some_and(|next| {
                    next.is_ascii_alphanumeric()
                        || *next == b'.'
                        || matches!(*next, b'+' | b'-')
                            && bytes
                                .get(index.wrapping_sub(1))
                                .is_some_and(|previous| matches!(*previous, b'e' | b'E'))
                }) {
                    index += 1;
                }
                let number = std::str::from_utf8(&input[start..index])
                    .map_err(|_| StyleValueError::InvalidNumber)?;
                let integer = if let Some(value) = number.strip_prefix('$') {
                    scanner_unsigned_integer(value, 16, binding_dialect)
                } else if let Some(value) = number
                    .strip_prefix("0x")
                    .or_else(|| number.strip_prefix("0X"))
                {
                    scanner_unsigned_integer(value, 16, binding_dialect)
                } else if let Some(value) = number
                    .strip_prefix("0b")
                    .or_else(|| number.strip_prefix("0B"))
                {
                    if binding_dialect {
                        None
                    } else {
                        scanner_unsigned_integer(value, 2, binding_dialect)
                    }
                } else if number.len() > 1
                    && number.starts_with('0')
                    && !number.contains(['.', 'e', 'E'])
                {
                    scanner_unsigned_integer(&number[1..], 8, binding_dialect)
                } else {
                    scanner_unsigned_integer(number, 10, binding_dialect)
                };
                if let Some(integer) = integer {
                    tokens.push(RcToken::Integer(integer));
                } else if number.contains(['.', 'e', 'E'])
                    && !number.starts_with(['$'])
                    && !number.starts_with("0x")
                    && !number.starts_with("0X")
                {
                    let value = number
                        .parse::<f64>()
                        .map_err(|_| StyleValueError::InvalidNumber)?;
                    if !binding_dialect && !value.is_finite() {
                        return Err(StyleValueError::InvalidNumber);
                    }
                    tokens.push(RcToken::Float(value));
                } else {
                    return Err(StyleValueError::InvalidNumber);
                }
            }
            punctuation => {
                tokens.push(RcToken::Punctuation(punctuation));
                index += 1;
                if stop_at_brace && punctuation == b'}' {
                    break;
                }
            }
        }
    }
    Ok((tokens, index))
}

fn rc_braced_integers(input: &str, count: usize) -> Result<Vec<u64>, StyleValueError> {
    let tokens = rc_scan_tokens(input, true)?;
    let mut cursor = 0;
    if tokens.get(cursor) != Some(&RcToken::Punctuation(b'{')) {
        return Err(StyleValueError::InvalidName);
    }
    cursor += 1;
    let mut values = Vec::new();
    for index in 0..count {
        let Some(RcToken::Integer(value)) = tokens.get(cursor) else {
            return Err(StyleValueError::InvalidNumber);
        };
        values.push(*value);
        cursor += 1;
        if tokens.get(cursor)
            != Some(&RcToken::Punctuation(if index + 1 == count {
                b'}'
            } else {
                b','
            }))
        {
            return Err(StyleValueError::InvalidName);
        }
        cursor += 1;
    }
    Ok(values)
}

pub fn rc_property_parse_border(
    input: &str,
) -> Result<crate::widget_layout::Border, StyleValueError> {
    let values = rc_braced_integers(input, 4)?;
    Ok(crate::widget_layout::Border {
        left: values[0] as i16,
        right: values[1] as i16,
        top: values[2] as i16,
        bottom: values[3] as i16,
    })
}

pub fn rc_property_parse_requisition(input: &str) -> Result<RcRequisition, StyleValueError> {
    let values = rc_braced_integers(input, 2)?;
    Ok(RcRequisition {
        width: values[0] as i32,
        height: values[1] as i32,
    })
}

pub fn rc_property_parse_enum(input: &str, values: &[RcEnumValue]) -> Result<i32, StyleValueError> {
    let tokens = rc_tokens(input)?;
    let value = match tokens.as_slice() {
        [value] => value,
        [
            RcToken::Punctuation(b'('),
            value,
            RcToken::Punctuation(b')'),
        ] => value,
        _ => return Err(StyleValueError::InvalidName),
    };
    match value {
        RcToken::Integer(value) => Ok(*value as i32),
        RcToken::Identifier(name) => values
            .iter()
            .find(|value| &value.name == name)
            .or_else(|| values.iter().find(|value| &value.nickname == name))
            .map(|value| value.value)
            .ok_or(StyleValueError::InvalidName),
        _ => Err(StyleValueError::InvalidName),
    }
}

pub fn rc_property_parse_flags(
    input: &str,
    values: &[RcFlagsValue],
) -> Result<u32, StyleValueError> {
    let tokens = rc_tokens(input)?;
    let mut braced = false;
    let body = if let [
        RcToken::Punctuation(b'('),
        body @ ..,
        RcToken::Punctuation(b')'),
    ] = tokens.as_slice()
    {
        braced = true;
        body
    } else {
        tokens.as_slice()
    };
    if body.is_empty() || body.len() % 2 == 0 || !braced && body.len() != 1 {
        return Err(StyleValueError::InvalidName);
    }
    let mut result = 0;
    for (index, token) in body.iter().enumerate() {
        if index % 2 == 1 {
            if *token != RcToken::Punctuation(b'|') {
                return Err(StyleValueError::InvalidName);
            }
            continue;
        }
        result |= match token {
            RcToken::Integer(value) => *value as u32,
            RcToken::Identifier(name) => values
                .iter()
                .find(|value| &value.name == name)
                .or_else(|| values.iter().find(|value| &value.nickname == name))
                .map(|value| value.value)
                .ok_or(StyleValueError::InvalidName)?,
            _ => return Err(StyleValueError::InvalidName),
        };
    }
    Ok(result)
}

pub fn rc_property_parse_color(
    input: &str,
) -> Result<crate::gdk_values::GdkColor, StyleValueError> {
    let mut scanner = RcScanner::new();
    scanner.input_text(input)?;
    let color = scanner
        .parse_color()
        .map_err(|error| error.cause.unwrap_or(StyleValueError::InvalidName))?;
    if scanner.next_token().is_some() {
        return Err(StyleValueError::InvalidName);
    }
    Ok(color)
}

/// The value of a widget style property declared in CSS (-GtkWidget-focus-line-width: 3),
/// parsed as GTK's CSS provider does for the property's type: the class parser when one is
/// installed, otherwise numbers, true/false, quoted strings and colors (a GdkColor rounds
/// each channel as rgba * 65535 + 0.5). None when the text does not parse, so the lookup falls
/// through to the next source as GTK's provider does.
pub(crate) fn parse_css_style_property(
    text: &str,
    default: &StyleValue,
    parser: Option<&StylePropertyParser>,
) -> Option<StyleValue> {
    let text = text.trim();
    if let Some(parser) = parser {
        return parser
            .parse(text)
            .ok()
            .filter(|value| value.kind() == default.kind());
    }
    match default {
        StyleValue::Number(_) => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(StyleValue::Number),
        StyleValue::Bool(_) => match text {
            "true" => Some(StyleValue::Bool(true)),
            "false" => Some(StyleValue::Bool(false)),
            _ => None,
        },
        StyleValue::Text(_) => css_quoted_string(text).map(StyleValue::Text),
        StyleValue::Color(_) => GdkRgba::parse(text)
            .ok()
            .map(|color| StyleValue::Color(SymbolicColor::new_literal(color))),
        StyleValue::Object(object)
            if object
                .as_any()
                .downcast_ref::<Option<crate::gdk_values::GdkColor>>()
                .is_some() =>
        {
            let color = GdkRgba::parse(text).ok()?;
            let channel = |value: f64| (value * f64::from(u16::MAX) + 0.5) as u16;
            Some(StyleValue::Object(StyleObject::new(Some(
                crate::gdk_values::GdkColor {
                    pixel: 0,
                    red: channel(color.red),
                    green: channel(color.green),
                    blue: channel(color.blue),
                },
            ))))
        }
        _ => None,
    }
}

// A CSS string token: single or double quotes, backslash escaping the next character.
fn css_quoted_string(text: &str) -> Option<String> {
    let quote = text.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    let mut result = String::new();
    let mut chars = text[1..].chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => result.push(chars.next()?),
            c if c == quote => return chars.next().is_none().then_some(result),
            c => result.push(c),
        }
    }
    None
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use super::{GdkRgba, StyleValueError, validate_text};
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
    use std::ffi::c_void;
    use std::ptr;

    type Handle = *mut c_void;
    type SystemColor = unsafe extern "system" fn(i32) -> u32;
    type ThemeFlag = unsafe extern "system" fn() -> i32;
    type OpenTheme = unsafe extern "system" fn(Handle, *const u16) -> Handle;
    type CloseTheme = unsafe extern "system" fn(Handle) -> i32;
    type ThemeColor = unsafe extern "system" fn(Handle, i32) -> u32;
    const COLORREF_COMPONENT_BITS: u32 = u8::BITS;
    const COLORREF_COMPONENT_MASK: u32 = u8::MAX as u32;
    const THEME_LIBRARY: &str = "uxtheme.dll";
    const SYSTEM_COLOR_LIBRARY: &str = "user32.dll";

    struct ThemeApi {
        _library: Library,
        app_themed: ThemeFlag,
        theme_active: ThemeFlag,
        open: OpenTheme,
        close: CloseTheme,
        color: ThemeColor,
    }

    impl ThemeApi {
        fn load() -> Option<Self> {
            // SAFETY: Restrict fixed OS DLL names to System32. The platform
            // library's process attach/detach routines require no toolkit state.
            let library =
                unsafe { Library::load_with_flags(THEME_LIBRARY, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                    .ok()?;
            // SAFETY: Fixed exports use the documented Win32 ABI (BOOL/HRESULT i32, COLORREF u32,
            // HWND/HTHEME pointers); copied dispatches cannot outlive the loaded library owner.
            let (app_themed, theme_active, open, close, color) = unsafe {
                (
                    *library.get::<ThemeFlag>(b"IsAppThemed\0").ok()?,
                    *library.get::<ThemeFlag>(b"IsThemeActive\0").ok()?,
                    *library.get::<OpenTheme>(b"OpenThemeData\0").ok()?,
                    *library.get::<CloseTheme>(b"CloseThemeData\0").ok()?,
                    *library.get::<ThemeColor>(b"GetThemeSysColor\0").ok()?,
                )
            };
            Some(Self {
                _library: library,
                app_themed,
                theme_active,
                open,
                close,
                color,
            })
        }

        fn read(&self, class: &[u16], id: i32) -> Option<u32> {
            if class.last() != Some(&0) {
                return None;
            }
            // SAFETY: Both dispatches are live system exports with no pointer
            // arguments. Queries and the owned handle stay on this caller thread.
            let enabled = unsafe { (self.app_themed)() != 0 && (self.theme_active)() != 0 };
            if !enabled {
                return None;
            }
            // SAFETY: The caller supplies owned, NUL-terminated UTF16 for this
            // synchronous call; null HWND selects class data without a window.
            let handle = unsafe { (self.open)(ptr::null_mut(), class.as_ptr()) };
            let theme = ThemeHandle { api: self, handle };
            // SAFETY: A nonnull handle came from this library/thread and stays owned until after
            // the query; null selects the global system color; any signed color ID is valid.
            let value = unsafe { (self.color)(theme.handle, id) };
            Some(value)
        }
    }

    struct ThemeHandle<'a> {
        api: &'a ThemeApi,
        handle: Handle,
    }

    impl Drop for ThemeHandle<'_> {
        fn drop(&mut self) {
            if !self.handle.is_null() {
                // SAFETY: This scope exclusively owns the OpenThemeData handle; the borrowed API
                // keeps the DLL loaded through this one close on the original thread.
                let _ = unsafe { (self.api.close)(self.handle) };
            }
        }
    }

    pub(super) fn color(class: &str, id: i32) -> Result<GdkRgba, StyleValueError> {
        validate_text(class)?;
        let wide: Vec<u16> = class.encode_utf16().chain([0]).collect();
        let themed = ThemeApi::load().and_then(|api| api.read(&wide, id));
        let value = if let Some(value) = themed {
            value
        } else {
            // SAFETY: A fixed OS DLL is loaded exclusively from System32;
            // its standard initialization requires no toolkit-specific state.
            let library = unsafe {
                Library::load_with_flags(SYSTEM_COLOR_LIBRARY, LOAD_LIBRARY_SEARCH_SYSTEM32)
            }
            .map_err(|error| StyleValueError::Context(error.to_string()))?;
            // SAFETY: GetSysColor has the documented system fn(i32)->DWORD ABI;
            // the library stays loaded through the call and no dispatch escapes.
            let query = unsafe { library.get::<SystemColor>(b"GetSysColor\0") }
                .map_err(|error| StyleValueError::Context(error.to_string()))?;
            // SAFETY: The live function takes any signed color index and returns
            // COLORREF, including zero for an unsupported index; no pointers.
            unsafe { query(id) }
        };
        let component = |index: u32| {
            f64::from((value >> (index * COLORREF_COMPONENT_BITS)) & COLORREF_COMPONENT_MASK)
                / f64::from(u8::MAX)
        };
        Ok(GdkRgba::new(component(0), component(1), component(2), 1.0))
    }
}
