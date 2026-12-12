//! Module: hex_toolkit.png
//! Purpose: Encode and decode bounded owned PNG images with explicit RGB identity.
//! Created: 2026-10-07
//! Architecture: Explicit caller CPU work converts built-in output and embedded matrix/TRC ICC
//! sources through the canonical color/profile modules. One bounded zlib inflater serves image
//! and profile bytes without codecs, I/O or scheduling.
//! Wire references: W3C PNG Third Edition sections 5, 7, 10 and 11; https://www.w3.org/TR/png/
//! and RFC1950/RFC1951 define checksums, Huffman codes and bounded distance copies.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::PixelDimensions;
use crate::icc::{IccError, IccProfile, MAX_ICC_PROFILE_BYTES};
use crate::surface::{RGBA_CHANNEL_COUNT, RgbaPixel};
use std::fmt;
use std::sync::Arc;

pub const MAX_PNG_BYTES: usize = 16 * 1024 * 1024;
const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const RGBA_CHANNELS: usize = RGBA_CHANNEL_COUNT;
const PNG_CHUNK_TYPE_BYTES: usize = 4;
const PNG_CHUNK_FRAMING_BYTES: usize = std::mem::size_of::<u32>() * 2 + PNG_CHUNK_TYPE_BYTES;
const PNG_HEADER_BYTES: usize = 13;
const PNG_INTEGER_BYTES: usize = std::mem::size_of::<u32>();
const PNG_CHUNK_PREFIX_BYTES: usize = PNG_INTEGER_BYTES + PNG_CHUNK_TYPE_BYTES;
const PNG_DIMENSION_BYTES: usize = PNG_INTEGER_BYTES * 2;
const PNG_LAST_RENDERING_INTENT: u8 = 3;
const PNG_FILTER_SUB: u8 = 1;
const PNG_FILTER_UP: u8 = 2;
const PNG_FILTER_AVERAGE: u8 = 3;
const PNG_FILTER_PAETH: u8 = 4;
const PNG_AVERAGE_DIVISOR: u16 = 2;
const ZLIB_METHOD_MASK: u8 = 0x0f;
const ZLIB_DEFLATE: u8 = 8;
const ZLIB_WINDOW_SHIFT: u32 = 4;
const ZLIB_MAX_WINDOW: u8 = 7;
const ZLIB_HEADER_MODULUS: u16 = 31;
const ZLIB_DICTIONARY_MASK: u8 = 0x20;
const ZLIB_MIN_WINDOW_BITS: u32 = 8;
const DEFLATE_TYPE_BITS: u8 = 2;
const DEFLATE_STORED_BLOCK: u16 = 0;
const DEFLATE_FIXED_BLOCK: u16 = 1;
const DEFLATE_DYNAMIC_BLOCK: u16 = 2;
const DEFLATE_MAX_CODE_BITS: u8 = 15;
const DEFLATE_CODE_LEVELS: usize = DEFLATE_MAX_CODE_BITS as usize + 1;
const DEFLATE_LITERAL_CODES: usize = 288;
const DEFLATE_DYNAMIC_LITERAL_CODES: usize = 286;
const DEFLATE_DISTANCE_CODES: usize = 32;
const DEFLATE_END_SYMBOL: usize = u8::MAX as usize + 1;
const DEFLATE_FIRST_LENGTH_SYMBOL: usize = DEFLATE_END_SYMBOL + 1;
const DEFLATE_FIXED_LONG_START: usize = 144;
const DEFLATE_FIXED_FINAL_START: usize = 280;
const DEFLATE_FIXED_SHORT_BITS: u8 = 8;
const DEFLATE_FIXED_LONG_BITS: u8 = 9;
const DEFLATE_FIXED_END_BITS: u8 = 7;
const DEFLATE_FIXED_DISTANCE_BITS: u8 = 5;
const DEFLATE_LITERAL_COUNT_BITS: u8 = 5;
const DEFLATE_DISTANCE_COUNT_BITS: u8 = 5;
const DEFLATE_CODE_COUNT_BITS: u8 = 4;
const DEFLATE_CODE_LENGTH_BITS: u8 = 3;
const DEFLATE_CODE_LENGTH_CODES: usize = 19;
const DEFLATE_MIN_CODE_LENGTH_CODES: usize = 4;
const DEFLATE_CODE_LENGTH_MAX_BITS: u8 = 7;
const DEFLATE_REPEAT_PREVIOUS: u16 = 16;
const DEFLATE_REPEAT_ZERO_SHORT: u16 = 17;
const DEFLATE_REPEAT_ZERO_LONG: u16 = 18;
const DEFLATE_PREVIOUS_REPEAT_BITS: u8 = 2;
const DEFLATE_ZERO_SHORT_BITS: u8 = 3;
const DEFLATE_ZERO_LONG_BITS: u8 = 7;
const DEFLATE_SHORT_REPEAT_MIN: usize = 3;
const DEFLATE_LONG_REPEAT_MIN: usize = 11;
const DEFLATE_CODE_LENGTH_ORDER: [usize; DEFLATE_CODE_LENGTH_CODES] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];
const DEFLATE_LENGTH_CODES: usize = 29;
const DEFLATE_USED_DISTANCE_CODES: usize = 30;
const DEFLATE_LENGTH_BASES: [u16; DEFLATE_LENGTH_CODES] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const DEFLATE_LENGTH_EXTRA_BITS: [u8; DEFLATE_LENGTH_CODES] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DEFLATE_DISTANCE_BASES: [u16; DEFLATE_USED_DISTANCE_CODES] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DEFLATE_DISTANCE_EXTRA_BITS: [u8; DEFLATE_USED_DISTANCE_CODES] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];
const PNG_SRGB_BYTES: usize = 1;
const PNG_UNAPPLIED_PIXBUF_CHUNKS: [[u8; PNG_CHUNK_TYPE_BYTES]; 10] = [
    *b"sRGB", *b"iCCP", *b"cHRM", *b"gAMA", *b"cICP", *b"mDCV", *b"cLLI", *b"acTL", *b"fcTL",
    *b"fdAT",
];
const PNG_CHUNK_COUNT: usize = 4;
const PNG_FIXED_BYTES: usize = PNG_SIGNATURE.len()
    + PNG_CHUNK_COUNT * PNG_CHUNK_FRAMING_BYTES
    + PNG_HEADER_BYTES
    + PNG_SRGB_BYTES;
const PNG_GRAY_COLOR_TYPE: u8 = 0;
const PNG_RGB_COLOR_TYPE: u8 = 2;
const PNG_INDEXED_COLOR_TYPE: u8 = 3;
const PNG_DEPTH_ONE: u8 = 1;
const PNG_DEPTH_TWO: u8 = 2;
const PNG_DEPTH_FOUR: u8 = 4;
const PNG_DEPTH_EIGHT: u8 = u8::BITS as u8;
const PNG_DEPTH_SIXTEEN: u8 = u16::BITS as u8;
const PNG_GRAY_ALPHA_COLOR_TYPE: u8 = 4;
const PNG_RGBA_COLOR_TYPE: u8 = 6;
const PNG_RGB_CHANNELS: usize = 3;
const PNG_GRAY_ALPHA_CHANNELS: usize = 2;
const PNG_MAX_PALETTE_ENTRIES: usize = u8::MAX as usize + 1;
const PNG_TRANSPARENCY_SAMPLE_BYTES: usize = std::mem::size_of::<u16>();
const PNG_FILTER_NONE: u8 = 0;
const PNG_DEFLATE_METHOD: u8 = 0;
const PNG_NONINTERLACED: u8 = 0;
const PNG_ADAM7_INTERLACED: u8 = 1;
const PNG_MAX_PASSES: usize = 7;
const PNG_ICC_NAME_MAX_BYTES: usize = 79;
const PNG_ICC_NAME_SPACE: u8 = b' ';
const PNG_ICC_ASCII_LAST: u8 = 0x7e;
const PNG_ICC_LATIN1_FIRST: u8 = 0xa1;
const PNG_ICC_INTENT_OFFSET: usize = 64;
const PNG_RELATIVE_COLORIMETRIC: u8 = 1;
const ZLIB_STORED_HEADER: [u8; 2] = [0x78, 0x01];
const DEFLATE_STORED_BYTES: usize = u16::MAX as usize;
const DEFLATE_STORED_FRAMING: usize = 1 + std::mem::size_of::<u16>() * 2;
const ADLER_MODULUS: u32 = 65_521;
const ADLER_LOW_BITS: u32 = u16::BITS;
const CRC_POLYNOMIAL: u32 = 0xedb8_8320;
const CRC_TABLE_ENTRIES: usize = u8::MAX as usize + 1;
const CRC_TABLE: [u32; CRC_TABLE_ENTRIES] = crc_table();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PngEncodeError {
    PixelCountMismatch,
    ByteLimit,
    SizeOverflow,
}

impl fmt::Display for PngEncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PNG encoding rejected: {self:?}")
    }
}

impl std::error::Error for PngEncodeError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PngEncodeOptions {
    pub max_bytes: usize,
}

impl Default for PngEncodeOptions {
    fn default() -> Self {
        Self {
            max_bytes: MAX_PNG_BYTES,
        }
    }
}

/// Owned RGBA8 noninterlaced PNG with sRGB metadata and stored DEFLATE blocks. The input profile
/// is explicit; output is sRGB relative-colorimetric with straight alpha. No ICC or file I/O.
#[derive(Debug)]
pub struct EncodedPng {
    dimensions: PixelDimensions,
    bytes: Vec<u8>,
}

impl EncodedPng {
    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }
}

pub fn encode_png_rgba(
    dimensions: PixelDimensions,
    pixels: &[RgbaPixel],
    source_profile: RgbProfile,
    options: PngEncodeOptions,
) -> Result<EncodedPng, PngEncodeError> {
    let expected_pixels =
        usize::try_from(dimensions.pixel_count()).map_err(|_| PngEncodeError::SizeOverflow)?;
    if pixels.len() != expected_pixels {
        return Err(PngEncodeError::PixelCountMismatch);
    }
    if options.max_bytes == 0 || options.max_bytes > MAX_PNG_BYTES {
        return Err(PngEncodeError::ByteLimit);
    }
    let width = dimensions.width() as usize;
    let row_bytes = width
        .checked_mul(RGBA_CHANNELS)
        .and_then(|value| value.checked_add(1))
        .ok_or(PngEncodeError::SizeOverflow)?;
    let filtered_bytes = row_bytes
        .checked_mul(dimensions.height() as usize)
        .ok_or(PngEncodeError::SizeOverflow)?;
    let blocks = filtered_bytes.div_ceil(DEFLATE_STORED_BYTES);
    let deflate_bytes = blocks
        .checked_mul(DEFLATE_STORED_FRAMING)
        .and_then(|value| value.checked_add(filtered_bytes))
        .ok_or(PngEncodeError::SizeOverflow)?;
    let zlib_bytes = deflate_bytes
        .checked_add(ZLIB_STORED_HEADER.len() + std::mem::size_of::<u32>())
        .ok_or(PngEncodeError::SizeOverflow)?;
    let output_bytes = PNG_FIXED_BYTES
        .checked_add(zlib_bytes)
        .ok_or(PngEncodeError::SizeOverflow)?;
    if output_bytes > options.max_bytes {
        return Err(PngEncodeError::ByteLimit);
    }
    let mut bytes = Vec::with_capacity(output_bytes);
    bytes.extend_from_slice(&PNG_SIGNATURE);
    let mut header = [0; PNG_HEADER_BYTES];
    let dimension_bytes = std::mem::size_of::<u32>();
    header[..dimension_bytes].copy_from_slice(&dimensions.width().to_be_bytes());
    header[dimension_bytes..dimension_bytes * 2]
        .copy_from_slice(&dimensions.height().to_be_bytes());
    header[dimension_bytes * 2..].copy_from_slice(&[
        u8::BITS as u8,
        PNG_RGBA_COLOR_TYPE,
        PNG_DEFLATE_METHOD,
        PNG_FILTER_NONE,
        PNG_NONINTERLACED,
    ]);
    append_chunk(&mut bytes, *b"IHDR", &header);
    append_chunk(&mut bytes, *b"sRGB", &[PNG_RELATIVE_COLORIMETRIC]);
    bytes.extend_from_slice(&(zlib_bytes as u32).to_be_bytes());
    let checksum_start = bytes.len();
    bytes.extend_from_slice(b"IDAT");
    bytes.extend_from_slice(&ZLIB_STORED_HEADER);

    // Serialize filter markers and converted pixels directly into stored blocks;
    // row/block boundaries are independent, so no temporary scanline owner exists.
    let mut source = pixels.chunks_exact(width).flat_map(|row| {
        std::iter::once(PNG_FILTER_NONE).chain(row.iter().flat_map(move |pixel| {
            let output = if source_profile == RgbProfile::Srgb {
                *pixel
            } else {
                let converted = ProfiledColor::from_pixel(*pixel, source_profile);
                converted.convert(RgbProfile::Srgb).color.to_pixel()
            };
            [output.red, output.green, output.blue, output.alpha]
        }))
    });
    let mut low = 1u32;
    let mut high = 0u32;
    let mut remaining = filtered_bytes;
    while remaining != 0 {
        let length = remaining.min(DEFLATE_STORED_BYTES) as u16;
        bytes.push(u8::from(remaining == usize::from(length)));
        bytes.extend_from_slice(&length.to_le_bytes());
        bytes.extend_from_slice(&(!length).to_le_bytes());
        for _ in 0..length {
            let value = source.next().expect("validated complete RGBA scanlines");
            bytes.push(value);
            low = (low + u32::from(value)) % ADLER_MODULUS;
            high = (high + low) % ADLER_MODULUS;
        }
        remaining -= usize::from(length);
    }
    bytes.extend_from_slice(&((high << ADLER_LOW_BITS) | low).to_be_bytes());
    let checksum = crc32(&bytes[checksum_start..]);
    bytes.extend_from_slice(&checksum.to_be_bytes());
    append_chunk(&mut bytes, *b"IEND", &[]);
    Ok(EncodedPng { dimensions, bytes })
}

#[derive(Clone, Debug)]
pub enum PngDecodeError {
    InvalidSignature,
    InvalidDimensions,
    InvalidChunk,
    InvalidOrder,
    InvalidChecksum,
    InvalidZlib,
    InvalidFilter,
    InvalidHuffman,
    InvalidBackReference,
    InvalidPaletteIndex,
    Truncated,
    UnsupportedFormat,
    UnsupportedCompression,
    UnsupportedProfile,
    MissingProfile,
    UnsupportedChunk([u8; PNG_CHUNK_TYPE_BYTES]),
    ByteLimit,
    SizeOverflow,
    Icc(Arc<IccError>),
    ConflictingProfiles,
    UnsupportedIccIntent(u32),
    /// Admitted scanline or pixel storage could not be allocated; nothing was decoded.
    AllocationFailed,
}

impl PngDecodeError {
    pub fn icc_error(&self) -> Option<&IccError> {
        match self {
            Self::Icc(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl fmt::Display for PngDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "PNG decoding rejected: {self:?}")
    }
}

impl std::error::Error for PngDecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.icc_error()
            .map(|error| error as &(dyn std::error::Error + 'static))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PngDecodeOptions {
    pub max_bytes: usize,
    pub max_decoded_bytes: usize,
    pub unmarked_profile: Option<RgbProfile>,
    pub ignore_color_metadata: bool,
}

impl Default for PngDecodeOptions {
    fn default() -> Self {
        Self {
            max_bytes: MAX_PNG_BYTES,
            max_decoded_bytes: MAX_PNG_BYTES,
            unmarked_profile: None,
            ignore_color_metadata: false,
        }
    }
}

impl PngDecodeOptions {
    /// GdkPixbuf's PNG loader: samples are sRGB and color/APNG chunks are skipped unapplied,
    /// so files with gAMA, cHRM, iCCP or animation chunks load their default image unconverted.
    pub fn pixbuf() -> Self {
        Self {
            unmarked_profile: Some(RgbProfile::Srgb),
            ignore_color_metadata: true,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PngSampleLayout {
    Grayscale,
    GrayscaleAlpha,
    Rgb,
    Rgba,
    Indexed,
}

impl PngSampleLayout {
    fn from_color_type(value: u8) -> Result<Self, PngDecodeError> {
        match value {
            PNG_GRAY_COLOR_TYPE => Ok(Self::Grayscale),
            PNG_GRAY_ALPHA_COLOR_TYPE => Ok(Self::GrayscaleAlpha),
            PNG_RGB_COLOR_TYPE => Ok(Self::Rgb),
            PNG_RGBA_COLOR_TYPE => Ok(Self::Rgba),
            PNG_INDEXED_COLOR_TYPE => Ok(Self::Indexed),
            _ => Err(PngDecodeError::UnsupportedFormat),
        }
    }

    const fn channels(self) -> usize {
        match self {
            Self::Grayscale | Self::Indexed => 1,
            Self::GrayscaleAlpha => PNG_GRAY_ALPHA_CHANNELS,
            Self::Rgb => PNG_RGB_CHANNELS,
            Self::Rgba => RGBA_CHANNELS,
        }
    }
}

#[derive(Clone, Copy)]
struct PngSampleEncoding {
    layout: PngSampleLayout,
    bit_depth: u8,
}

impl PngSampleEncoding {
    fn new(layout: PngSampleLayout, bit_depth: u8) -> Result<Self, PngDecodeError> {
        let valid = match layout {
            PngSampleLayout::Grayscale => matches!(
                bit_depth,
                PNG_DEPTH_ONE
                    | PNG_DEPTH_TWO
                    | PNG_DEPTH_FOUR
                    | PNG_DEPTH_EIGHT
                    | PNG_DEPTH_SIXTEEN
            ),
            PngSampleLayout::Indexed => matches!(
                bit_depth,
                PNG_DEPTH_ONE | PNG_DEPTH_TWO | PNG_DEPTH_FOUR | PNG_DEPTH_EIGHT
            ),
            _ => matches!(bit_depth, PNG_DEPTH_EIGHT | PNG_DEPTH_SIXTEEN),
        };
        if !valid {
            return Err(PngDecodeError::UnsupportedFormat);
        }
        Ok(Self { layout, bit_depth })
    }

    fn row_bytes(self, width: usize) -> Result<usize, PngDecodeError> {
        let bits = width
            .checked_mul(self.layout.channels())
            .and_then(|value| value.checked_mul(usize::from(self.bit_depth)))
            .ok_or(PngDecodeError::SizeOverflow)?;
        bits.div_ceil(u8::BITS as usize)
            .checked_add(1)
            .ok_or(PngDecodeError::SizeOverflow)
    }

    fn filter_stride(self) -> usize {
        (self.layout.channels() * usize::from(self.bit_depth)).div_ceil(u8::BITS as usize)
    }

    fn maximum(self) -> u16 {
        if self.bit_depth == PNG_DEPTH_SIXTEEN {
            u16::MAX
        } else {
            (1u16 << self.bit_depth) - 1
        }
    }

    fn sample(self, row: &[u8], index: usize) -> u16 {
        match self.bit_depth {
            PNG_DEPTH_SIXTEEN => {
                let offset = index * PNG_TRANSPARENCY_SAMPLE_BYTES;
                u16::from_be_bytes([row[offset], row[offset + 1]])
            }
            PNG_DEPTH_EIGHT => u16::from(row[index]),
            _ => {
                let position = index * usize::from(self.bit_depth);
                let shift =
                    u8::BITS as usize - usize::from(self.bit_depth) - position % u8::BITS as usize;
                u16::from(row[position / u8::BITS as usize] >> shift) & self.maximum()
            }
        }
    }

    fn pixel(
        self,
        row: &[u8],
        index: usize,
        palette: &PngPalette,
        transparency: Option<PngTransparentColor>,
        icc: Option<&IccProfile>,
    ) -> Result<RgbaPixel, PngDecodeError> {
        let offset = index * self.layout.channels();
        let first = self.sample(row, offset);
        if self.layout == PngSampleLayout::Indexed {
            let pixel = palette.pixel(usize::from(first))?;
            return png_palette_pixel(pixel, icc);
        }
        let raw = match self.layout {
            PngSampleLayout::Grayscale => [first, first, first, self.maximum()],
            PngSampleLayout::GrayscaleAlpha => [first, first, first, self.sample(row, offset + 1)],
            PngSampleLayout::Rgb => [
                first,
                self.sample(row, offset + 1),
                self.sample(row, offset + 2),
                self.maximum(),
            ],
            PngSampleLayout::Rgba => [
                first,
                self.sample(row, offset + 1),
                self.sample(row, offset + 2),
                self.sample(row, offset + 3),
            ],
            PngSampleLayout::Indexed => {
                return Err(PngDecodeError::InvalidPaletteIndex);
            }
        };
        let transparent = match transparency {
            Some(PngTransparentColor::Grayscale(value)) => first == value,
            Some(PngTransparentColor::Rgb { red, green, blue }) => {
                raw[..PNG_RGB_CHANNELS] == [red, green, blue]
            }
            None => false,
        };
        if let Some(icc) = icc {
            let maximum = f64::from(self.maximum());
            let channels = [raw[0], raw[1], raw[2]].map(|sample| f64::from(sample) / maximum);
            let alpha = if transparent {
                0.0
            } else {
                f64::from(raw[3]) / maximum
            };
            return png_icc_pixel(icc, channels, alpha);
        }
        let maximum = u32::from(self.maximum());
        let scale =
            |value: u16| ((u32::from(value) * u32::from(u8::MAX) + maximum / 2) / maximum) as u8;
        let alpha = if transparent { 0 } else { scale(raw[3]) };
        Ok(RgbaPixel::new(
            scale(raw[0]),
            scale(raw[1]),
            scale(raw[2]),
            alpha,
        ))
    }
}

fn png_icc_pixel(
    profile: &IccProfile,
    channels: [f64; PNG_RGB_CHANNELS],
    alpha: f64,
) -> Result<RgbaPixel, PngDecodeError> {
    let converted = profile
        .to_color(channels, alpha, RgbProfile::Srgb)
        .map_err(|error| PngDecodeError::Icc(Arc::new(error)))?;
    Ok(converted.color.to_pixel())
}

fn png_palette_pixel(
    pixel: RgbaPixel,
    icc: Option<&IccProfile>,
) -> Result<RgbaPixel, PngDecodeError> {
    let Some(icc) = icc else {
        return Ok(pixel);
    };
    let maximum = f64::from(u8::MAX);
    png_icc_pixel(
        icc,
        [pixel.red, pixel.green, pixel.blue].map(|sample| f64::from(sample) / maximum),
        f64::from(pixel.alpha) / maximum,
    )
}

#[derive(Debug)]
struct PngPalette {
    colors: [RgbaPixel; PNG_MAX_PALETTE_ENTRIES],
    len: usize,
    transparency_declared: bool,
}

impl PngPalette {
    fn new() -> Self {
        Self {
            colors: [RgbaPixel::BLACK; PNG_MAX_PALETTE_ENTRIES],
            len: 0,
            transparency_declared: false,
        }
    }

    fn pixel(&self, index: usize) -> Result<RgbaPixel, PngDecodeError> {
        self.colors[..self.len]
            .get(index)
            .copied()
            .ok_or(PngDecodeError::InvalidPaletteIndex)
    }
}

/// Direct transparent-color keys stay in the original sample domain (sixteen-bit comparison before
/// RGBA8 reduction); indexed alpha belongs to the palette.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PngTransparentColor {
    Grayscale(u16),
    Rgb { red: u16, green: u16, blue: u16 },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PngInterlace {
    None,
    Adam7,
}

impl PngInterlace {
    fn from_byte(value: u8) -> Result<Self, PngDecodeError> {
        match value {
            PNG_NONINTERLACED => Ok(Self::None),
            PNG_ADAM7_INTERLACED => Ok(Self::Adam7),
            _ => Err(PngDecodeError::UnsupportedFormat),
        }
    }

    fn patterns(self) -> &'static [PngPassPattern] {
        match self {
            Self::None => &PNG_FULL_PASSES,
            Self::Adam7 => &PNG_ADAM7_PASSES,
        }
    }
}

#[derive(Clone, Copy)]
struct PngPassPattern {
    x_start: usize,
    y_start: usize,
    x_step: usize,
    y_step: usize,
}

const fn pass(x_start: usize, y_start: usize, x_step: usize, y_step: usize) -> PngPassPattern {
    PngPassPattern {
        x_start,
        y_start,
        x_step,
        y_step,
    }
}

const PNG_FULL_PASSES: [PngPassPattern; 1] = [pass(0, 0, 1, 1)];
const PNG_ADAM7_PASSES: [PngPassPattern; PNG_MAX_PASSES] = [
    pass(0, 0, 8, 8),
    pass(4, 0, 8, 8),
    pass(0, 4, 4, 8),
    pass(2, 0, 4, 4),
    pass(0, 2, 2, 4),
    pass(1, 0, 2, 2),
    pass(0, 1, 1, 2),
];

#[derive(Clone, Copy)]
struct PngPass {
    pattern: PngPassPattern,
    width: usize,
    row_bytes: usize,
    offset: usize,
    bytes: usize,
}

struct PngScanlinePlan {
    passes: Vec<PngPass>,
    bytes: usize,
}

impl PngScanlinePlan {
    fn new(
        dimensions: PixelDimensions,
        encoding: PngSampleEncoding,
        interlace: PngInterlace,
    ) -> Result<Self, PngDecodeError> {
        let mut plan = Self {
            passes: Vec::new(),
            bytes: 0,
        };
        let mut covered_pixels = 0usize;
        for &pattern in interlace.patterns() {
            let width = (dimensions.width() as usize)
                .saturating_sub(pattern.x_start)
                .div_ceil(pattern.x_step);
            let height = (dimensions.height() as usize)
                .saturating_sub(pattern.y_start)
                .div_ceil(pattern.y_step);
            if width == 0 || height == 0 {
                continue;
            }
            let row_bytes = encoding.row_bytes(width)?;
            let bytes = row_bytes
                .checked_mul(height)
                .ok_or(PngDecodeError::SizeOverflow)?;
            let pass = PngPass {
                pattern,
                width,
                row_bytes,
                offset: plan.bytes,
                bytes,
            };
            plan.bytes = plan
                .bytes
                .checked_add(bytes)
                .ok_or(PngDecodeError::SizeOverflow)?;
            covered_pixels = width
                .checked_mul(height)
                .and_then(|value| value.checked_add(covered_pixels))
                .ok_or(PngDecodeError::SizeOverflow)?;
            plan.passes.push(pass);
        }
        if covered_pixels
            != usize::try_from(dimensions.pixel_count())
                .map_err(|_| PngDecodeError::SizeOverflow)?
        {
            return Err(PngDecodeError::InvalidDimensions);
        }
        Ok(plan)
    }

    fn reconstruct(
        &self,
        filtered: &mut [u8],
        pixels: &mut [RgbaPixel],
        description: &PngDescription<'_>,
        icc: Option<&IccProfile>,
    ) -> Result<(), PngDecodeError> {
        let image_width = description.dimensions.width() as usize;
        for pass in &self.passes {
            let rows = &mut filtered[pass.offset..pass.offset + pass.bytes];
            // Each reduced image starts a new filter history and independently
            // packed rows. The immutable pass patterns partition the full image.
            reconstruct_png_rows(rows, pass.row_bytes, description.encoding.filter_stride())?;
            for (row_index, row) in rows.chunks_exact(pass.row_bytes).enumerate() {
                let y = pass.pattern.y_start + row_index * pass.pattern.y_step;
                for column in 0..pass.width {
                    let x = pass.pattern.x_start + column * pass.pattern.x_step;
                    *pixels
                        .get_mut(y * image_width + x)
                        .ok_or(PngDecodeError::InvalidDimensions)? = description.encoding.pixel(
                        &row[1..],
                        column,
                        &description.palette,
                        description.transparency,
                        icc,
                    )?;
                }
            }
        }
        Ok(())
    }
}

/// Inflate accounting of the image (IDAT) zlib stream: deflate blocks by type, and output bytes
/// by origin (stored copies, Huffman literals, back-reference copies); embedded ICC not counted.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PngInflateReport {
    pub stored_blocks: usize,
    pub fixed_blocks: usize,
    pub dynamic_blocks: usize,
    pub stored_bytes: usize,
    pub literal_bytes: usize,
    pub backreference_bytes: usize,
}

/// Expands gray/RGB/indexed PNG (including Adam7) to RGBA8; CRC, Adler, framing and exact length
/// are verified before output. Unsupported encodings refuse; ancillary metadata is not applied.
#[derive(Debug)]
pub struct DecodedPng {
    dimensions: PixelDimensions,
    profile: RgbProfile,
    pixels: Vec<RgbaPixel>,
    palette: PngPalette,
    icc: Option<PngEmbeddedIcc>,
    inflate: PngInflateReport,
}

impl DecodedPng {
    pub const fn inflate_report(&self) -> PngInflateReport {
        self.inflate
    }

    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub const fn profile(&self) -> RgbProfile {
        self.profile
    }

    pub fn embedded_icc(&self) -> Option<&PngEmbeddedIcc> {
        self.icc.as_ref()
    }

    pub fn pixels(&self) -> &[RgbaPixel] {
        &self.pixels
    }

    pub fn palette(&self) -> Option<&[RgbaPixel]> {
        if self.palette.len == 0 {
            None
        } else {
            Some(&self.palette.colors[..self.palette.len])
        }
    }

    pub fn into_pixels(self) -> Vec<RgbaPixel> {
        self.pixels
    }
}

/// Decode a borrowed PNG; every failure leaves the input untouched and returns no partial image.
/// Scanline and pixel storage are reserved fallibly after the byte limits admit them.
pub fn decode_png_rgba(
    input: &[u8],
    options: PngDecodeOptions,
) -> Result<DecodedPng, PngDecodeError> {
    if options.max_bytes == 0
        || options.max_bytes > MAX_PNG_BYTES
        || input.len() > options.max_bytes
        || options.max_decoded_bytes == 0
        || options.max_decoded_bytes > MAX_PNG_BYTES
    {
        return Err(PngDecodeError::ByteLimit);
    }
    let mut description = describe_png(input, options.ignore_color_metadata)?;
    let icc = description
        .icc
        .map(|chunk| chunk.decode(options.max_decoded_bytes))
        .transpose()?;
    let parsed_icc = icc.as_ref().map(|icc| icc.profile.as_ref());
    let profile = if icc.is_some() || description.intent.is_some() {
        RgbProfile::Srgb
    } else {
        options
            .unmarked_profile
            .ok_or(PngDecodeError::MissingProfile)?
    };
    let plan = PngScanlinePlan::new(
        description.dimensions,
        description.encoding,
        description.interlace,
    )?;
    let filtered_bytes = plan.bytes;
    let pixel_count = usize::try_from(description.dimensions.pixel_count())
        .map_err(|_| PngDecodeError::SizeOverflow)?;
    let pixel_bytes = pixel_count
        .checked_mul(std::mem::size_of::<RgbaPixel>())
        .ok_or(PngDecodeError::SizeOverflow)?;
    if filtered_bytes > options.max_decoded_bytes || pixel_bytes > options.max_decoded_bytes {
        return Err(PngDecodeError::ByteLimit);
    }
    let mut filtered = Vec::new();
    filtered
        .try_reserve_exact(filtered_bytes)
        .map_err(|_| PngDecodeError::AllocationFailed)?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(pixel_count)
        .map_err(|_| PngDecodeError::AllocationFailed)?;
    pixels.resize(pixel_count, RgbaPixel::TRANSPARENT);
    let mut source = PngIdatBytes {
        chunks: description.idat,
        payload: &[],
    };
    let mut inflate = PngInflateReport::default();
    decode_zlib(
        &mut source,
        &mut filtered,
        Some(filtered_bytes),
        options.max_decoded_bytes,
        &mut inflate,
    )?;
    plan.reconstruct(&mut filtered, &mut pixels, &description, parsed_icc)?;
    if parsed_icc.is_some() {
        for pixel in &mut description.palette.colors[..description.palette.len] {
            *pixel = png_palette_pixel(*pixel, parsed_icc)?;
        }
    }
    Ok(DecodedPng {
        dimensions: description.dimensions,
        profile,
        pixels,
        palette: description.palette,
        icc,
        inflate,
    })
}

/// Supported embedded profile and original Latin1 name; pixels are already sRGB, so this profile
/// records source authority and never overrides output pixels.
#[derive(Debug)]
pub struct PngEmbeddedIcc {
    name: Vec<u8>,
    profile: Arc<IccProfile>,
}

impl PngEmbeddedIcc {
    pub fn name(&self) -> &[u8] {
        &self.name
    }

    pub fn profile(&self) -> &Arc<IccProfile> {
        &self.profile
    }
}

#[derive(Clone, Copy)]
struct PngIccChunk<'a> {
    name: &'a [u8],
    compressed: &'a [u8],
}

impl<'a> PngIccChunk<'a> {
    fn new(data: &'a [u8]) -> Result<Self, PngDecodeError> {
        let end = data
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(PngDecodeError::InvalidChunk)?;
        let name = &data[..end];
        if name.is_empty()
            || name.len() > PNG_ICC_NAME_MAX_BYTES
            || name[0] == PNG_ICC_NAME_SPACE
            || name[name.len() - 1] == PNG_ICC_NAME_SPACE
            || name.windows(2).any(|pair| pair == [PNG_ICC_NAME_SPACE; 2])
            || name.iter().any(|byte| {
                !((PNG_ICC_NAME_SPACE..=PNG_ICC_ASCII_LAST).contains(byte)
                    || *byte >= PNG_ICC_LATIN1_FIRST)
            })
        {
            return Err(PngDecodeError::InvalidChunk);
        }
        let compressed = data.get(end + 1..).ok_or(PngDecodeError::Truncated)?;
        if compressed.first().copied() != Some(PNG_DEFLATE_METHOD) {
            return Err(PngDecodeError::UnsupportedCompression);
        }
        let compressed = &compressed[1..];
        if compressed.is_empty() {
            return Err(PngDecodeError::Truncated);
        }
        Ok(Self { name, compressed })
    }

    fn decode(self, max_bytes: usize) -> Result<PngEmbeddedIcc, PngDecodeError> {
        let mut decoded = Vec::new();
        let mut source = self.compressed.iter().copied();
        let trailing = decode_zlib(
            &mut source,
            &mut decoded,
            None,
            max_bytes.min(MAX_ICC_PROFILE_BYTES),
            &mut PngInflateReport::default(),
        )?;
        if trailing != 0 {
            return Err(PngDecodeError::InvalidZlib);
        }
        let profile =
            IccProfile::parse(&decoded).map_err(|error| PngDecodeError::Icc(Arc::new(error)))?;
        let rendering_intent =
            big_u32(&decoded[PNG_ICC_INTENT_OFFSET..PNG_ICC_INTENT_OFFSET + PNG_INTEGER_BYTES]);
        if rendering_intent != u32::from(PNG_RELATIVE_COLORIMETRIC) {
            return Err(PngDecodeError::UnsupportedIccIntent(rendering_intent));
        }
        Ok(PngEmbeddedIcc {
            name: self.name.to_vec(),
            profile: Arc::new(profile),
        })
    }
}

struct PngDescription<'a> {
    dimensions: PixelDimensions,
    interlace: PngInterlace,
    encoding: PngSampleEncoding,
    transparency: Option<PngTransparentColor>,
    palette: PngPalette,
    intent: Option<u8>,
    idat: &'a [u8],
    icc: Option<PngIccChunk<'a>>,
}

fn describe_png(
    input: &[u8],
    ignore_color_metadata: bool,
) -> Result<PngDescription<'_>, PngDecodeError> {
    if !input.starts_with(&PNG_SIGNATURE) {
        return Err(PngDecodeError::InvalidSignature);
    }
    let mut cursor = PNG_SIGNATURE.len();
    let mut dimensions = None;
    let mut interlace = PngInterlace::None;
    let mut encoding = PngSampleEncoding {
        layout: PngSampleLayout::Rgba,
        bit_depth: PNG_DEPTH_EIGHT,
    };
    let mut transparency = None;
    let mut palette = PngPalette::new();
    let mut intent = None;
    let mut icc = None;
    let mut idat_start = None;
    let mut idat_end = cursor;
    let mut idat_closed = false;
    while cursor < input.len() {
        let prefix_end = cursor
            .checked_add(PNG_CHUNK_PREFIX_BYTES)
            .ok_or(PngDecodeError::SizeOverflow)?;
        let prefix = input
            .get(cursor..prefix_end)
            .ok_or(PngDecodeError::Truncated)?;
        let length = big_u32(&prefix[..PNG_INTEGER_BYTES]) as usize;
        let data_end = prefix_end
            .checked_add(length)
            .ok_or(PngDecodeError::SizeOverflow)?;
        let chunk_end = data_end
            .checked_add(PNG_INTEGER_BYTES)
            .ok_or(PngDecodeError::SizeOverflow)?;
        let chunk = input
            .get(cursor..chunk_end)
            .ok_or(PngDecodeError::Truncated)?;
        let kind = [
            prefix[PNG_INTEGER_BYTES],
            prefix[PNG_INTEGER_BYTES + 1],
            prefix[PNG_INTEGER_BYTES + 2],
            prefix[PNG_INTEGER_BYTES + 3],
        ];
        if !kind.iter().all(u8::is_ascii_alphabetic) {
            return Err(PngDecodeError::InvalidChunk);
        }
        let data = &input[prefix_end..data_end];
        if crc32(&chunk[PNG_INTEGER_BYTES..chunk.len() - PNG_INTEGER_BYTES])
            != big_u32(&chunk[chunk.len() - PNG_INTEGER_BYTES..])
        {
            return Err(PngDecodeError::InvalidChecksum);
        }
        if dimensions.is_none() && kind != *b"IHDR" {
            return Err(PngDecodeError::InvalidOrder);
        }
        if idat_start.is_some() && kind != *b"IDAT" {
            idat_closed = true;
        }
        if ignore_color_metadata && PNG_UNAPPLIED_PIXBUF_CHUNKS.contains(&kind) {
            cursor = chunk_end;
            continue;
        }
        match &kind {
            b"IHDR" => {
                if dimensions.is_some() || data.len() != PNG_HEADER_BYTES {
                    return Err(PngDecodeError::InvalidOrder);
                }
                let properties = &data[PNG_DIMENSION_BYTES..];
                if properties[2..4] != [PNG_DEFLATE_METHOD, PNG_FILTER_NONE] {
                    return Err(PngDecodeError::UnsupportedFormat);
                }
                interlace = PngInterlace::from_byte(properties[4])?;
                encoding = PngSampleEncoding::new(
                    PngSampleLayout::from_color_type(properties[1])?,
                    properties[0],
                )?;
                dimensions = Some(
                    PixelDimensions::new(
                        big_u32(&data[..PNG_INTEGER_BYTES]),
                        big_u32(&data[PNG_INTEGER_BYTES..PNG_DIMENSION_BYTES]),
                    )
                    .map_err(|_| PngDecodeError::InvalidDimensions)?,
                );
            }
            b"sRGB" => {
                if icc.is_some() {
                    return Err(PngDecodeError::ConflictingProfiles);
                }
                if intent.is_some()
                    || idat_start.is_some()
                    || palette.len != 0
                    || data.len() != PNG_SRGB_BYTES
                    || data[0] > PNG_LAST_RENDERING_INTENT
                {
                    return Err(PngDecodeError::InvalidOrder);
                }
                intent = Some(data[0]);
            }
            b"iCCP" => {
                if icc.is_some() || intent.is_some() {
                    return Err(PngDecodeError::ConflictingProfiles);
                }
                if idat_start.is_some() || palette.len != 0 {
                    return Err(PngDecodeError::InvalidOrder);
                }
                if !matches!(
                    encoding.layout,
                    PngSampleLayout::Rgb | PngSampleLayout::Rgba | PngSampleLayout::Indexed
                ) {
                    return Err(PngDecodeError::UnsupportedProfile);
                }
                icc = Some(PngIccChunk::new(data)?);
            }
            b"PLTE" => {
                if palette.len != 0
                    || idat_start.is_some()
                    || transparency.is_some()
                    || palette.transparency_declared
                    || !matches!(
                        encoding.layout,
                        PngSampleLayout::Rgb | PngSampleLayout::Rgba | PngSampleLayout::Indexed
                    )
                    || data.is_empty()
                    || data.len() % PNG_RGB_CHANNELS != 0
                    || data.len() / PNG_RGB_CHANNELS > PNG_MAX_PALETTE_ENTRIES
                {
                    return Err(PngDecodeError::InvalidChunk);
                }
                let count = data.len() / PNG_RGB_CHANNELS;
                if encoding.layout == PngSampleLayout::Indexed
                    && count > 1usize << encoding.bit_depth
                {
                    return Err(PngDecodeError::InvalidChunk);
                }
                for (index, sample) in data.chunks_exact(PNG_RGB_CHANNELS).enumerate() {
                    palette.colors[index] =
                        RgbaPixel::new(sample[0], sample[1], sample[2], u8::MAX);
                }
                palette.len = count;
            }
            b"tRNS" => {
                if transparency.is_some() || palette.transparency_declared || idat_start.is_some() {
                    return Err(PngDecodeError::InvalidOrder);
                }
                if encoding.layout == PngSampleLayout::Indexed {
                    if palette.len == 0 || data.len() > palette.len {
                        return Err(PngDecodeError::InvalidChunk);
                    }
                    for (index, &alpha) in data.iter().enumerate() {
                        palette.colors[index].alpha = alpha;
                    }
                    palette.transparency_declared = true;
                } else {
                    transparency = Some(png_transparent_color(encoding, data)?);
                }
            }
            b"IDAT" => {
                if idat_closed || (encoding.layout == PngSampleLayout::Indexed && palette.len == 0)
                {
                    return Err(PngDecodeError::InvalidOrder);
                }
                idat_start.get_or_insert(cursor);
                idat_end = chunk_end;
            }
            b"IEND" => {
                if !data.is_empty() || chunk_end != input.len() {
                    return Err(PngDecodeError::InvalidOrder);
                }
                let start = idat_start.ok_or(PngDecodeError::InvalidOrder)?;
                return Ok(PngDescription {
                    dimensions: dimensions.ok_or(PngDecodeError::InvalidOrder)?,
                    encoding,
                    interlace,
                    transparency,
                    palette,
                    intent,
                    idat: &input[start..idat_end],
                    icc,
                });
            }
            b"cHRM" | b"gAMA" | b"cICP" | b"mDCV" | b"cLLI" => {
                return Err(PngDecodeError::UnsupportedProfile);
            }
            b"acTL" | b"fcTL" | b"fdAT" => {
                return Err(PngDecodeError::UnsupportedChunk(kind));
            }
            _ if kind[0].is_ascii_uppercase() => {
                return Err(PngDecodeError::UnsupportedChunk(kind));
            }
            _ => {}
        }
        cursor = chunk_end;
    }
    Err(PngDecodeError::Truncated)
}

fn png_transparent_color(
    encoding: PngSampleEncoding,
    data: &[u8],
) -> Result<PngTransparentColor, PngDecodeError> {
    let channels = match encoding.layout {
        PngSampleLayout::Grayscale => 1,
        PngSampleLayout::Rgb => PNG_RGB_CHANNELS,
        _ => {
            return Err(PngDecodeError::InvalidChunk);
        }
    };
    if data.len() != channels * PNG_TRANSPARENCY_SAMPLE_BYTES {
        return Err(PngDecodeError::InvalidChunk);
    }
    let mut values = [0; PNG_RGB_CHANNELS];
    for (index, sample) in data.chunks_exact(PNG_TRANSPARENCY_SAMPLE_BYTES).enumerate() {
        values[index] = u16::from_be_bytes([sample[0], sample[1]]) & encoding.maximum();
    }
    Ok(if encoding.layout == PngSampleLayout::Grayscale {
        PngTransparentColor::Grayscale(values[0])
    } else {
        PngTransparentColor::Rgb {
            red: values[0],
            green: values[1],
            blue: values[2],
        }
    })
}

struct PngIdatBytes<'a> {
    chunks: &'a [u8],
    payload: &'a [u8],
}

impl Iterator for PngIdatBytes<'_> {
    type Item = u8;

    fn next(&mut self) -> Option<u8> {
        // The private borrowed range contains only complete CRC-checked IDAT
        // chunks. Empty chunks and arbitrary splits never become zlib boundaries.
        while self.payload.is_empty() {
            let length = big_u32(self.chunks.get(..PNG_INTEGER_BYTES)?) as usize;
            let end = PNG_CHUNK_PREFIX_BYTES.checked_add(length)?;
            self.payload = self.chunks.get(PNG_CHUNK_PREFIX_BYTES..end)?;
            self.chunks = self.chunks.get(end.checked_add(PNG_INTEGER_BYTES)?..)?;
        }
        let (first, rest) = self.payload.split_first()?;
        self.payload = rest;
        Some(*first)
    }
}

struct DeflateBits<'source, S: Iterator<Item = u8>> {
    source: &'source mut S,
    pending: u8,
    remaining: u8,
}

impl<S: Iterator<Item = u8>> DeflateBits<'_, S> {
    fn read(&mut self, count: u8) -> Result<u16, PngDecodeError> {
        let mut value = 0;
        for shift in 0..count {
            if self.remaining == 0 {
                self.pending = png_byte(self.source)?;
                self.remaining = u8::BITS as u8;
            }
            value |= u16::from(self.pending & 1) << shift;
            self.pending >>= 1;
            self.remaining -= 1;
        }
        Ok(value)
    }

    fn align(&mut self) {
        self.pending = 0;
        self.remaining = 0;
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum DeflateAlphabet {
    CodeLength,
    LiteralLength,
    Distance,
}

struct DeflateHuffman {
    counts: [u16; DEFLATE_CODE_LEVELS],
    first: [u32; DEFLATE_CODE_LEVELS],
    offsets: [usize; DEFLATE_CODE_LEVELS],
    symbols: [u16; DEFLATE_LITERAL_CODES],
    max_bits: u8,
}

impl DeflateHuffman {
    fn new(lengths: &[u8], alphabet: DeflateAlphabet) -> Result<Self, PngDecodeError> {
        let mut result = Self {
            counts: [0; DEFLATE_CODE_LEVELS],
            first: [0; DEFLATE_CODE_LEVELS],
            offsets: [0; DEFLATE_CODE_LEVELS],
            symbols: [0; DEFLATE_LITERAL_CODES],
            max_bits: 0,
        };
        if lengths.len() > result.symbols.len() {
            return Err(PngDecodeError::InvalidHuffman);
        }
        let limit = if alphabet == DeflateAlphabet::CodeLength {
            DEFLATE_CODE_LENGTH_MAX_BITS
        } else {
            DEFLATE_MAX_CODE_BITS
        };
        let mut occupied = 0;
        for &length in lengths {
            if length > limit {
                return Err(PngDecodeError::InvalidHuffman);
            }
            if length != 0 {
                result.counts[usize::from(length)] += 1;
                result.max_bits = result.max_bits.max(length);
                occupied += 1;
            }
        }
        if occupied == 0 {
            return if alphabet == DeflateAlphabet::Distance {
                Ok(result)
            } else {
                Err(PngDecodeError::InvalidHuffman)
            };
        }
        let mut remaining = 1i32;
        for width in 1..DEFLATE_CODE_LEVELS {
            remaining = (remaining << 1) - i32::from(result.counts[width]);
            if remaining < 0 {
                return Err(PngDecodeError::InvalidHuffman);
            }
            result.first[width] =
                (result.first[width - 1] + u32::from(result.counts[width - 1])) << 1;
            result.offsets[width] =
                result.offsets[width - 1] + usize::from(result.counts[width - 1]);
        }
        // Only a singleton one-bit literal/distance alphabet may be incomplete.
        // A completely empty distance alphabet is retained for literal-only data.
        if remaining != 0
            && (alphabet == DeflateAlphabet::CodeLength || occupied != 1 || result.counts[1] != 1)
        {
            return Err(PngDecodeError::InvalidHuffman);
        }
        let mut next = result.offsets;
        for (symbol, &length) in lengths.iter().enumerate() {
            if length != 0 {
                let width = usize::from(length);
                result.symbols[next[width]] = symbol as u16;
                next[width] += 1;
            }
        }
        Ok(result)
    }

    fn decode<S: Iterator<Item = u8>>(
        &self,
        source: &mut DeflateBits<'_, S>,
    ) -> Result<u16, PngDecodeError> {
        let mut code = 0u32;
        for width in 1..=usize::from(self.max_bits) {
            // Packed bytes advance low-bit first; canonical Huffman codes grow
            // most-significant-code-bit first, unlike numeric extra fields.
            code = (code << 1) | u32::from(source.read(1)?);
            if let Some(offset) = code.checked_sub(self.first[width]) {
                if offset < u32::from(self.counts[width]) {
                    return Ok(self.symbols[self.offsets[width] + offset as usize]);
                }
            }
        }
        Err(PngDecodeError::InvalidHuffman)
    }
}

struct DeflateOutput<'a> {
    bytes: &'a mut Vec<u8>,
    expected: Option<usize>,
    limit: usize,
    window: usize,
    low: u32,
    high: u32,
}

impl DeflateOutput<'_> {
    // Refuses output beyond the expected length or byte limit before it is produced.
    fn reserve(&self, length: usize) -> Result<(), PngDecodeError> {
        let end = self
            .bytes
            .len()
            .checked_add(length)
            .ok_or(PngDecodeError::SizeOverflow)?;
        if self.expected.is_some_and(|expected| end > expected) {
            return Err(PngDecodeError::InvalidZlib);
        }
        if end > self.limit {
            return Err(PngDecodeError::ByteLimit);
        }
        Ok(())
    }

    fn push(&mut self, value: u8) -> Result<(), PngDecodeError> {
        self.reserve(1)?;
        self.bytes.push(value);
        self.low = (self.low + u32::from(value)) % ADLER_MODULUS;
        self.high = (self.high + self.low) % ADLER_MODULUS;
        Ok(())
    }

    fn copy(&mut self, length: usize, distance: usize) -> Result<(), PngDecodeError> {
        if distance == 0 || distance > self.bytes.len() || distance > self.window {
            return Err(PngDecodeError::InvalidBackReference);
        }
        self.reserve(length)?;
        for _ in 0..length {
            // Each byte may reference a just-appended byte of this same match.
            let value = self.bytes[self.bytes.len() - distance];
            self.push(value)?;
        }
        Ok(())
    }
}

// Inflates one zlib stream, counting into report, and returns the unread trailing byte count.
fn decode_zlib<S: Iterator<Item = u8>>(
    source: &mut S,
    output: &mut Vec<u8>,
    expected: Option<usize>,
    limit: usize,
    report: &mut PngInflateReport,
) -> Result<usize, PngDecodeError> {
    let cmf = png_byte(source)?;
    let flags = png_byte(source)?;
    if cmf & ZLIB_METHOD_MASK != ZLIB_DEFLATE
        || cmf >> ZLIB_WINDOW_SHIFT > ZLIB_MAX_WINDOW
        || u16::from_be_bytes([cmf, flags]) % ZLIB_HEADER_MODULUS != 0
        || flags & ZLIB_DICTIONARY_MASK != 0
    {
        return Err(PngDecodeError::InvalidZlib);
    }
    let mut bits = DeflateBits {
        source,
        pending: 0,
        remaining: 0,
    };
    let mut sink = DeflateOutput {
        bytes: output,
        expected,
        limit,
        window: 1usize << (u32::from(cmf >> ZLIB_WINDOW_SHIFT) + ZLIB_MIN_WINDOW_BITS),
        low: 1,
        high: 0,
    };
    let mut fixed = None;
    loop {
        let final_block = bits.read(1)? != 0;
        match bits.read(DEFLATE_TYPE_BITS)? {
            DEFLATE_STORED_BLOCK => {
                bits.align();
                let length = bits.read(u16::BITS as u8)?;
                let complement = bits.read(u16::BITS as u8)?;
                if complement != !length {
                    return Err(PngDecodeError::InvalidZlib);
                }
                sink.reserve(usize::from(length))?;
                for _ in 0..length {
                    sink.push(bits.read(u8::BITS as u8)? as u8)?;
                }
                report.stored_blocks += 1;
                report.stored_bytes += usize::from(length);
            }
            DEFLATE_FIXED_BLOCK => {
                let (literals, distances) = fixed_deflate_tables(&mut fixed)?;
                decode_huffman_block(&mut bits, &mut sink, literals, distances, report)?;
                report.fixed_blocks += 1;
            }
            DEFLATE_DYNAMIC_BLOCK => {
                let (literals, distances) = dynamic_deflate_tables(&mut bits)?;
                decode_huffman_block(&mut bits, &mut sink, &literals, &distances, report)?;
                report.dynamic_blocks += 1;
            }
            _ => {
                return Err(PngDecodeError::UnsupportedCompression);
            }
        }
        if final_block {
            break;
        }
    }
    bits.align();
    let checksum = u32::from_be_bytes([
        bits.read(u8::BITS as u8)? as u8,
        bits.read(u8::BITS as u8)? as u8,
        bits.read(u8::BITS as u8)? as u8,
        bits.read(u8::BITS as u8)? as u8,
    ]);
    if checksum != ((sink.high << ADLER_LOW_BITS) | sink.low) {
        return Err(PngDecodeError::InvalidChecksum);
    }
    if expected.is_some_and(|expected| sink.bytes.len() != expected) {
        return Err(PngDecodeError::InvalidZlib);
    }
    Ok((&mut *bits.source).count())
}

fn fixed_deflate_tables(
    cache: &mut Option<(DeflateHuffman, DeflateHuffman)>,
) -> Result<&(DeflateHuffman, DeflateHuffman), PngDecodeError> {
    if cache.is_none() {
        let mut lengths = [DEFLATE_FIXED_SHORT_BITS; DEFLATE_LITERAL_CODES];
        lengths[DEFLATE_FIXED_LONG_START..DEFLATE_END_SYMBOL].fill(DEFLATE_FIXED_LONG_BITS);
        lengths[DEFLATE_END_SYMBOL..DEFLATE_FIXED_FINAL_START].fill(DEFLATE_FIXED_END_BITS);
        let literals = DeflateHuffman::new(&lengths, DeflateAlphabet::LiteralLength)?;
        let distances = DeflateHuffman::new(
            &[DEFLATE_FIXED_DISTANCE_BITS; DEFLATE_DISTANCE_CODES],
            DeflateAlphabet::Distance,
        )?;
        *cache = Some((literals, distances));
    }
    cache.as_ref().ok_or(PngDecodeError::InvalidHuffman)
}

fn dynamic_deflate_tables<S: Iterator<Item = u8>>(
    bits: &mut DeflateBits<'_, S>,
) -> Result<(DeflateHuffman, DeflateHuffman), PngDecodeError> {
    let literal_count =
        usize::from(bits.read(DEFLATE_LITERAL_COUNT_BITS)?) + DEFLATE_FIRST_LENGTH_SYMBOL;
    let distance_count = usize::from(bits.read(DEFLATE_DISTANCE_COUNT_BITS)?) + 1;
    let code_count =
        usize::from(bits.read(DEFLATE_CODE_COUNT_BITS)?) + DEFLATE_MIN_CODE_LENGTH_CODES;
    if literal_count > DEFLATE_DYNAMIC_LITERAL_CODES {
        return Err(PngDecodeError::InvalidHuffman);
    }
    let mut code_lengths = [0; DEFLATE_CODE_LENGTH_CODES];
    for &symbol in &DEFLATE_CODE_LENGTH_ORDER[..code_count] {
        code_lengths[symbol] = bits.read(DEFLATE_CODE_LENGTH_BITS)? as u8;
    }
    let code_table = DeflateHuffman::new(&code_lengths, DeflateAlphabet::CodeLength)?;
    let mut lengths = [0; DEFLATE_LITERAL_CODES + DEFLATE_DISTANCE_CODES];
    let total = literal_count + distance_count;
    let mut cursor = 0;
    while cursor < total {
        let symbol = code_table.decode(bits)?;
        let (value, repetitions) = match symbol {
            value if value <= u16::from(DEFLATE_MAX_CODE_BITS) => (value as u8, 1),
            DEFLATE_REPEAT_PREVIOUS => {
                if cursor == 0 {
                    return Err(PngDecodeError::InvalidHuffman);
                }
                (
                    lengths[cursor - 1],
                    usize::from(bits.read(DEFLATE_PREVIOUS_REPEAT_BITS)?)
                        + DEFLATE_SHORT_REPEAT_MIN,
                )
            }
            DEFLATE_REPEAT_ZERO_SHORT => (
                0,
                usize::from(bits.read(DEFLATE_ZERO_SHORT_BITS)?) + DEFLATE_SHORT_REPEAT_MIN,
            ),
            DEFLATE_REPEAT_ZERO_LONG => (
                0,
                usize::from(bits.read(DEFLATE_ZERO_LONG_BITS)?) + DEFLATE_LONG_REPEAT_MIN,
            ),
            _ => {
                return Err(PngDecodeError::InvalidHuffman);
            }
        };
        if repetitions > total - cursor {
            return Err(PngDecodeError::InvalidHuffman);
        }
        lengths[cursor..cursor + repetitions].fill(value);
        cursor += repetitions;
    }
    if lengths[DEFLATE_END_SYMBOL] == 0 {
        return Err(PngDecodeError::InvalidHuffman);
    }
    Ok((
        DeflateHuffman::new(&lengths[..literal_count], DeflateAlphabet::LiteralLength)?,
        DeflateHuffman::new(&lengths[literal_count..total], DeflateAlphabet::Distance)?,
    ))
}

fn decode_huffman_block<S: Iterator<Item = u8>>(
    bits: &mut DeflateBits<'_, S>,
    sink: &mut DeflateOutput<'_>,
    literals: &DeflateHuffman,
    distances: &DeflateHuffman,
    report: &mut PngInflateReport,
) -> Result<(), PngDecodeError> {
    loop {
        let symbol = usize::from(literals.decode(bits)?);
        if symbol < DEFLATE_END_SYMBOL {
            sink.push(symbol as u8)?;
            report.literal_bytes += 1;
        } else if symbol == DEFLATE_END_SYMBOL {
            return Ok(());
        } else {
            let length_index = symbol - DEFLATE_FIRST_LENGTH_SYMBOL;
            let base = *DEFLATE_LENGTH_BASES
                .get(length_index)
                .ok_or(PngDecodeError::InvalidHuffman)?;
            let length = usize::from(base)
                + usize::from(bits.read(DEFLATE_LENGTH_EXTRA_BITS[length_index])?);
            let distance_index = usize::from(distances.decode(bits)?);
            let base = *DEFLATE_DISTANCE_BASES
                .get(distance_index)
                .ok_or(PngDecodeError::InvalidBackReference)?;
            let distance = usize::from(base)
                + usize::from(bits.read(DEFLATE_DISTANCE_EXTRA_BITS[distance_index])?);
            sink.copy(length, distance)?;
            report.backreference_bytes += length;
        }
    }
}

fn png_byte<S: Iterator<Item = u8>>(source: &mut S) -> Result<u8, PngDecodeError> {
    source.next().ok_or(PngDecodeError::Truncated)
}

fn big_u32(bytes: &[u8]) -> u32 {
    u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

fn reconstruct_png_rows(
    bytes: &mut [u8],
    row_bytes: usize,
    channels: usize,
) -> Result<(), PngDecodeError> {
    for row in 0..bytes.len() / row_bytes {
        let start = row * row_bytes;
        let filter = bytes[start];
        if filter > PNG_FILTER_PAETH {
            return Err(PngDecodeError::InvalidFilter);
        }
        for offset in 1..row_bytes {
            let index = start + offset;
            let left = if offset > channels {
                bytes[index - channels]
            } else {
                0
            };
            let above = if row > 0 { bytes[index - row_bytes] } else { 0 };
            let corner = if row > 0 && offset > channels {
                bytes[index - row_bytes - channels]
            } else {
                0
            };
            let prediction = match filter {
                PNG_FILTER_SUB => left,
                PNG_FILTER_UP => above,
                PNG_FILTER_AVERAGE => {
                    ((u16::from(left) + u16::from(above)) / PNG_AVERAGE_DIVISOR) as u8
                }
                PNG_FILTER_PAETH => png_paeth(left, above, corner),
                _ => 0,
            };
            bytes[index] = bytes[index].wrapping_add(prediction);
        }
    }
    Ok(())
}

fn png_paeth(left: u8, above: u8, corner: u8) -> u8 {
    let prediction = i16::from(left) + i16::from(above) - i16::from(corner);
    let left_distance = (prediction - i16::from(left)).abs();
    let above_distance = (prediction - i16::from(above)).abs();
    let corner_distance = (prediction - i16::from(corner)).abs();
    if left_distance <= above_distance && left_distance <= corner_distance {
        left
    } else if above_distance <= corner_distance {
        above
    } else {
        corner
    }
}

fn append_chunk(output: &mut Vec<u8>, kind: [u8; PNG_CHUNK_TYPE_BYTES], data: &[u8]) {
    output.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = output.len();
    output.extend_from_slice(&kind);
    output.extend_from_slice(data);
    let checksum = crc32(&output[start..]);
    output.extend_from_slice(&checksum.to_be_bytes());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for byte in bytes {
        let index = ((value ^ u32::from(*byte)) & u32::from(u8::MAX)) as usize;
        value = CRC_TABLE[index] ^ (value >> u8::BITS);
    }
    !value
}

const fn crc_table() -> [u32; CRC_TABLE_ENTRIES] {
    let mut table = [0; CRC_TABLE_ENTRIES];
    let mut index = 0;
    while index < table.len() {
        let mut value = index as u32;
        let mut bit = 0;
        while bit < u8::BITS {
            value = (value >> 1) ^ if value & 1 == 0 { 0 } else { CRC_POLYNOMIAL };
            bit += 1;
        }
        table[index] = value;
        index += 1;
    }
    table
}
