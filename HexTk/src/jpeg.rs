//! Module: hex_toolkit.jpeg
//! Purpose: Decode sequential and progressive Huffman JPEG files; encode baseline JPEG files.
//! Created: 2026-11-11
//! Architecture: GtkImage file loading calls decode_jpeg for GdkPixbuf 2.44 loader parity; output
//! is opaque sRGB ImagePixels on a CpuSurface with no color management or EXIF orientation.
//! The pixbuf saver registry calls encode_jpeg like gdk-pixbuf's libjpeg saver.
//! Provenance: written from ITU-T T.81 (ISO/IEC 10918-1), JFIF 1.02 and Adobe APP14 (TN 5116);
//! the islow integer IDCT, triangular upsampling, fixed-point YCbCr conversion and restart resync
//! follow the published libjpeg-turbo algorithms, reimplemented in Rust without C source.

use crate::color::RgbProfile;
use crate::geometry::{GeometryError, PixelDimensions};
use crate::image::{ImagePixelChannels, ImagePixels};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RGBA_CHANNEL_COUNT, RgbaPixel, SurfaceError};
use std::fmt;

pub const MAX_JPEG_BYTES: usize = 64 * 1024 * 1024;

const MARKER_PREFIX: u8 = 0xff;
const MARKER_STUFFING: u8 = 0x00;
const MARKER_TEM: u8 = 0x01;
const MARKER_SOF_BASELINE: u8 = 0xc0;
const MARKER_SOF_EXTENDED: u8 = 0xc1;
const MARKER_SOF_PROGRESSIVE: u8 = 0xc2;
const MARKER_SOF_LOSSLESS: u8 = 0xc3;
const MARKER_DHT: u8 = 0xc4;
const MARKER_SOF_HIERARCHICAL_FIRST: u8 = 0xc5;
const MARKER_SOF_HIERARCHICAL_LAST: u8 = 0xc7;
const MARKER_SOF_ARITHMETIC_FIRST: u8 = 0xc9;
const MARKER_DAC: u8 = 0xcc;
const MARKER_SOF_ARITHMETIC_LAST: u8 = 0xcf;
const MARKER_RST_FIRST: u8 = 0xd0;
const MARKER_RST_LAST: u8 = 0xd7;
const MARKER_SOI: u8 = 0xd8;
const MARKER_EOI: u8 = 0xd9;
const MARKER_SOS: u8 = 0xda;
const MARKER_DQT: u8 = 0xdb;
const MARKER_DNL: u8 = 0xdc;
const MARKER_DRI: u8 = 0xdd;
const MARKER_DHP: u8 = 0xde;
const MARKER_EXP: u8 = 0xdf;
const MARKER_APP_FIRST: u8 = 0xe0;
const MARKER_APP_JFIF: u8 = 0xe0;
const MARKER_APP_ADOBE: u8 = 0xee;
const MARKER_APP_LAST: u8 = 0xef;
const MARKER_COM: u8 = 0xfe;
const SOI_BYTES: usize = 2;
const WORD_BYTES: usize = std::mem::size_of::<u16>();
const SAMPLE_PRECISION_BITS: u8 = 8;
const FRAME_HEADER_BYTES: usize = 6;
const FRAME_COMPONENT_BYTES: usize = 3;
const SCAN_HEADER_BYTES: usize = 1;
const SCAN_COMPONENT_BYTES: usize = 2;
const SCAN_TRAILER_BYTES: usize = 3;
const MAX_SCAN_COMPONENTS: usize = 4;
const MAX_JPEG_SCANS: usize = 1000;
const MAX_SAMPLING_FACTOR: usize = 4;
const MAX_BLOCKS_IN_MCU: usize = 10;
const TABLE_SLOTS: usize = 4;
const NIBBLE_SHIFT: u8 = 4;
const NIBBLE_MASK: u8 = 0x0f;
const BLOCK_SIZE: usize = 8;
const BLOCK_COEFFICIENTS: usize = BLOCK_SIZE * BLOCK_SIZE;
const LAST_COEFFICIENT: usize = BLOCK_COEFFICIENTS - 1;
const CENTER_SAMPLE: u8 = 128;
const MAX_SAMPLE: i32 = u8::MAX as i32;
const QUANT_PRECISION_WIDE: u8 = 1;
const HUFFMAN_CLASS_DC: u8 = 0;
const HUFFMAN_CLASS_AC: u8 = 1;
const HUFFMAN_MAX_CODE_LENGTH: usize = 16;
const HUFFMAN_MAX_SYMBOLS: usize = 256;
const HUFFMAN_LOOKUP_BITS: u32 = 9;
const HUFFMAN_LOOKUP_ENTRIES: usize = 1 << HUFFMAN_LOOKUP_BITS;
const HUFFMAN_LOOKUP_MASK: u64 = HUFFMAN_LOOKUP_ENTRIES as u64 - 1;
const HUFFMAN_ENTRY_LENGTH_SHIFT: u32 = u8::BITS;
const MAX_DC_MAGNITUDE_BITS: u8 = 15;
const AC_ZERO_RUN: u8 = 15;
const AC_ZERO_RUN_LENGTH: usize = 16;
const MAX_APPROXIMATION_BIT: u8 = 13;
const RESTART_MARKER_COUNT: u8 = 8;
const RESYNC_KEEP_AHEAD: u8 = 2;
const ENTROPY_FILL_LIMIT: u32 = u64::BITS - u8::BITS;
const JFIF_IDENTIFIER: &[u8] = b"JFIF\0";
const JFIF_MIN_BYTES: usize = 14;
const ADOBE_IDENTIFIER: &[u8] = b"Adobe";
const ADOBE_MIN_BYTES: usize = 12;
const ADOBE_TRANSFORM_OFFSET: usize = 11;
const ADOBE_TRANSFORM_NONE: u8 = 0;
const RGB_COMPONENT_IDS: [u8; 3] = [b'R', b'G', b'B'];
const WORKING_SET_BUDGET_MULTIPLE: usize = 4;
const UPSAMPLE_DOUBLE: usize = 2;
const FANCY_MIN_SAMPLE_WIDTH: usize = 2;
const FANCY_NEAR_WEIGHT: i32 = 3;
const FANCY_LINEAR_SHIFT: u32 = 2;
const FANCY_LINEAR_BIAS_LOW: i32 = 1;
const FANCY_LINEAR_BIAS_HIGH: i32 = 2;
const FANCY_BILINEAR_SHIFT: u32 = 4;
const FANCY_BILINEAR_BIAS_LOW: i32 = 8;
const FANCY_BILINEAR_BIAS_HIGH: i32 = 7;
const IDCT_CONST_BITS: u32 = 13;
const IDCT_PASS1_BITS: u32 = 2;
const IDCT_SCALE_BITS: u32 = 3;
const IDCT_RANGE_MASK: i64 = 1023;
const IDCT_RANGE_HALF: i64 = 512;
const FIX_0_298631336: i64 = 2446;
const FIX_0_390180644: i64 = 3196;
const FIX_0_541196100: i64 = 4433;
const FIX_0_765366865: i64 = 6270;
const FIX_0_899976223: i64 = 7373;
const FIX_1_175875602: i64 = 9633;
const FIX_1_501321110: i64 = 12299;
const FIX_1_847759065: i64 = 15137;
const FIX_1_961570560: i64 = 16069;
const FIX_2_053119869: i64 = 16819;
const FIX_2_562915447: i64 = 20995;
const FIX_3_072711026: i64 = 25172;
const YCC_SCALE_BITS: u32 = 16;
const YCC_ONE_HALF: i32 = 1 << (YCC_SCALE_BITS - 1);
const YCC_CR_TO_RED: i32 = 91_881;
const YCC_CB_TO_BLUE: i32 = 116_130;
const YCC_CR_TO_GREEN: i32 = 46_802;
const YCC_CB_TO_GREEN: i32 = 22_554;
const ZIGZAG_TO_NATURAL: [usize; BLOCK_COEFFICIENTS] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

type QuantTable = [u16; BLOCK_COEFFICIENTS];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum JpegUnsupported {
    ArithmeticCoding,
    Lossless,
    Hierarchical,
    Precision(u8),
    ComponentCount(u8),
    DefinedNumberOfLines,
    FractionalSampling,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JpegDecodeError {
    InvalidSignature,
    InputTooLarge,
    Truncated,
    InvalidMarker(u8),
    InvalidSegment,
    DuplicateFrame,
    MissingFrame,
    MissingScan,
    ScanLimit,
    InvalidDimensions,
    DimensionsTooLarge,
    InvalidSampling,
    InvalidHuffmanTable,
    MissingHuffmanTable,
    InvalidQuantTable,
    MissingQuantTable,
    InvalidScan,
    Unsupported(JpegUnsupported),
    ByteLimit,
    SizeOverflow,
    Surface(SurfaceError),
}

impl fmt::Display for JpegDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => formatter.write_str("JPEG data does not start with SOI"),
            Self::InputTooLarge => formatter.write_str("JPEG input exceeds the byte limit"),
            Self::Truncated => formatter.write_str("JPEG data ends before the first scan"),
            Self::InvalidMarker(marker) => {
                write!(formatter, "JPEG marker 0x{marker:02x} is invalid")
            }
            Self::InvalidSegment => formatter.write_str("JPEG marker segment is malformed"),
            Self::DuplicateFrame => formatter.write_str("JPEG data contains several frames"),
            Self::MissingFrame => formatter.write_str("JPEG scan precedes the frame header"),
            Self::MissingScan => formatter.write_str("JPEG data contains no scan"),
            Self::ScanLimit => formatter.write_str("JPEG data exceeds the scan limit"),
            Self::InvalidDimensions => formatter.write_str("JPEG frame dimensions are invalid"),
            Self::DimensionsTooLarge => formatter.write_str("JPEG frame exceeds the pixel limit"),
            Self::InvalidSampling => formatter.write_str("JPEG sampling factors are invalid"),
            Self::InvalidHuffmanTable => formatter.write_str("JPEG Huffman table is invalid"),
            Self::MissingHuffmanTable => formatter.write_str("JPEG scan uses an undefined table"),
            Self::InvalidQuantTable => formatter.write_str("JPEG quantization table is invalid"),
            Self::MissingQuantTable => formatter.write_str("JPEG component lacks a quant table"),
            Self::InvalidScan => formatter.write_str("JPEG scan header is invalid"),
            Self::Unsupported(feature) => {
                write!(formatter, "JPEG feature unsupported: {feature:?}")
            }
            Self::ByteLimit => formatter.write_str("JPEG decoding exceeds the byte budget"),
            Self::SizeOverflow => formatter.write_str("JPEG buffer size overflows"),
            Self::Surface(error) => write!(formatter, "JPEG pixels could not be stored: {error}"),
        }
    }
}

impl std::error::Error for JpegDecodeError {}

/// Reports whether the input starts with the JPEG start-of-image marker.
pub fn is_jpeg(input: &[u8]) -> bool {
    input.starts_with(&[MARKER_PREFIX, MARKER_SOI])
}

/// Decodes JPEG bytes into opaque sRGB pixels; max_decoded_bytes bounds the RGBA output and four
/// times it bounds coefficient and sample planes. Data missing after the first scan stays gray.
pub fn decode_jpeg(input: &[u8], max_decoded_bytes: usize) -> Result<ImagePixels, JpegDecodeError> {
    if input.len() > MAX_JPEG_BYTES {
        return Err(JpegDecodeError::InputTooLarge);
    }
    if !is_jpeg(input) {
        return Err(JpegDecodeError::InvalidSignature);
    }
    let mut decoder = Decoder {
        input,
        position: SOI_BYTES,
        max_decoded_bytes,
        frame: None,
        dc_tables: Default::default(),
        ac_tables: Default::default(),
        quant_tables: [None; TABLE_SLOTS],
        restart_interval: 0,
        jfif: false,
        adobe_transform: None,
        scans_decoded: 0,
    };
    match decoder.read_markers() {
        Ok(()) => {}
        Err(JpegDecodeError::Truncated) if decoder.scans_decoded > 0 => {}
        Err(error) => return Err(error),
    }
    decoder.finish()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ColorTransform {
    Gray,
    YCbCr,
    Rgb,
    Cmyk,
    Ycck,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScanKind {
    Sequential,
    DcFirst,
    DcRefine,
    AcFirst,
    AcRefine,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Resync {
    Discard,
    Skip,
    Keep,
}

/// Canonical Huffman decoding table: a nine-bit lookup of (length, symbol) entries backed by
/// per-length maximum codes and symbol offsets for longer codes.
#[derive(Clone, Debug)]
struct HuffmanTable {
    lookup: [u16; HUFFMAN_LOOKUP_ENTRIES],
    max_code: [i32; HUFFMAN_MAX_CODE_LENGTH + 1],
    value_offset: [i32; HUFFMAN_MAX_CODE_LENGTH + 1],
    symbols: Vec<u8>,
    max_symbol: u8,
}

impl HuffmanTable {
    fn new(counts: &[u8], symbols: &[u8]) -> Result<Self, JpegDecodeError> {
        let mut table = Self {
            lookup: [0; HUFFMAN_LOOKUP_ENTRIES],
            max_code: [-1; HUFFMAN_MAX_CODE_LENGTH + 1],
            value_offset: [0; HUFFMAN_MAX_CODE_LENGTH + 1],
            symbols: symbols.to_vec(),
            max_symbol: symbols.iter().copied().max().unwrap_or(0),
        };
        let mut code = 0i32;
        let mut index = 0i32;
        for (offset, &count) in counts.iter().enumerate() {
            let length = offset + 1;
            if count > 0 {
                table.value_offset[length] = index - code;
                for _ in 0..count {
                    table.fill_lookup(length, code, index);
                    code += 1;
                    index += 1;
                }
                table.max_code[length] = code - 1;
                // Codes must fit their length and may not be all ones.
                if code >= 1 << length {
                    return Err(JpegDecodeError::InvalidHuffmanTable);
                }
            }
            code <<= 1;
        }
        Ok(table)
    }

    fn fill_lookup(&mut self, length: usize, code: i32, index: i32) {
        let Ok(length_bits) = u32::try_from(length) else {
            return;
        };
        if length_bits > HUFFMAN_LOOKUP_BITS {
            return;
        }
        let symbol = usize::try_from(index)
            .ok()
            .and_then(|index| self.symbols.get(index).copied())
            .unwrap_or(0);
        let shift = HUFFMAN_LOOKUP_BITS - length_bits;
        let Ok(code) = usize::try_from(code) else {
            return;
        };
        let entry = ((length_bits as u16) << HUFFMAN_ENTRY_LENGTH_SHIFT) | u16::from(symbol);
        if let Some(slots) = self.lookup.get_mut(code << shift..(code + 1) << shift) {
            slots.fill(entry);
        }
    }
}

/// Owned component state: sampling factors, latched quantization, the MCU-padded block grid,
/// eight-bit sample plane (stride blocks_wide * 8) and progressive coefficients when needed.
struct FrameComponent {
    id: u8,
    horizontal: usize,
    vertical: usize,
    quant_slot: usize,
    quant: Option<QuantTable>,
    sample_width: usize,
    sample_height: usize,
    used_blocks_wide: usize,
    used_blocks_high: usize,
    blocks_wide: usize,
    plane: Vec<u8>,
    coefficients: Vec<i16>,
}

impl FrameComponent {
    fn coefficient_block(
        &mut self,
        block_x: usize,
        block_y: usize,
    ) -> Option<&mut [i16; BLOCK_COEFFICIENTS]> {
        let start = (block_y * self.blocks_wide + block_x) * BLOCK_COEFFICIENTS;
        let block = self
            .coefficients
            .get_mut(start..start + BLOCK_COEFFICIENTS)?;
        block.try_into().ok()
    }

    fn store_block(&mut self, block_x: usize, block_y: usize, block: &[i16; BLOCK_COEFFICIENTS]) {
        let Some(quant) = self.quant.as_ref() else {
            return;
        };
        let samples = inverse_dct(block, quant);
        let stride = self.blocks_wide * BLOCK_SIZE;
        for (row, source) in samples.chunks_exact(BLOCK_SIZE).enumerate() {
            let start = (block_y * BLOCK_SIZE + row) * stride + block_x * BLOCK_SIZE;
            if let Some(target) = self.plane.get_mut(start..start + BLOCK_SIZE) {
                target.copy_from_slice(source);
            }
        }
    }

    fn transform_coefficients(&mut self) {
        if self.quant.is_none() {
            return;
        }
        let coefficients = std::mem::take(&mut self.coefficients);
        for (index, chunk) in coefficients.chunks_exact(BLOCK_COEFFICIENTS).enumerate() {
            if let Ok(block) = <&[i16; BLOCK_COEFFICIENTS]>::try_from(chunk) {
                self.store_block(index % self.blocks_wide, index / self.blocks_wide, block);
            }
        }
    }

    fn sample(&self, x: usize, y: usize) -> i32 {
        let stride = self.blocks_wide * BLOCK_SIZE;
        self.plane
            .get(y * stride + x)
            .copied()
            .map_or(i32::from(CENTER_SAMPLE), i32::from)
    }

    /// Writes one output row; h2v1 and h2v2 use triangular filters when the sample row is wider
    /// than two, h1v2 always does, and other ratios replicate samples.
    fn upsample_row(&self, frame: &Frame, y: usize, output: &mut [u8]) {
        let horizontal = frame.max_horizontal / self.horizontal;
        let vertical = frame.max_vertical / self.vertical;
        let fancy = self.sample_width > FANCY_MIN_SAMPLE_WIDTH;
        let last_column = self.sample_width.saturating_sub(1);
        let last_row = self.sample_height.saturating_sub(1);
        let upper = y % UPSAMPLE_DOUBLE == 0;
        let near_row = y / UPSAMPLE_DOUBLE;
        let far_row = if upper {
            near_row.saturating_sub(1)
        } else {
            (near_row + 1).min(last_row)
        };
        let column_sum = |column: usize| {
            FANCY_NEAR_WEIGHT * self.sample(column, near_row) + self.sample(column, far_row)
        };
        for (x, slot) in output.iter_mut().enumerate() {
            let value = match (horizontal, vertical) {
                (1, 1) => self.sample(x, y),
                (UPSAMPLE_DOUBLE, 1) if fancy => {
                    let column = x / UPSAMPLE_DOUBLE;
                    let near = FANCY_NEAR_WEIGHT * self.sample(column, y);
                    if x % UPSAMPLE_DOUBLE == 0 {
                        let left = self.sample(column.saturating_sub(1), y);
                        (near + left + FANCY_LINEAR_BIAS_LOW) >> FANCY_LINEAR_SHIFT
                    } else {
                        let right = self.sample((column + 1).min(last_column), y);
                        (near + right + FANCY_LINEAR_BIAS_HIGH) >> FANCY_LINEAR_SHIFT
                    }
                }
                (1, UPSAMPLE_DOUBLE) => {
                    let bias = if upper {
                        FANCY_LINEAR_BIAS_LOW
                    } else {
                        FANCY_LINEAR_BIAS_HIGH
                    };
                    (column_sum(x) + bias) >> FANCY_LINEAR_SHIFT
                }
                (UPSAMPLE_DOUBLE, UPSAMPLE_DOUBLE) if fancy => {
                    let column = x / UPSAMPLE_DOUBLE;
                    let near = FANCY_NEAR_WEIGHT * column_sum(column);
                    if x % UPSAMPLE_DOUBLE == 0 {
                        let left = column_sum(column.saturating_sub(1));
                        (near + left + FANCY_BILINEAR_BIAS_LOW) >> FANCY_BILINEAR_SHIFT
                    } else {
                        let right = column_sum((column + 1).min(last_column));
                        (near + right + FANCY_BILINEAR_BIAS_HIGH) >> FANCY_BILINEAR_SHIFT
                    }
                }
                _ => self.sample(x / horizontal, y / vertical),
            };
            *slot = value.clamp(0, MAX_SAMPLE) as u8;
        }
    }
}

struct Frame {
    progressive: bool,
    dimensions: PixelDimensions,
    width: usize,
    height: usize,
    max_horizontal: usize,
    max_vertical: usize,
    mcus_wide: usize,
    mcus_high: usize,
    components: Vec<FrameComponent>,
}

struct ScanComponent {
    index: usize,
    dc: Option<HuffmanTable>,
    ac: Option<HuffmanTable>,
}

struct Scan {
    kind: ScanKind,
    components: Vec<ScanComponent>,
    spectral_start: usize,
    spectral_end: usize,
    approximation_low: u8,
}

struct SegmentReader<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> SegmentReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn is_empty(&self) -> bool {
        self.position >= self.bytes.len()
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8], JpegDecodeError> {
        let end = self
            .position
            .checked_add(count)
            .ok_or(JpegDecodeError::InvalidSegment)?;
        let bytes = self
            .bytes
            .get(self.position..end)
            .ok_or(JpegDecodeError::InvalidSegment)?;
        self.position = end;
        Ok(bytes)
    }

    fn byte(&mut self) -> Result<u8, JpegDecodeError> {
        self.take(1)?
            .first()
            .copied()
            .ok_or(JpegDecodeError::InvalidSegment)
    }

    fn word(&mut self) -> Result<u16, JpegDecodeError> {
        let bytes = <[u8; WORD_BYTES]>::try_from(self.take(WORD_BYTES)?)
            .map_err(|_| JpegDecodeError::InvalidSegment)?;
        Ok(u16::from_be_bytes(bytes))
    }
}

/// Entropy-coded segment bit reader: it stops at any marker or the input end, then supplies zero
/// bits and sets insufficient_data; later MCUs stay zero (gray) as libjpeg does.
struct EntropyReader<'a> {
    input: &'a [u8],
    position: usize,
    accumulator: u64,
    bit_count: u32,
    marker: Option<u8>,
    marker_end: usize,
    insufficient_data: bool,
}

impl<'a> EntropyReader<'a> {
    fn new(input: &'a [u8], position: usize) -> Self {
        Self {
            input,
            position,
            accumulator: 0,
            bit_count: 0,
            marker: None,
            marker_end: position,
            insufficient_data: false,
        }
    }

    fn push_byte(&mut self, byte: u8) {
        self.accumulator = (self.accumulator << u8::BITS) | u64::from(byte);
        self.bit_count += u8::BITS;
    }

    fn set_end_of_input(&mut self) {
        self.marker = Some(MARKER_EOI);
        self.position = self.input.len();
        self.marker_end = self.input.len();
    }

    fn fill(&mut self) {
        while self.bit_count <= ENTROPY_FILL_LIMIT && self.marker.is_none() {
            match self.input.get(self.position) {
                None => self.set_end_of_input(),
                Some(&MARKER_PREFIX) => {
                    let mut next = self.position + 1;
                    while self.input.get(next) == Some(&MARKER_PREFIX) {
                        next += 1;
                    }
                    match self.input.get(next) {
                        Some(&MARKER_STUFFING) => {
                            self.push_byte(MARKER_PREFIX);
                            self.position = next + 1;
                        }
                        Some(&code) => {
                            self.marker = Some(code);
                            self.position = next - 1;
                            self.marker_end = next + 1;
                        }
                        None => self.set_end_of_input(),
                    }
                }
                Some(&byte) => {
                    self.push_byte(byte);
                    self.position += 1;
                }
            }
        }
    }

    fn read_bits(&mut self, count: u8) -> u32 {
        let count = u32::from(count);
        if count == 0 {
            return 0;
        }
        if self.bit_count < count {
            self.fill();
        }
        if self.bit_count < count {
            self.insufficient_data = true;
            self.accumulator <<= count - self.bit_count;
            self.bit_count = count;
        }
        self.bit_count -= count;
        ((self.accumulator >> self.bit_count) & ((1u64 << count) - 1)) as u32
    }

    /// Decodes one Huffman symbol; an invalid code yields symbol zero, matching libjpeg recovery.
    fn decode_symbol(&mut self, table: &HuffmanTable) -> u8 {
        if self.bit_count < HUFFMAN_LOOKUP_BITS {
            self.fill();
        }
        if self.bit_count >= HUFFMAN_LOOKUP_BITS {
            let peek =
                (self.accumulator >> (self.bit_count - HUFFMAN_LOOKUP_BITS)) & HUFFMAN_LOOKUP_MASK;
            let entry = table.lookup.get(peek as usize).copied().unwrap_or(0);
            if entry != 0 {
                self.bit_count -= u32::from(entry >> HUFFMAN_ENTRY_LENGTH_SHIFT);
                return entry as u8;
            }
        }
        let mut code = 0i32;
        for length in 1..=HUFFMAN_MAX_CODE_LENGTH {
            code = (code << 1) | self.read_bits(1) as i32;
            if code <= table.max_code[length] {
                return usize::try_from(table.value_offset[length] + code)
                    .ok()
                    .and_then(|index| table.symbols.get(index).copied())
                    .unwrap_or(0);
            }
        }
        0
    }

    fn seek_marker(&mut self) {
        match find_marker(self.input, self.position) {
            Some((code, end)) => {
                self.marker = Some(code);
                self.position = end - WORD_BYTES;
                self.marker_end = end;
            }
            None => self.set_end_of_input(),
        }
    }

    fn consume_marker(&mut self) {
        self.position = self.marker_end;
        self.marker = None;
    }

    /// Handles a restart boundary with libjpeg resync rules; decoding resumes only after an
    /// accepted RST marker, otherwise the following segment is treated as empty.
    fn restart(&mut self, expected: u8) {
        self.accumulator = 0;
        self.bit_count = 0;
        if self.marker.is_none() {
            self.seek_marker();
        }
        while let Some(marker) = self.marker {
            match resync_action(marker, expected) {
                Resync::Discard => {
                    self.consume_marker();
                }
                Resync::Skip => {
                    self.consume_marker();
                    self.seek_marker();
                }
                Resync::Keep => break,
            }
        }
        if self.marker.is_none() {
            self.insufficient_data = false;
        }
    }
}

struct Decoder<'a> {
    input: &'a [u8],
    position: usize,
    max_decoded_bytes: usize,
    frame: Option<Frame>,
    dc_tables: [Option<HuffmanTable>; TABLE_SLOTS],
    ac_tables: [Option<HuffmanTable>; TABLE_SLOTS],
    quant_tables: [Option<QuantTable>; TABLE_SLOTS],
    restart_interval: u16,
    jfif: bool,
    adobe_transform: Option<u8>,
    scans_decoded: usize,
}

impl<'a> Decoder<'a> {
    /// Reads marker segments until EOI or the input end; RST and TEM markers outside scans are
    /// ignored and unknown markers fail as libjpeg does.
    fn read_markers(&mut self) -> Result<(), JpegDecodeError> {
        loop {
            let Some((marker, after)) = find_marker(self.input, self.position) else {
                return if self.scans_decoded > 0 {
                    Ok(())
                } else {
                    Err(JpegDecodeError::Truncated)
                };
            };
            self.position = after;
            match marker {
                MARKER_EOI => {
                    return if self.scans_decoded > 0 {
                        Ok(())
                    } else {
                        Err(JpegDecodeError::MissingScan)
                    };
                }
                MARKER_SOS => self.read_scan()?,
                MARKER_SOF_BASELINE | MARKER_SOF_EXTENDED => {
                    let body = self.segment()?;
                    self.read_frame(false, body)?;
                }
                MARKER_SOF_PROGRESSIVE => {
                    let body = self.segment()?;
                    self.read_frame(true, body)?;
                }
                MARKER_SOF_LOSSLESS => {
                    return Err(JpegDecodeError::Unsupported(JpegUnsupported::Lossless));
                }
                MARKER_SOF_HIERARCHICAL_FIRST..=MARKER_SOF_HIERARCHICAL_LAST
                | MARKER_DHP
                | MARKER_EXP => {
                    return Err(JpegDecodeError::Unsupported(JpegUnsupported::Hierarchical));
                }
                MARKER_DHT => {
                    let body = self.segment()?;
                    self.read_huffman_tables(body)?;
                }
                MARKER_DAC => {
                    self.segment()?;
                }
                MARKER_SOF_ARITHMETIC_FIRST..=MARKER_SOF_ARITHMETIC_LAST => {
                    return Err(JpegDecodeError::Unsupported(
                        JpegUnsupported::ArithmeticCoding,
                    ));
                }
                MARKER_DQT => {
                    let body = self.segment()?;
                    self.read_quant_tables(body)?;
                }
                MARKER_DRI => {
                    let body = self.segment()?;
                    let mut reader = SegmentReader::new(body);
                    self.restart_interval = reader.word()?;
                    if !reader.is_empty() {
                        return Err(JpegDecodeError::InvalidSegment);
                    }
                }
                MARKER_APP_JFIF => {
                    let body = self.segment()?;
                    if body.len() >= JFIF_MIN_BYTES && body.starts_with(JFIF_IDENTIFIER) {
                        self.jfif = true;
                    }
                }
                MARKER_APP_ADOBE => {
                    let body = self.segment()?;
                    if body.len() >= ADOBE_MIN_BYTES && body.starts_with(ADOBE_IDENTIFIER) {
                        self.adobe_transform = body.get(ADOBE_TRANSFORM_OFFSET).copied();
                    }
                }
                MARKER_APP_FIRST..=MARKER_APP_LAST | MARKER_COM | MARKER_DNL => {
                    self.segment()?;
                }
                MARKER_RST_FIRST..=MARKER_RST_LAST | MARKER_TEM => {}
                other => return Err(JpegDecodeError::InvalidMarker(other)),
            }
        }
    }

    fn segment(&mut self) -> Result<&'a [u8], JpegDecodeError> {
        let length_bytes = self
            .input
            .get(self.position..self.position + WORD_BYTES)
            .ok_or(JpegDecodeError::Truncated)?;
        let length_bytes =
            <[u8; WORD_BYTES]>::try_from(length_bytes).map_err(|_| JpegDecodeError::Truncated)?;
        let length = usize::from(u16::from_be_bytes(length_bytes));
        if length < WORD_BYTES {
            return Err(JpegDecodeError::InvalidSegment);
        }
        let body = self
            .input
            .get(self.position + WORD_BYTES..self.position + length)
            .ok_or(JpegDecodeError::Truncated)?;
        self.position += length;
        Ok(body)
    }

    fn read_huffman_tables(&mut self, body: &[u8]) -> Result<(), JpegDecodeError> {
        let mut reader = SegmentReader::new(body);
        while !reader.is_empty() {
            let selector = reader.byte()?;
            let slot = usize::from(selector & NIBBLE_MASK);
            let counts = reader.take(HUFFMAN_MAX_CODE_LENGTH)?;
            let total: usize = counts.iter().map(|&count| usize::from(count)).sum();
            if total > HUFFMAN_MAX_SYMBOLS {
                return Err(JpegDecodeError::InvalidHuffmanTable);
            }
            let table = HuffmanTable::new(counts, reader.take(total)?)?;
            let tables = match selector >> NIBBLE_SHIFT {
                HUFFMAN_CLASS_DC => &mut self.dc_tables,
                HUFFMAN_CLASS_AC => &mut self.ac_tables,
                _ => return Err(JpegDecodeError::InvalidHuffmanTable),
            };
            *tables
                .get_mut(slot)
                .ok_or(JpegDecodeError::InvalidHuffmanTable)? = Some(table);
        }
        Ok(())
    }

    fn read_quant_tables(&mut self, body: &[u8]) -> Result<(), JpegDecodeError> {
        let mut reader = SegmentReader::new(body);
        while !reader.is_empty() {
            let selector = reader.byte()?;
            let precision = selector >> NIBBLE_SHIFT;
            if precision > QUANT_PRECISION_WIDE {
                return Err(JpegDecodeError::InvalidQuantTable);
            }
            let mut table = [0u16; BLOCK_COEFFICIENTS];
            for &natural in &ZIGZAG_TO_NATURAL {
                table[natural] = if precision == QUANT_PRECISION_WIDE {
                    reader.word()?
                } else {
                    u16::from(reader.byte()?)
                };
            }
            *self
                .quant_tables
                .get_mut(usize::from(selector & NIBBLE_MASK))
                .ok_or(JpegDecodeError::InvalidQuantTable)? = Some(table);
        }
        Ok(())
    }

    /// Parses SOF0/SOF1/SOF2, checks the pixel and byte budgets, then allocates gray planes and,
    /// for progressive frames, zeroed coefficient blocks over the MCU-padded grid.
    fn read_frame(&mut self, progressive: bool, body: &[u8]) -> Result<(), JpegDecodeError> {
        if self.frame.is_some() {
            return Err(JpegDecodeError::DuplicateFrame);
        }
        let mut reader = SegmentReader::new(body);
        let precision = reader.byte()?;
        let height = reader.word()?;
        let width = reader.word()?;
        let count = reader.byte()?;
        if body.len() != FRAME_HEADER_BYTES + usize::from(count) * FRAME_COMPONENT_BYTES {
            return Err(JpegDecodeError::InvalidSegment);
        }
        if precision != SAMPLE_PRECISION_BITS {
            return Err(JpegDecodeError::Unsupported(JpegUnsupported::Precision(
                precision,
            )));
        }
        if height == 0 {
            return Err(JpegDecodeError::Unsupported(
                JpegUnsupported::DefinedNumberOfLines,
            ));
        }
        if !matches!(count, 1 | 3 | 4) {
            return Err(JpegDecodeError::Unsupported(
                JpegUnsupported::ComponentCount(count),
            ));
        }
        let dimensions = PixelDimensions::new(u32::from(width), u32::from(height)).map_err(
            |error| match error {
                GeometryError::DimensionTooLarge => JpegDecodeError::DimensionsTooLarge,
                _ => JpegDecodeError::InvalidDimensions,
            },
        )?;
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(JpegDecodeError::DimensionsTooLarge);
        }
        let width = usize::from(width);
        let height = usize::from(height);
        let output_bytes = width
            .checked_mul(height)
            .and_then(|pixels| pixels.checked_mul(RGBA_CHANNEL_COUNT))
            .ok_or(JpegDecodeError::SizeOverflow)?;
        if output_bytes > self.max_decoded_bytes {
            return Err(JpegDecodeError::ByteLimit);
        }
        let mut specs = Vec::with_capacity(usize::from(count));
        for _ in 0..count {
            let id = reader.byte()?;
            let sampling = reader.byte()?;
            let quant_slot = usize::from(reader.byte()?);
            let horizontal = usize::from(sampling >> NIBBLE_SHIFT);
            let vertical = usize::from(sampling & NIBBLE_MASK);
            if !(1..=MAX_SAMPLING_FACTOR).contains(&horizontal)
                || !(1..=MAX_SAMPLING_FACTOR).contains(&vertical)
            {
                return Err(JpegDecodeError::InvalidSampling);
            }
            if quant_slot >= TABLE_SLOTS {
                return Err(JpegDecodeError::InvalidQuantTable);
            }
            specs.push((id, horizontal, vertical, quant_slot));
        }
        let max_horizontal = specs.iter().map(|spec| spec.1).max().unwrap_or(1);
        let max_vertical = specs.iter().map(|spec| spec.2).max().unwrap_or(1);
        if specs
            .iter()
            .any(|spec| max_horizontal % spec.1 != 0 || max_vertical % spec.2 != 0)
        {
            return Err(JpegDecodeError::Unsupported(
                JpegUnsupported::FractionalSampling,
            ));
        }
        let mcus_wide = width.div_ceil(BLOCK_SIZE * max_horizontal);
        let mcus_high = height.div_ceil(BLOCK_SIZE * max_vertical);
        let working_limit = self
            .max_decoded_bytes
            .saturating_mul(WORKING_SET_BUDGET_MULTIPLE);
        let mut working_bytes = 0usize;
        let mut layouts = Vec::with_capacity(specs.len());
        for &(_, horizontal, vertical, _) in &specs {
            let blocks_wide = mcus_wide * horizontal;
            let blocks_high = mcus_high * vertical;
            let blocks = blocks_wide
                .checked_mul(blocks_high)
                .ok_or(JpegDecodeError::SizeOverflow)?;
            let plane_bytes = blocks
                .checked_mul(BLOCK_COEFFICIENTS)
                .ok_or(JpegDecodeError::SizeOverflow)?;
            let coefficient_count = if progressive { plane_bytes } else { 0 };
            let coefficient_bytes = coefficient_count
                .checked_mul(std::mem::size_of::<i16>())
                .ok_or(JpegDecodeError::SizeOverflow)?;
            working_bytes = working_bytes
                .checked_add(plane_bytes)
                .and_then(|total| total.checked_add(coefficient_bytes))
                .ok_or(JpegDecodeError::SizeOverflow)?;
            layouts.push((blocks_wide, plane_bytes, coefficient_count));
        }
        if working_bytes > working_limit {
            return Err(JpegDecodeError::ByteLimit);
        }
        let mut components = Vec::with_capacity(specs.len());
        for (&(id, horizontal, vertical, quant_slot), &(blocks_wide, plane, coefficients)) in
            specs.iter().zip(&layouts)
        {
            let sample_width = (width * horizontal).div_ceil(max_horizontal);
            let sample_height = (height * vertical).div_ceil(max_vertical);
            components.push(FrameComponent {
                id,
                horizontal,
                vertical,
                quant_slot,
                quant: None,
                sample_width,
                sample_height,
                used_blocks_wide: sample_width.div_ceil(BLOCK_SIZE),
                used_blocks_high: sample_height.div_ceil(BLOCK_SIZE),
                blocks_wide,
                plane: vec![CENTER_SAMPLE; plane],
                coefficients: vec![0; coefficients],
            });
        }
        self.frame = Some(Frame {
            progressive,
            dimensions,
            width,
            height,
            max_horizontal,
            max_vertical,
            mcus_wide,
            mcus_high,
            components,
        });
        Ok(())
    }

    /// Parses SOS, latches each component's quantization table on its first scan as libjpeg
    /// does, decodes the entropy-coded data and resumes marker parsing where it stopped.
    fn read_scan(&mut self) -> Result<(), JpegDecodeError> {
        let body = self.segment()?;
        if self.scans_decoded >= MAX_JPEG_SCANS {
            return Err(JpegDecodeError::ScanLimit);
        }
        let Some(frame) = self.frame.as_mut() else {
            return Err(JpegDecodeError::MissingFrame);
        };
        let mut reader = SegmentReader::new(body);
        let count = usize::from(reader.byte()?);
        if count == 0
            || count > MAX_SCAN_COMPONENTS
            || body.len() != SCAN_HEADER_BYTES + count * SCAN_COMPONENT_BYTES + SCAN_TRAILER_BYTES
        {
            return Err(JpegDecodeError::InvalidSegment);
        }
        let mut selections: Vec<(usize, u8)> = Vec::with_capacity(count);
        for _ in 0..count {
            let id = reader.byte()?;
            let tables = reader.byte()?;
            let index = frame
                .components
                .iter()
                .position(|component| component.id == id)
                .ok_or(JpegDecodeError::InvalidScan)?;
            if selections.iter().any(|&(selected, _)| selected == index) {
                return Err(JpegDecodeError::InvalidScan);
            }
            selections.push((index, tables));
        }
        let spectral_start = usize::from(reader.byte()?);
        let spectral_end = usize::from(reader.byte()?);
        let approximation = reader.byte()?;
        let approximation_high = approximation >> NIBBLE_SHIFT;
        let approximation_low = approximation & NIBBLE_MASK;
        let kind = if !frame.progressive {
            ScanKind::Sequential
        } else {
            let bad_band = if spectral_start == 0 {
                spectral_end != 0
            } else {
                spectral_end < spectral_start || spectral_end > LAST_COEFFICIENT || count != 1
            };
            let bad_bits = (approximation_high != 0 && approximation_low + 1 != approximation_high)
                || approximation_low > MAX_APPROXIMATION_BIT;
            if bad_band || bad_bits {
                return Err(JpegDecodeError::InvalidScan);
            }
            match (spectral_start == 0, approximation_high == 0) {
                (true, true) => ScanKind::DcFirst,
                (true, false) => ScanKind::DcRefine,
                (false, true) => ScanKind::AcFirst,
                (false, false) => ScanKind::AcRefine,
            }
        };
        if count > 1 {
            let blocks: usize = selections
                .iter()
                .filter_map(|&(index, _)| frame.components.get(index))
                .map(|component| component.horizontal * component.vertical)
                .sum();
            if blocks > MAX_BLOCKS_IN_MCU {
                return Err(JpegDecodeError::InvalidSampling);
            }
        }
        let needs_dc = matches!(kind, ScanKind::Sequential | ScanKind::DcFirst);
        let needs_ac = matches!(
            kind,
            ScanKind::Sequential | ScanKind::AcFirst | ScanKind::AcRefine
        );
        let mut components = Vec::with_capacity(count);
        for (index, tables) in selections {
            let dc = if needs_dc {
                let table = select_table(&self.dc_tables, tables >> NIBBLE_SHIFT)?;
                if table.max_symbol > MAX_DC_MAGNITUDE_BITS {
                    return Err(JpegDecodeError::InvalidHuffmanTable);
                }
                Some(table.clone())
            } else {
                None
            };
            let ac = if needs_ac {
                Some(select_table(&self.ac_tables, tables & NIBBLE_MASK)?.clone())
            } else {
                None
            };
            let component = frame
                .components
                .get_mut(index)
                .ok_or(JpegDecodeError::InvalidScan)?;
            if component.quant.is_none() {
                let quant = self
                    .quant_tables
                    .get(component.quant_slot)
                    .copied()
                    .flatten()
                    .ok_or(JpegDecodeError::MissingQuantTable)?;
                component.quant = Some(quant);
            }
            components.push(ScanComponent { index, dc, ac });
        }
        let scan = Scan {
            kind,
            components,
            spectral_start,
            spectral_end,
            approximation_low,
        };
        let mut entropy = EntropyReader::new(self.input, self.position);
        decode_scan(frame, &scan, &mut entropy, self.restart_interval);
        self.position = entropy.position;
        self.scans_decoded += 1;
        Ok(())
    }

    fn finish(self) -> Result<ImagePixels, JpegDecodeError> {
        let Some(mut frame) = self.frame else {
            return Err(JpegDecodeError::MissingFrame);
        };
        if frame.progressive {
            for component in &mut frame.components {
                component.transform_coefficients();
            }
        }
        let transform = color_transform(&frame, self.jfif, self.adobe_transform);
        let mut pixels = Vec::with_capacity(frame.width * frame.height);
        let mut rows: Vec<Vec<u8>> = frame
            .components
            .iter()
            .map(|_| vec![0; frame.width])
            .collect();
        for y in 0..frame.height {
            for (component, row) in frame.components.iter().zip(rows.iter_mut()) {
                component.upsample_row(&frame, y, row);
            }
            convert_row(transform, &rows, &mut pixels);
        }
        let surface =
            CpuSurface::from_pixels(frame.dimensions, pixels).map_err(JpegDecodeError::Surface)?;
        ImagePixels::new_with_channels(surface, RgbProfile::Srgb, ImagePixelChannels::Rgb)
            .map_err(JpegDecodeError::Surface)
    }
}

fn select_table(
    tables: &[Option<HuffmanTable>; TABLE_SLOTS],
    slot: u8,
) -> Result<&HuffmanTable, JpegDecodeError> {
    tables
        .get(usize::from(slot))
        .and_then(Option::as_ref)
        .ok_or(JpegDecodeError::MissingHuffmanTable)
}

/// Finds the next marker at or after start, skipping stray bytes, fill bytes and stuffed zeros;
/// returns the marker code and the offset just past it.
fn find_marker(input: &[u8], start: usize) -> Option<(u8, usize)> {
    let mut position = start;
    loop {
        let prefix = position
            + input
                .get(position..)?
                .iter()
                .position(|&byte| byte == MARKER_PREFIX)?;
        let mut code_position = prefix + 1;
        while input.get(code_position) == Some(&MARKER_PREFIX) {
            code_position += 1;
        }
        let code = *input.get(code_position)?;
        if code != MARKER_STUFFING {
            return Some((code, code_position + 1));
        }
        position = code_position + 1;
    }
}

fn resync_action(marker: u8, expected: u8) -> Resync {
    if marker < MARKER_SOF_BASELINE {
        return Resync::Skip;
    }
    if !(MARKER_RST_FIRST..=MARKER_RST_LAST).contains(&marker) {
        return Resync::Keep;
    }
    let ahead =
        (marker - MARKER_RST_FIRST + RESTART_MARKER_COUNT - expected) % RESTART_MARKER_COUNT;
    if (1..=RESYNC_KEEP_AHEAD).contains(&ahead) {
        Resync::Keep
    } else if ahead >= RESTART_MARKER_COUNT - RESYNC_KEEP_AHEAD {
        Resync::Skip
    } else {
        Resync::Discard
    }
}

/// Walks the MCUs of one scan with restart handling; interleaved scans cover the padded frame
/// grid and single-component scans cover only that component's used blocks.
fn decode_scan(
    frame: &mut Frame,
    scan: &Scan,
    reader: &mut EntropyReader<'_>,
    restart_interval: u16,
) {
    let interleaved = scan.components.len() > 1;
    let (mcus_wide, mcus_high) = if interleaved {
        (frame.mcus_wide, frame.mcus_high)
    } else {
        scan.components
            .first()
            .and_then(|selected| frame.components.get(selected.index))
            .map_or((0, 0), |component| {
                (component.used_blocks_wide, component.used_blocks_high)
            })
    };
    let mut predictors = [0i32; MAX_SCAN_COMPONENTS];
    let mut eob_run = 0u32;
    let mut restarts_left = restart_interval;
    let mut next_restart = 0u8;
    for mcu_y in 0..mcus_high {
        for mcu_x in 0..mcus_wide {
            if restart_interval > 0 {
                if restarts_left == 0 {
                    reader.restart(next_restart);
                    next_restart = (next_restart + 1) % RESTART_MARKER_COUNT;
                    predictors = [0; MAX_SCAN_COMPONENTS];
                    eob_run = 0;
                    restarts_left = restart_interval;
                }
                restarts_left -= 1;
            }
            let skip = reader.insufficient_data;
            for (selected, predictor) in scan.components.iter().zip(predictors.iter_mut()) {
                let Some(component) = frame.components.get_mut(selected.index) else {
                    continue;
                };
                let (wide, high) = if interleaved {
                    (component.horizontal, component.vertical)
                } else {
                    (1, 1)
                };
                for block_y in mcu_y * high..(mcu_y + 1) * high {
                    for block_x in mcu_x * wide..(mcu_x + 1) * wide {
                        let mut state = BlockState {
                            reader: &mut *reader,
                            predictor: &mut *predictor,
                            eob_run: &mut eob_run,
                        };
                        if scan.kind == ScanKind::Sequential {
                            let mut block = [0i16; BLOCK_COEFFICIENTS];
                            if !skip {
                                state.decode_sequential(selected, &mut block);
                            }
                            component.store_block(block_x, block_y, &block);
                        } else if !skip {
                            if let Some(block) = component.coefficient_block(block_x, block_y) {
                                state.decode_progressive(scan, selected, block);
                            }
                        }
                    }
                }
            }
        }
    }
}

struct BlockState<'r, 'a> {
    reader: &'r mut EntropyReader<'a>,
    predictor: &'r mut i32,
    eob_run: &'r mut u32,
}

impl BlockState<'_, '_> {
    fn decode_dc_difference(&mut self, table: &HuffmanTable) -> i32 {
        let size = self.reader.decode_symbol(table);
        let difference = extend(self.reader.read_bits(size), size);
        *self.predictor = self.predictor.wrapping_add(difference);
        *self.predictor
    }

    fn decode_sequential(
        &mut self,
        selected: &ScanComponent,
        block: &mut [i16; BLOCK_COEFFICIENTS],
    ) {
        let (Some(dc), Some(ac)) = (&selected.dc, &selected.ac) else {
            return;
        };
        block[0] = self.decode_dc_difference(dc) as i16;
        let mut index = 1usize;
        while index < BLOCK_COEFFICIENTS {
            let symbol = self.reader.decode_symbol(ac);
            let run = usize::from(symbol >> NIBBLE_SHIFT);
            let size = symbol & NIBBLE_MASK;
            if size != 0 {
                index += run;
                block[natural_index(index)] = extend(self.reader.read_bits(size), size) as i16;
            } else if symbol >> NIBBLE_SHIFT == AC_ZERO_RUN {
                index += AC_ZERO_RUN_LENGTH - 1;
            } else {
                break;
            }
            index += 1;
        }
    }

    fn decode_progressive(
        &mut self,
        scan: &Scan,
        selected: &ScanComponent,
        block: &mut [i16; BLOCK_COEFFICIENTS],
    ) {
        let low = u32::from(scan.approximation_low);
        match scan.kind {
            ScanKind::DcFirst => {
                if let Some(dc) = &selected.dc {
                    block[0] = self.decode_dc_difference(dc).wrapping_shl(low) as i16;
                }
            }
            ScanKind::DcRefine => {
                if self.reader.read_bits(1) != 0 {
                    block[0] |= (1i32 << low) as i16;
                }
            }
            ScanKind::AcFirst => {
                if let Some(ac) = &selected.ac {
                    self.decode_ac_first(scan, ac, block);
                }
            }
            ScanKind::AcRefine => {
                if let Some(ac) = &selected.ac {
                    self.decode_ac_refine(scan, ac, block);
                }
            }
            ScanKind::Sequential => {}
        }
    }

    fn read_eob_run(&mut self, run: u8) -> u32 {
        (1u32 << run) + self.reader.read_bits(run)
    }

    fn decode_ac_first(
        &mut self,
        scan: &Scan,
        table: &HuffmanTable,
        block: &mut [i16; BLOCK_COEFFICIENTS],
    ) {
        if *self.eob_run > 0 {
            *self.eob_run -= 1;
            return;
        }
        let low = u32::from(scan.approximation_low);
        let mut index = scan.spectral_start;
        while index <= scan.spectral_end {
            let symbol = self.reader.decode_symbol(table);
            let run = symbol >> NIBBLE_SHIFT;
            let size = symbol & NIBBLE_MASK;
            if size != 0 {
                index += usize::from(run);
                let value = extend(self.reader.read_bits(size), size);
                block[natural_index(index)] = value.wrapping_shl(low) as i16;
            } else if run == AC_ZERO_RUN {
                index += AC_ZERO_RUN_LENGTH - 1;
            } else {
                *self.eob_run = self.read_eob_run(run) - 1;
                break;
            }
            index += 1;
        }
    }

    /// Successive-approximation AC refinement: nonzero history coefficients receive correction
    /// bits while zero runs are counted toward the next newly significant coefficient.
    fn decode_ac_refine(
        &mut self,
        scan: &Scan,
        table: &HuffmanTable,
        block: &mut [i16; BLOCK_COEFFICIENTS],
    ) {
        let positive = 1i32 << scan.approximation_low;
        let negative = -positive;
        let mut index = scan.spectral_start;
        if *self.eob_run == 0 {
            while index <= scan.spectral_end {
                let symbol = self.reader.decode_symbol(table);
                let mut run = i32::from(symbol >> NIBBLE_SHIFT);
                let mut value = 0i32;
                if symbol & NIBBLE_MASK != 0 {
                    value = if self.reader.read_bits(1) != 0 {
                        positive
                    } else {
                        negative
                    };
                } else if symbol >> NIBBLE_SHIFT != AC_ZERO_RUN {
                    *self.eob_run = self.read_eob_run(symbol >> NIBBLE_SHIFT);
                    break;
                }
                while index <= scan.spectral_end {
                    let coefficient = &mut block[natural_index(index)];
                    if *coefficient != 0 {
                        self.refine(coefficient, positive);
                    } else {
                        run -= 1;
                        if run < 0 {
                            break;
                        }
                    }
                    index += 1;
                }
                if value != 0 {
                    block[natural_index(index)] = value as i16;
                }
                index += 1;
            }
        }
        if *self.eob_run > 0 {
            while index <= scan.spectral_end {
                let coefficient = &mut block[natural_index(index)];
                if *coefficient != 0 {
                    self.refine(coefficient, positive);
                }
                index += 1;
            }
            *self.eob_run -= 1;
        }
    }

    fn refine(&mut self, coefficient: &mut i16, positive: i32) {
        if self.reader.read_bits(1) == 0 {
            return;
        }
        let current = i32::from(*coefficient);
        if current & positive == 0 {
            let step = if current >= 0 { positive } else { -positive };
            *coefficient = current.wrapping_add(step) as i16;
        }
    }
}

fn natural_index(zigzag: usize) -> usize {
    ZIGZAG_TO_NATURAL[zigzag.min(LAST_COEFFICIENT)]
}

fn extend(bits: u32, size: u8) -> i32 {
    if size == 0 {
        return 0;
    }
    let value = bits as i32;
    if value < 1 << (size - 1) {
        value - (1 << size) + 1
    } else {
        value
    }
}

fn descale(value: i64, shift: u32) -> i64 {
    (value + (1 << (shift - 1))) >> shift
}

/// Maps an IDCT result through the libjpeg ten-bit wrapped range-limit table.
fn idct_sample(value: i64) -> u8 {
    let wrapped = ((value + IDCT_RANGE_HALF) & IDCT_RANGE_MASK) - IDCT_RANGE_HALF;
    (wrapped + i64::from(CENTER_SAMPLE)).clamp(0, i64::from(MAX_SAMPLE)) as u8
}

/// One-dimensional islow butterfly (Loeffler-Ligtenberg-Moschytz) returning undescaled outputs.
fn idct_butterfly(input: [i64; BLOCK_SIZE]) -> [i64; BLOCK_SIZE] {
    let [d0, d1, d2, d3, d4, d5, d6, d7] = input;
    let z1 = (d2 + d6) * FIX_0_541196100;
    let even2 = z1 - d6 * FIX_1_847759065;
    let even3 = z1 + d2 * FIX_0_765366865;
    let even0 = (d0 + d4) << IDCT_CONST_BITS;
    let even1 = (d0 - d4) << IDCT_CONST_BITS;
    let tmp10 = even0 + even3;
    let tmp13 = even0 - even3;
    let tmp11 = even1 + even2;
    let tmp12 = even1 - even2;
    let z5 = (d7 + d3 + d5 + d1) * FIX_1_175875602;
    let z1 = -(d7 + d1) * FIX_0_899976223;
    let z2 = -(d5 + d3) * FIX_2_562915447;
    let z3 = -(d7 + d3) * FIX_1_961570560 + z5;
    let z4 = -(d5 + d1) * FIX_0_390180644 + z5;
    let odd0 = d7 * FIX_0_298631336 + z1 + z3;
    let odd1 = d5 * FIX_2_053119869 + z2 + z4;
    let odd2 = d3 * FIX_3_072711026 + z2 + z3;
    let odd3 = d1 * FIX_1_501321110 + z1 + z4;
    [
        tmp10 + odd3,
        tmp11 + odd2,
        tmp12 + odd1,
        tmp13 + odd0,
        tmp13 - odd0,
        tmp12 - odd1,
        tmp11 - odd2,
        tmp10 - odd3,
    ]
}

/// Dequantizes and inverse-transforms one block with the libjpeg islow integer algorithm.
fn inverse_dct(block: &[i16; BLOCK_COEFFICIENTS], quant: &QuantTable) -> [u8; BLOCK_COEFFICIENTS] {
    let mut workspace = [0i32; BLOCK_COEFFICIENTS];
    for column in 0..BLOCK_SIZE {
        let input: [i64; BLOCK_SIZE] = std::array::from_fn(|row| {
            let index = row * BLOCK_SIZE + column;
            i64::from(block[index]) * i64::from(quant[index])
        });
        if (1..BLOCK_SIZE).all(|row| block[row * BLOCK_SIZE + column] == 0) {
            let dc = (input[0] << IDCT_PASS1_BITS) as i32;
            for row in 0..BLOCK_SIZE {
                workspace[row * BLOCK_SIZE + column] = dc;
            }
            continue;
        }
        for (row, value) in idct_butterfly(input).into_iter().enumerate() {
            workspace[row * BLOCK_SIZE + column] =
                descale(value, IDCT_CONST_BITS - IDCT_PASS1_BITS) as i32;
        }
    }
    let mut samples = [CENTER_SAMPLE; BLOCK_COEFFICIENTS];
    for (row, output) in samples.chunks_exact_mut(BLOCK_SIZE).enumerate() {
        let input: [i64; BLOCK_SIZE] =
            std::array::from_fn(|column| i64::from(workspace[row * BLOCK_SIZE + column]));
        if input[1..].iter().all(|&value| value == 0) {
            output.fill(idct_sample(descale(
                input[0],
                IDCT_PASS1_BITS + IDCT_SCALE_BITS,
            )));
            continue;
        }
        for (slot, value) in output.iter_mut().zip(idct_butterfly(input)) {
            *slot = idct_sample(descale(
                value,
                IDCT_CONST_BITS + IDCT_PASS1_BITS + IDCT_SCALE_BITS,
            ));
        }
    }
    samples
}

/// Chooses the libjpeg color space: JFIF wins for three components, then Adobe transform, then
/// R/G/B component identifiers; four components are CMYK unless Adobe declares YCCK.
fn color_transform(frame: &Frame, jfif: bool, adobe_transform: Option<u8>) -> ColorTransform {
    match frame.components.len() {
        1 => ColorTransform::Gray,
        4 => match adobe_transform {
            None | Some(ADOBE_TRANSFORM_NONE) => ColorTransform::Cmyk,
            Some(_) => ColorTransform::Ycck,
        },
        _ => {
            let rgb_ids = frame
                .components
                .iter()
                .map(|component| component.id)
                .eq(RGB_COMPONENT_IDS);
            if jfif {
                ColorTransform::YCbCr
            } else if let Some(transform) = adobe_transform {
                if transform == ADOBE_TRANSFORM_NONE {
                    ColorTransform::Rgb
                } else {
                    ColorTransform::YCbCr
                }
            } else if rgb_ids {
                ColorTransform::Rgb
            } else {
                ColorTransform::YCbCr
            }
        }
    }
}

fn ycc_to_rgb(luma: u8, blue_difference: u8, red_difference: u8) -> [u8; 3] {
    let luma = i32::from(luma);
    let cb = i32::from(blue_difference) - i32::from(CENTER_SAMPLE);
    let cr = i32::from(red_difference) - i32::from(CENTER_SAMPLE);
    let red = luma + ((YCC_CR_TO_RED * cr + YCC_ONE_HALF) >> YCC_SCALE_BITS);
    let green =
        luma + ((YCC_ONE_HALF - YCC_CB_TO_GREEN * cb - YCC_CR_TO_GREEN * cr) >> YCC_SCALE_BITS);
    let blue = luma + ((YCC_CB_TO_BLUE * cb + YCC_ONE_HALF) >> YCC_SCALE_BITS);
    [red, green, blue].map(|channel| channel.clamp(0, MAX_SAMPLE) as u8)
}

/// Applies gdk-pixbuf's inverted-CMYK rule: each output channel is ink times black over 255.
fn inverted_ink(ink: u8, black: u8) -> u8 {
    (u32::from(ink) * u32::from(black) / u32::from(u8::MAX)) as u8
}

fn opaque(channels: [u8; 3]) -> RgbaPixel {
    let [red, green, blue] = channels;
    RgbaPixel::new(red, green, blue, u8::MAX)
}

fn convert_row(transform: ColorTransform, rows: &[Vec<u8>], pixels: &mut Vec<RgbaPixel>) {
    match (transform, rows) {
        (ColorTransform::Gray, [gray]) => {
            pixels.extend(gray.iter().map(|&value| opaque([value; 3])));
        }
        (ColorTransform::Rgb | ColorTransform::YCbCr, [first, second, third]) => {
            for ((&a, &b), &c) in first.iter().zip(second).zip(third) {
                let rgb = if transform == ColorTransform::Rgb {
                    [a, b, c]
                } else {
                    ycc_to_rgb(a, b, c)
                };
                pixels.push(opaque(rgb));
            }
        }
        (ColorTransform::Cmyk | ColorTransform::Ycck, [first, second, third, fourth]) => {
            for (((&a, &b), &c), &black) in first.iter().zip(second).zip(third).zip(fourth) {
                let inks = if transform == ColorTransform::Ycck {
                    ycc_to_rgb(a, b, c).map(|channel| u8::MAX - channel)
                } else {
                    [a, b, c]
                };
                pixels.push(opaque(inks.map(|ink| inverted_ink(ink, black))));
            }
        }
        _ => {}
    }
}

/// gdk-pixbuf's JPEG saver quality when no quality option is given.
pub const JPEG_DEFAULT_QUALITY: u8 = 75;
pub const JPEG_MAX_QUALITY: u8 = 100;
const JPEG_MAX_DIMENSION: u32 = u16::MAX as u32;
const QUALITY_HALF: u32 = 50;
const QUALITY_SCALE_LOW: u32 = 5000;
const QUALITY_SCALE_HIGH: u32 = 200;
const PERCENT: u32 = 100;
const MAX_BASELINE_QUANT: u32 = u8::MAX as u32;
const MCU_SIZE: usize = BLOCK_SIZE * 2;
const JFIF_VERSION: [u8; 2] = [1, 1];
const JFIF_DENSITY_ASPECT: u8 = 0;
const JFIF_UNIT_DENSITY: u16 = 1;
const ENCODE_COMPONENTS: u8 = 3;
const LUMA_SAMPLING: u8 = 0x22;
const CHROMA_SAMPLING: u8 = 0x11;
const LUMA_TABLE: u8 = 0;
const CHROMA_TABLE: u8 = 1;
const SPECTRAL_END: u8 = LAST_COEFFICIENT as u8;
const AC_END_OF_BLOCK: u8 = 0x00;
const AC_ZERO_RUN_SYMBOL: u8 = 0xf0;
const DCT_HALF_TURN_SIXTEENTHS: f32 = 16.0;
const LEVEL_SHIFT: f32 = CENTER_SAMPLE as f32;
// JFIF YCbCr from sRGB (ITU-R BT.601 full range), as libjpeg's rgb_ycc_convert.
const Y_FROM_RGB: [f32; 3] = [0.299, 0.587, 0.114];
const CB_FROM_RGB: [f32; 3] = [-0.168_736, -0.331_264, 0.5];
const CR_FROM_RGB: [f32; 3] = [0.5, -0.418_688, -0.081_312];

// ITU-T T.81 Annex K.1 quantization tables in natural order.
const LUMINANCE_QUANT: [u16; BLOCK_COEFFICIENTS] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56,
    14, 17, 22, 29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113,
    92, 49, 64, 78, 87, 103, 121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMINANCE_QUANT: [u16; BLOCK_COEFFICIENTS] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99,
    47, 66, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

// ITU-T T.81 Annex K.3 Huffman tables: code counts per length 1..16, then symbols.
const DC_LUMINANCE_BITS: [u8; HUFFMAN_MAX_CODE_LENGTH] =
    [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMINANCE_BITS: [u8; HUFFMAN_MAX_CODE_LENGTH] =
    [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_SYMBOLS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMINANCE_BITS: [u8; HUFFMAN_MAX_CODE_LENGTH] =
    [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMINANCE_SYMBOLS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07,
    0x22, 0x71, 0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0,
    0x24, 0x33, 0x62, 0x72, 0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28,
    0x29, 0x2a, 0x34, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49,
    0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69,
    0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89,
    0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7,
    0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3, 0xc4, 0xc5,
    0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];
const AC_CHROMINANCE_BITS: [u8; HUFFMAN_MAX_CODE_LENGTH] =
    [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMINANCE_SYMBOLS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71,
    0x13, 0x22, 0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0,
    0x15, 0x62, 0x72, 0xd1, 0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26,
    0x27, 0x28, 0x29, 0x2a, 0x35, 0x36, 0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48,
    0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68,
    0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x82, 0x83, 0x84, 0x85, 0x86, 0x87,
    0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3, 0xa4, 0xa5,
    0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8,
    0xf9, 0xfa,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum JpegEncodeError {
    InvalidQuality,
    DimensionsTooLarge,
    PixelCountMismatch,
    SizeOverflow,
}

impl fmt::Display for JpegEncodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidQuality => formatter.write_str("JPEG quality must be 0 to 100"),
            Self::DimensionsTooLarge => formatter.write_str("JPEG sides are at most 65535"),
            Self::PixelCountMismatch => formatter.write_str("JPEG pixels do not fill the image"),
            Self::SizeOverflow => formatter.write_str("JPEG buffer size overflows"),
        }
    }
}

impl std::error::Error for JpegEncodeError {}

/// gdk-pixbuf's JPEG saver: baseline JFIF YCbCr 4:2:0 with Annex K tables scaled as libjpeg's
/// jpeg_set_quality does (0 acts as 1); pixels are sRGB and alpha is dropped.
pub fn encode_jpeg(
    dimensions: PixelDimensions,
    pixels: &[RgbaPixel],
    quality: u8,
) -> Result<Vec<u8>, JpegEncodeError> {
    if quality > JPEG_MAX_QUALITY {
        return Err(JpegEncodeError::InvalidQuality);
    }
    if dimensions.width() > JPEG_MAX_DIMENSION || dimensions.height() > JPEG_MAX_DIMENSION {
        return Err(JpegEncodeError::DimensionsTooLarge);
    }
    let expected =
        usize::try_from(dimensions.pixel_count()).map_err(|_| JpegEncodeError::SizeOverflow)?;
    if pixels.len() != expected {
        return Err(JpegEncodeError::PixelCountMismatch);
    }
    let tables = [
        scaled_quant_table(&LUMINANCE_QUANT, quality),
        scaled_quant_table(&CHROMINANCE_QUANT, quality),
    ];
    let mut out = Vec::new();
    write_marker(&mut out, MARKER_SOI);
    write_jfif(&mut out);
    write_quant_tables(&mut out, &tables);
    write_frame(&mut out, dimensions);
    let huffman = [
        (
            HUFFMAN_CLASS_DC,
            LUMA_TABLE,
            &DC_LUMINANCE_BITS,
            &DC_SYMBOLS[..],
        ),
        (
            HUFFMAN_CLASS_AC,
            LUMA_TABLE,
            &AC_LUMINANCE_BITS,
            &AC_LUMINANCE_SYMBOLS[..],
        ),
        (
            HUFFMAN_CLASS_DC,
            CHROMA_TABLE,
            &DC_CHROMINANCE_BITS,
            &DC_SYMBOLS[..],
        ),
        (
            HUFFMAN_CLASS_AC,
            CHROMA_TABLE,
            &AC_CHROMINANCE_BITS,
            &AC_CHROMINANCE_SYMBOLS[..],
        ),
    ];
    write_huffman_tables(&mut out, &huffman);
    write_scan_header(&mut out);
    let codes = EncodeTables {
        dc: [
            HuffmanCodes::new(&DC_LUMINANCE_BITS, &DC_SYMBOLS),
            HuffmanCodes::new(&DC_CHROMINANCE_BITS, &DC_SYMBOLS),
        ],
        ac: [
            HuffmanCodes::new(&AC_LUMINANCE_BITS, &AC_LUMINANCE_SYMBOLS),
            HuffmanCodes::new(&AC_CHROMINANCE_BITS, &AC_CHROMINANCE_SYMBOLS),
        ],
        quant: tables,
        cosines: dct_cosines(),
    };
    let planes = YccPlanes::new(dimensions, pixels);
    let mut writer = BitWriter::new(out);
    let mut predictors = [0i32; ENCODE_COMPONENTS as usize];
    let columns = (dimensions.width() as usize).div_ceil(MCU_SIZE);
    let rows = (dimensions.height() as usize).div_ceil(MCU_SIZE);
    for mcu_row in 0..rows {
        for mcu_column in 0..columns {
            let (x0, y0) = (mcu_column * MCU_SIZE, mcu_row * MCU_SIZE);
            for (block_y, block_x) in [
                (0, 0),
                (0, BLOCK_SIZE),
                (BLOCK_SIZE, 0),
                (BLOCK_SIZE, BLOCK_SIZE),
            ] {
                let block = planes.luma_block(x0 + block_x, y0 + block_y);
                codes.encode_block(
                    &mut writer,
                    &block,
                    usize::from(LUMA_TABLE),
                    &mut predictors[0],
                );
            }
            for (component, predictor) in predictors.iter_mut().enumerate().skip(1) {
                let block = planes.chroma_block(component, x0, y0);
                codes.encode_block(&mut writer, &block, usize::from(CHROMA_TABLE), predictor);
            }
        }
    }
    let mut out = writer.finish();
    write_marker(&mut out, MARKER_EOI);
    Ok(out)
}

// libjpeg jpeg_quality_scaling and jpeg_add_quant_table with force_baseline.
fn scaled_quant_table(base: &QuantTable, quality: u8) -> QuantTable {
    let quality = u32::from(quality.max(1));
    let scale = if quality < QUALITY_HALF {
        QUALITY_SCALE_LOW / quality
    } else {
        QUALITY_SCALE_HIGH - quality * 2
    };
    base.map(|value| {
        let scaled = (u32::from(value) * scale + PERCENT / 2) / PERCENT;
        scaled.clamp(1, MAX_BASELINE_QUANT) as u16
    })
}

fn write_marker(out: &mut Vec<u8>, marker: u8) {
    out.extend_from_slice(&[MARKER_PREFIX, marker]);
}

// A marker segment: its length word counts itself and the body.
fn write_segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    write_marker(out, marker);
    out.extend_from_slice(&((body.len() + WORD_BYTES) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

fn write_jfif(out: &mut Vec<u8>) {
    let mut body = JFIF_IDENTIFIER.to_vec();
    body.extend_from_slice(&JFIF_VERSION);
    body.push(JFIF_DENSITY_ASPECT);
    body.extend_from_slice(&JFIF_UNIT_DENSITY.to_be_bytes());
    body.extend_from_slice(&JFIF_UNIT_DENSITY.to_be_bytes());
    body.extend_from_slice(&[0, 0]);
    write_segment(out, MARKER_APP_JFIF, &body);
}

fn write_quant_tables(out: &mut Vec<u8>, tables: &[QuantTable; 2]) {
    let mut body = Vec::new();
    for (slot, table) in tables.iter().enumerate() {
        body.push(slot as u8);
        body.extend(
            ZIGZAG_TO_NATURAL
                .iter()
                .map(|&natural| table[natural] as u8),
        );
    }
    write_segment(out, MARKER_DQT, &body);
}

fn write_frame(out: &mut Vec<u8>, dimensions: PixelDimensions) {
    let mut body = vec![SAMPLE_PRECISION_BITS];
    body.extend_from_slice(&(dimensions.height() as u16).to_be_bytes());
    body.extend_from_slice(&(dimensions.width() as u16).to_be_bytes());
    body.push(ENCODE_COMPONENTS);
    for component in 0..ENCODE_COMPONENTS {
        let (sampling, table) = if component == 0 {
            (LUMA_SAMPLING, LUMA_TABLE)
        } else {
            (CHROMA_SAMPLING, CHROMA_TABLE)
        };
        body.extend_from_slice(&[component + 1, sampling, table]);
    }
    write_segment(out, MARKER_SOF_BASELINE, &body);
}

fn write_huffman_tables(
    out: &mut Vec<u8>,
    tables: &[(u8, u8, &[u8; HUFFMAN_MAX_CODE_LENGTH], &[u8])],
) {
    let mut body = Vec::new();
    for (class, slot, bits, symbols) in tables {
        body.push((class << NIBBLE_SHIFT) | slot);
        body.extend_from_slice(*bits);
        body.extend_from_slice(symbols);
    }
    write_segment(out, MARKER_DHT, &body);
}

fn write_scan_header(out: &mut Vec<u8>) {
    let mut body = vec![ENCODE_COMPONENTS];
    for component in 0..ENCODE_COMPONENTS {
        let table = if component == 0 {
            LUMA_TABLE
        } else {
            CHROMA_TABLE
        };
        body.extend_from_slice(&[component + 1, (table << NIBBLE_SHIFT) | table]);
    }
    body.extend_from_slice(&[0, SPECTRAL_END, 0]);
    write_segment(out, MARKER_SOS, &body);
}

// Full-resolution Y, Cb and Cr planes; reads past an edge repeat the edge, as libjpeg pads.
struct YccPlanes {
    width: usize,
    height: usize,
    planes: [Vec<f32>; ENCODE_COMPONENTS as usize],
}

impl YccPlanes {
    fn new(dimensions: PixelDimensions, pixels: &[RgbaPixel]) -> Self {
        let convert = |weights: [f32; 3], pixel: &RgbaPixel, offset: f32| {
            let rgb = [pixel.red, pixel.green, pixel.blue].map(f32::from);
            weights[0] * rgb[0] + weights[1] * rgb[1] + weights[2] * rgb[2] + offset
        };
        let plane = |weights, offset| {
            pixels
                .iter()
                .map(|pixel| convert(weights, pixel, offset))
                .collect()
        };
        Self {
            width: dimensions.width() as usize,
            height: dimensions.height() as usize,
            planes: [
                plane(Y_FROM_RGB, 0.0),
                plane(CB_FROM_RGB, LEVEL_SHIFT),
                plane(CR_FROM_RGB, LEVEL_SHIFT),
            ],
        }
    }

    fn sample(&self, component: usize, x: usize, y: usize) -> f32 {
        let (x, y) = (x.min(self.width - 1), y.min(self.height - 1));
        self.planes[component][y * self.width + x]
    }

    fn luma_block(&self, x0: usize, y0: usize) -> [f32; BLOCK_COEFFICIENTS] {
        std::array::from_fn(|index| {
            let (row, column) = (index / BLOCK_SIZE, index % BLOCK_SIZE);
            self.sample(0, x0 + column, y0 + row) - LEVEL_SHIFT
        })
    }

    // One 8x8 chroma block covers the 16x16 MCU; each sample averages a 2x2 square.
    fn chroma_block(&self, component: usize, x0: usize, y0: usize) -> [f32; BLOCK_COEFFICIENTS] {
        std::array::from_fn(|index| {
            let (row, column) = (index / BLOCK_SIZE, index % BLOCK_SIZE);
            let (x, y) = (x0 + column * 2, y0 + row * 2);
            let sum = self.sample(component, x, y)
                + self.sample(component, x + 1, y)
                + self.sample(component, x, y + 1)
                + self.sample(component, x + 1, y + 1);
            sum / 4.0 - LEVEL_SHIFT
        })
    }
}

// Canonical codes (Annex C) indexed by symbol, with their lengths.
struct HuffmanCodes {
    codes: [(u16, u8); HUFFMAN_MAX_SYMBOLS],
}

impl HuffmanCodes {
    fn new(bits: &[u8; HUFFMAN_MAX_CODE_LENGTH], symbols: &[u8]) -> Self {
        let mut codes = [(0, 0); HUFFMAN_MAX_SYMBOLS];
        let mut code = 0u16;
        let mut next = symbols.iter();
        for (length, &count) in (1..=HUFFMAN_MAX_CODE_LENGTH as u8).zip(bits) {
            for _ in 0..count {
                if let Some(&symbol) = next.next() {
                    codes[usize::from(symbol)] = (code, length);
                }
                code += 1;
            }
            code <<= 1;
        }
        Self { codes }
    }
}

struct EncodeTables {
    dc: [HuffmanCodes; 2],
    ac: [HuffmanCodes; 2],
    quant: [QuantTable; 2],
    cosines: [[f32; BLOCK_SIZE]; BLOCK_SIZE],
}

impl EncodeTables {
    // Forward DCT (T.81 A.3.3), quantization with rounding, then DC difference and AC run-length
    // Huffman coding in zigzag order.
    fn encode_block(
        &self,
        writer: &mut BitWriter,
        samples: &[f32; BLOCK_COEFFICIENTS],
        table: usize,
        predictor: &mut i32,
    ) {
        let cosines = &self.cosines;
        let mut rows = [0f32; BLOCK_COEFFICIENTS];
        for y in 0..BLOCK_SIZE {
            for u in 0..BLOCK_SIZE {
                rows[y * BLOCK_SIZE + u] = (0..BLOCK_SIZE)
                    .map(|x| cosines[u][x] * samples[y * BLOCK_SIZE + x])
                    .sum();
            }
        }
        let quant = &self.quant[table];
        let coefficients: [i32; BLOCK_COEFFICIENTS] = std::array::from_fn(|index| {
            let (v, u) = (index / BLOCK_SIZE, index % BLOCK_SIZE);
            let value: f32 = (0..BLOCK_SIZE)
                .map(|y| cosines[v][y] * rows[y * BLOCK_SIZE + u])
                .sum();
            (value / f32::from(quant[index])).round() as i32
        });
        let dc = coefficients[0];
        let (category, bits) = magnitude(dc - *predictor);
        *predictor = dc;
        writer.code(self.dc[table].codes[usize::from(category)]);
        writer.bits(bits, category);
        let mut run = 0u8;
        for &natural in &ZIGZAG_TO_NATURAL[1..] {
            let value = coefficients[natural];
            if value == 0 {
                run += 1;
                continue;
            }
            while usize::from(run) >= AC_ZERO_RUN_LENGTH {
                writer.code(self.ac[table].codes[usize::from(AC_ZERO_RUN_SYMBOL)]);
                run -= AC_ZERO_RUN_LENGTH as u8;
            }
            let (category, bits) = magnitude(value);
            let symbol = (run << NIBBLE_SHIFT) | category;
            writer.code(self.ac[table].codes[usize::from(symbol)]);
            writer.bits(bits, category);
            run = 0;
        }
        if run > 0 {
            writer.code(self.ac[table].codes[usize::from(AC_END_OF_BLOCK)]);
        }
    }
}

// The DCT basis: C(u)/2 cos((2x + 1) u pi / 16), with C(0) = 1/sqrt(2).
fn dct_cosines() -> [[f32; BLOCK_SIZE]; BLOCK_SIZE] {
    std::array::from_fn(|u| {
        let scale = if u == 0 {
            std::f32::consts::FRAC_1_SQRT_2 / 2.0
        } else {
            0.5
        };
        std::array::from_fn(|x| {
            let angle = (2 * x + 1) as f32 * u as f32 * std::f32::consts::PI;
            scale * (angle / DCT_HALF_TURN_SIXTEENTHS).cos()
        })
    })
}

// T.81 F.1.2: the magnitude category and its appended bits (negative values one less).
fn magnitude(value: i32) -> (u8, u16) {
    let category = (u32::BITS - value.unsigned_abs().leading_zeros()) as u8;
    let bits = if value < 0 {
        (value - 1) as u16 & ((1u32 << category) - 1) as u16
    } else {
        value as u16
    };
    (category, bits)
}

// Entropy-coded bytes with 0xFF stuffing; the final byte is padded with one bits.
struct BitWriter {
    out: Vec<u8>,
    buffer: u32,
    count: u32,
}

impl BitWriter {
    fn new(out: Vec<u8>) -> Self {
        Self {
            out,
            buffer: 0,
            count: 0,
        }
    }

    fn code(&mut self, (code, length): (u16, u8)) {
        self.bits(code, length);
    }

    fn bits(&mut self, value: u16, length: u8) {
        for bit in (0..length).rev() {
            self.buffer = (self.buffer << 1) | u32::from((value >> bit) & 1);
            self.count += 1;
            if self.count == u8::BITS {
                self.push_byte(self.buffer as u8);
                self.buffer = 0;
                self.count = 0;
            }
        }
    }

    fn push_byte(&mut self, byte: u8) {
        self.out.push(byte);
        if byte == MARKER_PREFIX {
            self.out.push(MARKER_STUFFING);
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.count > 0 {
            let padding = u8::BITS - self.count;
            let byte = (self.buffer << padding) | ((1 << padding) - 1);
            self.push_byte(byte as u8);
        }
        self.out
    }
}
