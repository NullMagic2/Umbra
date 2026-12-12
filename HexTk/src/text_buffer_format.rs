//! Module: hex_toolkit.text_buffer_format
//! Purpose: Encode and decode GTK rich-text tagsets.
//! Created: 2026-11-06
//! Architecture: TextBuffer's format registry supplies a snapshot; this codec owns section framing,
//! streaming tag/span XML and image data. Independent safe Rust; no native or C code retained.
//! Wire format: GTK3.24.52 gtktextbufferserialize.c/gtktextbufferrichtext.c, GdkPixbuf 2.42.12
//! gdk-pixdata.c.
//! Provenance: Havoc Pennington, Nokia Corporation, Imendio AB/Michael Natterer, Tim Janik and GLib
//! contributors; LGPL-2.1-or-later.

use crate::image::{ImagePixelChannels, ImagePixels};
use crate::text_attributes::{
    TextAttributeError, TextAttributeWrap, TextDirection, TextFontDescription, TextFontStretch,
    TextFontStyle, TextFontVariant, TextJustification, TextTagStyle, TextTagValue, TextUnderline,
};
use crate::text_buffer::{TextBufferSnapshot, TextEmbeddedObject};
use crate::text_tag::{
    TextTag, TextTagEntry, TextTagError, TextTagHandle, TextTagPropertyError, TextTagTable,
};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

pub const GTK_TEXT_TAGSET_MIME: &str = "application/x-gtk-text-buffer-rich-text";
const TAGSET_CONTENTS_SECTION: &[u8; 26] = b"GTKTEXTBUFFERCONTENTS-0001";
const TAGSET_PIXBUF_SECTION: &[u8; 26] = b"GTKTEXTBUFFERPIXBDATA-0001";
const PIXDATA_MAGIC: u32 = 0x4764_6B50;
const PIXDATA_HEADER_BYTES: usize = 6 * std::mem::size_of::<u32>();
const PIXDATA_RGB: u32 = 1;
const PIXDATA_RGBA: u32 = 2;
const PIXDATA_SAMPLE_WIDTH_8: u32 = 1 << 16;
const PIXDATA_ENCODING_RAW: u32 = 1 << 24;
const PIXDATA_ENCODING_RLE: u32 = 2 << 24;
const PIXDATA_COLOR_TYPE_MASK: u32 = 0xff;
const PIXDATA_SAMPLE_WIDTH_MASK: u32 = 0xf << 16;
const PIXDATA_ENCODING_MASK: u32 = 0xf << 24;
const PIXDATA_RLE_REPEAT: u8 = 1 << 7;
const RGB_CHANNEL_BYTES: u32 = 3;
const RGBA_CHANNEL_BYTES: u32 = 4;
const RICH_TEXT_DOUBLE_FRACTION_DIGITS: usize = 6;
const TAGSET_FORMAT_PARAMETER: &str = ";format=";

// GTK serializes readable/writable, explicitly set, nondefault scalar properties plus legacy
// foreground/background colors. Other boxed types, aliases and direction are absent.
const TAG_PROPERTIES: &[&str] = &[
    "background-gdk",
    "background-full-height",
    "foreground-gdk",
    "editable",
    "family",
    "style",
    "variant",
    "weight",
    "stretch",
    "size",
    "scale",
    "justification",
    "language",
    "left-margin",
    "right-margin",
    "indent",
    "rise",
    "pixels-above-lines",
    "pixels-below-lines",
    "pixels-inside-wrap",
    "strikethrough",
    "underline",
    "wrap-mode",
    "invisible",
    "fallback",
    "letter-spacing",
    "font-features",
];

#[derive(Debug)]
pub enum TextTagsetError {
    InvalidRange,
    InvalidTagsetName,
    InvalidCharacter,
    InvalidTag,
    InvalidImage,
    InvalidFormat,
    InvalidValue,
    Markup { offset: usize, reason: &'static str },
    Capacity,
    Attribute(TextAttributeError),
    Tag(TextTagError),
    Property(TextTagPropertyError),
}

impl std::fmt::Display for TextTagsetError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "text tagset: {self:?}")
    }
}

impl std::error::Error for TextTagsetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Attribute(error) => Some(error),
            Self::Tag(error) => Some(error),
            Self::Property(error) => Some(error),
            _ => None,
        }
    }
}

impl From<TextAttributeError> for TextTagsetError {
    fn from(error: TextAttributeError) -> Self {
        Self::Attribute(error)
    }
}

impl From<TextTagError> for TextTagsetError {
    fn from(error: TextTagError) -> Self {
        Self::Tag(error)
    }
}

impl From<TextTagPropertyError> for TextTagsetError {
    fn from(error: TextTagPropertyError) -> Self {
        Self::Property(error)
    }
}

impl From<crate::xml::XmlError> for TextTagsetError {
    fn from(error: crate::xml::XmlError) -> Self {
        match error {
            crate::xml::XmlError::Xml { offset, reason } => Self::Markup { offset, reason },
            _ => Self::Capacity,
        }
    }
}

struct TagsetWriter(Vec<u8>);

impl TagsetWriter {
    fn new() -> Self {
        Self(Vec::new())
    }

    fn bytes(&mut self, bytes: &[u8]) {
        self.0.extend_from_slice(bytes);
    }

    fn text(&mut self, text: &str) {
        self.bytes(text.as_bytes());
    }

    fn escaped(&mut self, text: &str) -> Result<(), TextTagsetError> {
        for character in text.chars() {
            self.character(character)?;
        }
        Ok(())
    }

    fn character(&mut self, character: char) -> Result<(), TextTagsetError> {
        match character {
            '\0' => return Err(TextTagsetError::InvalidCharacter),
            '&' => self.text("&amp;"),
            '<' => self.text("&lt;"),
            '>' => self.text("&gt;"),
            '"' => self.text("&quot;"),
            '\'' => self.text("&apos;"),
            '\u{1}'..='\u{8}'
            | '\u{B}'..='\u{C}'
            | '\u{E}'..='\u{1F}'
            | '\u{7F}'..='\u{84}'
            | '\u{86}'..='\u{9F}' => self.text(&format!("&#x{:x};", u32::from(character))),
            character => self.text(character.encode_utf8(&mut [0; 4])),
        }
        Ok(())
    }

    fn section_header(&mut self, section: &[u8; 26], length: usize) -> Result<(), TextTagsetError> {
        let length = u32::try_from(length).map_err(|_| TextTagsetError::Capacity)?;
        self.bytes(section);
        self.bytes(&length.to_be_bytes());
        Ok(())
    }
}

pub fn gtk_text_tagset_mime(tagset: Option<&str>) -> Result<String, TextTagsetError> {
    let mut mime = GTK_TEXT_TAGSET_MIME.to_owned();
    if let Some(tagset) = tagset {
        if tagset.is_empty() || tagset.contains('\0') {
            return Err(TextTagsetError::InvalidTagsetName);
        }
        mime.push_str(TAGSET_FORMAT_PARAMETER);
        mime.push_str(tagset);
    }
    Ok(mime)
}

const TAGSET_SECTION_HEADER_BYTES: usize =
    TAGSET_CONTENTS_SECTION.len() + std::mem::size_of::<u32>();

fn wire_u32(bytes: &[u8], offset: usize) -> Result<u32, TextTagsetError> {
    let value = bytes
        .get(offset..offset + std::mem::size_of::<u32>())
        .ok_or(TextTagsetError::InvalidFormat)?;
    Ok(u32::from_be_bytes(
        value
            .try_into()
            .map_err(|_| TextTagsetError::InvalidFormat)?,
    ))
}

fn tagset_sections(mut bytes: &[u8]) -> Result<Vec<&[u8]>, TextTagsetError> {
    let mut sections = Vec::new();
    while !bytes.is_empty() {
        if bytes.len() <= TAGSET_SECTION_HEADER_BYTES {
            return Err(TextTagsetError::InvalidFormat);
        }
        let identity = &bytes[..TAGSET_CONTENTS_SECTION.len()];
        if identity != TAGSET_CONTENTS_SECTION && identity != TAGSET_PIXBUF_SECTION {
            break;
        }
        if sections.is_empty() && identity != TAGSET_CONTENTS_SECTION {
            return Err(TextTagsetError::InvalidFormat);
        }
        let length = usize::try_from(wire_u32(bytes, TAGSET_CONTENTS_SECTION.len())?)
            .map_err(|_| TextTagsetError::Capacity)?;
        let end = TAGSET_SECTION_HEADER_BYTES
            .checked_add(length)
            .ok_or(TextTagsetError::Capacity)?;
        let payload = bytes
            .get(TAGSET_SECTION_HEADER_BYTES..end)
            .ok_or(TextTagsetError::InvalidFormat)?;
        sections.push(payload);
        bytes = &bytes[end..];
    }
    if sections.is_empty() {
        return Err(TextTagsetError::InvalidFormat);
    }
    Ok(sections)
}

// Signed ASCII prefixes allow a numeric suffix like the native strtoll-based readers. Narrowing to
// gint happens only after signed-64 range validation.
fn integer_prefix(input: &str, radix: u32) -> Result<(i64, usize), TextTagsetError> {
    let bytes = input.as_bytes();
    let mut cursor = bytes
        .iter()
        .take_while(|byte| byte.is_ascii_whitespace())
        .count();
    let negative = bytes.get(cursor) == Some(&b'-');
    if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
        cursor += 1;
    }
    if radix == 16
        && bytes.get(cursor) == Some(&b'0')
        && matches!(bytes.get(cursor + 1), Some(b'x' | b'X'))
        && bytes.get(cursor + 2).is_some_and(u8::is_ascii_hexdigit)
    {
        cursor += 2;
    }
    let start = cursor;
    let limit = i64::MAX as u64 + u64::from(negative);
    let mut magnitude = 0u64;
    while let Some(digit) = bytes
        .get(cursor)
        .and_then(|byte| char::from(*byte).to_digit(radix))
    {
        magnitude = magnitude
            .checked_mul(u64::from(radix))
            .and_then(|value| value.checked_add(u64::from(digit)))
            .filter(|value| *value <= limit)
            .ok_or(TextTagsetError::InvalidValue)?;
        cursor += 1;
    }
    if cursor == start {
        return Err(TextTagsetError::InvalidValue);
    }
    let value = if negative {
        magnitude.wrapping_neg() as i64
    } else {
        magnitude as i64
    };
    Ok((value, cursor))
}

fn tagset_color(mut input: &str) -> Result<crate::gdk_values::GdkColor, TextTagsetError> {
    let mut channels = [0u16; 3];
    for index in 0..channels.len() {
        let (value, consumed) = integer_prefix(input, 16)?;
        channels[index] = value as u16;
        input = &input[consumed..];
        if index + 1 != channels.len() {
            input = input
                .strip_prefix(':')
                .ok_or(TextTagsetError::InvalidValue)?;
        }
    }
    if !input.is_empty() {
        return Err(TextTagsetError::InvalidValue);
    }
    Ok(crate::gdk_values::GdkColor {
        pixel: 0,
        red: channels[0],
        green: channels[1],
        blue: channels[2],
    })
}

fn pixdata(bytes: &[u8]) -> Result<Arc<ImagePixels>, TextTagsetError> {
    use crate::surface::{CpuSurface, RgbaPixel};
    let word = std::mem::size_of::<u32>();
    if bytes.len() < PIXDATA_HEADER_BYTES || wire_u32(bytes, 0)? != PIXDATA_MAGIC {
        return Err(TextTagsetError::InvalidImage);
    }
    let length = usize::try_from(wire_u32(bytes, word)?).map_err(|_| TextTagsetError::Capacity)?;
    let kind = wire_u32(bytes, word * 2)?;
    let stride =
        usize::try_from(wire_u32(bytes, word * 3)?).map_err(|_| TextTagsetError::Capacity)?;
    let width = wire_u32(bytes, word * 4)?;
    let height = wire_u32(bytes, word * 5)?;
    let channels = match kind & PIXDATA_COLOR_TYPE_MASK {
        PIXDATA_RGB => RGB_CHANNEL_BYTES,
        PIXDATA_RGBA => RGBA_CHANNEL_BYTES,
        _ => return Err(TextTagsetError::InvalidImage),
    } as usize;
    if kind & PIXDATA_SAMPLE_WIDTH_MASK != PIXDATA_SAMPLE_WIDTH_8
        || length < PIXDATA_HEADER_BYTES
        || length > bytes.len()
        || width == 0
        || height == 0
    {
        return Err(TextTagsetError::InvalidImage);
    }
    let dimensions = crate::geometry::PixelDimensions::new(width, height)
        .map_err(|_| TextTagsetError::InvalidImage)?;
    let count = usize::try_from(dimensions.pixel_count()).map_err(|_| TextTagsetError::Capacity)?;
    let row_bytes = (width as usize)
        .checked_mul(channels)
        .ok_or(TextTagsetError::Capacity)?;
    if stride < row_bytes {
        return Err(TextTagsetError::InvalidImage);
    }
    let storage = stride
        .checked_mul(height as usize)
        .ok_or(TextTagsetError::Capacity)?;
    let mut payload = &bytes[PIXDATA_HEADER_BYTES..length];
    let raster = match kind & PIXDATA_ENCODING_MASK {
        PIXDATA_ENCODING_RAW => std::borrow::Cow::Borrowed(
            payload
                .get(..storage)
                .ok_or(TextTagsetError::InvalidImage)?,
        ),
        PIXDATA_ENCODING_RLE => {
            // Grow with decoded runs so the header alone cannot force a large allocation.
            let mut decoded = Vec::new();
            while decoded.len() < storage {
                let (&header, rest) = payload.split_first().ok_or(TextTagsetError::InvalidImage)?;
                let count = usize::from(header & !PIXDATA_RLE_REPEAT);
                let size = count
                    .checked_mul(channels)
                    .ok_or(TextTagsetError::Capacity)?;
                if count == 0 || size > storage - decoded.len() {
                    return Err(TextTagsetError::InvalidImage);
                }
                payload = rest;
                if header & PIXDATA_RLE_REPEAT != 0 {
                    let pixel = payload
                        .get(..channels)
                        .ok_or(TextTagsetError::InvalidImage)?;
                    for _ in 0..count {
                        decoded.extend_from_slice(pixel);
                    }
                    payload = &payload[channels..];
                } else {
                    decoded.extend_from_slice(
                        payload.get(..size).ok_or(TextTagsetError::InvalidImage)?,
                    );
                    payload = &payload[size..];
                }
            }
            std::borrow::Cow::Owned(decoded)
        }
        _ => return Err(TextTagsetError::InvalidImage),
    };
    let mut pixels = Vec::with_capacity(count);
    for row in raster.chunks_exact(stride) {
        for pixel in row[..row_bytes].chunks_exact(channels) {
            pixels.push(RgbaPixel::new(
                pixel[0],
                pixel[1],
                pixel[2],
                if channels == RGBA_CHANNEL_BYTES as usize {
                    pixel[3]
                } else {
                    u8::MAX
                },
            ));
        }
    }
    let surface =
        CpuSurface::from_pixels(dimensions, pixels).map_err(|_| TextTagsetError::InvalidImage)?;
    let channel_policy = if channels == RGB_CHANNEL_BYTES as usize {
        ImagePixelChannels::Rgb
    } else {
        ImagePixelChannels::Rgba
    };
    let image =
        ImagePixels::new_with_channels(surface, crate::color::RgbProfile::Srgb, channel_policy)
            .map_err(|_| TextTagsetError::InvalidImage)?;
    Ok(Arc::new(image))
}

fn enum_string(raw: i32, names: &[&str]) -> String {
    usize::try_from(raw)
        .ok()
        .and_then(|index| names.get(index))
        .map_or_else(|| raw.to_string(), |name| (*name).to_owned())
}

fn property_string(value: TextTagValue) -> Result<(&'static str, String), TextTagsetError> {
    Ok(match value {
        TextTagValue::Bool(value) => ("gboolean", if value { "TRUE" } else { "FALSE" }.to_owned()),
        TextTagValue::I32(value) => ("gint", value.to_string()),
        TextTagValue::F64(value) => (
            "gdouble",
            crate::color::ascii_fixed_to_string(value, RICH_TEXT_DOUBLE_FRACTION_DIGITS, "."),
        ),
        TextTagValue::Text(Some(value)) => ("gchararray", value),
        TextTagValue::Color(Some(value)) => (
            "GdkColor",
            format!("{:x}:{:x}:{:x}", value.red, value.green, value.blue),
        ),
        TextTagValue::Style(value) => (
            "PangoStyle",
            enum_string(
                value.raw(),
                &[
                    "PANGO_STYLE_NORMAL",
                    "PANGO_STYLE_OBLIQUE",
                    "PANGO_STYLE_ITALIC",
                ],
            ),
        ),
        TextTagValue::Variant(value) => (
            "PangoVariant",
            enum_string(
                value.raw(),
                &[
                    "PANGO_VARIANT_NORMAL",
                    "PANGO_VARIANT_SMALL_CAPS",
                    "PANGO_VARIANT_ALL_SMALL_CAPS",
                    "PANGO_VARIANT_PETITE_CAPS",
                    "PANGO_VARIANT_ALL_PETITE_CAPS",
                    "PANGO_VARIANT_UNICASE",
                    "PANGO_VARIANT_TITLE_CAPS",
                ],
            ),
        ),
        TextTagValue::Stretch(value) => (
            "PangoStretch",
            enum_string(
                value.raw(),
                &[
                    "PANGO_STRETCH_ULTRA_CONDENSED",
                    "PANGO_STRETCH_EXTRA_CONDENSED",
                    "PANGO_STRETCH_CONDENSED",
                    "PANGO_STRETCH_SEMI_CONDENSED",
                    "PANGO_STRETCH_NORMAL",
                    "PANGO_STRETCH_SEMI_EXPANDED",
                    "PANGO_STRETCH_EXPANDED",
                    "PANGO_STRETCH_EXTRA_EXPANDED",
                    "PANGO_STRETCH_ULTRA_EXPANDED",
                ],
            ),
        ),
        TextTagValue::Underline(value) => (
            "PangoUnderline",
            match value {
                TextUnderline::None => "PANGO_UNDERLINE_NONE",
                TextUnderline::Single => "PANGO_UNDERLINE_SINGLE",
                TextUnderline::Double => "PANGO_UNDERLINE_DOUBLE",
                TextUnderline::Low => "PANGO_UNDERLINE_LOW",
                TextUnderline::Error => "PANGO_UNDERLINE_ERROR",
                TextUnderline::SingleLine => "PANGO_UNDERLINE_SINGLE_LINE",
                TextUnderline::DoubleLine => "PANGO_UNDERLINE_DOUBLE_LINE",
                TextUnderline::ErrorLine => "PANGO_UNDERLINE_ERROR_LINE",
            }
            .to_owned(),
        ),
        TextTagValue::Justification(value) => (
            "GtkJustification",
            match value {
                TextJustification::Left => "GTK_JUSTIFY_LEFT",
                TextJustification::Right => "GTK_JUSTIFY_RIGHT",
                TextJustification::Center => "GTK_JUSTIFY_CENTER",
                TextJustification::Fill => "GTK_JUSTIFY_FILL",
            }
            .to_owned(),
        ),
        TextTagValue::Wrap(value) => (
            "GtkWrapMode",
            match value {
                TextAttributeWrap::None => "GTK_WRAP_NONE",
                TextAttributeWrap::Character => "GTK_WRAP_CHAR",
                TextAttributeWrap::Word => "GTK_WRAP_WORD",
                TextAttributeWrap::WordCharacter => "GTK_WRAP_WORD_CHAR",
            }
            .to_owned(),
        ),
        TextTagValue::Direction(value) => (
            "GtkTextDirection",
            match value {
                TextDirection::None => "GTK_TEXT_DIR_NONE",
                TextDirection::LeftToRight => "GTK_TEXT_DIR_LTR",
                TextDirection::RightToLeft => "GTK_TEXT_DIR_RTL",
            }
            .to_owned(),
        ),
        _ => return Err(TextTagsetError::InvalidTag),
    })
}

fn property_is_default(name: &str, value: &TextTagValue) -> bool {
    match value {
        TextTagValue::Bool(value) => *value == matches!(name, "editable" | "fallback"),
        TextTagValue::I32(value) => {
            *value
                == if name == "weight" {
                    TextFontDescription::default().weight
                } else {
                    0
                }
        }
        TextTagValue::F64(value) => *value == 1.0,
        TextTagValue::Text(value) => value.is_none(),
        TextTagValue::Style(value) => value.raw() == TextFontStyle::Normal.raw(),
        TextTagValue::Variant(value) => value.raw() == TextFontVariant::Normal.raw(),
        TextTagValue::Stretch(value) => {
            value.raw() == crate::text_attributes::TextFontStretch::Normal.raw()
        }
        TextTagValue::Justification(value) => *value == TextJustification::Left,
        TextTagValue::Underline(value) => *value == TextUnderline::None,
        TextTagValue::Wrap(value) => *value == TextAttributeWrap::None,
        _ => false,
    }
}

fn named_enum_value(
    kind: &str,
    text: &str,
    candidates: impl IntoIterator<Item = TextTagValue>,
) -> Result<TextTagValue, TextTagsetError> {
    candidates
        .into_iter()
        .find(|value| {
            property_string(value.clone()).is_ok_and(|(candidate_kind, candidate_text)| {
                candidate_kind == kind && candidate_text == text
            })
        })
        .ok_or(TextTagsetError::InvalidValue)
}

fn read_property(kind: &str, text: String) -> Result<TextTagValue, TextTagsetError> {
    Ok(match kind {
        "gboolean" => TextTagValue::Bool(text == "TRUE"),
        "gint" => TextTagValue::I32(integer_prefix(&text, 10)?.0 as i32),
        "gdouble" => TextTagValue::F64(
            crate::color::ascii_double_prefix(&text)
                .ok_or(TextTagsetError::InvalidValue)?
                .0,
        ),
        "gchararray" => TextTagValue::Text(Some(text)),
        "GdkColor" => TextTagValue::Color(Some(tagset_color(&text)?)),
        "PangoStyle" => named_enum_value(
            kind,
            &text,
            [
                TextFontStyle::Normal,
                TextFontStyle::Oblique,
                TextFontStyle::Italic,
            ]
            .map(TextTagValue::Style),
        )?,
        "PangoVariant" => named_enum_value(
            kind,
            &text,
            [
                TextFontVariant::Normal,
                TextFontVariant::SmallCaps,
                TextFontVariant::AllSmallCaps,
                TextFontVariant::PetiteCaps,
                TextFontVariant::AllPetiteCaps,
                TextFontVariant::Unicase,
                TextFontVariant::TitleCaps,
            ]
            .map(TextTagValue::Variant),
        )?,
        "PangoStretch" => named_enum_value(
            kind,
            &text,
            [
                TextFontStretch::UltraCondensed,
                TextFontStretch::ExtraCondensed,
                TextFontStretch::Condensed,
                TextFontStretch::SemiCondensed,
                TextFontStretch::Normal,
                TextFontStretch::SemiExpanded,
                TextFontStretch::Expanded,
                TextFontStretch::ExtraExpanded,
                TextFontStretch::UltraExpanded,
            ]
            .map(TextTagValue::Stretch),
        )?,
        "PangoUnderline" => named_enum_value(
            kind,
            &text,
            [
                TextUnderline::None,
                TextUnderline::Single,
                TextUnderline::Double,
                TextUnderline::Low,
                TextUnderline::Error,
                TextUnderline::SingleLine,
                TextUnderline::DoubleLine,
                TextUnderline::ErrorLine,
            ]
            .map(TextTagValue::Underline),
        )?,
        "GtkJustification" => named_enum_value(
            kind,
            &text,
            [
                TextJustification::Left,
                TextJustification::Right,
                TextJustification::Center,
                TextJustification::Fill,
            ]
            .map(TextTagValue::Justification),
        )?,
        "GtkWrapMode" => named_enum_value(
            kind,
            &text,
            [
                TextAttributeWrap::None,
                TextAttributeWrap::Character,
                TextAttributeWrap::Word,
                TextAttributeWrap::WordCharacter,
            ]
            .map(TextTagValue::Wrap),
        )?,
        "GtkTextDirection" => named_enum_value(
            kind,
            &text,
            [
                TextDirection::None,
                TextDirection::LeftToRight,
                TextDirection::RightToLeft,
            ]
            .map(TextTagValue::Direction),
        )?,
        _ => return Err(TextTagsetError::InvalidValue),
    })
}

pub(crate) enum TextTagsetContent {
    Text(String),
    Image(Arc<ImagePixels>),
}

pub(crate) struct TextTagsetSpan {
    pub(crate) content: TextTagsetContent,
    pub(crate) tags: Vec<TextTagHandle>,
}

pub(crate) struct TextTagsetDocument {
    pub(crate) spans: Vec<TextTagsetSpan>,
}

enum TagsetReference {
    Name(String),
    Anonymous(i32),
}

struct TagsetDefinition {
    reference: TagsetReference,
    tag: TextTag,
    priority: i32,
    sequence: usize,
}

#[derive(Clone, Copy)]
enum TagsetState {
    Root,
    Tags,
    Tag,
    Attribute,
    Text,
    ApplyTag,
    Pixbuf,
}

struct TagsetReader<'a> {
    table: &'a TextTagTable,
    create_tags: bool,
    sections: Vec<&'a [u8]>,
    states: Vec<TagsetState>,
    tags_parsed: bool,
    text_parsed: bool,
    current: Option<TagsetDefinition>,
    definitions: Vec<TagsetDefinition>,
    names: BTreeSet<String>,
    substitutions: BTreeMap<String, String>,
    anonymous: BTreeMap<i32, TextTag>,
    active: Vec<TextTagHandle>,
    images: BTreeMap<usize, Arc<ImagePixels>>,
    spans: Vec<TextTagsetSpan>,
}

fn require_no_attributes(attributes: &BTreeMap<String, String>) -> Result<(), TextTagsetError> {
    if attributes.is_empty() {
        Ok(())
    } else {
        Err(TextTagsetError::InvalidFormat)
    }
}

fn reference(
    attributes: &mut BTreeMap<String, String>,
) -> Result<TagsetReference, TextTagsetError> {
    match (attributes.remove("name"), attributes.remove("id")) {
        (Some(name), None) => Ok(TagsetReference::Name(name)),
        (None, Some(id)) => Ok(TagsetReference::Anonymous(
            integer_prefix(&id, 10)?.0 as i32,
        )),
        _ => Err(TextTagsetError::InvalidFormat),
    }
}

impl TagsetReader<'_> {
    fn start(
        &mut self,
        name: &str,
        mut attributes: BTreeMap<String, String>,
    ) -> Result<(), TextTagsetError> {
        let state = match self.states.last() {
            None if name == "text_view_markup" => {
                require_no_attributes(&attributes)?;
                TagsetState::Root
            }
            Some(TagsetState::Root) if name == "tags" && !self.tags_parsed => {
                require_no_attributes(&attributes)?;
                TagsetState::Tags
            }
            Some(TagsetState::Root) if name == "text" && self.tags_parsed && !self.text_parsed => {
                require_no_attributes(&attributes)?;
                TagsetState::Text
            }
            Some(TagsetState::Tags) if name == "tag" => {
                let priority = integer_prefix(
                    attributes
                        .get("priority")
                        .ok_or(TextTagsetError::InvalidFormat)?,
                    10,
                )?
                .0 as i32;
                let reference = reference(&mut attributes)?;
                let tag = match &reference {
                    TagsetReference::Name(name) => {
                        if self.names.contains(name) {
                            return Err(TextTagsetError::InvalidTag);
                        }
                        let mut target_name = name.clone();
                        if self.create_tags {
                            // GTK renames a clashing tag to the first free "name-N".
                            let mut suffix = 0;
                            while self.table.lookup(&target_name).is_some() {
                                suffix += 1;
                                target_name = format!("{name}-{suffix}");
                            }
                            if target_name != *name {
                                self.substitutions.insert(name.clone(), target_name.clone());
                            }
                        }
                        TextTag::new(Some(&target_name))?
                    }
                    TagsetReference::Anonymous(_) => TextTag::new(None)?,
                };
                self.current = Some(TagsetDefinition {
                    reference,
                    tag,
                    priority,
                    sequence: self.definitions.len(),
                });
                TagsetState::Tag
            }
            Some(TagsetState::Tag) if name == "attr" => {
                let property = attributes
                    .remove("name")
                    .ok_or(TextTagsetError::InvalidFormat)?;
                let kind = attributes
                    .remove("type")
                    .ok_or(TextTagsetError::InvalidFormat)?;
                let value = attributes
                    .remove("value")
                    .ok_or(TextTagsetError::InvalidFormat)?;
                require_no_attributes(&attributes)?;
                let tag = &self
                    .current
                    .as_ref()
                    .ok_or(TextTagsetError::InvalidTag)?
                    .tag;
                let expected_kind = match property.as_str() {
                    "foreground" | "background" | "paragraph-background" => "gchararray",
                    _ => match tag.get_property(&property)? {
                        TextTagValue::Text(_) => "gchararray",
                        TextTagValue::Color(_) => "GdkColor",
                        expected => property_string(expected)?.0,
                    },
                };
                if kind != expected_kind {
                    return Err(TextTagsetError::InvalidValue);
                }
                tag.set_property(&property, read_property(&kind, value)?)?;
                TagsetState::Attribute
            }
            Some(TagsetState::Text | TagsetState::ApplyTag) if name == "apply_tag" => {
                let reference = reference(&mut attributes)?;
                let body = match reference {
                    TagsetReference::Name(name) => {
                        let target = self.substitutions.get(&name).unwrap_or(&name);
                        if self.create_tags && !self.names.contains(target) {
                            return Err(TextTagsetError::InvalidTag);
                        }
                        let handle = self
                            .table
                            .lookup(target)
                            .ok_or(TextTagsetError::InvalidTag)?;
                        self.table.tag(handle)?
                    }
                    TagsetReference::Anonymous(id) if self.create_tags => self
                        .anonymous
                        .get(&id)
                        .cloned()
                        .ok_or(TextTagsetError::InvalidTag)?,
                    _ => return Err(TextTagsetError::InvalidTag),
                };
                let handle = body.admission().ok_or(TextTagsetError::InvalidTag)?;
                self.table.snapshot().entry(handle)?;
                self.active.push(handle);
                TagsetState::ApplyTag
            }
            Some(TagsetState::Text | TagsetState::ApplyTag) if name == "pixbuf" => {
                let index = attributes
                    .remove("index")
                    .ok_or(TextTagsetError::InvalidFormat)?;
                require_no_attributes(&attributes)?;
                let digits =
                    index.trim_start_matches(|character: char| character.is_ascii_whitespace());
                let digits = digits
                    .strip_prefix('+')
                    .or_else(|| digits.strip_prefix('-'))
                    .unwrap_or(digits);
                let index = if digits.as_bytes().first().is_some_and(u8::is_ascii_digit) {
                    integer_prefix(&index, 10)?.0 as i32
                } else {
                    0
                };
                let index = usize::try_from(index).map_err(|_| TextTagsetError::InvalidImage)?;
                let image = if let Some(image) = self.images.get(&index) {
                    image.clone()
                } else {
                    let section = self
                        .sections
                        .get(index + 1)
                        .ok_or(TextTagsetError::InvalidImage)?;
                    let image = pixdata(section)?;
                    self.images.insert(index, image.clone());
                    image
                };
                self.spans.push(TextTagsetSpan {
                    content: TextTagsetContent::Image(image),
                    tags: Vec::new(),
                });
                TagsetState::Pixbuf
            }
            _ => return Err(TextTagsetError::InvalidFormat),
        };
        self.states.push(state);
        Ok(())
    }

    fn end(&mut self) -> Result<(), TextTagsetError> {
        match self.states.pop().ok_or(TextTagsetError::InvalidFormat)? {
            TagsetState::Tag => {
                let definition = self.current.take().ok_or(TextTagsetError::InvalidTag)?;
                match &definition.reference {
                    TagsetReference::Name(_) => {
                        self.names.insert(
                            definition
                                .tag
                                .name()
                                .ok_or(TextTagsetError::InvalidTag)?
                                .to_string(),
                        );
                    }
                    TagsetReference::Anonymous(id) => {
                        self.anonymous.insert(*id, definition.tag.clone());
                    }
                }
                self.definitions.push(definition);
            }
            TagsetState::Tags => {
                self.tags_parsed = true;
                self.definitions.sort_unstable_by_key(|definition| {
                    (definition.priority, std::cmp::Reverse(definition.sequence))
                });
                if self.create_tags {
                    for definition in &self.definitions {
                        self.table.add(&definition.tag)?;
                    }
                }
            }
            TagsetState::Text => self.text_parsed = true,
            TagsetState::ApplyTag => {
                self.active.pop().ok_or(TextTagsetError::InvalidTag)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn text(&mut self, text: String) -> Result<(), TextTagsetError> {
        if !matches!(
            self.states.last(),
            Some(TagsetState::Text | TagsetState::ApplyTag)
        ) {
            return if text.bytes().all(|byte| byte.is_ascii_whitespace()) {
                Ok(())
            } else {
                Err(TextTagsetError::InvalidFormat)
            };
        }
        if !text.is_empty() {
            self.spans.push(TextTagsetSpan {
                content: TextTagsetContent::Text(text),
                tags: self.active.iter().rev().copied().collect(),
            });
        }
        Ok(())
    }
}

// Definitions commit at </tags>, so malformed later text keeps that prefix; text and images stay
// staged until the markup succeeds. Repeated images share storage.
pub(crate) fn deserialize_gtk_text_tagset(
    table: &TextTagTable,
    bytes: &[u8],
    create_tags: bool,
) -> Result<TextTagsetDocument, TextTagsetError> {
    let sections = tagset_sections(bytes)?;
    let (text, invalid_utf8) = match std::str::from_utf8(sections[0]) {
        Ok(text) => (text, false),
        Err(error) => (
            std::str::from_utf8(&sections[0][..error.valid_up_to()])
                .map_err(|_| TextTagsetError::InvalidCharacter)?,
            true,
        ),
    };
    let mut parser = crate::xml::MarkupParser::new(text, usize::MAX, usize::MAX, usize::MAX)?;
    let mut reader = TagsetReader {
        table,
        create_tags,
        sections,
        states: Vec::new(),
        tags_parsed: false,
        text_parsed: false,
        current: None,
        definitions: Vec::new(),
        names: BTreeSet::new(),
        substitutions: BTreeMap::new(),
        anonymous: BTreeMap::new(),
        active: Vec::new(),
        images: BTreeMap::new(),
        spans: Vec::new(),
    };
    while let Some(event) = parser.next_event()? {
        match event {
            crate::xml::MarkupEvent::Start { name, attributes } => {
                reader.start(&name, attributes)?
            }
            crate::xml::MarkupEvent::End(name) => {
                drop(name);
                reader.end()?;
            }
            crate::xml::MarkupEvent::Text(text) => reader.text(text)?,
        }
    }
    if invalid_utf8 {
        return Err(TextTagsetError::InvalidCharacter);
    }
    if !reader.states.is_empty() {
        return Err(TextTagsetError::InvalidFormat);
    }
    Ok(TextTagsetDocument {
        spans: reader.spans,
    })
}

fn write_tag_reference(
    writer: &mut TagsetWriter,
    entry: &TextTagEntry,
    anonymous: Option<usize>,
) -> Result<(), TextTagsetError> {
    if let Some(name) = entry.tag.name.as_deref() {
        writer.text("name=\"");
        writer.escaped(name)?;
    } else {
        writer.text("id=\"");
        writer.text(&anonymous.ok_or(TextTagsetError::InvalidTag)?.to_string());
    }
    writer.text("\"");
    Ok(())
}

fn write_tag(
    writer: &mut TagsetWriter,
    entry: &TextTagEntry,
    anonymous: Option<usize>,
) -> Result<(), TextTagsetError> {
    writer.text("  <tag ");
    write_tag_reference(writer, entry, anonymous)?;
    writer.text(&format!(" priority=\"{}\">\n", entry.priority));
    let style: &TextTagStyle = &entry.tag.style;
    for &name in TAG_PROPERTIES {
        let color = matches!(name, "foreground-gdk" | "background-gdk");
        let flag = match name {
            "foreground-gdk" => "foreground-set".to_owned(),
            "background-gdk" => "background-set".to_owned(),
            _ => format!("{name}-set"),
        };
        if !matches!(style.get_property(&flag)?, TextTagValue::Bool(true)) {
            continue;
        }
        let value = style.get_property(name)?;
        if !color && property_is_default(name, &value) {
            continue;
        }
        let (kind, value) = property_string(value)?;
        writer.text("   <attr name=\"");
        writer.escaped(name)?;
        writer.text("\" type=\"");
        writer.escaped(kind)?;
        writer.text("\" value=\"");
        writer.escaped(&value)?;
        writer.text("\" />\n");
    }
    writer.text("  </tag>\n");
    Ok(())
}

struct TagsetOpenTags {
    opened: Vec<usize>,
    current: Vec<usize>,
    anonymous: Vec<Option<usize>>,
    used: BTreeSet<usize>,
    next_anonymous: usize,
}

impl TagsetOpenTags {
    fn new(tags: usize) -> Self {
        Self {
            opened: Vec::new(),
            current: Vec::new(),
            anonymous: vec![None; tags],
            used: BTreeSet::new(),
            next_anonymous: 0,
        }
    }

    fn synchronize(
        &mut self,
        writer: &mut TagsetWriter,
        tags: &[TextTagEntry],
        active: &BTreeSet<usize>,
    ) -> Result<(), TextTagsetError> {
        self.current.clear();
        self.current.extend(active.iter().copied());
        let prefix = self
            .current
            .iter()
            .zip(&self.opened)
            .take_while(|(a, b)| a == b)
            .count();
        for _ in prefix..self.opened.len() {
            writer.text("</apply_tag>");
        }
        self.opened.truncate(prefix);
        for &index in &self.current[prefix..] {
            if tags[index].tag.name.is_none() && self.anonymous[index].is_none() {
                self.anonymous[index] = Some(self.next_anonymous);
                self.next_anonymous += 1;
            }
            writer.text("<apply_tag ");
            write_tag_reference(writer, &tags[index], self.anonymous[index])?;
            writer.text(">");
            self.opened.push(index);
            self.used.insert(index);
        }
        Ok(())
    }

    fn close(&self, writer: &mut TagsetWriter) {
        for _ in &self.opened {
            writer.text("</apply_tag>");
        }
    }
}

fn write_pixbuf(writer: &mut TagsetWriter, pixels: &ImagePixels) -> Result<(), TextTagsetError> {
    let dimensions = pixels.dimensions();
    let width = dimensions.width();
    let height = dimensions.height();
    let channels = if pixels.has_alpha() {
        RGBA_CHANNEL_BYTES
    } else {
        RGB_CHANNEL_BYTES
    };
    let rowstride = width
        .checked_mul(channels)
        .ok_or(TextTagsetError::Capacity)?;
    let length = usize::try_from(rowstride)
        .ok()
        .and_then(|stride| {
            usize::try_from(height)
                .ok()
                .and_then(|height| stride.checked_mul(height))
        })
        .and_then(|size| size.checked_add(PIXDATA_HEADER_BYTES))
        .ok_or(TextTagsetError::Capacity)?;
    if width == 0 || height == 0 {
        return Err(TextTagsetError::InvalidImage);
    }
    let kind = if pixels.has_alpha() {
        PIXDATA_RGBA
    } else {
        PIXDATA_RGB
    };
    writer.section_header(TAGSET_PIXBUF_SECTION, length)?;
    for field in [
        PIXDATA_MAGIC,
        u32::try_from(length).map_err(|_| TextTagsetError::Capacity)?,
        PIXDATA_ENCODING_RAW | PIXDATA_SAMPLE_WIDTH_8 | kind,
        rowstride,
        width,
        height,
    ] {
        writer.bytes(&field.to_be_bytes());
    }
    for pixel in pixels.surface().pixels() {
        writer.bytes(&[pixel.red, pixel.green, pixel.blue]);
        if pixels.has_alpha() {
            writer.bytes(&[pixel.alpha]);
        }
    }
    Ok(())
}

/// Serialize one scalar range of an immutable image using native 0001 sections and raw RGB(A)
/// pixdata. Equivalent spans use deterministic priority order.
pub fn serialize_gtk_text_tagset(
    snapshot: &TextBufferSnapshot,
    range: Range<usize>,
) -> Result<Vec<u8>, TextTagsetError> {
    if range.start > range.end || range.end > snapshot.character_count() {
        return Err(TextTagsetError::InvalidRange);
    }
    let tags = snapshot.tag_table().entries();
    let indices: BTreeMap<TextTagHandle, usize> = tags
        .iter()
        .enumerate()
        .map(|(index, entry)| (entry.handle, index))
        .collect();
    let mut events = Vec::with_capacity(snapshot.tag_intervals().len() * 2);
    for interval in snapshot.tag_intervals() {
        let start = interval.range.start.max(range.start);
        let end = interval.range.end.min(range.end);
        if start < end {
            let index = *indices
                .get(&interval.tag)
                .ok_or(TextTagsetError::InvalidTag)?;
            events.push((start, true, index));
            events.push((end, false, index));
        }
    }
    events.sort_unstable();
    let mut active = BTreeSet::new();
    let mut stack = TagsetOpenTags::new(tags.len());
    let mut event = 0;
    let mut images: Vec<Arc<ImagePixels>> = Vec::new();
    let objects = snapshot.embedded_objects();
    let mut object = objects.partition_point(|slot| slot.offset < range.start);
    let mut body = TagsetWriter::new();
    body.text("<text>");
    if range.is_empty() {
        for interval in snapshot.tag_intervals() {
            if interval.range.start <= range.start && range.start < interval.range.end {
                active.insert(
                    *indices
                        .get(&interval.tag)
                        .ok_or(TextTagsetError::InvalidTag)?,
                );
            }
        }
        stack.synchronize(&mut body, tags, &active)?;
    }
    for (offset, character) in snapshot
        .text()
        .chars()
        .enumerate()
        .skip(range.start)
        .take(range.end - range.start)
    {
        if events.get(event).is_some_and(|change| change.0 == offset) {
            while let Some(&(_, add, tag)) = events.get(event).filter(|change| change.0 == offset) {
                if add {
                    active.insert(tag);
                } else {
                    active.remove(&tag);
                }
                event += 1;
            }
            stack.synchronize(&mut body, tags, &active)?;
        }
        let image = objects.get(object).filter(|slot| slot.offset == offset);
        if let Some(slot) = image {
            object += 1;
            if let TextEmbeddedObject::Image(pixels) = &slot.object {
                body.text(&format!("<pixbuf index=\"{}\" />", images.len()));
                images.push(pixels.clone());
                continue;
            }
        }
        body.character(character)?;
    }
    stack.close(&mut body);
    body.text("</text>\n</text_view_markup>\n");
    let mut table = TagsetWriter::new();
    table.text(" <text_view_markup>\n <tags>\n");
    for &index in &stack.used {
        write_tag(&mut table, &tags[index], stack.anonymous[index])?;
    }
    table.text(" </tags>\n");
    let mut output = TagsetWriter::new();
    let contents_length = table
        .0
        .len()
        .checked_add(body.0.len())
        .ok_or(TextTagsetError::Capacity)?;
    output.section_header(TAGSET_CONTENTS_SECTION, contents_length)?;
    output.bytes(&table.0);
    output.bytes(&body.0);
    for image in images {
        write_pixbuf(&mut output, &image)?;
    }
    Ok(output.0)
}
