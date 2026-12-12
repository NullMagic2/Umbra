//! Module: hex_toolkit.image
//! Purpose: Own immutable raster images, PNG admission and clipped widget painting.
//! Created: 2026-10-25
//! Architecture: WidgetState owns identity; sniffed PNG/pixdata/JPEG/GIF/XPM/SVG decoders supply
//! owned pixels or animations, optionally on a decode worker thread; failed file/resource loads
//! show image-missing. Icons resolve at raster capture through the explicit provider or the
//! window environment's icon theme. Affine sampling interpolates premultiplied linear texels.
//! Behavioral reference: GTK 3.24.52 gtkimage.c, GTK contributors, LGPL-2.0-or-later; no C code.
//! Icon scaling ports the gdk-pixbuf2.44.4 pixops filter (Red Hat, Inc., LGPL-2.0-or-later).

use crate::box_layout::BoxMeasurement;
use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, PixelDimensions, PixelRect};
use crate::icon_set::{
    IconFactories, IconNameRequest, IconRenderError, IconRenderServices, IconSet, IconSize,
    IconSizes,
};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::pixdata::{PIXDATA_SIGNATURE, PixdataDecodeError, PixdataDecodeOptions, decode_pixdata};
use crate::png::{PngDecodeError, PngDecodeOptions, decode_png_rgba};
use crate::scaling::ScaleFactor;
use crate::signal::{HandlerId, Signal};
use crate::surface::{CpuSurface, SurfaceError};
use crate::widget::{WidgetClass, WidgetDraw, WidgetError, WidgetState, WidgetTick, WidgetTickId};
use crate::widget_object::WidgetObject;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fmt;
use std::fs::File;
use std::future::Future;
use std::io::{self, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak as SyncWeak};
use std::task::{Context, Poll, Waker};
use std::thread;

pub const IMAGE_DEFAULT_PIXEL_SIZE: i32 = -1;
pub const MAX_IMAGE_DECODE_BYTES: usize = crate::png::MAX_PNG_BYTES;
const IMAGE_PADDING_EDGES: u32 = 2;
const IMAGE_SCALE_SHIFT: u32 = 16;
const IMAGE_SCALE_ONE: i64 = 1 << IMAGE_SCALE_SHIFT;
const IMAGE_SCALE_PHASE_BITS: u32 = 4;
const IMAGE_SCALE_PHASES: usize = 1 << IMAGE_SCALE_PHASE_BITS;
const IMAGE_SCALE_TWO_STEP_TAPS: usize = 1000;
const IMAGE_SCALE_OPAQUE_COVERAGE: u64 = u8::MAX as u64 * IMAGE_SCALE_ONE as u64;
const IMAGE_SCALE_EDGE_SHIFT: u32 = IMAGE_SCALE_SHIFT + u8::BITS;
const IMAGE_SCALE_EDGE_BIAS: u64 = (1 << IMAGE_SCALE_EDGE_SHIFT) - 1;
const IMAGE_RGB_CHANNEL_COUNT: usize = 3;
const NANOSECONDS_PER_MICROSECOND: u64 = 1000;
const PNG_SIGNATURE_BYTES: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const SVG_PIXEL_ROUNDING: f64 = 0.5;
const MISSING_IMAGE_SIZE: IconSize = IconSize::BUTTON;

#[derive(Debug)]
pub enum ImageError {
    Widget(WidgetError),
    Png(PngDecodeError),
    Pixdata(PixdataDecodeError),
    Surface(SurfaceError),
    Geometry(GeometryError),
    Request(LayoutError),
    Io(io::Error),
    InvalidSource,
    ByteLimit,
    SizeOverflow,
    StaleLoad,
    OwnerDropped,
    MissingIconProvider,
    MissingIcon,
    LoadInProgress,
    InvalidAnimation,
    WrongProperty,
    IconRender(Box<IconRenderError>),
    Style(Box<crate::widget::WidgetStyleError>),
    Theme(Box<crate::icon_theme::IconThemeError>),
    Jpeg(crate::jpeg::JpegDecodeError),
    Gif(crate::gif::GifDecodeError),
    Svg(crate::svg::SvgError),
    Xpm(crate::xpm::XpmDecodeError),
    UnknownFormat,
}

impl fmt::Display for ImageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "image operation rejected: {self:?}")
    }
}

impl std::error::Error for ImageError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Png(error) => Some(error),
            Self::Pixdata(error) => Some(error),
            Self::Surface(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::IconRender(error) => Some(error.as_ref()),
            Self::Style(error) => Some(error.as_ref()),
            Self::Theme(error) => Some(error.as_ref()),
            Self::Jpeg(error) => Some(error),
            Self::Gif(error) => Some(error),
            Self::Svg(error) => Some(error),
            Self::Xpm(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for ImageError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<PngDecodeError> for ImageError {
    fn from(error: PngDecodeError) -> Self {
        Self::Png(error)
    }
}

impl From<SurfaceError> for ImageError {
    fn from(error: SurfaceError) -> Self {
        Self::Surface(error)
    }
}

impl From<GeometryError> for ImageError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<LayoutError> for ImageError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<io::Error> for ImageError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImagePixelChannels {
    Rgb,
    Rgba,
}

/// Immutable straight RGB(A)8 data in shared RGBA-sized storage; RGB admission ignores supplied
/// alpha and stores opaque pixels, keeping the channel policy explicit.
#[derive(Debug)]
pub struct ImagePixels {
    surface: CpuSurface,
    profile: RgbProfile,
    channels: ImagePixelChannels,
}

pub(crate) struct ImageLinearSample {
    pub premultiplied: [f64; 3],
    pub alpha: f64,
}

impl ImagePixels {
    pub fn new(surface: CpuSurface, profile: RgbProfile) -> Self {
        Self {
            surface,
            profile,
            channels: ImagePixelChannels::Rgba,
        }
    }

    pub fn new_with_channels(
        mut surface: CpuSurface,
        profile: RgbProfile,
        channels: ImagePixelChannels,
    ) -> Result<Self, SurfaceError> {
        if channels == ImagePixelChannels::Rgb {
            for y in 0..surface.dimensions().height() {
                for x in 0..surface.dimensions().width() {
                    let mut pixel = surface.pixel(x, y).ok_or(SurfaceError::OutOfBounds)?;
                    pixel.alpha = u8::MAX;
                    surface.set_pixel(x, y, pixel)?;
                }
            }
        }
        Ok(Self {
            surface,
            profile,
            channels,
        })
    }

    pub fn from_png(bytes: &[u8], options: PngDecodeOptions) -> Result<Self, ImageError> {
        Ok(Self::decode_png(bytes, options)?)
    }

    fn decode_png(bytes: &[u8], options: PngDecodeOptions) -> Result<Self, DecodeFailure> {
        let decoded = decode_png_rgba(bytes, options)?;
        let dimensions = decoded.dimensions();
        let profile = decoded.profile();
        let surface = CpuSurface::from_pixels(dimensions, decoded.into_pixels())?;
        Ok(Self::new(surface, profile))
    }

    pub fn from_pixdata(bytes: &[u8], options: PixdataDecodeOptions) -> Result<Self, ImageError> {
        Ok(Self::decode_pixdata(bytes, options)?)
    }

    fn decode_pixdata(bytes: &[u8], options: PixdataDecodeOptions) -> Result<Self, DecodeFailure> {
        let decoded = decode_pixdata(bytes, options).map_err(DecodeFailure::Pixdata)?;
        let dimensions = decoded.dimensions();
        let channels = decoded.channels();
        let profile = decoded.profile();
        let surface = CpuSurface::from_pixels(dimensions, decoded.into_pixels())?;
        Ok(Self {
            surface,
            channels,
            profile,
        })
    }

    pub fn surface(&self) -> &CpuSurface {
        &self.surface
    }

    // Reclaim the backing when the last paint has released its snapshot.
    pub(crate) fn into_surface(self: Arc<Self>) -> CpuSurface {
        match Arc::try_unwrap(self) {
            Ok(image) => image.surface,
            Err(shared) => shared.surface.clone(),
        }
    }

    // Texel centers sit at half-integers; clamp at edges and interpolate premultiplied linear
    // channels, so transparent texels add no hidden color and no intermediate clipping.
    pub(crate) fn sample_linear(
        &self,
        x: f64,
        y: f64,
        output: RgbProfile,
    ) -> Result<ImageLinearSample, ImageError> {
        if !x.is_finite() || !y.is_finite() {
            return Err(ImageError::InvalidSource);
        }
        let dimensions = self.dimensions();
        let axis = |position: f64, extent: u32| {
            let coordinate = (position - 0.5).clamp(0.0, f64::from(extent - 1));
            let low = coordinate.floor() as u32;
            (low, (low + 1).min(extent - 1), coordinate - f64::from(low))
        };
        let (x0, x1, fx) = axis(x, dimensions.width());
        let (y0, y1, fy) = axis(y, dimensions.height());
        let mut sample = ImageLinearSample {
            premultiplied: [0.0; 3],
            alpha: 0.0,
        };
        for (x, y, weight) in [
            (x0, y0, (1.0 - fx) * (1.0 - fy)),
            (x1, y0, fx * (1.0 - fy)),
            (x0, y1, (1.0 - fx) * fy),
            (x1, y1, fx * fy),
        ] {
            if weight == 0.0 {
                continue;
            }
            let pixel = self.surface.pixel(x, y).ok_or(SurfaceError::OutOfBounds)?;
            if pixel.alpha == 0 {
                continue;
            }
            let color = ProfiledColor::from_pixel(pixel, self.profile);
            let alpha = color.alpha() * weight;
            sample.alpha += alpha;
            let linear = if self.profile == output {
                ProfiledColor::linear_pixel(pixel)
            } else {
                color.linear_in(output)
            };
            for (destination, value) in sample.premultiplied.iter_mut().zip(linear) {
                *destination += value * alpha;
            }
        }
        Ok(sample)
    }

    pub fn profile(&self) -> RgbProfile {
        self.profile
    }

    pub fn dimensions(&self) -> PixelDimensions {
        self.surface.dimensions()
    }

    pub fn channels(&self) -> ImagePixelChannels {
        self.channels
    }

    pub fn has_alpha(&self) -> bool {
        self.channels == ImagePixelChannels::Rgba
    }
}

/// Rust raster ownership is deliberately distinct from a foreign GdkPixbuf or
/// Cairo surface. Equality is pixel-buffer identity.
#[derive(Clone, Debug)]
pub enum ImageStorage {
    Empty,
    Pixels(Arc<ImagePixels>),
}

impl PartialEq for ImageStorage {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Empty, Self::Empty) => true,
            (Self::Pixels(first), Self::Pixels(second)) => Arc::ptr_eq(first, second),
            _ => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageStorageType {
    Empty,
    Pixels,
    IconName,
    Gicon,
    Stock,
    IconSet,
    Animation,
    Surface,
}

impl ImageStorage {
    pub fn storage_type(&self) -> ImageStorageType {
        match self {
            Self::Empty => ImageStorageType::Empty,
            Self::Pixels(_) => ImageStorageType::Pixels,
        }
    }

    pub fn pixels(&self) -> Option<&Arc<ImagePixels>> {
        match self {
            Self::Empty => None,
            Self::Pixels(pixels) => Some(pixels),
        }
    }
}

/// Identity of a cacheable image source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageSourceId(OwnerId);

impl ImageSourceId {
    pub(crate) fn new() -> Self {
        Self(OwnerId::new())
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageOrigin {
    Pixels,
    Surface,
    Png,
    File(PathBuf),
    Resource(String),
    Icon(ImageIcon),
    IconSet,
    Animation,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ImageAlign {
    Start,
    #[default]
    Center,
    End,
    Fractional(ImageAlignment),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageAlignment(u32);

const IMAGE_ALIGNMENT_CENTER: f32 = 0.5;

impl ImageAlignment {
    pub fn new(value: f32) -> Result<Self, ImageError> {
        if !value.is_finite() {
            return Err(ImageError::InvalidSource);
        }
        Ok(Self(value.clamp(0.0, 1.0).to_bits()))
    }

    pub fn value(self) -> f32 {
        f32::from_bits(self.0)
    }
}

impl ImageAlign {
    pub fn from_fraction(value: f32) -> Result<Self, ImageError> {
        let fraction = ImageAlignment::new(value)?;
        Ok(if fraction.value() == 0.0 {
            Self::Start
        } else if fraction.value() == IMAGE_ALIGNMENT_CENTER {
            Self::Center
        } else if fraction.value() == 1.0 {
            Self::End
        } else {
            Self::Fractional(fraction)
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageGicon {
    Custom(crate::gdk_desktop::GdkLaunchIconObject),
    Themed(Arc<[Arc<str>]>),
    File(PathBuf),
    Bytes {
        mime_type: Arc<str>,
        bytes: Arc<[u8]>,
    },
}

impl ImageGicon {
    /// Retain a launch descriptor without resolving or decoding it.
    /// Custom objects keep their exact identity for an explicit image provider.
    pub fn from_launch_icon(icon: &crate::gdk_desktop::GdkLaunchIcon) -> Result<Self, ImageError> {
        use crate::gdk_desktop::GdkLaunchIcon;
        Ok(match icon {
            GdkLaunchIcon::Custom(object) => Self::Custom(object.clone()),
            GdkLaunchIcon::Themed(names) => {
                for name in names {
                    validate_image_icon_name(name)?;
                }
                Self::Themed(names.iter().map(|name| Arc::from(name.as_str())).collect())
            }
            GdkLaunchIcon::File(path) => Self::File(path.into()),
            GdkLaunchIcon::Bytes { mime_type, bytes } => Self::Bytes {
                mime_type: Arc::from(mime_type.as_str()),
                bytes: Arc::from(bytes.as_ref()),
            },
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageIcon {
    Name(Arc<str>),
    Gicon(Arc<ImageGicon>),
    Stock(Arc<str>),
}

#[derive(Clone, Debug)]
pub struct ImageIconRequest {
    pub icon: ImageIcon,
    pub semantic_size: IconSize,
    pub width: u32,
    pub height: u32,
    pub use_fallback: bool,
    pub force_size: bool,
    pub symbolic: Option<crate::icon_theme::IconSymbolicColors>,
}

pub trait ImageIconProvider {
    fn load(&self, request: &ImageIconRequest) -> Result<Option<Arc<ImagePixels>>, ImageError>;

    /// Request backing pixels for logical icon dimensions. Existing providers receive a sized
    /// raster request; themes may override this to select scale-qualified source directories.
    fn load_for_scale(
        &self,
        request: &ImageIconRequest,
        scale: ScaleFactor,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        if scale == ScaleFactor::default() {
            return self.load(request);
        }
        let dimensions =
            scaled_icon_dimensions(PixelDimensions::new(request.width, request.height)?, scale)?;
        self.load(&ImageIconRequest {
            width: dimensions.width(),
            height: dimensions.height(),
            force_size: true,
            ..request.clone()
        })
    }

    fn available_icon_sizes(&self, _name: &str) -> Result<Vec<i32>, ImageError> {
        Ok(Vec::new())
    }

    fn load_icon_names(
        &self,
        request: &IconNameRequest<'_>,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        if request.logical_size == 0 || request.scale == 0 {
            return Err(ImageError::InvalidSource);
        }
        let side = request
            .logical_size
            .checked_mul(request.scale)
            .ok_or(ImageError::SizeOverflow)?;
        for name in request.names {
            validate_image_icon_name(name)?;
            let load = ImageIconRequest {
                icon: ImageIcon::Name(Arc::from(*name)),
                semantic_size: request.semantic_size,
                width: side,
                height: side,
                use_fallback: false,
                force_size: true,
                symbolic: None,
            };
            if let Some(pixels) = self.load(&load)? {
                return Ok(Some(pixels));
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Debug)]
pub struct ImageAnimationFrame {
    pub pixels: Arc<ImagePixels>,
    pub duration_ns: u64,
}

#[derive(Debug)]
pub struct ImageAnimation {
    frames: Vec<ImageAnimationFrame>,
    duration_ns: u64,
    repeat: bool,
}

impl ImageAnimation {
    /// Frames must be nonempty, share dimensions and have nonzero durations.
    /// An animation without frames is accepted, as GdkPixbufSimpleAnim; it shows nothing.
    pub fn new(frames: Vec<ImageAnimationFrame>, repeat: bool) -> Result<Self, ImageError> {
        let dimensions = frames.first().map(|frame| frame.pixels.dimensions());
        let mut duration_ns = 0u64;
        for frame in &frames {
            if frame.duration_ns == 0 || Some(frame.pixels.dimensions()) != dimensions {
                return Err(ImageError::InvalidAnimation);
            }
            duration_ns = duration_ns
                .checked_add(frame.duration_ns)
                .ok_or(ImageError::InvalidAnimation)?;
        }
        Ok(Self {
            frames,
            duration_ns,
            repeat,
        })
    }

    pub fn frames(&self) -> &[ImageAnimationFrame] {
        &self.frames
    }

    pub fn duration_ns(&self) -> u64 {
        self.duration_ns
    }

    pub fn repeats(&self) -> bool {
        self.repeat
    }

    /// The frame shown after elapsed_ns; None for an animation without frames.
    pub fn frame_at(&self, elapsed_ns: u64) -> Option<&ImageAnimationFrame> {
        let last = self.frames.last()?;
        let elapsed = if self.repeat {
            elapsed_ns % self.duration_ns
        } else {
            elapsed_ns.min(self.duration_ns - 1)
        };
        let mut end = 0u64;
        for frame in &self.frames {
            end += frame.duration_ns;
            if elapsed < end {
                return Some(frame);
            }
        }
        Some(last)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageProperty {
    File,
    Surface,
    Resource,
    Pixels,
    Animation,
    IconName,
    Gicon,
    Stock,
    IconSet,
    IconSize,
    PixelSize,
    StorageType,
    UseFallback,
}

impl ImageProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Surface => "surface",
            Self::Resource => "resource",
            Self::Pixels => "pixbuf",
            Self::Animation => "pixbuf-animation",
            Self::IconName => "icon-name",
            Self::Gicon => "gicon",
            Self::Stock => "stock",
            Self::IconSet => "icon-set",
            Self::IconSize => "icon-size",
            Self::PixelSize => "pixel-size",
            Self::StorageType => "storage-type",
            Self::UseFallback => "use-fallback",
        }
    }
}

#[derive(Clone)]
pub enum ImagePropertyValue {
    Text(Option<Arc<str>>),
    File(Option<PathBuf>),
    Pixels(Option<Arc<ImagePixels>>),
    Surface(Option<Arc<ImagePixels>>),
    Animation(Option<Arc<ImageAnimation>>),
    Gicon(Option<Arc<ImageGicon>>),
    IconSet(Option<IconSet>),
    IconSize(IconSize),
    Integer(i32),
    Storage(ImageStorageType),
    Bool(bool),
}

#[derive(Clone)]
pub struct ImagePropertyNotification {
    pub property: ImageProperty,
    pub value: ImagePropertyValue,
}

/// Named icon policies keep their descriptor beside frozen raster caches; pending dimensions
/// reserve icon space, not pixels. Logical dimensions keep a resolved icon's layout independent
/// of its backing raster. Plain images use their pixel dimensions as logical dimensions.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageSnapshot {
    pub storage: ImageStorage,
    pub origin: Option<ImageOrigin>,
    pub pixel_size: i32,
    pub icon_size: IconSize,
    pub pending_icon_dimensions: Option<PixelDimensions>,
    pub logical_dimensions: Option<PixelDimensions>,
    pub use_fallback: bool,
    pub horizontal_alignment: ImageAlign,
    pub vertical_alignment: ImageAlign,
    pub horizontal_padding: u32,
    pub vertical_padding: u32,
    pub animation_source: Option<ImageOrigin>,
}

impl ImageSnapshot {
    pub fn from_pixels(pixels: Arc<ImagePixels>) -> Self {
        Self::from_storage(ImageStorage::Pixels(pixels), Some(ImageOrigin::Pixels))
    }

    fn from_storage(storage: ImageStorage, origin: Option<ImageOrigin>) -> Self {
        let icon_size = if origin.is_none() {
            IconSize::BUTTON
        } else {
            IconSize::INVALID
        };
        Self {
            storage,
            origin,
            pixel_size: IMAGE_DEFAULT_PIXEL_SIZE,
            icon_size,
            pending_icon_dimensions: None,
            logical_dimensions: None,
            use_fallback: false,
            horizontal_alignment: ImageAlign::Center,
            vertical_alignment: ImageAlign::Center,
            horizontal_padding: 0,
            vertical_padding: 0,
            animation_source: None,
        }
    }

    /// The file or resource an image or animation was loaded from.
    fn loaded_from(&self) -> Option<&ImageOrigin> {
        match &self.origin {
            Some(origin @ (ImageOrigin::File(_) | ImageOrigin::Resource(_))) => Some(origin),
            Some(ImageOrigin::Animation) => self.animation_source.as_ref(),
            _ => None,
        }
    }

    pub fn storage_type(&self) -> ImageStorageType {
        match &self.origin {
            Some(ImageOrigin::Icon(ImageIcon::Name(_))) => ImageStorageType::IconName,
            Some(ImageOrigin::Icon(ImageIcon::Gicon(_))) => ImageStorageType::Gicon,
            Some(ImageOrigin::Icon(ImageIcon::Stock(_))) => ImageStorageType::Stock,
            Some(ImageOrigin::IconSet) => ImageStorageType::IconSet,
            Some(ImageOrigin::Animation) => ImageStorageType::Animation,
            Some(ImageOrigin::Surface) => ImageStorageType::Surface,
            _ => self.storage.storage_type(),
        }
    }

    /// A zero pixel size hides named and gicon icons.
    fn hidden(&self) -> bool {
        self.pixel_size == 0
            && matches!(
                self.origin,
                Some(ImageOrigin::Icon(ImageIcon::Name(_) | ImageIcon::Gicon(_)))
            )
    }

    /// Unresolved icons measure with their pending dimensions.
    pub fn measure(&self) -> Result<BoxMeasurement, ImageError> {
        let dimensions = if self.hidden() {
            None
        } else {
            self.logical_dimensions
                .or_else(|| self.storage.pixels().map(|pixels| pixels.dimensions()))
                .or_else(|| {
                    matches!(self.origin, Some(ImageOrigin::Icon(_)))
                        .then_some(self.pending_icon_dimensions)
                        .flatten()
                })
        };
        let width = image_request(
            dimensions.map_or(0, PixelDimensions::width),
            self.horizontal_padding,
        )?;
        let height = image_request(
            dimensions.map_or(0, PixelDimensions::height),
            self.vertical_padding,
        )?;
        Ok(BoxMeasurement {
            horizontal: RequestedSize::new(width, width)?,
            vertical: RequestedSize::new(height, height)?,
        })
    }

    pub fn geometry(
        &self,
        bounds: PixelRect,
        clip: PixelRect,
    ) -> Result<ImageGeometry, ImageError> {
        let Some(pixels) = self.storage.pixels().filter(|_| !self.hidden()) else {
            return Ok(ImageGeometry {
                image: None,
                painted: None,
            });
        };
        let dimensions = self
            .logical_dimensions
            .unwrap_or_else(|| pixels.dimensions());
        let x = image_position(
            bounds.x(),
            bounds.width(),
            dimensions.width(),
            self.horizontal_padding,
            self.horizontal_alignment,
        )?;
        let y = image_position(
            bounds.y(),
            bounds.height(),
            dimensions.height(),
            self.vertical_padding,
            self.vertical_alignment,
        )?;
        let image = PixelRect::new(x, y, dimensions.width(), dimensions.height())?;
        let painted = image
            .intersection(bounds)
            .and_then(|rectangle| rectangle.intersection(clip));
        Ok(ImageGeometry {
            image: Some(image),
            painted,
        })
    }

    /// Frozen pixels composite in the destination profile's linear light, clipped to image,
    /// allocation, caller clip and surface. Returns the geometry with the painted rectangle.
    pub fn paint(
        &self,
        target: &mut CpuSurface,
        bounds: PixelRect,
        clip: PixelRect,
        target_profile: RgbProfile,
    ) -> Result<ImageGeometry, ImageError> {
        let mut geometry = self.geometry(bounds, clip)?;
        if let (Some(image), Some(painted)) = (geometry.image, geometry.painted) {
            geometry.painted = self.paint_region(target, image, painted, target_profile, 1.0)?;
        }
        Ok(geometry)
    }

    // Widget and vector drawing already know the device placement.
    pub(crate) fn paint_region(
        &self,
        target: &mut CpuSurface,
        image: PixelRect,
        clip: PixelRect,
        target_profile: RgbProfile,
        opacity: f64,
    ) -> Result<Option<PixelRect>, ImageError> {
        let Some(painted) = image
            .intersection(clip)
            .and_then(|r| r.intersection(target.dimensions().bounds()))
        else {
            return Ok(None);
        };
        let Some(pixels) = self.storage.pixels() else {
            return Ok(None);
        };
        let pixels = scale_icon_pixels(pixels.clone(), image.width(), image.height())?;
        // A fully visible opaque raster can use the surface row copy. Keep
        // color conversion and translucent blending on the profiled path.
        if painted == image
            && opacity == 1.0
            && pixels.profile() == target_profile
            && crate::surface::RgbaPixel::all_opaque(pixels.surface().pixels())
        {
            target.copy_rect_from(pixels.surface(), (0, 0), painted);
            return Ok(Some(painted));
        }
        for y in painted.y()..painted.bottom() {
            for x in painted.x()..painted.right() {
                let mut source = pixels
                    .surface()
                    .pixel((x - image.x()) as u32, (y - image.y()) as u32)
                    .ok_or(SurfaceError::OutOfBounds)?;
                if source.alpha == 0 {
                    continue;
                }
                let mut profile = pixels.profile();
                if opacity != 1.0 {
                    // Preserve the old layer's conversion and eight-bit alpha rounding.
                    source = ProfiledColor::from_pixel(source, profile)
                        .convert(target_profile)
                        .color
                        .to_pixel();
                    source.alpha = (f64::from(source.alpha) * opacity).round() as u8;
                    profile = target_profile;
                }
                if source.alpha == u8::MAX && profile == target_profile {
                    target.set_pixel(x as u32, y as u32, source)?;
                    continue;
                }
                let destination = target
                    .pixel(x as u32, y as u32)
                    .ok_or(SurfaceError::OutOfBounds)?;
                let result = ProfiledColor::from_pixel(source, profile).source_over(
                    ProfiledColor::from_pixel(destination, target_profile),
                    target_profile,
                );
                target.set_pixel(x as u32, y as u32, result.color.to_pixel())?;
            }
        }
        Ok(Some(painted))
    }
}

/// Image placement inside an allocation and the part of it that paints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ImageGeometry {
    pub image: Option<PixelRect>,
    pub painted: Option<PixelRect>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ImageChangeKind {
    Content,
    Layout,
    RasterFrame,
    Capture,
    AnimationFrame,
}

/// Resource lookup is application-supplied (no GLib registry); the reader is consumed
/// synchronously under the PNG bounds. A failed admission keeps the current image.
pub trait ImageResourceProvider {
    fn open(&self, resource: &str) -> io::Result<Box<dyn Read>>;

    /// Child names below a resource directory, directories ending in a slash, as
    /// g_resources_enumerate_children; providers without listings report Unsupported.
    fn enumerate_children(&self, _path: &str) -> io::Result<Vec<String>> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Clones share one resource namespace identity; cached records hold only a weak thread-safe
/// token, so dropping the namespace retires its cache entries.
#[derive(Clone)]
pub struct ImageResourceNamespace(Rc<ImageResourceNamespaceInner>);

struct ImageResourceNamespaceInner {
    identity: OwnerId,
    lifetime: Arc<()>,
    provider: Rc<dyn ImageResourceProvider>,
}

impl ImageResourceNamespace {
    pub fn new(provider: Rc<dyn ImageResourceProvider>) -> Self {
        Self(Rc::new(ImageResourceNamespaceInner {
            identity: OwnerId::new(),
            lifetime: Arc::new(()),
            provider,
        }))
    }

    pub fn provider(&self) -> &dyn ImageResourceProvider {
        self.0.provider.as_ref()
    }
}

impl ImageResourceProvider for ImageResourceNamespace {
    fn open(&self, resource: &str) -> io::Result<Box<dyn Read>> {
        self.provider().open(resource)
    }

    fn enumerate_children(&self, path: &str) -> io::Result<Vec<String>> {
        self.provider().enumerate_children(path)
    }
}

/// Decoded pixels keyed by source, namespace and decode options.
#[derive(Clone)]
pub(crate) struct ImageSourceCache(Arc<Mutex<Vec<ImageSourceCacheEntry>>>);

impl fmt::Debug for ImageSourceCache {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("ImageSourceCache(..)")
    }
}

struct ImageSourceCacheEntry {
    source: ImageSourceId,
    namespace: Option<OwnerId>,
    lifetime: Option<SyncWeak<()>>,
    options: PngDecodeOptions,
    state: ImageSourceCacheValue,
}

enum ImageSourceCacheValue {
    Loading(OwnerId),
    Ready(Option<Arc<ImagePixels>>),
}

pub(crate) enum ImageCacheAdmission {
    Ready(Option<Arc<ImagePixels>>),
    Load(ImageCacheLease),
}

/// An in-progress load; dropping it without completing forgets the entry.
pub(crate) struct ImageCacheLease {
    cache: ImageSourceCache,
    token: OwnerId,
}

impl ImageSourceCache {
    pub(crate) fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::new())))
    }

    /// Return cached pixels or a lease to load them; a load already in progress is refused.
    pub(crate) fn begin(
        &self,
        source: ImageSourceId,
        namespace: Option<&ImageResourceNamespace>,
        options: PngDecodeOptions,
    ) -> Result<ImageCacheAdmission, ImageError> {
        let mut entries = image_lock(&self.0);
        entries.retain(|entry| {
            entry
                .lifetime
                .as_ref()
                .is_none_or(|weak| weak.strong_count() > 0)
        });
        let identity = namespace.map(|namespace| namespace.0.identity);
        if let Some(entry) = entries.iter().find(|entry| {
            entry.source == source && entry.namespace == identity && entry.options == options
        }) {
            return match &entry.state {
                ImageSourceCacheValue::Ready(pixels) => {
                    Ok(ImageCacheAdmission::Ready(pixels.clone()))
                }
                ImageSourceCacheValue::Loading(_) => Err(ImageError::LoadInProgress),
            };
        }
        let token = OwnerId::new();
        entries.push(ImageSourceCacheEntry {
            source,
            namespace: identity,
            lifetime: namespace.map(|namespace| Arc::downgrade(&namespace.0.lifetime)),
            options,
            state: ImageSourceCacheValue::Loading(token),
        });
        Ok(ImageCacheAdmission::Load(ImageCacheLease {
            cache: self.clone(),
            token,
        }))
    }
}

impl ImageCacheLease {
    fn position(&self, entries: &[ImageSourceCacheEntry]) -> Option<usize> {
        entries.iter().position(|entry| {
            matches!(entry.state, ImageSourceCacheValue::Loading(token) if token == self.token)
        })
    }

    // None is a completed failed decode, kept while source and namespace stay the same; the
    // original failure belongs to the first loader's caller and is never cached.
    pub(crate) fn complete(self, pixels: Option<Arc<ImagePixels>>) {
        let mut entries = image_lock(&self.cache.0);
        if let Some(index) = self.position(&entries) {
            entries[index].state = ImageSourceCacheValue::Ready(pixels);
        }
    }
}

impl Drop for ImageCacheLease {
    fn drop(&mut self) {
        let mut entries = image_lock(&self.cache.0);
        if let Some(index) = self.position(&entries) {
            entries.swap_remove(index);
        }
    }
}

enum ImageLiveSource {
    IconSet(IconSet),
    Animation(Arc<ImageAnimation>),
}

struct ImageInner {
    widget: WidgetState,
    snapshot: RefCell<Rc<ImageSnapshot>>,
    icon_provider: RefCell<Option<Rc<dyn ImageIconProvider>>>,
    icon_sizes: IconSizes,
    icon_factories: RefCell<IconFactories>,
    icon_set: RefCell<Option<IconSet>>,
    animation: RefCell<Option<Arc<ImageAnimation>>>,
    properties: Signal<ImagePropertyNotification>,
    animation_tick: Cell<Option<WidgetTickId>>,
    animation_start: Cell<Option<i64>>,
    runtime_error: RefCell<Option<ImageError>>,
    animation_visibility: Cell<Option<HandlerId>>,
    animation_mapping: Cell<Option<HandlerId>>,
    /// What a NULL setter notifies itself (GTK notifies its property even when it clears).
    null_setter: Cell<&'static [ImageProperty]>,
}

#[derive(Clone)]
pub struct Image {
    inner: Rc<ImageInner>,
}

#[derive(Clone)]
pub struct WeakImage {
    inner: Weak<ImageInner>,
}

impl WeakImage {
    pub fn upgrade(&self) -> Option<Image> {
        self.inner.upgrade().map(|inner| Image { inner })
    }
}

impl Default for Image {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Image {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Image {
    pub fn new() -> Self {
        Self::with_content(ImageStorage::Empty, None)
    }

    pub fn new_from_surface(surface: CpuSurface, profile: RgbProfile) -> Self {
        Self::with_content(
            ImageStorage::Pixels(Arc::new(ImagePixels::new(surface, profile))),
            Some(ImageOrigin::Surface),
        )
    }

    pub fn new_from_pixels(pixels: Arc<ImagePixels>) -> Self {
        Self::with_content(ImageStorage::Pixels(pixels), Some(ImageOrigin::Pixels))
    }

    /// Keep a caller-selected logical size while retaining the full source raster for native
    /// density rendering. Used by desktop image-data consumers and scaled widget captures.
    pub fn new_from_scaled_pixels(
        pixels: Arc<ImagePixels>,
        logical: PixelDimensions,
    ) -> Result<Self, ImageError> {
        let image = Self::new_from_pixels(pixels);
        image.edit(ImageChangeKind::Capture, None, None, |snapshot| {
            snapshot.logical_dimensions = Some(logical);
        })?;
        Ok(image)
    }

    // Composite widgets keep the named descriptor even before theme pixels exist; caller resources
    // fill the raster cache without changing it, and an unresolved request is not a text child.
    pub(crate) fn new_from_named_resource(
        name: &str,
        size: IconSize,
        pixels: Option<Arc<ImagePixels>>,
    ) -> Result<Self, ImageError> {
        validate_image_icon_name(name)?;
        if size.0 < 0 {
            return Err(ImageError::InvalidSource);
        }
        let storage = pixels.map_or(ImageStorage::Empty, ImageStorage::Pixels);
        let image = Self::with_content(
            storage,
            Some(ImageOrigin::Icon(ImageIcon::Name(Arc::from(name)))),
        );
        let dimensions = image
            .inner
            .icon_sizes
            .lookup(size)
            .map(|(width, height)| icon_dimensions(width, height))
            .transpose()?;
        {
            let mut snapshot = image.inner.snapshot.borrow_mut();
            let snapshot = Rc::make_mut(&mut *snapshot);
            snapshot.icon_size = size;
            snapshot.pending_icon_dimensions = dimensions;
        }
        Ok(image)
    }

    pub fn new_from_png(bytes: &[u8], options: PngDecodeOptions) -> Result<Self, ImageError> {
        let pixels = Arc::new(ImagePixels::from_png(bytes, options)?);
        Ok(Self::with_content(
            ImageStorage::Pixels(pixels),
            Some(ImageOrigin::Png),
        ))
    }

    pub fn new_from_file(
        path: impl AsRef<Path>,
        options: PngDecodeOptions,
    ) -> Result<Self, ImageError> {
        Self::built(None, |image| {
            image.set_from_file(Some(path.as_ref()), options)
        })
    }

    pub fn new_from_resource(
        resource: &str,
        provider: &impl ImageResourceProvider,
        options: PngDecodeOptions,
    ) -> Result<Self, ImageError> {
        Self::built(None, |image| {
            image.set_from_resource(Some(resource), provider, options)
        })
    }

    /// A new image with an icon provider and initial content.
    fn built(
        provider: Option<Rc<dyn ImageIconProvider>>,
        set: impl FnOnce(&Self) -> Result<(), ImageError>,
    ) -> Result<Self, ImageError> {
        let image = Self::new();
        image.inner.icon_provider.replace(provider);
        set(&image)?;
        Ok(image)
    }

    fn with_content(storage: ImageStorage, origin: Option<ImageOrigin>) -> Self {
        let class = Rc::new(ImageWidgetClass(RefCell::new(Weak::new())));
        let image = Self {
            inner: Rc::new(ImageInner {
                widget: WidgetState::with_builtin_class(class.clone(), "GtkImage", "image"),
                snapshot: RefCell::new(Rc::new(ImageSnapshot::from_storage(storage, origin))),
                icon_provider: RefCell::new(None),
                icon_sizes: IconSizes::new(),
                icon_factories: RefCell::new(IconFactories::new()),
                icon_set: RefCell::new(None),
                animation: RefCell::new(None),
                properties: Signal::new(),
                animation_tick: Cell::new(None),
                animation_start: Cell::new(None),
                runtime_error: RefCell::new(None),
                animation_visibility: Cell::new(None),
                animation_mapping: Cell::new(None),
                null_setter: Cell::new(&[]),
            }),
        };
        *class.0.borrow_mut() = Rc::downgrade(&image.inner);
        // Hiding or unmapping restarts the animation from its first frame.
        let weak = image.downgrade();
        let visible = image.widget().connect_changed(move |change| {
            use crate::widget::WidgetChange;
            if let WidgetChange::Visible(change) | WidgetChange::ChildVisible(change) = change {
                if !change.current {
                    if let Some(image) = weak.upgrade() {
                        image.inner.animation_start.set(None);
                    }
                }
            }
        });
        image.inner.animation_visibility.set(visible.ok());
        let weak = image.downgrade();
        let mapped = image.widget().connect_mapping_changed(move |change| {
            if !change.current {
                if let Some(image) = weak.upgrade() {
                    image.inner.animation_start.set(None);
                }
            }
        });
        image.inner.animation_mapping.set(mapped.ok());
        image
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakImage {
        WeakImage {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> Rc<ImageSnapshot> {
        self.inner.snapshot.borrow().clone()
    }

    pub fn is_current_snapshot(&self, snapshot: &Rc<ImageSnapshot>) -> bool {
        !self.inner.widget.is_destroyed() && Rc::ptr_eq(&self.snapshot(), snapshot)
    }

    /// A guard for an asynchronous load; any later image change makes it stale. The guard is
    /// local and must never be sent to the decoding worker.
    pub fn load_guard(&self) -> ImageLoadGuard {
        ImageLoadGuard {
            image: self.downgrade(),
            snapshot: self.snapshot(),
        }
    }

    pub fn storage_type(&self) -> ImageStorageType {
        self.snapshot().storage_type()
    }

    pub fn pixels(&self) -> Option<Arc<ImagePixels>> {
        self.snapshot().storage.pixels().cloned()
    }

    pub fn pixel_size(&self) -> i32 {
        self.snapshot().pixel_size
    }

    pub fn file(&self) -> Option<PathBuf> {
        match self.snapshot().loaded_from() {
            Some(ImageOrigin::File(path)) => Some(path.clone()),
            _ => None,
        }
    }

    pub fn resource(&self) -> Option<String> {
        match self.snapshot().loaded_from() {
            Some(ImageOrigin::Resource(resource)) => Some(resource.clone()),
            _ => None,
        }
    }

    pub fn clear(&self) -> Result<(), ImageError> {
        self.replace_content(ImageStorage::Empty, None, None)
    }

    pub fn set_from_surface(
        &self,
        surface: CpuSurface,
        profile: RgbProfile,
    ) -> Result<(), ImageError> {
        self.replace_content(
            ImageStorage::Pixels(Arc::new(ImagePixels::new(surface, profile))),
            Some(ImageOrigin::Surface),
            None,
        )
    }

    /// Replace the pixels of a surface or pixel image with a same-sized frame, if the image is
    /// still showing the expected snapshot.
    pub(crate) fn set_raster_frame(
        &self,
        pixels: Arc<ImagePixels>,
        expected: &Rc<ImageSnapshot>,
    ) -> Result<(), ImageError> {
        if !matches!(
            expected.origin,
            Some(ImageOrigin::Surface | ImageOrigin::Pixels)
        ) || expected.storage.pixels().is_none_or(|current| {
            current.dimensions() != pixels.dimensions() || current.profile() != pixels.profile()
        }) {
            return Err(ImageError::InvalidSource);
        }
        self.edit(
            ImageChangeKind::RasterFrame,
            Some(expected),
            None,
            |snapshot| {
                snapshot.storage = ImageStorage::Pixels(pixels);
            },
        )
    }

    pub fn set_from_pixels(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), ImageError> {
        match pixels {
            Some(pixels) => self.replace_content(
                ImageStorage::Pixels(pixels),
                Some(ImageOrigin::Pixels),
                None,
            ),
            None => self.clear(),
        }
    }

    pub fn set_from_png(&self, bytes: &[u8], options: PngDecodeOptions) -> Result<(), ImageError> {
        let pixels = Arc::new(ImagePixels::from_png(bytes, options)?);
        self.replace_content(ImageStorage::Pixels(pixels), Some(ImageOrigin::Png), None)
    }

    /// GTK set_from_file: any decodable format; multi-frame GIFs animate. A failed load shows
    /// image-missing at button size without a file and keeps the cause for take_runtime_error.
    pub fn set_from_file(
        &self,
        path: Option<&Path>,
        options: PngDecodeOptions,
    ) -> Result<(), ImageError> {
        let Some(path) = path else {
            return self.clear();
        };
        match decode_file_image(path, options) {
            Ok(image) => self.set_loaded(image, ImageOrigin::File(path.to_path_buf())),
            Err(error) => self.set_missing_image(error.into()),
        }
    }

    /// GTK set_from_resource, with the same formats, animation and image-missing rules.
    pub fn set_from_resource(
        &self,
        resource: Option<&str>,
        provider: &impl ImageResourceProvider,
        options: PngDecodeOptions,
    ) -> Result<(), ImageError> {
        let Some(resource) = resource else {
            return self.clear();
        };
        match load_image_resource(resource, provider, options) {
            Ok(image) => self.set_loaded(image, ImageOrigin::Resource(resource.to_owned())),
            Err(error) => self.set_missing_image(error),
        }
    }

    fn set_loaded(&self, image: DecodedImage, origin: ImageOrigin) -> Result<(), ImageError> {
        let animation = match image {
            DecodedImage::Static(pixels) => {
                return self.replace_content(ImageStorage::Pixels(pixels), Some(origin), None);
            }
            DecodedImage::Animated(animation) => animation,
        };
        let pixels = animation.frames.first().map(|frame| frame.pixels.clone());
        self.edit(
            ImageChangeKind::Content,
            None,
            Some(ImageLiveSource::Animation(animation)),
            |snapshot| {
                snapshot.storage = pixels.map_or(ImageStorage::Empty, ImageStorage::Pixels);
                snapshot.origin = Some(ImageOrigin::Animation);
                snapshot.icon_size = IconSize::INVALID;
                snapshot.animation_source = Some(origin);
            },
        )
    }

    fn set_missing_image(&self, error: ImageError) -> Result<(), ImageError> {
        let icon = ImageIcon::Name(Arc::from(crate::icon_theme::MISSING_IMAGE_ICON));
        self.set_icon(icon, MISSING_IMAGE_SIZE)?;
        self.keep_error(error);
        Ok(())
    }

    pub fn set_pixel_size(&self, pixel_size: i32) -> Result<(), ImageError> {
        self.change_icon_policy(Some(pixel_size), None, None)
    }

    pub fn set_alignment(
        &self,
        horizontal: ImageAlign,
        vertical: ImageAlign,
    ) -> Result<(), ImageError> {
        self.edit(ImageChangeKind::Layout, None, None, |next| {
            next.horizontal_alignment = horizontal;
            next.vertical_alignment = vertical;
        })
    }

    pub fn set_padding(&self, horizontal: u32, vertical: u32) -> Result<(), ImageError> {
        self.edit(ImageChangeKind::Layout, None, None, |next| {
            next.horizontal_padding = horizontal;
            next.vertical_padding = vertical;
        })
    }

    pub fn measure(&self) -> Result<BoxMeasurement, ImageError> {
        self.snapshot().measure()
    }

    pub fn paint(
        &self,
        target: &mut CpuSurface,
        bounds: PixelRect,
        clip: PixelRect,
        target_profile: RgbProfile,
    ) -> Result<ImageGeometry, ImageError> {
        self.prepare_snapshot()?
            .paint(target, bounds, clip, target_profile)
    }

    /// Resolve the icon or icon set for the current style state and freeze its pixels unless the
    /// image changed meanwhile; this runs per capture, getters never invoke providers or readers.
    pub fn prepare_snapshot(&self) -> Result<Rc<ImageSnapshot>, ImageError> {
        let scale = self
            .widget()
            .get_scale_factor()
            .map_err(|error| ImageError::Style(Box::new(error.into())))?;
        self.prepare_snapshot_for_scale(scale, true)
    }

    // Detached drag images resolve for the output under the pointer, independently of their
    // source widget. Capture still rejects content replaced by a provider callback.
    pub(crate) fn prepare_snapshot_at_scale(
        &self,
        scale: ScaleFactor,
    ) -> Result<Rc<ImageSnapshot>, ImageError> {
        self.prepare_snapshot_for_scale(scale, false)
    }

    fn prepare_snapshot_for_scale(
        &self,
        scale: ScaleFactor,
        follow_widget: bool,
    ) -> Result<Rc<ImageSnapshot>, ImageError> {
        let before = self.snapshot();
        let (pixels, logical) = match &before.origin {
            Some(ImageOrigin::Icon(icon)) => {
                if before.pixel_size == 0 && !matches!(icon, ImageIcon::Stock(_)) {
                    return Ok(before);
                }
                let base = self.resolve_icon(icon, &before)?;
                let logical = base.dimensions();
                let pixels = if scale == ScaleFactor::default() {
                    base
                } else if let ImageIcon::Stock(id) = icon {
                    let set = self.inner.icon_factories.borrow().lookup_default(id);
                    match set {
                        Some(set) => {
                            self.resolve_icon_set_for_scale(&set, &before, logical, scale)?
                        }
                        None => self.resolve_icon_for_scale(icon, &before, logical, scale)?,
                    }
                } else {
                    self.resolve_icon_for_scale(icon, &before, logical, scale)?
                };
                (pixels, logical)
            }
            Some(ImageOrigin::IconSet) => match self.icon_set_of(&before) {
                Some(set) => {
                    let base = self.resolve_icon_set(&set, &before)?;
                    let logical = base.dimensions();
                    let pixels = if scale == ScaleFactor::default() {
                        base
                    } else {
                        self.resolve_icon_set_for_scale(&set, &before, logical, scale)?
                    };
                    (pixels, logical)
                }
                None => return Ok(before),
            },
            _ => return Ok(before),
        };
        if follow_widget
            && self
                .widget()
                .get_scale_factor()
                .map_err(|error| ImageError::Style(Box::new(error.into())))?
                != scale
        {
            return Err(ImageError::StaleLoad);
        }
        self.edit(ImageChangeKind::Capture, Some(&before), None, |next| {
            next.storage = ImageStorage::Pixels(pixels);
            next.logical_dimensions = Some(logical);
        })?;
        Ok(self.snapshot())
    }

    fn replace_content(
        &self,
        storage: ImageStorage,
        origin: Option<ImageOrigin>,
        expected: Option<&Rc<ImageSnapshot>>,
    ) -> Result<(), ImageError> {
        self.edit(ImageChangeKind::Content, expected, None, |next| {
            next.storage = storage;
            next.origin = origin;
            next.icon_size = IconSize::INVALID;
        })
    }

    /// Publish an edited snapshot, then queue layout, restart animation and notify properties.
    /// Non-content edits that change nothing are no-ops.
    fn edit(
        &self,
        kind: ImageChangeKind,
        expected: Option<&Rc<ImageSnapshot>>,
        source: Option<ImageLiveSource>,
        edit: impl FnOnce(&mut ImageSnapshot),
    ) -> Result<(), ImageError> {
        // Terminal destroy: a destroyed image keeps its last content and notifies nothing.
        if self.inner.widget.is_destroyed() {
            return Err(ImageError::Widget(WidgetError::Destroyed));
        }
        let before = self.snapshot();
        if expected.is_some_and(|expected| !Rc::ptr_eq(expected, &before)) {
            return Err(ImageError::StaleLoad);
        }
        let mut after = (*before).clone();
        if kind == ImageChangeKind::Content {
            after.animation_source = None;
            after.logical_dimensions = None;
        }
        edit(&mut after);
        if kind == ImageChangeKind::Content {
            after.pending_icon_dimensions = self.pending_icon_dimensions(&after)?;
        }
        after.measure()?;
        if kind != ImageChangeKind::Content && after == *before {
            return Ok(());
        }
        let after = Rc::new(after);
        self.inner.snapshot.replace(after.clone());
        match source {
            Some(ImageLiveSource::IconSet(set)) => {
                self.inner.icon_set.replace(Some(set));
                self.inner.animation.replace(None);
            }
            Some(ImageLiveSource::Animation(animation)) => {
                self.inner.animation.replace(Some(animation));
                self.inner.icon_set.replace(None);
            }
            None if kind == ImageChangeKind::Content => {
                self.inner.animation.replace(None);
                self.inner.icon_set.replace(None);
            }
            None => {}
        }
        let notifications = self.property_notifications(kind, &before, &after);
        let resize = if matches!(
            kind,
            ImageChangeKind::RasterFrame
                | ImageChangeKind::Capture
                | ImageChangeKind::AnimationFrame
        ) {
            Ok(())
        } else {
            self.widget().queue_resize()
        };
        // A capture consumes these pixels immediately. Scheduling another draw here would
        // make fractional resampling perpetually repaint even when the source is unchanged.
        let redraw = resize.and_then(|()| {
            if kind == ImageChangeKind::Capture {
                Ok(())
            } else {
                self.widget().queue_draw()
            }
        });
        if let Err(error) = redraw {
            self.keep_error(error.into());
        }
        if kind == ImageChangeKind::Content {
            if let Err(error) = self.synchronize_animation() {
                self.keep_error(error);
            }
        }
        {
            // The GTK setters notify inside one freeze; the widget batch thaws first.
            let _freeze = self.widget().freeze_notify();
            for notification in &notifications {
                self.widget().notify_property(notification.property.name());
            }
        }
        for notification in notifications {
            self.inner.properties.emit(&notification);
        }
        Ok(())
    }

    /// Store a failure from layout, drawing or animation for take_runtime_error.
    fn keep_error(&self, error: ImageError) {
        self.inner.runtime_error.replace(Some(error));
    }

    pub fn take_runtime_error(&self) -> Option<ImageError> {
        self.inner.runtime_error.borrow_mut().take()
    }

    pub fn icon_sizes(&self) -> IconSizes {
        self.inner.icon_sizes.clone()
    }

    pub fn icon_factories(&self) -> IconFactories {
        self.inner.icon_factories.borrow().clone()
    }

    pub fn set_icon_factories(&self, factories: &IconFactories) -> Result<(), ImageError> {
        self.inner.icon_factories.replace(factories.clone());
        Ok(self.widget().queue_draw()?)
    }

    pub fn set_icon_provider(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<(), ImageError> {
        self.inner.icon_provider.replace(provider);
        Ok(self.widget().queue_draw()?)
    }

    pub fn icon_provider(&self) -> Option<Rc<dyn ImageIconProvider>> {
        self.inner.icon_provider.borrow().clone()
    }

    /// Requested icon pixels: a nonnegative pixel size wins over the semantic icon size.
    fn icon_dimensions(&self, snapshot: &ImageSnapshot) -> Result<(u32, u32), ImageError> {
        if snapshot.pixel_size >= 0 {
            let size = (snapshot.pixel_size as u32).max(1);
            PixelDimensions::new(size, size)?;
            return Ok((size, size));
        }
        let (width, height) = self
            .inner
            .icon_sizes
            .lookup(snapshot.icon_size)
            .ok_or(ImageError::InvalidSource)?;
        let dimensions = icon_dimensions(width, height)?;
        Ok((dimensions.width(), dimensions.height()))
    }

    /// Space reserved for an icon before its pixels are resolved; stock icons ignore pixel size.
    fn pending_icon_dimensions(
        &self,
        snapshot: &ImageSnapshot,
    ) -> Result<Option<PixelDimensions>, ImageError> {
        let Some(ImageOrigin::Icon(icon)) = &snapshot.origin else {
            return Ok(None);
        };
        let mut sizing = snapshot.clone();
        if matches!(icon, ImageIcon::Stock(_)) {
            sizing.pixel_size = IMAGE_DEFAULT_PIXEL_SIZE;
        }
        if sizing.pixel_size < 0 && self.inner.icon_sizes.lookup(sizing.icon_size).is_none() {
            return Ok(None);
        }
        let (width, height) = self.icon_dimensions(&sizing)?;
        Ok(Some(PixelDimensions::new(width, height)?))
    }

    /// GtkIconHelper: pixel sizes force the size, symbolic icons take the style color, stock ids
    /// try factories first, and failures show image-missing (cause kept for take_runtime_error).
    fn resolve_icon(
        &self,
        icon: &ImageIcon,
        policy: &ImageSnapshot,
    ) -> Result<Arc<ImagePixels>, ImageError> {
        let mut sizing = policy.clone();
        if matches!(icon, ImageIcon::Stock(_)) {
            sizing.pixel_size = IMAGE_DEFAULT_PIXEL_SIZE;
        }
        let (width, height) = self.icon_dimensions(&sizing)?;
        if let ImageIcon::Stock(id) = icon {
            let set = self.inner.icon_factories.borrow().lookup_default(id);
            if let Some(set) = set {
                return self.resolve_icon_set(&set, policy);
            }
        }
        let provider = self.effective_icon_provider()?;
        let request = ImageIconRequest {
            icon: icon.clone(),
            semantic_size: policy.icon_size,
            width,
            height,
            use_fallback: policy.use_fallback,
            force_size: sizing.pixel_size >= 0,
            symbolic: self.symbolic_colors(),
        };
        let pixels =
            self.load_icon_or_missing(provider.as_ref(), &request, ScaleFactor::default())?;
        if request.force_size {
            return fit_icon_pixels(pixels, width.min(height), false);
        }
        Ok(pixels)
    }

    fn resolve_icon_for_scale(
        &self,
        icon: &ImageIcon,
        policy: &ImageSnapshot,
        logical: PixelDimensions,
        scale: ScaleFactor,
    ) -> Result<Arc<ImagePixels>, ImageError> {
        let provider = self.effective_icon_provider()?;
        let request = ImageIconRequest {
            icon: icon.clone(),
            semantic_size: policy.icon_size,
            width: logical.width(),
            height: logical.height(),
            use_fallback: policy.use_fallback,
            force_size: true,
            symbolic: self.symbolic_colors(),
        };
        let pixels = self.load_icon_or_missing(provider.as_ref(), &request, scale)?;
        let dimensions = scaled_icon_dimensions(logical, scale)?;
        scale_icon_pixels(pixels, dimensions.width(), dimensions.height())
    }

    fn load_icon_or_missing(
        &self,
        provider: &dyn ImageIconProvider,
        request: &ImageIconRequest,
        scale: ScaleFactor,
    ) -> Result<Arc<ImagePixels>, ImageError> {
        let failed = match self.load_icon_request(provider, request, scale) {
            Ok(Some(pixels)) => return Ok(pixels),
            failed => failed,
        };
        let missing = ImageIconRequest {
            icon: ImageIcon::Name(Arc::from(crate::icon_theme::MISSING_IMAGE_ICON)),
            use_fallback: true,
            symbolic: None,
            ..request.clone()
        };
        match provider.load_for_scale(&missing, scale) {
            Ok(Some(pixels)) => {
                if let Err(error) = failed {
                    self.keep_error(error);
                }
                Ok(pixels)
            }
            _ => failed.and_then(|_| Err(ImageError::MissingIcon)),
        }
    }

    /// The explicit provider, else the icon theme of the containing window's environment.
    fn effective_icon_provider(&self) -> Result<Rc<dyn ImageIconProvider>, ImageError> {
        if let Some(provider) = self.icon_provider() {
            return Ok(provider);
        }
        let window = self.widget().containing_window()?;
        let window = window.ok_or(ImageError::MissingIconProvider)?;
        Ok(Rc::new(window.environment().icon_theme()))
    }

    // The widget's current style color, with the default success/warning/error palette.
    fn symbolic_colors(&self) -> Option<crate::icon_theme::IconSymbolicColors> {
        let context = self.widget().get_style_context().ok()?;
        let foreground = context.get_color(context.get_state()).ok()?;
        Some(crate::icon_theme::IconSymbolicColors {
            foreground,
            success: None,
            warning: None,
            error: None,
        })
    }

    /// Ask the provider; themed lists try each name, and file or bytes icons the provider does
    /// not handle decode directly at natural size capped by the request.
    fn load_icon_request(
        &self,
        provider: &dyn ImageIconProvider,
        request: &ImageIconRequest,
        scale: ScaleFactor,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        let ImageIcon::Gicon(gicon) = &request.icon else {
            return self.resolve_named_icon(provider, request.clone(), scale);
        };
        if let Some(pixels) = provider.load_for_scale(request, scale)? {
            return Ok(Some(pixels));
        }
        let pixels = match gicon.as_ref() {
            ImageGicon::Custom(_) => return Ok(None),
            ImageGicon::Themed(names) => {
                for name in names.iter() {
                    let named = ImageIconRequest {
                        icon: ImageIcon::Name(name.clone()),
                        ..request.clone()
                    };
                    if let Some(pixels) = self.resolve_named_icon(provider, named, scale)? {
                        return Ok(Some(pixels));
                    }
                }
                return Ok(None);
            }
            ImageGicon::File(path) => load_icon_file_pixels(path)?,
            ImageGicon::Bytes { bytes, .. } => decode_icon_bytes(bytes)?,
        };
        let dimensions =
            scaled_icon_dimensions(PixelDimensions::new(request.width, request.height)?, scale)?;
        let side = dimensions.width().min(dimensions.height());
        fit_icon_pixels(pixels, side, !request.force_size).map(Some)
    }

    /// With use-fallback, named icons retry with their last dash-separated component removed,
    /// as GTK icon fallback does.
    fn resolve_named_icon(
        &self,
        provider: &dyn ImageIconProvider,
        mut request: ImageIconRequest,
        scale: ScaleFactor,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        loop {
            if let Some(pixels) = provider.load_for_scale(&request, scale)? {
                return Ok(Some(pixels));
            }
            let shorter = match &request.icon {
                ImageIcon::Name(name) if request.use_fallback => name
                    .rfind('-')
                    .filter(|index| *index > 0)
                    .map(|index| Arc::from(&name[..index])),
                _ => None,
            };
            let Some(shorter) = shorter else {
                return Ok(None);
            };
            request.icon = ImageIcon::Name(shorter);
        }
    }

    pub fn new_from_icon_name(
        name: Option<&str>,
        size: IconSize,
        provider: Rc<dyn ImageIconProvider>,
    ) -> Result<Self, ImageError> {
        Self::built(Some(provider), |image| image.set_from_icon_name(name, size))
    }

    pub fn new_from_gicon(
        icon: Option<Arc<ImageGicon>>,
        size: IconSize,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<Self, ImageError> {
        Self::built(provider, |image| image.set_from_gicon(icon, size))
    }

    pub fn new_from_stock(
        stock: Option<&str>,
        size: IconSize,
        provider: Rc<dyn ImageIconProvider>,
    ) -> Result<Self, ImageError> {
        Self::built(Some(provider), |image| image.set_from_stock(stock, size))
    }

    pub fn new_from_icon_set(
        set: Option<IconSet>,
        size: IconSize,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<Self, ImageError> {
        Self::built(provider, |image| image.set_from_icon_set(set, size))
    }

    fn icon_of(
        &self,
        select: impl Fn(&ImageIcon) -> Option<Arc<str>>,
    ) -> (Option<Arc<str>>, IconSize) {
        let snapshot = self.snapshot();
        let icon = match &snapshot.origin {
            Some(ImageOrigin::Icon(icon)) => select(icon),
            _ => None,
        };
        (icon, snapshot.icon_size)
    }

    pub fn get_icon_name(&self) -> (Option<Arc<str>>, IconSize) {
        self.icon_of(|icon| match icon {
            ImageIcon::Name(name) => Some(name.clone()),
            _ => None,
        })
    }

    pub fn get_stock(&self) -> (Option<Arc<str>>, IconSize) {
        self.icon_of(|icon| match icon {
            ImageIcon::Stock(stock) => Some(stock.clone()),
            _ => None,
        })
    }

    pub fn get_gicon(&self) -> (Option<Arc<ImageGicon>>, IconSize) {
        let snapshot = self.snapshot();
        let icon = match &snapshot.origin {
            Some(ImageOrigin::Icon(ImageIcon::Gicon(icon))) => Some(icon.clone()),
            _ => None,
        };
        (icon, snapshot.icon_size)
    }

    pub fn get_icon_set(&self) -> (Option<IconSet>, IconSize) {
        let snapshot = self.snapshot();
        (self.icon_set_of(&snapshot), snapshot.icon_size)
    }

    fn icon_set_of(&self, snapshot: &ImageSnapshot) -> Option<IconSet> {
        (snapshot.origin == Some(ImageOrigin::IconSet))
            .then(|| self.inner.icon_set.borrow().clone())
            .flatten()
    }

    fn animation_of(&self, snapshot: &ImageSnapshot) -> Option<Arc<ImageAnimation>> {
        (snapshot.origin == Some(ImageOrigin::Animation))
            .then(|| self.inner.animation.borrow().clone())
            .flatten()
    }

    pub fn get_pixbuf(&self) -> Option<Arc<ImagePixels>> {
        (self.storage_type() == ImageStorageType::Pixels)
            .then(|| self.pixels())
            .flatten()
    }

    pub fn set_from_pixbuf(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), ImageError> {
        if pixels.is_none() {
            return self.clear_from(&[ImageProperty::Pixels]);
        }
        self.set_from_pixels(pixels)
    }

    /// gtk_image_set_from_*(NULL): the image clears, then the setter notifies its properties.
    fn clear_from(&self, setter: &'static [ImageProperty]) -> Result<(), ImageError> {
        self.inner.null_setter.set(setter);
        let result = self.clear();
        self.inner.null_setter.set(&[]);
        result
    }

    /// gtk_image_new_from_pixbuf(NULL) is gtk_image_new plus set_from_pixbuf(NULL), whose clear
    /// resets the icon size to GTK_ICON_SIZE_INVALID.
    pub fn new_from_pixbuf(pixels: Option<Arc<ImagePixels>>) -> Self {
        match pixels {
            Some(pixels) => Self::new_from_pixels(pixels),
            None => {
                let image = Self::new();
                let _ = image.set_from_pixbuf(None);
                image
            }
        }
    }

    pub fn set_from_icon_name(&self, name: Option<&str>, size: IconSize) -> Result<(), ImageError> {
        match name {
            None => self.clear_from(&[ImageProperty::IconName, ImageProperty::IconSize]),
            Some("") => {
                self.set_empty_icon(size, &[ImageProperty::IconName, ImageProperty::IconSize])
            }
            Some(name) => {
                validate_image_icon_name(name)?;
                self.set_icon(ImageIcon::Name(Arc::from(name)), size)
            }
        }
    }

    pub fn set_from_gicon(
        &self,
        icon: Option<Arc<ImageGicon>>,
        size: IconSize,
    ) -> Result<(), ImageError> {
        let Some(icon) = icon else {
            return self.clear_from(&[ImageProperty::Gicon, ImageProperty::IconSize]);
        };
        if let ImageGicon::Themed(names) = icon.as_ref() {
            for name in names.iter() {
                validate_image_icon_name(name)?;
            }
        }
        self.set_icon(ImageIcon::Gicon(icon), size)
    }

    pub fn set_from_stock(&self, stock: Option<&str>, size: IconSize) -> Result<(), ImageError> {
        match stock {
            None => self.clear_from(&[ImageProperty::Stock, ImageProperty::IconSize]),
            Some("") => self.set_empty_icon(size, &[ImageProperty::Stock, ImageProperty::IconSize]),
            Some(stock) => {
                validate_image_icon_name(stock)?;
                self.set_icon(ImageIcon::Stock(Arc::from(stock)), size)
            }
        }
    }

    fn set_empty_icon(
        &self,
        size: IconSize,
        setter: &'static [ImageProperty],
    ) -> Result<(), ImageError> {
        self.inner.null_setter.set(setter);
        let result = self.edit(ImageChangeKind::Content, None, None, |snapshot| {
            snapshot.storage = ImageStorage::Empty;
            snapshot.origin = None;
            snapshot.icon_size = size;
        });
        self.inner.null_setter.set(&[]);
        result
    }

    fn set_icon(&self, icon: ImageIcon, size: IconSize) -> Result<(), ImageError> {
        self.edit(ImageChangeKind::Content, None, None, |snapshot| {
            snapshot.storage = ImageStorage::Empty;
            snapshot.origin = Some(ImageOrigin::Icon(icon));
            snapshot.icon_size = size;
        })
    }

    fn resolve_icon_set(
        &self,
        set: &IconSet,
        policy: &ImageSnapshot,
    ) -> Result<Arc<ImagePixels>, ImageError> {
        let context = self
            .widget()
            .get_style_context()
            .map_err(|error| ImageError::Style(Box::new(error)))?;
        let provider = self.effective_icon_provider().ok();
        let services = IconRenderServices::new(&self.inner.icon_sizes, provider.as_deref());
        set.render_icon_pixbuf(&context, policy.icon_size, &services)
            .map_err(|error| ImageError::IconRender(Box::new(error)))
    }

    fn resolve_icon_set_for_scale(
        &self,
        set: &IconSet,
        policy: &ImageSnapshot,
        logical: PixelDimensions,
        scale: ScaleFactor,
    ) -> Result<Arc<ImagePixels>, ImageError> {
        let context = self
            .widget()
            .get_style_context()
            .map_err(|error| ImageError::Style(Box::new(error)))?;
        let provider = self.effective_icon_provider().ok();
        let services = IconRenderServices::new(&self.inner.icon_sizes, provider.as_deref());
        let integer = scale.numerator().div_ceil(scale.denominator()).max(1);
        let pixels = set
            .render_for_scale(&context, policy.icon_size, integer, &services)
            .map_err(|error| ImageError::IconRender(Box::new(error)))?;
        let dimensions = scaled_icon_dimensions(logical, scale)?;
        scale_icon_pixels(pixels, dimensions.width(), dimensions.height())
    }

    /// Render the icon set now and keep the set for later size changes.
    pub fn set_from_icon_set(
        &self,
        set: Option<IconSet>,
        size: IconSize,
    ) -> Result<(), ImageError> {
        let Some(set) = set else {
            return self.clear_from(&[ImageProperty::IconSet, ImageProperty::IconSize]);
        };
        let before = self.snapshot();
        let mut policy = (*before).clone();
        policy.icon_size = size;
        let pixels = self.resolve_icon_set(&set, &policy)?;
        self.edit(
            ImageChangeKind::Content,
            Some(&before),
            Some(ImageLiveSource::IconSet(set)),
            |snapshot| {
                snapshot.storage = ImageStorage::Pixels(pixels);
                snapshot.origin = Some(ImageOrigin::IconSet);
                snapshot.icon_size = size;
            },
        )
    }

    pub fn set_icon_size(&self, size: IconSize) -> Result<(), ImageError> {
        self.change_icon_policy(None, Some(size), None)
    }

    pub fn set_use_fallback(&self, value: bool) -> Result<(), ImageError> {
        self.change_icon_policy(None, None, Some(value))
    }

    /// Change pixel size, icon size or fallback; named icons drop their resolved pixels and icon
    /// sets render again.
    fn change_icon_policy(
        &self,
        pixel_size: Option<i32>,
        size: Option<IconSize>,
        fallback: Option<bool>,
    ) -> Result<(), ImageError> {
        if size.is_some_and(|size| size.0 < 0)
            || pixel_size.is_some_and(|size| size < IMAGE_DEFAULT_PIXEL_SIZE)
        {
            return Err(ImageError::InvalidSource);
        }
        let before = self.snapshot();
        let mut policy = (*before).clone();
        policy.pixel_size = pixel_size.unwrap_or(policy.pixel_size);
        policy.icon_size = size.unwrap_or(policy.icon_size);
        policy.use_fallback = fallback.unwrap_or(policy.use_fallback);
        if policy == *before {
            return Ok(());
        }
        let pixels = match self.icon_set_of(&before) {
            Some(set) => Some(self.resolve_icon_set(&set, &policy)?),
            None => None,
        };
        let pending = self.pending_icon_dimensions(&policy)?;
        self.edit(ImageChangeKind::Layout, Some(&before), None, |snapshot| {
            snapshot.pixel_size = policy.pixel_size;
            snapshot.icon_size = policy.icon_size;
            snapshot.use_fallback = policy.use_fallback;
            snapshot.pending_icon_dimensions = pending;
            snapshot.logical_dimensions = None;
            if matches!(snapshot.origin, Some(ImageOrigin::Icon(_))) {
                snapshot.storage = ImageStorage::Empty;
            }
            if let Some(pixels) = pixels {
                snapshot.storage = ImageStorage::Pixels(pixels);
            }
        })
    }

    pub fn new_from_animation(animation: Arc<ImageAnimation>) -> Result<Self, ImageError> {
        Self::built(None, |image| image.set_from_animation(Some(animation)))
    }

    pub fn get_animation(&self) -> Option<Arc<ImageAnimation>> {
        self.animation_of(&self.snapshot())
    }

    pub fn set_from_animation(
        &self,
        animation: Option<Arc<ImageAnimation>>,
    ) -> Result<(), ImageError> {
        let Some(animation) = animation else {
            return self.clear_from(&[ImageProperty::Animation]);
        };
        let pixels = animation.frames.first().map(|frame| frame.pixels.clone());
        self.edit(
            ImageChangeKind::Content,
            None,
            Some(ImageLiveSource::Animation(animation)),
            |snapshot| {
                snapshot.storage = pixels.map_or(ImageStorage::Empty, ImageStorage::Pixels);
                snapshot.origin = Some(ImageOrigin::Animation);
                snapshot.icon_size = IconSize::INVALID;
            },
        )
    }

    pub fn advance_animation(&self, elapsed_ns: u64) -> Result<(), ImageError> {
        let animation = self.get_animation().ok_or(ImageError::InvalidAnimation)?;
        let Some(frame) = animation.frame_at(elapsed_ns) else {
            return Ok(());
        };
        let pixels = frame.pixels.clone();
        self.edit(ImageChangeKind::AnimationFrame, None, None, |snapshot| {
            snapshot.storage = ImageStorage::Pixels(pixels)
        })
    }

    pub fn paint_animation_at(
        &self,
        elapsed_ns: u64,
        target: &mut CpuSurface,
        bounds: PixelRect,
        clip: PixelRect,
        target_profile: RgbProfile,
    ) -> Result<ImageGeometry, ImageError> {
        self.advance_animation(elapsed_ns)?;
        self.paint(target, bounds, clip, target_profile)
    }

    /// Replace the frame tick for the current animation; single-frame animations need none.
    fn synchronize_animation(&self) -> Result<(), ImageError> {
        if let Some(tick) = self.inner.animation_tick.take() {
            self.widget().remove_tick_callback(tick);
        }
        self.inner.animation_start.set(None);
        let Some(animation) = self.get_animation().filter(|a| a.frames.len() > 1) else {
            return Ok(());
        };
        let weak = self.downgrade();
        let tick = self.widget().add_tick_callback(move |frame| {
            weak.upgrade()
                .is_some_and(|image| image.animation_tick(&animation, frame))
        })?;
        self.inner.animation_tick.set(Some(tick));
        Ok(())
    }

    /// Show the frame for the elapsed frame-clock time; returns whether to keep ticking.
    /// Ticks pause while unmapped or hidden and stop for a replaced animation.
    fn animation_tick(&self, animation: &Arc<ImageAnimation>, frame: &WidgetTick) -> bool {
        if !self
            .get_animation()
            .is_some_and(|current| Arc::ptr_eq(&current, animation))
        {
            return false;
        }
        if !self.widget().get_mapped() || !self.widget().is_effectively_visible() {
            self.inner.animation_start.set(None);
            return true;
        }
        let stop = |error: ImageError| {
            self.keep_error(error);
            self.inner.animation_tick.set(None);
            false
        };
        let now = match frame.clock.get_frame_time() {
            Ok(now) => now,
            Err(_) => return stop(ImageError::Widget(WidgetError::HierarchyUnavailable)),
        };
        let start = self
            .inner
            .animation_start
            .get()
            .filter(|start| *start <= now)
            .unwrap_or(now);
        self.inner.animation_start.set(Some(start));
        let Some(elapsed) =
            (now.saturating_sub(start) as u64).checked_mul(NANOSECONDS_PER_MICROSECOND)
        else {
            return stop(ImageError::InvalidAnimation);
        };
        if let Err(error) = self.advance_animation(elapsed) {
            return stop(error);
        }
        let keep = animation.repeat || elapsed < animation.duration_ns;
        if !keep {
            self.inner.animation_tick.set(None);
        }
        keep
    }

    pub fn property(&self, property: ImageProperty) -> ImagePropertyValue {
        self.property_of(&self.snapshot(), property)
    }

    pub fn set_property(
        &self,
        property: ImageProperty,
        value: ImagePropertyValue,
    ) -> Result<(), ImageError> {
        let size = match self.snapshot().icon_size {
            IconSize::INVALID => IconSize::BUTTON,
            size => size,
        };
        use ImageProperty as P;
        use ImagePropertyValue as V;
        match (property, value) {
            (P::File, V::File(path)) => {
                self.set_from_file(path.as_deref(), PngDecodeOptions::pixbuf())
            }
            (P::Surface, V::Surface(Some(pixels))) => self.replace_content(
                ImageStorage::Pixels(pixels),
                Some(ImageOrigin::Surface),
                None,
            ),
            (P::Surface, V::Surface(None)) => self.clear_from(&[ImageProperty::Surface]),
            (P::Pixels, V::Pixels(pixels)) => self.set_from_pixbuf(pixels),
            (P::Animation, V::Animation(animation)) => self.set_from_animation(animation),
            (P::IconName, V::Text(name)) => self.set_from_icon_name(name.as_deref(), size),
            (P::Gicon, V::Gicon(icon)) => self.set_from_gicon(icon, size),
            (P::Stock, V::Text(stock)) => self.set_from_stock(stock.as_deref(), size),
            (P::IconSet, V::IconSet(set)) => self.set_from_icon_set(set, size),
            (P::IconSize, V::IconSize(size)) => self.set_icon_size(size),
            (P::PixelSize, V::Integer(size)) => self.set_pixel_size(size),
            (P::UseFallback, V::Bool(value)) => self.set_use_fallback(value),
            _ => Err(ImageError::WrongProperty),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&ImagePropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.properties.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.inner.properties.disconnect(id)
    }

    fn property_of(&self, snapshot: &ImageSnapshot, property: ImageProperty) -> ImagePropertyValue {
        use ImagePropertyValue as V;
        let icon = match &snapshot.origin {
            Some(ImageOrigin::Icon(icon)) => Some(icon),
            _ => None,
        };
        match property {
            ImageProperty::Surface => V::Surface(
                (snapshot.origin == Some(ImageOrigin::Surface))
                    .then(|| snapshot.storage.pixels().cloned())
                    .flatten(),
            ),
            ImageProperty::File => V::File(match snapshot.loaded_from() {
                Some(ImageOrigin::File(path)) => Some(path.clone()),
                _ => None,
            }),
            ImageProperty::Resource => V::Text(match snapshot.loaded_from() {
                Some(ImageOrigin::Resource(path)) => Some(Arc::from(path.as_str())),
                _ => None,
            }),
            ImageProperty::Pixels => V::Pixels(
                (snapshot.storage_type() == ImageStorageType::Pixels)
                    .then(|| snapshot.storage.pixels().cloned())
                    .flatten(),
            ),
            ImageProperty::Animation => V::Animation(self.animation_of(snapshot)),
            ImageProperty::IconName => V::Text(match icon {
                Some(ImageIcon::Name(name)) => Some(name.clone()),
                _ => None,
            }),
            ImageProperty::Gicon => V::Gicon(match icon {
                Some(ImageIcon::Gicon(icon)) => Some(icon.clone()),
                _ => None,
            }),
            ImageProperty::Stock => V::Text(match icon {
                Some(ImageIcon::Stock(stock)) => Some(stock.clone()),
                _ => None,
            }),
            ImageProperty::IconSet => V::IconSet(self.icon_set_of(snapshot)),
            ImageProperty::IconSize => V::IconSize(snapshot.icon_size),
            ImageProperty::PixelSize => V::Integer(snapshot.pixel_size),
            ImageProperty::StorageType => V::Storage(snapshot.storage_type()),
            ImageProperty::UseFallback => V::Bool(snapshot.use_fallback),
        }
    }

    /// GTK's notify queue: gtk_image_reset's names (no surface), then the setter's own names;
    /// the widget freeze emits each once, newest first. Policy edits notify what changed.
    fn property_notifications(
        &self,
        kind: ImageChangeKind,
        before: &ImageSnapshot,
        after: &ImageSnapshot,
    ) -> Vec<ImagePropertyNotification> {
        use ImageProperty as P;
        let mut queue: Vec<ImageProperty> = Vec::new();
        if kind == ImageChangeKind::Content {
            if before.storage_type() != ImageStorageType::Empty {
                queue.push(P::StorageType);
            }
            queue.push(P::IconSize);
            queue.extend(match before.storage_type() {
                ImageStorageType::Pixels => Some(P::Pixels),
                ImageStorageType::Stock => Some(P::Stock),
                ImageStorageType::IconSet => Some(P::IconSet),
                ImageStorageType::Animation => Some(P::Animation),
                ImageStorageType::IconName => Some(P::IconName),
                ImageStorageType::Gicon => Some(P::Gicon),
                ImageStorageType::Surface | ImageStorageType::Empty => None,
            });
            match before.loaded_from() {
                Some(ImageOrigin::File(_)) => queue.push(P::File),
                Some(ImageOrigin::Resource(_)) => queue.push(P::Resource),
                _ => {}
            }
            let setter: &[ImageProperty] = match &after.origin {
                Some(ImageOrigin::Icon(ImageIcon::Name(_))) => &[P::IconName, P::IconSize],
                Some(ImageOrigin::Icon(ImageIcon::Stock(_))) => &[P::Stock, P::IconSize],
                Some(ImageOrigin::Icon(ImageIcon::Gicon(_))) => &[P::Gicon, P::IconSize],
                Some(ImageOrigin::IconSet) => &[P::IconSet, P::IconSize],
                Some(ImageOrigin::Animation) => &[P::Animation],
                Some(ImageOrigin::Surface) => &[P::Surface],
                Some(_) => &[P::Pixels],
                None => self.inner.null_setter.get(),
            };
            queue.extend_from_slice(setter);
        } else {
            if before.icon_size != after.icon_size {
                queue.push(P::IconSize);
            }
            if before.pixel_size != after.pixel_size {
                queue.push(P::PixelSize);
            }
            if before.use_fallback != after.use_fallback {
                queue.push(P::UseFallback);
            }
        }
        let mut properties: Vec<ImageProperty> = Vec::new();
        for property in queue {
            if !properties.contains(&property) {
                properties.push(property);
            }
        }
        properties
            .into_iter()
            .map(|property| ImagePropertyNotification {
                property,
                value: self.property_of(after, property),
            })
            .collect()
    }
}

fn icon_dimensions(width: i32, height: i32) -> Result<PixelDimensions, ImageError> {
    let side = |value: i32| u32::try_from(value).map_err(|_| ImageError::SizeOverflow);
    Ok(PixelDimensions::new(side(width)?, side(height)?)?)
}

fn validate_image_icon_name(name: &str) -> Result<(), ImageError> {
    if name.is_empty() || name.contains('\0') {
        Err(ImageError::InvalidSource)
    } else {
        Ok(())
    }
}

/// Scale so the longest side equals side, keeping aspect; with cap, never enlarge.
pub(crate) fn scaled_icon_dimensions(
    logical: PixelDimensions,
    scale: ScaleFactor,
) -> Result<PixelDimensions, ImageError> {
    let physical = scale
        .damage_rect(logical.bounds())
        .map_err(|_| ImageError::SizeOverflow)?;
    Ok(PixelDimensions::new(physical.width(), physical.height())?)
}

fn fit_icon_pixels(
    pixels: Arc<ImagePixels>,
    side: u32,
    cap: bool,
) -> Result<Arc<ImagePixels>, ImageError> {
    let dimensions = pixels.dimensions();
    let longest = dimensions.width().max(dimensions.height());
    if longest == side || (cap && longest < side) {
        return Ok(pixels);
    }
    let fit = |value: u32| (u64::from(value) * u64::from(side) / u64::from(longest)).max(1) as u32;
    scale_icon_pixels(pixels, fit(dimensions.width()), fit(dimensions.height()))
}

// Icon filter follows gdk-pixbuf2.44.4 pixops.c (Red Hat, Inc., 2000, LGPL-2.0-or-later): 16
// subpixel phases, 16-bit weights, area reduction, bilinear magnification.
pub(crate) fn scale_icon_pixels(
    pixels: Arc<ImagePixels>,
    width: u32,
    height: u32,
) -> Result<Arc<ImagePixels>, ImageError> {
    let dimensions = PixelDimensions::new(width, height)?;
    if pixels.dimensions() == dimensions {
        return Ok(pixels);
    }
    let source = pixels.dimensions();
    let scale = [
        f64::from(width) / f64::from(source.width()),
        f64::from(height) / f64::from(source.height()),
    ];
    scale_icon_pixels_pass(pixels, dimensions, scale)
}

struct IconScaleAxis {
    taps: usize,
    offset: i64,
    step: i64,
    weights: Vec<f64>,
}

impl IconScaleAxis {
    fn new(scale: f64) -> Result<Self, ImageError> {
        let taps = if scale > 1.0 {
            2
        } else {
            (1.0 + 1.0 / scale).ceil() as usize
        };
        let mut weights = Vec::with_capacity(taps * IMAGE_SCALE_PHASES);
        for phase in 0..IMAGE_SCALE_PHASES {
            let x = phase as f64 / IMAGE_SCALE_PHASES as f64;
            let end = x + 1.0 / scale;
            for tap in 0..taps {
                let i = tap as f64;
                let weight = if scale > 1.0 {
                    ((if tap == 0 { 1.0 - x } else { x }) / scale) * scale
                } else if i < x {
                    if i + 1.0 > x {
                        ((i + 1.0).min(end) - x) * scale
                    } else {
                        0.0
                    }
                } else if end > i {
                    ((i + 1.0).min(end) - i) * scale
                } else {
                    0.0
                };
                weights.push(weight);
            }
        }
        let offset = if scale > 1.0 {
            (0.5 * (1.0 / scale - 1.0) * IMAGE_SCALE_ONE as f64).floor() as i64
        } else {
            0
        };
        let step = (IMAGE_SCALE_ONE as f64 / scale) as i64;
        if step <= 0 {
            return Err(ImageError::SizeOverflow);
        }
        Ok(Self {
            taps,
            offset,
            step,
            weights,
        })
    }

    fn position(&self, output: u32) -> (i64, usize) {
        let fixed = i64::from(output) * self.step + self.offset;
        (
            fixed >> IMAGE_SCALE_SHIFT,
            ((fixed >> (IMAGE_SCALE_SHIFT - IMAGE_SCALE_PHASE_BITS))
                & (IMAGE_SCALE_PHASES as i64 - 1)) as usize,
        )
    }
}

/// Fixed-point 2D weights per subpixel phase, corrected to sum to one as pixops does.
fn icon_scale_weights(x: &IconScaleAxis, y: &IconScaleAxis) -> Vec<u32> {
    let taps = x.taps * y.taps;
    let mut weights = Vec::with_capacity(taps * IMAGE_SCALE_PHASES * IMAGE_SCALE_PHASES);
    for py in 0..IMAGE_SCALE_PHASES {
        for px in 0..IMAGE_SCALE_PHASES {
            let first = weights.len();
            let mut total = 0_i64;
            for iy in 0..y.taps {
                for ix in 0..x.taps {
                    let weight = (x.weights[px * x.taps + ix]
                        * y.weights[py * y.taps + iy]
                        * IMAGE_SCALE_ONE as f64
                        + 0.5) as u32;
                    total += i64::from(weight);
                    weights.push(weight);
                }
            }
            let correction = IMAGE_SCALE_ONE - total;
            let mut remaining = correction;
            let mut divisor = 1;
            let mut change = correction;
            while change != 0 && remaining != 0 {
                for weight in weights[first..].iter_mut().rev() {
                    if change == 0 || remaining == 0 {
                        break;
                    }
                    if i64::from(*weight) + change >= 0 {
                        *weight = (i64::from(*weight) + change) as u32;
                        remaining -= change;
                        if (remaining > 0 && remaining < change)
                            || (remaining < 0 && remaining > change)
                        {
                            change = remaining;
                        }
                    }
                }
                divisor += 1;
                change = correction / divisor;
            }
        }
    }
    weights
}

fn scale_icon_pixels_pass(
    mut pixels: Arc<ImagePixels>,
    dimensions: PixelDimensions,
    mut scale: [f64; 2],
) -> Result<Arc<ImagePixels>, ImageError> {
    if scale
        .iter()
        .any(|scale| !scale.is_finite() || *scale <= 0.0)
    {
        return Err(ImageError::InvalidSource);
    }
    // Extreme reductions use GTK's default two-step policy. Pass the remaining
    // floating scale through, rather than reconstructing it from rounded sizes.
    let filter_taps = scale.map(|scale| (1.0 + 1.0 / scale).ceil());
    if filter_taps[0] * filter_taps[1] > IMAGE_SCALE_TWO_STEP_TAPS as f64 {
        let source = pixels.dimensions();
        let prescale = scale.map(f64::sqrt);
        let temporary = PixelDimensions::new(
            (f64::from(source.width()) * prescale[0]).round_ties_even() as u32,
            (f64::from(source.height()) * prescale[1]).round_ties_even() as u32,
        )?;
        pixels = scale_icon_pixels_pass(pixels, temporary, prescale)?;
        for (remaining, first) in scale.iter_mut().zip(prescale) {
            *remaining /= first;
        }
    }
    let x_axis = IconScaleAxis::new(scale[0])?;
    let y_axis = IconScaleAxis::new(scale[1])?;
    let taps = x_axis.taps * y_axis.taps;
    let weights = icon_scale_weights(&x_axis, &y_axis);
    let source = pixels.surface();
    let source_size = source.dimensions();
    let rgba = pixels.channels() == ImagePixelChannels::Rgba;
    let mut surface = CpuSurface::new(dimensions, crate::surface::RgbaPixel::TRANSPARENT)?;
    for y in 0..dimensions.height() {
        let (start_y, phase_y) = y_axis.position(y);
        for x in 0..dimensions.width() {
            let (start_x, phase_x) = x_axis.position(x);
            let first = (phase_y * IMAGE_SCALE_PHASES + phase_x) * taps;
            let mut channels = [0_u64; IMAGE_RGB_CHANNEL_COUNT];
            let mut coverage = 0_u64;
            for iy in 0..y_axis.taps {
                let sy = (start_y + iy as i64).clamp(0, i64::from(source_size.height()) - 1) as u32;
                for ix in 0..x_axis.taps {
                    let sx =
                        (start_x + ix as i64).clamp(0, i64::from(source_size.width()) - 1) as u32;
                    let sample = source.pixel(sx, sy).ok_or(SurfaceError::OutOfBounds)?;
                    let mut weight = u64::from(weights[first + iy * x_axis.taps + ix]);
                    if rgba {
                        weight *= u64::from(sample.alpha);
                        coverage += weight;
                    }
                    for (total, component) in
                        channels
                            .iter_mut()
                            .zip([sample.red, sample.green, sample.blue])
                    {
                        *total += weight * u64::from(component);
                    }
                }
            }
            let interior =
                start_x >= 0 && start_x + x_axis.taps as i64 <= i64::from(source_size.width());
            let channels = channels.map(|channel| {
                if rgba {
                    if coverage == IMAGE_SCALE_OPAQUE_COVERAGE {
                        (channel / IMAGE_SCALE_OPAQUE_COVERAGE) as u8
                    } else if coverage != 0 {
                        (channel as f64 * (1.0 / coverage as f64)) as u8
                    } else {
                        0
                    }
                } else if !interior {
                    ((channel * u64::from(u8::MAX) + IMAGE_SCALE_EDGE_BIAS)
                        >> IMAGE_SCALE_EDGE_SHIFT) as u8
                } else {
                    let bias = if x_axis.taps == 2 && y_axis.taps == 2 {
                        IMAGE_SCALE_ONE as u64 / 2
                    } else {
                        IMAGE_SCALE_ONE as u64 - 1
                    };
                    ((channel + bias) >> IMAGE_SCALE_SHIFT) as u8
                }
            });
            let alpha = if rgba {
                (coverage >> IMAGE_SCALE_SHIFT) as u8
            } else {
                u8::MAX
            };
            surface.set_pixel(
                x,
                y,
                crate::surface::RgbaPixel::new(channels[0], channels[1], channels[2], alpha),
            )?;
        }
    }
    Ok(Arc::new(ImagePixels::new_with_channels(
        surface,
        pixels.profile(),
        pixels.channels(),
    )?))
}

pub(crate) fn load_icon_file_pixels(path: &Path) -> Result<Arc<ImagePixels>, ImageError> {
    load_image_file_pixels(path, PngDecodeOptions::pixbuf())
}

/// Decode owned pixels without constructing or mutating an Image widget; animations yield
/// their first frame, as gdk_pixbuf_new_from_file does.
pub fn load_image_file_pixels(
    path: &Path,
    options: PngDecodeOptions,
) -> Result<Arc<ImagePixels>, ImageError> {
    Ok(decode_file(path, options)?)
}

fn decode_file(path: &Path, options: PngDecodeOptions) -> Result<Arc<ImagePixels>, DecodeFailure> {
    Ok(decode_file_image(path, options)?.first_frame())
}

fn decode_file_image(
    path: &Path,
    options: PngDecodeOptions,
) -> Result<DecodedImage, DecodeFailure> {
    let bytes = read_image_bytes(File::open(path)?, options)?;
    decode_image(&bytes, options)
}

/// A decoded image file; GdkPixbuf animations with one frame are static images.
#[derive(Clone, Debug)]
pub enum DecodedImage {
    Static(Arc<ImagePixels>),
    Animated(Arc<ImageAnimation>),
}

impl DecodedImage {
    pub fn first_frame(&self) -> Arc<ImagePixels> {
        match self {
            Self::Static(pixels) => pixels.clone(),
            Self::Animated(animation) => animation.frames[0].pixels.clone(),
        }
    }
}

/// Sniffs PNG, GdkPixdata, JPEG, GIF, XPM and SVG like the GdkPixbuf loader registry; SVG
/// renders at its intrinsic size rounded to whole pixels. Other formats are UnknownFormat.
pub fn decode_image_bytes(
    bytes: &[u8],
    options: PngDecodeOptions,
) -> Result<DecodedImage, ImageError> {
    Ok(decode_image(bytes, options)?)
}

pub(crate) fn decode_image(
    bytes: &[u8],
    options: PngDecodeOptions,
) -> Result<DecodedImage, DecodeFailure> {
    let limit = options.max_decoded_bytes;
    let pixels = if bytes.starts_with(&PNG_SIGNATURE_BYTES) {
        ImagePixels::decode_png(bytes, options)?
    } else if bytes.starts_with(PIXDATA_SIGNATURE) {
        let options = PixdataDecodeOptions {
            max_bytes: options.max_bytes,
            max_decoded_bytes: options.max_decoded_bytes,
            profile: options.unmarked_profile,
        };
        ImagePixels::decode_pixdata(bytes, options)?
    } else if crate::jpeg::is_jpeg(bytes) {
        crate::jpeg::decode_jpeg(bytes, limit).map_err(DecodeFailure::Jpeg)?
    } else if crate::gif::is_gif(bytes) {
        return Ok(
            match crate::gif::decode_gif(bytes, limit).map_err(DecodeFailure::Gif)? {
                crate::gif::GifImage::Static(pixels) => DecodedImage::Static(pixels),
                crate::gif::GifImage::Animated(animation) => DecodedImage::Animated(animation),
            },
        );
    } else if crate::xpm::is_xpm(bytes) {
        crate::xpm::decode_xpm(bytes, limit).map_err(DecodeFailure::Xpm)?
    } else if crate::svg::is_svg(bytes) {
        let document = crate::svg::SvgDocument::parse(bytes).map_err(DecodeFailure::Svg)?;
        let (width, height) = document.intrinsic_size();
        let side = |value: f64| ((value + SVG_PIXEL_ROUNDING).floor() as u32).max(1);
        document
            .render(side(width), side(height), None)
            .map_err(DecodeFailure::Svg)?
    } else {
        return Err(DecodeFailure::UnknownFormat);
    };
    Ok(DecodedImage::Static(Arc::new(pixels)))
}

/// Theme and loadable icon bytes: GdkPixbuf stream semantics, first frame of animations.
pub(crate) fn decode_icon_bytes(bytes: &[u8]) -> Result<Arc<ImagePixels>, DecodeFailure> {
    Ok(decode_image(bytes, PngDecodeOptions::pixbuf())?.first_frame())
}

/// Read a resource image of any decodable format; names are absolute, as in GResource.
pub fn load_image_resource_pixels(
    resource: &str,
    provider: &(impl ImageResourceProvider + ?Sized),
    options: PngDecodeOptions,
) -> Result<Arc<ImagePixels>, ImageError> {
    Ok(load_image_resource(resource, provider, options)?.first_frame())
}

fn load_image_resource(
    resource: &str,
    provider: &(impl ImageResourceProvider + ?Sized),
    options: PngDecodeOptions,
) -> Result<DecodedImage, ImageError> {
    if !resource.starts_with('/') || resource.contains('\0') {
        return Err(ImageError::InvalidSource);
    }
    let bytes = read_image_bytes(provider.open(resource)?, options)?;
    Ok(decode_image(&bytes, options)?)
}

fn image_request(pixels: u32, padding: u32) -> Result<u32, ImageError> {
    padding
        .checked_mul(IMAGE_PADDING_EDGES)
        .and_then(|padding| padding.checked_add(pixels))
        .filter(|request| *request <= MAX_PIXEL_COUNT)
        .ok_or(ImageError::SizeOverflow)
}

fn image_position(
    origin: i64,
    allocation: u32,
    pixels: u32,
    padding: u32,
    alignment: ImageAlign,
) -> Result<i64, ImageError> {
    let available = i64::from(allocation) - i64::from(padding) * i64::from(IMAGE_PADDING_EDGES);
    let spare = available - i64::from(pixels);
    let offset = match alignment {
        ImageAlign::Start => 0,
        ImageAlign::Center => spare.div_euclid(i64::from(IMAGE_PADDING_EDGES)),
        ImageAlign::End => spare,
        ImageAlign::Fractional(fraction) => {
            (spare as f64 * f64::from(fraction.value())).floor() as i64
        }
    };
    origin
        .checked_add(i64::from(padding))
        .and_then(|position| position.checked_add(offset))
        .ok_or(ImageError::SizeOverflow)
}

/// Read at most max_bytes; one more byte means the source is too large.
fn read_image_bytes(
    reader: impl Read,
    options: PngDecodeOptions,
) -> Result<Vec<u8>, DecodeFailure> {
    let mut bytes = Vec::new();
    reader
        .take((options.max_bytes as u64).saturating_add(1))
        .read_to_end(&mut bytes)?;
    if bytes.len() > options.max_bytes {
        return Err(DecodeFailure::ByteLimit);
    }
    Ok(bytes)
}

/// File decoding failures in a form that can leave the decode worker thread.
#[derive(Debug)]
pub(crate) enum DecodeFailure {
    Png(PngDecodeError),
    Surface(SurfaceError),
    Io(io::Error),
    ByteLimit,
    Pixdata(PixdataDecodeError),
    Jpeg(crate::jpeg::JpegDecodeError),
    Gif(crate::gif::GifDecodeError),
    Svg(crate::svg::SvgError),
    Xpm(crate::xpm::XpmDecodeError),
    UnknownFormat,
}

impl From<PngDecodeError> for DecodeFailure {
    fn from(error: PngDecodeError) -> Self {
        Self::Png(error)
    }
}

impl From<SurfaceError> for DecodeFailure {
    fn from(error: SurfaceError) -> Self {
        Self::Surface(error)
    }
}

impl From<io::Error> for DecodeFailure {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<DecodeFailure> for ImageError {
    fn from(failure: DecodeFailure) -> Self {
        match failure {
            DecodeFailure::Png(error) => Self::Png(error),
            DecodeFailure::Surface(error) => Self::Surface(error),
            DecodeFailure::Io(error) => Self::Io(error),
            DecodeFailure::ByteLimit => Self::ByteLimit,
            DecodeFailure::Pixdata(error) => Self::Pixdata(error),
            DecodeFailure::Jpeg(error) => Self::Jpeg(error),
            DecodeFailure::Gif(error) => Self::Gif(error),
            DecodeFailure::Svg(error) => Self::Svg(error),
            DecodeFailure::Xpm(error) => Self::Xpm(error),
            DecodeFailure::UnknownFormat => Self::UnknownFormat,
        }
    }
}

/// Decoded output is Send and owns no UI state; cache it or apply via its original local guard
/// (a failed apply returns this resource). Decoding completion implies no painting.
#[derive(Debug)]
pub struct ImageLoaded {
    pub pixels: Arc<ImagePixels>,
    pub origin: ImageOrigin,
}

pub struct ImageLoadGuard {
    image: WeakImage,
    snapshot: Rc<ImageSnapshot>,
}

#[derive(Debug)]
pub struct ImageApplyError {
    pub error: ImageError,
    pub loaded: ImageLoaded,
}

impl fmt::Display for ImageApplyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for ImageApplyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

impl ImageLoadGuard {
    pub fn is_current(&self) -> bool {
        self.image
            .upgrade()
            .is_some_and(|image| image.is_current_snapshot(&self.snapshot))
    }

    /// Install loaded pixels if the image is unchanged since the guard was issued.
    pub fn apply(&self, loaded: ImageLoaded) -> Result<(), ImageApplyError> {
        let result = match self.image.upgrade() {
            None => Err(ImageError::OwnerDropped),
            Some(image) => image.replace_content(
                ImageStorage::Pixels(loaded.pixels.clone()),
                Some(loaded.origin.clone()),
                Some(&self.snapshot),
            ),
        };
        result.map_err(|error| ImageApplyError { error, loaded })
    }
}

#[derive(Debug)]
pub enum ImageDecodeSource {
    Png(Vec<u8>),
    File(PathBuf),
}

#[derive(Debug)]
pub struct ImageDecodeRequest {
    pub source: ImageDecodeSource,
    pub options: PngDecodeOptions,
}

impl ImageDecodeRequest {
    fn origin(&self) -> ImageOrigin {
        match &self.source {
            ImageDecodeSource::Png(_) => ImageOrigin::Png,
            ImageDecodeSource::File(path) => ImageOrigin::File(path.clone()),
        }
    }

    fn decode(&self) -> Result<Arc<ImagePixels>, DecodeFailure> {
        match &self.source {
            ImageDecodeSource::Png(bytes) => {
                Ok(Arc::new(ImagePixels::decode_png(bytes, self.options)?))
            }
            ImageDecodeSource::File(path) => decode_file(path, self.options),
        }
    }
}

#[derive(Debug)]
pub enum ImageWorkerError {
    Decode(ImageError),
    Closed,
    Cancelled,
    AlreadyTaken,
    WorkerPanicked,
    Spawn(io::Error),
}

impl fmt::Display for ImageWorkerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Decode(error) => write!(formatter, "image decoding failed: {error}"),
            Self::Spawn(error) => write!(formatter, "image worker creation failed: {error}"),
            error => write!(formatter, "image worker rejected: {error:?}"),
        }
    }
}

impl std::error::Error for ImageWorkerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Decode(error) => Some(error),
            Self::Spawn(error) => Some(error),
            _ => None,
        }
    }
}

type ImageDecodeResult = Result<ImageLoaded, ImageWorkerError>;

/// What the worker thread hands back; only thread-safe values cross.
enum ImageDecodeOutcome {
    Decoded(Arc<ImagePixels>),
    Failed(DecodeFailure),
    Cancelled,
    Closed,
    Panicked,
}

#[derive(Default)]
struct ImageCompletion {
    result: Option<ImageDecodeOutcome>,
    taken: bool,
    waker: Option<Waker>,
}

struct ImageDecodeJob {
    id: u64,
    request: ImageDecodeRequest,
    completion: Arc<Mutex<ImageCompletion>>,
}

struct ImageDecodeQueue {
    pending: VecDeque<ImageDecodeJob>,
    next_id: u64,
    closed: bool,
}

struct ImageWorkerShared {
    queue: Mutex<ImageDecodeQueue>,
    ready: Condvar,
}

struct ImageWorkerOwner {
    shared: Arc<ImageWorkerShared>,
}

impl Drop for ImageWorkerOwner {
    fn drop(&mut self) {
        close_image_worker(&self.shared);
    }
}

/// Persistent FIFO decode thread. Dropping the last handle cancels queued work.
#[derive(Clone)]
pub struct ImageWorker {
    owner: Arc<ImageWorkerOwner>,
}

#[derive(Clone)]
pub struct WeakImageWorker {
    owner: SyncWeak<ImageWorkerOwner>,
}

impl WeakImageWorker {
    pub fn upgrade(&self) -> Option<ImageWorker> {
        self.owner.upgrade().map(|owner| ImageWorker { owner })
    }
}

impl ImageWorker {
    pub fn new() -> Result<Self, ImageWorkerError> {
        let shared = Arc::new(ImageWorkerShared {
            queue: Mutex::new(ImageDecodeQueue {
                pending: VecDeque::new(),
                next_id: 0,
                closed: false,
            }),
            ready: Condvar::new(),
        });
        let worker = shared.clone();
        thread::Builder::new()
            .name("hex-toolkit-image-decode".to_owned())
            .spawn(move || run_image_worker(worker))
            .map_err(ImageWorkerError::Spawn)?;
        Ok(Self {
            owner: Arc::new(ImageWorkerOwner { shared }),
        })
    }

    pub fn downgrade(&self) -> WeakImageWorker {
        WeakImageWorker {
            owner: Arc::downgrade(&self.owner),
        }
    }

    /// Queue a request; no I/O or decoding happens on the calling thread.
    pub fn submit(
        &self,
        request: ImageDecodeRequest,
    ) -> Result<ImageDecodeFuture, ImageWorkerError> {
        let completion = Arc::new(Mutex::new(ImageCompletion::default()));
        let mut queue = image_lock(&self.owner.shared.queue);
        if queue.closed {
            return Err(ImageWorkerError::Closed);
        }
        let origin = request.origin();
        queue.next_id += 1;
        let id = queue.next_id;
        queue.pending.push_back(ImageDecodeJob {
            id,
            request,
            completion: completion.clone(),
        });
        drop(queue);
        self.owner.shared.ready.notify_one();
        Ok(ImageDecodeFuture {
            id,
            origin,
            shared: Arc::downgrade(&self.owner.shared),
            completion,
        })
    }

    /// Stop accepting work and cancel queued requests; a running decode still completes.
    pub fn shutdown(&self) {
        close_image_worker(&self.owner.shared);
    }
}

/// Once-owned result; dropping it cancels queued work, but running work is not interrupted.
/// Polling after the result was taken gives AlreadyTaken.
pub struct ImageDecodeFuture {
    id: u64,
    origin: ImageOrigin,
    shared: SyncWeak<ImageWorkerShared>,
    completion: Arc<Mutex<ImageCompletion>>,
}

impl ImageDecodeFuture {
    /// Remove the request from the queue and return it, if it has not started.
    pub fn cancel(&self) -> Option<ImageDecodeRequest> {
        let shared = self.shared.upgrade()?;
        let job = {
            let mut queue = image_lock(&shared.queue);
            let index = queue.pending.iter().position(|job| job.id == self.id)?;
            queue.pending.remove(index)?
        };
        finish_image_decode(&job.completion, ImageDecodeOutcome::Cancelled);
        Some(job.request)
    }
}

impl Future for ImageDecodeFuture {
    type Output = ImageDecodeResult;

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let mut completion = image_lock(&self.completion);
        if completion.taken {
            return Poll::Ready(Err(ImageWorkerError::AlreadyTaken));
        }
        match completion.result.take() {
            Some(outcome) => {
                completion.taken = true;
                Poll::Ready(match outcome {
                    ImageDecodeOutcome::Decoded(pixels) => Ok(ImageLoaded {
                        pixels,
                        origin: self.origin.clone(),
                    }),
                    ImageDecodeOutcome::Failed(failure) => {
                        Err(ImageWorkerError::Decode(failure.into()))
                    }
                    ImageDecodeOutcome::Cancelled => Err(ImageWorkerError::Cancelled),
                    ImageDecodeOutcome::Closed => Err(ImageWorkerError::Closed),
                    ImageDecodeOutcome::Panicked => Err(ImageWorkerError::WorkerPanicked),
                })
            }
            None => {
                completion.waker = Some(context.waker().clone());
                Poll::Pending
            }
        }
    }
}

impl Drop for ImageDecodeFuture {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn image_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn finish_image_decode(completion: &Mutex<ImageCompletion>, result: ImageDecodeOutcome) {
    let mut state = image_lock(completion);
    if state.taken || state.result.is_some() {
        return;
    }
    state.result = Some(result);
    let waker = state.waker.take();
    drop(state);
    if let Some(waker) = waker {
        waker.wake();
    }
}

fn close_image_worker(shared: &ImageWorkerShared) {
    let pending = {
        let mut queue = image_lock(&shared.queue);
        queue.closed = true;
        std::mem::take(&mut queue.pending)
    };
    shared.ready.notify_all();
    for job in pending {
        finish_image_decode(&job.completion, ImageDecodeOutcome::Closed);
    }
}

fn run_image_worker(shared: Arc<ImageWorkerShared>) {
    loop {
        let job = {
            let mut queue = image_lock(&shared.queue);
            loop {
                if queue.closed {
                    return;
                }
                if let Some(job) = queue.pending.pop_front() {
                    break job;
                }
                queue = shared
                    .ready
                    .wait(queue)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        };
        let ImageDecodeJob {
            request,
            completion,
            ..
        } = job;
        // A decoder panic must not end the thread with this future left pending forever.
        let result = match catch_unwind(AssertUnwindSafe(|| request.decode())) {
            Ok(Ok(pixels)) => ImageDecodeOutcome::Decoded(pixels),
            Ok(Err(failure)) => ImageDecodeOutcome::Failed(failure),
            Err(_) => ImageDecodeOutcome::Panicked,
        };
        finish_image_decode(&completion, result);
    }
}

struct ImageWidgetClass(RefCell<Weak<ImageInner>>);

impl ImageWidgetClass {
    fn image(&self) -> Option<Image> {
        self.0.borrow().upgrade().map(|inner| Image { inner })
    }

    fn request(&self, horizontal: bool) -> crate::widget_layout::WidgetAxisSize {
        let size = self.image().and_then(|image| match image.measure() {
            Ok(size) => Some(if horizontal {
                size.horizontal
            } else {
                size.vertical
            }),
            Err(error) => {
                image.keep_error(error);
                None
            }
        });
        crate::widget_layout::WidgetAxisSize {
            minimum: size.map_or(0, |axis| axis.minimum() as i32),
            natural: size.map_or(0, |axis| axis.natural() as i32),
        }
    }
}

impl WidgetClass for ImageWidgetClass {
    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.request(true)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.request(false)
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        let Some(image) = self.image() else {
            return false;
        };
        let allocation = draw.widget.allocation();
        if allocation.width <= 0 || allocation.height <= 0 {
            return false;
        }
        let result = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            allocation.width as u32,
            allocation.height as u32,
        )
        .map_err(ImageError::from)
        .and_then(|bounds| {
            let snapshot = image.prepare_snapshot()?;
            draw.context.paint_image(&snapshot, bounds).map(drop)
        });
        if let Err(error) = result {
            image.keep_error(error);
        }
        false
    }

    fn destroy(&self, widget: &WidgetState) {
        if let Some(tick) = self
            .image()
            .and_then(|image| image.inner.animation_tick.take())
        {
            widget.remove_tick_callback(tick);
        }
    }
}

impl Drop for ImageInner {
    fn drop(&mut self) {
        if let Some(handler) = self.animation_visibility.take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(handler) = self.animation_mapping.take() {
            self.widget.disconnect_mapping_changed(handler);
        }
        if let Some(tick) = self.animation_tick.take() {
            self.widget.remove_tick_callback(tick);
        }
    }
}

/// Executable Rust codecs (not native loader names) for MIME advertisement and filters: loadable
/// formats decode, writable ones save as gdk-pixbuf does (BMP, TIFF and ICO are save-only).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Xpm,
    Svg,
    Bmp,
    Tiff,
    Ico,
}

const IMAGE_FORMATS: &[ImageFormat] = &[
    ImageFormat::Png,
    ImageFormat::Jpeg,
    ImageFormat::Gif,
    ImageFormat::Xpm,
    ImageFormat::Svg,
    ImageFormat::Bmp,
    ImageFormat::Tiff,
    ImageFormat::Ico,
];
const PNG_MIME_TYPES: &[&str] = &["image/png"];
const JPEG_MIME_TYPES: &[&str] = &["image/jpeg"];
const GIF_MIME_TYPES: &[&str] = &["image/gif"];
const XPM_MIME_TYPES: &[&str] = &["image/x-xpixmap"];
const SVG_MIME_TYPES: &[&str] = &["image/svg+xml", "image/svg", "image/svg-xml"];
const BMP_MIME_TYPES: &[&str] = &["image/bmp", "image/x-bmp", "image/x-MS-bmp"];
const TIFF_MIME_TYPES: &[&str] = &["image/tiff"];
const ICO_MIME_TYPES: &[&str] = &[
    "image/x-icon",
    "image/x-ico",
    "image/x-win-bitmap",
    "image/vnd.microsoft.icon",
    "application/ico",
    "image/ico",
    "image/icon",
    "text/ico",
];

/// A failed pixbuf save: the format has no saver, or its encoder refused the pixels.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ImageFormatSaveError {
    NotWritable,
    Png(crate::png::PngEncodeError),
    Jpeg(crate::jpeg::JpegEncodeError),
    Raster(crate::image_save::ImageSaveError),
}

impl fmt::Display for ImageFormatSaveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "pixbuf save failed: {self:?}")
    }
}

impl std::error::Error for ImageFormatSaveError {}

impl ImageFormat {
    pub fn supported() -> &'static [Self] {
        IMAGE_FORMATS
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
            Self::Gif => "gif",
            Self::Xpm => "xpm",
            Self::Svg => "svg",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
            Self::Ico => "ico",
        }
    }

    pub fn mime_types(self) -> &'static [&'static str] {
        match self {
            Self::Png => PNG_MIME_TYPES,
            Self::Jpeg => JPEG_MIME_TYPES,
            Self::Gif => GIF_MIME_TYPES,
            Self::Xpm => XPM_MIME_TYPES,
            Self::Svg => SVG_MIME_TYPES,
            Self::Bmp => BMP_MIME_TYPES,
            Self::Tiff => TIFF_MIME_TYPES,
            Self::Ico => ICO_MIME_TYPES,
        }
    }

    /// gdk_pixbuf_format_is_writable: gdk-pixbuf's PNG, JPEG, BMP, TIFF and ICO savers.
    pub fn is_writable(self) -> bool {
        matches!(
            self,
            Self::Png | Self::Jpeg | Self::Bmp | Self::Tiff | Self::Ico
        )
    }

    /// Whether this crate decodes the format.
    pub fn is_loadable(self) -> bool {
        !matches!(self, Self::Bmp | Self::Tiff | Self::Ico)
    }

    /// Decodes this format only; animations yield their first frame.
    pub fn decode(
        self,
        bytes: &[u8],
        options: PngDecodeOptions,
    ) -> Result<ImagePixels, ImageError> {
        let sniffed = match self {
            Self::Png => bytes.starts_with(&PNG_SIGNATURE_BYTES),
            Self::Jpeg => crate::jpeg::is_jpeg(bytes),
            Self::Gif => crate::gif::is_gif(bytes),
            Self::Xpm => crate::xpm::is_xpm(bytes),
            Self::Svg => crate::svg::is_svg(bytes),
            Self::Bmp | Self::Tiff | Self::Ico => false,
        };
        if self == Self::Png {
            return ImagePixels::from_png(bytes, options);
        }
        if !sniffed {
            return Err(ImageError::UnknownFormat);
        }
        let pixels = decode_image_bytes(bytes, options)?.first_frame();
        Arc::try_unwrap(pixels).or_else(|shared| {
            let surface =
                CpuSurface::from_pixels(shared.dimensions(), shared.surface().pixels().to_vec())?;
            Ok(ImagePixels::new_with_channels(
                surface,
                shared.profile(),
                shared.channels(),
            )?)
        })
    }

    /// gdk_pixbuf_save_to_buffer with default options: PNG keeps alpha, JPEG uses quality 75,
    /// BMP drops alpha, TIFF keeps it as an extra sample and ICO writes 32-bit icons.
    pub fn encode(self, pixels: &ImagePixels) -> Result<Vec<u8>, ImageFormatSaveError> {
        let dimensions = pixels.dimensions();
        let srgb = || crate::image_save::srgb_pixels(pixels);
        match self {
            Self::Png => crate::png::encode_png_rgba(
                dimensions,
                pixels.surface().pixels(),
                pixels.profile(),
                crate::png::PngEncodeOptions::default(),
            )
            .map(crate::png::EncodedPng::into_bytes)
            .map_err(ImageFormatSaveError::Png),
            Self::Jpeg => {
                crate::jpeg::encode_jpeg(dimensions, &srgb(), crate::jpeg::JPEG_DEFAULT_QUALITY)
                    .map_err(ImageFormatSaveError::Jpeg)
            }
            Self::Bmp => crate::image_save::encode_bmp(dimensions, &srgb())
                .map_err(ImageFormatSaveError::Raster),
            Self::Tiff => crate::image_save::encode_tiff(dimensions, &srgb(), pixels.has_alpha())
                .map_err(ImageFormatSaveError::Raster),
            Self::Ico => crate::image_save::encode_ico(dimensions, &srgb())
                .map_err(ImageFormatSaveError::Raster),
            Self::Gif | Self::Xpm | Self::Svg => Err(ImageFormatSaveError::NotWritable),
        }
    }
}
