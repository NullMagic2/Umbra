//! Module: hex_toolkit.surface
//! Purpose: Own bounded CPU pixel storage and clipped integer compositing.
//! Created: 2026-10-05
//! Architecture: Owns bounded CPU storage and clipped straight-RGBA raster operations.
//! Color management and native presentation belong to callers.
//! Alpha masks own initialized rows, including padding, and source-ordered byte
//! box blurs. Blur geometry follows GTK3.24.52 gtkcairoblur.c, copyright 2014
//! Red Hat, Jasper St. Pierre and Owen Taylor, LGPL-2.0-or-later.

use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use std::error::Error;
use std::fmt;

/// Maximum pixels owned by one CPU surface, corresponding to 64 MiB of RGBA.
pub const MAX_SURFACE_PIXELS: u64 = 16_777_216;
/// Maximum value of an eight-bit color or alpha channel.
pub const MAX_COLOR_CHANNEL: u32 = u8::MAX as u32;
/// Number of eight-bit channels in a stored RGBA pixel.
pub const RGBA_CHANNEL_COUNT: usize = 4;
pub const ALPHA_MASK_ROW_ALIGNMENT: usize = 4;
const ALPHA_BLUR_PASSES: usize = 3;
const ALPHA_BLUR_GAUSSIAN_DIVISOR: f64 = 4.0;
const ALPHA_BLUR_KERNEL_RADIUS_FACTOR: f64 = 1.5;
const ALPHA_BLUR_ROUNDING_OFFSET: f64 = 0.5;

/// Straight RGBA in an unspecified encoding; compositing performs no gamma correction.
/// Rust layout supplies no external framebuffer ABI.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RgbaPixel {
    pub red: u8,
    pub green: u8,
    pub blue: u8,
    /// Opacity: zero is transparent and 255 is opaque.
    pub alpha: u8,
}

impl RgbaPixel {
    pub const TRANSPARENT: Self = Self::new(0, 0, 0, 0);
    pub const BLACK: Self = Self::new(0, 0, 0, u8::MAX);
    pub const WHITE: Self = Self::new(u8::MAX, u8::MAX, u8::MAX, u8::MAX);

    pub const fn new(red: u8, green: u8, blue: u8, alpha: u8) -> Self {
        Self {
            red,
            green,
            blue,
            alpha,
        }
    }

    // Reduce contiguous words, then inspect alpha once. Loading only the
    // fourth byte makes the vectorizer gather and shuffle every channel.
    #[inline]
    pub(crate) fn all_opaque(pixels: &[Self]) -> bool {
        let channels = pixels.iter().fold(u32::MAX, |bits, p| {
            bits & u32::from_ne_bytes([p.red, p.green, p.blue, p.alpha])
        });
        channels.to_ne_bytes()[RGBA_CHANNEL_COUNT - 1] == u8::MAX
    }

    /// Composite this source over a destination with nearest-integer rounding; transparent sources
    /// keep the destination, opaque sources replace it. Intermediate products fit within u32.
    #[inline]
    pub fn source_over(self, destination: Self) -> Self {
        if self.alpha == 0 {
            return destination;
        }
        if self.alpha == u8::MAX {
            return self;
        }
        let source_alpha = u32::from(self.alpha);
        let destination_weight = u32::from(destination.alpha) * (MAX_COLOR_CHANNEL - source_alpha);
        let source_weight = source_alpha * MAX_COLOR_CHANNEL;
        let combined_weight = source_weight + destination_weight;
        let channel = |source: u8, target: u8| {
            let numerator =
                u32::from(source) * source_weight + u32::from(target) * destination_weight;
            ((numerator + combined_weight / 2) / combined_weight) as u8
        };
        Self::new(
            channel(self.red, destination.red),
            channel(self.green, destination.green),
            channel(self.blue, destination.blue),
            ((combined_weight + MAX_COLOR_CHANNEL / 2) / MAX_COLOR_CHANNEL) as u8,
        )
    }
}

/// A failed surface creation, pixel access or blit operation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SurfaceError {
    PixelLimitExceeded,
    AllocationSizeOverflow,
    InvalidPixelCount,
    OutOfBounds,
    Geometry(GeometryError),
}

impl fmt::Display for SurfaceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PixelLimitExceeded => {
                formatter.write_str("surface exceeds the pixel allocation limit")
            }
            Self::AllocationSizeOverflow => {
                formatter.write_str("surface allocation size exceeds the host range")
            }
            Self::InvalidPixelCount => {
                formatter.write_str("pixel storage does not match surface dimensions")
            }
            Self::OutOfBounds => formatter.write_str("pixel coordinates are outside the surface"),
            Self::Geometry(error) => error.fmt(formatter),
        }
    }
}

impl Error for SurfaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

impl From<GeometryError> for SurfaceError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

#[derive(Debug)]
pub enum AlphaMaskError {
    InvalidStorage,
    InvalidRadius,
    Surface(SurfaceError),
}

impl fmt::Display for AlphaMaskError {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "alpha mask: {self:?}")
    }
}

impl Error for AlphaMaskError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Surface(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AlphaBlurAxes {
    None,
    Horizontal,
    Vertical,
    #[default]
    Both,
}

#[derive(Clone, Copy, Debug)]
struct AlphaBlurPass {
    width: u32,
    offset: u32,
}

/// Static byte-filter plan: radius truncates before choosing widths, padding uses the fractional
/// radius; even widths use opposite shifts. Truncated radius at or below one is a no-op.
#[derive(Clone, Copy, Debug)]
pub struct AlphaBlurKernel {
    passes: [AlphaBlurPass; ALPHA_BLUR_PASSES],
    padding: u32,
}

impl AlphaBlurKernel {
    pub fn new(radius: f64) -> Result<Self, AlphaMaskError> {
        if !radius.is_finite() || radius < 0.0 {
            return Err(AlphaMaskError::InvalidRadius);
        }
        let factor =
            ALPHA_BLUR_PASSES as f64 * std::f64::consts::TAU.sqrt() / ALPHA_BLUR_GAUSSIAN_DIVISOR;
        let integer_radius = radius.trunc() as u32;
        let width = if integer_radius <= 1 {
            1
        } else {
            (factor * f64::from(integer_radius)).trunc() as u32
        };
        let centered = AlphaBlurPass {
            width,
            offset: width / 2,
        };
        let passes = if width % 2 == 0 {
            [
                AlphaBlurPass {
                    width,
                    offset: (width - 1) / 2,
                },
                AlphaBlurPass {
                    width,
                    offset: (width + 1) / 2,
                },
                AlphaBlurPass {
                    width: width + 1,
                    offset: width / 2,
                },
            ]
        } else {
            [centered; ALPHA_BLUR_PASSES]
        };
        let padding = (radius * factor * ALPHA_BLUR_KERNEL_RADIUS_FACTOR
            + ALPHA_BLUR_ROUNDING_OFFSET)
            .floor() as u32;
        Ok(Self { passes, padding })
    }

    pub const fn padding(self) -> u32 {
        self.padding
    }

    pub const fn is_noop(self) -> bool {
        self.passes[0].width == 1
    }
}

/// Owned eight-bit alpha with explicit stride; filtering includes padding bytes (legacy A8) and
/// returns new storage, never partially changing input. Out-of-row taps are transparent.
#[derive(Debug)]
pub struct AlphaMask {
    dimensions: PixelDimensions,
    stride: usize,
    bytes: Vec<u8>,
}

impl AlphaMask {
    pub fn from_bytes(
        dimensions: PixelDimensions,
        stride: usize,
        bytes: Vec<u8>,
    ) -> Result<Self, AlphaMaskError> {
        let width = dimensions.width() as usize;
        let length = stride.checked_mul(dimensions.height() as usize);
        if stride < width || length != Some(bytes.len()) {
            return Err(AlphaMaskError::InvalidStorage);
        }
        Ok(Self {
            dimensions,
            stride,
            bytes,
        })
    }

    pub fn from_surface(surface: &CpuSurface) -> Self {
        let dimensions = surface.dimensions();
        let width = dimensions.width() as usize;
        let stride = width.div_ceil(ALPHA_MASK_ROW_ALIGNMENT) * ALPHA_MASK_ROW_ALIGNMENT;
        let mut bytes = vec![0; stride * dimensions.height() as usize];
        if width > 0 {
            for (source, row) in surface
                .pixels()
                .chunks_exact(width)
                .zip(bytes.chunks_exact_mut(stride))
            {
                for (pixel, alpha) in source.iter().zip(row.iter_mut()) {
                    *alpha = pixel.alpha;
                }
            }
        }
        Self {
            dimensions,
            stride,
            bytes,
        }
    }

    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub const fn stride(&self) -> usize {
        self.stride
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    pub fn row(&self, y: u32) -> Option<&[u8]> {
        if y >= self.dimensions.height() {
            return None;
        }
        let start = y as usize * self.stride;
        Some(&self.bytes[start..start + self.dimensions.width() as usize])
    }

    pub fn blurred(&self, kernel: AlphaBlurKernel, axes: AlphaBlurAxes) -> Self {
        let horizontal =
            matches!(axes, AlphaBlurAxes::Horizontal | AlphaBlurAxes::Both) && !kernel.is_noop();
        let vertical =
            matches!(axes, AlphaBlurAxes::Vertical | AlphaBlurAxes::Both) && !kernel.is_noop();
        let height = self.dimensions.height() as usize;
        let mut bytes = self.bytes.clone();
        if horizontal || vertical {
            let mut scratch = vec![0; bytes.len()];
            if vertical {
                alpha_transpose(&mut scratch, &bytes, self.stride, height);
                alpha_blur_rows(&mut scratch, &mut bytes, height, kernel);
                alpha_transpose(&mut bytes, &scratch, height, self.stride);
            }
            if horizontal {
                alpha_blur_rows(&mut bytes, &mut scratch, self.stride, kernel);
            }
        }
        Self {
            dimensions: self.dimensions,
            stride: self.stride,
            bytes,
        }
    }

    /// Tint in the caller's existing byte encoding. RGB is retained independently
    /// of alpha; only the mask and supplied color alpha are multiplied here.
    pub fn colored(&self, color: RgbaPixel) -> Result<CpuSurface, AlphaMaskError> {
        let pixels = (0..self.dimensions.height())
            .flat_map(|y| self.row(y).unwrap_or_default())
            .map(|alpha| {
                let alpha = (u32::from(*alpha) * u32::from(color.alpha) + MAX_COLOR_CHANNEL / 2)
                    / MAX_COLOR_CHANNEL;
                RgbaPixel::new(color.red, color.green, color.blue, alpha as u8)
            })
            .collect();
        CpuSurface::from_pixels(self.dimensions, pixels).map_err(AlphaMaskError::Surface)
    }
}

fn alpha_transpose(destination: &mut [u8], source: &[u8], width: usize, height: usize) {
    for x in 0..width {
        for y in 0..height {
            destination[x * height + y] = source[y * width + x];
        }
    }
}

fn alpha_blur_rows(bytes: &mut [u8], scratch: &mut [u8], span: usize, kernel: AlphaBlurKernel) {
    for row in bytes.chunks_exact_mut(span) {
        for pass in kernel.passes {
            let width = pass.width as usize;
            let offset = pass.offset as usize;
            let mut sum: u64 = row[..span.min(offset + 1)]
                .iter()
                .map(|value| u64::from(*value))
                .sum();
            for x in 0..span {
                if x != 0 {
                    let entering = x + offset;
                    if entering < span {
                        sum += u64::from(row[entering]);
                    }
                    if entering >= width {
                        sum -= u64::from(row[entering - width]);
                    }
                }
                scratch[x] = ((sum + u64::from(pass.width / 2)) / u64::from(pass.width)) as u8;
            }
            row.copy_from_slice(&scratch[..span]);
        }
    }
}

/// Owned row-major pixels bounded by MAX_SURFACE_PIXELS; operations preserve dimensions/length.
#[derive(Clone, Debug)]
pub struct CpuSurface {
    dimensions: PixelDimensions,
    pixels: Vec<RgbaPixel>,
}

impl CpuSurface {
    /// Adopt completed Rust readback pixels without initializing a second frame.
    pub(crate) fn from_pixels(
        dimensions: PixelDimensions,
        pixels: Vec<RgbaPixel>,
    ) -> Result<Self, SurfaceError> {
        let count = surface_pixel_count(dimensions)?;
        if pixels.len() != count {
            return Err(SurfaceError::InvalidPixelCount);
        }
        Ok(Self { dimensions, pixels })
    }

    pub fn new(dimensions: PixelDimensions, initial: RgbaPixel) -> Result<Self, SurfaceError> {
        let count = surface_pixel_count(dimensions)?;
        Ok(Self {
            dimensions,
            pixels: vec![initial; count],
        })
    }

    pub const fn dimensions(&self) -> PixelDimensions {
        self.dimensions
    }

    pub fn pixels(&self) -> &[RgbaPixel] {
        &self.pixels
    }

    // Move the picture by whole rows; the rows left behind keep stale pixels.
    pub(crate) fn shift_rows(&mut self, rows: u32, up: bool) {
        let count = (rows as usize * self.dimensions.width() as usize).min(self.pixels.len());
        let kept = self.pixels.len() - count;
        if up {
            self.pixels.copy_within(count.., 0);
        } else {
            self.pixels.copy_within(..kept, count);
        }
    }

    // Replace whole rows starting at first with a strip of the same width.
    pub(crate) fn replace_rows(&mut self, strip: &Self, first: u32) {
        debug_assert_eq!(self.dimensions.width(), strip.dimensions.width());
        let start = (first as usize * self.dimensions.width() as usize).min(self.pixels.len());
        let count = strip.pixels.len().min(self.pixels.len() - start);
        self.pixels[start..start + count].copy_from_slice(&strip.pixels[..count]);
    }

    /// Read an in-bounds pixel; coordinates outside either dimension return None.
    pub fn pixel(&self, x: u32, y: u32) -> Option<RgbaPixel> {
        self.index(x, y).map(|index| self.pixels[index])
    }

    /// Replace one pixel. Invalid coordinates leave every stored pixel intact.
    pub fn set_pixel(&mut self, x: u32, y: u32, pixel: RgbaPixel) -> Result<(), SurfaceError> {
        let index = self.index(x, y).ok_or(SurfaceError::OutOfBounds)?;
        self.pixels[index] = pixel;
        Ok(())
    }

    /// Replace pixels inside the intersection with the surface bounds. Return
    /// the number of affected pixels. Transparent fill colors also replace.
    pub fn fill_rect(&mut self, rectangle: PixelRect, pixel: RgbaPixel) -> usize {
        self.paint_rect(rectangle, |_: RgbaPixel| pixel)
    }

    /// Composite a single coverage sample without building a rectangle.
    /// One clipped run of a row for callers that composite many adjacent pixels.
    pub(crate) fn row_mut(&mut self, x: u32, y: u32, width: usize) -> Option<&mut [RgbaPixel]> {
        if y >= self.dimensions.height() || x as usize + width > self.dimensions.width() as usize {
            return None;
        }
        let start = self.row_index(x, y);
        self.pixels.get_mut(start..start + width)
    }

    /// Source-over composite inside the clipped rectangle and return its area.
    pub fn composite_rect(&mut self, rectangle: PixelRect, source: RgbaPixel) -> usize {
        if source.alpha == u8::MAX {
            return self.fill_rect(rectangle, source);
        }
        self.paint_rect(rectangle, |destination| source.source_over(destination))
    }

    /// Composite with clipping on both surfaces, keeping the origin mapping; returns visited
    /// pixels, and overflow leaves storage unchanged. Empty intersection returns zero; no aliasing.
    pub fn blit(
        &mut self,
        source: &Self,
        source_rectangle: PixelRect,
        destination_x: i64,
        destination_y: i64,
    ) -> Result<usize, SurfaceError> {
        self.blit_with_opacity(source, source_rectangle, destination_x, destination_y, 1.0)
    }

    pub(crate) fn blit_with_opacity(
        &mut self,
        source: &Self,
        source_rectangle: PixelRect,
        destination_x: i64,
        destination_y: i64,
        opacity: f64,
    ) -> Result<usize, SurfaceError> {
        let Some(source_clip) = source_rectangle.intersection(source.dimensions.bounds()) else {
            return Ok(0);
        };
        let offset_x = source_clip
            .x()
            .checked_sub(source_rectangle.x())
            .ok_or(GeometryError::CoordinateOverflow)?;
        let offset_y = source_clip
            .y()
            .checked_sub(source_rectangle.y())
            .ok_or(GeometryError::CoordinateOverflow)?;
        let target_x = destination_x
            .checked_add(offset_x)
            .ok_or(GeometryError::CoordinateOverflow)?;
        let target_y = destination_y
            .checked_add(offset_y)
            .ok_or(GeometryError::CoordinateOverflow)?;
        let target = PixelRect::new(
            target_x,
            target_y,
            source_clip.width(),
            source_clip.height(),
        )?;
        let Some(target_clip) = target.intersection(self.dimensions.bounds()) else {
            return Ok(0);
        };
        let source_x = source_clip.x() + (target_clip.x() - target.x());
        let source_y = source_clip.y() + (target_clip.y() - target.y());
        // Both coordinate ranges lie within validated nonnegative surface bounds.
        let width = target_clip.width() as usize;
        for row in 0..target_clip.height() {
            let input = source.row_index(source_x as u32, source_y as u32 + row);
            let output = self.row_index(target_clip.x() as u32, target_clip.y() as u32 + row);
            let source = &source.pixels[input..input + width];
            let target = &mut self.pixels[output..output + width];
            if opacity == 1.0 {
                if RgbaPixel::all_opaque(source) {
                    target.copy_from_slice(source);
                    continue;
                }
                // Rounded controls have long opaque interiors and transparent
                // margins. Composite only blocks containing mixed coverage.
                const BLOCK_PIXELS: usize = 32;
                for (src, dst) in source
                    .chunks(BLOCK_PIXELS)
                    .zip(target.chunks_mut(BLOCK_PIXELS))
                {
                    if RgbaPixel::all_opaque(src) {
                        dst.copy_from_slice(src);
                    } else if src.iter().fold(0, |alpha, pixel| alpha | pixel.alpha) != 0 {
                        for (pixel, destination) in src.iter().zip(dst) {
                            *destination = pixel.source_over(*destination);
                        }
                    }
                }
            } else {
                for (mut pixel, destination) in source.iter().copied().zip(target) {
                    pixel.alpha = (f64::from(pixel.alpha) * opacity).round() as u8;
                    *destination = pixel.source_over(*destination);
                }
            }
        }
        Ok(target_clip.width() as usize * target_clip.height() as usize)
    }

    /// Copy into a device rectangle, preserving alpha. The caller clips both surfaces.
    pub(crate) fn copy_rect_from(
        &mut self,
        source: &Self,
        origin: (u32, u32),
        rectangle: PixelRect,
    ) {
        let width = rectangle.width() as usize;
        for (row, y) in (rectangle.y()..rectangle.bottom()).enumerate() {
            let input = source.row_index(origin.0, origin.1 + row as u32);
            let output = self.row_index(rectangle.x() as u32, y as u32);
            self.pixels[output..output + width]
                .copy_from_slice(&source.pixels[input..input + width]);
        }
    }

    fn index(&self, x: u32, y: u32) -> Option<usize> {
        if x >= self.dimensions.width() || y >= self.dimensions.height() {
            return None;
        }
        Some(self.row_index(x, y))
    }

    fn row_index(&self, x: u32, y: u32) -> usize {
        y as usize * self.dimensions.width() as usize + x as usize
    }

    fn paint_rect(
        &mut self,
        rectangle: PixelRect,
        operation: impl Fn(RgbaPixel) -> RgbaPixel,
    ) -> usize {
        let Some(clipped) = rectangle.intersection(self.dimensions.bounds()) else {
            return 0;
        };
        for row in clipped.y()..clipped.bottom() {
            let start = self.row_index(clipped.x() as u32, row as u32);
            let end = start + clipped.width() as usize;
            for pixel in &mut self.pixels[start..end] {
                *pixel = operation(*pixel);
            }
        }
        clipped.width() as usize * clipped.height() as usize
    }
}

fn surface_pixel_count(dimensions: PixelDimensions) -> Result<usize, SurfaceError> {
    let count = dimensions.pixel_count();
    if count > MAX_SURFACE_PIXELS {
        return Err(SurfaceError::PixelLimitExceeded);
    }
    usize::try_from(count).map_err(|_| SurfaceError::AllocationSizeOverflow)
}
