//! Module: hex_toolkit.gif
//! Purpose: Decode bounded GIF87a/GIF89a files into static pixels or composited animations.
//! Created: 2026-11-11
//! Architecture: GtkImage file loading calls decode_gif for GdkPixbuf 2.44 loader parity; frames
//! are composited on a transparent logical-screen canvas into straight sRGB RGBA ImagePixels.
//! Provenance: written from the CompuServe GIF89a specification (LZW, interlace, graphic
//! control) and the Netscape 2.0 looping extension; delay and disposal policy follow gdk-pixbuf.

use crate::color::RgbProfile;
use crate::geometry::{GeometryError, PixelDimensions};
use crate::image::{ImageAnimation, ImageAnimationFrame, ImagePixels};
use crate::surface::{CpuSurface, MAX_SURFACE_PIXELS, RGBA_CHANNEL_COUNT, RgbaPixel, SurfaceError};
use std::fmt;
use std::sync::Arc;

pub const MAX_GIF_BYTES: usize = 64 * 1024 * 1024;

const SIGNATURES: [&[u8]; 2] = [b"GIF87a", b"GIF89a"];
const HEADER_BYTES: usize = 6;
const SCREEN_DESCRIPTOR_BYTES: usize = 7;
const IMAGE_DESCRIPTOR_BYTES: usize = 9;
const COLOR_TABLE_FLAG: u8 = 0x80;
const INTERLACE_FLAG: u8 = 0x40;
const COLOR_TABLE_SIZE_MASK: u8 = 0x07;
const COLOR_TABLE_BASE_ENTRIES: usize = 2;
const PALETTE_ENTRIES: usize = 256;
const RGB_BYTES: usize = 3;
const IMAGE_SEPARATOR: u8 = 0x2c;
const EXTENSION_INTRODUCER: u8 = 0x21;
const TRAILER: u8 = 0x3b;
const GRAPHIC_CONTROL_LABEL: u8 = 0xf9;
const APPLICATION_LABEL: u8 = 0xff;
const DISPOSAL_SHIFT: u32 = 2;
const DISPOSAL_MASK: u8 = 0x07;
const DISPOSAL_BACKGROUND: u8 = 2;
const DISPOSAL_PREVIOUS: u8 = 3;
const TRANSPARENCY_FLAG: u8 = 0x01;
const LOOPING_IDENTIFIERS: [&[u8]; 2] = [b"NETSCAPE2.0", b"ANIMEXTS1.0"];
const LOOPING_SUB_BLOCK_ID: u8 = 1;
const INFINITE_LOOP_COUNT: u16 = 0;
const LZW_MAX_CODE_BITS: u32 = 12;
const LZW_TABLE_SIZE: usize = 1 << LZW_MAX_CODE_BITS;
const LZW_MIN_ROOT_BITS: u8 = 1;
const LZW_MAX_ROOT_BITS: u8 = 11;
const LZW_RESERVED_CODES: u16 = 2;
const MILLISECONDS_PER_CENTISECOND: u64 = 10;
const NANOSECONDS_PER_MILLISECOND: u64 = 1_000_000;
const ZERO_DELAY_FALLBACK_MS: u64 = 100;
const MINIMUM_DELAY_MS: u64 = 20;
const INTERLACE_PASSES: [(u32, u32); 4] = [(0, 8), (4, 8), (2, 4), (1, 2)];

type Palette = [RgbaPixel; PALETTE_ENTRIES];

#[derive(Clone, Debug)]
pub enum GifImage {
    Static(Arc<ImagePixels>),
    Animated(Arc<ImageAnimation>),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GifDecodeError {
    InvalidSignature,
    InputTooLarge,
    Truncated,
    InvalidDimensions,
    DimensionsTooLarge,
    MissingColorTable,
    InvalidLzwCodeSize(u8),
    NoFrames,
    ByteLimit,
    SizeOverflow,
    InvalidAnimation,
    Surface(SurfaceError),
}

impl fmt::Display for GifDecodeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSignature => formatter.write_str("GIF data lacks a GIF87a/GIF89a header"),
            Self::InputTooLarge => formatter.write_str("GIF input exceeds the byte limit"),
            Self::Truncated => formatter.write_str("GIF data ends before a complete frame"),
            Self::InvalidDimensions => formatter.write_str("GIF logical screen is empty"),
            Self::DimensionsTooLarge => formatter.write_str("GIF canvas exceeds the pixel limit"),
            Self::MissingColorTable => formatter.write_str("GIF frame has no color table"),
            Self::InvalidLzwCodeSize(size) => {
                write!(formatter, "GIF LZW code size {size} is invalid")
            }
            Self::NoFrames => formatter.write_str("GIF data contains no image"),
            Self::ByteLimit => formatter.write_str("GIF frames exceed the byte budget"),
            Self::SizeOverflow => formatter.write_str("GIF buffer size overflows"),
            Self::InvalidAnimation => formatter.write_str("GIF frames form no valid animation"),
            Self::Surface(error) => write!(formatter, "GIF pixels could not be stored: {error}"),
        }
    }
}

impl std::error::Error for GifDecodeError {}

/// Reports whether the input starts with a GIF87a or GIF89a signature.
pub fn is_gif(input: &[u8]) -> bool {
    SIGNATURES
        .iter()
        .any(|signature| input.starts_with(signature))
}

/// Decodes a GIF; one frame yields Static. max_decoded_bytes bounds the canvas and all retained
/// frames together; a truncated frame ends decoding once an earlier frame completed.
pub fn decode_gif(input: &[u8], max_decoded_bytes: usize) -> Result<GifImage, GifDecodeError> {
    if input.len() > MAX_GIF_BYTES {
        return Err(GifDecodeError::InputTooLarge);
    }
    if !is_gif(input) {
        return Err(GifDecodeError::InvalidSignature);
    }
    let mut cursor = ByteCursor {
        input,
        position: HEADER_BYTES,
    };
    let screen: [u8; SCREEN_DESCRIPTOR_BYTES] = cursor.array().ok_or(GifDecodeError::Truncated)?;
    let [
        width_low,
        width_high,
        height_low,
        height_high,
        flags,
        _background,
        _aspect,
    ] = screen;
    let mut decoder = GifDecoder {
        screen_width: u16::from_le_bytes([width_low, width_high]),
        screen_height: u16::from_le_bytes([height_low, height_high]),
        global_palette: read_palette(&mut cursor, flags)?,
        max_decoded_bytes,
        canvas: None,
        control: None,
        loop_count: None,
        frames: Vec::new(),
    };
    let truncated = match decoder.read_blocks(&mut cursor) {
        Ok(()) => false,
        Err(GifDecodeError::Truncated) => true,
        Err(error) => return Err(error),
    };
    decoder.finish(truncated)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Disposal {
    Keep,
    Background,
    Previous,
}

#[derive(Clone, Copy, Debug, Default)]
struct GraphicControl {
    disposal: u8,
    delay_centiseconds: u16,
    transparent: Option<u8>,
}

impl GraphicControl {
    fn parse(block: &[u8]) -> Self {
        let [packed, delay_low, delay_high, transparent, ..] = *block else {
            return Self::default();
        };
        Self {
            disposal: (packed >> DISPOSAL_SHIFT) & DISPOSAL_MASK,
            delay_centiseconds: u16::from_le_bytes([delay_low, delay_high]),
            transparent: (packed & TRANSPARENCY_FLAG != 0).then_some(transparent),
        }
    }

    /// gdk-pixbuf treats disposal 2 as clear, 3 as revert (retain on the first frame) and every
    /// other value as retain.
    fn disposal(self, first_frame: bool) -> Disposal {
        match self.disposal {
            DISPOSAL_BACKGROUND => Disposal::Background,
            DISPOSAL_PREVIOUS if !first_frame => Disposal::Previous,
            _ => Disposal::Keep,
        }
    }

    /// gdk-pixbuf io-gif raises a zero delay to 100 ms and any delay below 20 ms to 20 ms.
    fn duration_ns(self) -> u64 {
        let milliseconds = u64::from(self.delay_centiseconds) * MILLISECONDS_PER_CENTISECOND;
        let milliseconds = if milliseconds == 0 {
            ZERO_DELAY_FALLBACK_MS
        } else {
            milliseconds.max(MINIMUM_DELAY_MS)
        };
        milliseconds * NANOSECONDS_PER_MILLISECOND
    }
}

#[derive(Clone, Copy, Debug)]
struct FrameRect {
    left: u32,
    top: u32,
    width: u32,
    height: u32,
}

struct Canvas {
    dimensions: PixelDimensions,
    width: u32,
    height: u32,
    frame_bytes: usize,
    pixels: Vec<RgbaPixel>,
}

impl Canvas {
    fn pixel_mut(&mut self, x: u32, y: u32) -> Option<&mut RgbaPixel> {
        if x >= self.width || y >= self.height {
            return None;
        }
        let index = usize::try_from(u64::from(y) * u64::from(self.width) + u64::from(x)).ok()?;
        self.pixels.get_mut(index)
    }

    fn clear(&mut self, rect: FrameRect) {
        for y in rect.top..rect.top.saturating_add(rect.height).min(self.height) {
            for x in rect.left..rect.left.saturating_add(rect.width).min(self.width) {
                if let Some(pixel) = self.pixel_mut(x, y) {
                    *pixel = RgbaPixel::TRANSPARENT;
                }
            }
        }
    }
}

struct DecodedFrame {
    pixels: Vec<RgbaPixel>,
    duration_ns: u64,
}

struct ByteCursor<'a> {
    input: &'a [u8],
    position: usize,
}

impl<'a> ByteCursor<'a> {
    fn byte(&mut self) -> Option<u8> {
        let value = *self.input.get(self.position)?;
        self.position += 1;
        Some(value)
    }

    fn bytes(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.position.checked_add(count)?;
        let bytes = self.input.get(self.position..end)?;
        self.position = end;
        Some(bytes)
    }

    fn array<const N: usize>(&mut self) -> Option<[u8; N]> {
        self.bytes(N)?.try_into().ok()
    }

    /// Returns the next data sub-block, or None after consuming the zero-length terminator.
    fn sub_block(&mut self) -> Result<Option<&'a [u8]>, GifDecodeError> {
        let size = self.byte().ok_or(GifDecodeError::Truncated)?;
        if size == 0 {
            return Ok(None);
        }
        self.bytes(usize::from(size))
            .map(Some)
            .ok_or(GifDecodeError::Truncated)
    }

    fn skip_sub_blocks(&mut self) -> Result<(), GifDecodeError> {
        while self.sub_block()?.is_some() {}
        Ok(())
    }
}

fn read_palette(cursor: &mut ByteCursor<'_>, flags: u8) -> Result<Option<Palette>, GifDecodeError> {
    if flags & COLOR_TABLE_FLAG == 0 {
        return Ok(None);
    }
    let entries = COLOR_TABLE_BASE_ENTRIES << (flags & COLOR_TABLE_SIZE_MASK);
    let bytes = cursor
        .bytes(entries * RGB_BYTES)
        .ok_or(GifDecodeError::Truncated)?;
    let mut palette = [RgbaPixel::BLACK; PALETTE_ENTRIES];
    for (slot, rgb) in palette.iter_mut().zip(bytes.chunks_exact(RGB_BYTES)) {
        if let [red, green, blue] = *rgb {
            *slot = RgbaPixel::new(red, green, blue, u8::MAX);
        }
    }
    Ok(Some(palette))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockEnd {
    Open,
    Terminated,
    Truncated,
}

/// Reads little-endian variable-width LZW codes across image data sub-blocks.
struct CodeReader<'c, 'a> {
    cursor: &'c mut ByteCursor<'a>,
    block_remaining: usize,
    accumulator: u32,
    bit_count: u32,
    end: BlockEnd,
}

impl CodeReader<'_, '_> {
    fn next_byte(&mut self) -> Option<u8> {
        while self.block_remaining == 0 {
            if self.end != BlockEnd::Open {
                return None;
            }
            match self.cursor.byte() {
                None => self.end = BlockEnd::Truncated,
                Some(0) => self.end = BlockEnd::Terminated,
                Some(size) => self.block_remaining = usize::from(size),
            }
        }
        let Some(byte) = self.cursor.byte() else {
            self.end = BlockEnd::Truncated;
            self.block_remaining = 0;
            return None;
        };
        self.block_remaining -= 1;
        Some(byte)
    }

    fn read_code(&mut self, width: u32) -> Option<u16> {
        while self.bit_count < width {
            let byte = self.next_byte()?;
            self.accumulator |= u32::from(byte) << self.bit_count;
            self.bit_count += u8::BITS;
        }
        let code = self.accumulator & ((1 << width) - 1);
        self.accumulator >>= width;
        self.bit_count -= width;
        Some(code as u16)
    }

    /// Skips unread image data; returns true when the block terminator was found.
    fn finish(mut self) -> bool {
        loop {
            match self.end {
                BlockEnd::Terminated => return true,
                BlockEnd::Truncated => return false,
                BlockEnd::Open => {}
            }
            if self.block_remaining > 0 {
                if self.cursor.bytes(self.block_remaining).is_none() {
                    self.end = BlockEnd::Truncated;
                    continue;
                }
                self.block_remaining = 0;
            }
            match self.cursor.byte() {
                None => self.end = BlockEnd::Truncated,
                Some(0) => self.end = BlockEnd::Terminated,
                Some(size) => self.block_remaining = usize::from(size),
            }
        }
    }
}

/// Places decoded indices in stream order onto the canvas, following GIF interlace passes;
/// transparent indices and pixels outside the canvas leave the canvas untouched.
struct FrameSink<'c> {
    canvas: &'c mut Canvas,
    rect: FrameRect,
    palette: &'c Palette,
    transparent: Option<u8>,
    interlaced: bool,
    column: u32,
    row: u32,
    pass: usize,
    rows_written: u32,
}

impl FrameSink<'_> {
    fn is_full(&self) -> bool {
        self.rect.width == 0 || self.rows_written >= self.rect.height
    }

    fn push(&mut self, index: u8) {
        if self.is_full() {
            return;
        }
        if self.transparent != Some(index) {
            let x = self.rect.left + self.column;
            let y = self.rect.top + self.row;
            let color = self.palette[usize::from(index)];
            if let Some(pixel) = self.canvas.pixel_mut(x, y) {
                *pixel = color;
            }
        }
        self.column += 1;
        if self.column == self.rect.width {
            self.column = 0;
            self.rows_written += 1;
            self.advance_row();
        }
    }

    fn advance_row(&mut self) {
        if !self.interlaced {
            self.row += 1;
            return;
        }
        let Some(&(_, step)) = INTERLACE_PASSES.get(self.pass) else {
            return;
        };
        self.row += step;
        while self.row >= self.rect.height {
            self.pass += 1;
            let Some(&(start, _)) = INTERLACE_PASSES.get(self.pass) else {
                return;
            };
            self.row = start;
        }
    }
}

/// LZW string table; prefix links always point to lower codes, so string walks terminate.
struct LzwTable {
    prefix: [u16; LZW_TABLE_SIZE],
    suffix: [u8; LZW_TABLE_SIZE],
    first: [u8; LZW_TABLE_SIZE],
    stack: [u8; LZW_TABLE_SIZE],
}

impl LzwTable {
    fn new(clear_code: u16) -> Self {
        let mut table = Self {
            prefix: [0; LZW_TABLE_SIZE],
            suffix: [0; LZW_TABLE_SIZE],
            first: [0; LZW_TABLE_SIZE],
            stack: [0; LZW_TABLE_SIZE],
        };
        for code in 0..usize::from(clear_code) {
            table.suffix[code] = code as u8;
            table.first[code] = code as u8;
        }
        table
    }

    fn emit(&mut self, code: u16, clear_code: u16, sink: &mut FrameSink<'_>) {
        let mut length = 0;
        let mut current = usize::from(code);
        loop {
            let (Some(slot), Some(&value)) = (self.stack.get_mut(length), self.suffix.get(current))
            else {
                break;
            };
            *slot = value;
            length += 1;
            if current < usize::from(clear_code) {
                break;
            }
            current = self
                .prefix
                .get(current)
                .map_or(0, |&prefix| usize::from(prefix));
        }
        for &value in self.stack[..length].iter().rev() {
            sink.push(value);
        }
    }
}

/// Decodes one frame's LZW stream with code growth to twelve bits and deferred clear; an
/// out-of-sequence code ends the frame early, keeping the pixels already placed.
fn decode_lzw(codes: &mut CodeReader<'_, '_>, root_bits: u8, sink: &mut FrameSink<'_>) {
    let clear_code = 1u16 << root_bits;
    let end_code = clear_code + 1;
    let first_free = clear_code + LZW_RESERVED_CODES;
    let initial_width = u32::from(root_bits) + 1;
    let mut table = LzwTable::new(clear_code);
    let mut next = first_free;
    let mut width = initial_width;
    let mut previous: Option<u16> = None;
    while !sink.is_full() {
        let Some(code) = codes.read_code(width) else {
            break;
        };
        if code == clear_code {
            next = first_free;
            width = initial_width;
            previous = None;
            continue;
        }
        if code == end_code {
            break;
        }
        match previous {
            None if code < clear_code => table.emit(code, clear_code, sink),
            None => break,
            Some(prior) => {
                let first_char = if code < next {
                    table.first[usize::from(code)]
                } else if code == next {
                    table.first[usize::from(prior)]
                } else {
                    break;
                };
                if usize::from(next) < LZW_TABLE_SIZE {
                    let slot = usize::from(next);
                    table.prefix[slot] = prior;
                    table.suffix[slot] = first_char;
                    table.first[slot] = table.first[usize::from(prior)];
                    next += 1;
                    if u32::from(next) == 1 << width && width < LZW_MAX_CODE_BITS {
                        width += 1;
                    }
                }
                table.emit(code, clear_code, sink);
            }
        }
        previous = Some(code);
    }
}

struct GifDecoder {
    screen_width: u16,
    screen_height: u16,
    global_palette: Option<Palette>,
    max_decoded_bytes: usize,
    canvas: Option<Canvas>,
    control: Option<GraphicControl>,
    loop_count: Option<u16>,
    frames: Vec<DecodedFrame>,
}

impl GifDecoder {
    /// Reads blocks until the trailer; unknown introducer bytes are skipped as gdk-pixbuf does.
    fn read_blocks(&mut self, cursor: &mut ByteCursor<'_>) -> Result<(), GifDecodeError> {
        loop {
            let Some(introducer) = cursor.byte() else {
                return Err(GifDecodeError::Truncated);
            };
            match introducer {
                TRAILER => return Ok(()),
                EXTENSION_INTRODUCER => self.read_extension(cursor)?,
                IMAGE_SEPARATOR => self.read_image(cursor)?,
                _ => {}
            }
        }
    }

    fn read_extension(&mut self, cursor: &mut ByteCursor<'_>) -> Result<(), GifDecodeError> {
        let label = cursor.byte().ok_or(GifDecodeError::Truncated)?;
        match label {
            GRAPHIC_CONTROL_LABEL => {
                let Some(block) = cursor.sub_block()? else {
                    return Ok(());
                };
                self.control = Some(GraphicControl::parse(block));
            }
            APPLICATION_LABEL => {
                let Some(identifier) = cursor.sub_block()? else {
                    return Ok(());
                };
                if LOOPING_IDENTIFIERS.contains(&identifier) {
                    while let Some(block) = cursor.sub_block()? {
                        if let [LOOPING_SUB_BLOCK_ID, low, high, ..] = *block {
                            self.loop_count = Some(u16::from_le_bytes([low, high]));
                        }
                    }
                    return Ok(());
                }
            }
            _ => {}
        }
        cursor.skip_sub_blocks()
    }

    fn ensure_canvas(&mut self, rect: FrameRect) -> Result<(), GifDecodeError> {
        if self.canvas.is_some() {
            return Ok(());
        }
        let width = match self.screen_width {
            0 => rect.left + rect.width,
            width => u32::from(width),
        };
        let height = match self.screen_height {
            0 => rect.top + rect.height,
            height => u32::from(height),
        };
        let dimensions = PixelDimensions::new(width, height).map_err(|error| match error {
            GeometryError::DimensionTooLarge => GifDecodeError::DimensionsTooLarge,
            _ => GifDecodeError::InvalidDimensions,
        })?;
        if dimensions.pixel_count() > MAX_SURFACE_PIXELS {
            return Err(GifDecodeError::DimensionsTooLarge);
        }
        let count =
            usize::try_from(dimensions.pixel_count()).map_err(|_| GifDecodeError::SizeOverflow)?;
        let frame_bytes = count
            .checked_mul(RGBA_CHANNEL_COUNT)
            .ok_or(GifDecodeError::SizeOverflow)?;
        if frame_bytes > self.max_decoded_bytes {
            return Err(GifDecodeError::ByteLimit);
        }
        self.canvas = Some(Canvas {
            dimensions,
            width,
            height,
            frame_bytes,
            pixels: vec![RgbaPixel::TRANSPARENT; count],
        });
        Ok(())
    }

    /// Decodes one image onto the canvas, records the composited frame and then applies its
    /// disposal; a frame cut off before all rows were decoded is dropped with Truncated.
    fn read_image(&mut self, cursor: &mut ByteCursor<'_>) -> Result<(), GifDecodeError> {
        let control = self.control.take().unwrap_or_default();
        let descriptor: [u8; IMAGE_DESCRIPTOR_BYTES] =
            cursor.array().ok_or(GifDecodeError::Truncated)?;
        let [
            left_low,
            left_high,
            top_low,
            top_high,
            width_low,
            width_high,
            height_low,
            height_high,
            flags,
        ] = descriptor;
        let rect = FrameRect {
            left: u32::from(u16::from_le_bytes([left_low, left_high])),
            top: u32::from(u16::from_le_bytes([top_low, top_high])),
            width: u32::from(u16::from_le_bytes([width_low, width_high])),
            height: u32::from(u16::from_le_bytes([height_low, height_high])),
        };
        let local_palette = read_palette(cursor, flags)?;
        let palette = local_palette
            .or(self.global_palette)
            .ok_or(GifDecodeError::MissingColorTable)?;
        let root_bits = cursor.byte().ok_or(GifDecodeError::Truncated)?;
        if !(LZW_MIN_ROOT_BITS..=LZW_MAX_ROOT_BITS).contains(&root_bits) {
            return Err(GifDecodeError::InvalidLzwCodeSize(root_bits));
        }
        let disposal = control.disposal(self.frames.is_empty());
        self.ensure_canvas(rect)?;
        let Some(canvas) = self.canvas.as_mut() else {
            return Err(GifDecodeError::InvalidDimensions);
        };
        let snapshot = (disposal == Disposal::Previous).then(|| canvas.pixels.clone());
        let mut sink = FrameSink {
            canvas,
            rect,
            palette: &palette,
            transparent: control.transparent,
            interlaced: flags & INTERLACE_FLAG != 0,
            column: 0,
            row: 0,
            pass: 0,
            rows_written: 0,
        };
        let mut codes = CodeReader {
            cursor,
            block_remaining: 0,
            accumulator: 0,
            bit_count: 0,
            end: BlockEnd::Open,
        };
        decode_lzw(&mut codes, root_bits, &mut sink);
        let complete = sink.is_full();
        let terminated = codes.finish();
        if !terminated && !complete {
            return Err(GifDecodeError::Truncated);
        }
        self.push_frame(control.duration_ns())?;
        if let Some(canvas) = self.canvas.as_mut() {
            match (disposal, snapshot) {
                (Disposal::Background, _) => canvas.clear(rect),
                (Disposal::Previous, Some(previous)) => canvas.pixels = previous,
                _ => {}
            }
        }
        if terminated {
            Ok(())
        } else {
            Err(GifDecodeError::Truncated)
        }
    }

    fn push_frame(&mut self, duration_ns: u64) -> Result<(), GifDecodeError> {
        let Some(canvas) = self.canvas.as_ref() else {
            return Err(GifDecodeError::InvalidDimensions);
        };
        let retained = (self.frames.len() + 1)
            .checked_mul(canvas.frame_bytes)
            .ok_or(GifDecodeError::SizeOverflow)?;
        if retained > self.max_decoded_bytes {
            return Err(GifDecodeError::ByteLimit);
        }
        self.frames.push(DecodedFrame {
            pixels: canvas.pixels.clone(),
            duration_ns,
        });
        Ok(())
    }

    /// Builds the result; only a NETSCAPE/ANIMEXTS loop count of zero (infinite) repeats, while
    /// an absent extension or a finite count plays once and holds the last frame.
    fn finish(self, truncated: bool) -> Result<GifImage, GifDecodeError> {
        let (Some(canvas), false) = (self.canvas, self.frames.is_empty()) else {
            return Err(if truncated {
                GifDecodeError::Truncated
            } else {
                GifDecodeError::NoFrames
            });
        };
        let repeat = self.loop_count == Some(INFINITE_LOOP_COUNT);
        let mut frames = Vec::with_capacity(self.frames.len());
        for frame in self.frames {
            let surface = CpuSurface::from_pixels(canvas.dimensions, frame.pixels)
                .map_err(GifDecodeError::Surface)?;
            frames.push(ImageAnimationFrame {
                pixels: Arc::new(ImagePixels::new(surface, RgbProfile::Srgb)),
                duration_ns: frame.duration_ns,
            });
        }
        let frames = match <[ImageAnimationFrame; 1]>::try_from(frames) {
            Ok([single]) => return Ok(GifImage::Static(single.pixels)),
            Err(frames) => frames,
        };
        let animation =
            ImageAnimation::new(frames, repeat).map_err(|_| GifDecodeError::InvalidAnimation)?;
        Ok(GifImage::Animated(Arc::new(animation)))
    }
}
