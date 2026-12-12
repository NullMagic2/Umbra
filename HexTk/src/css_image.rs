//! Module: hex_toolkit.css_image
//! Purpose: Parse, compute and paint GTK3 CSS images and multi-layer backgrounds.
//! Created: 2026-11-12
//! Architecture: css.rs hands image and background-* text here. Specified images keep color
//! references into the declaring sheet and compute per node to owned CssImage values; layers
//! paint as positioned vector inks, rasterized repeat tiles and blend groups for
//! CssComputedStyle::background_layers. Behavior references: GTK3.24.52 gtkcssimage*.c,
//! gtkcssbgsizevalue.c, gtkcsspositionvalue.c and gtkrenderbackground.c, GTK authors,
//! LGPL-2.1-or-later; the Rust implementation is independent.

#![deny(unsafe_code)]

use crate::color::{ProfiledColor, RgbProfile};
use crate::css::{
    CssCalc, CssColorExpr, CssColorScope, CssError, CssGradientPaintError, CssImageReference,
    CssImageUrl, CssImageUrlId, CssLengthPercent, CssNumberFlags, CssStylesheet, CssValueTables,
    PaintColor,
};
use crate::geometry::{LogicalRect, PixelDimensions, PixelRect};
use crate::icon_theme::{IconLookupFlags, IconSymbolicColors, IconTheme};
use crate::image::ImagePixels;
use crate::surface::{CpuSurface, MAX_COLOR_CHANNEL, RgbaPixel};
use crate::vector_path::{FlattenOptions, PathCommand, PathFillRule, PathPoint, PathSnapshot};
use crate::vector_render::{
    MAX_VECTOR_GRADIENT_STOPS, VectorClipRect, VectorClippedPaintFill, VectorCoverage,
    VectorGradientInterpolation, VectorGradientSpread, VectorGradientStop, VectorImageExtend,
    VectorImageFilter, VectorImageInterpolation, VectorImagePaint, VectorLinearGradient,
    VectorPaint, VectorPaintFill, VectorRadialGradient, VectorScene,
};
use crate::vector_transform::VectorTransform;
use std::fmt;
use std::sync::Arc;

const CSS_PERCENT: f64 = 100.0;
const CSS_CENTER_PERCENT: f64 = 50.0;
const CSS_FULL_TURN: f64 = 360.0;
const CSS_HALF_TURN: f64 = 180.0;
const CSS_QUARTER_TURN: f64 = 90.0;
const CSS_HALF: f64 = 0.5;
const CSS_MIN_GRADIENT_STOPS: usize = 2;
/// Parsed stops leave room for the two padding stops a vector gradient may need.
const CSS_MAX_GRADIENT_STOPS: usize = MAX_VECTOR_GRADIENT_STOPS - 2;
const CSS_CROSS_FADE_DEFAULT_PROGRESS: f64 = 0.5;
const CSS_MAX_IMAGE_NESTING: usize = 8;
/// Half-pixel rounding of an SVG intrinsic size, as image decoding sizes SVG documents.
const CSS_SVG_PIXEL_ROUNDING: f64 = 0.5;
/// Recolored renders kept per symbolic SVG URL (state palettes such as hover and backdrop).
const CSS_RECOLOR_RENDERS: usize = 8;
const CSS_LEGACY_LINEAR_ARGUMENTS: usize = 2;
const CSS_LEGACY_RADIAL_ARGUMENTS: usize = 4;
/// image() with no loadable image and no color paints red (gtkcssimagefallback.c).
const CSS_FALLBACK_MISSING: RgbaPixel = RgbaPixel::new(u8::MAX, 0, 0, u8::MAX);
/// Win32 theme parts have no theme outside Windows; GTK paints them magenta.
const CSS_WIN32_PART_MISSING: RgbaPixel = RgbaPixel::new(u8::MAX, 0, u8::MAX, u8::MAX);
const CSS_POSITION_KEYWORDS: [(&str, f64, CssAxis); 5] = [
    ("left", 0.0, CssAxis::Horizontal),
    ("right", CSS_PERCENT, CssAxis::Horizontal),
    ("top", 0.0, CssAxis::Vertical),
    ("bottom", CSS_PERCENT, CssAxis::Vertical),
    ("center", CSS_CENTER_PERCENT, CssAxis::Either),
];
const CSS_RADIAL_EXTENTS: [(&str, CssRadialExtent); 4] = [
    ("closest-side", CssRadialExtent::ClosestSide),
    ("farthest-side", CssRadialExtent::FarthestSide),
    ("closest-corner", CssRadialExtent::ClosestCorner),
    ("farthest-corner", CssRadialExtent::FarthestCorner),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CssAxis {
    Horizontal,
    Vertical,
    Either,
}

/// Node values that lengths inside images resolve against.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CssLengthContext {
    pub font_size: f64,
    pub default_size: f64,
    pub dpi: f64,
}

impl CssLengthContext {
    pub(crate) const DEFAULT: Self = Self {
        font_size: crate::css::DEFAULT_CSS_FONT_SIZE,
        default_size: crate::css::DEFAULT_CSS_FONT_SIZE,
        dpi: crate::style_values::STYLE_FONT_DEFAULT_DPI,
    };

    fn resolve(self, calc: CssCalc) -> Result<CssLengthPercent, CssError> {
        calc.length_percent(self.font_size, self.default_size, self.dpi)
    }
}

/// Per-node inputs of image computation: node color, color cascade, lengths, the icon palette
/// and the window scale that -gtk-scaled selects with.
pub(crate) struct CssImageCompute<'c, 's> {
    pub sheet: &'c CssStylesheet,
    pub color: ProfiledColor,
    pub scope: &'c CssColorScope<'s>,
    pub lengths: CssLengthContext,
    pub palette: &'c IconSymbolicColors,
}

// ---------------------------------------------------------------------------------------------
// Specified values

#[derive(Clone, Copy, Debug)]
struct CssStopSpec {
    color: PaintColor,
    position: Option<CssCalc>,
}

#[derive(Clone, Debug)]
pub(crate) struct CssLinearSpec {
    direction: CssGradientDirection,
    stops: Arc<[CssStopSpec]>,
    repeating: bool,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CssPositionSpec {
    x: CssCalc,
    y: CssCalc,
}

impl CssPositionSpec {
    const CENTER: Self = Self {
        x: CssCalc::percent(CSS_CENTER_PERCENT),
        y: CssCalc::percent(CSS_CENTER_PERCENT),
    };

    fn compute(self, lengths: CssLengthContext) -> Result<CssPosition, CssError> {
        Ok(CssPosition {
            x: lengths.resolve(self.x)?,
            y: lengths.resolve(self.y)?,
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum CssRadialSizeSpec {
    Extent(CssRadialExtent),
    Explicit([CssCalc; 2]),
}

#[derive(Clone, Debug)]
pub(crate) struct CssRadialSpec {
    circle: bool,
    size: CssRadialSizeSpec,
    position: CssPositionSpec,
    stops: Arc<[CssStopSpec]>,
    repeating: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct CssLegacySpec {
    radial: bool,
    points: [[f64; 2]; 2],
    radii: [f64; 2],
    stops: Arc<[(f64, PaintColor)]>,
}

/// Parsed image as GTK3 reads it: gradients, url(), -gtk-gradient, -gtk-icontheme,
/// -gtk-scaled, -gtk-recolor, cross-fade(), image() and -gtk-win32-theme-part.
#[derive(Clone, Debug)]
pub(crate) enum CssImageSpec {
    Linear(CssLinearSpec),
    Radial(CssRadialSpec),
    Legacy(CssLegacySpec),
    Url(CssImageUrlId),
    Recolor {
        url: CssImageUrlId,
        palette: Option<Arc<[(Arc<str>, PaintColor)]>>,
    },
    IconTheme(Arc<str>),
    Scaled(Arc<[CssImageSpec]>),
    CrossFade {
        progress: f64,
        end: Box<CssImageSpec>,
        start: Option<Box<CssImageSpec>>,
    },
    Fallback {
        images: Arc<[CssImageSpec]>,
        color: Option<PaintColor>,
    },
    Win32Part,
}

impl CssImageSpec {
    pub(crate) fn uses_url(&self, id: usize) -> bool {
        match self {
            Self::Url(url) | Self::Recolor { url, .. } => url.0 == id,
            Self::Scaled(images) | Self::Fallback { images, .. } => {
                images.iter().any(|image| image.uses_url(id))
            }
            Self::CrossFade { end, start, .. } => {
                end.uses_url(id) || start.as_ref().is_some_and(|start| start.uses_url(id))
            }
            _ => false,
        }
    }

    pub(crate) fn compute(&self, input: &CssImageCompute<'_, '_>) -> Result<CssImage, CssError> {
        let paint = |color: PaintColor| {
            input.scope.paint(color, input.color).unwrap_or_else(|| {
                ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb)
            })
        };
        let stops = |stops: &[CssStopSpec]| -> Result<Arc<[CssColorStop]>, CssError> {
            stops
                .iter()
                .map(|stop| {
                    Ok(CssColorStop {
                        color: paint(stop.color),
                        position: stop
                            .position
                            .map(|position| input.lengths.resolve(position))
                            .transpose()?,
                    })
                })
                .collect()
        };
        let url = |id: CssImageUrlId| -> Result<(CssImageUrl, CssImageReference), CssError> {
            let reference = input.sheet.image_reference(id)?;
            let url = input
                .sheet
                .image_url(reference)
                .cloned()
                .ok_or(CssError::InvalidContext)?;
            Ok((url, reference))
        };
        Ok(match self {
            Self::Linear(spec) => CssImage::Linear(CssLinearGradient {
                direction: spec.direction,
                stops: stops(&spec.stops)?,
                repeating: spec.repeating,
            }),
            Self::Radial(spec) => CssImage::Radial(CssRadialGradient {
                circle: spec.circle,
                size: match spec.size {
                    CssRadialSizeSpec::Extent(extent) => CssRadialSize::Extent(extent),
                    CssRadialSizeSpec::Explicit([width, height]) => CssRadialSize::Explicit([
                        input.lengths.resolve(width)?,
                        input.lengths.resolve(height)?,
                    ]),
                },
                position: spec.position.compute(input.lengths)?,
                stops: stops(&spec.stops)?,
                repeating: spec.repeating,
            }),
            Self::Legacy(spec) => CssImage::Legacy(CssLegacyGradient {
                radial: spec.radial,
                points: spec.points,
                radii: spec.radii,
                stops: spec
                    .stops
                    .iter()
                    .map(|(offset, color)| (*offset, paint(*color)))
                    .collect(),
            }),
            Self::Url(id) => {
                let (url, reference) = url(*id)?;
                CssImage::Url(CssUrlImage::new(url, reference, None))
            }
            Self::Recolor { url: id, palette } => {
                let (url, reference) = url(*id)?;
                let colors = match palette {
                    Some(entries) => {
                        let named = entries
                            .iter()
                            .map(|(name, color)| (name.clone(), paint(*color)))
                            .collect::<Vec<_>>();
                        css_palette_colors(input.color, &named)
                    }
                    None => input.palette.clone(),
                };
                CssImage::Url(CssUrlImage::new(url, reference, Some(colors)))
            }
            Self::IconTheme(name) => CssImage::IconTheme(CssIconThemeImage {
                name: name.clone(),
                colors: input.palette.clone(),
                scale: 1,
                theme: None,
                theme_revision: None,
            }),
            Self::Scaled(images) => CssImage::Scaled(CssScaledImage {
                images: images
                    .iter()
                    .map(|image| image.compute(input))
                    .collect::<Result<_, _>>()?,
                scale: 1,
            }),
            Self::CrossFade {
                progress,
                end,
                start,
            } => CssImage::CrossFade(CssCrossFadeImage {
                progress: *progress,
                end: Some(Box::new(end.compute(input)?)),
                start: start
                    .as_ref()
                    .map(|start| start.compute(input).map(Box::new))
                    .transpose()?,
            }),
            Self::Fallback { images, color } => CssImage::Fallback(CssFallbackImage {
                images: images
                    .iter()
                    .map(|image| image.compute(input))
                    .collect::<Result<_, _>>()?,
                color: color.map(paint),
            }),
            Self::Win32Part => CssImage::Win32Part,
        })
    }
}

/// Parse one GTK3 image function; "none" is handled by the caller.
pub(crate) fn parse_css_image(
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<CssImageSpec, CssError> {
    parse_image(value.trim(), offset, tables, base, 0)
}

fn parse_image(
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
    depth: usize,
) -> Result<CssImageSpec, CssError> {
    if depth > CSS_MAX_IMAGE_NESTING {
        return Err(CssError::Limit { offset });
    }
    let (name, body) = crate::css::css_function(value).ok_or(CssError::Unsupported { offset })?;
    let nested = |text: &str, tables: &mut CssValueTables| {
        parse_image(text.trim(), offset, tables, base, depth + 1)
    };
    Ok(match name.to_ascii_lowercase().as_str() {
        "url" => {
            CssImageSpec::Url(tables.push_image_url(crate::css::css_url_text(value, offset)?, base))
        }
        "linear-gradient" | "repeating-linear-gradient" => CssImageSpec::Linear(parse_linear(
            body,
            offset,
            tables,
            name.len() > "linear-gradient".len(),
        )?),
        "radial-gradient" | "repeating-radial-gradient" => CssImageSpec::Radial(parse_radial(
            body,
            offset,
            tables,
            name.len() > "radial-gradient".len(),
        )?),
        "-gtk-gradient" => CssImageSpec::Legacy(parse_legacy(body, offset, tables)?),
        "-gtk-icontheme" => {
            CssImageSpec::IconTheme(Arc::from(crate::css::css_string_text(body.trim(), offset)?))
        }
        "-gtk-scaled" => {
            let mut images = Vec::new();
            for item in crate::css::css_comma_items(body, offset)? {
                images.push(nested(item, tables)?);
            }
            CssImageSpec::Scaled(images.into())
        }
        "-gtk-recolor" => {
            let items = crate::css::css_comma_items(body, offset)?;
            let url = match nested(items[0], tables)? {
                CssImageSpec::Url(url) => url,
                _ => return Err(CssError::Unsupported { offset }),
            };
            let palette = if items.len() > 1 {
                let mut entries = Vec::new();
                for item in &items[1..] {
                    let (name, color) = item
                        .split_once(char::is_whitespace)
                        .ok_or(CssError::Syntax { offset })?;
                    let color = crate::css::parse_color(color.trim(), offset, tables.colors())?;
                    entries.push((Arc::from(name), color));
                }
                Some(entries.into())
            } else {
                None
            };
            CssImageSpec::Recolor { url, palette }
        }
        "cross-fade" => {
            let items = crate::css::css_comma_items(body, offset)?;
            if items.len() > 2 {
                return Err(CssError::Syntax { offset });
            }
            let first = items[0];
            let leading = first.split_whitespace().next().unwrap_or_default();
            let (progress, end) = if leading.starts_with(|c: char| c.is_ascii_digit() || c == '.') {
                let percent = crate::css::parse_css_numeric(
                    leading,
                    offset,
                    CssNumberFlags {
                        percent: true,
                        ..CssNumberFlags::default()
                    },
                )?
                .number();
                if !(0.0..=1.0).contains(&percent) {
                    return Err(CssError::Limit { offset });
                }
                (percent, first[leading.len()..].trim())
            } else {
                (CSS_CROSS_FADE_DEFAULT_PROGRESS, first)
            };
            let end = Box::new(nested(end, tables)?);
            let start = items
                .get(1)
                .map(|start| nested(start, tables).map(Box::new))
                .transpose()?;
            CssImageSpec::CrossFade {
                progress,
                end,
                start,
            }
        }
        "image" => {
            let items = crate::css::css_comma_items(body, offset)?;
            let mut images = Vec::new();
            let mut color = None;
            for (index, item) in items.iter().enumerate() {
                if crate::css::css_function(item).is_some_and(|(name, _)| css_image_name(name)) {
                    images.push(nested(item, tables)?);
                } else if index + 1 == items.len() {
                    color = Some(crate::css::parse_color(item, offset, tables.colors())?);
                } else {
                    return Err(CssError::Syntax { offset });
                }
            }
            CssImageSpec::Fallback {
                images: images.into(),
                color,
            }
        }
        "-gtk-win32-theme-part" => {
            crate::css::css_comma_items(body, offset)?;
            CssImageSpec::Win32Part
        }
        _ => return Err(CssError::Unsupported { offset }),
    })
}

fn css_image_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "url"
            | "linear-gradient"
            | "repeating-linear-gradient"
            | "radial-gradient"
            | "repeating-radial-gradient"
            | "-gtk-gradient"
            | "-gtk-icontheme"
            | "-gtk-scaled"
            | "-gtk-recolor"
            | "-gtk-win32-theme-part"
            | "cross-fade"
            | "image"
    )
}

fn parse_stops(
    items: &[&str],
    offset: usize,
    tables: &CssValueTables,
) -> Result<Arc<[CssStopSpec]>, CssError> {
    if items.len() < CSS_MIN_GRADIENT_STOPS {
        return Err(CssError::Syntax { offset });
    }
    if items.len() > CSS_MAX_GRADIENT_STOPS {
        return Err(CssError::Limit { offset });
    }
    items
        .iter()
        .map(|item| parse_stop(item, offset, tables))
        .collect()
}

fn parse_stop(item: &str, offset: usize, tables: &CssValueTables) -> Result<CssStopSpec, CssError> {
    if let Ok(color) = crate::css::parse_color(item, offset, tables.colors()) {
        return Ok(CssStopSpec {
            color,
            position: None,
        });
    }
    let words = crate::css::css_words(item, offset)?;
    let last = words.last().ok_or(CssError::Syntax { offset })?;
    let split = last.as_ptr() as usize - item.as_ptr() as usize;
    let position = crate::css::parse_css_numeric(last, offset, CssNumberFlags::LENGTH_PERCENT)?;
    Ok(CssStopSpec {
        color: crate::css::parse_color(item[..split].trim(), offset, tables.colors())?,
        position: Some(position),
    })
}

fn parse_linear(
    body: &str,
    offset: usize,
    tables: &CssValueTables,
    repeating: bool,
) -> Result<CssLinearSpec, CssError> {
    let items = crate::css::css_comma_items(body, offset)?;
    let first = items[0];
    let words = crate::css::css_words(first, offset)?;
    let (direction, stops) = if words
        .first()
        .is_some_and(|word| word.eq_ignore_ascii_case("to"))
    {
        let mut horizontal = 0;
        let mut vertical = 0;
        for word in &words[1..] {
            let (axis, sign) = match word.to_ascii_lowercase().as_str() {
                "left" => (&mut horizontal, -1),
                "right" => (&mut horizontal, 1),
                "top" => (&mut vertical, -1),
                "bottom" => (&mut vertical, 1),
                _ => return Err(CssError::Syntax { offset }),
            };
            if *axis != 0 {
                return Err(CssError::Syntax { offset });
            }
            *axis = sign;
        }
        if horizontal == 0 && vertical == 0 {
            return Err(CssError::Syntax { offset });
        }
        (
            CssGradientDirection::Sides {
                horizontal,
                vertical,
            },
            &items[1..],
        )
    } else if let Ok(angle) = crate::css::parse_css_numeric(first, offset, CssNumberFlags::ANGLE) {
        (CssGradientDirection::Angle(angle.degrees()), &items[1..])
    } else {
        (CssGradientDirection::Angle(CSS_HALF_TURN), &items[..])
    };
    Ok(CssLinearSpec {
        direction,
        stops: parse_stops(stops, offset, tables)?,
        repeating,
    })
}

fn parse_radial(
    body: &str,
    offset: usize,
    tables: &CssValueTables,
    repeating: bool,
) -> Result<CssRadialSpec, CssError> {
    let items = crate::css::css_comma_items(body, offset)?;
    let prelude = parse_stop(items[0], offset, tables).is_err();
    let mut circle = None;
    let mut extent = None;
    let mut sizes = Vec::new();
    let mut position = CssPositionSpec::CENTER;
    if prelude {
        let words = crate::css::css_words(items[0], offset)?;
        let mut index = 0;
        while index < words.len() {
            let word = words[index].to_ascii_lowercase();
            if word == "at" {
                position = parse_position(&words[index + 1..], offset)?;
                break;
            }
            if word == "circle" || word == "ellipse" {
                if circle.replace(word == "circle").is_some() {
                    return Err(CssError::Syntax { offset });
                }
            } else if let Some((_, keyword)) =
                CSS_RADIAL_EXTENTS.iter().find(|(name, _)| *name == word)
            {
                if extent.replace(*keyword).is_some() {
                    return Err(CssError::Syntax { offset });
                }
            } else {
                let size = crate::css::parse_css_numeric(
                    words[index],
                    offset,
                    CssNumberFlags::LENGTH_PERCENT,
                )?;
                if sizes.len() == 2 || size.is_negative_literal() {
                    return Err(CssError::Syntax { offset });
                }
                sizes.push(size);
            }
            index += 1;
        }
    }
    let circle = circle.unwrap_or(sizes.len() == 1);
    let size = match (extent, sizes.as_slice()) {
        (Some(_), [_, ..]) => return Err(CssError::Syntax { offset }),
        (Some(extent), []) => CssRadialSizeSpec::Extent(extent),
        (None, []) => CssRadialSizeSpec::Extent(CssRadialExtent::FarthestCorner),
        (None, [radius]) if circle && !radius.has_percent() => {
            CssRadialSizeSpec::Explicit([*radius, *radius])
        }
        (None, [width, height]) if !circle => CssRadialSizeSpec::Explicit([*width, *height]),
        _ => return Err(CssError::Syntax { offset }),
    };
    Ok(CssRadialSpec {
        circle,
        size,
        position,
        stops: parse_stops(&items[usize::from(prelude)..], offset, tables)?,
        repeating,
    })
}

// -gtk-gradient points: keywords or unit-square numbers; stops: from(), to(), color-stop().
fn parse_legacy(
    body: &str,
    offset: usize,
    tables: &CssValueTables,
) -> Result<CssLegacySpec, CssError> {
    let items = crate::css::css_comma_items(body, offset)?;
    let radial = match items[0].to_ascii_lowercase().as_str() {
        "linear" => false,
        "radial" => true,
        _ => return Err(CssError::Syntax { offset }),
    };
    let arguments = if radial {
        CSS_LEGACY_RADIAL_ARGUMENTS
    } else {
        CSS_LEGACY_LINEAR_ARGUMENTS
    };
    if items.len() < 1 + arguments {
        return Err(CssError::Syntax { offset });
    }
    let point = |text: &str| -> Result<[f64; 2], CssError> {
        let words = crate::css::css_words(text, offset)?;
        if words.len() != 2 {
            return Err(CssError::Syntax { offset });
        }
        let coordinate = |word: &str, axis: CssAxis| -> Result<f64, CssError> {
            match CSS_POSITION_KEYWORDS
                .iter()
                .find(|(name, _, _)| name.eq_ignore_ascii_case(word))
            {
                Some((_, percent, keyword_axis))
                    if *keyword_axis == axis || *keyword_axis == CssAxis::Either =>
                {
                    Ok(percent / CSS_PERCENT)
                }
                Some(_) => Err(CssError::Syntax { offset }),
                None => crate::css::decimal_number(word, offset),
            }
        };
        Ok([
            coordinate(words[0], CssAxis::Horizontal)?,
            coordinate(words[1], CssAxis::Vertical)?,
        ])
    };
    let (points, radii) = if radial {
        (
            [point(items[1])?, point(items[3])?],
            [
                crate::css::decimal_number(items[2], offset)?,
                crate::css::decimal_number(items[4], offset)?,
            ],
        )
    } else {
        ([point(items[1])?, point(items[2])?], [0.0; 2])
    };
    if radii.iter().any(|radius| *radius < 0.0) {
        return Err(CssError::Limit { offset });
    }
    let mut stops = Vec::new();
    for item in &items[1 + arguments..] {
        let (function, arguments) =
            crate::css::css_function(item).ok_or(CssError::Syntax { offset })?;
        let stop = match function.to_ascii_lowercase().as_str() {
            "from" => (0.0, arguments),
            "to" => (1.0, arguments),
            "color-stop" => {
                let (position, color) = arguments
                    .split_once(',')
                    .ok_or(CssError::Syntax { offset })?;
                let position = crate::css::parse_css_numeric(
                    position,
                    offset,
                    CssNumberFlags::NUMBER_PERCENT,
                )?;
                (position.number(), color)
            }
            _ => return Err(CssError::Syntax { offset }),
        };
        if stops.len() == CSS_MAX_GRADIENT_STOPS {
            return Err(CssError::Limit { offset });
        }
        stops.push((
            stop.0,
            crate::css::parse_color(stop.1.trim(), offset, tables.colors())?,
        ));
    }
    Ok(CssLegacySpec {
        radial,
        points,
        radii,
        stops: stops.into(),
    })
}

/// GTK3.24 background-position: one or two keyword or length-percentage values, keyword pairs
/// in either order; a single value centers the other axis.
pub(crate) fn parse_position(words: &[&str], offset: usize) -> Result<CssPositionSpec, CssError> {
    let keyword = |word: &str| {
        CSS_POSITION_KEYWORDS
            .iter()
            .find(|(name, _, _)| name.eq_ignore_ascii_case(word))
            .map(|(_, percent, axis)| (CssCalc::percent(*percent), *axis))
    };
    let numeric =
        |word: &str| crate::css::parse_css_numeric(word, offset, CssNumberFlags::LENGTH_PERCENT);
    let center = CssCalc::percent(CSS_CENTER_PERCENT);
    let syntax = CssError::Syntax { offset };
    let (x, y) = match words {
        [first] => match keyword(first) {
            Some((value, CssAxis::Vertical)) => (center, value),
            Some((value, _)) => (value, center),
            None => (numeric(first)?, center),
        },
        [first, second] => match (keyword(first), keyword(second)) {
            (Some((a, CssAxis::Vertical)), Some((b, CssAxis::Horizontal | CssAxis::Either))) => {
                (b, a)
            }
            (Some((a, CssAxis::Horizontal | CssAxis::Either)), Some((b, CssAxis::Vertical))) => {
                (a, b)
            }
            (Some((a, CssAxis::Either)), Some((b, CssAxis::Either | CssAxis::Horizontal))) => {
                (b, a)
            }
            (Some((a, CssAxis::Horizontal)), Some((b, CssAxis::Either))) => (a, b),
            (Some((_, CssAxis::Vertical)), None) => return Err(syntax),
            (Some((a, _)), None) => (a, numeric(second)?),
            (None, Some((b, CssAxis::Vertical | CssAxis::Either))) => (numeric(first)?, b),
            (None, None) => (numeric(first)?, numeric(second)?),
            _ => return Err(syntax),
        },
        _ => return Err(syntax),
    };
    Ok(CssPositionSpec { x, y })
}

// ---------------------------------------------------------------------------------------------
// Computed values

/// Gradient line direction: an angle clockwise from "to top" or the sides named after "to"
/// (-1 left or top, 1 right or bottom, 0 unnamed); corners depend on the painted box.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssGradientDirection {
    Angle(f64),
    Sides { horizontal: i8, vertical: i8 },
}

impl CssGradientDirection {
    /// Degrees for a box: a corner direction is perpendicular to the diagonal joining the two
    /// corners next to the named one, as the CSS Images definition GTK3 follows.
    pub fn degrees(self, width: f64, height: f64) -> f64 {
        match self {
            Self::Angle(angle) => angle.rem_euclid(CSS_FULL_TURN),
            Self::Sides {
                horizontal,
                vertical: 0,
            } => {
                if horizontal > 0 {
                    CSS_QUARTER_TURN
                } else {
                    CSS_FULL_TURN - CSS_QUARTER_TURN
                }
            }
            Self::Sides {
                horizontal: 0,
                vertical,
            } => {
                if vertical > 0 {
                    CSS_HALF_TURN
                } else {
                    0.0
                }
            }
            Self::Sides {
                horizontal,
                vertical,
            } => {
                let dx = f64::from(horizontal) * height;
                let dy = f64::from(vertical) * width;
                dx.atan2(-dy).to_degrees().rem_euclid(CSS_FULL_TURN)
            }
        }
    }
}

/// Computed color stop: color resolved for the node, position in pixels plus percent of the
/// gradient line (or horizontal radius); None positions are spaced between their neighbours.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssColorStop {
    pub color: ProfiledColor,
    pub position: Option<CssLengthPercent>,
}

/// Computed linear-gradient() or repeating-linear-gradient() with shared stops.
#[derive(Clone, Debug, PartialEq)]
pub struct CssLinearGradient {
    direction: CssGradientDirection,
    stops: Arc<[CssColorStop]>,
    repeating: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CssRadialExtent {
    ClosestSide,
    FarthestSide,
    ClosestCorner,
    FarthestCorner,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssRadialSize {
    Extent(CssRadialExtent),
    Explicit([CssLengthPercent; 2]),
}

/// Computed position: offsets from the left and top edge; percentages of the free space.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssPosition {
    pub x: CssLengthPercent,
    pub y: CssLengthPercent,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CssRadialGradient {
    circle: bool,
    size: CssRadialSize,
    position: CssPosition,
    stops: Arc<[CssColorStop]>,
    repeating: bool,
}

/// Computed -gtk-gradient: points and radii in the unit square stretched over the image box.
#[derive(Clone, Debug, PartialEq)]
pub struct CssLegacyGradient {
    radial: bool,
    points: [[f64; 2]; 2],
    radii: [f64; 2],
    stops: Arc<[(f64, ProfiledColor)]>,
}

/// url() or -gtk-recolor(): the declaring sheet's URL and its decoded pixels. Pixels attached
/// at compute time win; otherwise the sheet's image cache loads file URLs on first use.
#[derive(Clone)]
pub struct CssUrlImage {
    url: CssImageUrl,
    reference: CssImageReference,
    loaded: Option<Option<Arc<ImagePixels>>>,
    recolor: Option<IconSymbolicColors>,
}

impl CssUrlImage {
    fn new(
        url: CssImageUrl,
        reference: CssImageReference,
        recolor: Option<IconSymbolicColors>,
    ) -> Self {
        Self {
            url,
            reference,
            loaded: None,
            recolor,
        }
    }

    pub fn url(&self) -> &CssImageUrl {
        &self.url
    }

    pub fn reference(&self) -> CssImageReference {
        self.reference
    }

    pub(crate) fn attach_pixels(&mut self, pixels: Option<Arc<ImagePixels>>) {
        self.loaded = Some(pixels);
    }

    pub(crate) fn is_attached(&self) -> bool {
        self.loaded.is_some()
    }

    /// Load through the declaring sheet's caches: -gtk-recolor of a symbolic SVG renders the
    /// SVG with the palette (GTK's symbolic icon load); other URLs decode as images.
    pub(crate) fn load(
        &self,
        resources: Option<&crate::image::ImageResourceNamespace>,
    ) -> Result<Option<Arc<ImagePixels>>, crate::legacy_style::StylePaintError> {
        match &self.recolor {
            Some(colors) if css_symbolic_svg(self.url.url()) => {
                css_recolored_svg(&self.url, colors, resources)
            }
            _ => crate::legacy_style::css_url_pixels(&self.url, resources),
        }
    }

    /// Decoded pixels, recolored for -gtk-recolor when the URL names a symbolic PNG or SVG; a
    /// failed load is GTK's invalid image and paints nothing.
    pub fn pixels(&self) -> Option<Arc<ImagePixels>> {
        let pixels = match &self.loaded {
            Some(pixels) => pixels.clone(),
            None => self.load(None).ok().flatten(),
        }?;
        match &self.recolor {
            Some(colors) if css_symbolic_png(self.url.url()) => {
                crate::icon_theme::recolor_symbolic_pixels(&pixels, colors)
                    .ok()
                    .map(Arc::new)
            }
            _ => Some(pixels),
        }
    }
}

impl fmt::Debug for CssUrlImage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CssUrlImage")
            .field("url", &self.url.url())
            .field("loaded", &self.loaded.as_ref().map(Option::is_some))
            .finish()
    }
}

impl PartialEq for CssUrlImage {
    fn eq(&self, other: &Self) -> bool {
        let same_pixels = match (&self.loaded, &other.loaded) {
            (Some(Some(left)), Some(Some(right))) => Arc::ptr_eq(left, right),
            (left, right) => {
                left.as_ref().map(Option::is_some) == right.as_ref().map(Option::is_some)
            }
        };
        self.reference == other.reference && self.recolor == other.recolor && same_pixels
    }
}

fn css_symbolic_png(url: &str) -> bool {
    url.to_ascii_lowercase().ends_with(".symbolic.png")
}

// GTK's symbolic file names (gtkicontheme.c icon_info_is_symbolic) for SVG sources.
fn css_symbolic_svg(url: &str) -> bool {
    let url = url.to_ascii_lowercase();
    ["-symbolic.svg", "-symbolic-ltr.svg", "-symbolic-rtl.svg"]
        .iter()
        .any(|suffix| url.ends_with(suffix))
}

/// Symbolic SVG source of a -gtk-recolor URL: the document parsed once (None after a failed
/// load) and recent renders per palette, so equal styles share pixels.
#[derive(Debug, Default)]
pub(crate) struct CssSymbolicSvgCache {
    document: Option<Option<crate::svg::SvgDocument>>,
    renders: Vec<(crate::svg::SvgSymbolicPalette, Arc<ImagePixels>)>,
}

// gtk_icon_info_load_symbolic for an SVG file: the palette replaces the symbolic fills and the
// document renders at its intrinsic size, rounded as image decoding rounds it.
fn css_recolored_svg(
    url: &CssImageUrl,
    colors: &IconSymbolicColors,
    resources: Option<&crate::image::ImageResourceNamespace>,
) -> Result<Option<Arc<ImagePixels>>, crate::legacy_style::StylePaintError> {
    use crate::legacy_style::StylePaintError;

    let svg_error = |error| StylePaintError::ImageLoad(crate::image::ImageError::Svg(error));
    let palette = colors.svg_palette();
    let mut cache = url.symbolic_svg();
    if let Some((_, pixels)) = cache.renders.iter().find(|(known, _)| *known == palette) {
        return Ok(Some(Arc::clone(pixels)));
    }
    let document = match &cache.document {
        Some(document) => document.clone(),
        None => {
            let loaded = crate::legacy_style::load_css_image_bytes(
                url,
                resources,
                crate::png::PngDecodeOptions::default(),
            )
            .and_then(|bytes| crate::svg::SvgDocument::parse(&bytes).map_err(svg_error));
            // A failed load is returned once and then cached as no document.
            cache.document = Some(loaded.as_ref().ok().cloned());
            Some(loaded?)
        }
    };
    let Some(document) = document else {
        return Ok(None);
    };
    let (width, height) = document.intrinsic_size();
    let side = |value: f64| ((value + CSS_SVG_PIXEL_ROUNDING).floor() as u32).max(1);
    let pixels = Arc::new(
        document
            .render(side(width), side(height), Some(&palette))
            .map_err(svg_error)?,
    );
    if cache.renders.len() >= CSS_RECOLOR_RENDERS {
        cache.renders.remove(0);
    }
    cache.renders.push((palette, Arc::clone(&pixels)));
    Ok(Some(pixels))
}

/// -gtk-icontheme(): an icon name drawn from the style's icon theme at the image size,
/// recolored with the computed palette; the theme and scale attach from the style context.
#[derive(Clone)]
pub struct CssIconThemeImage {
    name: Arc<str>,
    colors: IconSymbolicColors,
    scale: u32,
    theme: Option<IconTheme>,
    // A capture keeps the revision it observed so theme edits count as a visual change.
    theme_revision: Option<u64>,
}

impl CssIconThemeImage {
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn attach(&mut self, theme: Option<&IconTheme>, scale: u32) {
        self.theme = theme.cloned();
        self.theme_revision = theme.map(IconTheme::revision);
        self.scale = scale.max(1);
    }
}

impl fmt::Debug for CssIconThemeImage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CssIconThemeImage")
            .field("name", &self.name)
            .field("scale", &self.scale)
            .field("theme", &self.theme.is_some())
            .finish()
    }
}

impl PartialEq for CssIconThemeImage {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.colors == other.colors
            && self.scale == other.scale
            && self.theme_revision == other.theme_revision
            && match (&self.theme, &other.theme) {
                (Some(left), Some(right)) => left.same_theme(right),
                (None, None) => true,
                _ => false,
            }
    }
}

/// -gtk-scaled(): image N serves window scale N; the largest one serves larger scales.
#[derive(Clone, Debug, PartialEq)]
pub struct CssScaledImage {
    images: Arc<[CssImage]>,
    scale: u32,
}

impl CssScaledImage {
    fn chosen(&self) -> Option<(&CssImage, f64)> {
        let index = (self.scale.max(1) as usize).min(self.images.len());
        let image = self.images.get(index.checked_sub(1)?)?;
        Some((image, index as f64))
    }
}

/// cross-fade(): end painted with alpha progress over start painted with 1 - progress.
#[derive(Clone, Debug, PartialEq)]
pub struct CssCrossFadeImage {
    progress: f64,
    start: Option<Box<CssImage>>,
    end: Option<Box<CssImage>>,
}

/// image(): the first image that is not invalid, else the color, else red.
#[derive(Clone, Debug, PartialEq)]
pub struct CssFallbackImage {
    images: Arc<[CssImage]>,
    color: Option<ProfiledColor>,
}

impl CssFallbackImage {
    fn used(&self) -> Option<&CssImage> {
        self.images.iter().find(|image| !image.is_invalid())
    }
}

/// Computed GTK3 CSS image.
#[derive(Clone, Debug, PartialEq)]
pub enum CssImage {
    Linear(CssLinearGradient),
    Radial(CssRadialGradient),
    Legacy(CssLegacyGradient),
    Url(CssUrlImage),
    IconTheme(CssIconThemeImage),
    Scaled(CssScaledImage),
    CrossFade(CssCrossFadeImage),
    Fallback(CssFallbackImage),
    Win32Part,
}

/// Intrinsic dimensions; zero means none, as GTK's get_width/get_height/get_aspect_ratio.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CssImageSize {
    pub width: f64,
    pub height: f64,
    pub aspect: f64,
}

/// One positioned paint: fill the area rectangle with the paint.
#[derive(Clone, Debug)]
pub struct CssImageInk {
    pub area: LogicalRect,
    pub paint: VectorPaint,
}

/// Services that complete computed images: decoded URL pixels, the icon theme and the scale.
#[derive(Clone, Default)]
pub struct CssImageServices {
    pub resources: Option<crate::image::ImageResourceNamespace>,
    pub icon_theme: Option<IconTheme>,
    pub scale: u32,
}

impl CssLinearGradient {
    pub fn direction(&self) -> CssGradientDirection {
        self.direction
    }

    pub fn stops(&self) -> &[CssColorStop] {
        &self.stops
    }

    pub const fn is_repeating(&self) -> bool {
        self.repeating
    }

    /// The owned stop inventory paint would use for a gradient line of this length in pixels;
    /// over-cap results refuse and the resolved stops are never rewritten.
    pub fn prepare_stops(&self, length: f64) -> Result<CssPreparedStops, CssGradientPaintError> {
        let placed = css_place_stops(&self.stops, length, self.repeating);
        Ok(CssPreparedStops {
            start: placed.start,
            end: placed.end,
            repeating: self.repeating,
            stops: placed.prepared_stops()?,
        })
    }

    /// GTK gtk_css_image_linear_draw over the rectangle: the line runs through the center at
    /// the box angle, as long as the box projected on it; equal repeat ends paint the last stop.
    pub fn paint(&self, rect: LogicalRect) -> Result<VectorPaint, CssGradientPaintError> {
        let angle = self.direction.degrees(rect.width, rect.height);
        let (dx, dy) = css_angle_vector(angle);
        let length = (rect.width * dx).abs() + (rect.height * dy).abs();
        let placed = css_place_stops(&self.stops, length, self.repeating);
        if placed.start == placed.end || length <= 0.0 {
            return Ok(VectorPaint::Solid(placed.last));
        }
        let center = [
            rect.x + rect.width * CSS_HALF,
            rect.y + rect.height * CSS_HALF,
        ];
        let point = |offset: f64| {
            PathPoint::new(
                center[0] + dx * length * (offset - CSS_HALF),
                center[1] + dy * length * (offset - CSS_HALF),
            )
            .map_err(CssGradientPaintError::Path)
        };
        let gradient = VectorLinearGradient::new(
            point(placed.start)?,
            point(placed.end)?,
            placed.spread,
            placed.vector_stops()?,
        )
        .map_err(CssGradientPaintError::Gradient)?;
        Ok(VectorPaint::LinearGradient(
            gradient
                .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
                .map_err(CssGradientPaintError::Gradient)?,
        ))
    }
}

fn css_angle_vector(angle: f64) -> (f64, f64) {
    match angle {
        value if value == 0.0 => (0.0, -1.0),
        value if value == CSS_QUARTER_TURN => (1.0, 0.0),
        value if value == CSS_HALF_TURN => (0.0, 1.0),
        value if value == CSS_FULL_TURN - CSS_QUARTER_TURN => (-1.0, 0.0),
        value => {
            let radians = value.to_radians();
            (radians.sin(), -radians.cos())
        }
    }
}

impl CssRadialGradient {
    /// GTK gtk_css_image_radial_draw: ending shape from the extent keyword or explicit radii
    /// around the position; percent stops refer to the horizontal radius.
    pub fn paint(&self, rect: LogicalRect) -> Result<VectorPaint, CssGradientPaintError> {
        let x = self.position.x.resolve(rect.width);
        let y = self.position.y.resolve(rect.height);
        let sides = [x, rect.width - x, y, rect.height - y].map(f64::abs);
        let corners = [
            x.hypot(y),
            x.hypot(sides[3]),
            sides[1].hypot(y),
            sides[1].hypot(sides[3]),
        ];
        let minimum = |values: &[f64]| values.iter().copied().fold(f64::INFINITY, f64::min);
        let maximum = |values: &[f64]| values.iter().copied().fold(0.0, f64::max);
        let (horizontal, vertical) = match (self.circle, self.size) {
            (_, CssRadialSize::Explicit([width, height])) => {
                let width = width.resolve(rect.width);
                if self.circle {
                    (width, width)
                } else {
                    (width, height.resolve(rect.height))
                }
            }
            (true, CssRadialSize::Extent(extent)) => {
                let radius = match extent {
                    CssRadialExtent::ClosestSide => minimum(&sides),
                    CssRadialExtent::FarthestSide => maximum(&sides),
                    CssRadialExtent::ClosestCorner => minimum(&corners),
                    CssRadialExtent::FarthestCorner => maximum(&corners),
                };
                (radius, radius)
            }
            (false, CssRadialSize::Extent(extent)) => {
                let (pick, factor): (&dyn Fn(&[f64]) -> f64, f64) = match extent {
                    CssRadialExtent::ClosestSide => (&minimum, 1.0),
                    CssRadialExtent::FarthestSide => (&maximum, 1.0),
                    CssRadialExtent::ClosestCorner => (&minimum, std::f64::consts::SQRT_2),
                    CssRadialExtent::FarthestCorner => (&maximum, std::f64::consts::SQRT_2),
                };
                (pick(&sides[..2]) * factor, pick(&sides[2..]) * factor)
            }
        };
        let placed = css_place_stops(&self.stops, horizontal, self.repeating);
        if placed.start == placed.end
            || !(horizontal > 0.0 && vertical > 0.0)
            || !horizontal.is_finite()
            || !vertical.is_finite()
        {
            return Ok(VectorPaint::Solid(placed.last));
        }
        let origin = PathPoint::new(0.0, 0.0).map_err(CssGradientPaintError::Path)?;
        let stops = placed.vector_stops()?;
        let unit = if placed.start == 0.0 && placed.end == 1.0 {
            VectorRadialGradient::new(origin, 1.0, placed.spread, stops)
        } else {
            VectorRadialGradient::new_two_circle(
                origin,
                placed.start,
                origin,
                placed.end,
                placed.spread,
                stops,
            )
        }
        .map_err(CssGradientPaintError::Gradient)?;
        let transform = VectorTransform::scaling(horizontal, vertical)
            .and_then(|scale| scale.then(VectorTransform::translation(rect.x + x, rect.y + y)?))
            .map_err(CssGradientPaintError::Transform)?;
        Ok(VectorPaint::RadialGradient(
            unit.transformed(transform)
                .map_err(CssGradientPaintError::Transform)?
                .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
                .map_err(CssGradientPaintError::Gradient)?,
        ))
    }
}

impl CssLegacyGradient {
    fn paint(&self, rect: LogicalRect) -> Result<Option<VectorPaint>, CssGradientPaintError> {
        let mut stops: Vec<(f64, ProfiledColor, usize)> = (self.stops.iter().enumerate())
            .map(|(index, (offset, color))| (*offset, *color, index))
            .collect();
        stops.sort_by(|left, right| left.0.total_cmp(&right.0));
        let Some(last) = stops.last().map(|stop| stop.1) else {
            return Ok(None);
        };
        let placed = CssPlacedStops {
            start: 0.0,
            end: 1.0,
            spread: VectorGradientSpread::Pad,
            stops: stops
                .into_iter()
                .map(|(offset, color, index)| (offset.clamp(0.0, 1.0), color, index))
                .collect(),
            last,
        };
        let transform = VectorTransform::scaling(rect.width, rect.height)
            .and_then(|scale| scale.then(VectorTransform::translation(rect.x, rect.y)?))
            .map_err(CssGradientPaintError::Transform)?;
        let point = |[x, y]: [f64; 2]| PathPoint::new(x, y).map_err(CssGradientPaintError::Path);
        let paint = if self.radial {
            let gradient = VectorRadialGradient::new_two_circle(
                point(self.points[0])?,
                self.radii[0],
                point(self.points[1])?,
                self.radii[1],
                placed.spread,
                placed.vector_stops()?,
            );
            match gradient {
                Ok(gradient) => VectorPaint::RadialGradient(
                    gradient
                        .transformed(transform)
                        .map_err(CssGradientPaintError::Transform)?
                        .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
                        .map_err(CssGradientPaintError::Gradient)?,
                ),
                Err(_) => return Ok(None),
            }
        } else {
            let start = transform
                .apply(point(self.points[0])?)
                .map_err(CssGradientPaintError::Transform)?;
            let end = transform
                .apply(point(self.points[1])?)
                .map_err(CssGradientPaintError::Transform)?;
            match VectorLinearGradient::new(start, end, placed.spread, placed.vector_stops()?) {
                Ok(gradient) => VectorPaint::LinearGradient(
                    gradient
                        .with_interpolation(VectorGradientInterpolation::EncodedSrgb)
                        .map_err(CssGradientPaintError::Gradient)?,
                ),
                Err(_) => VectorPaint::Solid(last),
            }
        };
        Ok(Some(paint))
    }
}

/// Stops on the normalized gradient line between start and end, GTK's placement loop, each
/// with the index of its source stop.
struct CssPlacedStops {
    start: f64,
    end: f64,
    spread: VectorGradientSpread,
    stops: Vec<(f64, ProfiledColor, usize)>,
    last: ProfiledColor,
}

/// Where a prepared stop came from: a source stop by index, same-color padding at either end,
/// or the color interpolated where a source stop past the end was cut.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CssStopOrigin {
    Source(usize),
    StartPadding,
    EndPadding,
    EndCut { before: usize, after: usize },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssPreparedStop {
    pub offset: f64,
    pub color: ProfiledColor,
    pub origin: CssStopOrigin,
}

/// Owned stops prepared for painting with their origins, plus the source span (start and end
/// on the gradient line, as fractions of its length); the resolved source stops stay unchanged.
#[derive(Clone, Debug, PartialEq)]
pub struct CssPreparedStops {
    pub start: f64,
    pub end: f64,
    pub repeating: bool,
    pub stops: Vec<CssPreparedStop>,
}

/// GTK stop placement: unpositioned stops between positioned ones are evenly spaced, positions
/// never decrease, and repeating gradients run from the first to the last stop position.
fn css_place_stops(stops: &[CssColorStop], length: f64, repeating: bool) -> CssPlacedStops {
    let position = |stop: &CssColorStop| {
        stop.position.map(|position| {
            if length > 0.0 {
                position.resolve(length) / length
            } else {
                position.percent / CSS_PERCENT
            }
        })
    };
    let last = stops.last().map_or(
        ProfiledColor::from_pixel(RgbaPixel::TRANSPARENT, RgbProfile::Srgb),
        |stop| stop.color,
    );
    let (start, end) = if repeating {
        let start = stops.first().and_then(position).unwrap_or(0.0);
        let mut end = stops.iter().filter_map(position).fold(start, f64::max);
        if stops.last().is_some_and(|stop| stop.position.is_none()) {
            end = end.max(1.0);
        }
        (start, end)
    } else {
        (0.0, 1.0)
    };
    let mut placed = Vec::with_capacity(stops.len());
    let mut offset = start;
    let mut previous: isize = -1;
    for (index, stop) in stops.iter().enumerate() {
        let target = match position(stop) {
            Some(target) => target,
            None if index == 0 => 0.0,
            None if index + 1 == stops.len() => 1.0,
            None => continue,
        };
        let target = target.max(offset);
        let step = (target - offset) / (index as isize - previous) as f64;
        for between in (previous + 1) as usize..=index {
            offset += step;
            let normalized = if end > start {
                (offset - start) / (end - start)
            } else {
                0.0
            };
            placed.push((normalized, stops[between].color, between));
        }
        offset = target;
        previous = index as isize;
    }
    CssPlacedStops {
        start,
        end,
        spread: if repeating {
            VectorGradientSpread::Repeat
        } else {
            VectorGradientSpread::Pad
        },
        stops: placed,
        last,
    }
}

impl CssPlacedStops {
    /// Vector stops in [0, 1]: stops past an end are cut with an interpolated boundary color,
    /// missing ends are padded and binary32-indistinguishable gaps collapse.
    fn vector_stops(&self) -> Result<Vec<VectorGradientStop>, CssGradientPaintError> {
        Ok(self
            .prepared_stops()?
            .into_iter()
            .map(|stop| VectorGradientStop {
                offset: stop.offset,
                color: stop.color,
            })
            .collect())
    }

    fn prepared_stops(&self) -> Result<Vec<CssPreparedStop>, CssGradientPaintError> {
        let srgb = |color: ProfiledColor| color.convert(RgbProfile::Srgb).color;
        let mut stops: Vec<(f64, ProfiledColor, CssStopOrigin)> =
            Vec::with_capacity(self.stops.len() + 2);
        for (index, (offset, color, source)) in self.stops.iter().copied().enumerate() {
            let color = srgb(color);
            if offset > 1.0 {
                if let Some((previous, before, earlier)) = index
                    .checked_sub(1)
                    .and_then(|previous| self.stops.get(previous).copied())
                    .filter(|(previous, _, _)| *previous < 1.0)
                {
                    let fraction = (1.0 - previous) / (offset - previous);
                    let origin = CssStopOrigin::EndCut {
                        before: earlier,
                        after: source,
                    };
                    stops.push((1.0, css_mix(srgb(before), color, fraction), origin));
                } else if stops.is_empty() {
                    stops.push((1.0, color, CssStopOrigin::Source(source)));
                }
                break;
            }
            stops.push((offset.max(0.0), color, CssStopOrigin::Source(source)));
        }
        let first = *stops.first().ok_or(CssGradientPaintError::Gradient(
            crate::vector_render::VectorGradientError::StopLimit,
        ))?;
        if first.0 > 0.0 {
            stops.insert(0, (0.0, first.1, CssStopOrigin::StartPadding));
        }
        let last = *stops.last().expect("nonempty stops");
        if last.0 < 1.0 {
            stops.push((1.0, last.1, CssStopOrigin::EndPadding));
        }
        if stops.len() < CSS_MIN_GRADIENT_STOPS {
            stops.push((1.0, last.1, CssStopOrigin::EndPadding));
        }
        for index in 1..stops.len() {
            let previous = stops[index - 1].0;
            if stops[index].0 < previous
                || (stops[index].0 as f32 - previous as f32) < f32::MIN_POSITIVE
            {
                stops[index].0 = previous;
            }
        }
        if let Some(last) = stops.last_mut() {
            last.0 = 1.0;
        }
        // Forcing the end can reopen a binary32-indistinguishable gap before it, as when
        // implicit positions sum to just under one; such stops join the end.
        for index in (0..stops.len().saturating_sub(1)).rev() {
            if stops[index].0 as f32 != 1.0 {
                break;
            }
            stops[index].0 = 1.0;
        }
        if stops.len() > MAX_VECTOR_GRADIENT_STOPS {
            return Err(CssGradientPaintError::Gradient(
                crate::vector_render::VectorGradientError::StopLimit,
            ));
        }
        Ok(stops
            .into_iter()
            .map(|(offset, color, origin)| CssPreparedStop {
                offset,
                color,
                origin,
            })
            .collect())
    }
}

// Encoded sRGB channels and alpha interpolate independently, as EncodedSrgb gradients.
fn css_mix(from: ProfiledColor, to: ProfiledColor, fraction: f64) -> ProfiledColor {
    let mix = |a: f64, b: f64| (a + (b - a) * fraction).clamp(0.0, 1.0);
    let [r0, g0, b0] = from.channels();
    let [r1, g1, b1] = to.channels();
    ProfiledColor::new(
        [mix(r0, r1), mix(g0, g1), mix(b0, b1)],
        mix(from.alpha(), to.alpha()),
        RgbProfile::Srgb,
    )
    .unwrap_or(to)
}

impl CssImage {
    /// cross-fade(progress, end, start); None when both are none.
    pub(crate) fn cross_fade(
        progress: f64,
        start: Option<CssImage>,
        end: Option<CssImage>,
    ) -> Option<CssImage> {
        if start.is_none() && end.is_none() {
            return None;
        }
        Some(Self::CrossFade(CssCrossFadeImage {
            progress,
            start: start.map(Box::new),
            end: end.map(Box::new),
        }))
    }

    /// GTK's invalid image: a URL that failed to load.
    pub fn is_invalid(&self) -> bool {
        match self {
            Self::Url(image) => image.pixels().is_none(),
            _ => false,
        }
    }

    pub fn intrinsic_size(&self) -> CssImageSize {
        let pixels = |pixels: Option<Arc<ImagePixels>>| {
            pixels.map_or_else(CssImageSize::default, |pixels| {
                let width = f64::from(pixels.dimensions().width());
                let height = f64::from(pixels.dimensions().height());
                CssImageSize {
                    width,
                    height,
                    aspect: width / height,
                }
            })
        };
        match self {
            Self::Url(image) => pixels(image.pixels()),
            Self::IconTheme(_) => CssImageSize {
                width: 0.0,
                height: 0.0,
                aspect: 1.0,
            },
            Self::Scaled(image) => image.chosen().map_or_else(CssImageSize::default, |chosen| {
                let size = chosen.0.intrinsic_size();
                CssImageSize {
                    width: size.width / chosen.1,
                    height: size.height / chosen.1,
                    aspect: size.aspect,
                }
            }),
            Self::CrossFade(image) => {
                let size =
                    |part: &Option<Box<CssImage>>| part.as_ref().map(|part| part.intrinsic_size());
                let (start, end) = (size(&image.start), size(&image.end));
                let blend = |pick: fn(&CssImageSize) -> f64| {
                    let from = start.as_ref().map_or(Some(0.0), |size| {
                        Some(pick(size)).filter(|value| *value != 0.0)
                    });
                    let to = end.as_ref().map_or(Some(0.0), |size| {
                        Some(pick(size)).filter(|value| *value != 0.0)
                    });
                    match (from, to) {
                        (Some(from), Some(to)) => from + (to - from) * image.progress,
                        _ => 0.0,
                    }
                };
                let width = blend(|size| size.width);
                let height = blend(|size| size.height);
                CssImageSize {
                    width,
                    height,
                    aspect: if width > 0.0 && height > 0.0 {
                        width / height
                    } else {
                        0.0
                    },
                }
            }
            Self::Fallback(image) => image
                .used()
                .map_or_else(CssImageSize::default, CssImage::intrinsic_size),
            _ => CssImageSize::default(),
        }
    }

    /// GTK _gtk_css_image_get_concrete_size: specified sizes win, intrinsic sizes and aspect
    /// ratio fill the rest, the default object size completes it.
    pub fn concrete_size(&self, specified: [f64; 2], default: [f64; 2]) -> [f64; 2] {
        let size = self.intrinsic_size();
        let [width, height] = specified;
        if width > 0.0 && height > 0.0 {
            return specified;
        }
        if width <= 0.0 && height <= 0.0 {
            if size.aspect > 0.0 && size.width == 0.0 && size.height == 0.0 {
                return if size.aspect * default[1] > default[0] {
                    [default[0], default[0] / size.aspect]
                } else {
                    [default[1] * size.aspect, default[1]]
                };
            }
            let width = if size.width > 0.0 {
                size.width
            } else if size.aspect > 0.0 {
                size.height * size.aspect
            } else {
                default[0]
            };
            let height = if size.height > 0.0 {
                size.height
            } else if size.aspect > 0.0 {
                size.width / size.aspect
            } else {
                default[1]
            };
            return [width, height];
        }
        if width > 0.0 {
            let height = if size.aspect > 0.0 {
                width / size.aspect
            } else if size.height > 0.0 {
                size.height
            } else {
                default[1]
            };
            [width, height]
        } else {
            let width = if size.aspect > 0.0 {
                height * size.aspect
            } else if size.width > 0.0 {
                size.width
            } else {
                default[0]
            };
            [width, height]
        }
    }

    /// Draw this image into the rectangle, as _gtk_css_image_draw after a translation. None
    /// means no ink (an invalid image, a missing icon or an empty rectangle).
    pub fn draw(&self, rect: LogicalRect) -> Result<Option<CssImageInk>, CssGradientPaintError> {
        if !(rect.width > 0.0 && rect.height > 0.0) {
            return Ok(None);
        }
        let ink = |paint| Some(CssImageInk { area: rect, paint });
        let solid = |pixel: RgbaPixel| {
            ink(VectorPaint::Solid(ProfiledColor::from_pixel(
                pixel,
                RgbProfile::Srgb,
            )))
        };
        Ok(match self {
            Self::Linear(gradient) => ink(gradient.paint(rect)?),
            Self::Radial(gradient) => ink(gradient.paint(rect)?),
            Self::Legacy(gradient) => gradient.paint(rect)?.and_then(ink),
            Self::Url(image) => match image.pixels() {
                Some(pixels) => {
                    let dimensions = pixels.dimensions();
                    let scale = VectorTransform::scaling(
                        rect.width / f64::from(dimensions.width()),
                        rect.height / f64::from(dimensions.height()),
                    );
                    ink(css_image_paint(
                        pixels,
                        scale,
                        rect,
                        VectorImageExtend::Pad,
                    )?)
                }
                None => None,
            },
            Self::IconTheme(image) => css_icon_theme_ink(image, rect)?,
            Self::Scaled(image) => match image.chosen() {
                Some((chosen, _)) => chosen.draw(rect)?,
                None => None,
            },
            Self::CrossFade(image) => css_cross_fade_ink(image, rect)?,
            Self::Fallback(image) => match (image.used(), image.color) {
                (Some(used), _) => used.draw(rect)?,
                (None, Some(color)) => ink(VectorPaint::Solid(color)),
                (None, None) => solid(CSS_FALLBACK_MISSING),
            },
            Self::Win32Part => solid(CSS_WIN32_PART_MISSING),
        })
    }

    /// Rasterize the image drawn at rect into a transparent width x height surface.
    pub fn rasterize(
        &self,
        width: u32,
        height: u32,
        rect: LogicalRect,
    ) -> Result<Option<Arc<ImagePixels>>, CssGradientPaintError> {
        match self.draw(rect)? {
            Some(ink) => css_raster(width, height, &[ink]).map(Some),
            None => Ok(None),
        }
    }

    pub(crate) fn attach_services(&mut self, services: &CssImageServices) {
        match self {
            Self::Url(image) if !image.is_attached() => {
                let pixels = image.load(services.resources.as_ref()).ok().flatten();
                image.attach_pixels(pixels);
            }
            Self::IconTheme(image) => image.attach(services.icon_theme.as_ref(), services.scale),
            Self::Scaled(image) => {
                image.scale = services.scale.max(1);
                let mut images = image.images.to_vec();
                images
                    .iter_mut()
                    .for_each(|image| image.attach_services(services));
                image.images = images.into();
            }
            Self::CrossFade(image) => {
                for part in [&mut image.start, &mut image.end].into_iter().flatten() {
                    part.attach_services(services);
                }
            }
            Self::Fallback(image) => {
                let mut images = image.images.to_vec();
                images
                    .iter_mut()
                    .for_each(|image| image.attach_services(services));
                image.images = images.into();
            }
            _ => {}
        }
    }

    /// URL images in this image tree, for compute-stage load error reports.
    pub(crate) fn urls(&self, output: &mut Vec<CssUrlImage>) {
        match self {
            Self::Url(image) => output.push(image.clone()),
            Self::Scaled(CssScaledImage { images, .. })
            | Self::Fallback(CssFallbackImage { images, .. }) => {
                images.iter().for_each(|image| image.urls(output));
            }
            Self::CrossFade(image) => {
                for part in [&image.start, &image.end].into_iter().flatten() {
                    part.urls(output);
                }
            }
            _ => {}
        }
    }
}

fn css_image_paint(
    pixels: Arc<ImagePixels>,
    scale: Result<VectorTransform, crate::vector_transform::VectorTransformError>,
    rect: LogicalRect,
    extend: VectorImageExtend,
) -> Result<VectorPaint, CssGradientPaintError> {
    let dimensions = pixels.dimensions();
    let crop = PixelRect::new(0, 0, dimensions.width(), dimensions.height())
        .map_err(CssGradientPaintError::Geometry)?;
    let transform = scale
        .and_then(|scale| scale.then(VectorTransform::translation(rect.x, rect.y)?))
        .map_err(CssGradientPaintError::Transform)?;
    Ok(VectorPaint::Image(
        VectorImagePaint::new(
            pixels,
            crop,
            transform,
            extend,
            VectorImageFilter::Bilinear,
            VectorImageInterpolation::EncodedSource,
        )
        .map_err(CssGradientPaintError::Image)?,
    ))
}

// The icon is looked up at floor(min(width, height)) and painted centered at natural size.
fn css_icon_theme_ink(
    image: &CssIconThemeImage,
    rect: LogicalRect,
) -> Result<Option<CssImageInk>, CssGradientPaintError> {
    let size = rect.width.min(rect.height).floor();
    let Some(theme) = image.theme.as_ref().filter(|_| size >= 1.0) else {
        return Ok(None);
    };
    let flags = IconLookupFlags {
        allow_builtin: true,
        ..IconLookupFlags::default()
    };
    let Ok(Some(info)) = theme.lookup_icon_for_scale(&image.name, size as u32, image.scale, flags)
    else {
        return Ok(None);
    };
    let Ok((pixels, _)) = info.load_symbolic(&image.colors) else {
        return Ok(None);
    };
    let scale = f64::from(image.scale.max(1));
    let width = f64::from(pixels.dimensions().width()) / scale;
    let height = f64::from(pixels.dimensions().height()) / scale;
    let area = LogicalRect {
        x: rect.x + (rect.width - width) * CSS_HALF,
        y: rect.y + (rect.height - height) * CSS_HALF,
        width,
        height,
    };
    let paint = css_image_paint(
        pixels,
        VectorTransform::scaling(scale.recip(), scale.recip()),
        area,
        VectorImageExtend::Transparent,
    )?;
    Ok(Some(CssImageInk { area, paint }))
}

// GTK paints start with alpha 1 - progress, then end with alpha progress over it.
fn css_cross_fade_ink(
    image: &CssCrossFadeImage,
    rect: LogicalRect,
) -> Result<Option<CssImageInk>, CssGradientPaintError> {
    if image.progress <= 0.0 {
        return match &image.start {
            Some(start) => start.draw(rect),
            None => Ok(None),
        };
    }
    if image.progress >= 1.0 {
        return match &image.end {
            Some(end) => end.draw(rect),
            None => Ok(None),
        };
    }
    let width = rect.width.ceil() as u32;
    let height = rect.height.ceil() as u32;
    let local = LogicalRect {
        x: 0.0,
        y: 0.0,
        ..rect
    };
    let layer = |part: &Option<Box<CssImage>>| -> Result<Option<Arc<ImagePixels>>, _> {
        match part {
            Some(part) => part.rasterize(width, height, local),
            None => Ok(None),
        }
    };
    let start = layer(&image.start)?;
    let end = layer(&image.end)?;
    let dimensions =
        PixelDimensions::new(width, height).map_err(CssGradientPaintError::Geometry)?;
    let mut target = CssPremultiplied::new(dimensions);
    if let Some(start) = &start {
        target.paint_with_alpha(start, 1.0 - image.progress, CssBlendMode::Normal);
    }
    if let Some(end) = &end {
        target.paint_with_alpha(end, image.progress, CssBlendMode::Normal);
    }
    let pixels = target.finish()?;
    let paint = css_image_paint(
        pixels,
        Ok(VectorTransform::IDENTITY),
        rect,
        VectorImageExtend::Transparent,
    )?;
    Ok(Some(CssImageInk { area: rect, paint }))
}

fn css_rect_path(
    rect: LogicalRect,
) -> Result<Arc<crate::vector_path::FlattenedPath>, CssGradientPaintError> {
    let corners = [
        [rect.x, rect.y],
        [rect.x + rect.width, rect.y],
        [rect.x + rect.width, rect.y + rect.height],
        [rect.x, rect.y + rect.height],
    ];
    let mut commands = Vec::with_capacity(corners.len());
    for (index, [x, y]) in corners.into_iter().enumerate() {
        let point = PathPoint::new(x, y).map_err(CssGradientPaintError::Path)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    Ok(Arc::new(
        PathSnapshot::from_commands(commands)
            .and_then(|path| path.flatten(FlattenOptions::default()))
            .map_err(CssGradientPaintError::Path)?,
    ))
}

fn css_ink_fill(ink: &CssImageInk) -> Result<VectorPaintFill, CssGradientPaintError> {
    Ok(VectorPaintFill {
        path: css_rect_path(ink.area)?,
        paint: ink.paint.clone(),
        rule: PathFillRule::NonZero,
    })
}

fn css_raster(
    width: u32,
    height: u32,
    inks: &[CssImageInk],
) -> Result<Arc<ImagePixels>, CssGradientPaintError> {
    let dimensions =
        PixelDimensions::new(width, height).map_err(CssGradientPaintError::Geometry)?;
    let fills = inks
        .iter()
        .map(css_ink_fill)
        .collect::<Result<Vec<_>, _>>()?;
    let scene = VectorScene::prepare_paints(
        dimensions,
        RgbaPixel::TRANSPARENT,
        RgbProfile::Srgb,
        VectorCoverage::FourSamples,
        &fills,
    )
    .map_err(CssGradientPaintError::Vector)?;
    let surface =
        crate::vector_cpu::render_vector_cpu(&scene).map_err(CssGradientPaintError::Render)?;
    Ok(Arc::new(ImagePixels::new(surface, RgbProfile::Srgb)))
}

/// -gtk-icon-palette text: "default" keeps GTK's default success, warning and error colors;
/// a custom palette leaves unnamed semantic colors at the foreground color.
pub(crate) fn css_palette(
    text: &str,
    color: ProfiledColor,
    scope: &CssColorScope<'_>,
) -> IconSymbolicColors {
    if text.trim().eq_ignore_ascii_case("default") {
        return IconSymbolicColors {
            foreground: color,
            success: None,
            warning: None,
            error: None,
        };
    }
    let mut named = Vec::new();
    for item in text.split(',') {
        let Some((name, value)) = item.trim().split_once(char::is_whitespace) else {
            continue;
        };
        let resolved = crate::css::parse_color_expr(value, 0)
            .ok()
            .and_then(|expr: CssColorExpr| scope.evaluate(&expr, color, &mut Vec::new()));
        if let Some(resolved) = resolved {
            named.push((Arc::from(name), resolved));
        }
    }
    css_palette_colors(color, &named)
}

fn css_palette_colors(
    color: ProfiledColor,
    named: &[(Arc<str>, ProfiledColor)],
) -> IconSymbolicColors {
    let lookup = |key: &str| {
        Some(
            named
                .iter()
                .rev()
                .find(|(name, _)| &**name == key)
                .map_or(color, |(_, value)| *value),
        )
    };
    IconSymbolicColors {
        foreground: color,
        success: lookup("success"),
        warning: lookup("warning"),
        error: lookup("error"),
    }
}

// ---------------------------------------------------------------------------------------------
// Background layers

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssBackgroundBox {
    #[default]
    Border,
    Padding,
    Content,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssBackgroundRepeat {
    #[default]
    Repeat,
    Space,
    Round,
    NoRepeat,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssBackgroundSize {
    Cover,
    Contain,
    /// None is auto.
    Explicit([Option<CssLengthPercent>; 2]),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssBlendMode {
    #[default]
    Normal,
    Multiply,
    Screen,
    Overlay,
    Darken,
    Lighten,
    ColorDodge,
    ColorBurn,
    HardLight,
    SoftLight,
    Difference,
    Exclusion,
    Color,
    Hue,
    Saturation,
    Luminosity,
}

const CSS_BLEND_MODE_NAMES: [(&str, CssBlendMode); 16] = [
    ("normal", CssBlendMode::Normal),
    ("multiply", CssBlendMode::Multiply),
    ("screen", CssBlendMode::Screen),
    ("overlay", CssBlendMode::Overlay),
    ("darken", CssBlendMode::Darken),
    ("lighten", CssBlendMode::Lighten),
    ("color-dodge", CssBlendMode::ColorDodge),
    ("color-burn", CssBlendMode::ColorBurn),
    ("hard-light", CssBlendMode::HardLight),
    ("soft-light", CssBlendMode::SoftLight),
    ("difference", CssBlendMode::Difference),
    ("exclusion", CssBlendMode::Exclusion),
    ("color", CssBlendMode::Color),
    ("hue", CssBlendMode::Hue),
    ("saturation", CssBlendMode::Saturation),
    ("luminosity", CssBlendMode::Luminosity),
];

/// One computed background layer; GTK repeats shorter background-* lists over the
/// background-image list, whose length is the layer count.
#[derive(Clone, Debug, PartialEq)]
pub struct CssBackgroundLayer {
    pub image: Option<CssImage>,
    pub position: CssPosition,
    pub size: CssBackgroundSize,
    pub repeat: [CssBackgroundRepeat; 2],
    pub origin: CssBackgroundBox,
    pub clip: CssBackgroundBox,
    pub blend: CssBlendMode,
}

/// Computed background-image layers, first layer on top; present when any layer has an image.
#[derive(Clone, Debug, PartialEq)]
pub struct CssBackgroundImage {
    layers: Arc<[CssBackgroundLayer]>,
}

/// Cascaded text of the background geometry longhands for one node.
pub(crate) struct CssBackgroundTexts<'t> {
    pub position: &'t str,
    pub size: &'t str,
    pub repeat: &'t str,
    pub origin: &'t str,
    pub clip: &'t str,
    pub blend: &'t str,
}

/// Background-image specified value.
#[derive(Clone, Debug)]
pub(crate) enum CssBackgroundImageValue {
    Layers(Arc<[Option<CssImageSpec>]>),
    Inherit,
    Initial,
}

impl CssBackgroundImageValue {
    pub(crate) fn uses_url(&self, id: usize) -> bool {
        match self {
            Self::Layers(layers) => layers.iter().flatten().any(|image| image.uses_url(id)),
            _ => false,
        }
    }
}

/// Parse background-image: CSS-wide keywords, "none" or comma-separated layers.
pub(crate) fn parse_background_image(
    value: &str,
    offset: usize,
    tables: &mut CssValueTables,
    base: Option<&Arc<str>>,
) -> Result<CssBackgroundImageValue, CssError> {
    let value = value.trim();
    match value.to_ascii_lowercase().as_str() {
        "inherit" => return Ok(CssBackgroundImageValue::Inherit),
        "initial" | "unset" => return Ok(CssBackgroundImageValue::Initial),
        _ => {}
    }
    let mut layers = Vec::new();
    for item in crate::css::css_comma_items(value, offset)? {
        layers.push(if item.eq_ignore_ascii_case("none") {
            None
        } else {
            Some(parse_css_image(item, offset, tables, base)?)
        });
    }
    Ok(CssBackgroundImageValue::Layers(layers.into()))
}

fn css_box(word: &str) -> Option<CssBackgroundBox> {
    match word.to_ascii_lowercase().as_str() {
        "border-box" => Some(CssBackgroundBox::Border),
        "padding-box" => Some(CssBackgroundBox::Padding),
        "content-box" => Some(CssBackgroundBox::Content),
        _ => None,
    }
}

fn css_repeat(word: &str) -> Option<CssBackgroundRepeat> {
    match word.to_ascii_lowercase().as_str() {
        "repeat" => Some(CssBackgroundRepeat::Repeat),
        "space" => Some(CssBackgroundRepeat::Space),
        "round" => Some(CssBackgroundRepeat::Round),
        "no-repeat" => Some(CssBackgroundRepeat::NoRepeat),
        _ => None,
    }
}

/// background-repeat item: repeat-x, repeat-y or one or two of repeat, space, round, no-repeat.
pub(crate) fn parse_repeat(item: &str) -> Option<[CssBackgroundRepeat; 2]> {
    let words: Vec<&str> = item.split_whitespace().collect();
    match words.as_slice() {
        [word] if word.eq_ignore_ascii_case("repeat-x") => {
            Some([CssBackgroundRepeat::Repeat, CssBackgroundRepeat::NoRepeat])
        }
        [word] if word.eq_ignore_ascii_case("repeat-y") => {
            Some([CssBackgroundRepeat::NoRepeat, CssBackgroundRepeat::Repeat])
        }
        [word] => css_repeat(word).map(|repeat| [repeat; 2]),
        [first, second] => Some([css_repeat(first)?, css_repeat(second)?]),
        _ => None,
    }
}

/// background-size item: cover, contain or one or two of auto and nonnegative lengths.
pub(crate) fn parse_size(item: &str, offset: usize) -> Result<CssBackgroundSizeSpec, CssError> {
    let words = crate::css::css_words(item, offset)?;
    let axis = |word: &str| -> Result<Option<CssCalc>, CssError> {
        if word.eq_ignore_ascii_case("auto") {
            return Ok(None);
        }
        let value = crate::css::parse_css_numeric(word, offset, CssNumberFlags::LENGTH_PERCENT)?;
        if value.is_negative_literal() {
            return Err(CssError::Limit { offset });
        }
        Ok(Some(value))
    };
    match words.as_slice() {
        [word] if word.eq_ignore_ascii_case("cover") => Ok(CssBackgroundSizeSpec::Cover),
        [word] if word.eq_ignore_ascii_case("contain") => Ok(CssBackgroundSizeSpec::Contain),
        [width] => Ok(CssBackgroundSizeSpec::Explicit([axis(width)?, None])),
        [width, height] => Ok(CssBackgroundSizeSpec::Explicit([
            axis(width)?,
            axis(height)?,
        ])),
        _ => Err(CssError::Syntax { offset }),
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum CssBackgroundSizeSpec {
    Cover,
    Contain,
    Explicit([Option<CssCalc>; 2]),
}

/// Combine computed layer images with the cascaded geometry texts; invalid geometry text was
/// refused at parse time, so unreadable items fall back to their initial values here.
pub(crate) fn css_background_layers(
    images: Vec<Option<CssImage>>,
    texts: &CssBackgroundTexts<'_>,
    lengths: CssLengthContext,
) -> Result<(Option<CssBackgroundImage>, CssBackgroundBox), CssError> {
    let items = |text: &str| -> Vec<String> {
        crate::css::css_comma_items(text, 0)
            .map(|items| items.into_iter().map(str::to_owned).collect())
            .unwrap_or_else(|_| vec![text.to_owned()])
    };
    let nth = |list: &[String], index: usize| list[index % list.len()].clone();
    let positions = items(texts.position);
    let sizes = items(texts.size);
    let repeats = items(texts.repeat);
    let origins = items(texts.origin);
    let clips = items(texts.clip);
    let blends = items(texts.blend);
    let count = images.len().max(1);
    let color_clip = css_box(&nth(&clips, count - 1)).unwrap_or_default();
    if images.iter().all(Option::is_none) {
        return Ok((None, color_clip));
    }
    let mut layers = Vec::with_capacity(images.len());
    for (index, image) in images.into_iter().enumerate() {
        let position = nth(&positions, index);
        let words = crate::css::css_words(&position, 0).unwrap_or_default();
        let position = parse_position(&words, 0)
            .unwrap_or(CssPositionSpec {
                x: CssCalc::percent(0.0),
                y: CssCalc::percent(0.0),
            })
            .compute(lengths)?;
        let size = match parse_size(&nth(&sizes, index), 0)
            .unwrap_or(CssBackgroundSizeSpec::Explicit([None; 2]))
        {
            CssBackgroundSizeSpec::Cover => CssBackgroundSize::Cover,
            CssBackgroundSizeSpec::Contain => CssBackgroundSize::Contain,
            CssBackgroundSizeSpec::Explicit([width, height]) => CssBackgroundSize::Explicit([
                width.map(|width| lengths.resolve(width)).transpose()?,
                height.map(|height| lengths.resolve(height)).transpose()?,
            ]),
        };
        let blend = nth(&blends, index).to_ascii_lowercase();
        layers.push(CssBackgroundLayer {
            image,
            position,
            size,
            repeat: parse_repeat(&nth(&repeats, index)).unwrap_or_default(),
            origin: css_box(&nth(&origins, index)).unwrap_or(CssBackgroundBox::Padding),
            clip: css_box(&nth(&clips, index)).unwrap_or_default(),
            blend: CSS_BLEND_MODE_NAMES
                .iter()
                .find(|(name, _)| *name == blend)
                .map_or(CssBlendMode::Normal, |(_, mode)| *mode),
        });
    }
    Ok((
        Some(CssBackgroundImage {
            layers: layers.into(),
        }),
        color_clip,
    ))
}

/// The three CSS boxes a background paints into, in paint coordinates.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CssBackgroundBoxes {
    pub border: LogicalRect,
    pub padding: LogicalRect,
    pub content: LogicalRect,
}

impl CssBackgroundBoxes {
    /// GTK _gtk_rounded_box_shrink on the rectangles: insets past the size collapse the box
    /// at the proportional split of the two insets.
    pub fn new(border: LogicalRect, borders: [f64; 4], padding: [f64; 4]) -> Self {
        let shrink = |rect: LogicalRect, [top, right, bottom, left]: [f64; 4]| {
            let axis = |start: f64, size: f64, before: f64, after: f64| {
                let (before, after) = (before.max(0.0), after.max(0.0));
                if size - before - after < 0.0 {
                    let total = before + after;
                    let shift = if total > 0.0 {
                        size * before / total
                    } else {
                        0.0
                    };
                    (start + shift, 0.0)
                } else {
                    (start + before, size - before - after)
                }
            };
            let (x, width) = axis(rect.x, rect.width, left, right);
            let (y, height) = axis(rect.y, rect.height, top, bottom);
            LogicalRect {
                x,
                y,
                width,
                height,
            }
        };
        let padding_box = shrink(border, borders);
        Self {
            border,
            padding: padding_box,
            content: shrink(padding_box, padding),
        }
    }

    pub fn get(&self, which: CssBackgroundBox) -> LogicalRect {
        match which {
            CssBackgroundBox::Border => self.border,
            CssBackgroundBox::Padding => self.padding,
            CssBackgroundBox::Content => self.content,
        }
    }
}

/// One painted background part: the area (already within its clip box) filled with paint.
/// Rounded painters clip the area with the rounded shape of the clip box.
#[derive(Clone, Debug)]
pub struct CssBackgroundInk {
    pub area: LogicalRect,
    pub clip: CssBackgroundBox,
    pub paint: VectorPaint,
}

fn css_intersect(left: LogicalRect, right: LogicalRect) -> Option<LogicalRect> {
    let x = left.x.max(right.x);
    let y = left.y.max(right.y);
    let width = (left.x + left.width).min(right.x + right.width) - x;
    let height = (left.y + left.height).min(right.y + right.height) - y;
    (width > 0.0 && height > 0.0).then_some(LogicalRect {
        x,
        y,
        width,
        height,
    })
}

impl CssBackgroundImage {
    pub fn layers(&self) -> &[CssBackgroundLayer] {
        &self.layers
    }

    /// Replaced layers, as background-position and background-size animations write them.
    pub(crate) fn with_layers(layers: Vec<CssBackgroundLayer>) -> Self {
        Self {
            layers: layers.into(),
        }
    }

    /// The same layers with replaced images, as transitions cross-fade them.
    pub(crate) fn with_images(&self, images: Vec<Option<CssImage>>) -> Self {
        let layers = self
            .layers
            .iter()
            .zip(images)
            .map(|(layer, image)| CssBackgroundLayer {
                image,
                ..layer.clone()
            })
            .collect();
        Self { layers }
    }

    /// The top layer's image, if any.
    pub fn first_image(&self) -> Option<&CssImage> {
        self.layers.first().and_then(|layer| layer.image.as_ref())
    }

    pub(crate) fn attach_services(&mut self, services: &CssImageServices) {
        let mut layers = self.layers.to_vec();
        for image in layers.iter_mut().filter_map(|layer| layer.image.as_mut()) {
            image.attach_services(services);
        }
        self.layers = layers.into();
    }

    pub(crate) fn urls(&self) -> Vec<CssUrlImage> {
        let mut urls = Vec::new();
        for image in self.layers.iter().filter_map(|layer| layer.image.as_ref()) {
            image.urls(&mut urls);
        }
        urls
    }

    pub(crate) fn has_blend(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| layer.image.is_some() && layer.blend != CssBlendMode::Normal)
    }
}

/// gtk_css_style_render_background without shadows: color in the last layer's clip box, then
/// layers last to first; a non-normal blend mode composites all into one border-box ink.
pub(crate) fn css_background_inks(
    color: ProfiledColor,
    color_clip: CssBackgroundBox,
    image: Option<&CssBackgroundImage>,
    boxes: &CssBackgroundBoxes,
) -> Result<Vec<CssBackgroundInk>, CssGradientPaintError> {
    let mut inks = Vec::new();
    let color_area = boxes.get(color_clip);
    if color.alpha() > 0.0 && color_area.width > 0.0 && color_area.height > 0.0 {
        inks.push(CssBackgroundInk {
            area: color_area,
            clip: color_clip,
            paint: VectorPaint::Solid(color),
        });
    }
    let Some(image) = image else {
        return Ok(inks);
    };
    if image.has_blend() {
        return css_blended_background(inks, image, boxes);
    }
    for layer in image.layers.iter().rev() {
        if let Some(ink) = css_layer_ink(layer, boxes)? {
            inks.push(ink);
        }
    }
    Ok(inks)
}

/// gtk_theming_background_paint_layer for one layer.
fn css_layer_ink(
    layer: &CssBackgroundLayer,
    boxes: &CssBackgroundBoxes,
) -> Result<Option<CssBackgroundInk>, CssGradientPaintError> {
    let Some(image) = &layer.image else {
        return Ok(None);
    };
    let origin = boxes.get(layer.origin);
    let clip = boxes.get(layer.clip);
    let (width, height) = (origin.width, origin.height);
    if !(width > 0.0 && height > 0.0) {
        return Ok(None);
    }
    let [mut image_width, mut image_height] = css_layer_size(layer.size, image, width, height);
    if !(image_width > 0.0 && image_height > 0.0) {
        return Ok(None);
    }
    let [mut horizontal, mut vertical] = layer.repeat;
    if image_width == width {
        horizontal = CssBackgroundRepeat::NoRepeat;
    }
    if image_height == height {
        vertical = CssBackgroundRepeat::NoRepeat;
    }
    let ink = if horizontal == CssBackgroundRepeat::NoRepeat
        && vertical == CssBackgroundRepeat::NoRepeat
    {
        let tile = LogicalRect {
            x: origin.x + layer.position.x.resolve(width - image_width),
            y: origin.y + layer.position.y.resolve(height - image_height),
            width: image_width,
            height: image_height,
        };
        image.draw(tile)?.map(|ink| (ink.area, ink.paint))
    } else {
        if horizontal == CssBackgroundRepeat::Round {
            let count = (width / image_width).round().max(1.0);
            if vertical != CssBackgroundRepeat::Round {
                image_height *= width / (image_width * count);
            }
            image_width = width / count;
        }
        if vertical == CssBackgroundRepeat::Round {
            let count = (height / image_height).round().max(1.0);
            if horizontal != CssBackgroundRepeat::Round {
                image_width *= height / (image_height * count);
            }
            image_height = height / count;
        }
        let surface = |repeat: CssBackgroundRepeat, size: f64, image: f64| {
            if repeat == CssBackgroundRepeat::Space {
                let count = (size / image).floor();
                if count > 0.0 {
                    (size / count).round()
                } else {
                    0.0
                }
            } else {
                image.round()
            }
        };
        let surface_width = surface(horizontal, width, image_width);
        let surface_height = surface(vertical, height, image_height);
        if surface_width < 1.0 || surface_height < 1.0 {
            return Ok(None);
        }
        let tile = LogicalRect {
            x: CSS_HALF * (surface_width - image_width),
            y: CSS_HALF * (surface_height - image_height),
            width: image_width,
            height: image_height,
        };
        let Some(pixels) = image.rasterize(surface_width as u32, surface_height as u32, tile)?
        else {
            return Ok(None);
        };
        let x = origin.x + layer.position.x.resolve(width - image_width);
        let y = origin.y + layer.position.y.resolve(height - image_height);
        let paint = css_image_paint(
            pixels,
            Ok(VectorTransform::IDENTITY),
            LogicalRect {
                x,
                y,
                width: surface_width,
                height: surface_height,
            },
            VectorImageExtend::Repeat,
        )?;
        let (fill_x, fill_width) = if horizontal == CssBackgroundRepeat::NoRepeat {
            (x, image_width)
        } else {
            (origin.x, width)
        };
        let (fill_y, fill_height) = if vertical == CssBackgroundRepeat::NoRepeat {
            (y, image_height)
        } else {
            (origin.y, height)
        };
        let area = LogicalRect {
            x: fill_x,
            y: fill_y,
            width: fill_width,
            height: fill_height,
        };
        Some((area, paint))
    };
    Ok(ink.and_then(|(area, paint)| {
        css_intersect(area, clip).map(|area| CssBackgroundInk {
            area,
            clip: layer.clip,
            paint,
        })
    }))
}

/// GTK _gtk_css_bg_size_value_compute_size.
fn css_layer_size(size: CssBackgroundSize, image: &CssImage, width: f64, height: f64) -> [f64; 2] {
    match size {
        CssBackgroundSize::Cover | CssBackgroundSize::Contain => {
            let aspect = image.intrinsic_size().aspect;
            if aspect <= 0.0 {
                return [width, height];
            }
            let cover = size == CssBackgroundSize::Cover;
            if cover ^ (aspect < width / height) {
                [width, width / aspect]
            } else {
                [height * aspect, height]
            }
        }
        CssBackgroundSize::Explicit([x, y]) => {
            let x = x.map(|x| x.resolve(width));
            let y = y.map(|y| y.resolve(height));
            if x.is_some_and(|x| x <= 0.0) || y.is_some_and(|y| y <= 0.0) {
                return [0.0, 0.0];
            }
            image.concrete_size([x.unwrap_or(0.0), y.unwrap_or(0.0)], [width, height])
        }
    }
}

// Blend groups composite every layer over the color in one premultiplied buffer covering the
// border box; normal layers use source-over, others the W3C separable/non-separable formulas.
fn css_blended_background(
    color: Vec<CssBackgroundInk>,
    image: &CssBackgroundImage,
    boxes: &CssBackgroundBoxes,
) -> Result<Vec<CssBackgroundInk>, CssGradientPaintError> {
    let border = boxes.border;
    let width = border.width.ceil() as u32;
    let height = border.height.ceil() as u32;
    if width == 0 || height == 0 {
        return Ok(Vec::new());
    }
    let local = |ink: &CssBackgroundInk| -> Result<CssImageInk, CssGradientPaintError> {
        let shift = VectorTransform::translation(-border.x, -border.y)
            .map_err(CssGradientPaintError::Transform)?;
        Ok(CssImageInk {
            area: LogicalRect {
                x: ink.area.x - border.x,
                y: ink.area.y - border.y,
                ..ink.area
            },
            paint: css_transform_paint(&ink.paint, shift)?,
        })
    };
    let dimensions =
        PixelDimensions::new(width, height).map_err(CssGradientPaintError::Geometry)?;
    let mut target = CssPremultiplied::new(dimensions);
    for ink in &color {
        let pixels = css_raster(width, height, &[local(ink)?])?;
        target.paint_with_alpha(&pixels, 1.0, CssBlendMode::Normal);
    }
    for layer in image.layers.iter().rev() {
        if let Some(ink) = css_layer_ink(layer, boxes)? {
            let pixels = css_raster(width, height, &[local(&ink)?])?;
            target.paint_with_alpha(&pixels, 1.0, layer.blend);
        }
    }
    let pixels = target.finish()?;
    let paint = css_image_paint(
        pixels,
        Ok(VectorTransform::IDENTITY),
        border,
        VectorImageExtend::Transparent,
    )?;
    Ok(vec![CssBackgroundInk {
        area: border,
        clip: CssBackgroundBox::Border,
        paint,
    }])
}

fn css_transform_paint(
    paint: &VectorPaint,
    transform: VectorTransform,
) -> Result<VectorPaint, CssGradientPaintError> {
    let error = CssGradientPaintError::Transform;
    Ok(match paint {
        VectorPaint::Solid(color) => VectorPaint::Solid(*color),
        VectorPaint::Image(image) => {
            VectorPaint::Image(image.transformed(transform).map_err(error)?)
        }
        VectorPaint::LinearGradient(gradient) => {
            VectorPaint::LinearGradient(gradient.transformed(transform).map_err(error)?)
        }
        VectorPaint::RadialGradient(gradient) => {
            VectorPaint::RadialGradient(gradient.transformed(transform).map_err(error)?)
        }
    })
}

/// Premultiplied encoded-sRGB accumulation buffer, the device space Cairo groups blend in.
struct CssPremultiplied {
    dimensions: PixelDimensions,
    pixels: Vec<[f64; 4]>,
}

impl CssPremultiplied {
    fn new(dimensions: PixelDimensions) -> Self {
        let count = dimensions.width() as usize * dimensions.height() as usize;
        Self {
            dimensions,
            pixels: vec![[0.0; 4]; count],
        }
    }

    fn paint_with_alpha(&mut self, source: &ImagePixels, alpha: f64, mode: CssBlendMode) {
        let unit = f64::from(MAX_COLOR_CHANNEL);
        for (target, pixel) in self.pixels.iter_mut().zip(source.surface().pixels()) {
            let source_alpha = f64::from(pixel.alpha) / unit * alpha;
            if source_alpha <= 0.0 {
                continue;
            }
            let source_color = [pixel.red, pixel.green, pixel.blue].map(|c| f64::from(c) / unit);
            *target = css_blend(*target, source_color, source_alpha, mode);
        }
    }

    fn finish(self) -> Result<Arc<ImagePixels>, CssGradientPaintError> {
        let unit = f64::from(MAX_COLOR_CHANNEL);
        let byte = |value: f64| (value.clamp(0.0, 1.0) * unit).round() as u8;
        let pixels = self
            .pixels
            .into_iter()
            .map(|[red, green, blue, alpha]| {
                if alpha <= 0.0 {
                    RgbaPixel::TRANSPARENT
                } else {
                    RgbaPixel::new(
                        byte(red / alpha),
                        byte(green / alpha),
                        byte(blue / alpha),
                        byte(alpha),
                    )
                }
            })
            .collect();
        let surface = CpuSurface::from_pixels(self.dimensions, pixels).map_err(|error| {
            CssGradientPaintError::Render(crate::renderer::RenderError::Surface(error))
        })?;
        Ok(Arc::new(ImagePixels::new(surface, RgbProfile::Srgb)))
    }
}

// W3C Compositing: co = cs(1 - ab) + cb(1 - as) + as ab B(Cb, Cs) on premultiplied colors.
fn css_blend(backdrop: [f64; 4], source: [f64; 3], alpha: f64, mode: CssBlendMode) -> [f64; 4] {
    let backdrop_alpha = backdrop[3];
    let backdrop_color = if backdrop_alpha > 0.0 {
        [0, 1, 2].map(|channel| backdrop[channel] / backdrop_alpha)
    } else {
        [0.0; 3]
    };
    let blended = css_blend_function(backdrop_color, source, mode);
    let mut output = [0.0; 4];
    for channel in 0..3 {
        output[channel] = source[channel] * alpha * (1.0 - backdrop_alpha)
            + backdrop[channel] * (1.0 - alpha)
            + alpha * backdrop_alpha * blended[channel];
    }
    output[3] = alpha + backdrop_alpha - alpha * backdrop_alpha;
    output
}

fn css_blend_function(backdrop: [f64; 3], source: [f64; 3], mode: CssBlendMode) -> [f64; 3] {
    let separable = |function: fn(f64, f64) -> f64| {
        [0, 1, 2].map(|channel| function(backdrop[channel], source[channel]))
    };
    match mode {
        CssBlendMode::Normal => source,
        CssBlendMode::Multiply => separable(|b, s| b * s),
        CssBlendMode::Screen => separable(css_screen),
        CssBlendMode::Overlay => separable(|b, s| css_hard_light(s, b)),
        CssBlendMode::Darken => separable(f64::min),
        CssBlendMode::Lighten => separable(f64::max),
        CssBlendMode::ColorDodge => separable(|b, s| {
            if b == 0.0 {
                0.0
            } else if s >= 1.0 {
                1.0
            } else {
                (b / (1.0 - s)).min(1.0)
            }
        }),
        CssBlendMode::ColorBurn => separable(|b, s| {
            if b >= 1.0 {
                1.0
            } else if s <= 0.0 {
                0.0
            } else {
                1.0 - ((1.0 - b) / s).min(1.0)
            }
        }),
        CssBlendMode::HardLight => separable(css_hard_light),
        CssBlendMode::SoftLight => separable(|b, s| {
            if s <= CSS_HALF {
                b - (1.0 - 2.0 * s) * b * (1.0 - b)
            } else {
                let d = if b <= 0.25 {
                    ((16.0 * b - 12.0) * b + 4.0) * b
                } else {
                    b.sqrt()
                };
                b + (2.0 * s - 1.0) * (d - b)
            }
        }),
        CssBlendMode::Difference => separable(|b, s| (b - s).abs()),
        CssBlendMode::Exclusion => separable(|b, s| b + s - 2.0 * b * s),
        CssBlendMode::Hue => css_set_lum(css_set_sat(source, css_sat(backdrop)), css_lum(backdrop)),
        CssBlendMode::Saturation => {
            css_set_lum(css_set_sat(backdrop, css_sat(source)), css_lum(backdrop))
        }
        CssBlendMode::Color => css_set_lum(source, css_lum(backdrop)),
        CssBlendMode::Luminosity => css_set_lum(backdrop, css_lum(source)),
    }
}

fn css_screen(backdrop: f64, source: f64) -> f64 {
    backdrop + source - backdrop * source
}

fn css_hard_light(backdrop: f64, source: f64) -> f64 {
    if source <= CSS_HALF {
        backdrop * 2.0 * source
    } else {
        css_screen(backdrop, 2.0 * source - 1.0)
    }
}

/// Rec. 601 luma weights of the W3C non-separable blend modes.
const CSS_LUMA_WEIGHTS: [f64; 3] = [0.3, 0.59, 0.11];

fn css_lum(color: [f64; 3]) -> f64 {
    color
        .iter()
        .zip(CSS_LUMA_WEIGHTS)
        .map(|(channel, weight)| channel * weight)
        .sum()
}

fn css_set_lum(color: [f64; 3], lum: f64) -> [f64; 3] {
    let delta = lum - css_lum(color);
    let color = color.map(|channel| channel + delta);
    let l = css_lum(color);
    let minimum = color.iter().copied().fold(f64::INFINITY, f64::min);
    let maximum = color.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    color.map(|channel| {
        if minimum < 0.0 && l != minimum {
            l + (channel - l) * l / (l - minimum)
        } else if maximum > 1.0 && maximum != l {
            l + (channel - l) * (1.0 - l) / (maximum - l)
        } else {
            channel
        }
    })
}

fn css_sat(color: [f64; 3]) -> f64 {
    let maximum = color.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let minimum = color.iter().copied().fold(f64::INFINITY, f64::min);
    maximum - minimum
}

fn css_set_sat(color: [f64; 3], saturation: f64) -> [f64; 3] {
    let maximum = color.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    let minimum = color.iter().copied().fold(f64::INFINITY, f64::min);
    if maximum <= minimum {
        return [0.0; 3];
    }
    color.map(|channel| {
        if channel == maximum {
            saturation
        } else if channel == minimum {
            0.0
        } else {
            (channel - minimum) * saturation / (maximum - minimum)
        }
    })
}

/// Fills for rectangular painters: each ink becomes a rectangle with the caller clip.
pub(crate) fn css_background_fills(
    inks: Vec<CssBackgroundInk>,
    clip: Option<VectorClipRect>,
) -> Result<Vec<VectorClippedPaintFill>, CssGradientPaintError> {
    inks.into_iter()
        .map(|ink| {
            Ok(VectorClippedPaintFill {
                fill: VectorPaintFill {
                    path: css_rect_path(ink.area)?,
                    paint: ink.paint,
                    rule: PathFillRule::NonZero,
                },
                clip,
            })
        })
        .collect()
}

/// The clip rectangle of an ink, for painters that fill their own rounded contour.
pub fn css_ink_clip(ink: &CssBackgroundInk) -> Result<VectorClipRect, CssGradientPaintError> {
    VectorClipRect::new(
        ink.area.x,
        ink.area.y,
        ink.area.x + ink.area.width,
        ink.area.y + ink.area.height,
    )
    .map_err(CssGradientPaintError::Vector)
}
