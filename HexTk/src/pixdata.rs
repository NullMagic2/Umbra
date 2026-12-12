//! Module: hex_toolkit.pixdata
//! Purpose: Decode bounded serialized GdkPixdata resources into owned RGB(A) pixels.
//! Created: 2026-11-10
//! Architecture: Borrowed network-order headers and raw/RLE bytes become initialized
//! Rust pixels without I/O, callbacks or native pixbuf objects. Image resource
//! loaders supply explicit profile/byte policy and adopt the completed storage.
//! Provenance: GdkPixbuf2.44.4 gdk-pixdata.c/.h and gdk-pixbuf-data.c,
//! Tim Janik (1999, 2001) and GTK contributors, LGPL-2.0-or-later.
//! No upstream implementation is retained.

use crate::color::RgbProfile;
use crate::geometry::{GeometryError, PixelDimensions};
use crate::image::{ImagePixelChannels, MAX_IMAGE_DECODE_BYTES};
use crate::surface::{MAX_SURFACE_PIXELS, RGBA_CHANNEL_COUNT, RgbaPixel};

pub const PIXDATA_SIGNATURE: &[u8; 4] = b"GdkP";
const WORD_BYTES: usize = std::mem::size_of::<u32>();
const HEADER_WORDS: usize = 6;
const HEADER_BYTES: usize = HEADER_WORDS * WORD_BYTES;
const COLOR_MASK: u32 = 0xff;
const COLOR_RGB: u32 = 1;
const COLOR_RGBA: u32 = 2;
const SAMPLE_SHIFT: u32 = 16;
const SAMPLE_MASK: u32 = 0x0f << SAMPLE_SHIFT;
const SAMPLE_EIGHT_BITS: u32 = 1 << SAMPLE_SHIFT;
const ENCODING_SHIFT: u32 = 24;
const ENCODING_MASK: u32 = 0x0f << ENCODING_SHIFT;
const ENCODING_RAW: u32 = 1 << ENCODING_SHIFT;
const ENCODING_RLE: u32 = 2 << ENCODING_SHIFT;
const RGB_CHANNELS: usize = RGBA_CHANNEL_COUNT - 1;
const REPEAT_FLAG: u8 = 1 << (u8::BITS - 1);
const RUN_LENGTH_MASK: u8 = REPEAT_FLAG - 1;

#[derive(Clone, Copy, Debug)]
pub enum PixdataHeaderField {
    Magic,
    Length,
    Type,
    Rowstride,
    Width,
    Height,
}

#[derive(Debug)]
pub enum PixdataDecodeError {
    ByteLimit,
    MissingProfile,
    InvalidHeader(PixdataHeaderField),
    UnsupportedType(u32),
    Truncated { offset: usize },
    InvalidRun { offset: usize },
    Geometry(GeometryError),
    SizeOverflow,
}

impl std::fmt::Display for PixdataDecodeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Pixdata decode: {self:?}")
    }
}

impl std::error::Error for PixdataDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PixdataDecodeOptions {
    pub max_bytes: usize,
    pub max_decoded_bytes: usize,
    pub profile: Option<RgbProfile>,
}

impl Default for PixdataDecodeOptions {
    fn default() -> Self {
        Self {
            max_bytes: MAX_IMAGE_DECODE_BYTES,
            max_decoded_bytes: MAX_IMAGE_DECODE_BYTES,
            profile: None,
        }
    }
}

#[derive(Debug)]
pub struct DecodedPixdata {
    dimensions: PixelDimensions,
    channels: ImagePixelChannels,
    profile: RgbProfile,
    pixels: Vec<RgbaPixel>,
}

impl DecodedPixdata {
    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub const fn channels(&self) -> ImagePixelChannels {
        self.channels
    }

    pub const fn profile(&self) -> RgbProfile {
        self.profile
    }

    pub fn into_pixels(self) -> Vec<RgbaPixel> {
        self.pixels
    }
}

fn word(input: &[u8], field: PixdataHeaderField) -> Result<u32, PixdataDecodeError> {
    let offset = field as usize * WORD_BYTES;
    let bytes = input.get(offset..offset + WORD_BYTES);
    let bytes = bytes.and_then(|bytes| bytes.try_into().ok());
    Ok(u32::from_be_bytes(
        bytes.ok_or(PixdataDecodeError::Truncated { offset })?,
    ))
}

/// Raw rows may overlap when full visible spans are present; RLE expands whole rows into RGBA.
/// Trailing bytes are ignored as in the source; zero-length repeats refuse; no partial pixels.
pub fn decode_pixdata(
    input: &[u8],
    options: PixdataDecodeOptions,
) -> Result<DecodedPixdata, PixdataDecodeError> {
    if options.max_bytes == 0
        || options.max_bytes > MAX_IMAGE_DECODE_BYTES
        || options.max_decoded_bytes == 0
        || options.max_decoded_bytes > MAX_IMAGE_DECODE_BYTES
        || input.len() > options.max_bytes
    {
        return Err(PixdataDecodeError::ByteLimit);
    }
    if word(input, PixdataHeaderField::Magic)? != u32::from_be_bytes(*PIXDATA_SIGNATURE) {
        return Err(PixdataDecodeError::InvalidHeader(PixdataHeaderField::Magic));
    }
    let length = word(input, PixdataHeaderField::Length)?;
    if length < HEADER_BYTES as u32 || length > i32::MAX as u32 || length as usize > input.len() {
        return Err(PixdataDecodeError::InvalidHeader(
            PixdataHeaderField::Length,
        ));
    }
    let kind = word(input, PixdataHeaderField::Type)?;
    let (channels, count) = match kind & COLOR_MASK {
        COLOR_RGB => (ImagePixelChannels::Rgb, RGB_CHANNELS),
        COLOR_RGBA => (ImagePixelChannels::Rgba, RGBA_CHANNEL_COUNT),
        _ => return Err(PixdataDecodeError::UnsupportedType(kind)),
    };
    let encoding = kind & ENCODING_MASK;
    if kind & SAMPLE_MASK != SAMPLE_EIGHT_BITS || !matches!(encoding, ENCODING_RAW | ENCODING_RLE) {
        return Err(PixdataDecodeError::UnsupportedType(kind));
    }
    let rowstride = word(input, PixdataHeaderField::Rowstride)? as usize;
    let width = word(input, PixdataHeaderField::Width)?;
    let height = word(input, PixdataHeaderField::Height)?;
    let dimensions = PixelDimensions::new(width, height).map_err(PixdataDecodeError::Geometry)?;
    if rowstride < width as usize {
        return Err(PixdataDecodeError::InvalidHeader(
            PixdataHeaderField::Rowstride,
        ));
    }
    let visible = (width as usize)
        .checked_mul(count)
        .ok_or(PixdataDecodeError::SizeOverflow)?;
    let storage = rowstride
        .checked_mul(height as usize)
        .ok_or(PixdataDecodeError::SizeOverflow)?;
    let pixel_count = dimensions.pixel_count();
    let pixel_bytes = pixel_count
        .checked_mul(RGBA_CHANNEL_COUNT as u64)
        .ok_or(PixdataDecodeError::SizeOverflow)?;
    if storage > options.max_decoded_bytes
        || pixel_bytes > options.max_decoded_bytes as u64
        || pixel_count > MAX_SURFACE_PIXELS
    {
        return Err(PixdataDecodeError::ByteLimit);
    }
    let payload = &input[HEADER_BYTES..length as usize];
    if encoding == ENCODING_RAW {
        // Preserve the source's unsigned raw-length threshold, refusing sub-header-sized buffers;
        // visible reads are also bounded, since the source's length check is unsafe.
        if length < (storage as u32).wrapping_sub(HEADER_BYTES as u32) {
            return Err(PixdataDecodeError::InvalidHeader(
                PixdataHeaderField::Length,
            ));
        }
        let needed = rowstride
            .checked_mul(height as usize - 1)
            .and_then(|value| value.checked_add(visible))
            .ok_or(PixdataDecodeError::SizeOverflow)?;
        if payload.len() < needed {
            return Err(PixdataDecodeError::Truncated {
                offset: length as usize,
            });
        }
    } else if rowstride < visible || storage % count != 0 {
        return Err(PixdataDecodeError::InvalidHeader(
            PixdataHeaderField::Rowstride,
        ));
    }
    let profile = options.profile.ok_or(PixdataDecodeError::MissingProfile)?;
    let pixel_count = usize::try_from(pixel_count).map_err(|_| PixdataDecodeError::SizeOverflow)?;
    let initial = RgbaPixel::new(0, 0, 0, if count == RGB_CHANNELS { u8::MAX } else { 0 });
    let mut pixels = vec![initial; pixel_count];
    if encoding == ENCODING_RAW {
        for (index, pixel) in pixels.iter_mut().enumerate() {
            let offset = (index / width as usize) * rowstride + (index % width as usize) * count;
            let source = &payload[offset..offset + count];
            *pixel = RgbaPixel::new(
                source[0],
                source[1],
                source[2],
                if count == RGBA_CHANNEL_COUNT {
                    source[RGB_CHANNELS]
                } else {
                    u8::MAX
                },
            );
        }
    } else {
        let mut position = 0;
        let mut produced = 0;
        while produced < storage {
            let start = position;
            let control = *payload.get(position).ok_or(PixdataDecodeError::Truncated {
                offset: HEADER_BYTES + position,
            })?;
            position += 1;
            let run = usize::from(control & RUN_LENGTH_MASK);
            let repeat = control & REPEAT_FLAG != 0;
            if run == 0 {
                if repeat {
                    return Err(PixdataDecodeError::InvalidRun {
                        offset: HEADER_BYTES + start,
                    });
                }
                continue;
            }
            let expanded = run * count;
            if expanded > storage - produced {
                return Err(PixdataDecodeError::InvalidRun {
                    offset: HEADER_BYTES + start,
                });
            }
            let consumed = if repeat { count } else { expanded };
            let source = payload.get(position..position + consumed).ok_or(
                PixdataDecodeError::Truncated {
                    offset: HEADER_BYTES + position,
                },
            )?;
            for index in 0..expanded {
                let offset = produced + index;
                let column = offset % rowstride;
                if column < visible {
                    let pixel = &mut pixels[(offset / rowstride) * width as usize + column / count];
                    let value = source[if repeat { index % count } else { index }];
                    match column % count {
                        0 => pixel.red = value,
                        1 => pixel.green = value,
                        2 => pixel.blue = value,
                        _ => pixel.alpha = value,
                    }
                }
            }
            position += consumed;
            produced += expanded;
        }
    }
    Ok(DecodedPixdata {
        dimensions,
        channels,
        profile,
        pixels,
    })
}
