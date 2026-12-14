//! Module: hex_toolkit.x11.pixel
//! Purpose: Validate bounded TrueColor/ARGB ZPixmap uploads and native readbacks.
//! Created: 2026-10-05
//! Architecture: The parent owns sockets/resources; this module owns format and
//! tile planning plus safe byte encoding/decoding. No image ABI or C code is used.
//! Wire layout follows the X.Org X11 core PutImage/GetImage specification:
//! https://xorg.freedesktop.org/archive/X11R7.7/doc/xproto/x11protocol.html

#![deny(unsafe_code)]

use super::{
    X11Error, X11GeometryObservation, X11PeerWindow, X11PixmapFormat, X11ReportFailure, X11Request,
    X11Screen, X11Setup, X11Visual, X11WindowAttributes, X11WindowGeometry,
};
use crate::geometry::PixelDimensions;
use crate::surface::{CpuSurface, RgbaPixel, SurfaceError};

/// Maximum scratch/request bytes for one image tile, including protocol padding.
pub const MAX_X11_IMAGE_REQUEST_BYTES: usize = 262_140;
pub const MAX_X11_IMAGE_READBACK_BYTES: usize = super::MAX_X11_EXPLICIT_REPLY_BYTES;

const PUT_IMAGE_BYTES: usize = 24;
const OPCODE_PUT_IMAGE: u8 = 72;
const OPCODE_GET_IMAGE: u8 = 73;
const GET_IMAGE_BYTES: usize = 20;
const GET_IMAGE_DEPTH_OFFSET: usize = 1;
const GET_IMAGE_VISUAL_RANGE: std::ops::Range<usize> = 8..12;
const Z_PIXMAP: u8 = 2;
const TRUE_COLOR: u8 = 4;
const DIRECT_COLOR: u8 = 5;
const BYTE_BITS: u8 = 8;
const WORD_BYTES: usize = 4;
const MAX_CHANNEL: u64 = u8::MAX as u64;

/// Requested physical destination origin. The whole frame must fit signed core
/// coordinates; the server independently clips against actual window geometry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct X11ImagePosition {
    /// Horizontal physical coordinate within the destination window.
    pub x: i16,
    /// Vertical physical coordinate within the destination window.
    pub y: i16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Channel {
    mask: u32,
    shift: u32,
    maximum: u64,
}

impl Channel {
    fn new(mask: u32) -> Result<Self, X11Error> {
        if mask == 0 {
            return Err(X11Error::Unsupported("empty TrueColor channel mask"));
        }
        let shift = mask.trailing_zeros();
        let normalized = mask >> shift;
        if normalized & normalized.wrapping_add(1) != 0 {
            return Err(X11Error::Unsupported(
                "noncontiguous TrueColor channel mask",
            ));
        }
        Ok(Self {
            mask,
            shift,
            maximum: u64::from(normalized),
        })
    }

    fn encode(self, value: u8) -> u32 {
        // Eight-bit input times a thirty-two-bit mask fits u64. Round to nearest.
        ((((u64::from(value) * self.maximum + MAX_CHANNEL / 2) / MAX_CHANNEL) as u32) << self.shift)
            & self.mask
    }

    fn decode(self, pixel: u32) -> u8 {
        let value = u64::from((pixel & self.mask) >> self.shift);
        ((value * MAX_CHANNEL + self.maximum / 2) / self.maximum) as u8
    }
}

// Disjoint contiguous red/green/blue masks within the visual depth, plus that depth mask.
fn true_color_channels(visual: X11Visual) -> Result<([Channel; 3], u32), X11Error> {
    if visual.depth == 0 || visual.depth > u32::BITS as u8 {
        return Err(X11Error::Unsupported("visual depth"));
    }
    let [red, green, blue] =
        [visual.red_mask, visual.green_mask, visual.blue_mask].map(Channel::new);
    let channels = [red?, green?, blue?];
    let depth_mask = ((1u64 << visual.depth) - 1) as u32;
    let [r, g, b] = channels.map(|channel| channel.mask);
    if r & g != 0 || r & b != 0 || g & b != 0 || (r | g | b) & !depth_mask != 0 {
        return Err(X11Error::Unsupported("overlapping TrueColor masks"));
    }
    Ok((channels, depth_mask))
}

// Background attributes follow GTK's truncation and set spare depth bits to
// opaque. Image upload encoding retains its separate nearest-integer rule.
pub(super) fn background_pixel(
    visual: X11Visual,
    color: crate::color::GdkRgba,
) -> Result<u32, X11Error> {
    if !matches!(visual.class, TRUE_COLOR | DIRECT_COLOR) {
        return Err(X11Error::Unsupported("background visual colormap"));
    }
    if color.alpha != 1.0
        || [color.red, color.green, color.blue]
            .into_iter()
            .any(|channel| !channel.is_finite() || !(0.0..=1.0).contains(&channel))
    {
        return Err(X11Error::Invalid("opaque background color"));
    }
    let ([red, green, blue], depth_mask) = true_color_channels(visual)?;
    let channels = red.mask | green.mask | blue.mask;
    let encode = |channel: Channel, value: f64| {
        (((value * channel.maximum as f64).trunc() as u32) << channel.shift) & channel.mask
    };
    Ok((depth_mask & !channels)
        | encode(red, color.red)
        | encode(green, color.green)
        | encode(blue, color.blue))
}

/// Destination-qualified TrueColor pixels: depth-32 ARGB8888 is premultiplied, opaque formats
/// keep zero padding. CpuSurface stays straight RGBA, rounded to nearest at this wire boundary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11ImageFormat {
    visual: X11Visual,
    pixmap: X11PixmapFormat,
    little_endian: bool,
    red: Channel,
    green: Channel,
    blue: Channel,
    alpha: Option<Channel>,
}

impl X11ImageFormat {
    pub(super) fn select(setup: &X11Setup, screen: X11Screen) -> Result<Self, X11Error> {
        Self::select_visual(setup, screen.visual)
    }

    pub(super) fn select_visual(setup: &X11Setup, visual: X11Visual) -> Result<Self, X11Error> {
        if visual.class != TRUE_COLOR {
            return Err(X11Error::Unsupported("image upload requires TrueColor"));
        }
        let mut formats = setup
            .formats
            .iter()
            .filter(|format| format.depth == visual.depth);
        let pixmap = *formats
            .next()
            .ok_or(X11Error::Unsupported("visual depth has no pixmap format"))?;
        if formats.next().is_some() {
            return Err(X11Error::Unsupported("ambiguous visual pixmap format"));
        }
        if !matches!(pixmap.bits_per_pixel, 8 | 16 | 24 | 32) {
            return Err(X11Error::Unsupported("non-byte-addressable ZPixmap"));
        }
        if !matches!(pixmap.scanline_pad, 8 | 16 | 32) {
            return Err(X11Error::Unsupported("ZPixmap scanline alignment"));
        }
        if pixmap.bits_per_pixel < visual.depth {
            return Err(X11Error::Invalid(
                "ZPixmap storage narrower than visual depth",
            ));
        }
        let ([red, green, blue], depth_mask) = true_color_channels(visual)?;
        let channels = red.mask | green.mask | blue.mask;
        let alpha = if visual.is_rgba_8888() {
            Some(Channel::new(depth_mask & !channels)?)
        } else {
            None
        };
        if channels | alpha.map_or(0, |channel| channel.mask) != depth_mask {
            return Err(X11Error::Unsupported("incomplete TrueColor masks"));
        }
        Ok(Self {
            visual,
            pixmap,
            little_endian: setup.image_little_endian,
            red,
            green,
            blue,
            alpha,
        })
    }

    /// Destination visual including validated masks and depth.
    pub const fn visual(self) -> X11Visual {
        self.visual
    }

    pub const fn has_alpha(self) -> bool {
        self.alpha.is_some()
    }

    fn stride(self, width: u32) -> usize {
        let bytes = width as usize * usize::from(self.pixmap.bits_per_pixel / BYTE_BITS);
        let alignment = usize::from(self.pixmap.scanline_pad / BYTE_BITS);
        bytes.div_ceil(alignment) * alignment
    }

    fn pixel(self, pixel: RgbaPixel) -> u32 {
        let channel = |value: u8| {
            if self.alpha.is_some() {
                ((u64::from(value) * u64::from(pixel.alpha) + MAX_CHANNEL / 2) / MAX_CHANNEL) as u8
            } else {
                value
            }
        };
        self.red.encode(channel(pixel.red))
            | self.green.encode(channel(pixel.green))
            | self.blue.encode(channel(pixel.blue))
            | self.alpha.map_or(0, |alpha| alpha.encode(pixel.alpha))
    }

    pub(super) fn readback_bytes(self, width: u16, height: u16) -> Result<usize, X11Error> {
        if width == 0 || height == 0 {
            return Err(X11Error::Invalid("zero image readback dimension"));
        }
        let padded =
            (self.stride(u32::from(width)) * usize::from(height)).next_multiple_of(WORD_BYTES);
        if padded > MAX_X11_IMAGE_READBACK_BYTES {
            return Err(X11Error::Limit("image readback reply"));
        }
        Ok(padded)
    }

    pub(super) fn decode_readback(
        self,
        width: u16,
        height: u16,
        bytes: &[u8],
    ) -> Result<CpuSurface, X11ImageReadbackError> {
        if bytes.len() != self.readback_bytes(width, height)? {
            return Err(X11Error::Invalid("image readback data length").into());
        }
        let dimensions = PixelDimensions::new(u32::from(width), u32::from(height))
            .map_err(SurfaceError::Geometry)?;
        let mut surface = CpuSurface::new(dimensions, RgbaPixel::BLACK)?;
        let pixel_bytes = usize::from(self.pixmap.bits_per_pixel / BYTE_BITS);
        let stride = self.stride(u32::from(width));
        for row in 0..usize::from(height) {
            for column in 0..usize::from(width) {
                let start = row * stride + column * pixel_bytes;
                let sample = &bytes[start..start + pixel_bytes];
                let mut storage = [0_u8; std::mem::size_of::<u32>()];
                let pixel = if self.little_endian {
                    storage[..pixel_bytes].copy_from_slice(sample);
                    u32::from_le_bytes(storage)
                } else {
                    let offset = storage.len() - pixel_bytes;
                    storage[offset..].copy_from_slice(sample);
                    u32::from_be_bytes(storage)
                };
                let alpha = self.alpha.map_or(u8::MAX, |channel| channel.decode(pixel));
                let channel = |value: u8| {
                    if self.alpha.is_none() {
                        value
                    } else if alpha == 0 {
                        0
                    } else {
                        ((u64::from(value) * MAX_CHANNEL + u64::from(alpha) / 2) / u64::from(alpha))
                            .min(MAX_CHANNEL) as u8
                    }
                };
                surface.set_pixel(
                    column as u32,
                    row as u32,
                    RgbaPixel::new(
                        channel(self.red.decode(pixel)),
                        channel(self.green.decode(pixel)),
                        channel(self.blue.decode(pixel)),
                        alpha,
                    ),
                )?;
            }
        }
        Ok(surface)
    }

    pub(super) fn decode_reply(
        self,
        width: u16,
        height: u16,
        reply: &super::X11Reply,
    ) -> Result<CpuSurface, X11ImageReadbackError> {
        let visual = u32::from_le_bytes(
            reply.header[GET_IMAGE_VISUAL_RANGE]
                .try_into()
                .expect("fixed image visual range"),
        );
        if reply.header[GET_IMAGE_DEPTH_OFFSET] != self.visual.depth || visual != self.visual.id {
            return Err(X11Error::Unsupported(
                "image readback requires matching destination visual",
            )
            .into());
        }
        self.decode_readback(width, height, &reply.additional)
    }
}

pub(super) fn readback_request(window: X11PeerWindow, rectangle: X11WindowGeometry) -> Vec<u8> {
    let mut bytes = super::request(OPCODE_GET_IMAGE, Z_PIXMAP, GET_IMAGE_BYTES);
    super::put_u32(&mut bytes, window.id());
    for value in [
        rectangle.x as u16,
        rectangle.y as u16,
        rectangle.width,
        rectangle.height,
    ] {
        super::put_u16(&mut bytes, value);
    }
    super::put_u32(&mut bytes, u32::MAX);
    bytes
}

#[derive(Debug)]
pub enum X11ImageReadbackError {
    Protocol(X11Error),
    Surface(SurfaceError),
}

impl From<X11Error> for X11ImageReadbackError {
    fn from(error: X11Error) -> Self {
        Self::Protocol(error)
    }
}

impl From<SurfaceError> for X11ImageReadbackError {
    fn from(error: SurfaceError) -> Self {
        Self::Surface(error)
    }
}

impl std::fmt::Display for X11ImageReadbackError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "native image readback: {self:?}")
    }
}

impl std::error::Error for X11ImageReadbackError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Protocol(error) => Some(error),
            Self::Surface(error) => Some(error),
        }
    }
}

/// Native target observations before image work; request slots survive failed replies and a
/// format is qualified by root and visual. Cached receipts are not fresh geometry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct X11ImageTarget {
    pub window: X11PeerWindow,
    pub cached: bool,
    pub attributes_request: Option<X11Request>,
    pub attributes: Option<X11WindowAttributes>,
    pub geometry_request: Option<X11Request>,
    pub geometry: Option<X11GeometryObservation>,
    pub format: Option<X11ImageFormat>,
}

/// One GetImage observation; complete pixels publish only after reply validation and the
/// request stays visible on failure. Opaque TrueColor and ARGB8888; profiles are caller-owned.
#[derive(Debug)]
pub struct X11ImageReadback {
    pub window: X11PeerWindow,
    pub rectangle: X11WindowGeometry,
    pub target: X11ImageTarget,
    pub format: Option<X11ImageFormat>,
    pub request: Option<X11Request>,
    pub surface: Option<CpuSurface>,
    pub failure: Option<X11ImageReadbackError>,
}

impl X11ImageReadback {
    pub fn is_complete(&self) -> bool {
        self.request.is_some() && self.surface.is_some() && self.failure.is_none()
    }
}

/// Progress of one tiled upload: the planned PutImage count and exact requests, pixels and
/// bytes fully written. A failed write may leave part of a tile sent; no server drawing claimed.
#[derive(Debug, Default)]
pub struct X11ImageUploadProgress {
    pub planned_requests: u32,
    pub completed_requests: u32,
    pub pixels: u64,
    pub bytes: u64,
    pub last: Option<X11Request>,
    pub failure: Option<X11ReportFailure>,
}

impl X11ImageUploadProgress {
    pub(super) fn record(&mut self, request: X11Request, tile: &ImageTile, bytes: usize) {
        self.completed_requests += 1;
        self.pixels += u64::from(tile.width) * u64::from(tile.height);
        self.bytes += bytes as u64;
        self.last = Some(request);
    }

    /// Every planned tile was fully written; says nothing about server acceptance.
    pub fn is_complete(&self) -> bool {
        self.failure.is_none() && self.completed_requests == self.planned_requests
    }
}

pub(super) struct ImagePlan {
    format: X11ImageFormat,
    pub(super) requests: u32,
    pub(super) maximum_request_bytes: usize,
    width: u32,
    height: u32,
    tile_width: u32,
    tile_height: u32,
    columns: u32,
    position: X11ImagePosition,
}

pub(super) struct ImageTile {
    source_x: u32,
    source_y: u32,
    width: u32,
    height: u32,
    destination: X11ImagePosition,
}

impl ImagePlan {
    pub(super) fn new(
        format: X11ImageFormat,
        surface: &CpuSurface,
        position: X11ImagePosition,
        server_words: u16,
    ) -> Result<Self, X11Error> {
        let dimensions = surface.dimensions();
        let width = dimensions.width();
        let height = dimensions.height();
        if width > u32::from(u16::MAX)
            || height > u32::from(u16::MAX)
            || i64::from(position.x) + i64::from(width) - 1 > i64::from(i16::MAX)
            || i64::from(position.y) + i64::from(height) - 1 > i64::from(i16::MAX)
        {
            return Err(X11Error::Limit(
                "image dimensions or signed destination extent",
            ));
        }
        if !format.has_alpha() && !RgbaPixel::all_opaque(surface.pixels()) {
            return Err(X11Error::Unsupported(
                "core TrueColor upload requires opaque pixels",
            ));
        }
        let maximum_request_bytes =
            (usize::from(server_words) * WORD_BYTES).min(MAX_X11_IMAGE_REQUEST_BYTES);
        let payload = maximum_request_bytes
            .checked_sub(PUT_IMAGE_BYTES)
            .ok_or(X11Error::Limit("server image request bytes"))?;
        let alignment = usize::from(format.pixmap.scanline_pad / BYTE_BITS);
        let maximum_stride = payload / alignment * alignment;
        let bytes_per_pixel = usize::from(format.pixmap.bits_per_pixel / BYTE_BITS);
        let tile_width =
            width.min((maximum_stride / bytes_per_pixel).min(usize::from(u16::MAX)) as u32);
        if tile_width == 0 {
            return Err(X11Error::Limit("server cannot carry one image pixel"));
        }
        let tile_height =
            height.min((payload / format.stride(tile_width)).min(usize::from(u16::MAX)) as u32);
        if tile_height == 0 {
            return Err(X11Error::Limit("server cannot carry one image row"));
        }
        let columns = width.div_ceil(tile_width);
        // At most 65535 columns times 65535 rows, which fits u32.
        let requests = columns * height.div_ceil(tile_height);
        // Reserve only the largest planned tile, rather than the server ceiling
        // for tiny frames. Every edge tile has no larger stride or height.
        let maximum_request_bytes = PUT_IMAGE_BYTES
            + (format.stride(tile_width) * tile_height as usize).div_ceil(WORD_BYTES) * WORD_BYTES;
        Ok(Self {
            format,
            requests,
            maximum_request_bytes,
            width,
            height,
            tile_width,
            tile_height,
            columns,
            position,
        })
    }

    pub(super) fn tile(&self, index: u32) -> ImageTile {
        let source_x = index % self.columns * self.tile_width;
        let source_y = index / self.columns * self.tile_height;
        ImageTile {
            source_x,
            source_y,
            width: self.tile_width.min(self.width - source_x),
            height: self.tile_height.min(self.height - source_y),
            destination: X11ImagePosition {
                x: (i32::from(self.position.x) + source_x as i32) as i16,
                y: (i32::from(self.position.y) + source_y as i32) as i16,
            },
        }
    }

    pub(super) fn encode(
        &self,
        bytes: &mut Vec<u8>,
        surface: &CpuSurface,
        window: u32,
        context: u32,
        tile: &ImageTile,
    ) {
        let stride = self.format.stride(tile.width);
        let payload = stride * tile.height as usize;
        let length = PUT_IMAGE_BYTES + payload.div_ceil(WORD_BYTES) * WORD_BYTES;
        let bytes_per_pixel = usize::from(self.format.pixmap.bits_per_pixel / BYTE_BITS);
        let input_width = self.width as usize;
        // The usual XRGB8888 visual only needs a channel shuffle. Keep the
        // general encoder for premultiplied alpha, other masks and byte orders.
        let xrgb = self.format.little_endian
            && bytes_per_pixel == WORD_BYTES
            && !self.format.has_alpha()
            && [
                self.format.red.mask,
                self.format.green.mask,
                self.format.blue.mask,
            ] == super::X11_RGBA_VISUAL_MASKS;
        let mut header = [0; PUT_IMAGE_BYTES];
        header[0] = OPCODE_PUT_IMAGE;
        header[1] = Z_PIXMAP;
        header[2..4].copy_from_slice(&((length / WORD_BYTES) as u16).to_le_bytes());
        header[4..8].copy_from_slice(&window.to_le_bytes());
        header[8..12].copy_from_slice(&context.to_le_bytes());
        header[12..14].copy_from_slice(&(tile.width as u16).to_le_bytes());
        header[14..16].copy_from_slice(&(tile.height as u16).to_le_bytes());
        header[16..18].copy_from_slice(&tile.destination.x.to_le_bytes());
        header[18..20].copy_from_slice(&tile.destination.y.to_le_bytes());
        header[21] = self.format.visual.depth;
        // XRGB rows have no padding and every payload byte is written below,
        // so the previous tile's bytes are not zeroed first.
        if !xrgb {
            bytes.clear();
        }
        bytes.resize(length, 0);
        bytes[..PUT_IMAGE_BYTES].copy_from_slice(&header);
        for row in 0..tile.height as usize {
            let input = (tile.source_y as usize + row) * input_width + tile.source_x as usize;
            let output = PUT_IMAGE_BYTES + row * stride;
            if xrgb {
                let source = &surface.pixels()[input..input + tile.width as usize];
                let target = &mut bytes[output..output + stride];
                for (pixel, word) in source.iter().zip(target.chunks_exact_mut(WORD_BYTES)) {
                    // Drop A from RRGGBBAA and emit BGRX in one word.
                    let rgba =
                        u32::from_be_bytes([pixel.red, pixel.green, pixel.blue, pixel.alpha]);
                    word.copy_from_slice(&(rgba >> BYTE_BITS).to_le_bytes());
                }
                continue;
            }
            for column in 0..tile.width as usize {
                let pixel = self.format.pixel(surface.pixels()[input + column]);
                let start = output + column * bytes_per_pixel;
                if self.format.little_endian {
                    bytes[start..start + bytes_per_pixel]
                        .copy_from_slice(&pixel.to_le_bytes()[..bytes_per_pixel]);
                } else {
                    bytes[start..start + bytes_per_pixel]
                        .copy_from_slice(&pixel.to_be_bytes()[WORD_BYTES - bytes_per_pixel..]);
                }
            }
        }
    }
}
