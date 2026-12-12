//! Module: hex_toolkit.text_markup
//! Purpose: Decode rich text into owned text, style runs and optional links.
//! Created: 2026-10-28
//! Architecture: The shared XML arena owns lexical/entity validation. TextBuffer
//! consumes scalar-qualified tags; Label consumes the same byte-qualified styles,
//! links and mnemonic locations. Text extraction retains line-height/script ranges;
//! buffer adaptation resolves active attribute groups before creating TextTags.
//! No external entities or callback execution occur.
//! Provenance: Pango1.56.4 markup.c; independently written Rust traversal and values.

use crate::color::GdkRgba;
use crate::gdk_values::GdkColor;
use crate::text_attributes::{
    TEXT_FONT_SCALE, TextAttributeError, TextAttributeKey, TextFontDescriptionValue, TextTagStyle,
    TextTagValue, TextUnderline,
};
use crate::xml::{Xml, XmlContent, XmlError};
use std::collections::BTreeMap;
use std::ops::Range;
use std::rc::Rc;

const MARKUP_OPEN: &str = "<markup>";
const MARKUP_CLOSE: &str = "</markup>";
const SIZE_SCALE_STEP: f64 = 1.2;
const COLOR_COMPONENT_MAX: u32 = u16::MAX as u32;
const SCRIPT_ENUM_NONE: i32 = 0;
const SCRIPT_ENUM_SUPERSCRIPT: i32 = 1;
const SCRIPT_ENUM_SUBSCRIPT: i32 = 2;
const SCRIPT_ENUM_SMALL_CAPS: i32 = 3;
const GRAVITY_ENUM_AUTO: i32 = 4;
const MARKUP_SUBNORMAL_DENOMINATOR_BITS: u32 = (f64::MANTISSA_DIGITS as i32 - f64::MIN_EXP) as u32;
const MARKUP_DECIMAL_RADIX: u16 = 10;
const MARKUP_BINARY_TO_DECIMAL_FACTOR: u16 = MARKUP_DECIMAL_RADIX / 2;
const MARKUP_HEX_RADIX: u32 = 16;
const MARKUP_HEX_DIGIT_BITS: i64 = MARKUP_HEX_RADIX.ilog2() as i64;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TextMarkupOptions {
    pub accelerator_marker: Option<char>,
    pub allow_links: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextMarkupRun {
    pub bytes: Range<usize>,
    pub style: Rc<TextTagStyle>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMarkupLink {
    pub bytes: Range<usize>,
    pub uri: String,
    pub title: Option<String>,
}

// Line heights retain Pango units or a relative factor without guessing font
// metrics. Opening-order ranges can overlap; styled painting still refuses them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TextMarkupLineHeight {
    Factor(f64),
    Absolute(i32),
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextMarkupLineHeightAttribute {
    pub bytes: Range<usize>,
    pub height: TextMarkupLineHeight,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextMarkupFontScale {
    None,
    Superscript,
    Subscript,
    SmallCaps,
    Numeric(i32),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TextMarkupBaselineShift {
    None,
    Superscript,
    Subscript,
    PangoUnits(i32),
    Numeric(i32),
}

// Ranges keep opening order and may overlap; an absent attribute differs from explicit None.
// Numeric keeps unnamed enum values; PangoUnits is an absolute shift outside TEXT_FONT_SCALE.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TextMarkupScriptAttribute {
    pub bytes: Range<usize>,
    pub font_scale: Option<TextMarkupFontScale>,
    pub baseline_shift: Option<TextMarkupBaselineShift>,
}

#[derive(Clone, Copy)]
enum TextMarkupMode {
    Styled,
    Text,
    Buffer,
}

#[derive(Debug)]
pub enum TextMarkupError {
    Limit,
    Xml { offset: usize, reason: &'static str },
    UnknownElement(String),
    UnknownAttribute(String),
    DuplicateAttribute(String),
    InvalidAttribute(String),
    UnsupportedAttribute(String),
    NestedLink,
    Attributes(TextAttributeError),
}

impl std::fmt::Display for TextMarkupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "text markup: {self:?}")
    }
}

impl std::error::Error for TextMarkupError {}

impl From<TextAttributeError> for TextMarkupError {
    fn from(error: TextAttributeError) -> Self {
        Self::Attributes(error)
    }
}

impl From<XmlError> for TextMarkupError {
    fn from(error: XmlError) -> Self {
        match error {
            XmlError::Xml { offset, reason } => Self::Xml { offset, reason },
            _ => Self::Limit,
        }
    }
}

// Runs are nonoverlapping styled UTF-8 ranges; unstyled gaps remain plain. Mnemonic positions
// are Unicode scalar offsets; byte ranges remain available without re-encoding.
#[derive(Clone, Debug)]
pub struct TextMarkup {
    text: String,
    runs: Vec<TextMarkupRun>,
    links: Vec<TextMarkupLink>,
    scripts: Vec<TextMarkupScriptAttribute>,
    line_heights: Vec<TextMarkupLineHeightAttribute>,
    buffer_attributes: Vec<BufferAttributeGroup>,
    buffer_terminal_interval: bool,
    underlines: Vec<usize>,
    mnemonic_bytes: Vec<Range<usize>>,
    accelerator: Option<char>,
    scalars: usize,
}

impl TextMarkup {
    pub fn parse(input: &str) -> Result<Self, TextMarkupError> {
        Self::parse_with_options(input, TextMarkupOptions::default())
    }

    pub fn parse_with_options(
        input: &str,
        options: TextMarkupOptions,
    ) -> Result<Self, TextMarkupError> {
        Self::parse_mode(input, options, TextMarkupMode::Styled)
    }

    // Buffer tags replace all font fields with the active FONT_DESC after font attributes;
    // ignored layout attributes still split iterator ranges. Not renderable Pango output.
    pub(crate) fn parse_for_buffer(input: &str) -> Result<Self, TextMarkupError> {
        let mut parsed =
            Self::parse_mode(input, TextMarkupOptions::default(), TextMarkupMode::Buffer)?;
        if parsed.buffer_attributes.is_empty() {
            return Ok(parsed);
        }
        parsed.buffer_terminal_interval = !parsed.text.is_empty()
            && parsed
                .buffer_attributes
                .iter()
                .any(|group| group.bytes.end == parsed.text.len());
        let mut boundaries = vec![0, parsed.text.len()];
        for group in &parsed.buffer_attributes {
            boundaries.extend([group.bytes.start, group.bytes.end]);
        }
        boundaries.sort_unstable();
        boundaries.dedup();
        let mut runs = Vec::with_capacity(boundaries.len().saturating_sub(1));
        let mut active: Vec<usize> = Vec::new();
        let mut next = 0;
        for edges in boundaries.windows(2) {
            let bytes = edges[0]..edges[1];
            active.retain(|index| parsed.buffer_attributes[*index].bytes.end > bytes.start);
            while let Some(group) = parsed.buffer_attributes.get(next) {
                if group.bytes.start > bytes.start {
                    break;
                }
                if group.bytes.end > bytes.start {
                    active.push(next);
                }
                next += 1;
            }
            let mut style = TextTagStyle::default();
            let mut description = None;
            for index in &active {
                let group = &parsed.buffer_attributes[*index];
                for field in &group.suppressed {
                    style.ignore_markup_attribute(*field)?;
                }
                style.overwrite_markup_attributes(&group.style)?;
                if let Some(font) = &group.font_description {
                    description = Some(font);
                }
            }
            if let Some(font) = description {
                style.set_font_description_value(Some(font))?;
            }
            runs.push(TextMarkupRun {
                bytes,
                style: Rc::new(style),
            });
        }
        parsed.runs = runs;
        Ok(parsed)
    }

    pub(crate) fn buffer_has_terminal_interval(&self) -> bool {
        self.buffer_terminal_interval
    }

    // Text extraction validates the same markup but produces no style runs: font-relative
    // scripts and line heights are kept as attributes instead.
    pub fn parse_for_text(input: &str) -> Result<Self, TextMarkupError> {
        Self::parse_for_text_with_options(input, TextMarkupOptions::default())
    }

    pub fn parse_for_text_with_options(
        input: &str,
        options: TextMarkupOptions,
    ) -> Result<Self, TextMarkupError> {
        Self::parse_mode(input, options, TextMarkupMode::Text)
    }

    fn parse_mode(
        input: &str,
        options: TextMarkupOptions,
        mode: TextMarkupMode,
    ) -> Result<Self, TextMarkupError> {
        let document = Xml::parse_markup(&format!("{MARKUP_OPEN}{input}{MARKUP_CLOSE}"))?;
        let mut output = Self {
            text: String::new(),
            runs: Vec::new(),
            links: Vec::new(),
            scripts: Vec::new(),
            line_heights: Vec::new(),
            buffer_attributes: Vec::new(),
            buffer_terminal_interval: false,
            underlines: Vec::new(),
            mnemonic_bytes: Vec::new(),
            accelerator: None,
            scalars: 0,
        };
        output.walk(
            &document,
            document.root,
            Rc::new(TextTagStyle::default()),
            options,
            false,
            mode,
            BufferFontSizeState::default(),
        )?;
        Ok(output)
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn into_text(self) -> String {
        self.text
    }

    pub fn script_attributes(&self) -> &[TextMarkupScriptAttribute] {
        &self.scripts
    }

    pub fn runs(&self) -> &[TextMarkupRun] {
        &self.runs
    }

    pub fn links(&self) -> &[TextMarkupLink] {
        &self.links
    }

    pub fn line_height_attributes(&self) -> &[TextMarkupLineHeightAttribute] {
        &self.line_heights
    }

    pub fn underline_positions(&self) -> &[usize] {
        &self.underlines
    }

    pub fn mnemonic_byte_ranges(&self) -> &[Range<usize>] {
        &self.mnemonic_bytes
    }

    pub fn accelerator(&self) -> Option<char> {
        self.accelerator
    }

    pub fn scalar_count(&self) -> usize {
        self.scalars
    }

    fn walk(
        &mut self,
        document: &Xml,
        index: usize,
        inherited: Rc<TextTagStyle>,
        options: TextMarkupOptions,
        inside_link: bool,
        mode: TextMarkupMode,
        mut buffer_size: BufferFontSizeState,
    ) -> Result<(), TextMarkupError> {
        let node = &document.nodes[index];
        let is_link = options.allow_links && node.name == "a";
        let mut style = if matches!(mode, TextMarkupMode::Buffer) {
            TextTagStyle::default()
        } else {
            (*inherited).clone()
        };
        let mut link = None;
        let mut script = None;
        let mut line_height = None;
        let mut buffer_description = None;
        let mut buffer_group = None;
        let mut buffer_suppressed = Vec::new();
        let buffer_attributes = matches!(mode, TextMarkupMode::Buffer)
            && match node.name.as_str() {
                "span" => !node.attributes.is_empty(),
                "b" | "i" | "s" | "u" | "tt" | "big" | "small" | "sub" | "sup" => true,
                _ => false,
            };
        match node.name.as_str() {
            "markup" => no_attributes(&node.attributes)?,
            "span" => {
                let mut attributes = apply_span(&mut style, &node.attributes, mode)?;
                if matches!(mode, TextMarkupMode::Buffer) {
                    buffer_description = attributes.font_description.clone();
                    buffer_suppressed = std::mem::take(&mut attributes.buffer_suppressed);
                    if let Some(description) = &buffer_description {
                        buffer_size.set_absolute_size(description.description.size);
                    }
                    if let Some(request) = attributes.buffer_size_request {
                        buffer_size.apply(request, &mut style, &mut buffer_suppressed)?;
                    }
                }
                if let Some(height) = attributes.line_height {
                    if matches!(mode, TextMarkupMode::Styled) {
                        return Err(TextMarkupError::UnsupportedAttribute(
                            "line_height".to_owned(),
                        ));
                    }
                    line_height = Some(self.open_line_height(height));
                }
                if attributes.font_scale.is_some() || attributes.baseline_shift.is_some() {
                    if matches!(mode, TextMarkupMode::Styled) {
                        return Err(TextMarkupError::UnsupportedAttribute(
                            "baseline_shift/font_scale".to_owned(),
                        ));
                    }
                    script =
                        Some(self.open_script(attributes.font_scale, attributes.baseline_shift));
                }
            }
            "b" | "i" | "s" | "u" | "tt" | "big" | "small" => {
                no_attributes(&node.attributes)?;
                if !matches!(mode, TextMarkupMode::Text) {
                    match node.name.as_str() {
                        "b" => style.set_property(
                            "weight",
                            crate::text_attributes::parse_font_property("weight", "bold")?,
                        )?,
                        "i" => style.set_property(
                            "style",
                            TextTagValue::Style(crate::text_attributes::TextFontStyle::Italic),
                        )?,
                        "s" => style.set_property("strikethrough", TextTagValue::Bool(true))?,
                        "u" => style.set_property(
                            "underline",
                            TextTagValue::Underline(TextUnderline::Single),
                        )?,
                        "tt" => style.set_property(
                            "family",
                            TextTagValue::Text(Some("monospace".to_owned())),
                        )?,
                        "big" | "small" => {
                            let delta = if node.name == "big" { 1 } else { -1 };
                            if matches!(mode, TextMarkupMode::Buffer) {
                                buffer_size.apply(
                                    MarkupSizeRequest::Relative(delta),
                                    &mut style,
                                    &mut buffer_suppressed,
                                )?;
                            } else {
                                style.set_property(
                                    "scale",
                                    TextTagValue::F64(markup_scale_factor(
                                        delta,
                                        style.values.font_scale,
                                    )),
                                )?;
                            }
                        }
                        _ => unreachable!(),
                    }
                }
            }
            "sub" | "sup" => {
                no_attributes(&node.attributes)?;
                if matches!(mode, TextMarkupMode::Styled) {
                    return Err(TextMarkupError::UnsupportedAttribute(node.name.clone()));
                }
                let (font_scale, baseline_shift) = if node.name == "sub" {
                    (
                        TextMarkupFontScale::Subscript,
                        TextMarkupBaselineShift::Subscript,
                    )
                } else {
                    (
                        TextMarkupFontScale::Superscript,
                        TextMarkupBaselineShift::Superscript,
                    )
                };
                script = Some(self.open_script(Some(font_scale), Some(baseline_shift)));
            }
            "a" if is_link => {
                if inside_link {
                    return Err(TextMarkupError::NestedLink);
                }
                for name in node.attributes.keys() {
                    if !matches!(name.as_str(), "href" | "title") {
                        return Err(TextMarkupError::UnknownAttribute(name.clone()));
                    }
                }
                let uri = node
                    .attributes
                    .get("href")
                    .ok_or_else(|| TextMarkupError::InvalidAttribute("href".to_owned()))?;
                let title = node.attributes.get("title").cloned();
                link = Some((self.text.len(), uri.clone(), title));
            }
            _ => return Err(TextMarkupError::UnknownElement(node.name.clone())),
        }
        let style = if matches!(mode, TextMarkupMode::Buffer) {
            if buffer_attributes {
                buffer_group = Some(self.open_buffer_attributes(
                    Rc::new(style),
                    buffer_description,
                    buffer_suppressed,
                ));
            }
            inherited
        } else if style == *inherited {
            inherited
        } else {
            Rc::new(style)
        };
        for content in &node.content {
            match content {
                XmlContent::Text(bytes) => self.append(
                    &node.text[bytes.clone()],
                    style.clone(),
                    options.accelerator_marker,
                )?,
                XmlContent::Child(child) => self.walk(
                    document,
                    *child,
                    style.clone(),
                    options,
                    inside_link || is_link,
                    mode,
                    buffer_size,
                )?,
            }
        }
        if let Some(index) = script {
            self.scripts[index].bytes.end = self.text.len();
        }
        if let Some(index) = line_height {
            self.line_heights[index].bytes.end = self.text.len();
        }
        if let Some(index) = buffer_group {
            self.buffer_attributes[index].bytes.end = self.text.len();
        }
        if let Some((start, uri, title)) = link {
            self.links.push(TextMarkupLink {
                bytes: start..self.text.len(),
                uri,
                title,
            });
        }
        Ok(())
    }

    fn open_buffer_attributes(
        &mut self,
        style: Rc<TextTagStyle>,
        font_description: Option<Rc<TextFontDescriptionValue>>,
        suppressed: Vec<TextAttributeKey>,
    ) -> usize {
        self.buffer_attributes.push(BufferAttributeGroup {
            bytes: self.text.len()..self.text.len(),
            style,
            font_description,
            suppressed,
        });
        self.buffer_attributes.len() - 1
    }

    fn open_line_height(&mut self, height: TextMarkupLineHeight) -> usize {
        self.line_heights.push(TextMarkupLineHeightAttribute {
            bytes: self.text.len()..self.text.len(),
            height,
        });
        self.line_heights.len() - 1
    }

    fn open_script(
        &mut self,
        font_scale: Option<TextMarkupFontScale>,
        baseline_shift: Option<TextMarkupBaselineShift>,
    ) -> usize {
        self.scripts.push(TextMarkupScriptAttribute {
            bytes: self.text.len()..self.text.len(),
            font_scale,
            baseline_shift,
        });
        self.scripts.len() - 1
    }

    fn append(
        &mut self,
        text: &str,
        style: Rc<TextTagStyle>,
        marker: Option<char>,
    ) -> Result<(), TextMarkupError> {
        let mut chars = text.chars().peekable();
        while let Some(character) = chars.next() {
            if Some(character) == marker {
                if let Some(next) = chars.next() {
                    if Some(next) == marker {
                        self.push(next, style.clone(), false)?;
                    } else {
                        self.push(next, style.clone(), true)?;
                    }
                    continue;
                }
            }
            self.push(character, style.clone(), false)?;
        }
        Ok(())
    }

    fn push(
        &mut self,
        character: char,
        style: Rc<TextTagStyle>,
        mnemonic: bool,
    ) -> Result<(), TextMarkupError> {
        let start = self.text.len();
        self.text.push(character);
        let end = self.text.len();
        let style = if mnemonic {
            self.underlines.push(self.scalars);
            self.mnemonic_bytes.push(start..end);
            self.accelerator.get_or_insert(character);
            let mut mnemonic_style = (*style).clone();
            mnemonic_style
                .set_property("underline", TextTagValue::Underline(TextUnderline::Low))?;
            Rc::new(mnemonic_style)
        } else {
            style
        };
        self.scalars += 1;
        if style.is_empty() {
            return Ok(());
        }
        if let Some(last) = self.runs.last_mut() {
            if last.bytes.end == start && (Rc::ptr_eq(&last.style, &style) || *last.style == *style)
            {
                last.bytes.end = end;
                return Ok(());
            }
        }
        self.runs.push(TextMarkupRun {
            bytes: start..end,
            style,
        });
        Ok(())
    }
}

fn no_attributes(attributes: &BTreeMap<String, String>) -> Result<(), TextMarkupError> {
    if let Some(name) = attributes.keys().next() {
        return Err(TextMarkupError::UnknownAttribute(name.clone()));
    }
    Ok(())
}

fn canonical_attribute(name: &str) -> &str {
    match name {
        "font" | "font_desc" => "font-desc",
        "face" | "font_family" => "family",
        "font_size" => "size",
        "font_style" => "style",
        "font_weight" => "weight",
        "font_variant" => "variant",
        "font_stretch" => "stretch",
        "color" | "fgcolor" => "foreground",
        "bgcolor" => "background",
        "fgalpha" => "alpha",
        "bgalpha" => "background_alpha",
        name => name,
    }
}

#[derive(Clone, Debug)]
struct BufferAttributeGroup {
    bytes: Range<usize>,
    style: Rc<TextTagStyle>,
    font_description: Option<Rc<TextFontDescriptionValue>>,
    suppressed: Vec<TextAttributeKey>,
}

#[derive(Clone, Default)]
struct SpanProperties {
    font_scale: Option<TextMarkupFontScale>,
    baseline_shift: Option<TextMarkupBaselineShift>,
    line_height: Option<TextMarkupLineHeight>,
    font_description: Option<Rc<TextFontDescriptionValue>>,
    buffer_size_request: Option<MarkupSizeRequest>,
    buffer_suppressed: Vec<TextAttributeKey>,
}

fn apply_span(
    style: &mut TextTagStyle,
    attributes: &BTreeMap<String, String>,
    mode: TextMarkupMode,
) -> Result<SpanProperties, TextMarkupError> {
    let mut canonical = BTreeMap::new();
    for (name, value) in attributes {
        let normalized = name.replace('-', "_");
        let name = canonical_attribute(&normalized).to_owned();
        if canonical.insert(name.clone(), value.as_str()).is_some() {
            return Err(TextMarkupError::DuplicateAttribute(name.to_owned()));
        }
    }
    if matches!(mode, TextMarkupMode::Text) {
        return validate_text_span(&mut canonical);
    }
    let font_description = canonical
        .remove("font-desc")
        .map(TextFontDescriptionValue::from_string)
        .transpose()?
        .map(Rc::new);
    if !matches!(mode, TextMarkupMode::Buffer) {
        if let Some(description) = &font_description {
            let mut merged = style.font_description_value();
            merged.merge(description, true);
            style.set_font_description_value(Some(&merged))?;
        }
    }
    let mut buffer_size_request = None;
    let mut buffer_suppressed = Vec::new();
    for name in [
        "family",
        "size",
        "style",
        "weight",
        "variant",
        "stretch",
        "foreground",
        "background",
        "underline",
        "underline_color",
        "strikethrough",
        "strikethrough_color",
        "rise",
        "fallback",
        "lang",
        "letter_spacing",
        "font_features",
    ] {
        let Some(value) = canonical.remove(name) else {
            continue;
        };
        let (property, parsed) = match name {
            "family" => ("family", TextTagValue::Text(Some(value.to_owned()))),
            "size" => {
                if matches!(mode, TextMarkupMode::Buffer) {
                    buffer_size_request = Some(parse_size_request(value)?);
                } else {
                    set_size(style, value)?;
                }
                continue;
            }
            "style" | "weight" | "variant" | "stretch" => (
                name,
                crate::text_attributes::parse_font_property(name, value)?,
            ),
            "foreground" | "background" | "underline_color" | "strikethrough_color" => (
                match name {
                    "foreground" => "foreground-rgba",
                    "background" => "background-rgba",
                    "underline_color" => "underline-rgba",
                    _ => "strikethrough-rgba",
                },
                TextTagValue::Rgba(Some(parse_color(
                    value,
                    matches!(name, "foreground" | "background"),
                )?)),
            ),
            "strikethrough" | "fallback" => (name, TextTagValue::Bool(parse_bool(value)?)),
            "underline" => {
                let Some(underline) = parse_underline_value(value)? else {
                    if matches!(mode, TextMarkupMode::Buffer) {
                        buffer_suppressed.push(TextAttributeKey::Underline);
                        continue;
                    }
                    return Err(TextMarkupError::UnsupportedAttribute(
                        "underline".to_owned(),
                    ));
                };
                ("underline", TextTagValue::Underline(underline))
            }
            "rise" => ("rise", TextTagValue::I32(parse_length(value)?)),
            "lang" => ("language", TextTagValue::Text(Some(value.to_owned()))),
            "letter_spacing" => ("letter-spacing", TextTagValue::I32(parse_integer(value)?)),
            "font_features" => ("font-features", TextTagValue::Text(Some(value.to_owned()))),
            _ => unreachable!(),
        };
        if matches!(mode, TextMarkupMode::Buffer) {
            let suppressed = match &parsed {
                TextTagValue::Style(crate::text_attributes::TextFontStyle::Other(_)) => {
                    Some(TextAttributeKey::Style)
                }
                TextTagValue::Variant(crate::text_attributes::TextFontVariant::Other(_)) => {
                    Some(TextAttributeKey::Variant)
                }
                TextTagValue::Stretch(crate::text_attributes::TextFontStretch::Other(_)) => {
                    Some(TextAttributeKey::Stretch)
                }
                _ => None,
            };
            if let Some(field) = suppressed {
                buffer_suppressed.push(field);
                continue;
            }
        }
        if let TextTagValue::Rgba(value) = parsed {
            style.set_markup_rgba(property, value)?;
        } else {
            style.set_property(property, parsed)?;
        }
    }
    for (name, property, foreground) in [
        ("alpha", "foreground-rgba", true),
        ("background_alpha", "background-rgba", false),
    ] {
        if let Some(value) = canonical.remove(name) {
            let alpha = parse_alpha(value)?;
            let color = if foreground {
                style.values.foreground
            } else {
                style.values.background
            };
            let Some(color) = color else {
                if !matches!(mode, TextMarkupMode::Styled) {
                    continue;
                }
                return Err(TextMarkupError::UnsupportedAttribute(
                    "alpha without explicit color".to_owned(),
                ));
            };
            let [red, green, blue] = color.channels();
            let mut color = GdkRgba::new(red, green, blue, color.alpha());
            color.alpha = f64::from(alpha) / f64::from(u16::MAX);
            style.set_markup_rgba(property, Some(color))?;
        }
    }
    let span = SpanProperties {
        font_description,
        buffer_size_request,
        buffer_suppressed,
        line_height: canonical
            .remove("line_height")
            .map(parse_line_height)
            .transpose()?,
        baseline_shift: canonical
            .remove("baseline_shift")
            .map(parse_baseline_shift)
            .transpose()?,
        font_scale: canonical
            .remove("font_scale")
            .map(parse_font_scale)
            .transpose()?,
    };
    if !matches!(mode, TextMarkupMode::Styled) {
        validate_ignored_layout_attributes(&mut canonical)?;
    }
    if let Some(name) = canonical.keys().next() {
        return Err(TextMarkupError::UnsupportedAttribute(name.clone()));
    }
    Ok(span)
}

// Text extraction validates font attributes without resolving a font. Pango always accepts a
// font-description string; unknown words become family text, not markup errors.
fn validate_text_span(
    attributes: &mut BTreeMap<String, &str>,
) -> Result<SpanProperties, TextMarkupError> {
    for name in ["font-desc", "family", "lang", "font_features"] {
        attributes.remove(name);
    }
    for name in ["style", "weight", "variant", "stretch"] {
        if let Some(value) = attributes.remove(name) {
            if crate::text_attributes::parse_font_property(name, value).is_err()
                && parse_enum_integer(value).is_none()
            {
                return Err(TextMarkupError::InvalidAttribute(name.to_owned()));
            }
        }
    }
    if let Some(value) = attributes.remove("size") {
        let integer_size = parse_length(value).is_ok_and(|size| size > 0);
        if !integer_size
            && !matches!(
                value,
                "smaller"
                    | "larger"
                    | "xx-small"
                    | "x-small"
                    | "small"
                    | "medium"
                    | "large"
                    | "x-large"
                    | "xx-large"
            )
        {
            let percent = value
                .strip_suffix('%')
                .ok_or_else(|| TextMarkupError::InvalidAttribute("size".to_owned()))?;
            if !(parse_markup_float(percent)? > 0.0) {
                return Err(TextMarkupError::InvalidAttribute("size".to_owned()));
            }
        }
    }
    for name in [
        "foreground",
        "background",
        "underline_color",
        "strikethrough_color",
    ] {
        if let Some(value) = attributes.remove(name) {
            parse_color(value, matches!(name, "foreground" | "background"))?;
        }
    }
    if let Some(value) = attributes.remove("underline") {
        parse_underline_value(value)?;
    }
    for name in ["strikethrough", "fallback"] {
        if let Some(value) = attributes.remove(name) {
            parse_bool(value)?;
        }
    }
    for name in ["alpha", "background_alpha"] {
        if let Some(value) = attributes.remove(name) {
            parse_alpha(value)?;
        }
    }
    if let Some(value) = attributes.remove("rise") {
        parse_length(value)?;
    }
    if let Some(value) = attributes.remove("letter_spacing") {
        parse_integer(value)?;
    }
    let span = SpanProperties {
        line_height: attributes
            .remove("line_height")
            .map(parse_line_height)
            .transpose()?,
        baseline_shift: attributes
            .remove("baseline_shift")
            .map(parse_baseline_shift)
            .transpose()?,
        font_scale: attributes
            .remove("font_scale")
            .map(parse_font_scale)
            .transpose()?,
        font_description: None,
        buffer_size_request: None,
        buffer_suppressed: Vec::new(),
    };
    validate_ignored_layout_attributes(attributes)?;
    if let Some(name) = attributes.keys().next() {
        return Err(TextMarkupError::UnsupportedAttribute(name.clone()));
    }
    Ok(span)
}

// Text extraction only validates: the TextBuffer adapter ignores these layout attributes but
// their ranges still split iterators. Styled output refuses them until a renderer preserves them.
fn validate_ignored_layout_attributes(
    attributes: &mut BTreeMap<String, &str>,
) -> Result<(), TextMarkupError> {
    for (name, names) in [
        ("overline", &["none", "single"][..]),
        ("gravity", &["south", "east", "north", "west", "auto"][..]),
        ("gravity_hint", &["natural", "strong", "line"][..]),
        (
            "text_transform",
            &["none", "lowercase", "uppercase", "capitalize"][..],
        ),
    ] {
        let Some(value) = attributes.remove(name) else {
            continue;
        };
        let parsed = names
            .iter()
            .position(|name| *name == value)
            .map(|index| index as i32)
            .or_else(|| parse_enum_integer(value))
            .ok_or_else(|| TextMarkupError::InvalidAttribute(name.to_owned()))?;
        if name == "gravity" && parsed == GRAVITY_ENUM_AUTO {
            return Err(TextMarkupError::InvalidAttribute(name.to_owned()));
        }
    }
    if let Some(value) = attributes.remove("overline_color") {
        parse_color(value, false)?;
    }
    for name in ["allow_breaks", "insert_hyphens"] {
        if let Some(value) = attributes.remove(name) {
            parse_bool(value)?;
        }
    }
    if let Some(value) = attributes.remove("segment") {
        if !matches!(value, "word" | "sentence") {
            return Err(TextMarkupError::InvalidAttribute("segment".to_owned()));
        }
    }
    if let Some(value) = attributes.remove("show") {
        let names = ["none", "spaces", "line-breaks", "ignorables"];
        if parse_enum_integer(value).is_none()
            && !value.split('|').all(|part| {
                let part =
                    part.trim_matches(|character: char| matches!(character, ' ' | '\t'..='\r'));
                names.contains(&part)
            })
        {
            return Err(TextMarkupError::InvalidAttribute("show".to_owned()));
        }
    }
    Ok(())
}

// Pango reads a floating prefix ignoring its suffix, then selects absolute height only
// above 1024 with no dot. Inexact underflow and undefined conversions refuse.
fn parse_line_height(value: &str) -> Result<TextMarkupLineHeight, TextMarkupError> {
    let number = match crate::color::ascii_double_prefix(value) {
        Some((_, consumed)) => parse_markup_float(&value[..consumed])?,
        None => 0.0,
    };
    if number > f64::from(TEXT_FONT_SCALE) && !value.contains('.') {
        if !number.is_finite() || number.trunc() > f64::from(i32::MAX) {
            return Err(TextMarkupError::InvalidAttribute("line_height".to_owned()));
        }
        Ok(TextMarkupLineHeight::Absolute(number as i32))
    } else {
        Ok(TextMarkupLineHeight::Factor(number))
    }
}

fn parse_underline_value(value: &str) -> Result<Option<TextUnderline>, TextMarkupError> {
    const VALUES: [(&str, TextUnderline); 8] = [
        ("none", TextUnderline::None),
        ("single", TextUnderline::Single),
        ("double", TextUnderline::Double),
        ("low", TextUnderline::Low),
        ("error", TextUnderline::Error),
        ("single-line", TextUnderline::SingleLine),
        ("double-line", TextUnderline::DoubleLine),
        ("error-line", TextUnderline::ErrorLine),
    ];
    if let Some((_, underline)) = VALUES.iter().find(|(name, _)| *name == value) {
        return Ok(Some(*underline));
    }
    let integer = parse_enum_integer(value)
        .ok_or_else(|| TextMarkupError::InvalidAttribute("underline".to_owned()))?;
    Ok(VALUES
        .get(integer as usize)
        .map(|(_, underline)| *underline))
}

fn set_buffer_markup_scale(
    style: &mut TextTagStyle,
    scale: f64,
    suppressed: &mut Vec<TextAttributeKey>,
) -> Result<(), TextMarkupError> {
    if scale.is_finite() && scale >= 0.0 {
        style.set_property("scale", TextTagValue::F64(scale))?;
    } else {
        suppressed.push(TextAttributeKey::Scale);
    }
    Ok(())
}

fn parse_enum_integer(value: &str) -> Option<i32> {
    let (integer, consumed) = scan_markup_integer(value).ok()?;
    (consumed != 0 && consumed == value.len() && integer >= 0).then_some(integer)
}

fn parse_font_scale(value: &str) -> Result<TextMarkupFontScale, TextMarkupError> {
    use TextMarkupFontScale as Scale;
    match value {
        "none" => Ok(Scale::None),
        "superscript" => Ok(Scale::Superscript),
        "subscript" => Ok(Scale::Subscript),
        "small-caps" => Ok(Scale::SmallCaps),
        _ => match parse_enum_integer(value) {
            Some(SCRIPT_ENUM_NONE) => Ok(Scale::None),
            Some(SCRIPT_ENUM_SUPERSCRIPT) => Ok(Scale::Superscript),
            Some(SCRIPT_ENUM_SUBSCRIPT) => Ok(Scale::Subscript),
            Some(SCRIPT_ENUM_SMALL_CAPS) => Ok(Scale::SmallCaps),
            Some(value) => Ok(Scale::Numeric(value)),
            None => Err(TextMarkupError::InvalidAttribute(value.to_owned())),
        },
    }
}

fn parse_baseline_shift(value: &str) -> Result<TextMarkupBaselineShift, TextMarkupError> {
    use TextMarkupBaselineShift as Shift;
    match value {
        "none" => return Ok(Shift::None),
        "superscript" => return Ok(Shift::Superscript),
        "subscript" => return Ok(Shift::Subscript),
        _ => {}
    }
    if let Some(value) = parse_enum_integer(value) {
        return Ok(match value {
            SCRIPT_ENUM_NONE => Shift::None,
            SCRIPT_ENUM_SUPERSCRIPT => Shift::Superscript,
            SCRIPT_ENUM_SUBSCRIPT => Shift::Subscript,
            value if value > TEXT_FONT_SCALE => Shift::PangoUnits(value),
            value => Shift::Numeric(value),
        });
    }
    let shift = parse_length(value)?;
    if shift > TEXT_FONT_SCALE || shift < -TEXT_FONT_SCALE {
        Ok(Shift::PangoUnits(shift))
    } else {
        Err(TextMarkupError::InvalidAttribute(value.to_owned()))
    }
}

fn trim_numeric_start(value: &str) -> &str {
    value.trim_start_matches(|character: char| matches!(character, ' ' | '\t'..='\r'))
}

// Pango integer scan reports zero with unchanged end when no digits convert; callers differ:
// empty integer attribute is zero, enums need a conversion, alpha accepts a suffix after percent.
fn scan_markup_integer(value: &str) -> Result<(i32, usize), TextMarkupError> {
    let trimmed = trim_numeric_start(value);
    let start = value.len() - trimmed.len();
    let bytes = trimmed.as_bytes();
    let sign = usize::from(matches!(bytes.first(), Some(b'+' | b'-')));
    let mut end = sign;
    while bytes.get(end).is_some_and(u8::is_ascii_digit) {
        end += 1;
    }
    if end == sign {
        return Ok((0, 0));
    }
    let integer = trimmed[..end]
        .parse::<i32>()
        .map_err(|_| TextMarkupError::InvalidAttribute(value.to_owned()))?;
    Ok((integer, start + end))
}

fn parse_integer(value: &str) -> Result<i32, TextMarkupError> {
    let (integer, consumed) = scan_markup_integer(value)?;
    if consumed == value.len() {
        Ok(integer)
    } else {
        Err(TextMarkupError::InvalidAttribute(value.to_owned()))
    }
}

fn parse_length(value: &str) -> Result<i32, TextMarkupError> {
    if let Some(points) = value.strip_suffix("pt") {
        let points = parse_markup_number(points)?;
        let scaled = points * f64::from(TEXT_FONT_SCALE);
        if !scaled.is_finite()
            || scaled.trunc() < f64::from(i32::MIN)
            || scaled.trunc() > f64::from(i32::MAX)
        {
            return Err(TextMarkupError::InvalidAttribute(value.to_owned()));
        }
        Ok(scaled as i32)
    } else {
        parse_integer(value)
    }
}

fn parse_markup_number(value: &str) -> Result<f64, TextMarkupError> {
    let number = parse_markup_float(value)?;
    if number.is_finite() {
        Ok(number)
    } else {
        Err(TextMarkupError::InvalidAttribute(value.to_owned()))
    }
}

fn parse_markup_float(value: &str) -> Result<f64, TextMarkupError> {
    if value.is_empty() {
        return Ok(0.0);
    }
    let (number, consumed) = crate::color::ascii_double_prefix(value)
        .ok_or_else(|| TextMarkupError::InvalidAttribute(value.to_owned()))?;
    let unsigned = trim_numeric_start(value).trim_start_matches(['+', '-']);
    let explicit_infinity =
        unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity");
    if consumed != value.len()
        || (number.is_infinite() && !explicit_infinity)
        || (number.is_subnormal() && !exact_markup_subnormal(value, number))
    {
        return Err(TextMarkupError::InvalidAttribute(value.to_owned()));
    }
    // A zero significand is exact; a nonzero one rounded to zero is underflow.
    if number == 0.0 {
        let unsigned = trim_numeric_start(value).trim_start_matches(['+', '-']);
        let (digits, hexadecimal) = match unsigned
            .strip_prefix("0x")
            .or_else(|| unsigned.strip_prefix("0X"))
        {
            Some(digits) => (digits, true),
            None => (unsigned, false),
        };
        let exponent = if hexadecimal { ['p', 'P'] } else { ['e', 'E'] };
        let significand = digits.split(exponent).next().unwrap_or(digits);
        if significand.bytes().any(|byte| byte != b'0' && byte != b'.') {
            return Err(TextMarkupError::InvalidAttribute(value.to_owned()));
        }
    }
    Ok(number)
}

// The GNU path reports tiny inexact conversions as ERANGE but accepts exact subnormals; compare
// the literal with the converted IEEE value using integers, with no C runtime or font services.
fn exact_markup_subnormal(value: &str, number: f64) -> bool {
    let fraction = number.abs().to_bits();
    let cancelled = fraction.trailing_zeros();
    let odd = fraction >> cancelled;
    let denominator = MARKUP_SUBNORMAL_DENOMINATOR_BITS - cancelled;
    let unsigned = trim_numeric_start(value).trim_start_matches(['+', '-']);
    let hexadecimal = unsigned.starts_with("0x") || unsigned.starts_with("0X");
    let unsigned = if hexadecimal {
        &unsigned[2..]
    } else {
        unsigned
    };
    let exponent_at = unsigned.find(|scalar| {
        if hexadecimal {
            matches!(scalar, 'p' | 'P')
        } else {
            matches!(scalar, 'e' | 'E')
        }
    });
    let (mantissa, exponent) = match exponent_at {
        Some(index) => {
            let Ok(exponent) = unsigned[index + 1..].parse::<i64>() else {
                return false;
            };
            (&unsigned[..index], exponent)
        }
        None => (unsigned, 0),
    };
    let fractional_digits = mantissa
        .split_once('.')
        .map_or(0, |(_, fraction)| fraction.len()) as i64;
    let digits: Vec<u8> = mantissa.bytes().filter(|byte| *byte != b'.').collect();
    let start = digits
        .iter()
        .position(|digit| *digit != b'0')
        .unwrap_or(digits.len());
    let mut end = digits.len();
    while end > start && digits[end - 1] == b'0' {
        end -= 1;
    }
    if start == end {
        return false;
    }
    let trailing_zeros = (digits.len() - end) as i64;
    let radix_bits = if hexadecimal {
        MARKUP_HEX_DIGIT_BITS
    } else {
        1
    };
    let Some(exponent) = exponent
        .checked_sub(fractional_digits * radix_bits)
        .and_then(|exponent| exponent.checked_add(trailing_zeros * radix_bits))
    else {
        return false;
    };
    if hexadecimal {
        let mut integer = 0_u64;
        for byte in &digits[start..end] {
            let Some(digit) = char::from(*byte).to_digit(MARKUP_HEX_RADIX) else {
                return false;
            };
            let Some(next) = integer
                .checked_mul(u64::from(MARKUP_HEX_RADIX))
                .and_then(|integer| integer.checked_add(u64::from(digit)))
            else {
                return false;
            };
            integer = next;
        }
        let cancelled = integer.trailing_zeros();
        return integer >> cancelled == odd
            && exponent.checked_add(i64::from(cancelled)) == Some(-i64::from(denominator));
    }
    if exponent != -i64::from(denominator) {
        return false;
    }
    // odd / 2^n equals odd * 5^n * 10^-n. The coefficient has no trailing
    // decimal zero, so normalized digits and exponent uniquely identify it.
    let mut coefficient = Vec::new();
    let mut integer = odd;
    while integer != 0 {
        coefficient.push((integer % u64::from(MARKUP_DECIMAL_RADIX)) as u8);
        integer /= u64::from(MARKUP_DECIMAL_RADIX);
    }
    for _ in 0..denominator {
        let mut carry = 0_u16;
        for digit in &mut coefficient {
            let product = u16::from(*digit) * MARKUP_BINARY_TO_DECIMAL_FACTOR + carry;
            *digit = (product % MARKUP_DECIMAL_RADIX) as u8;
            carry = product / MARKUP_DECIMAL_RADIX;
        }
        if carry != 0 {
            coefficient.push(carry as u8);
        }
    }
    digits[start..end]
        .iter()
        .rev()
        .map(|digit| *digit - b'0')
        .eq(coefficient.iter().copied())
}

fn parse_bool(value: &str) -> Result<bool, TextMarkupError> {
    match value {
        "true" | "yes" | "t" | "y" => Ok(true),
        "false" | "no" | "f" | "n" => Ok(false),
        _ => Err(TextMarkupError::InvalidAttribute(value.to_owned())),
    }
}

#[derive(Clone, Copy)]
enum MarkupSizeRequest {
    Absolute(i32),
    Relative(i32),
    Scale(f64),
}

#[derive(Clone, Copy)]
struct BufferFontSizeState {
    level: i32,
    absolute: Option<i32>,
    base_scale: f64,
}

impl Default for BufferFontSizeState {
    fn default() -> Self {
        Self {
            level: 0,
            absolute: None,
            base_scale: 1.0,
        }
    }
}

impl BufferFontSizeState {
    fn set_absolute_size(&mut self, size: i32) {
        self.absolute = Some(size);
        self.level = 0;
    }

    fn apply(
        &mut self,
        request: MarkupSizeRequest,
        style: &mut TextTagStyle,
        suppressed: &mut Vec<TextAttributeKey>,
    ) -> Result<(), TextMarkupError> {
        match request {
            MarkupSizeRequest::Absolute(size) => {
                self.set_absolute_size(size);
                style.set_property("size", TextTagValue::I32(size))?;
            }
            MarkupSizeRequest::Scale(scale) => {
                self.absolute = None;
                self.base_scale = scale;
                self.level = 0;
                set_buffer_markup_scale(style, scale, suppressed)?;
            }
            MarkupSizeRequest::Relative(delta) => {
                self.level += delta;
                if let Some(size) = self.absolute {
                    let scaled = markup_scale_factor(self.level, 1.0) * f64::from(size);
                    if !scaled.is_finite()
                        || scaled.trunc() < f64::from(i32::MIN)
                        || scaled.trunc() > f64::from(i32::MAX)
                    {
                        return Err(TextMarkupError::InvalidAttribute("size".to_owned()));
                    }
                    style.set_property("size", TextTagValue::I32(scaled as i32))?;
                } else {
                    set_buffer_markup_scale(
                        style,
                        markup_scale_factor(self.level, self.base_scale),
                        suppressed,
                    )?;
                }
            }
        }
        Ok(())
    }
}

fn markup_scale_factor(level: i32, mut base: f64) -> f64 {
    if level > 0 {
        for _ in 0..level {
            base *= SIZE_SCALE_STEP;
        }
    } else {
        for _ in level..0 {
            base /= SIZE_SCALE_STEP;
        }
    }
    base
}

fn parse_size_request(value: &str) -> Result<MarkupSizeRequest, TextMarkupError> {
    if let Ok(size) = parse_length(value) {
        if size > 0 {
            return Ok(MarkupSizeRequest::Absolute(size));
        }
    }
    match value {
        "smaller" => return Ok(MarkupSizeRequest::Relative(-1)),
        "larger" => return Ok(MarkupSizeRequest::Relative(1)),
        _ => {}
    }
    const CSS_SIZE_LEVELS: [(&str, i32); 7] = [
        ("xx-small", -3),
        ("x-small", -2),
        ("small", -1),
        ("medium", 0),
        ("large", 1),
        ("x-large", 2),
        ("xx-large", 3),
    ];
    let factor = if let Some((_, level)) = CSS_SIZE_LEVELS.iter().find(|(name, _)| *name == value) {
        markup_scale_factor(*level, 1.0)
    } else {
        let percent = value
            .strip_suffix('%')
            .ok_or_else(|| TextMarkupError::InvalidAttribute(value.to_owned()))?;
        let percent = parse_markup_float(percent)?;
        if !(percent > 0.0) {
            return Err(TextMarkupError::InvalidAttribute(value.to_owned()));
        }
        percent / 100.0
    };
    Ok(MarkupSizeRequest::Scale(factor))
}

fn set_size(style: &mut TextTagStyle, value: &str) -> Result<(), TextMarkupError> {
    match parse_size_request(value)? {
        MarkupSizeRequest::Absolute(size) => style.set_property("size", TextTagValue::I32(size))?,
        MarkupSizeRequest::Relative(delta) => style.set_property(
            "scale",
            TextTagValue::F64(markup_scale_factor(delta, style.values.font_scale)),
        )?,
        MarkupSizeRequest::Scale(scale) => style.set_property("scale", TextTagValue::F64(scale))?,
    }
    Ok(())
}

fn parse_alpha(value: &str) -> Result<u16, TextMarkupError> {
    let (integer, consumed) = scan_markup_integer(value)?;
    if consumed == value.len() && (1..=i32::from(u16::MAX)).contains(&integer) {
        return Ok(integer as u16);
    }
    if value.as_bytes().get(consumed) == Some(&b'%') && (1..=100).contains(&integer) {
        return Ok((integer as u32 * COLOR_COMPONENT_MAX / 100) as u16);
    }
    Err(TextMarkupError::InvalidAttribute(value.to_owned()))
}

fn parse_color(value: &str, allow_alpha: bool) -> Result<GdkRgba, TextMarkupError> {
    let (rgb, alpha) = if let Some(hex) = value.strip_prefix('#') {
        if matches!(hex.len(), 4 | 8 | 16) && hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            if !allow_alpha {
                return Err(TextMarkupError::InvalidAttribute(value.to_owned()));
            }
            let width = hex.len() / 4;
            let maximum = (1u32 << (width * 4)) - 1;
            let alpha = u32::from_str_radix(&hex[width * 3..], 16)
                .map_err(|_| TextMarkupError::InvalidAttribute(value.to_owned()))?;
            (
                format!("#{}", &hex[..width * 3]),
                alpha as f64 / maximum as f64,
            )
        } else {
            (value.to_owned(), 1.0)
        }
    } else {
        (value.to_owned(), 1.0)
    };
    let color =
        GdkColor::parse(&rgb).map_err(|_| TextMarkupError::InvalidAttribute(value.to_owned()))?;
    Ok(GdkRgba::new(
        f64::from(color.red) / f64::from(u16::MAX),
        f64::from(color.green) / f64::from(u16::MAX),
        f64::from(color.blue) / f64::from(u16::MAX),
        alpha,
    ))
}

// GMarkup XML1.1 controls use hexadecimal character references, retaining tab,
// LF, CR and NEL literally. This shared emitter does not validate or parse markup.
const ESCAPED_MARKUP_CONTROLS: [std::ops::RangeInclusive<u32>; 5] =
    [0x1..=0x8, 0xb..=0xc, 0xe..=0x1f, 0x7f..=0x84, 0x86..=0x9f];

pub(crate) fn escape_text(text: &str) -> String {
    let mut markup = String::new();
    for scalar in text.chars() {
        match scalar {
            '&' => markup.push_str("&amp;"),
            '<' => markup.push_str("&lt;"),
            '>' => markup.push_str("&gt;"),
            '\'' => markup.push_str("&apos;"),
            '"' => markup.push_str("&quot;"),
            scalar
                if ESCAPED_MARKUP_CONTROLS
                    .iter()
                    .any(|range| range.contains(&(scalar as u32))) =>
            {
                use std::fmt::Write;
                let _ = write!(&mut markup, "&#x{:x};", scalar as u32);
            }
            scalar => markup.push(scalar),
        }
    }
    markup
}
