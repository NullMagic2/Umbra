//! Module: hex_toolkit::text_attributes
//! Purpose: Own text appearance values, font descriptions and priority-resolved styles.
//! Created: 2026-10-25
//! Architecture: TextTag supplies overrides; TextBuffer resolves tagged regions into these owned
//! values; font/language providers feed the Rust shaper and vector paint.
//! Provenance: GTK3.24.52 gtktextattributes.c/gtktextattributesprivate.h/gtktexttag.c, GTK authors,
//! LGPL-2.0-or-later; independently written safe Rust.
//! Error-underline geometry and font-description grammar follow Pango1.56.4 pangocairo-render and
//! fonts.c, Red Hat/Pango contributors, LGPL-2.0-or-later.

use crate::color::{GdkRgba, ProfiledColor, RgbProfile};
use crate::font::Font;
use crate::gdk_values::GdkColor;
use crate::text_layout::{
    ShapedTextLayout, ShapedTextLayoutOptions, ShapedTextWrapMode, TextLineAlignment,
};
use crate::text_run::{
    GlyphRasterOptions, MissingGlyphPolicy, TextShapeDirection, TextShapeFeature, TextShapingConfig,
};
use crate::vector_path::{FlattenOptions, PathBounds, PathPoint};
use crate::vector_render::VectorFill;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

pub const TEXT_FONT_SCALE: i32 = crate::text_run::TEXT_LAYOUT_UNITS;
const POINTS_PER_INCH: f64 = 72.0;
const ATTRIBUTE_SHAPING_FEATURE_LIMIT: usize = 32;
const FONT_WEIGHT_NORMAL: i32 = 400;
const DEFAULT_TAG_FONT_POINTS: i32 = 10;
const FONT_WEIGHT_THIN: i32 = 100;
const FONT_WEIGHT_EXTRA_LIGHT: i32 = 200;
const FONT_WEIGHT_LIGHT: i32 = 300;
const FONT_WEIGHT_SEMI_LIGHT: i32 = 350;
const FONT_WEIGHT_BOOK: i32 = 380;
const FONT_WEIGHT_MEDIUM: i32 = 500;
const FONT_WEIGHT_SEMI_BOLD: i32 = 600;
const FONT_WEIGHT_BOLD: i32 = 700;
const FONT_WEIGHT_EXTRA_BOLD: i32 = 800;
const FONT_WEIGHT_BLACK: i32 = 900;
const FONT_WEIGHT_EXTRA_BLACK: i32 = 1000;
const MAX_FONT_DESCRIPTION_POINTS: f64 = 1_000_000.0;
const FONT_SIZE_ROUNDING: f64 = 0.5;
const FONT_SIZE_DECIMAL_DIGITS: usize = 8;
const FONT_VARIATION_SIGNIFICANT_DIGITS: usize = 6;
const FONT_VARIATION_SCIENTIFIC_MINIMUM_EXPONENT: i32 = -4;
const FONT_HEX_DIGIT_BITS: i64 = 4;
const FONT_NUMBER_MINIMUM_GUARD_EXPONENTS: i64 = 2;
const FONT_FLOAT_MANTISSA_BITS: usize = 52;
const FONT_FLOAT_EXPONENT_BIAS: i64 = 1023;
const FONT_HEX_RADIX: u32 = 16;
pub(crate) const FONT_DESCRIPTION_PROPERTIES: [(TextAttributeKey, &str, &str); 6] = [
    (TextAttributeKey::Family, "family", "family-set"),
    (TextAttributeKey::Style, "style", "style-set"),
    (TextAttributeKey::Variant, "variant", "variant-set"),
    (TextAttributeKey::Weight, "weight", "weight-set"),
    (TextAttributeKey::Stretch, "stretch", "stretch-set"),
    (TextAttributeKey::Size, "size", "size-set"),
];
const FONT_DESCRIPTION_FIELDS: [TextAttributeKey; 9] = [
    TextAttributeKey::Family,
    TextAttributeKey::Style,
    TextAttributeKey::Variant,
    TextAttributeKey::Weight,
    TextAttributeKey::Stretch,
    TextAttributeKey::Size,
    TextAttributeKey::FontGravity,
    TextAttributeKey::FontVariations,
    TextAttributeKey::FontDescriptionFeatures,
];
pub(crate) const DOUBLE_UNDERLINE_SEPARATION: f64 = 2.0;
const ERROR_UNDERLINE_HEIGHT_SQUARES: f64 = 2.5;
pub(crate) const ERROR_UNDERLINE_THICKNESS_MULTIPLIER: f64 = 3.0;
const ERROR_UNDERLINE_PAIR_STEPS: usize = 2;
const ERROR_UNDERLINE_CENTER: f64 = 0.5;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextDirection {
    #[default]
    None,
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextJustification {
    #[default]
    Left,
    Right,
    Center,
    Fill,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextFontStyle {
    #[default]
    Normal,
    Oblique,
    Italic,
    Other(i32),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextFontVariant {
    #[default]
    Normal,
    SmallCaps,
    AllSmallCaps,
    PetiteCaps,
    AllPetiteCaps,
    Unicase,
    TitleCaps,
    Other(i32),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextFontStretch {
    UltraCondensed,
    ExtraCondensed,
    Condensed,
    SemiCondensed,
    #[default]
    Normal,
    SemiExpanded,
    Expanded,
    ExtraExpanded,
    UltraExpanded,
    Other(i32),
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextFontGravity {
    #[default]
    South,
    East,
    North,
    West,
    Auto,
    Other(i32),
}

macro_rules! font_enum_values {
    ($name:ident, $($variant:ident = $value:literal),+ $(,)?) => {
        impl $name {
            pub const fn from_raw(value: i32) -> Self {
                match value { $($value => Self::$variant,)+ other => Self::Other(other) }
            }

            pub const fn raw(self) -> i32 {
                match self { $(Self::$variant => $value,)+ Self::Other(value) => value }
            }
        }
    };
}

font_enum_values!(TextFontStyle, Normal = 0, Oblique = 1, Italic = 2);
font_enum_values!(
    TextFontVariant,
    Normal = 0,
    SmallCaps = 1,
    AllSmallCaps = 2,
    PetiteCaps = 3,
    AllPetiteCaps = 4,
    Unicase = 5,
    TitleCaps = 6
);

impl TextFontVariant {
    /// Pango 1.50's OpenType features for a caps variant (none for Normal or unknown values); a
    /// face lacking them keeps its glyphs, as Pango's small-caps synthesis is not reproduced.
    pub const fn opentype_features(self) -> Option<&'static str> {
        match self {
            Self::Normal | Self::Other(_) => None,
            Self::SmallCaps => Some("smcp=1"),
            Self::AllSmallCaps => Some("smcp=1,c2sc=1"),
            Self::PetiteCaps => Some("pcap=1"),
            Self::AllPetiteCaps => Some("pcap=1,c2pc=1"),
            Self::Unicase => Some("unic=1"),
            Self::TitleCaps => Some("titl=1"),
        }
    }
}

font_enum_values!(
    TextFontStretch,
    UltraCondensed = 0,
    ExtraCondensed = 1,
    Condensed = 2,
    SemiCondensed = 3,
    Normal = 4,
    SemiExpanded = 5,
    Expanded = 6,
    ExtraExpanded = 7,
    UltraExpanded = 8
);
font_enum_values!(
    TextFontGravity,
    South = 0,
    East = 1,
    North = 2,
    West = 3,
    Auto = 4
);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextUnderline {
    #[default]
    None,
    Single,
    Double,
    Low,
    Error,
    SingleLine,
    DoubleLine,
    ErrorLine,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextAttributeWrap {
    #[default]
    None,
    Character,
    Word,
    WordCharacter,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextFontDescription {
    pub family: Option<String>,
    pub style: TextFontStyle,
    pub variant: TextFontVariant,
    pub weight: i32,
    pub stretch: TextFontStretch,
    pub size: i32,
    pub absolute_size: bool,
    pub gravity: TextFontGravity,
    pub variations: Option<String>,
    pub features: Option<String>,
}

impl Default for TextFontDescription {
    fn default() -> Self {
        Self {
            family: None,
            style: TextFontStyle::Normal,
            variant: TextFontVariant::Normal,
            weight: FONT_WEIGHT_NORMAL,
            stretch: TextFontStretch::Normal,
            size: 0,
            absolute_size: false,
            gravity: TextFontGravity::South,
            variations: None,
            features: None,
        }
    }
}

impl TextFontDescription {
    // Font identity ignores set masks and ASCII case in family names; stored
    // property snapshots retain ordinary structural equality separately.
    pub fn same_font(&self, other: &Self) -> bool {
        let family_equal = match (&self.family, &other.family) {
            (None, None) => true,
            (Some(left), Some(right)) => left.eq_ignore_ascii_case(right),
            _ => false,
        };
        family_equal
            && self.style.raw() == other.style.raw()
            && self.variant.raw() == other.variant.raw()
            && self.weight == other.weight
            && self.stretch.raw() == other.stretch.raw()
            && self.size == other.size
            && self.absolute_size == other.absolute_size
            && self.gravity.raw() == other.gravity.raw()
            && self.variations == other.variations
            && self.features == other.features
    }
}

// A description's mask is independent of default field values. Raw suffixes are
// owned even when an external font provider cannot interpret an axis or feature.
#[derive(Clone, Debug, PartialEq)]
pub struct TextFontDescriptionValue {
    pub description: TextFontDescription,
    fields: BTreeSet<TextAttributeKey>,
}

impl TextFontDescriptionValue {
    pub fn new(
        mut description: TextFontDescription,
        fields: &[TextAttributeKey],
    ) -> Result<Self, TextAttributeError> {
        if fields
            .iter()
            .any(|field| !FONT_DESCRIPTION_FIELDS.contains(field))
        {
            return Err(TextAttributeError::InvalidValue);
        }
        string(&description.family)?;
        string(&description.variations)?;
        string(&description.features)?;
        if description.size < 0
            || description.weight < 0
            || description.style.raw() < 0
            || description.variant.raw() < 0
            || description.stretch.raw() < 0
            || description.gravity.raw() < 0
        {
            return Err(TextAttributeError::InvalidValue);
        }
        description.style = TextFontStyle::from_raw(description.style.raw());
        description.variant = TextFontVariant::from_raw(description.variant.raw());
        description.stretch = TextFontStretch::from_raw(description.stretch.raw());
        description.gravity = TextFontGravity::from_raw(description.gravity.raw());
        let defaults = TextFontDescription::default();
        let mut fields: BTreeSet<_> = fields.iter().copied().collect();
        for (field, absent) in [
            (TextAttributeKey::Family, description.family.is_none()),
            (
                TextAttributeKey::FontVariations,
                description.variations.is_none(),
            ),
            (
                TextAttributeKey::FontDescriptionFeatures,
                description.features.is_none(),
            ),
        ] {
            if absent {
                fields.remove(&field);
            }
        }
        let unset = |field| !fields.contains(&field);
        if unset(TextAttributeKey::Family) {
            description.family = None;
        }
        if unset(TextAttributeKey::FontVariations) {
            description.variations = None;
        }
        if unset(TextAttributeKey::FontDescriptionFeatures) {
            description.features = None;
        }
        for key in [
            TextAttributeKey::Style,
            TextAttributeKey::Variant,
            TextAttributeKey::Weight,
            TextAttributeKey::Stretch,
            TextAttributeKey::FontGravity,
        ] {
            if unset(key) {
                assign_font_field(&mut description, key, font_field_raw(&defaults, key));
            }
        }
        if unset(TextAttributeKey::Size) {
            description.size = defaults.size;
            description.absolute_size = defaults.absolute_size;
        }
        Ok(Self {
            description,
            fields,
        })
    }

    pub fn from_description(description: TextFontDescription) -> Result<Self, TextAttributeError> {
        Self::new(description, &FONT_DESCRIPTION_FIELDS)
    }

    pub fn fields(&self) -> impl Iterator<Item = TextAttributeKey> + '_ {
        self.fields.iter().copied()
    }

    pub fn is_set(&self, field: TextAttributeKey) -> bool {
        self.fields.contains(&field)
    }

    pub fn unset_fields(&mut self, fields: &[TextAttributeKey]) -> Result<(), TextAttributeError> {
        if fields
            .iter()
            .any(|field| !FONT_DESCRIPTION_FIELDS.contains(field))
        {
            return Err(TextAttributeError::InvalidValue);
        }
        let remaining: Vec<_> = self
            .fields()
            .filter(|field| !fields.contains(field))
            .collect();
        *self = Self::new(self.description.clone(), &remaining)?;
        Ok(())
    }

    pub fn merge(&mut self, other: &Self, replace_existing: bool) {
        for field in other.fields() {
            if replace_existing || !self.is_set(field) {
                copy_font_field(&mut self.description, &other.description, field);
                self.fields.insert(field);
            }
        }
    }

    pub fn from_string(text: &str) -> Result<Self, TextAttributeError> {
        if text.contains('\0') {
            return Err(TextAttributeError::InvalidValue);
        }
        let mut description = TextFontDescription::default();
        let mut fields = BTreeSet::from([
            TextAttributeKey::Style,
            TextAttributeKey::Variant,
            TextAttributeKey::Weight,
            TextAttributeKey::Stretch,
        ]);
        let mut remaining = font_trim_end(text);
        // The first suffix consumes commas; subsequent options stop at them,
        // preserving Pango's family delimiter and two-pass suffix behavior.
        for stop_at_comma in [false, true] {
            let Some((start, token)) = font_token(remaining, stop_at_comma) else {
                continue;
            };
            if let Some(value) = token
                .strip_prefix('@')
                .filter(|_| description.variations.is_none())
            {
                description.variations = Some(value.to_owned());
                fields.insert(TextAttributeKey::FontVariations);
            } else if let Some(value) = token
                .strip_prefix('#')
                .filter(|_| description.features.is_none())
            {
                description.features = Some(value.to_owned());
                fields.insert(TextAttributeKey::FontDescriptionFeatures);
            } else {
                continue;
            }
            remaining = font_trim_end(&remaining[..start]);
        }
        if let Some((start, token)) = last_font_token(remaining) {
            if let Some((size, absolute)) = font_description_size(token) {
                description.size = size;
                description.absolute_size = absolute;
                fields.insert(TextAttributeKey::Size);
                remaining = font_trim_end(&remaining[..start]);
            }
        }
        while let Some((start, token)) = last_font_token(remaining) {
            if !apply_font_option(token, &mut description, &mut fields)? {
                break;
            }
            remaining = font_trim_end(&remaining[..start]);
        }
        let family = font_trim_end(remaining)
            .strip_suffix(',')
            .unwrap_or(font_trim_end(remaining));
        let family = family.trim_matches(ascii_space);
        if !family.is_empty() {
            description.family = Some(
                family
                    .split(',')
                    .map(|part| part.trim_matches(ascii_space))
                    .collect::<Vec<_>>()
                    .join(","),
            );
            fields.insert(TextAttributeKey::Family);
        }
        Self::new(description, &fields.into_iter().collect::<Vec<_>>())
    }

    pub fn to_description_string(&self) -> String {
        let mut pieces = Vec::new();
        if let Some(family) = self
            .description
            .family
            .as_ref()
            .filter(|family| self.is_set(TextAttributeKey::Family) && !family.is_empty())
        {
            let ambiguous = last_font_token(family).is_some_and(|(_, token)| {
                let mut probe = TextFontDescription::default();
                let mut fields = BTreeSet::new();
                apply_font_option(token, &mut probe, &mut fields).unwrap_or(false)
                    || (self.description.style == TextFontStyle::Normal
                        && self.description.variant == TextFontVariant::Normal
                        && self.description.weight == FONT_WEIGHT_NORMAL
                        && self.description.stretch == TextFontStretch::Normal
                        && !self.is_set(TextAttributeKey::FontGravity)
                        && !self.is_set(TextAttributeKey::Size)
                        && font_description_size(token).is_some())
            });
            pieces.push(if ambiguous {
                format!("{family},")
            } else {
                family.clone()
            });
        }
        for key in [
            TextAttributeKey::Weight,
            TextAttributeKey::Style,
            TextAttributeKey::Stretch,
            TextAttributeKey::Variant,
            TextAttributeKey::FontGravity,
        ] {
            if key == TextAttributeKey::FontGravity && !self.is_set(key) {
                continue;
            }
            let value = font_field_raw(&self.description, key);
            let (name, names) = font_field_names(key);
            if let Some((_, word)) = names.iter().find(|(known, _)| *known == value) {
                if !word.is_empty() {
                    pieces.push((*word).to_owned());
                }
            } else {
                pieces.push(format!("{name}={value}"));
            }
        }
        if pieces.is_empty() {
            pieces.push("Normal".to_owned());
        }
        if self.is_set(TextAttributeKey::Size) {
            pieces.push(format!(
                "{}{}",
                font_size_string(self.description.size),
                if self.description.absolute_size {
                    "px"
                } else {
                    ""
                }
            ));
        }
        for (key, prefix, suffix) in [
            (
                TextAttributeKey::FontVariations,
                '@',
                &self.description.variations,
            ),
            (
                TextAttributeKey::FontDescriptionFeatures,
                '#',
                &self.description.features,
            ),
        ] {
            if let Some(suffix) = suffix
                .as_ref()
                .filter(|suffix| self.is_set(key) && !suffix.is_empty())
            {
                pieces.push(format!("{prefix}{}", font_description_suffix(suffix, key)));
            }
        }
        pieces.join(" ")
    }
}

fn font_trim_end(text: &str) -> &str {
    text.trim_end_matches(ascii_space)
}

fn ascii_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}')
}

fn last_font_token(text: &str) -> Option<(usize, &str)> {
    font_token(text, true)
}

fn font_token(text: &str, stop_at_comma: bool) -> Option<(usize, &str)> {
    let text = font_trim_end(text);
    let start = text
        .bytes()
        .rposition(|byte| {
            byte.is_ascii_whitespace() || byte == b'\x0b' || (stop_at_comma && byte == b',')
        })
        .map_or(0, |index| index + 1);
    (start < text.len()).then_some((start, &text[start..]))
}

fn font_description_size(token: &str) -> Option<(i32, bool)> {
    let (number, absolute) = token
        .strip_suffix("px")
        .map_or((token, false), |value| (value, true));
    let value = font_description_number(number)?;
    if !value.is_finite() || !(0.0..=MAX_FONT_DESCRIPTION_POINTS).contains(&value) {
        return None;
    }
    Some((
        (value * f64::from(TEXT_FONT_SCALE) + FONT_SIZE_ROUNDING).floor() as i32,
        absolute,
    ))
}

fn font_description_number(number: &str) -> Option<f64> {
    font_setting_number(
        number,
        -i64::from(TEXT_FONT_SCALE.ilog2()) - FONT_NUMBER_MINIMUM_GUARD_EXPONENTS,
        i64::from((MAX_FONT_DESCRIPTION_POINTS as u32).ilog2()),
    )
}

fn font_setting_number(number: &str, minimum_exponent: i64, maximum_exponent: i64) -> Option<f64> {
    let (negative, magnitude) = number.strip_prefix('-').map_or_else(
        || (false, number.strip_prefix('+').unwrap_or(number)),
        |number| (true, number),
    );
    let Some(hex) = magnitude
        .strip_prefix("0x")
        .or_else(|| magnitude.strip_prefix("0X"))
    else {
        return number.parse::<f64>().ok();
    };
    let (digits, exponent) =
        if let Some(index) = hex.find(|character| matches!(character, 'p' | 'P')) {
            let exponent = &hex[index + 1..];
            let unsigned = exponent
                .strip_prefix('+')
                .or_else(|| exponent.strip_prefix('-'))
                .unwrap_or(exponent);
            if unsigned.is_empty() || !unsigned.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let exponent = exponent.parse::<i64>().unwrap_or_else(|_| {
                if exponent.starts_with('-') {
                    i64::MIN
                } else {
                    i64::MAX
                }
            });
            (&hex[..index], exponent)
        } else {
            (hex, 0)
        };
    let fraction_digits = digits.find('.').map_or(0, |index| digits.len() - index - 1);
    if digits.is_empty()
        || digits.bytes().filter(|byte| *byte == b'.').count() > 1
        || !digits
            .bytes()
            .all(|byte| byte == b'.' || byte.is_ascii_hexdigit())
        || !digits.bytes().any(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let mut nibbles = digits.bytes().filter(|byte| *byte != b'.').map(|byte| {
        char::from(byte)
            .to_digit(FONT_HEX_RADIX)
            .expect("hex digit")
    });
    let first = nibbles.by_ref().find(|digit| *digit != 0);
    let Some(first) = first else {
        return Some(if negative { -0.0 } else { 0.0 });
    };
    let leading_bit = u32::BITS - first.leading_zeros() - 1;
    let mut binary_exponent = exponent.saturating_add(
        (nibbles.clone().count() as i64 - fraction_digits as i64) * FONT_HEX_DIGIT_BITS
            + i64::from(leading_bit),
    );
    // Each caller retains the low exponent that can round across its minimum
    // unit; more extreme values cannot survive that caller's output conversion.
    if binary_exponent < minimum_exponent {
        return Some(if negative { -0.0 } else { 0.0 });
    }
    if binary_exponent > maximum_exponent {
        return Some(if negative {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        });
    }
    let first_bits = (0..=leading_bit).rev().map(|bit| (first >> bit) & 1);
    let tail_bits = nibbles.flat_map(|digit| {
        (0..FONT_HEX_DIGIT_BITS as u32)
            .rev()
            .map(move |bit| (digit >> bit) & 1)
    });
    let mut bits = first_bits.chain(tail_bits);
    let mut significand = 0u64;
    for _ in 0..=FONT_FLOAT_MANTISSA_BITS {
        significand = (significand << 1) | u64::from(bits.next().unwrap_or(0));
    }
    let guard = bits.next().unwrap_or(0) != 0;
    let sticky = bits.any(|bit| bit != 0);
    if guard && (sticky || significand & 1 != 0) {
        significand += 1;
    }
    if significand >> (FONT_FLOAT_MANTISSA_BITS + 1) != 0 {
        significand >>= 1;
        binary_exponent += 1;
    }
    let mantissa_mask = (1u64 << FONT_FLOAT_MANTISSA_BITS) - 1;
    let sign = u64::from(negative) << (u64::BITS - 1);
    let exponent = (binary_exponent + FONT_FLOAT_EXPONENT_BIAS) as u64;
    Some(f64::from_bits(
        sign | exponent << FONT_FLOAT_MANTISSA_BITS | significand & mantissa_mask,
    ))
}

fn font_size_string(size: i32) -> String {
    let value = f64::from(size) / f64::from(TEXT_FONT_SCALE);
    let epsilon = FONT_SIZE_ROUNDING / f64::from(TEXT_FONT_SCALE);
    let lower = value - epsilon;
    let upper = value + epsilon;
    if lower.floor() != upper.floor() {
        return value.round().to_string();
    }
    let lower = format!("{lower:.FONT_SIZE_DECIMAL_DIGITS$}");
    let upper = format!("{upper:.FONT_SIZE_DECIMAL_DIGITS$}");
    let decimal = lower.find('.').expect("fixed decimal format");
    let first_difference = lower
        .bytes()
        .zip(upper.bytes())
        .position(|(a, b)| a != b)
        .unwrap_or(lower.len());
    let precision = first_difference.saturating_sub(decimal);
    format!("{value:.precision$}")
}

fn font_name_matches(canonical: &str, word: &str) -> bool {
    let mut word = word.bytes().peekable();
    for byte in canonical.bytes() {
        if byte == b'-' && word.peek() != Some(&byte) {
            continue;
        }
        if word
            .next()
            .is_none_or(|other| !byte.eq_ignore_ascii_case(&other))
        {
            return false;
        }
    }
    word.next().is_none()
}

fn font_field_names(key: TextAttributeKey) -> (&'static str, &'static [(i32, &'static str)]) {
    match key {
        TextAttributeKey::Weight => (
            "weight",
            &[
                (FONT_WEIGHT_NORMAL, ""),
                (FONT_WEIGHT_THIN, "Thin"),
                (FONT_WEIGHT_EXTRA_LIGHT, "Ultra-Light"),
                (FONT_WEIGHT_EXTRA_LIGHT, "Extra-Light"),
                (FONT_WEIGHT_LIGHT, "Light"),
                (FONT_WEIGHT_SEMI_LIGHT, "Semi-Light"),
                (FONT_WEIGHT_SEMI_LIGHT, "Demi-Light"),
                (FONT_WEIGHT_BOOK, "Book"),
                (FONT_WEIGHT_NORMAL, "Regular"),
                (FONT_WEIGHT_MEDIUM, "Medium"),
                (FONT_WEIGHT_SEMI_BOLD, "Semi-Bold"),
                (FONT_WEIGHT_SEMI_BOLD, "Demi-Bold"),
                (FONT_WEIGHT_BOLD, "Bold"),
                (FONT_WEIGHT_EXTRA_BOLD, "Ultra-Bold"),
                (FONT_WEIGHT_EXTRA_BOLD, "Extra-Bold"),
                (FONT_WEIGHT_BLACK, "Heavy"),
                (FONT_WEIGHT_BLACK, "Black"),
                (FONT_WEIGHT_EXTRA_BLACK, "Ultra-Heavy"),
                (FONT_WEIGHT_EXTRA_BLACK, "Extra-Heavy"),
                (FONT_WEIGHT_EXTRA_BLACK, "Ultra-Black"),
                (FONT_WEIGHT_EXTRA_BLACK, "Extra-Black"),
            ],
        ),
        TextAttributeKey::Style => (
            "style",
            const {
                &[
                    (TextFontStyle::Normal.raw(), ""),
                    (TextFontStyle::Normal.raw(), "Roman"),
                    (TextFontStyle::Oblique.raw(), "Oblique"),
                    (TextFontStyle::Italic.raw(), "Italic"),
                ]
            },
        ),
        TextAttributeKey::Variant => (
            "variant",
            const {
                &[
                    (TextFontVariant::Normal.raw(), ""),
                    (TextFontVariant::SmallCaps.raw(), "Small-Caps"),
                    (TextFontVariant::AllSmallCaps.raw(), "All-Small-Caps"),
                    (TextFontVariant::PetiteCaps.raw(), "Petite-Caps"),
                    (TextFontVariant::AllPetiteCaps.raw(), "All-Petite-Caps"),
                    (TextFontVariant::Unicase.raw(), "Unicase"),
                    (TextFontVariant::TitleCaps.raw(), "Title-Caps"),
                ]
            },
        ),
        TextAttributeKey::Stretch => (
            "stretch",
            const {
                &[
                    (TextFontStretch::Normal.raw(), ""),
                    (TextFontStretch::UltraCondensed.raw(), "Ultra-Condensed"),
                    (TextFontStretch::ExtraCondensed.raw(), "Extra-Condensed"),
                    (TextFontStretch::Condensed.raw(), "Condensed"),
                    (TextFontStretch::SemiCondensed.raw(), "Semi-Condensed"),
                    (TextFontStretch::SemiExpanded.raw(), "Semi-Expanded"),
                    (TextFontStretch::Expanded.raw(), "Expanded"),
                    (TextFontStretch::ExtraExpanded.raw(), "Extra-Expanded"),
                    (TextFontStretch::UltraExpanded.raw(), "Ultra-Expanded"),
                ]
            },
        ),
        TextAttributeKey::FontGravity => (
            "gravity",
            const {
                &[
                    (TextFontGravity::South.raw(), "Not-Rotated"),
                    (TextFontGravity::South.raw(), "South"),
                    (TextFontGravity::North.raw(), "Upside-Down"),
                    (TextFontGravity::North.raw(), "North"),
                    (TextFontGravity::East.raw(), "Rotated-Left"),
                    (TextFontGravity::East.raw(), "East"),
                    (TextFontGravity::West.raw(), "Rotated-Right"),
                    (TextFontGravity::West.raw(), "West"),
                ]
            },
        ),
        _ => unreachable!("font description enum field"),
    }
}

fn font_field_raw(font: &TextFontDescription, key: TextAttributeKey) -> i32 {
    match key {
        TextAttributeKey::Weight => font.weight,
        TextAttributeKey::Style => font.style.raw(),
        TextAttributeKey::Variant => font.variant.raw(),
        TextAttributeKey::Stretch => font.stretch.raw(),
        TextAttributeKey::FontGravity => font.gravity.raw(),
        _ => unreachable!("font description enum field"),
    }
}

fn font_field_value(key: TextAttributeKey, token: &str, bare_numeric: bool) -> Option<i32> {
    let (name, names) = font_field_names(key);
    let prefix = if bare_numeric {
        None
    } else {
        token
            .strip_prefix(name)
            .and_then(|rest| rest.strip_prefix('='))
    };
    let word = prefix.unwrap_or(token);
    if bare_numeric && font_name_matches("Normal", word) {
        return Some(font_field_raw(&TextFontDescription::default(), key));
    }
    if let Some((value, _)) = names
        .iter()
        .find(|(_, known)| !known.is_empty() && font_name_matches(known, word))
    {
        return Some(*value);
    }
    if prefix.is_some() || bare_numeric {
        word.trim_start_matches(ascii_space)
            .parse::<i32>()
            .ok()
            .filter(|value| *value >= 0)
    } else {
        None
    }
}

fn apply_font_option(
    token: &str,
    font: &mut TextFontDescription,
    fields: &mut BTreeSet<TextAttributeKey>,
) -> Result<bool, TextAttributeError> {
    if font_name_matches("Normal", token) {
        return Ok(true);
    }
    for key in [
        TextAttributeKey::Weight,
        TextAttributeKey::Style,
        TextAttributeKey::Stretch,
        TextAttributeKey::Variant,
        TextAttributeKey::FontGravity,
    ] {
        let Some(value) = font_field_value(key, token, false) else {
            continue;
        };
        assign_font_field(font, key, value);
        fields.insert(key);
        return Ok(true);
    }
    Ok(false)
}

fn copy_font_field(
    target: &mut TextFontDescription,
    source: &TextFontDescription,
    key: TextAttributeKey,
) {
    match key {
        TextAttributeKey::Family => target.family = source.family.clone(),
        TextAttributeKey::Size => {
            target.size = source.size;
            target.absolute_size = source.absolute_size;
        }
        TextAttributeKey::FontVariations => target.variations = source.variations.clone(),
        TextAttributeKey::FontDescriptionFeatures => target.features = source.features.clone(),
        _ => assign_font_field(target, key, font_field_raw(source, key)),
    }
}

fn assign_font_field(font: &mut TextFontDescription, key: TextAttributeKey, value: i32) {
    match key {
        TextAttributeKey::Weight => font.weight = value,
        TextAttributeKey::Style => font.style = TextFontStyle::from_raw(value),
        TextAttributeKey::Variant => font.variant = TextFontVariant::from_raw(value),
        TextAttributeKey::Stretch => font.stretch = TextFontStretch::from_raw(value),
        TextAttributeKey::FontGravity => font.gravity = TextFontGravity::from_raw(value),
        _ => unreachable!("font description enum field"),
    }
}

fn font_description_suffix(text: &str, key: TextAttributeKey) -> String {
    if !text.contains(' ') {
        return text.to_owned();
    }
    let mut result = String::new();
    for (index, item) in text.split(',').enumerate() {
        let word = if key == TextAttributeKey::FontVariations {
            font_variation(item).map(|(tag, value)| {
                format!(
                    "{}={}",
                    String::from_utf8_lossy(&tag).trim_end_matches(' '),
                    font_variation_string(value)
                )
            })
        } else {
            font_feature_setting(item).map(|feature| {
                let tag = String::from_utf8_lossy(&feature.tag)
                    .trim_end_matches(' ')
                    .to_owned();
                let mut word = if feature.value == 0 {
                    format!("-{tag}")
                } else {
                    tag
                };
                if feature.start != harfrust::Feature::GLOBAL_START
                    || feature.end != harfrust::Feature::GLOBAL_END
                {
                    word.push('[');
                    if feature.start != harfrust::Feature::GLOBAL_START {
                        word.push_str(&feature.start.to_string());
                    }
                    if feature.end != feature.start.wrapping_add(1) {
                        word.push(':');
                        if feature.end != harfrust::Feature::GLOBAL_END {
                            word.push_str(&feature.end.to_string());
                        }
                    }
                    word.push(']');
                }
                if feature.value > 1 {
                    word.push_str(&format!("={}", feature.value));
                }
                word
            })
        };
        if let Some(word) = word {
            if index > 0 {
                result.push(',');
            }
            result.push_str(&word);
        }
    }
    result
}

fn font_variation(item: &str) -> Option<([u8; 4], f32)> {
    let mut parser = AttributeFeatureParser {
        input: item.as_bytes(),
        position: 0,
    };
    let tag = parser.tag()?;
    parser.consume(b'=');
    let number = item.get(parser.position..)?.trim_matches(ascii_space);
    let value = font_setting_number(
        number,
        i64::from(f32::MIN_EXP)
            - i64::from(f32::MANTISSA_DIGITS)
            - FONT_NUMBER_MINIMUM_GUARD_EXPONENTS,
        i64::from(f32::MAX_EXP),
    )? as f32;
    Some((tag, value))
}

fn font_variation_string(value: f32) -> String {
    if value.is_nan() {
        return if value.is_sign_negative() {
            "-nan"
        } else {
            "nan"
        }
        .to_owned();
    }
    if value.is_infinite() {
        return if value.is_sign_negative() {
            "-inf"
        } else {
            "inf"
        }
        .to_owned();
    }
    let precision = FONT_VARIATION_SIGNIFICANT_DIGITS - 1;
    let scientific = format!("{value:.precision$e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("scientific format");
    let exponent = exponent.parse::<i32>().expect("scientific exponent");
    if exponent < FONT_VARIATION_SCIENTIFIC_MINIMUM_EXPONENT
        || exponent >= FONT_VARIATION_SIGNIFICANT_DIGITS as i32
    {
        let mantissa = mantissa.trim_end_matches('0').trim_end_matches('.');
        return format!(
            "{mantissa}e{}{exponent:02}",
            if exponent < 0 { "-" } else { "+" },
            exponent = exponent.unsigned_abs()
        );
    }
    let precision = (FONT_VARIATION_SIGNIFICANT_DIGITS as i32 - exponent - 1).max(0) as usize;
    let fixed = format!("{value:.precision$}");
    if fixed.contains('.') {
        fixed.trim_end_matches('0').trim_end_matches('.').to_owned()
    } else {
        fixed
    }
}

pub(crate) fn parse_font_property(
    name: &str,
    value: &str,
) -> Result<TextTagValue, TextAttributeError> {
    let key = match name {
        "style" => TextAttributeKey::Style,
        "variant" => TextAttributeKey::Variant,
        "weight" => TextAttributeKey::Weight,
        "stretch" => TextAttributeKey::Stretch,
        _ => return Err(TextAttributeError::UnknownProperty(name.to_owned())),
    };
    let value = font_field_value(key, value, true).ok_or(TextAttributeError::InvalidValue)?;
    let mut font = TextFontDescription::default();
    assign_font_field(&mut font, key, value);
    Ok(match key {
        TextAttributeKey::Style => TextTagValue::Style(font.style),
        TextAttributeKey::Variant => TextTagValue::Variant(font.variant),
        TextAttributeKey::Weight => TextTagValue::I32(font.weight),
        TextAttributeKey::Stretch => TextTagValue::Stretch(font.stretch),
        _ => unreachable!(),
    })
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TextTabAlignment {
    #[default]
    Left,
    Right,
    Center,
    Decimal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TextTabStop {
    pub position: i32,
    pub alignment: TextTabAlignment,
    pub decimal: Option<char>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct TextTabDetail {
    pub(crate) alignment: TextTabAlignment,
    pub(crate) decimal: Option<char>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextTabArray {
    pub positions_in_pixels: bool,
    pub positions: Vec<i32>,
    details: Vec<TextTabDetail>,
}

impl TextTabArray {
    pub fn new(positions_in_pixels: bool, positions: &[i32]) -> Result<Self, TextAttributeError> {
        if positions.iter().any(|position| *position < 0) {
            return Err(TextAttributeError::InvalidValue);
        }
        Ok(Self {
            positions_in_pixels,
            positions: positions.to_vec(),
            details: Vec::new(),
        })
    }

    pub fn from_stops(
        positions_in_pixels: bool,
        stops: &[TextTabStop],
    ) -> Result<Self, TextAttributeError> {
        let mut positions = Vec::with_capacity(stops.len());
        let mut details = Vec::with_capacity(stops.len());
        for stop in stops {
            if stop.position < 0 {
                return Err(TextAttributeError::InvalidValue);
            }
            positions.push(stop.position);
            details.push(TextTabDetail {
                alignment: stop.alignment,
                decimal: stop.decimal.filter(|decimal| *decimal != '\0'),
            });
        }
        while details.last() == Some(&TextTabDetail::default()) {
            details.pop();
        }
        Ok(Self {
            positions_in_pixels,
            positions,
            details,
        })
    }

    pub fn stop(&self, index: usize) -> Option<TextTabStop> {
        let detail = self.detail(index);
        Some(TextTabStop {
            position: *self.positions.get(index)?,
            alignment: detail.alignment,
            decimal: detail.decimal,
        })
    }

    pub(crate) fn detail(&self, index: usize) -> TextTabDetail {
        self.details.get(index).copied().unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextAttributesValues {
    pub foreground: Option<ProfiledColor>,
    pub foreground_gdk: GdkColor,
    pub background: Option<ProfiledColor>,
    pub background_gdk: GdkColor,
    pub paragraph_background: Option<ProfiledColor>,
    pub underline_color: Option<ProfiledColor>,
    pub strikethrough_color: Option<ProfiledColor>,
    pub draw_background: bool,
    pub font: Option<TextFontDescription>,
    pub font_scale: f64,
    pub justification: TextJustification,
    pub direction: TextDirection,
    pub left_margin: i32,
    pub right_margin: i32,
    pub indent: i32,
    pub rise: i32,
    pub pixels_above_lines: i32,
    pub pixels_below_lines: i32,
    pub pixels_inside_wrap: i32,
    pub tabs: Option<TextTabArray>,
    pub wrap_mode: TextAttributeWrap,
    pub underline: TextUnderline,
    pub strikethrough: bool,
    pub invisible: bool,
    pub editable: bool,
    pub background_full_height: bool,
    pub language: Option<String>,
    pub fallback: bool,
    pub letter_spacing: i32,
    pub letter_spacing_active: bool,
    pub font_features: Option<String>,
}

impl Default for TextAttributesValues {
    fn default() -> Self {
        Self {
            foreground: None,
            foreground_gdk: GdkColor::default(),
            background: None,
            background_gdk: GdkColor::default(),
            paragraph_background: None,
            underline_color: None,
            strikethrough_color: None,
            draw_background: false,
            font: None,
            font_scale: 1.0,
            justification: TextJustification::Left,
            direction: TextDirection::None,
            left_margin: 0,
            right_margin: 0,
            indent: 0,
            rise: 0,
            pixels_above_lines: 0,
            pixels_below_lines: 0,
            pixels_inside_wrap: 0,
            tabs: None,
            wrap_mode: TextAttributeWrap::None,
            underline: TextUnderline::None,
            strikethrough: false,
            invisible: false,
            editable: true,
            background_full_height: false,
            language: None,
            fallback: true,
            letter_spacing: 0,
            letter_spacing_active: false,
            font_features: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TextAttributeError {
    InvalidValue,
    UnknownProperty(String),
    ReadOnlyProperty,
    WriteOnlyProperty,
    Arithmetic,
    Unsupported(&'static str),
    Provider(String),
    Shape(String),
}

impl std::fmt::Display for TextAttributeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text attributes rejected: {self:?}")
    }
}

impl std::error::Error for TextAttributeError {}

// Clone aliases the same mutable attributes (an extra native ref); copy duplicates all owned
// values. New attributes capture the same language policy as word analysis.
#[derive(Clone, Debug)]
pub struct TextAttributes(Rc<RefCell<TextAttributesValues>>);

impl Default for TextAttributes {
    fn default() -> Self {
        Self::new()
    }
}

impl TextAttributes {
    // Ordinary construction captures the startup language, falling back to the C language when
    // the policy is invalid. new_with_defaults refuses an invalid policy instead.
    pub fn new() -> Self {
        let defaults = crate::text_boundaries::TextWordDefaults::default();
        let language = defaults
            .language()
            .unwrap_or(crate::text_boundaries::DEFAULT_TEXT_LANGUAGE);
        let mut values = TextAttributesValues::default();
        values.language = Some(language.to_owned());
        Self::from_values(values)
    }

    pub fn new_with_defaults(
        defaults: &crate::text_boundaries::TextWordDefaults,
    ) -> Result<Self, crate::text_boundaries::CursorBoundaryError> {
        let mut values = TextAttributesValues::default();
        values.language = Some(defaults.language()?.to_owned());
        Ok(Self::from_values(values))
    }

    pub fn new_with_language(language: &str) -> Result<Self, TextAttributeError> {
        let mut values = TextAttributesValues::default();
        values.language = Some(canonical_language(language)?);
        Ok(Self::from_values(values))
    }

    pub fn from_values(values: TextAttributesValues) -> Self {
        Self(Rc::new(RefCell::new(values)))
    }

    pub fn values(&self) -> TextAttributesValues {
        self.0.borrow().clone()
    }

    pub fn replace_values(&self, values: TextAttributesValues) {
        self.0.replace(values);
    }

    pub fn copy(&self) -> Self {
        Self::from_values(self.values())
    }

    pub fn copy_values(&self, destination: &Self) {
        if !Rc::ptr_eq(&self.0, &destination.0) {
            destination.replace_values(self.values());
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum TextAttributeKey {
    Foreground,
    Background,
    ParagraphBackground,
    UnderlineColor,
    StrikethroughColor,
    Family,
    Style,
    Variant,
    Weight,
    Stretch,
    Size,
    FontGravity,
    FontVariations,
    FontDescriptionFeatures,
    Scale,
    Justification,
    LeftMargin,
    RightMargin,
    Indent,
    Rise,
    PixelsAboveLines,
    PixelsBelowLines,
    PixelsInsideWrap,
    Tabs,
    WrapMode,
    Underline,
    Strikethrough,
    Invisible,
    Editable,
    BackgroundFullHeight,
    Language,
    Fallback,
    LetterSpacing,
    FontFeatures,
}

#[derive(Clone, Debug, PartialEq)]
pub enum TextTagValue {
    Bool(bool),
    I32(i32),
    F64(f64),
    Text(Option<String>),
    Rgba(Option<GdkRgba>),
    Color(Option<GdkColor>),
    Font(Option<TextFontDescription>),
    FontDescription(Option<TextFontDescriptionValue>),
    Tabs(Option<TextTabArray>),
    Direction(TextDirection),
    Justification(TextJustification),
    Style(TextFontStyle),
    Variant(TextFontVariant),
    Stretch(TextFontStretch),
    Underline(TextUnderline),
    Wrap(TextAttributeWrap),
}

// Named boxed colors are authoritative; getters keep raw doubles (including NaN); resolution
// converts only winning colors and rejects NaN paint. Equality includes raw bits.
#[derive(Clone, Debug, Default)]
pub struct TextTagStyle {
    pub values: TextAttributesValues,
    pub accumulative_margin: bool,
    set: BTreeSet<TextAttributeKey>,
    rgba: BTreeMap<TextAttributeKey, GdkRgba>,
}

impl PartialEq for TextTagStyle {
    fn eq(&self, other: &Self) -> bool {
        let bits = |value: &GdkRgba| {
            [
                value.red.to_bits(),
                value.green.to_bits(),
                value.blue.to_bits(),
                value.alpha.to_bits(),
            ]
        };
        self.values == other.values
            && self.accumulative_margin == other.accumulative_margin
            && self.set == other.set
            && self.rgba.len() == other.rgba.len()
            && self.rgba.iter().all(|(key, value)| {
                other
                    .rgba
                    .get(key)
                    .is_some_and(|other| bits(value) == bits(other))
            })
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TextColorStorage {
    Tag,
    Markup,
}

const PROPERTY_KEYS: [(&str, TextAttributeKey); 31] = [
    ("foreground", TextAttributeKey::Foreground),
    ("background", TextAttributeKey::Background),
    (
        "paragraph-background",
        TextAttributeKey::ParagraphBackground,
    ),
    ("underline-rgba", TextAttributeKey::UnderlineColor),
    ("strikethrough-rgba", TextAttributeKey::StrikethroughColor),
    ("family", TextAttributeKey::Family),
    ("style", TextAttributeKey::Style),
    ("variant", TextAttributeKey::Variant),
    ("weight", TextAttributeKey::Weight),
    ("stretch", TextAttributeKey::Stretch),
    ("size", TextAttributeKey::Size),
    ("scale", TextAttributeKey::Scale),
    ("justification", TextAttributeKey::Justification),
    ("left-margin", TextAttributeKey::LeftMargin),
    ("right-margin", TextAttributeKey::RightMargin),
    ("indent", TextAttributeKey::Indent),
    ("rise", TextAttributeKey::Rise),
    ("pixels-above-lines", TextAttributeKey::PixelsAboveLines),
    ("pixels-below-lines", TextAttributeKey::PixelsBelowLines),
    ("pixels-inside-wrap", TextAttributeKey::PixelsInsideWrap),
    ("tabs", TextAttributeKey::Tabs),
    ("wrap-mode", TextAttributeKey::WrapMode),
    ("underline", TextAttributeKey::Underline),
    ("strikethrough", TextAttributeKey::Strikethrough),
    ("invisible", TextAttributeKey::Invisible),
    ("editable", TextAttributeKey::Editable),
    (
        "background-full-height",
        TextAttributeKey::BackgroundFullHeight,
    ),
    ("language", TextAttributeKey::Language),
    ("fallback", TextAttributeKey::Fallback),
    ("letter-spacing", TextAttributeKey::LetterSpacing),
    ("font-features", TextAttributeKey::FontFeatures),
];

fn key(name: &str) -> Option<TextAttributeKey> {
    PROPERTY_KEYS
        .iter()
        .find(|(known, _)| *known == name)
        .map(|(_, key)| *key)
}

fn property_name(key: TextAttributeKey) -> &'static str {
    PROPERTY_KEYS
        .iter()
        .find(|(_, known)| *known == key)
        .map_or("", |(name, _)| name)
}

// Maps a writable color property to its key when the value has that property's type; the
// underline and strikethrough colors exist only as rgba properties.
fn color_key(name: &str, value: &TextTagValue) -> Option<TextAttributeKey> {
    let (base, typed) = match (name.strip_suffix("-rgba"), name.strip_suffix("-gdk")) {
        (Some(base), _) => (base, matches!(value, TextTagValue::Rgba(_))),
        (_, Some(base)) => (base, matches!(value, TextTagValue::Color(_))),
        _ => (name, matches!(value, TextTagValue::Text(_))),
    };
    let key = match (base, name) {
        (_, "underline-rgba") => TextAttributeKey::UnderlineColor,
        (_, "strikethrough-rgba") => TextAttributeKey::StrikethroughColor,
        ("foreground", _) => TextAttributeKey::Foreground,
        ("background", _) => TextAttributeKey::Background,
        ("paragraph-background", _) => TextAttributeKey::ParagraphBackground,
        _ => return None,
    };
    typed.then_some(key)
}

fn color(value: &TextTagValue) -> Result<Option<GdkRgba>, TextAttributeError> {
    let rgba = match value {
        TextTagValue::Rgba(value) => *value,
        TextTagValue::Color(value) => value.map(|value| {
            GdkRgba::new(
                f64::from(value.red) / f64::from(u16::MAX),
                f64::from(value.green) / f64::from(u16::MAX),
                f64::from(value.blue) / f64::from(u16::MAX),
                1.0,
            )
        }),
        TextTagValue::Text(value) => value
            .as_deref()
            .map(GdkRgba::parse)
            .transpose()
            .map_err(|_| TextAttributeError::InvalidValue)?,
        _ => return Err(TextAttributeError::InvalidValue),
    };
    Ok(rgba)
}

// Boxed tag values retain raw channels. Painting clamps range overflow, including
// infinities; NaN has no supported raster representation and never becomes fallback.
fn paint_color(value: GdkRgba) -> Result<ProfiledColor, TextAttributeError> {
    if [value.red, value.green, value.blue, value.alpha]
        .iter()
        .any(|v| v.is_nan())
    {
        return Err(TextAttributeError::Unsupported("NaN text paint color"));
    }
    GdkRgba::new(
        value.red.clamp(0.0, 1.0),
        value.green.clamp(0.0, 1.0),
        value.blue.clamp(0.0, 1.0),
        value.alpha.clamp(0.0, 1.0),
    )
    .to_profiled(RgbProfile::Srgb)
    .map_err(|_| TextAttributeError::InvalidValue)
}

fn rgba_old_color(value: GdkRgba) -> Result<GdkColor, TextAttributeError> {
    if [value.red, value.green, value.blue]
        .iter()
        .any(|value| value.is_nan())
    {
        return Err(TextAttributeError::Unsupported(
            "NaN legacy text color projection",
        ));
    }
    Ok(GdkColor {
        pixel: 0,
        red: (value.red.clamp(0.0, 1.0) * f64::from(u16::MAX)) as u16,
        green: (value.green.clamp(0.0, 1.0) * f64::from(u16::MAX)) as u16,
        blue: (value.blue.clamp(0.0, 1.0) * f64::from(u16::MAX)) as u16,
    })
}

fn opaque_decoration_black() -> ProfiledColor {
    ProfiledColor::from_pixel(
        crate::surface::RgbaPixel {
            red: 0,
            green: 0,
            blue: 0,
            alpha: u8::MAX,
        },
        RgbProfile::Srgb,
    )
}

fn decoration_rgba(value: GdkRgba) -> Result<GdkRgba, TextAttributeError> {
    let channel = |value: f64| {
        let scale = f64::from(crate::surface::MAX_COLOR_CHANNEL);
        let integer = (value * scale).trunc();
        if !integer.is_finite() || !(0.0..=scale).contains(&integer) {
            return Err(TextAttributeError::Unsupported(
                "undefined text decoration byte projection",
            ));
        }
        Ok(f64::from(integer as u8) / scale)
    };
    Ok(GdkRgba::new(
        channel(value.red)?,
        channel(value.green)?,
        channel(value.blue)?,
        1.0,
    ))
}

fn rgba(value: Option<ProfiledColor>) -> Option<GdkRgba> {
    value.map(|value| {
        let [red, green, blue] = value.channels();
        GdkRgba::new(red, green, blue, value.alpha())
    })
}

fn old_color(value: Option<ProfiledColor>) -> GdkColor {
    rgba_old_color(rgba(value).unwrap_or_default()).unwrap_or_default()
}

fn string(value: &Option<String>) -> Result<(), TextAttributeError> {
    if value.as_ref().is_some_and(|value| value.contains('\0')) {
        return Err(TextAttributeError::InvalidValue);
    }
    Ok(())
}

pub(crate) fn canonical_language(value: &str) -> Result<String, TextAttributeError> {
    canonical_language_bytes(value.as_bytes())
}

pub(crate) fn canonical_language_bytes(value: &[u8]) -> Result<String, TextAttributeError> {
    if value.contains(&0) {
        return Err(TextAttributeError::InvalidValue);
    }
    // Pango's canonical byte map terminates at the first unmapped byte. It
    // preserves digits and maps both underscore and at-sign to hyphens.
    let mut canonical = String::with_capacity(value.len());
    for byte in value.iter().copied() {
        let byte = match byte {
            b'A'..=b'Z' => byte.to_ascii_lowercase(),
            b'a'..=b'z' | b'0'..=b'9' | b'-' => byte,
            b'_' | b'@' => b'-',
            _ => break,
        };
        canonical.push(char::from(byte));
    }
    Ok(canonical)
}

impl TextTagStyle {
    // Active Pango attributes replace each field, including SCALE. This is
    // distinct from resolving separate GtkTextTags, whose scales multiply.
    pub(crate) fn overwrite_markup_attributes(
        &mut self,
        source: &Self,
    ) -> Result<(), TextAttributeError> {
        use TextAttributeKey as Key;
        for field in source.fields() {
            if matches!(
                field,
                Key::Foreground | Key::Background | Key::UnderlineColor | Key::StrikethroughColor
            ) {
                let value = TextTagValue::Rgba(source.raw_rgba(field));
                self.assign_color(field, &value, TextColorStorage::Markup)?;
                continue;
            }
            if !matches!(
                field,
                Key::Family
                    | Key::Style
                    | Key::Variant
                    | Key::Weight
                    | Key::Stretch
                    | Key::Size
                    | Key::Scale
                    | Key::Underline
                    | Key::Strikethrough
                    | Key::Rise
                    | Key::Fallback
                    | Key::Language
                    | Key::LetterSpacing
                    | Key::FontFeatures
            ) {
                return Err(TextAttributeError::Unsupported(
                    "non-markup attribute overlay",
                ));
            }
            let name = property_name(field);
            self.set_property(name, source.get_property(name)?)?;
        }
        Ok(())
    }

    // An invalid active enum/scale still shadows the outer Pango attribute,
    // but GtkTextTag's strict property validation leaves the new tag's default.
    pub(crate) fn ignore_markup_attribute(
        &mut self,
        field: TextAttributeKey,
    ) -> Result<(), TextAttributeError> {
        let (name, value) = match field {
            TextAttributeKey::Style => ("style", TextTagValue::Style(TextFontStyle::default())),
            TextAttributeKey::Variant => {
                ("variant", TextTagValue::Variant(TextFontVariant::default()))
            }
            TextAttributeKey::Stretch => {
                ("stretch", TextTagValue::Stretch(TextFontStretch::default()))
            }
            TextAttributeKey::Underline => {
                ("underline", TextTagValue::Underline(TextUnderline::None))
            }
            TextAttributeKey::Scale => ("scale", TextTagValue::F64(1.0)),
            _ => {
                return Err(TextAttributeError::Unsupported(
                    "invalid markup property kind",
                ));
            }
        };
        self.set_property(name, value)?;
        self.set_enabled(field, false);
        if !FONT_DESCRIPTION_FIELDS
            .iter()
            .any(|field| self.is_set(*field))
        {
            self.values.font = None;
        }
        Ok(())
    }

    pub(crate) fn adapt_markup_appearance(&mut self) -> Result<(), TextAttributeError> {
        for key in [TextAttributeKey::Foreground, TextAttributeKey::Background] {
            if let Some(value) = self.rgba.get_mut(&key) {
                value.alpha = 1.0;
            }
            let value = match key {
                TextAttributeKey::Foreground => &mut self.values.foreground,
                _ => &mut self.values.background,
            };
            if let Some(raw) = self.rgba.get(&key) {
                *value = paint_color(*raw).ok();
            } else if let Some(color) = *value {
                *value = Some(
                    ProfiledColor::new(color.channels(), 1.0, color.profile())
                        .map_err(|_| TextAttributeError::InvalidValue)?,
                );
            }
        }
        for key in [
            TextAttributeKey::UnderlineColor,
            TextAttributeKey::StrikethroughColor,
        ] {
            if self.is_set(key) {
                let value = self.raw_rgba(key);
                self.assign_color(key, &TextTagValue::Rgba(value), TextColorStorage::Tag)?;
            }
        }
        Ok(())
    }

    pub(crate) fn set_markup_rgba(
        &mut self,
        name: &str,
        value: Option<GdkRgba>,
    ) -> Result<(), TextAttributeError> {
        let key = match name {
            "foreground-rgba" => TextAttributeKey::Foreground,
            "background-rgba" => TextAttributeKey::Background,
            "underline-rgba" => TextAttributeKey::UnderlineColor,
            "strikethrough-rgba" => TextAttributeKey::StrikethroughColor,
            _ => return Err(TextAttributeError::UnknownProperty(name.to_owned())),
        };
        self.assign_color(key, &TextTagValue::Rgba(value), TextColorStorage::Markup)
    }

    pub fn fields(&self) -> impl Iterator<Item = TextAttributeKey> + '_ {
        self.set.iter().copied()
    }

    pub fn font_description_value(&self) -> TextFontDescriptionValue {
        let description = self.values.font.clone().unwrap_or_default();
        let fields = FONT_DESCRIPTION_FIELDS
            .into_iter()
            .filter(|field| self.is_set(*field))
            .collect();
        TextFontDescriptionValue {
            description,
            fields,
        }
    }

    pub fn set_font_description_value(
        &mut self,
        description: Option<&TextFontDescriptionValue>,
    ) -> Result<(), TextAttributeError> {
        let value = description
            .map(|value| {
                TextFontDescriptionValue::new(
                    value.description.clone(),
                    &value.fields().collect::<Vec<_>>(),
                )
            })
            .transpose()?;
        self.values.font = value.as_ref().map(|value| value.description.clone());
        for key in FONT_DESCRIPTION_FIELDS {
            self.set_enabled(key, value.as_ref().is_some_and(|value| value.is_set(key)));
        }
        Ok(())
    }

    pub fn is_set(&self, key: TextAttributeKey) -> bool {
        self.set.contains(&key)
    }

    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.values.direction == TextDirection::None
    }

    pub fn set_enabled(&mut self, key: TextAttributeKey, enabled: bool) {
        if enabled {
            self.set.insert(key);
        } else {
            self.set.remove(&key);
        }
        match key {
            TextAttributeKey::UnderlineColor => {
                if enabled && self.values.underline_color.is_none() {
                    self.values.underline_color = Some(opaque_decoration_black());
                }
                self.decoration_pixel(key);
            }
            TextAttributeKey::StrikethroughColor => {
                if enabled && self.values.strikethrough_color.is_none() {
                    self.values.strikethrough_color = Some(opaque_decoration_black());
                }
                self.decoration_pixel(key);
            }
            _ => {}
        }
    }

    fn raw_rgba(&self, key: TextAttributeKey) -> Option<GdkRgba> {
        self.rgba.get(&key).copied().or_else(|| {
            rgba(match key {
                TextAttributeKey::Foreground => self.values.foreground,
                TextAttributeKey::Background => self.values.background,
                TextAttributeKey::ParagraphBackground => self.values.paragraph_background,
                TextAttributeKey::UnderlineColor => self.values.underline_color,
                TextAttributeKey::StrikethroughColor => self.values.strikethrough_color,
                _ => None,
            })
        })
    }

    fn legacy_rgba(&self, key: TextAttributeKey) -> Result<Option<GdkColor>, TextAttributeError> {
        let pixel = match key {
            TextAttributeKey::Foreground => self.values.foreground_gdk.pixel,
            TextAttributeKey::Background => self.values.background_gdk.pixel,
            _ => 0,
        };
        self.raw_rgba(key)
            .map(|value| {
                let mut color = rgba_old_color(value)?;
                color.pixel = pixel;
                Ok(color)
            })
            .transpose()
    }

    fn decoration_pixel(&mut self, key: TextAttributeKey) {
        let value = self
            .raw_rgba(key)
            .unwrap_or(GdkRgba::new(0.0, 0.0, 0.0, 1.0));
        let scale = f64::from(crate::surface::MAX_COLOR_CHANNEL);
        let pixel = u32::from_ne_bytes([
            (value.red * scale).round() as u8,
            (value.green * scale).round() as u8,
            (value.blue * scale).round() as u8,
            u8::from(self.is_set(key)),
        ]);
        match key {
            TextAttributeKey::UnderlineColor => self.values.background_gdk.pixel = pixel,
            TextAttributeKey::StrikethroughColor => self.values.foreground_gdk.pixel = pixel,
            _ => {}
        }
    }

    // Stores a foreground or background paint and its legacy color, keeping the legacy pixel.
    fn set_primary_color(
        &mut self,
        key: TextAttributeKey,
        paint: Option<ProfiledColor>,
        legacy: Option<GdkColor>,
    ) {
        let (slot, gdk) = if key == TextAttributeKey::Foreground {
            (&mut self.values.foreground, &mut self.values.foreground_gdk)
        } else {
            (&mut self.values.background, &mut self.values.background_gdk)
        };
        *slot = paint;
        if let Some(mut color) = legacy {
            color.pixel = gdk.pixel;
            *gdk = color;
        }
    }

    fn assign_color(
        &mut self,
        key: TextAttributeKey,
        value: &TextTagValue,
        storage: TextColorStorage,
    ) -> Result<(), TextAttributeError> {
        let mut value = color(value)?;
        let decoration = matches!(
            key,
            TextAttributeKey::UnderlineColor | TextAttributeKey::StrikethroughColor
        );
        if decoration && storage == TextColorStorage::Tag {
            value = value.map(decoration_rgba).transpose()?;
        }
        let paint = value.and_then(|value| paint_color(value).ok());
        if let Some(value) = value {
            self.rgba.insert(key, value);
        } else {
            self.rgba.remove(&key);
        }
        self.set_enabled(key, value.is_some());
        match key {
            TextAttributeKey::Foreground | TextAttributeKey::Background => {
                let legacy = value.and_then(|value| rgba_old_color(value).ok());
                self.set_primary_color(key, paint, legacy);
            }
            TextAttributeKey::ParagraphBackground => self.values.paragraph_background = paint,
            TextAttributeKey::UnderlineColor => {
                self.values.underline_color = Some(paint.unwrap_or_else(opaque_decoration_black));
                if storage == TextColorStorage::Tag {
                    self.decoration_pixel(key);
                }
            }
            TextAttributeKey::StrikethroughColor => {
                self.values.strikethrough_color =
                    Some(paint.unwrap_or_else(opaque_decoration_black));
                if storage == TextColorStorage::Tag {
                    self.decoration_pixel(key);
                }
            }
            _ => return Err(TextAttributeError::InvalidValue),
        }
        Ok(())
    }

    pub fn get_property(&self, name: &str) -> Result<TextTagValue, TextAttributeError> {
        if let Some(name) = name.strip_suffix("-set") {
            return key(name)
                .map(|key| TextTagValue::Bool(self.is_set(key)))
                .ok_or_else(|| TextAttributeError::UnknownProperty(name.to_owned()));
        }
        let values = &self.values;
        let font = values.font.clone().unwrap_or_default();
        Ok(match name {
            "foreground" | "background" | "paragraph-background" => {
                return Err(TextAttributeError::WriteOnlyProperty);
            }
            "foreground-rgba" => TextTagValue::Rgba(self.raw_rgba(TextAttributeKey::Foreground)),
            "background-rgba" => TextTagValue::Rgba(self.raw_rgba(TextAttributeKey::Background)),
            "paragraph-background-rgba" => {
                TextTagValue::Rgba(self.raw_rgba(TextAttributeKey::ParagraphBackground))
            }
            "foreground-gdk" => TextTagValue::Color(Some(
                self.legacy_rgba(TextAttributeKey::Foreground)?
                    .unwrap_or(values.foreground_gdk),
            )),
            "background-gdk" => TextTagValue::Color(Some(
                self.legacy_rgba(TextAttributeKey::Background)?
                    .unwrap_or(values.background_gdk),
            )),
            "paragraph-background-gdk" => {
                TextTagValue::Color(self.legacy_rgba(TextAttributeKey::ParagraphBackground)?)
            }
            "underline-rgba" => {
                TextTagValue::Rgba(self.is_set(TextAttributeKey::UnderlineColor).then(|| {
                    self.raw_rgba(TextAttributeKey::UnderlineColor)
                        .unwrap_or(GdkRgba::new(0.0, 0.0, 0.0, 1.0))
                }))
            }
            "strikethrough-rgba" => {
                TextTagValue::Rgba(self.is_set(TextAttributeKey::StrikethroughColor).then(|| {
                    self.raw_rgba(TextAttributeKey::StrikethroughColor)
                        .unwrap_or(GdkRgba::new(0.0, 0.0, 0.0, 1.0))
                }))
            }
            "font" => {
                TextTagValue::Text(Some(self.font_description_value().to_description_string()))
            }
            "font-desc" => TextTagValue::FontDescription(Some(self.font_description_value())),
            "family" => TextTagValue::Text(font.family),
            "style" => TextTagValue::Style(font.style),
            "variant" => TextTagValue::Variant(font.variant),
            "weight" => TextTagValue::I32(font.weight),
            "stretch" => TextTagValue::Stretch(font.stretch),
            "size" => TextTagValue::I32(font.size),
            "size-points" => TextTagValue::F64(f64::from(font.size) / f64::from(TEXT_FONT_SCALE)),
            "scale" => TextTagValue::F64(values.font_scale),
            "justification" => TextTagValue::Justification(values.justification),
            "direction" => TextTagValue::Direction(values.direction),
            "accumulative-margin" => TextTagValue::Bool(self.accumulative_margin),
            "left-margin" => TextTagValue::I32(values.left_margin),
            "right-margin" => TextTagValue::I32(values.right_margin),
            "indent" => TextTagValue::I32(values.indent),
            "rise" => TextTagValue::I32(values.rise),
            "pixels-above-lines" => TextTagValue::I32(values.pixels_above_lines),
            "pixels-below-lines" => TextTagValue::I32(values.pixels_below_lines),
            "pixels-inside-wrap" => TextTagValue::I32(values.pixels_inside_wrap),
            "tabs" => TextTagValue::Tabs(values.tabs.clone()),
            "wrap-mode" => TextTagValue::Wrap(values.wrap_mode),
            "underline" => TextTagValue::Underline(values.underline),
            "strikethrough" => TextTagValue::Bool(values.strikethrough),
            "invisible" => TextTagValue::Bool(values.invisible),
            "editable" => TextTagValue::Bool(values.editable),
            "background-full-height" => TextTagValue::Bool(values.background_full_height),
            "language" => TextTagValue::Text(values.language.clone()),
            "fallback" => TextTagValue::Bool(values.fallback),
            "letter-spacing" => TextTagValue::I32(values.letter_spacing),
            "font-features" => TextTagValue::Text(values.font_features.clone()),
            _ => return Err(TextAttributeError::UnknownProperty(name.to_owned())),
        })
    }

    pub fn set_property(
        &mut self,
        name: &str,
        value: TextTagValue,
    ) -> Result<(), TextAttributeError> {
        if let Some(key) = color_key(name, &value) {
            return self.assign_color(key, &value, TextColorStorage::Tag);
        }
        if let Some(base) = name.strip_suffix("-set") {
            let TextTagValue::Bool(value) = value else {
                return Err(TextAttributeError::InvalidValue);
            };
            let key =
                key(base).ok_or_else(|| TextAttributeError::UnknownProperty(name.to_owned()))?;
            if matches!(
                key,
                TextAttributeKey::Family
                    | TextAttributeKey::Style
                    | TextAttributeKey::Variant
                    | TextAttributeKey::Weight
                    | TextAttributeKey::Stretch
                    | TextAttributeKey::Size
            ) {
                let font = self.values.font.get_or_insert_with(Default::default);
                match (key, value) {
                    (_, false) => copy_font_field(font, &TextFontDescription::default(), key),
                    (TextAttributeKey::Family, true) if font.family.is_none() => {
                        font.family = Some("sans".to_owned())
                    }
                    (TextAttributeKey::Size, true) => {
                        if font.size <= 0 {
                            font.size = DEFAULT_TAG_FONT_POINTS * TEXT_FONT_SCALE;
                        }
                        font.absolute_size = false;
                    }
                    _ => {}
                }
            }
            self.set_enabled(key, value);
            return Ok(());
        }
        match (name, value) {
            ("family", TextTagValue::Text(value)) => {
                string(&value)?;
                self.values.font.get_or_insert_with(Default::default).family = value.clone();
                self.set_enabled(TextAttributeKey::Family, value.is_some());
                return Ok(());
            }
            ("style", TextTagValue::Style(value))
                if (TextFontStyle::Normal.raw()..=TextFontStyle::Italic.raw())
                    .contains(&value.raw()) =>
            {
                self.values.font.get_or_insert_with(Default::default).style =
                    TextFontStyle::from_raw(value.raw())
            }
            ("variant", TextTagValue::Variant(value))
                if (TextFontVariant::Normal.raw()..=TextFontVariant::TitleCaps.raw())
                    .contains(&value.raw()) =>
            {
                self.values
                    .font
                    .get_or_insert_with(Default::default)
                    .variant = TextFontVariant::from_raw(value.raw())
            }
            ("weight", TextTagValue::I32(value)) if value >= 0 => {
                self.values.font.get_or_insert_with(Default::default).weight = value
            }
            ("stretch", TextTagValue::Stretch(value))
                if (TextFontStretch::UltraCondensed.raw()
                    ..=TextFontStretch::UltraExpanded.raw())
                    .contains(&value.raw()) =>
            {
                self.values
                    .font
                    .get_or_insert_with(Default::default)
                    .stretch = TextFontStretch::from_raw(value.raw())
            }
            ("size", TextTagValue::I32(value)) if value >= 0 => {
                let font = self.values.font.get_or_insert_with(Default::default);
                font.size = value;
                font.absolute_size = false;
            }
            ("size-points", TextTagValue::F64(value))
                if value.is_finite()
                    && value >= 0.0
                    && value <= f64::from(i32::MAX) / f64::from(TEXT_FONT_SCALE) =>
            {
                let font = self.values.font.get_or_insert_with(Default::default);
                font.size = (value * f64::from(TEXT_FONT_SCALE)) as i32;
                font.absolute_size = false;
                self.set.insert(TextAttributeKey::Size);
                return Ok(());
            }
            ("font", TextTagValue::Text(value)) => {
                let value = value
                    .as_deref()
                    .map(TextFontDescriptionValue::from_string)
                    .transpose()?;
                return self.set_font_description_value(value.as_ref());
            }
            ("font-desc", TextTagValue::FontDescription(value)) => {
                return self.set_font_description_value(value.as_ref());
            }
            ("font-desc", TextTagValue::Font(value)) => {
                let value = value
                    .map(TextFontDescriptionValue::from_description)
                    .transpose()?;
                return self.set_font_description_value(value.as_ref());
            }
            ("scale", TextTagValue::F64(value)) if value.is_finite() && value >= 0.0 => {
                self.values.font_scale = value
            }
            ("justification", TextTagValue::Justification(value)) => {
                self.values.justification = value
            }
            ("direction", TextTagValue::Direction(value)) => {
                self.values.direction = value;
                return Ok(());
            }
            ("accumulative-margin", TextTagValue::Bool(value)) => {
                self.accumulative_margin = value;
                return Ok(());
            }
            ("left-margin", TextTagValue::I32(value)) if value >= 0 => {
                self.values.left_margin = value
            }
            ("right-margin", TextTagValue::I32(value)) if value >= 0 => {
                self.values.right_margin = value
            }
            ("indent", TextTagValue::I32(value)) => self.values.indent = value,
            ("rise", TextTagValue::I32(value)) => self.values.rise = value,
            ("pixels-above-lines", TextTagValue::I32(value)) if value >= 0 => {
                self.values.pixels_above_lines = value
            }
            ("pixels-below-lines", TextTagValue::I32(value)) if value >= 0 => {
                self.values.pixels_below_lines = value
            }
            ("pixels-inside-wrap", TextTagValue::I32(value)) if value >= 0 => {
                self.values.pixels_inside_wrap = value
            }
            ("tabs", TextTagValue::Tabs(value)) => self.values.tabs = value,
            ("wrap-mode", TextTagValue::Wrap(value)) => self.values.wrap_mode = value,
            ("underline", TextTagValue::Underline(value)) => self.values.underline = value,
            ("strikethrough", TextTagValue::Bool(value)) => self.values.strikethrough = value,
            ("invisible", TextTagValue::Bool(value)) => self.values.invisible = value,
            ("editable", TextTagValue::Bool(value)) => self.values.editable = value,
            ("background-full-height", TextTagValue::Bool(value)) => {
                self.values.background_full_height = value
            }
            ("language", TextTagValue::Text(value)) => {
                self.values.language = value.as_deref().map(canonical_language).transpose()?;
            }
            ("fallback", TextTagValue::Bool(value)) => self.values.fallback = value,
            ("letter-spacing", TextTagValue::I32(value)) if value >= 0 => {
                self.values.letter_spacing = value
            }
            ("font-features", TextTagValue::Text(value)) => {
                string(&value)?;
                self.values.font_features = value;
            }
            _ => return Err(TextAttributeError::InvalidValue),
        }
        if let Some(key) = key(name) {
            self.set.insert(key);
        }
        Ok(())
    }

    pub(crate) fn apply_legacy_changed(
        &mut self,
        before: crate::text_tag::TextTagProperties,
        next: crate::text_tag::TextTagProperties,
    ) {
        use TextAttributeKey as Key;
        for (key, old, value) in [
            (Key::Editable, before.editable, next.editable),
            (Key::Invisible, before.invisible, next.invisible),
            (Key::Strikethrough, before.strikethrough, next.strikethrough),
        ] {
            if old == value {
                continue;
            }
            self.set_enabled(key, value.is_some());
            if let Some(value) = value {
                match key {
                    Key::Editable => self.values.editable = value,
                    Key::Invisible => self.values.invisible = value,
                    _ => self.values.strikethrough = value,
                }
            }
        }
        for (key, old, value) in [
            (Key::Foreground, before.foreground, next.foreground),
            (Key::Background, before.background, next.background),
        ] {
            if old == value {
                continue;
            }
            self.set_enabled(key, value.is_some());
            if value.is_some() {
                self.rgba.remove(&key);
                self.set_primary_color(key, value, Some(old_color(value)));
            }
        }
        if before.font_size_points != next.font_size_points {
            self.set_enabled(Key::Size, next.font_size_points.is_some());
            if let Some(size) = next.font_size_points {
                let font = self.values.font.get_or_insert_with(Default::default);
                font.size = (size * f64::from(TEXT_FONT_SCALE)) as i32;
                font.absolute_size = false;
            }
        }
        if before.font_weight != next.font_weight {
            self.set_enabled(Key::Weight, next.font_weight.is_some());
            if let Some(weight) = next.font_weight {
                self.values.font.get_or_insert_with(Default::default).weight = i32::from(weight);
            }
        }
        if before.underline != next.underline {
            self.set_enabled(Key::Underline, next.underline.is_some());
            if let Some(underline) = next.underline {
                self.values.underline = if underline {
                    TextUnderline::Single
                } else {
                    TextUnderline::None
                };
            }
        }
    }

    pub(crate) fn legacy(&self) -> crate::text_tag::TextTagProperties {
        let font = self.values.font.as_ref();
        crate::text_tag::TextTagProperties {
            editable: self
                .is_set(TextAttributeKey::Editable)
                .then_some(self.values.editable),
            invisible: self
                .is_set(TextAttributeKey::Invisible)
                .then_some(self.values.invisible),
            foreground: if self.is_set(TextAttributeKey::Foreground) {
                self.values.foreground
            } else {
                None
            },
            background: if self.is_set(TextAttributeKey::Background) {
                self.values.background
            } else {
                None
            },
            font_size_points: font
                .filter(|font| {
                    self.is_set(TextAttributeKey::Size)
                        && font.size > 0
                        && f64::from(font.size) / f64::from(TEXT_FONT_SCALE)
                            <= crate::text_tag::MAX_TEXT_TAG_FONT_SIZE
                })
                .map(|font| f64::from(font.size) / f64::from(TEXT_FONT_SCALE)),
            font_weight: font
                .filter(|font| {
                    self.is_set(TextAttributeKey::Weight)
                        && (i32::from(crate::text_tag::MIN_TEXT_TAG_FONT_WEIGHT)
                            ..=i32::from(crate::text_tag::MAX_TEXT_TAG_FONT_WEIGHT))
                            .contains(&font.weight)
                })
                .map(|font| font.weight as u16),
            underline: self
                .is_set(TextAttributeKey::Underline)
                .then_some(self.values.underline != TextUnderline::None),
            strikethrough: self
                .is_set(TextAttributeKey::Strikethrough)
                .then_some(self.values.strikethrough),
        }
    }

    pub fn affects_size(&self) -> bool {
        self.set.iter().any(|key| {
            !matches!(
                key,
                TextAttributeKey::Foreground
                    | TextAttributeKey::Background
                    | TextAttributeKey::ParagraphBackground
                    | TextAttributeKey::UnderlineColor
                    | TextAttributeKey::StrikethroughColor
                    | TextAttributeKey::Strikethrough
                    | TextAttributeKey::BackgroundFullHeight
                    | TextAttributeKey::Fallback
                    | TextAttributeKey::Editable
                    | TextAttributeKey::Language
            )
        })
    }
}

// Merge all scales multiplicatively and add accumulating margins after ordinary
// highest-priority replacement, matching the tag engine rather than CSS inheritance.
pub fn resolve_text_attributes(
    base: &TextAttributesValues,
    styles: &[Rc<TextTagStyle>],
) -> Result<TextAttributesValues, TextAttributeError> {
    let mut out = base.clone();
    let default_font = TextFontDescription::default();
    let mut selected_rgba = BTreeMap::new();
    let (mut left, mut right) = (0_i32, 0_i32);
    for style in styles {
        let values = &style.values;
        for key in &style.set {
            if matches!(
                key,
                TextAttributeKey::Foreground
                    | TextAttributeKey::Background
                    | TextAttributeKey::ParagraphBackground
                    | TextAttributeKey::UnderlineColor
                    | TextAttributeKey::StrikethroughColor
            ) {
                if let Some(value) = style.rgba.get(key) {
                    selected_rgba.insert(*key, *value);
                } else {
                    selected_rgba.remove(key);
                }
            }
            match key {
                key if FONT_DESCRIPTION_FIELDS.contains(key) => copy_font_field(
                    out.font.get_or_insert_with(Default::default),
                    values.font.as_ref().unwrap_or(&default_font),
                    *key,
                ),
                TextAttributeKey::Foreground => out.foreground = values.foreground,
                TextAttributeKey::Background => {
                    out.background = values.background;
                    out.draw_background = true;
                }
                TextAttributeKey::ParagraphBackground => {
                    out.paragraph_background = values.paragraph_background
                }
                TextAttributeKey::UnderlineColor => out.underline_color = values.underline_color,
                TextAttributeKey::StrikethroughColor => {
                    out.strikethrough_color = values.strikethrough_color
                }
                TextAttributeKey::Scale => {
                    out.font_scale *= values.font_scale;
                    if !out.font_scale.is_finite() {
                        return Err(TextAttributeError::Arithmetic);
                    }
                }
                TextAttributeKey::Justification => out.justification = values.justification,
                TextAttributeKey::LeftMargin => {
                    if style.accumulative_margin {
                        left = left
                            .checked_add(values.left_margin)
                            .ok_or(TextAttributeError::Arithmetic)?;
                    } else {
                        out.left_margin = values.left_margin;
                    }
                }
                TextAttributeKey::RightMargin => {
                    if style.accumulative_margin {
                        right = right
                            .checked_add(values.right_margin)
                            .ok_or(TextAttributeError::Arithmetic)?;
                    } else {
                        out.right_margin = values.right_margin;
                    }
                }
                TextAttributeKey::Indent => out.indent = values.indent,
                TextAttributeKey::Rise => out.rise = values.rise,
                TextAttributeKey::PixelsAboveLines => {
                    out.pixels_above_lines = values.pixels_above_lines
                }
                TextAttributeKey::PixelsBelowLines => {
                    out.pixels_below_lines = values.pixels_below_lines
                }
                TextAttributeKey::PixelsInsideWrap => {
                    out.pixels_inside_wrap = values.pixels_inside_wrap
                }
                TextAttributeKey::Tabs => out.tabs = values.tabs.clone(),
                TextAttributeKey::WrapMode => out.wrap_mode = values.wrap_mode,
                TextAttributeKey::Underline => out.underline = values.underline,
                TextAttributeKey::Strikethrough => out.strikethrough = values.strikethrough,
                TextAttributeKey::Invisible => out.invisible = values.invisible,
                TextAttributeKey::Editable => out.editable = values.editable,
                TextAttributeKey::BackgroundFullHeight => {
                    out.background_full_height = values.background_full_height
                }
                TextAttributeKey::Language => out.language = values.language.clone(),
                TextAttributeKey::Fallback => out.fallback = values.fallback,
                TextAttributeKey::LetterSpacing => {
                    out.letter_spacing = values.letter_spacing;
                    out.letter_spacing_active = true;
                }
                TextAttributeKey::FontFeatures => out.font_features = values.font_features.clone(),
                _ => {}
            }
        }
        if values.direction != TextDirection::None {
            out.direction = values.direction;
        }
    }
    out.left_margin = out
        .left_margin
        .checked_add(left)
        .ok_or(TextAttributeError::Arithmetic)?;
    out.right_margin = out
        .right_margin
        .checked_add(right)
        .ok_or(TextAttributeError::Arithmetic)?;
    // Only the final winning color is converted. An overridden invalid lower
    // priority color cannot poison an otherwise paintable resolved range.
    for (key, value) in selected_rgba {
        let value = Some(paint_color(value)?);
        match key {
            TextAttributeKey::Foreground => out.foreground = value,
            TextAttributeKey::Background => out.background = value,
            TextAttributeKey::ParagraphBackground => out.paragraph_background = value,
            TextAttributeKey::UnderlineColor => out.underline_color = value,
            TextAttributeKey::StrikethroughColor => out.strikethrough_color = value,
            _ => {}
        }
    }
    Ok(out)
}

// HarfBuzz feature grammar keeps whitespace between tokens, not within numbers.
// Attribute ranges replace parsed feature ranges, as in Pango's shaping path.
struct AttributeFeatureParser<'a> {
    input: &'a [u8],
    position: usize,
}

impl AttributeFeatureParser<'_> {
    fn skip_space(&mut self) {
        while self
            .input
            .get(self.position)
            .is_some_and(|byte| byte.is_ascii_whitespace() || *byte == b'\x0b')
        {
            self.position += 1;
        }
    }

    fn consume(&mut self, expected: u8) -> bool {
        self.skip_space();
        if self.input.get(self.position) == Some(&expected) {
            self.position += 1;
            true
        } else {
            false
        }
    }

    fn number(&mut self) -> Option<u32> {
        self.skip_space();
        let start = self.position;
        let mut end = start;
        if matches!(self.input.get(end), Some(b'+' | b'-')) {
            end += 1;
        }
        while self.input.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        let value = std::str::from_utf8(&self.input[start..end])
            .ok()?
            .parse::<i32>()
            .ok()?;
        self.position = end;
        Some(value as u32)
    }

    fn boolean(&mut self) -> Option<u32> {
        self.skip_space();
        let start = self.position;
        while self
            .input
            .get(self.position)
            .is_some_and(u8::is_ascii_alphabetic)
        {
            self.position += 1;
        }
        let value = &self.input[start..self.position];
        if value.eq_ignore_ascii_case(b"on") {
            Some(1)
        } else if value.eq_ignore_ascii_case(b"off") {
            Some(0)
        } else {
            None
        }
    }

    fn tag(&mut self) -> Option<[u8; 4]> {
        self.skip_space();
        let quote = match self.input.get(self.position) {
            Some(quote @ (b'\'' | b'"')) => {
                self.position += 1;
                Some(*quote)
            }
            _ => None,
        };
        let start = self.position;
        while self
            .input
            .get(self.position)
            .is_some_and(|byte| !matches!(byte, b' ' | b'=' | b'[' | 0) && Some(*byte) != quote)
        {
            self.position += 1;
        }
        let length = self.position - start;
        if length == 0 || length > 4 || (quote.is_some() && length != 4) {
            return None;
        }
        let mut tag = [b' '; 4];
        tag[..length].copy_from_slice(&self.input[start..self.position]);
        if let Some(quote) = quote {
            if self.input.get(self.position) != Some(&quote) {
                return None;
            }
            self.position += 1;
        }
        Some(tag)
    }
}

struct FontFeatureSetting {
    tag: [u8; 4],
    value: u32,
    start: u32,
    end: u32,
}

fn font_feature_setting(item: &str) -> Option<FontFeatureSetting> {
    let mut parser = AttributeFeatureParser {
        input: item.as_bytes(),
        position: 0,
    };
    let mut value = if parser.consume(b'-') {
        0
    } else {
        parser.consume(b'+');
        1
    };
    let tag = parser.tag()?;
    let mut start = harfrust::Feature::GLOBAL_START;
    let mut end = harfrust::Feature::GLOBAL_END;
    if parser.consume(b'[') {
        let parsed_start = parser.number();
        if let Some(value) = parsed_start {
            start = value;
        }
        if parser.consume(b':') || parser.consume(b';') {
            if let Some(value) = parser.number() {
                end = value;
            }
        } else if parsed_start.is_some() {
            end = start.wrapping_add(1);
        }
        if !parser.consume(b']') {
            return None;
        }
    }
    let equal = parser.consume(b'=');
    if let Some(parsed) = parser.number().or_else(|| parser.boolean()) {
        value = parsed;
    } else if equal {
        return None;
    }
    parser.skip_space();
    (parser.position == parser.input.len()).then_some(FontFeatureSetting {
        tag,
        value,
        start,
        end,
    })
}

fn attributed_font_feature(item: &str) -> Option<TextShapeFeature> {
    let feature = font_feature_setting(item)?;
    Some(TextShapeFeature {
        tag: feature.tag,
        value: feature.value,
        bytes: None,
    })
}

pub(crate) fn append_font_features(configuration: &mut TextShapingConfig, features: &str) {
    for item in features.split(',') {
        if configuration.features.len() >= ATTRIBUTE_SHAPING_FEATURE_LIMIT {
            break;
        }
        if let Some(feature) = attributed_font_feature(item) {
            configuration.features.push(feature);
        }
    }
}

pub trait TextAttributeFontProvider {
    fn font(
        &self,
        description: Option<&TextFontDescription>,
        language: Option<&str>,
        fallback: bool,
    ) -> Result<Arc<Font>, TextAttributeError>;

    /// Fonts for characters the resolved font lacks, used while the fallback attribute is on.
    fn glyph_fallback(&self) -> Option<crate::text_run::TextFontFallback> {
        None
    }
}

impl TextAttributesValues {
    // Merge whole-span attributes into a copy of the caller's shaping policy, appending in Pango's
    // order the caps variant's features, the description's features, then font-features.
    pub fn shaping_configuration(&self, base: &TextShapingConfig) -> TextShapingConfig {
        let mut configuration = base.clone();
        if let Some(language) = &self.language {
            configuration.language = Some(language.clone());
        }
        if self.letter_spacing_active || self.letter_spacing != 0 {
            configuration.letter_spacing = Some(self.letter_spacing);
        }
        let mut attribute_features = TextShapingConfig::new(base.script);
        let font = self.font.as_ref();
        let variant = font.and_then(|font| font.variant.opentype_features());
        for features in variant
            .into_iter()
            .chain(font.and_then(|font| font.features.as_deref()))
            .chain(self.font_features.as_deref())
        {
            append_font_features(&mut attribute_features, features);
        }
        configuration
            .features
            .append(&mut attribute_features.features);
        configuration
    }

    /// Shape with unhinted fractional glyphs, as a context without font options does.
    pub fn shape_paragraph(
        &self,
        text: &str,
        provider: &dyn TextAttributeFontProvider,
        options: ShapedTextLayoutOptions,
        script: [u8; 4],
        dpi: f64,
    ) -> Result<ShapedTextLayout, TextAttributeError> {
        self.shape_paragraph_with_raster(
            text,
            provider,
            options,
            script,
            dpi,
            GlyphRasterOptions::default(),
        )
    }

    /// Shape with the hinting, metric rounding and antialiasing of the caller context's font
    /// options, as every PangoContext applies them.
    pub fn shape_paragraph_with_raster(
        &self,
        text: &str,
        provider: &dyn TextAttributeFontProvider,
        mut options: ShapedTextLayoutOptions,
        script: [u8; 4],
        dpi: f64,
        raster: GlyphRasterOptions,
    ) -> Result<ShapedTextLayout, TextAttributeError> {
        if !dpi.is_finite() || dpi <= 0.0 {
            return Err(TextAttributeError::InvalidValue);
        }
        let font = provider.font(self.font.as_ref(), self.language.as_deref(), self.fallback)?;
        if let Some(description) = &self.font {
            if description.size > 0 {
                options.font_size = f64::from(description.size) / f64::from(TEXT_FONT_SCALE)
                    * if description.absolute_size {
                        1.0
                    } else {
                        dpi / POINTS_PER_INCH
                    };
            }
        }
        options.font_size *= self.font_scale;
        options.origin = point(
            options.origin.x() + f64::from(self.left_margin),
            options.origin.y() - f64::from(self.rise) / f64::from(TEXT_FONT_SCALE),
        )?;
        options.width =
            (options.width - f64::from(self.left_margin) - f64::from(self.right_margin)).max(0.0);
        options.line_spacing += f64::from(self.pixels_inside_wrap);
        options.direction = match self.direction {
            TextDirection::None => options.direction,
            TextDirection::LeftToRight => TextShapeDirection::LeftToRight,
            TextDirection::RightToLeft => TextShapeDirection::RightToLeft,
        };
        let rtl = options.direction == TextShapeDirection::RightToLeft;
        options.alignment = match self.justification {
            TextJustification::Left | TextJustification::Fill if rtl => TextLineAlignment::End,
            TextJustification::Right if !rtl => TextLineAlignment::End,
            TextJustification::Center => TextLineAlignment::Center,
            _ => TextLineAlignment::Start,
        };
        options.wrap = match self.wrap_mode {
            TextAttributeWrap::None => ShapedTextWrapMode::None,
            TextAttributeWrap::Character => ShapedTextWrapMode::Cluster,
            TextAttributeWrap::Word => ShapedTextWrapMode::Word,
            TextAttributeWrap::WordCharacter => ShapedTextWrapMode::WordCluster,
        };
        if !self.fallback {
            options.missing_glyphs = MissingGlyphPolicy::Reject;
        }
        let mut base = TextShapingConfig::new(script);
        base.raster = raster;
        if self.fallback {
            base.fallback = provider.glyph_fallback();
        }
        let configuration = self.shaping_configuration(&base);
        let layout = ShapedTextLayout::from_text_with_paragraph_advance_metrics(
            font,
            if self.invisible { "" } else { text },
            options,
            &configuration,
            f64::from(self.indent),
            f64::from(self.pixels_above_lines),
            f64::from(self.pixels_below_lines),
            self.tabs.as_ref(),
        )
        .map_err(shape_error)?;
        if self.justification == TextJustification::Fill {
            layout.justified().map_err(shape_error)
        } else {
            Ok(layout)
        }
    }

    pub fn foreground_fills(
        &self,
        layout: &ShapedTextLayout,
        flatten: FlattenOptions,
        default_foreground: ProfiledColor,
    ) -> Result<Vec<VectorFill>, TextAttributeError> {
        if self.invisible {
            return Ok(Vec::new());
        }
        layout
            .vector_fills(flatten, self.foreground.unwrap_or(default_foreground))
            .map_err(shape_error)
    }
}

// Decoration metrics are logical top edges/thicknesses from static post/OS2 data; absent or
// unusable suggestions keep the caller's fallback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextDecorationMetrics {
    pub underline_top: f64,
    pub underline_thickness: f64,
    pub strikethrough_top: f64,
    pub strikethrough_thickness: f64,
}

// Pango fallback decoration metrics, replaced per font by its post/OS2 values: underline and
// strikethrough thickness of one fourteenth of the em and a strikethrough a quarter em up.
const FALLBACK_UNDERLINE_EMS: f64 = 14.0;
const FALLBACK_STRIKETHROUGH_EMS: f64 = 4.0;

impl TextDecorationMetrics {
    /// Pango's font-independent fallback for a pixel font size.
    pub(crate) fn pango_fallback(font_size: f64) -> Result<Self, TextAttributeError> {
        let thickness = (font_size / FALLBACK_UNDERLINE_EMS).max(f64::MIN_POSITIVE);
        Self::new(
            thickness,
            thickness,
            -font_size / FALLBACK_STRIKETHROUGH_EMS,
            thickness,
        )
    }

    pub(crate) fn for_font(
        self,
        font: &Font,
        font_size: f64,
        underline: bool,
        strikethrough: bool,
    ) -> Result<Self, TextAttributeError> {
        if !font_size.is_finite() || font_size < 0.0 {
            return Err(TextAttributeError::InvalidValue);
        }
        let mut resolved = self;
        let scale = font_size / f64::from(font.units_per_em());
        if underline {
            if let Some(metrics) = font
                .underline_metrics()
                .map_err(shape_error)?
                .filter(|metrics| metrics.thickness > 0 && font_size > 0.0)
            {
                resolved.underline_top = -f64::from(metrics.position) * scale;
                resolved.underline_thickness = f64::from(metrics.thickness) * scale;
            }
        }
        if strikethrough {
            if let Some(metrics) = font
                .strikethrough_metrics()
                .map_err(shape_error)?
                .filter(|metrics| metrics.thickness > 0 && font_size > 0.0)
            {
                resolved.strikethrough_top = -f64::from(metrics.position) * scale;
                resolved.strikethrough_thickness = f64::from(metrics.thickness) * scale;
            }
        }
        Self::new(
            resolved.underline_top,
            resolved.underline_thickness,
            resolved.strikethrough_top,
            resolved.strikethrough_thickness,
        )
    }

    pub fn new(
        underline_top: f64,
        underline_thickness: f64,
        strikethrough_top: f64,
        strikethrough_thickness: f64,
    ) -> Result<Self, TextAttributeError> {
        if [
            underline_top,
            underline_thickness,
            strikethrough_top,
            strikethrough_thickness,
        ]
        .iter()
        .any(|value| !value.is_finite())
            || underline_thickness <= 0.0
            || strikethrough_thickness <= 0.0
        {
            return Err(TextAttributeError::InvalidValue);
        }
        Ok(Self {
            underline_top,
            underline_thickness,
            strikethrough_top,
            strikethrough_thickness,
        })
    }
}

fn shape_error(error: impl std::fmt::Display) -> TextAttributeError {
    TextAttributeError::Shape(error.to_string())
}

fn point(x: f64, y: f64) -> Result<PathPoint, TextAttributeError> {
    PathPoint::new(x, y).map_err(|_| TextAttributeError::Arithmetic)
}

// Closes a polygon through the given points and flattens it into one nonzero fill.
fn polygon_fill(
    points: &[(f64, f64)],
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, TextAttributeError> {
    use crate::vector_path::{PathBuilder, PathCommand, PathFillRule};
    let mut path = PathBuilder::new();
    for (index, &(x, y)) in points.iter().enumerate() {
        let point = point(x, y)?;
        let command = if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        };
        path.push(command).map_err(shape_error)?;
    }
    path.push(PathCommand::Close).map_err(shape_error)?;
    let flattened = path.snapshot().flatten(flatten);
    Ok(VectorFill {
        path: Arc::new(flattened.map_err(shape_error)?),
        color,
        rule: PathFillRule::NonZero,
    })
}

fn text_rectangle(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, TextAttributeError> {
    if !width.is_finite() || !height.is_finite() || height < 0.0 {
        return Err(TextAttributeError::Arithmetic);
    }
    let (right, bottom) = (x + width, y + height);
    polygon_fill(
        &[(x, y), (right, y), (right, bottom), (x, bottom)],
        color,
        flatten,
    )
}

// Pango's error ribbon is diagonal square bands: center the rounded half-wave count in the width,
// keeping end caps.
pub(crate) fn error_underline_fill(
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    color: ProfiledColor,
    flatten: FlattenOptions,
) -> Result<VectorFill, TextAttributeError> {
    if [x, y, width, height].iter().any(|value| !value.is_finite()) || height <= 0.0 {
        return Err(TextAttributeError::Arithmetic);
    }
    let square = height / ERROR_UNDERLINE_HEIGHT_SQUARES;
    let unit = (ERROR_UNDERLINE_HEIGHT_SQUARES - 1.0) * square;
    if unit <= 0.0 || !unit.is_finite() {
        return Err(TextAttributeError::Arithmetic);
    }
    let rounded = ((width + unit * ERROR_UNDERLINE_CENTER) / unit).trunc();
    if !rounded.is_finite() {
        return Err(TextAttributeError::Arithmetic);
    }
    let units = rounded as i64;
    let pairs = ((units - 1) / ERROR_UNDERLINE_PAIR_STEPS as i64).max(0) as usize;
    let start = x + (width - rounded * unit) * ERROR_UNDERLINE_CENTER;
    let bottom = y + height;
    let half = square * ERROR_UNDERLINE_CENTER;
    let mut points = vec![(start - half, y + half)];
    for pair in 0..pairs {
        let middle = start + (pair * ERROR_UNDERLINE_PAIR_STEPS + 1) as f64 * unit;
        points.push((middle, bottom));
        points.push((middle + unit, y + square));
    }
    let middle = start + (pairs * ERROR_UNDERLINE_PAIR_STEPS + 1) as f64 * unit;
    points.push((middle, bottom));
    if units == (pairs * ERROR_UNDERLINE_PAIR_STEPS + 1) as i64 {
        points.push((middle + half, bottom - half));
    } else if units == (pairs * ERROR_UNDERLINE_PAIR_STEPS + ERROR_UNDERLINE_PAIR_STEPS) as i64 {
        points.push((middle + unit + half, y + half));
        points.push((middle + unit, y));
    }
    for pair in (0..=pairs).rev() {
        let left = start + (pair * ERROR_UNDERLINE_PAIR_STEPS) as f64 * unit;
        points.push((left + unit, bottom - square));
        points.push((left, y));
    }
    polygon_fill(&points, color, flatten)
}

// An attributed non-glyph span uses the same background/decorations as glyph runs. Coordinates are
// logical relative to the baseline; width is the signed advance.
#[derive(Clone, Copy)]
pub(crate) struct TextAttributeSpanBox {
    pub x: f64,
    pub top: f64,
    pub width: f64,
    pub height: f64,
    pub baseline: f64,
    pub ink: Option<PathBounds>,
}

// A display line owns pending underline geometry across runs: line modes share the lowest top and
// largest thickness; ordinary modes join identical metrics only.
pub(crate) struct TextUnderlineLine {
    pending: Option<TextUnderlineSegment>,
}

#[derive(Clone, Copy)]
struct TextUnderlineSegment {
    kind: TextUnderline,
    color: ProfiledColor,
    left: f64,
    top: f64,
    width: f64,
    thickness: f64,
    logical_end: f64,
}

impl TextUnderlineLine {
    pub(crate) fn new() -> Self {
        Self { pending: None }
    }

    pub(crate) fn push(
        &mut self,
        values: &TextAttributesValues,
        bounds: TextAttributeSpanBox,
        foreground: ProfiledColor,
        decorations: TextDecorationMetrics,
        flatten: FlattenOptions,
        fills: &mut Vec<VectorFill>,
    ) -> Result<(), TextAttributeError> {
        if values.invisible {
            return self.finish(flatten, fills);
        }
        let ink_x = bounds.ink.map_or(bounds.x, |ink| ink.minimum().x());
        let ink_width = bounds
            .ink
            .map_or(0.0, |ink| ink.maximum().x() - ink.minimum().x());
        let mut next = TextUnderlineSegment {
            kind: values.underline,
            color: values
                .underline_color
                .or(values.foreground)
                .unwrap_or(foreground),
            left: ink_x.min(bounds.x),
            top: if values.underline == TextUnderline::Low {
                bounds.ink.map_or(bounds.baseline, |ink| ink.maximum().y())
                    + decorations.underline_thickness
            } else {
                bounds.baseline + decorations.underline_top
            },
            width: ink_width.max(bounds.width),
            thickness: decorations.underline_thickness,
            logical_end: bounds.x + bounds.width,
        };
        if [
            next.left,
            next.top,
            next.width,
            next.thickness,
            next.logical_end,
        ]
        .iter()
        .any(|value| !value.is_finite())
            || next.width < 0.0
            || next.thickness <= 0.0
        {
            return Err(TextAttributeError::Arithmetic);
        }
        if let Some(mut current) = self.pending {
            if current.color != next.color {
                current.width = current.logical_end - current.left;
                if !current.width.is_finite() {
                    return Err(TextAttributeError::Arithmetic);
                }
                self.pending = Some(current);
                self.finish(flatten, fills)?;
                current.kind = next.kind;
                current.color = next.color;
                current.left = current.logical_end;
                current.width = 0.0;
                self.pending = Some(current);
            }
            if next.kind == TextUnderline::None {
                return self.finish(flatten, fills);
            }
            if current.kind == next.kind && current.color == next.color {
                if matches!(
                    next.kind,
                    TextUnderline::SingleLine
                        | TextUnderline::DoubleLine
                        | TextUnderline::ErrorLine
                ) {
                    next.top = current.top.max(next.top);
                    next.thickness = current.thickness.max(next.thickness);
                    current.top = next.top;
                    current.thickness = next.thickness;
                }
                if current.top == next.top && current.thickness == next.thickness {
                    current.width = next.left + next.width - current.left;
                    current.logical_end = next.logical_end;
                    if !current.width.is_finite() {
                        return Err(TextAttributeError::Arithmetic);
                    }
                    self.pending = Some(current);
                    return Ok(());
                }
            }
            self.finish(flatten, fills)?;
        }
        if next.kind != TextUnderline::None {
            self.pending = Some(next);
        }
        Ok(())
    }

    pub(crate) fn finish(
        &mut self,
        flatten: FlattenOptions,
        fills: &mut Vec<VectorFill>,
    ) -> Result<(), TextAttributeError> {
        let Some(segment) = self.pending.take() else {
            return Ok(());
        };
        if segment.kind == TextUnderline::None
            || (segment.width == 0.0
                && !matches!(
                    segment.kind,
                    TextUnderline::Error | TextUnderline::ErrorLine
                ))
        {
            return Ok(());
        }
        if matches!(
            segment.kind,
            TextUnderline::Error | TextUnderline::ErrorLine
        ) {
            fills.push(error_underline_fill(
                segment.left,
                segment.top,
                segment.width,
                segment.thickness * ERROR_UNDERLINE_THICKNESS_MULTIPLIER,
                segment.color,
                flatten,
            )?);
        } else {
            if matches!(
                segment.kind,
                TextUnderline::Double | TextUnderline::DoubleLine
            ) {
                fills.push(text_rectangle(
                    segment.left,
                    segment.top + segment.thickness * DOUBLE_UNDERLINE_SEPARATION,
                    segment.width,
                    segment.thickness,
                    segment.color,
                    flatten,
                )?);
            }
            fills.push(text_rectangle(
                segment.left,
                segment.top,
                segment.width,
                segment.thickness,
                segment.color,
                flatten,
            )?);
        }
        Ok(())
    }
}

impl TextAttributesValues {
    pub(crate) fn span_box_fills(
        &self,
        bounds: TextAttributeSpanBox,
        flatten: FlattenOptions,
        foreground: ProfiledColor,
        decorations: TextDecorationMetrics,
    ) -> Result<Vec<VectorFill>, TextAttributeError> {
        let mut fills = Vec::new();
        if self.invisible {
            return Ok(fills);
        }
        self.push_span_background(bounds, flatten, &mut fills)?;
        self.push_span_decorations(bounds, flatten, foreground, decorations, &mut fills)?;
        Ok(fills)
    }

    fn push_span_background(
        &self,
        bounds: TextAttributeSpanBox,
        flatten: FlattenOptions,
        fills: &mut Vec<VectorFill>,
    ) -> Result<(), TextAttributeError> {
        if self.draw_background {
            if let Some(color) = self.background {
                fills.push(text_rectangle(
                    bounds.x,
                    bounds.top,
                    bounds.width,
                    bounds.height.max(0.0),
                    color,
                    flatten,
                )?);
            }
        }
        Ok(())
    }

    fn push_span_decorations(
        &self,
        bounds: TextAttributeSpanBox,
        flatten: FlattenOptions,
        foreground: ProfiledColor,
        decorations: TextDecorationMetrics,
        fills: &mut Vec<VectorFill>,
    ) -> Result<(), TextAttributeError> {
        if self.strikethrough && bounds.width != 0.0 {
            fills.push(text_rectangle(
                bounds.x,
                bounds.baseline + decorations.strikethrough_top,
                bounds.width,
                decorations.strikethrough_thickness,
                self.strikethrough_color
                    .or(self.foreground)
                    .unwrap_or(foreground),
                flatten,
            )?);
        }
        let mut underline = TextUnderlineLine::new();
        underline.push(self, bounds, foreground, decorations, flatten, fills)?;
        underline.finish(flatten, fills)
    }

    pub fn paragraph_fills(
        &self,
        layout: &ShapedTextLayout,
        flatten: FlattenOptions,
        foreground: ProfiledColor,
        decorations: TextDecorationMetrics,
    ) -> Result<Vec<VectorFill>, TextAttributeError> {
        if self.invisible {
            return Ok(Vec::new());
        }
        let mut fills = Vec::new();
        let options = layout.options();
        if let Some(color) = self.paragraph_background {
            fills.push(text_rectangle(
                options.origin.x() - f64::from(self.left_margin),
                options.origin.y(),
                options.width + f64::from(self.left_margin) + f64::from(self.right_margin),
                layout.height(),
                color,
                flatten,
            )?);
        }
        let metrics = layout.line_metrics();
        let line_box = |line: &crate::text_layout::ShapedTextLayoutLine| {
            let baseline = line.run().options().baseline;
            TextAttributeSpanBox {
                x: baseline.x(),
                top: baseline.y() - metrics.ascent,
                width: line.run().advance()[0],
                height: metrics.ascent - metrics.descent,
                baseline: baseline.y(),
                ink: None,
            }
        };
        let lines = layout.lines();
        for (index, line) in lines.iter().enumerate() {
            let mut bounds = line_box(line);
            if self.background_full_height && index + 1 < lines.len() {
                bounds.height = layout.baseline_stride();
            }
            self.push_span_background(bounds, flatten, &mut fills)?;
        }
        fills.extend(self.foreground_fills(layout, flatten, foreground)?);
        for line in lines {
            let mut bounds = line_box(line);
            if self.underline != TextUnderline::None {
                bounds.ink = line.run().ink_bounds().map_err(shape_error)?;
            }
            self.push_span_decorations(bounds, flatten, foreground, decorations, &mut fills)?;
        }
        Ok(fills)
    }
}
