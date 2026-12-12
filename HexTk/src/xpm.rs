//! Module: hex_toolkit.xpm
//! Purpose: Decode bounded XPM3 C-source images into owned sRGB pixels.
//! Created: 2026-11-11
//! Architecture: Icon themes and image file loading sniff the XPM comment signature and call
//! decode_xpm. Quoted strings are extracted around C comments; color entries choose the c, g,
//! g4 then m visual like GdkPixbuf io-xpm.c, hex colors shift into 16 bits as XParseColor and
//! names use the X11 color table. Unknown pixel keys use the first color.
//! Reference: XPM Manual 3.4i (Arnaud Le Hors), GdkPixbuf 2.44.4 io-xpm.c behavior only.

use crate::geometry::PixelDimensions;
use crate::image::{ImagePixelChannels, ImagePixels};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RgbaPixel, SurfaceError};
use std::collections::BTreeMap;
use std::fmt;

pub const MAX_XPM_BYTES: usize = 16 * 1024 * 1024;
const XPM_SIGNATURE: &str = "/* XPM */";
const XPM_MAX_CHARS_PER_PIXEL: usize = 31;
const XPM_HEADER_FIELDS: usize = 4;
const XPM_TRANSPARENT_NAME: &str = "none";
const XPM_COLOR_CHANNELS: usize = 3;
const XPM_HEX_NIBBLE_BITS: u32 = 4;
const XPM_COLOR_BITS: u32 = u16::BITS;
const XPM_MAX_HEX_DIGITS: usize = 4;
const XPM_KEY_COLOR: u8 = 5;
const XPM_KEY_GRAY: u8 = 4;
const XPM_KEY_GRAY4: u8 = 3;
const XPM_KEY_MONO: u8 = 2;
const XPM_KEY_SYMBOLIC: u8 = 1;
const XPM_MAX_COLOR_NAME: usize = 128;

// X11 rgb.txt values that differ from the CSS-compatible Pango table used by GdkColor.
const XPM_X11_COLOR_OVERRIDES: [(&str, [u8; XPM_COLOR_CHANNELS]); 5] = [
    ("gray", [190, 190, 190]),
    ("grey", [190, 190, 190]),
    ("green", [0, 255, 0]),
    ("maroon", [176, 48, 96]),
    ("purple", [160, 32, 240]),
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum XpmDecodeError {
    InvalidSignature,
    InputTooLarge,
    Truncated,
    InvalidHeader,
    InvalidColor,
    ByteLimit,
    SizeOverflow,
    Surface(SurfaceError),
}

impl fmt::Display for XpmDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "XPM decoding rejected: {self:?}")
    }
}

impl std::error::Error for XpmDecodeError {}

impl From<SurfaceError> for XpmDecodeError {
    fn from(error: SurfaceError) -> Self {
        Self::Surface(error)
    }
}

pub fn is_xpm(input: &[u8]) -> bool {
    let start = input
        .iter()
        .position(|byte| !byte.is_ascii_whitespace())
        .unwrap_or(input.len());
    input[start..].starts_with(XPM_SIGNATURE.as_bytes())
}

/// Decodes an XPM3 file; the image has alpha only when some color is None, as GdkPixbuf does.
/// Short rows leave transparent pixels and excess pixel keys are ignored.
pub fn decode_xpm(input: &[u8], max_decoded_bytes: usize) -> Result<ImagePixels, XpmDecodeError> {
    if input.len() > MAX_XPM_BYTES {
        return Err(XpmDecodeError::InputTooLarge);
    }
    if !is_xpm(input) {
        return Err(XpmDecodeError::InvalidSignature);
    }
    let text = String::from_utf8_lossy(input);
    let mut strings = XpmStrings::new(&text)?;
    let header = strings.next_string()?;
    let fields: Vec<usize> = header
        .split_ascii_whitespace()
        .take(XPM_HEADER_FIELDS)
        .map(|field| field.parse().map_err(|_| XpmDecodeError::InvalidHeader))
        .collect::<Result<_, _>>()?;
    let [width, height, colors, cpp] = fields[..] else {
        return Err(XpmDecodeError::InvalidHeader);
    };
    if width == 0 || height == 0 || colors == 0 || cpp == 0 || cpp > XPM_MAX_CHARS_PER_PIXEL {
        return Err(XpmDecodeError::InvalidHeader);
    }
    let dimensions = PixelDimensions::new(
        u32::try_from(width).map_err(|_| XpmDecodeError::SizeOverflow)?,
        u32::try_from(height).map_err(|_| XpmDecodeError::SizeOverflow)?,
    )
    .map_err(|_| XpmDecodeError::InvalidHeader)?;
    let pixel_bytes = usize::try_from(dimensions.pixel_count())
        .ok()
        .and_then(|count| count.checked_mul(std::mem::size_of::<RgbaPixel>()))
        .ok_or(XpmDecodeError::SizeOverflow)?;
    if dimensions.pixel_count() > MAX_SURFACE_PIXELS || pixel_bytes > max_decoded_bytes {
        return Err(XpmDecodeError::ByteLimit);
    }
    let mut table = BTreeMap::new();
    let mut fallback = None;
    let mut transparent = false;
    for _ in 0..colors {
        let entry = strings.next_string()?;
        let key: String = entry.chars().take(cpp).collect();
        if key.chars().count() != cpp {
            return Err(XpmDecodeError::InvalidColor);
        }
        let rest: String = entry.chars().skip(cpp).collect();
        let name = extract_color(&rest).ok_or(XpmDecodeError::InvalidColor)?;
        let pixel = if name.eq_ignore_ascii_case(XPM_TRANSPARENT_NAME) {
            transparent = true;
            RgbaPixel::TRANSPARENT
        } else {
            parse_color(&name).unwrap_or(RgbaPixel::BLACK)
        };
        fallback.get_or_insert(pixel);
        table.insert(key, pixel);
    }
    let fallback = fallback.ok_or(XpmDecodeError::InvalidColor)?;
    let mut pixels = vec![RgbaPixel::TRANSPARENT; width * height];
    for row in pixels.chunks_exact_mut(width) {
        let line: Vec<char> = strings.next_string()?.chars().collect();
        for (pixel, key) in row.iter_mut().zip(line.chunks_exact(cpp)) {
            let key: String = key.iter().collect();
            *pixel = table.get(&key).copied().unwrap_or(fallback);
        }
    }
    let surface = CpuSurface::from_pixels(dimensions, pixels)?;
    let channels = if transparent {
        ImagePixelChannels::Rgba
    } else {
        ImagePixelChannels::Rgb
    };
    Ok(ImagePixels::new_with_channels(
        surface,
        crate::color::RgbProfile::Srgb,
        channels,
    )?)
}

/// Sequential quoted strings after the array's opening brace; C comments between strings are
/// skipped and string contents are taken literally.
struct XpmStrings<'a> {
    rest: &'a str,
}

impl<'a> XpmStrings<'a> {
    fn new(text: &'a str) -> Result<Self, XpmDecodeError> {
        let body = text
            .find(XPM_SIGNATURE)
            .map(|start| &text[start + XPM_SIGNATURE.len()..])
            .ok_or(XpmDecodeError::InvalidSignature)?;
        let mut strings = Self { rest: body };
        loop {
            strings.skip_comments();
            let mut characters = strings.rest.chars();
            match characters.next() {
                Some('{') => {
                    strings.rest = characters.as_str();
                    return Ok(strings);
                }
                Some(_) => strings.rest = characters.as_str(),
                None => return Err(XpmDecodeError::Truncated),
            }
        }
    }

    fn skip_comments(&mut self) {
        loop {
            self.rest = self.rest.trim_start();
            let Some(comment) = self.rest.strip_prefix("/*") else {
                return;
            };
            self.rest = comment
                .find("*/")
                .map_or("", |end| &comment[end + "*/".len()..]);
        }
    }

    fn next_string(&mut self) -> Result<&'a str, XpmDecodeError> {
        loop {
            self.skip_comments();
            let mut characters = self.rest.chars();
            match characters.next() {
                Some('"') => {
                    let content = characters.as_str();
                    let end = content.find('"').ok_or(XpmDecodeError::Truncated)?;
                    self.rest = &content[end + 1..];
                    return Ok(&content[..end]);
                }
                Some('}') | None => return Err(XpmDecodeError::Truncated),
                Some(_) => self.rest = characters.as_str(),
            }
        }
    }
}

/// The color of the highest-priority visual key (c, g, g4, m); multiword names are joined with
/// single spaces. Symbolic-only entries have no usable color, as in GdkPixbuf.
fn extract_color(entry: &str) -> Option<String> {
    let mut best: Option<(u8, String)> = None;
    let mut key = None;
    let mut color = String::new();
    let mut words = entry.split_ascii_whitespace().peekable();
    while let Some(word) = words.next() {
        let new_key = match word {
            _ if key.is_some() && color.is_empty() => None,
            "c" => Some(XPM_KEY_COLOR),
            "g" => Some(XPM_KEY_GRAY),
            "g4" => Some(XPM_KEY_GRAY4),
            "m" => Some(XPM_KEY_MONO),
            "s" => Some(XPM_KEY_SYMBOLIC),
            _ => None,
        };
        match new_key {
            None => {
                key?;
                if !color.is_empty() {
                    color.push(' ');
                }
                color.push_str(word);
                color.truncate(XPM_MAX_COLOR_NAME);
            }
            Some(new_key) => {
                commit_color(&mut best, key, &color);
                key = Some(new_key);
                color.clear();
            }
        }
        if words.peek().is_none() {
            commit_color(&mut best, key, &color);
        }
    }
    best.filter(|(key, _)| *key > XPM_KEY_SYMBOLIC)
        .map(|(_, color)| color)
}

fn commit_color(best: &mut Option<(u8, String)>, key: Option<u8>, color: &str) {
    let Some(key) = key else {
        return;
    };
    if color.is_empty() || best.as_ref().is_some_and(|(old, _)| *old >= key) {
        return;
    }
    *best = Some((key, color.to_owned()));
}

// Hex digits shift into the high bits of 16-bit channels, which keep their high byte.
fn parse_color(name: &str) -> Option<RgbaPixel> {
    let channels = if let Some(hex) = name.strip_prefix('#') {
        let digits = hex.len() / XPM_COLOR_CHANNELS;
        if hex.len() % XPM_COLOR_CHANNELS != 0
            || !(1..=XPM_MAX_HEX_DIGITS).contains(&digits)
            || !hex.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return None;
        }
        let shift = XPM_COLOR_BITS - digits as u32 * XPM_HEX_NIBBLE_BITS;
        let mut channels = [0u8; XPM_COLOR_CHANNELS];
        for (index, channel) in channels.iter_mut().enumerate() {
            let value = u32::from_str_radix(&hex[index * digits..(index + 1) * digits], 16).ok()?;
            *channel = ((value << shift) >> u8::BITS) as u8;
        }
        channels
    } else {
        let compact: String = name
            .chars()
            .filter(|character| *character != ' ')
            .collect::<String>()
            .to_ascii_lowercase();
        match XPM_X11_COLOR_OVERRIDES
            .iter()
            .find(|(candidate, _)| *candidate == compact)
        {
            Some((_, channels)) => *channels,
            None => {
                let color = crate::gdk_values::GdkColor::parse(&compact).ok()?;
                [color.red, color.green, color.blue].map(|value| (value >> u8::BITS) as u8)
            }
        }
    };
    Some(RgbaPixel::new(
        channels[0],
        channels[1],
        channels[2],
        u8::MAX,
    ))
}
