//! Module: hex_toolkit.css_animation
//! Purpose: Run GTK3 CSS transitions and @keyframes animations over computed styles.
//! Created: 2026-11-12
//! Architecture: css.rs computes the transition-* and animation-* lists per node; StyleContext
//! keeps a StyleAnimator that starts transitions when the unanimated style changes, runs named
//! keyframe animations and returns the animated style for a frame time. Values interpolate as
//! GTK's _gtk_css_value_transition (premultiplied colors, lengths, shadows, cross-faded images).
//! Behavior references: GTK3.24.52 gtkcssanimatedstyle.c, gtkcsstransition.c,
//! gtkcssanimation.c, gtkcsseasevalue.c and gtkcsskeyframes.c, GTK authors, LGPL-2.1-or-later.

#![deny(unsafe_code)]

use crate::color::{ProfiledColor, RgbProfile};
use crate::css::{
    CssBackgroundSize, CssBoxShadow, CssBoxShadows, CssComputedStyle, CssCornerRadius,
    CssIconShadows, CssIconTransform, CssImage, CssLengthPercent, CssNumberFlags, CssPosition,
    CssRadiusLength, CssTransformFunction,
};
use std::sync::Arc;

const MICROSECONDS_PER_SECOND: f64 = 1_000_000.0;
const CSS_BEZIER_ITERATIONS: usize = 32;
const CSS_BEZIER_EPSILON: f64 = 1e-9;
const CSS_EASE: [f64; 4] = [0.25, 0.1, 0.25, 1.0];
const CSS_EASE_IN: [f64; 4] = [0.42, 0.0, 1.0, 1.0];
const CSS_EASE_OUT: [f64; 4] = [0.0, 0.0, 0.58, 1.0];
const CSS_EASE_IN_OUT: [f64; 4] = [0.42, 0.0, 0.58, 1.0];
const CSS_LINEAR: [f64; 4] = [0.0, 0.0, 1.0, 1.0];
const CSS_HALF: f64 = 0.5;

/// Timing function (gtkcsseasevalue.c): a cubic Bezier from (0,0) to (1,1) or steps.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CssTiming {
    Bezier([f64; 4]),
    Steps { count: u32, start: bool },
}

impl CssTiming {
    fn parse(text: &str) -> Self {
        let text = text.trim();
        let keyword = match text.to_ascii_lowercase().as_str() {
            "ease" => Some(Self::Bezier(CSS_EASE)),
            "linear" => Some(Self::Bezier(CSS_LINEAR)),
            "ease-in" => Some(Self::Bezier(CSS_EASE_IN)),
            "ease-out" => Some(Self::Bezier(CSS_EASE_OUT)),
            "ease-in-out" => Some(Self::Bezier(CSS_EASE_IN_OUT)),
            "step-start" => Some(Self::Steps {
                count: 1,
                start: true,
            }),
            "step-end" => Some(Self::Steps {
                count: 1,
                start: false,
            }),
            _ => None,
        };
        if let Some(keyword) = keyword {
            return keyword;
        }
        let Some((name, body)) = crate::css::css_function(text) else {
            return Self::Bezier(CSS_EASE);
        };
        let arguments: Vec<&str> = body.split(',').map(str::trim).collect();
        match (name.to_ascii_lowercase().as_str(), arguments.as_slice()) {
            ("cubic-bezier", [x1, y1, x2, y2]) => {
                let number = |value: &str| value.parse::<f64>().unwrap_or_default();
                Self::Bezier([number(x1), number(y1), number(x2), number(y2)])
            }
            ("steps", [count, rest @ ..]) => Self::Steps {
                count: count.parse::<u32>().unwrap_or(1).max(1),
                start: rest
                    .first()
                    .is_some_and(|position| position.eq_ignore_ascii_case("start")),
            },
            _ => Self::Bezier(CSS_EASE),
        }
    }

    /// Eased progress for linear progress in [0, 1].
    pub fn apply(self, progress: f64) -> f64 {
        let progress = progress.clamp(0.0, 1.0);
        match self {
            Self::Steps { count, start } => {
                let steps = f64::from(count);
                let step = if start {
                    (progress * steps).ceil()
                } else {
                    (progress * steps).floor()
                };
                (step / steps).clamp(0.0, 1.0)
            }
            Self::Bezier([x1, y1, x2, y2]) => {
                let curve = |a: f64, b: f64, t: f64| {
                    let inverse = 1.0 - t;
                    3.0 * inverse * inverse * t * a + 3.0 * inverse * t * t * b + t * t * t
                };
                let (mut low, mut high) = (0.0, 1.0);
                let mut t = progress;
                for _ in 0..CSS_BEZIER_ITERATIONS {
                    let x = curve(x1, x2, t);
                    if (x - progress).abs() < CSS_BEZIER_EPSILON {
                        break;
                    }
                    if x < progress {
                        low = t;
                    } else {
                        high = t;
                    }
                    t = (low + high) * CSS_HALF;
                }
                curve(y1, y2, t)
            }
        }
    }
}

/// One computed transition: the property name (None is "all"), times in seconds and easing.
#[derive(Clone, Debug, PartialEq)]
pub struct CssTransition {
    pub property: Option<Arc<str>>,
    pub duration: f64,
    pub delay: f64,
    pub timing: CssTiming,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssAnimationDirection {
    #[default]
    Normal,
    Reverse,
    Alternate,
    AlternateReverse,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum CssFillMode {
    #[default]
    None,
    Forwards,
    Backwards,
    Both,
}

/// One computed animation: a @keyframes name and its timing; infinite iterations are
/// f64::INFINITY.
#[derive(Clone, Debug, PartialEq)]
pub struct CssAnimation {
    pub name: Arc<str>,
    pub duration: f64,
    pub delay: f64,
    pub timing: CssTiming,
    pub iterations: f64,
    pub direction: CssAnimationDirection,
    pub paused: bool,
    pub fill: CssFillMode,
}

/// Cascaded text of the transition and animation longhands for one node.
pub(crate) struct CssAnimationTexts<'t> {
    pub transition_property: &'t str,
    pub transition_duration: &'t str,
    pub transition_timing: &'t str,
    pub transition_delay: &'t str,
    pub animation_name: &'t str,
    pub animation_duration: &'t str,
    pub animation_timing: &'t str,
    pub animation_iterations: &'t str,
    pub animation_direction: &'t str,
    pub animation_play_state: &'t str,
    pub animation_delay: &'t str,
    pub animation_fill: &'t str,
}

fn css_items(text: &str) -> Vec<String> {
    crate::css::css_comma_items(text, 0)
        .map(|items| items.into_iter().map(str::to_owned).collect())
        .unwrap_or_else(|_| vec![text.to_owned()])
}

fn css_seconds(text: &str) -> f64 {
    crate::css::parse_css_numeric(text, 0, CssNumberFlags::TIME).map_or(0.0, |time| time.seconds())
}

fn nth(list: &[String], index: usize) -> &str {
    &list[index % list.len()]
}

/// GTK builds one transition per transition-property item and one animation per
/// animation-name item; the other lists repeat over them.
pub(crate) fn css_animation_lists(
    texts: &CssAnimationTexts<'_>,
) -> (Arc<[CssTransition]>, Arc<[CssAnimation]>) {
    let properties = css_items(texts.transition_property);
    let durations = css_items(texts.transition_duration);
    let timings = css_items(texts.transition_timing);
    let delays = css_items(texts.transition_delay);
    let transitions = properties
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.eq_ignore_ascii_case("none"))
        .map(|(index, name)| CssTransition {
            property: (!name.eq_ignore_ascii_case("all")).then(|| Arc::from(name.as_str())),
            duration: css_seconds(nth(&durations, index)),
            delay: css_seconds(nth(&delays, index)),
            timing: CssTiming::parse(nth(&timings, index)),
        })
        .collect();
    let names = css_items(texts.animation_name);
    let durations = css_items(texts.animation_duration);
    let timings = css_items(texts.animation_timing);
    let iterations = css_items(texts.animation_iterations);
    let directions = css_items(texts.animation_direction);
    let states = css_items(texts.animation_play_state);
    let delays = css_items(texts.animation_delay);
    let fills = css_items(texts.animation_fill);
    let animations = names
        .iter()
        .enumerate()
        .filter(|(_, name)| !name.eq_ignore_ascii_case("none"))
        .map(|(index, name)| CssAnimation {
            name: Arc::from(name.as_str()),
            duration: css_seconds(nth(&durations, index)),
            delay: css_seconds(nth(&delays, index)),
            timing: CssTiming::parse(nth(&timings, index)),
            iterations: match nth(&iterations, index) {
                count if count.eq_ignore_ascii_case("infinite") => f64::INFINITY,
                count => count.parse::<f64>().unwrap_or(1.0).max(0.0),
            },
            direction: match nth(&directions, index).to_ascii_lowercase().as_str() {
                "reverse" => CssAnimationDirection::Reverse,
                "alternate" => CssAnimationDirection::Alternate,
                "alternate-reverse" => CssAnimationDirection::AlternateReverse,
                _ => CssAnimationDirection::Normal,
            },
            paused: nth(&states, index).eq_ignore_ascii_case("paused"),
            fill: match nth(&fills, index).to_ascii_lowercase().as_str() {
                "forwards" => CssFillMode::Forwards,
                "backwards" => CssFillMode::Backwards,
                "both" => CssFillMode::Both,
                _ => CssFillMode::None,
            },
        })
        .collect();
    (transitions, animations)
}

/// Animatable properties GTK3 interpolates; shorthand groups move together.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CssAnimatedProperty {
    Color,
    BackgroundColor,
    BackgroundImage,
    BackgroundPosition,
    BackgroundSize,
    BorderColors,
    BorderWidths,
    BorderRadii,
    OutlineColor,
    OutlineWidth,
    OutlineOffset,
    Padding,
    Margin,
    MinWidth,
    MinHeight,
    Opacity,
    FontSize,
    LetterSpacing,
    BoxShadow,
    TextShadow,
    IconShadow,
    IconTransform,
    CaretColor,
    SecondaryCaretColor,
    TextDecorationColor,
    Dpi,
}

const CSS_ANIMATED_PROPERTY_COUNT: usize = 26;

const CSS_ANIMATED_PROPERTIES: [(CssAnimatedProperty, &[&str]); CSS_ANIMATED_PROPERTY_COUNT] = [
    (CssAnimatedProperty::Color, &["color"]),
    (
        CssAnimatedProperty::BackgroundColor,
        &["background-color", "background"],
    ),
    (
        CssAnimatedProperty::BackgroundImage,
        &["background-image", "background"],
    ),
    (
        CssAnimatedProperty::BackgroundPosition,
        &["background-position", "background"],
    ),
    (
        CssAnimatedProperty::BackgroundSize,
        &["background-size", "background"],
    ),
    (
        CssAnimatedProperty::BorderColors,
        &[
            "border-color",
            "border-top-color",
            "border-right-color",
            "border-bottom-color",
            "border-left-color",
            "border",
        ],
    ),
    (
        CssAnimatedProperty::BorderWidths,
        &[
            "border-width",
            "border-top-width",
            "border-right-width",
            "border-bottom-width",
            "border-left-width",
            "border",
        ],
    ),
    (
        CssAnimatedProperty::BorderRadii,
        &[
            "border-radius",
            "border-top-left-radius",
            "border-top-right-radius",
            "border-bottom-right-radius",
            "border-bottom-left-radius",
        ],
    ),
    (
        CssAnimatedProperty::OutlineColor,
        &["outline-color", "outline"],
    ),
    (
        CssAnimatedProperty::OutlineWidth,
        &["outline-width", "outline"],
    ),
    (CssAnimatedProperty::OutlineOffset, &["outline-offset"]),
    (
        CssAnimatedProperty::Padding,
        &[
            "padding",
            "padding-top",
            "padding-right",
            "padding-bottom",
            "padding-left",
        ],
    ),
    (
        CssAnimatedProperty::Margin,
        &[
            "margin",
            "margin-top",
            "margin-right",
            "margin-bottom",
            "margin-left",
        ],
    ),
    (CssAnimatedProperty::MinWidth, &["min-width"]),
    (CssAnimatedProperty::MinHeight, &["min-height"]),
    (CssAnimatedProperty::Opacity, &["opacity"]),
    (CssAnimatedProperty::FontSize, &["font-size", "font"]),
    (CssAnimatedProperty::LetterSpacing, &["letter-spacing"]),
    (CssAnimatedProperty::BoxShadow, &["box-shadow"]),
    (CssAnimatedProperty::TextShadow, &["text-shadow"]),
    (CssAnimatedProperty::IconShadow, &["-gtk-icon-shadow"]),
    (CssAnimatedProperty::IconTransform, &["-gtk-icon-transform"]),
    (CssAnimatedProperty::CaretColor, &["caret-color"]),
    (
        CssAnimatedProperty::SecondaryCaretColor,
        &["-gtk-secondary-caret-color"],
    ),
    (
        CssAnimatedProperty::TextDecorationColor,
        &["text-decoration-color", "text-decoration"],
    ),
    (CssAnimatedProperty::Dpi, &["-gtk-dpi"]),
];

impl CssAnimatedProperty {
    pub const ALL: [Self; CSS_ANIMATED_PROPERTY_COUNT] = {
        let mut all = [Self::Color; CSS_ANIMATED_PROPERTY_COUNT];
        let mut index = 0;
        while index < all.len() {
            all[index] = CSS_ANIMATED_PROPERTIES[index].0;
            index += 1;
        }
        all
    };

    /// Whether a transition-property or declaration name covers this property.
    pub fn named(self, name: &str) -> bool {
        CSS_ANIMATED_PROPERTIES
            .iter()
            .find(|(property, _)| *property == self)
            .is_some_and(|(_, names)| names.iter().any(|known| name.eq_ignore_ascii_case(known)))
    }

    /// Whether the two styles differ in this property.
    pub fn differs(self, from: &CssComputedStyle, to: &CssComputedStyle) -> bool {
        let mut probe = to.clone();
        self.copy(from, &mut probe);
        probe != *to
    }

    fn copy(self, from: &CssComputedStyle, into: &mut CssComputedStyle) {
        self.interpolate(from, from, 0.0, into);
    }

    /// Write the value at progress between from and to into the output style.
    pub fn interpolate(
        self,
        from: &CssComputedStyle,
        to: &CssComputedStyle,
        progress: f64,
        into: &mut CssComputedStyle,
    ) {
        let number = |a: f64, b: f64| a + (b - a) * progress;
        let whole = |a: u32, b: u32| number(f64::from(a), f64::from(b)).round().max(0.0) as u32;
        let signed = |a: i32, b: i32| number(f64::from(a), f64::from(b)).round() as i32;
        let color = |a: ProfiledColor, b: ProfiledColor| css_color_transition(a, b, progress);
        match self {
            Self::Color => into.color = color(from.color, to.color),
            Self::BackgroundColor => into.background = color(from.background, to.background),
            Self::BackgroundImage => {
                into.background_image = css_image_transition(from, to, progress);
            }
            Self::BackgroundPosition | Self::BackgroundSize => {
                css_layer_geometry_transition(self, from, to, progress, into);
            }
            Self::BorderColors => {
                into.border = color(from.border, to.border);
                into.border_right = color(from.border_right, to.border_right);
                into.border_bottom = color(from.border_bottom, to.border_bottom);
                into.border_left = color(from.border_left, to.border_left);
            }
            Self::BorderWidths => {
                let widths = from
                    .border_widths
                    .sides()
                    .into_iter()
                    .zip(to.border_widths.sides())
                    .map(|(a, b)| number(a, b))
                    .collect::<Vec<_>>();
                into.border_widths = crate::css::CssBorderWidths {
                    top: widths[0],
                    right: widths[1],
                    bottom: widths[2],
                    left: widths[3],
                };
                into.border_width = into.border_widths.top.round() as u32;
            }
            Self::BorderRadii => {
                let corner = |a: CssCornerRadius, b: CssCornerRadius| CssCornerRadius {
                    x: css_radius_transition(a.x, b.x, progress),
                    y: css_radius_transition(a.y, b.y, progress),
                };
                into.border_radii = crate::css::CssBorderRadii {
                    top_left: corner(from.border_radii.top_left, to.border_radii.top_left),
                    top_right: corner(from.border_radii.top_right, to.border_radii.top_right),
                    bottom_right: corner(
                        from.border_radii.bottom_right,
                        to.border_radii.bottom_right,
                    ),
                    bottom_left: corner(from.border_radii.bottom_left, to.border_radii.bottom_left),
                };
            }
            Self::OutlineColor => into.outline.color = color(from.outline.color, to.outline.color),
            Self::OutlineWidth => into.outline.width = number(from.outline.width, to.outline.width),
            Self::OutlineOffset => {
                into.outline.offset = number(from.outline.offset, to.outline.offset);
            }
            Self::Padding => {
                into.padding = crate::widget_paint::WidgetPaintPadding {
                    left: whole(from.padding.left, to.padding.left),
                    top: whole(from.padding.top, to.padding.top),
                    right: whole(from.padding.right, to.padding.right),
                    bottom: whole(from.padding.bottom, to.padding.bottom),
                };
            }
            Self::Margin => {
                into.margin = crate::css::CssInsets {
                    left: signed(from.margin.left, to.margin.left),
                    top: signed(from.margin.top, to.margin.top),
                    right: signed(from.margin.right, to.margin.right),
                    bottom: signed(from.margin.bottom, to.margin.bottom),
                };
            }
            Self::MinWidth => into.minimum_width = whole(from.minimum_width, to.minimum_width),
            Self::MinHeight => into.minimum_height = whole(from.minimum_height, to.minimum_height),
            Self::Opacity => into.opacity = number(from.opacity, to.opacity).clamp(0.0, 1.0),
            Self::FontSize => into.font_size = number(from.font_size, to.font_size).max(0.0),
            Self::LetterSpacing => {
                into.letter_spacing = number(from.letter_spacing, to.letter_spacing);
            }
            Self::BoxShadow => {
                if let Some(shadows) = css_shadow_transition(
                    from.box_shadows.shadows(),
                    to.box_shadows.shadows(),
                    progress,
                ) {
                    into.box_shadows = CssBoxShadows::new(&shadows).unwrap_or(to.box_shadows);
                }
            }
            Self::TextShadow => {
                if let Some(shadows) = css_shadow_transition(
                    from.text_shadows.shadows(),
                    to.text_shadows.shadows(),
                    progress,
                ) {
                    into.text_shadows = CssIconShadows::new(&shadows).unwrap_or(to.text_shadows);
                }
            }
            Self::IconShadow => {
                if let Some(shadows) = css_shadow_transition(
                    from.icon_shadows.shadows(),
                    to.icon_shadows.shadows(),
                    progress,
                ) {
                    into.icon_shadows = CssIconShadows::new(&shadows).unwrap_or(to.icon_shadows);
                }
            }
            Self::IconTransform => {
                into.icon_transform =
                    css_transform_transition(&from.icon_transform, &to.icon_transform, progress);
            }
            Self::CaretColor => into.caret_color = color(from.caret_color, to.caret_color),
            Self::SecondaryCaretColor => {
                into.secondary_caret_color =
                    color(from.secondary_caret_color, to.secondary_caret_color);
            }
            Self::TextDecorationColor => {
                into.text_decoration.color =
                    color(from.text_decoration.color, to.text_decoration.color);
            }
            Self::Dpi => into.dpi = number(from.dpi, to.dpi),
        }
    }
}

// GTK interpolates RGBA premultiplied, in encoded sRGB channels.
fn css_color_transition(from: ProfiledColor, to: ProfiledColor, progress: f64) -> ProfiledColor {
    let srgb = |color: ProfiledColor| color.convert(RgbProfile::Srgb).color;
    let (from, to) = (srgb(from), srgb(to));
    let progress = progress.clamp(0.0, 1.0);
    let alpha = from.alpha() * (1.0 - progress) + to.alpha() * progress;
    if alpha <= 0.0 {
        return ProfiledColor::from_pixel(crate::surface::RgbaPixel::TRANSPARENT, RgbProfile::Srgb);
    }
    let [r0, g0, b0] = from.channels();
    let [r1, g1, b1] = to.channels();
    let channel = |a: f64, b: f64| {
        ((a * from.alpha() * (1.0 - progress) + b * to.alpha() * progress) / alpha).clamp(0.0, 1.0)
    };
    ProfiledColor::new(
        [channel(r0, r1), channel(g0, g1), channel(b0, b1)],
        alpha.clamp(0.0, 1.0),
        RgbProfile::Srgb,
    )
    .unwrap_or(to)
}

fn css_radius_transition(
    from: CssRadiusLength,
    to: CssRadiusLength,
    progress: f64,
) -> CssRadiusLength {
    let number = |a: f64, b: f64| a + (b - a) * progress;
    match (from, to) {
        (CssRadiusLength::Pixels(a), CssRadiusLength::Pixels(b)) => {
            CssRadiusLength::Pixels(number(a, b))
        }
        (CssRadiusLength::Percent(a), CssRadiusLength::Percent(b)) => {
            CssRadiusLength::Percent(number(a, b))
        }
        _ if progress < 1.0 => from,
        _ => to,
    }
}

fn css_length_percent_transition(
    from: CssLengthPercent,
    to: CssLengthPercent,
    progress: f64,
) -> CssLengthPercent {
    CssLengthPercent {
        pixels: from.pixels + (to.pixels - from.pixels) * progress,
        percent: from.percent + (to.percent - from.percent) * progress,
    }
}

// gtkcssbgsizevalue.c: cover and contain only match themselves and auto only auto; values
// that cannot interpolate keep the start value until the end.
fn css_background_size_transition(
    from: CssBackgroundSize,
    to: CssBackgroundSize,
    progress: f64,
) -> CssBackgroundSize {
    let axis = |a: Option<CssLengthPercent>, b: Option<CssLengthPercent>| match (a, b) {
        (Some(a), Some(b)) => Some(Some(css_length_percent_transition(a, b, progress))),
        (None, None) => Some(None),
        _ => None,
    };
    match (from, to) {
        (CssBackgroundSize::Cover, CssBackgroundSize::Cover)
        | (CssBackgroundSize::Contain, CssBackgroundSize::Contain) => to,
        (CssBackgroundSize::Explicit([ax, ay]), CssBackgroundSize::Explicit([bx, by])) => {
            match (axis(ax, bx), axis(ay, by)) {
                (Some(x), Some(y)) => CssBackgroundSize::Explicit([x, y]),
                _ if progress < 1.0 => from,
                _ => to,
            }
        }
        _ if progress < 1.0 => from,
        _ => to,
    }
}

// background-position and background-size lists repeat over the layers (GTK's repeating
// array transition), so each shown layer interpolates the two styles' values at its index.
fn css_layer_geometry_transition(
    property: CssAnimatedProperty,
    from: &CssComputedStyle,
    to: &CssComputedStyle,
    progress: f64,
    into: &mut CssComputedStyle,
) {
    let (Some(start), Some(end), Some(shown)) = (
        from.background_image.as_ref(),
        to.background_image.as_ref(),
        into.background_image.as_ref(),
    ) else {
        return;
    };
    let layers = shown
        .layers()
        .iter()
        .enumerate()
        .map(|(index, layer)| {
            let mut layer = layer.clone();
            if let (Some(a), Some(b)) = (start.layers().get(index), end.layers().get(index)) {
                if property == CssAnimatedProperty::BackgroundPosition {
                    layer.position = CssPosition {
                        x: css_length_percent_transition(a.position.x, b.position.x, progress),
                        y: css_length_percent_transition(a.position.y, b.position.y, progress),
                    };
                } else {
                    layer.size = css_background_size_transition(a.size, b.size, progress);
                }
            }
            layer
        })
        .collect();
    into.background_image = Some(crate::css::CssBackgroundImage::with_layers(layers));
}

// gtkcsstransformvalue.c: matching function types interpolate per function, padded with
// identities; otherwise the two matrices interpolate per component into one matrix function.
fn css_transform_transition(
    from: &CssIconTransform,
    to: &CssIconTransform,
    progress: f64,
) -> CssIconTransform {
    let (start, end) = (from.functions(), to.functions());
    if start.is_empty() && end.is_empty() {
        return from.clone();
    }
    let matching = start
        .iter()
        .zip(end)
        .all(|(a, b)| std::mem::discriminant(a) == std::mem::discriminant(b));
    if !matching {
        let (Some(a), Some(b)) = (
            crate::css::css_transform_product(start),
            crate::css::css_transform_product(end),
        ) else {
            let kept = if progress < 1.0 { from } else { to };
            return kept.clone();
        };
        let function = css_transform_function_transition(
            CssTransformFunction::Matrix(a.coefficients()),
            CssTransformFunction::Matrix(b.coefficients()),
            progress,
        );
        return CssIconTransform::from_functions(Arc::from([function]));
    }
    let count = start.len().max(end.len());
    let mut functions = Vec::with_capacity(count);
    for index in 0..count {
        functions.push(match (start.get(index), end.get(index)) {
            (Some(a), Some(b)) => css_transform_function_transition(*a, *b, progress),
            (Some(a), None) => css_transform_function_transition(*a, a.identity(), progress),
            (None, Some(b)) => css_transform_function_transition(b.identity(), *b, progress),
            (None, None) => break,
        });
    }
    CssIconTransform::from_functions(functions.into())
}

// Same-type functions interpolate each argument linearly.
fn css_transform_function_transition(
    from: CssTransformFunction,
    to: CssTransformFunction,
    progress: f64,
) -> CssTransformFunction {
    use CssTransformFunction as F;

    let number = |a: f64, b: f64| a + (b - a) * progress;
    let pair = |a: [f64; 2], b: [f64; 2]| [number(a[0], b[0]), number(a[1], b[1])];
    match (from, to) {
        (F::Matrix(a), F::Matrix(b)) => F::Matrix(std::array::from_fn(|i| number(a[i], b[i]))),
        (F::Translate(a), F::Translate(b)) => F::Translate(pair(a, b)),
        (F::Scale(a), F::Scale(b)) => F::Scale(pair(a, b)),
        (F::Rotate(a), F::Rotate(b)) => F::Rotate(number(a, b)),
        (F::Skew(a), F::Skew(b)) => F::Skew(pair(a, b)),
        (F::SkewX(a), F::SkewX(b)) => F::SkewX(number(a, b)),
        (F::SkewY(a), F::SkewY(b)) => F::SkewY(number(a, b)),
        _ if progress < 1.0 => from,
        _ => to,
    }
}

// Shorter shadow lists are padded with transparent zero shadows; inset must match.
fn css_shadow_transition(
    from: &[CssBoxShadow],
    to: &[CssBoxShadow],
    progress: f64,
) -> Option<Vec<CssBoxShadow>> {
    let count = from.len().max(to.len());
    let mut shadows = Vec::with_capacity(count);
    for index in 0..count {
        let blank = |other: &CssBoxShadow| CssBoxShadow {
            color: ProfiledColor::from_pixel(
                crate::surface::RgbaPixel::TRANSPARENT,
                RgbProfile::Srgb,
            ),
            inset: other.inset,
            ..CssBoxShadow::default()
        };
        let a = from.get(index).copied();
        let b = to.get(index).copied();
        let (a, b) = match (a, b) {
            (Some(a), Some(b)) => (a, b),
            (Some(a), None) => (a, blank(&a)),
            (None, Some(b)) => (blank(&b), b),
            (None, None) => return None,
        };
        if a.inset != b.inset {
            return None;
        }
        let number = |x: f64, y: f64| x + (y - x) * progress;
        shadows.push(CssBoxShadow {
            horizontal_offset: number(a.horizontal_offset, b.horizontal_offset),
            vertical_offset: number(a.vertical_offset, b.vertical_offset),
            blur_radius: number(a.blur_radius, b.blur_radius).max(0.0),
            spread: number(a.spread, b.spread),
            color: css_color_transition(a.color, b.color, progress),
            inset: a.inset,
        });
    }
    Some(shadows)
}

// Images transition as cross-fade(progress, end, start), GTK's default image transition.
fn css_image_transition(
    from: &CssComputedStyle,
    to: &CssComputedStyle,
    progress: f64,
) -> Option<crate::css::CssBackgroundImage> {
    if progress >= 1.0 || from.background_image == to.background_image {
        return to.background_image.clone();
    }
    if progress <= 0.0 {
        return from.background_image.clone();
    }
    let template = to
        .background_image
        .clone()
        .or_else(|| from.background_image.clone())?;
    let first = |style: &CssComputedStyle| -> Vec<Option<CssImage>> {
        style
            .background_image
            .as_ref()
            .map_or_else(Vec::new, |image| {
                image
                    .layers()
                    .iter()
                    .map(|layer| layer.image.clone())
                    .collect()
            })
    };
    let (start, end) = (first(from), first(to));
    let images = (0..template.layers().len())
        .map(|index| {
            CssImage::cross_fade(
                progress,
                start.get(index).cloned().flatten(),
                end.get(index).cloned().flatten(),
            )
        })
        .collect();
    Some(template.with_images(images))
}

/// One running transition: the style it started from, its property and timing in
/// microseconds of frame time.
#[derive(Clone, Debug)]
struct StyleTransition {
    property: CssAnimatedProperty,
    from: CssComputedStyle,
    start: i64,
    duration: f64,
    delay: f64,
    timing: CssTiming,
}

impl StyleTransition {
    fn progress(&self, now: i64) -> Option<f64> {
        let elapsed = (now - self.start) as f64 / MICROSECONDS_PER_SECOND - self.delay;
        if elapsed < 0.0 {
            return Some(0.0);
        }
        if self.duration <= 0.0 || elapsed >= self.duration {
            return None;
        }
        Some(self.timing.apply(elapsed / self.duration))
    }
}

/// Keyframe styles of one @keyframes block: each offset with its computed style and the
/// properties its declarations name.
#[derive(Clone, Debug)]
pub(crate) struct CssKeyframeStyles {
    pub frames: Vec<(f64, CssComputedStyle, Vec<CssAnimatedProperty>)>,
}

#[derive(Clone, Debug)]
struct StyleAnimationRun {
    animation: CssAnimation,
    keyframes: CssKeyframeStyles,
    start: i64,
    paused_elapsed: Option<f64>,
}

impl StyleAnimationRun {
    // gtkcssanimation.c: delay, iteration count, direction and fill mode give the keyframe
    // progress, or None when the animation does not apply at this time.
    fn progress(&self, now: i64) -> (Option<f64>, bool) {
        let animation = &self.animation;
        let elapsed = self
            .paused_elapsed
            .unwrap_or((now - self.start) as f64 / MICROSECONDS_PER_SECOND)
            - animation.delay;
        let total = animation.duration * animation.iterations;
        let running = elapsed < total || animation.iterations.is_infinite();
        let iteration = if elapsed < 0.0 {
            if matches!(animation.fill, CssFillMode::Backwards | CssFillMode::Both) {
                0.0
            } else {
                return (None, true);
            }
        } else if !running || animation.duration <= 0.0 {
            if matches!(animation.fill, CssFillMode::Forwards | CssFillMode::Both) {
                animation.iterations.min(f64::MAX)
            } else {
                return (None, false);
            }
        } else {
            elapsed / animation.duration
        };
        let count = iteration.floor();
        let mut local = iteration - count;
        if local == 0.0 && iteration > 0.0 && !running {
            local = 1.0;
        }
        let odd = (if local == 1.0 { count - 1.0 } else { count }) % 2.0 == 1.0;
        let reverse = match animation.direction {
            CssAnimationDirection::Normal => false,
            CssAnimationDirection::Reverse => true,
            CssAnimationDirection::Alternate => odd,
            CssAnimationDirection::AlternateReverse => !odd,
        };
        if reverse {
            local = 1.0 - local;
        }
        (Some(animation.timing.apply(local)), running)
    }

    // gtkcsskeyframes.c: each property interpolates linearly between the keyframes naming it;
    // missing 0% and 100% keyframes use the unanimated style.
    fn apply(&self, progress: f64, base: &CssComputedStyle, into: &mut CssComputedStyle) {
        for property in CssAnimatedProperty::ALL {
            let mut points: Vec<(f64, &CssComputedStyle)> = self
                .keyframes
                .frames
                .iter()
                .filter(|(_, _, properties)| properties.contains(&property))
                .map(|(offset, style, _)| (*offset, style))
                .collect();
            if points.is_empty() {
                continue;
            }
            if points.first().is_some_and(|(offset, _)| *offset > 0.0) {
                points.insert(0, (0.0, base));
            }
            if points.last().is_some_and(|(offset, _)| *offset < 1.0) {
                points.push((1.0, base));
            }
            let index = points
                .windows(2)
                .position(|pair| progress <= pair[1].0)
                .unwrap_or(points.len() - 2);
            let (start, from) = points[index];
            let (end, to) = points[index + 1];
            let local = if end > start {
                (progress - start) / (end - start)
            } else {
                1.0
            };
            property.interpolate(from, to, local, into);
        }
    }
}

/// GtkCssAnimatedStyle state of one style context: running transitions and animations over
/// the latest unanimated style.
#[derive(Default)]
pub(crate) struct StyleAnimator {
    base: Option<CssComputedStyle>,
    shown: Option<CssComputedStyle>,
    transitions: Vec<StyleTransition>,
    animations: Vec<StyleAnimationRun>,
    running: bool,
}

impl StyleAnimator {
    /// Advance to an unanimated style at frame time now (us): changed properties start their
    /// transitions; returns the animated style and whether frames must keep coming.
    pub(crate) fn advance(
        &mut self,
        base: CssComputedStyle,
        now: i64,
        keyframes: &dyn Fn(&str) -> Option<CssKeyframeStyles>,
    ) -> (CssComputedStyle, bool) {
        if let (Some(previous), Some(shown)) = (&self.base, &self.shown) {
            if *previous != base {
                for transition in base.transitions.iter() {
                    if transition.duration + transition.delay <= 0.0 {
                        continue;
                    }
                    for property in CssAnimatedProperty::ALL {
                        let named = transition
                            .property
                            .as_deref()
                            .is_none_or(|name| property.named(name));
                        if !named || !property.differs(previous, &base) {
                            continue;
                        }
                        self.transitions
                            .retain(|running| running.property != property);
                        self.transitions.push(StyleTransition {
                            property,
                            from: shown.clone(),
                            start: now,
                            duration: transition.duration,
                            delay: transition.delay,
                            timing: transition.timing,
                        });
                    }
                }
            }
        }
        let mut runs = Vec::new();
        for animation in base.animations.iter() {
            let existing = self
                .animations
                .iter()
                .position(|run| run.animation.name == animation.name);
            let run = match existing {
                Some(index) => {
                    let mut run = self.animations.remove(index);
                    let elapsed = (now - run.start) as f64 / MICROSECONDS_PER_SECOND;
                    run.paused_elapsed = match (animation.paused, run.paused_elapsed) {
                        (true, None) => Some(elapsed),
                        (false, Some(paused)) => {
                            run.start = now - (paused * MICROSECONDS_PER_SECOND) as i64;
                            None
                        }
                        (_, paused) => paused,
                    };
                    run.animation = animation.clone();
                    Some(run)
                }
                None => keyframes(&animation.name).map(|keyframes| StyleAnimationRun {
                    animation: animation.clone(),
                    keyframes,
                    start: now,
                    paused_elapsed: animation.paused.then_some(0.0),
                }),
            };
            runs.extend(run);
        }
        self.animations = runs;
        let mut shown = base.clone();
        let mut running = false;
        self.transitions
            .retain(|transition| match transition.progress(now) {
                Some(progress) => {
                    transition
                        .property
                        .interpolate(&transition.from, &base, progress, &mut shown);
                    running = true;
                    true
                }
                None => false,
            });
        for run in &self.animations {
            let (progress, active) = run.progress(now);
            if let Some(progress) = progress {
                let target = shown.clone();
                run.apply(progress, &target, &mut shown);
            }
            running |= active && run.paused_elapsed.is_none();
        }
        self.base = Some(base);
        self.shown = Some(shown.clone());
        self.running = running;
        (shown, running)
    }

    // Preserve the last base for a possible transition on the next state change.
    pub(crate) fn unchanged_static(&self, style: &CssComputedStyle) -> bool {
        self.transitions.is_empty()
            && self.animations.is_empty()
            && self.base.as_ref() == Some(style)
    }

    pub(crate) fn running(&self) -> bool {
        self.running
    }
}
