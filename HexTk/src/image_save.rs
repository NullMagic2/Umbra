//! Module: hex_toolkit.image_save
//! Purpose: Save ImagePixels as BMP, TIFF and ICO files the way gdk-pixbuf's savers write them.
//! Created: 2026-11-12
//! Architecture: ImageFormat::encode dispatches here for the uncompressed raster savers (PNG and
//! JPEG keep their own codec modules); pixels are converted to sRGB first. Layouts follow the
//! gdk-pixbuf 2.42 io-bmp, io-tiff (libtiff defaults) and io-ico savers.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::PixelDimensions;
use crate::image::ImagePixels;
use crate::surface::RgbaPixel;
use std::fmt;

const BMP_SIGNATURE: &[u8; 2] = b"BM";
const BMP_FILE_HEADER_BYTES: u32 = 14;
const BMP_INFO_HEADER_BYTES: u32 = 40;
const BMP_PLANES: u16 = 1;
const BMP_RGB_BITS: u16 = 24;
const BMP_RGBA_BITS: u16 = 32;
const BMP_COMPRESSION_RGB: u32 = 0;
const BMP_ROW_ALIGNMENT: usize = 4;
/// Resolution, palette size and important-color fields of BITMAPINFOHEADER.
const BMP_INFO_TRAILING_BYTES: usize = 16;
const RGB_BYTES: usize = 3;
const RGBA_BYTES: usize = 4;
const TIFF_LITTLE_ENDIAN: &[u8; 2] = b"II";
const TIFF_MAGIC: u16 = 42;
const TIFF_HEADER_BYTES: u32 = 8;
const TIFF_ENTRY_BYTES: u32 = 12;
const TIFF_COUNT_BYTES: u32 = 2;
const TIFF_NEXT_OFFSET_BYTES: u32 = 4;
const TIFF_TYPE_SHORT: u16 = 3;
const TIFF_TYPE_LONG: u16 = 4;
const TIFF_TAG_IMAGE_WIDTH: u16 = 256;
const TIFF_TAG_IMAGE_LENGTH: u16 = 257;
const TIFF_TAG_BITS_PER_SAMPLE: u16 = 258;
const TIFF_TAG_COMPRESSION: u16 = 259;
const TIFF_TAG_PHOTOMETRIC: u16 = 262;
const TIFF_TAG_STRIP_OFFSETS: u16 = 273;
const TIFF_TAG_SAMPLES_PER_PIXEL: u16 = 277;
const TIFF_TAG_ROWS_PER_STRIP: u16 = 278;
const TIFF_TAG_STRIP_BYTE_COUNTS: u16 = 279;
const TIFF_TAG_PLANAR_CONFIG: u16 = 284;
const TIFF_TAG_EXTRA_SAMPLES: u16 = 338;
const TIFF_COMPRESSION_NONE: u32 = 1;
const TIFF_PHOTOMETRIC_RGB: u32 = 2;
const TIFF_PLANAR_CONTIGUOUS: u32 = 1;
const TIFF_EXTRA_UNASSOCIATED_ALPHA: u32 = 2;
const TIFF_BITS_PER_SAMPLE: u16 = u8::BITS as u16;
const ICO_TYPE_ICON: u16 = 1;
const ICO_IMAGE_COUNT: u16 = 1;
const ICO_MASK_FIRST_BIT: u8 = 0x80;
/// The DIB height of an icon counts its color rows and its mask rows.
const ICO_DIB_ROW_SETS: u32 = 2;
const TIFF_WORD_ALIGNMENT: u32 = 2;
const ICO_DIRECTORY_BYTES: u32 = 6;
const ICO_ENTRY_BYTES: u32 = 16;
/// gdk-pixbuf's ICO saver refuses larger sides; a 256-pixel side is stored as 0.
pub const ICO_MAX_SIDE: u32 = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageSaveError {
    /// The image is too large for the format (ICO sides, 32-bit file offsets).
    TooLarge,
    SizeOverflow,
}

impl fmt::Display for ImageSaveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => formatter.write_str("image is too large for the format"),
            Self::SizeOverflow => formatter.write_str("image file size overflows"),
        }
    }
}

impl std::error::Error for ImageSaveError {}

/// The pixels converted to sRGB, as every saver writes them.
pub fn srgb_pixels(pixels: &ImagePixels) -> Vec<RgbaPixel> {
    let profile = pixels.profile();
    let source = pixels.surface().pixels();
    if profile == RgbProfile::Srgb {
        return source.to_vec();
    }
    source
        .iter()
        .map(|pixel| {
            let converted = ProfiledColor::from_pixel(*pixel, profile);
            converted.convert(RgbProfile::Srgb).color.to_pixel()
        })
        .collect()
}

fn file_size(bytes: usize) -> Result<u32, ImageSaveError> {
    u32::try_from(bytes).map_err(|_| ImageSaveError::TooLarge)
}

fn put16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

// A bottom-up DIB pixel array (BGR or BGRA), rows padded to four bytes.
fn dib_rows(dimensions: PixelDimensions, pixels: &[RgbaPixel], alpha: bool) -> Vec<u8> {
    let width = dimensions.width() as usize;
    let channels = if alpha { RGBA_BYTES } else { RGB_BYTES };
    let stride = (width * channels).next_multiple_of(BMP_ROW_ALIGNMENT);
    let mut out = Vec::with_capacity(stride * dimensions.height() as usize);
    for row in pixels.chunks_exact(width).rev() {
        let start = out.len();
        for pixel in row {
            out.extend_from_slice(&[pixel.blue, pixel.green, pixel.red]);
            if alpha {
                out.push(pixel.alpha);
            }
        }
        out.resize(start + stride, 0);
    }
    out
}

fn put_info_header(out: &mut Vec<u8>, width: u32, height: u32, bits: u16, image_bytes: u32) {
    put32(out, BMP_INFO_HEADER_BYTES);
    put32(out, width);
    put32(out, height);
    put16(out, BMP_PLANES);
    put16(out, bits);
    put32(out, BMP_COMPRESSION_RGB);
    put32(out, image_bytes);
    // Resolution and palette fields stay zero, as gdk-pixbuf writes them.
    out.extend_from_slice(&[0; BMP_INFO_TRAILING_BYTES]);
}

/// gdk-pixbuf's BMP saver: a 24-bit bottom-up BI_RGB bitmap; the alpha channel is dropped.
pub fn encode_bmp(
    dimensions: PixelDimensions,
    pixels: &[RgbaPixel],
) -> Result<Vec<u8>, ImageSaveError> {
    let rows = dib_rows(dimensions, pixels, false);
    let offset = BMP_FILE_HEADER_BYTES + BMP_INFO_HEADER_BYTES;
    let image_bytes = file_size(rows.len())?;
    let total = image_bytes
        .checked_add(offset)
        .ok_or(ImageSaveError::SizeOverflow)?;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(BMP_SIGNATURE);
    put32(&mut out, total);
    put32(&mut out, 0);
    put32(&mut out, offset);
    put_info_header(
        &mut out,
        dimensions.width(),
        dimensions.height(),
        BMP_RGB_BITS,
        image_bytes,
    );
    out.extend_from_slice(&rows);
    Ok(out)
}

/// gdk-pixbuf's ICO saver at its default depth 32: one icon entry whose DIB holds BGRA rows
/// and the AND mask (set where a pixel is fully transparent); sides above 256 are refused.
pub fn encode_ico(
    dimensions: PixelDimensions,
    pixels: &[RgbaPixel],
) -> Result<Vec<u8>, ImageSaveError> {
    let (width, height) = (dimensions.width(), dimensions.height());
    if width > ICO_MAX_SIDE || height > ICO_MAX_SIDE {
        return Err(ImageSaveError::TooLarge);
    }
    let colors = dib_rows(dimensions, pixels, true);
    let mask_stride = (width as usize)
        .div_ceil(u8::BITS as usize)
        .next_multiple_of(BMP_ROW_ALIGNMENT);
    let mut mask = Vec::with_capacity(mask_stride * height as usize);
    for row in pixels.chunks_exact(width as usize).rev() {
        let start = mask.len();
        mask.resize(start + mask_stride, 0);
        for (x, pixel) in row.iter().enumerate() {
            if pixel.alpha == 0 {
                mask[start + x / u8::BITS as usize] |=
                    ICO_MASK_FIRST_BIT >> (x % u8::BITS as usize);
            }
        }
    }
    let image_bytes = file_size(colors.len() + mask.len())?;
    let entry_bytes = image_bytes + BMP_INFO_HEADER_BYTES;
    let directory_side = |side: u32| (side % ICO_MAX_SIDE) as u8;
    let mut out = Vec::new();
    put16(&mut out, 0);
    put16(&mut out, ICO_TYPE_ICON);
    put16(&mut out, ICO_IMAGE_COUNT);
    out.extend_from_slice(&[directory_side(width), directory_side(height), 0, 0]);
    put16(&mut out, BMP_PLANES);
    put16(&mut out, BMP_RGBA_BITS);
    put32(&mut out, entry_bytes);
    put32(&mut out, ICO_DIRECTORY_BYTES + ICO_ENTRY_BYTES);
    let dib_height = height * ICO_DIB_ROW_SETS;
    put_info_header(&mut out, width, dib_height, BMP_RGBA_BITS, image_bytes);
    out.extend_from_slice(&colors);
    out.extend_from_slice(&mask);
    Ok(out)
}

/// gdk-pixbuf's TIFF saver with libtiff defaults: little-endian, uncompressed contiguous RGB
/// (RGBA with unassociated alpha when the pixels have alpha), 8 bits per sample, one strip.
pub fn encode_tiff(
    dimensions: PixelDimensions,
    pixels: &[RgbaPixel],
    alpha: bool,
) -> Result<Vec<u8>, ImageSaveError> {
    let samples: u16 = if alpha {
        RGBA_BYTES as u16
    } else {
        RGB_BYTES as u16
    };
    let mut strip = Vec::with_capacity(pixels.len() * usize::from(samples));
    for pixel in pixels {
        strip.extend_from_slice(&[pixel.red, pixel.green, pixel.blue]);
        if alpha {
            strip.push(pixel.alpha);
        }
    }
    let strip_bytes = file_size(strip.len())?;
    let bits_offset = TIFF_HEADER_BYTES
        .checked_add(strip_bytes)
        .map(|end| end.next_multiple_of(TIFF_WORD_ALIGNMENT))
        .ok_or(ImageSaveError::SizeOverflow)?;
    let bits_bytes = u32::from(samples) * TIFF_COUNT_BYTES;
    let directory_offset = bits_offset
        .checked_add(bits_bytes)
        .ok_or(ImageSaveError::SizeOverflow)?;
    let mut entries: Vec<(u16, u16, u32, u32)> = vec![
        (TIFF_TAG_IMAGE_WIDTH, TIFF_TYPE_LONG, 1, dimensions.width()),
        (
            TIFF_TAG_IMAGE_LENGTH,
            TIFF_TYPE_LONG,
            1,
            dimensions.height(),
        ),
        (
            TIFF_TAG_BITS_PER_SAMPLE,
            TIFF_TYPE_SHORT,
            u32::from(samples),
            bits_offset,
        ),
        (
            TIFF_TAG_COMPRESSION,
            TIFF_TYPE_SHORT,
            1,
            TIFF_COMPRESSION_NONE,
        ),
        (
            TIFF_TAG_PHOTOMETRIC,
            TIFF_TYPE_SHORT,
            1,
            TIFF_PHOTOMETRIC_RGB,
        ),
        (TIFF_TAG_STRIP_OFFSETS, TIFF_TYPE_LONG, 1, TIFF_HEADER_BYTES),
        (
            TIFF_TAG_SAMPLES_PER_PIXEL,
            TIFF_TYPE_SHORT,
            1,
            u32::from(samples),
        ),
        (
            TIFF_TAG_ROWS_PER_STRIP,
            TIFF_TYPE_LONG,
            1,
            dimensions.height(),
        ),
        (TIFF_TAG_STRIP_BYTE_COUNTS, TIFF_TYPE_LONG, 1, strip_bytes),
        (
            TIFF_TAG_PLANAR_CONFIG,
            TIFF_TYPE_SHORT,
            1,
            TIFF_PLANAR_CONTIGUOUS,
        ),
    ];
    if alpha {
        entries.push((
            TIFF_TAG_EXTRA_SAMPLES,
            TIFF_TYPE_SHORT,
            1,
            TIFF_EXTRA_UNASSOCIATED_ALPHA,
        ));
    }
    let directory_bytes =
        TIFF_COUNT_BYTES + TIFF_ENTRY_BYTES * entries.len() as u32 + TIFF_NEXT_OFFSET_BYTES;
    let total = directory_offset
        .checked_add(directory_bytes)
        .ok_or(ImageSaveError::SizeOverflow)?;
    let mut out = Vec::with_capacity(total as usize);
    out.extend_from_slice(TIFF_LITTLE_ENDIAN);
    put16(&mut out, TIFF_MAGIC);
    put32(&mut out, directory_offset);
    out.extend_from_slice(&strip);
    out.resize(bits_offset as usize, 0);
    for _ in 0..samples {
        put16(&mut out, TIFF_BITS_PER_SAMPLE);
    }
    put16(&mut out, entries.len() as u16);
    for (tag, kind, count, value) in entries {
        put16(&mut out, tag);
        put16(&mut out, kind);
        put32(&mut out, count);
        // A single SHORT sits left-justified in the value field.
        if kind == TIFF_TYPE_SHORT && count == 1 {
            put16(&mut out, value as u16);
            put16(&mut out, 0);
        } else {
            put32(&mut out, value);
        }
    }
    put32(&mut out, 0);
    Ok(out)
}
