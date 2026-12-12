//! Module: hex_toolkit.gdk_cairo
//! Purpose: Supply owned Rust raster drawing contexts and GDK drawing helpers.
//! Created: 2026-10-27
//! Architecture: Shared CPU pixels, path geometry and immutable image sources feed clipped
//! drawing frames. Window contexts keep a weak frame association; ending a frame revokes authority.
//! No Cairo library or binding. Helper behavior follows GTK3.24.52 gdkcairo.c/gdkpixbuf-drawable.c.
//! Sample rasterization is approximate; GL is unsupported. Native readback supports opaque
//! TrueColor/ARGB and keeps server failures. Sources use device RGB; profile conversion is the
//! caller's job.

use crate::color::{GdkRgba, RgbProfile};
use crate::gdk_values::GdkColor;
use crate::gdk_window::{GdkDrawingContext, GdkWindow, GdkWindowError, GdkWindowRegion};
use crate::geometry::{GdkRectangle, GeometryError, PixelDimensions, PixelRect};
use crate::image::{ImagePixelChannels, ImagePixels};
use crate::scaling::ScaleFactor;
use crate::surface::{CpuSurface, RgbaPixel, SurfaceError};
use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathCommand, PathError, PathFillRule, PathPoint, PathSnapshot,
};
use crate::vector_transform::{VectorTransform, VectorTransformError};
use std::cell::{Cell, RefCell, RefMut};
use std::rc::Rc;
use std::sync::Arc;

const RASTER_SAMPLE_OFFSETS: [[f64; 2]; 4] =
    [[0.25, 0.25], [0.75, 0.25], [0.25, 0.75], [0.75, 0.75]];
const RASTER_BYTE_MAX: f64 = u8::MAX as f64;
const RASTER_CHANNEL_MAX: u32 = u8::MAX as u32;
const RASTER_PREMULTIPLY_ROUNDING: u32 = 1 << (u8::BITS - 1);
const RASTER_REGION_MIN_ALPHA: u8 = u8::MAX / 2 + 1;
const RASTER_REGION_HALF_OPAQUE: f64 = 0.5;
const RASTER_PIXEL_CENTER: f64 = 0.5;

#[derive(Debug)]
pub enum GdkRasterError {
    InvalidContext,
    Widget(crate::widget::WidgetError),
    WidgetClass(Box<crate::widget::WidgetClassError>),
    /// A coordinate or extent does not fit the target integer range.
    Capacity,
    NonFinite,
    InvalidScale,
    InvalidSize,
    MissingDefaultDisplay,
    Unsupported(&'static str),
    Surface(SurfaceError),
    Geometry(GeometryError),
    Path(PathError),
    Transform(VectorTransformError),
    Native(Box<GdkWindowError>),
}

impl std::fmt::Display for GdkRasterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "raster drawing: {self:?}")
    }
}

impl std::error::Error for GdkRasterError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::WidgetClass(error) => Some(error.as_ref()),
            Self::Surface(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Transform(error) => Some(error),
            Self::Native(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

macro_rules! raster_error_from {
    ($($source:ty => $variant:ident),* $(,)?) => {$(
        impl From<$source> for GdkRasterError {
            fn from(error: $source) -> Self { Self::$variant(error) }
        }
    )*};
}

raster_error_from!(
    SurfaceError => Surface,
    GeometryError => Geometry,
    PathError => Path,
    VectorTransformError => Transform,
);

impl From<GdkWindowError> for GdkRasterError {
    fn from(error: GdkWindowError) -> Self {
        Self::Native(Box::new(error))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GdkRasterContent {
    Color,
    Alpha,
    ColorAlpha,
}

struct RasterSurfaceInner {
    pixels: Rc<RefCell<CpuSurface>>,
    scale: ScaleFactor,
    offset: [f64; 2],
    profile: RgbProfile,
    content: GdkRasterContent,
}

/// Real CPU pixel storage with a device scale and offset; never a recording or GPU surface.
#[derive(Clone)]
pub struct GdkRasterSurface(Rc<RasterSurfaceInner>);

fn map_pixels(
    pixels: &mut CpuSurface,
    map: impl Fn(RgbaPixel) -> RgbaPixel,
) -> Result<(), SurfaceError> {
    for y in 0..pixels.dimensions().height() {
        for x in 0..pixels.dimensions().width() {
            let pixel = pixels.pixel(x, y).ok_or(SurfaceError::OutOfBounds)?;
            pixels.set_pixel(x, y, map(pixel))?;
        }
    }
    Ok(())
}

impl GdkRasterSurface {
    /// Allocate device-pixel storage cleared by content: opaque black for Color, transparent black
    /// for Alpha and ColorAlpha; device scale does not change the pixel dimensions.
    pub fn allocate(
        dimensions: PixelDimensions,
        scale: ScaleFactor,
        profile: RgbProfile,
        content: GdkRasterContent,
    ) -> Result<Self, GdkRasterError> {
        let pixels = CpuSurface::new(dimensions, content_pixel(RgbaPixel::TRANSPARENT, content))?;
        Ok(Self::build(
            Rc::new(RefCell::new(pixels)),
            scale,
            [0.0; 2],
            profile,
            content,
        ))
    }

    fn build(
        pixels: Rc<RefCell<CpuSurface>>,
        scale: ScaleFactor,
        offset: [f64; 2],
        profile: RgbProfile,
        content: GdkRasterContent,
    ) -> Self {
        Self(Rc::new(RasterSurfaceInner {
            pixels,
            scale,
            offset,
            profile,
            content,
        }))
    }

    pub fn new(
        pixels: CpuSurface,
        scale: ScaleFactor,
        offset: [f64; 2],
        profile: RgbProfile,
    ) -> Result<Self, GdkRasterError> {
        Self::from_shared_pixels(Rc::new(RefCell::new(pixels)), scale, offset, profile)
    }

    pub fn new_with_content(
        mut pixels: CpuSurface,
        scale: ScaleFactor,
        offset: [f64; 2],
        profile: RgbProfile,
        content: GdkRasterContent,
    ) -> Result<Self, GdkRasterError> {
        PathPoint::new(offset[0], offset[1])?;
        if content != GdkRasterContent::ColorAlpha {
            map_pixels(&mut pixels, |pixel| content_pixel(pixel, content))?;
        }
        Ok(Self::build(
            Rc::new(RefCell::new(pixels)),
            scale,
            offset,
            profile,
            content,
        ))
    }

    pub(crate) fn from_shared_pixels(
        pixels: Rc<RefCell<CpuSurface>>,
        scale: ScaleFactor,
        offset: [f64; 2],
        profile: RgbProfile,
    ) -> Result<Self, GdkRasterError> {
        PathPoint::new(offset[0], offset[1])?;
        Ok(Self::build(
            pixels,
            scale,
            offset,
            profile,
            GdkRasterContent::ColorAlpha,
        ))
    }

    pub fn dimensions(&self) -> PixelDimensions {
        self.0.pixels.borrow().dimensions()
    }

    pub fn device_scale(&self) -> ScaleFactor {
        self.0.scale
    }

    pub fn device_offset(&self) -> [f64; 2] {
        self.0.offset
    }

    pub fn profile(&self) -> RgbProfile {
        self.0.profile
    }

    pub fn content(&self) -> GdkRasterContent {
        self.0.content
    }

    pub fn snapshot(&self) -> Result<Arc<ImagePixels>, GdkRasterError> {
        let mut pixels = self.0.pixels.borrow().clone();
        let content = self.0.content;
        if content == GdkRasterContent::Alpha {
            map_pixels(&mut pixels, |pixel| content_pixel(pixel, content))?;
        }
        let channels = content_channels(content);
        Ok(Arc::new(ImagePixels::new_with_channels(
            pixels,
            self.0.profile,
            channels,
        )?))
    }

    fn transform(&self) -> Result<VectorTransform, GdkRasterError> {
        let [x, y] = self.0.offset;
        Ok(VectorTransform::from_scale(self.0.scale).then(VectorTransform::translation(x, y)?)?)
    }
}

// Default-screen factories use an explicit display domain. The standalone
// helper below keeps its unit-scale fallback for callers without that service.
#[derive(Clone)]
pub struct GdkRasterServices {
    displays: crate::gdk_desktop::GdkNativeDisplayManager,
}

impl GdkRasterServices {
    pub fn new(displays: &crate::gdk_desktop::GdkNativeDisplayManager) -> Self {
        Self {
            displays: displays.clone(),
        }
    }

    /// Scale zero without a window uses the default screen's root scale.
    pub fn cairo_surface_create_from_pixbuf(
        &self,
        pixbuf: &ImagePixels,
        scale: i32,
        for_window: Option<&GdkWindow>,
    ) -> Result<GdkRasterSurface, GdkRasterError> {
        let fallback = if for_window.is_none() && scale == 0 {
            let display = self.displays.get_default_display();
            display
                .ok_or(GdkRasterError::MissingDefaultDisplay)?
                .get_default_screen()
                .get_root_scale_factor()
        } else {
            ScaleFactor::default()
        };
        surface_from_pixbuf(pixbuf, scale, for_window, fallback)
    }
}

pub fn cairo_surface_create_from_pixbuf(
    pixbuf: &ImagePixels,
    scale: i32,
    for_window: Option<&GdkWindow>,
) -> Result<GdkRasterSurface, GdkRasterError> {
    surface_from_pixbuf(pixbuf, scale, for_window, ScaleFactor::default())
}

fn surface_from_pixbuf(
    pixbuf: &ImagePixels,
    scale: i32,
    for_window: Option<&GdkWindow>,
    fallback: ScaleFactor,
) -> Result<GdkRasterSurface, GdkRasterError> {
    if for_window.is_some_and(GdkWindow::is_destroyed) {
        return Err(GdkRasterError::InvalidContext);
    }
    let scale = match scale {
        0 => for_window.map_or(fallback, GdkWindow::get_scale_factor),
        1.. => ScaleFactor::new(scale as u32, 1).map_err(|_| GdkRasterError::InvalidScale)?,
        _ => return Err(GdkRasterError::InvalidScale),
    };
    let mut pixels = pixbuf.surface().clone();
    map_pixels(&mut pixels, premultiplied_roundtrip)?;
    let content = if pixbuf.has_alpha() {
        GdkRasterContent::ColorAlpha
    } else {
        GdkRasterContent::Color
    };
    GdkRasterSurface::new_with_content(pixels, scale, [0.0; 2], pixbuf.profile(), content)
}

/// The window's current paint pixels, or else its on-screen server contents with descendants;
/// parts of the window outside its screen are transparent.
async fn window_contents(window: &GdkWindow) -> Result<GdkRasterSurface, GdkRasterError> {
    match window.current_paint_source() {
        Some(surface) => Ok(surface),
        None => GdkRasterSurface::new(
            window.read_visible_contents().await?,
            window.get_scale_factor(),
            [0.0; 2],
            window.raster_profile(),
        ),
    }
}

/// GDK copies the window contents at logical x, y into an image of the window's content type and
/// device scale, then converts all of its pixels; channels stay in the caller's device encoding.
pub async fn pixbuf_get_from_window(
    window: &GdkWindow,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    profile: RgbProfile,
) -> Result<Arc<ImagePixels>, GdkRasterError> {
    if width <= 0 || height <= 0 {
        return Err(GdkRasterError::InvalidSize);
    }
    if !window.is_viewable().await? {
        return Err(GdkWindowError::NotViewable.into());
    }
    let source = window_contents(window).await?;
    let content = if window.get_visual().await?.is_rgba_8888() {
        GdkRasterContent::ColorAlpha
    } else {
        GdkRasterContent::Color
    };
    let scale = window.get_scale_factor();
    let logical = PixelRect::new(0, 0, width as u32, height as u32)?;
    let physical = scale
        .damage_rect(logical)
        .map_err(|_| GdkRasterError::Capacity)?;
    let dimensions = PixelDimensions::new(physical.width(), physical.height())?;
    let copy = GdkRasterSurface::allocate(dimensions, scale, profile, content)?;
    let context = GdkRasterContext::new(&copy)?;
    context.set_source_surface(&source, -f64::from(x), -f64::from(y))?;
    context.paint()?;
    let extent = |value: u32| i32::try_from(value).map_err(|_| GdkRasterError::Capacity);
    pixbuf_get_from_surface(
        &copy,
        0,
        0,
        extent(dimensions.width())?,
        extent(dimensions.height())?,
    )
}

pub fn pixbuf_get_from_surface(
    surface: &GdkRasterSurface,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
) -> Result<Arc<ImagePixels>, GdkRasterError> {
    if width <= 0 || height <= 0 {
        return Err(GdkRasterError::InvalidSize);
    }
    let dimensions = PixelDimensions::new(width as u32, height as u32)?;
    // Alpha-only images require Cairo's COLOR|ALPHA coercion path. It samples
    // the surface pattern in logical space, unlike the raw RGB/ARGB image copy.
    if surface.content() == GdkRasterContent::Alpha {
        let source = PreparedSource::Image {
            pixels: surface.snapshot()?,
            device_to_image: VectorTransform::translation(f64::from(x), f64::from(y))?
                .then(surface.transform()?)?,
        };
        let mut target = CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT)?;
        for row in 0..dimensions.height() {
            for column in 0..dimensions.width() {
                let alpha = source.sample(PathPoint::new(
                    f64::from(column) + RASTER_PIXEL_CENTER,
                    f64::from(row) + RASTER_PIXEL_CENTER,
                )?)?[3];
                target.set_pixel(column, row, RgbaPixel::new(0, 0, 0, normalized_byte(alpha)))?;
            }
        }
        return Ok(Arc::new(ImagePixels::new(target, surface.profile())));
    }
    let source = surface.0.pixels.borrow();
    if x < 0
        || y < 0
        || i64::from(x) + i64::from(width) > i64::from(source.dimensions().width())
        || i64::from(y) + i64::from(height) > i64::from(source.dimensions().height())
    {
        return Err(SurfaceError::OutOfBounds.into());
    }
    let mut target = CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT)?;
    for row in 0..dimensions.height() {
        for column in 0..dimensions.width() {
            let pixel = source
                .pixel(x as u32 + column, y as u32 + row)
                .ok_or(SurfaceError::OutOfBounds)?;
            let pixel = premultiplied_roundtrip(content_pixel(pixel, surface.0.content));
            target.set_pixel(column, row, pixel)?;
        }
    }
    let channels = content_channels(surface.0.content);
    Ok(Arc::new(ImagePixels::new_with_channels(
        target,
        surface.0.profile,
        channels,
    )?))
}

fn content_channels(content: GdkRasterContent) -> ImagePixelChannels {
    if content == GdkRasterContent::Color {
        ImagePixelChannels::Rgb
    } else {
        ImagePixelChannels::Rgba
    }
}

fn content_pixel(mut pixel: RgbaPixel, content: GdkRasterContent) -> RgbaPixel {
    match content {
        GdkRasterContent::Color => pixel.alpha = u8::MAX,
        GdkRasterContent::Alpha => {
            pixel.red = 0;
            pixel.green = 0;
            pixel.blue = 0;
        }
        GdkRasterContent::ColorAlpha => {}
    }
    pixel
}

fn premultiplied_roundtrip(pixel: RgbaPixel) -> RgbaPixel {
    if pixel.alpha == 0 {
        return RgbaPixel::TRANSPARENT;
    }
    let channel = |channel: u8| {
        unpremultiplied_channel(
            premultiplied_channel(channel, pixel.alpha) as u8,
            pixel.alpha,
        )
    };
    RgbaPixel::new(
        channel(pixel.red),
        channel(pixel.green),
        channel(pixel.blue),
        pixel.alpha,
    )
}

pub(crate) fn premultiplied_channel(channel: u8, alpha: u8) -> u32 {
    let product = u32::from(channel) * u32::from(alpha) + RASTER_PREMULTIPLY_ROUNDING;
    ((product >> u8::BITS) + product) >> u8::BITS
}

pub(crate) fn unpremultiplied_channel(channel: u8, alpha: u8) -> u8 {
    let alpha = u32::from(alpha);
    if alpha == 0 {
        return 0;
    }
    ((u32::from(channel) * RASTER_CHANNEL_MAX + alpha / 2) / alpha).min(RASTER_CHANNEL_MAX) as u8
}

fn normalized_byte(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * RASTER_BYTE_MAX).round() as u8
}

/// Smallest pixel rectangle covering the given edges, rounding outward.
fn covering_rect(
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
) -> Result<PixelRect, GdkRasterError> {
    let (x, y) = (left.floor(), top.floor());
    let extent = |value: f64| {
        (0.0..=f64::from(u32::MAX))
            .contains(&value)
            .then_some(value as u32)
            .ok_or(GdkRasterError::Capacity)
    };
    Ok(PixelRect::new(
        x as i64,
        y as i64,
        extent(right.ceil() - x)?,
        extent(bottom.ceil() - y)?,
    )?)
}

#[derive(Clone)]
enum RasterSource {
    Solid(GdkRgba),
    Image {
        surface: GdkRasterSurface,
        device_to_image: VectorTransform,
    },
}

#[derive(Clone)]
struct RasterParameters {
    source: RasterSource,
    clip: GdkWindowRegion,
    user_transform: VectorTransform,
    fill_rule: PathFillRule,
}

struct RasterState {
    parameters: RasterParameters,
    path: Vec<PathCommand>,
    saved: Vec<RasterParameters>,
}

enum RasterTarget {
    Image(GdkRasterSurface),
    Frame(crate::gdk_window::WeakGdkDrawingContext),
    Direct(crate::gdk_window::GdkDirectDrawing),
}

struct RasterContextInner {
    marked_for_widget_draw: Cell<bool>,
    target: RasterTarget,
    base_transform: VectorTransform,
    state: RefCell<RasterState>,
}

#[derive(Clone)]
pub struct GdkRasterContext(Rc<RasterContextInner>);

impl GdkRasterContext {
    pub fn new(surface: &GdkRasterSurface) -> Result<Self, GdkRasterError> {
        let clip = GdkWindowRegion::new([surface.dimensions().bounds()]);
        Ok(Self::from_target(
            RasterTarget::Image(surface.clone()),
            surface.transform()?,
            clip,
        ))
    }

    pub(crate) fn for_frame(frame: &GdkDrawingContext) -> Result<Self, GdkRasterError> {
        let transform = VectorTransform::from_scale(frame.get_window().get_scale_factor());
        Ok(Self::from_target(
            RasterTarget::Frame(frame.downgrade()),
            transform,
            frame.raster_clip()?,
        ))
    }

    fn from_target(
        target: RasterTarget,
        base_transform: VectorTransform,
        clip: GdkWindowRegion,
    ) -> Self {
        Self(Rc::new(RasterContextInner {
            marked_for_widget_draw: Cell::new(false),
            target,
            base_transform,
            state: RefCell::new(RasterState {
                parameters: RasterParameters {
                    source: RasterSource::Solid(GdkRgba::new(0.0, 0.0, 0.0, 1.0)),
                    clip,
                    user_transform: VectorTransform::IDENTITY,
                    fill_rule: PathFillRule::NonZero,
                },
                path: Vec::new(),
                saved: Vec::new(),
            }),
        }))
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn is_valid(&self) -> bool {
        match &self.0.target {
            RasterTarget::Image(_) => true,
            RasterTarget::Frame(frame) => frame.upgrade().is_some_and(|frame| frame.is_valid()),
            RasterTarget::Direct(direct) => direct.window().is_some(),
        }
    }

    fn ensure_valid(&self) -> Result<(), GdkRasterError> {
        self.is_valid()
            .then_some(())
            .ok_or(GdkRasterError::InvalidContext)
    }

    fn state(&self) -> Result<RefMut<'_, RasterState>, GdkRasterError> {
        self.ensure_valid()?;
        Ok(self.0.state.borrow_mut())
    }

    fn device_transform(&self, state: &RasterState) -> Result<VectorTransform, GdkRasterError> {
        Ok(state
            .parameters
            .user_transform
            .then(self.0.base_transform)?)
    }

    fn content(&self) -> GdkRasterContent {
        match &self.0.target {
            RasterTarget::Image(surface) => surface.content(),
            RasterTarget::Frame(_) | RasterTarget::Direct(_) => GdkRasterContent::ColorAlpha,
        }
    }

    pub fn drawing_context(&self) -> Option<GdkDrawingContext> {
        match &self.0.target {
            RasterTarget::Image(_) | RasterTarget::Direct(_) => None,
            RasterTarget::Frame(frame) => frame.upgrade(),
        }
    }

    pub fn target_surface(&self) -> Option<GdkRasterSurface> {
        match &self.0.target {
            RasterTarget::Image(surface) => Some(surface.clone()),
            RasterTarget::Frame(_) | RasterTarget::Direct(_) => None,
        }
    }

    pub fn save(&self) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        let parameters = state.parameters.clone();
        state.saved.push(parameters);
        Ok(())
    }

    pub fn restore(&self) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        state.parameters = state.saved.pop().ok_or(GdkRasterError::InvalidContext)?;
        Ok(())
    }

    pub fn transform(&self) -> Result<VectorTransform, GdkRasterError> {
        Ok(self.state()?.parameters.user_transform)
    }

    /// Reject transforms that make device space singular.
    pub fn set_transform(&self, transform: VectorTransform) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        transform.then(self.0.base_transform)?.inverse()?;
        state.parameters.user_transform = transform;
        Ok(())
    }

    pub fn set_fill_rule(&self, rule: PathFillRule) -> Result<(), GdkRasterError> {
        self.state()?.parameters.fill_rule = rule;
        Ok(())
    }

    /// Clamp finite channels to the unit range.
    pub fn set_source_rgba(&self, color: GdkRgba) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        let channels = [color.red, color.green, color.blue, color.alpha];
        if channels.iter().any(|channel| !channel.is_finite()) {
            return Err(GdkRasterError::NonFinite);
        }
        let [red, green, blue, alpha] = channels.map(|channel| channel.clamp(0.0, 1.0));
        state.parameters.source = RasterSource::Solid(GdkRgba::new(red, green, blue, alpha));
        Ok(())
    }

    pub fn set_source_surface(
        &self,
        surface: &GdkRasterSurface,
        x: f64,
        y: f64,
    ) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        PathPoint::new(x, y)?;
        let device_to_image = self
            .device_transform(&state)?
            .inverse()?
            .then(VectorTransform::translation(-x, -y)?)?
            .then(surface.transform()?)?;
        state.parameters.source = RasterSource::Image {
            surface: surface.clone(),
            device_to_image,
        };
        Ok(())
    }

    pub fn new_path(&self) -> Result<(), GdkRasterError> {
        self.state()?.path.clear();
        Ok(())
    }

    /// Append a user-space path in device coordinates; the combined path must stay valid.
    pub fn append_path(&self, path: &PathSnapshot) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        let transformed = path.transformed(self.device_transform(&state)?)?;
        let mut combined = state.path.clone();
        combined.extend_from_slice(transformed.commands());
        state.path = PathSnapshot::from_commands(combined)?.commands().to_vec();
        Ok(())
    }

    pub fn device_path(&self) -> Result<PathSnapshot, GdkRasterError> {
        Ok(PathSnapshot::from_commands(self.state()?.path.clone())?)
    }

    pub fn rectangle(&self, rectangle: GdkRectangle) -> Result<(), GdkRasterError> {
        let GdkRectangle {
            x,
            y,
            width,
            height,
        } = rectangle;
        self.append_boxes([[x, y, width, height].map(f64::from)])
    }

    pub fn region(&self, region: &GdkWindowRegion) -> Result<(), GdkRasterError> {
        self.append_boxes(region.rectangles().iter().map(|rectangle| {
            [
                rectangle.x() as f64,
                rectangle.y() as f64,
                rectangle.width().into(),
                rectangle.height().into(),
            ]
        }))
    }

    fn append_boxes(
        &self,
        boxes: impl IntoIterator<Item = [f64; 4]>,
    ) -> Result<(), GdkRasterError> {
        let mut commands = Vec::new();
        for [x, y, width, height] in boxes {
            let (right, bottom) = (x + width, y + height);
            commands.extend([
                PathCommand::Move(PathPoint::new(x, y)?),
                PathCommand::Line(PathPoint::new(right, y)?),
                PathCommand::Line(PathPoint::new(right, bottom)?),
                PathCommand::Line(PathPoint::new(x, bottom)?),
                PathCommand::Close,
            ]);
        }
        self.append_path(&PathSnapshot::from_commands(commands)?)
    }

    pub fn clip_device_region(&self, region: &GdkWindowRegion) -> Result<(), GdkRasterError> {
        let mut state = self.state()?;
        state.parameters.clip = state.parameters.clip.intersection_region(region);
        Ok(())
    }

    /// User-space extents of the device clip, rounded outward.
    pub fn clip_rectangle(&self) -> Result<Option<GdkRectangle>, GdkRasterError> {
        let state = self.state()?;
        if state.parameters.clip.is_empty() {
            return Ok(None);
        }
        let inverse = self.device_transform(&state)?.inverse()?;
        let mut minimum = [f64::INFINITY; 2];
        let mut maximum = [f64::NEG_INFINITY; 2];
        for rectangle in state.parameters.clip.rectangles() {
            for x in [rectangle.x(), rectangle.right()] {
                for y in [rectangle.y(), rectangle.bottom()] {
                    let point = inverse.apply(PathPoint::new(x as f64, y as f64)?)?;
                    minimum = [minimum[0].min(point.x()), minimum[1].min(point.y())];
                    maximum = [maximum[0].max(point.x()), maximum[1].max(point.y())];
                }
            }
        }
        let [x, y] = minimum.map(f64::floor);
        let [right, bottom] = maximum.map(f64::ceil);
        let range = (f64::from(i32::MIN), f64::from(i32::MAX));
        Ok(Some(GdkRectangle {
            x: x.clamp(range.0, range.1) as i32,
            y: y.clamp(range.0, range.1) as i32,
            width: (right - x).clamp(0.0, range.1) as i32,
            height: (bottom - y).clamp(0.0, range.1) as i32,
        }))
    }

    pub fn fill(&self) -> Result<usize, GdkRasterError> {
        self.render(true, false)
    }

    pub fn fill_preserve(&self) -> Result<usize, GdkRasterError> {
        self.render(true, true)
    }

    pub fn paint(&self) -> Result<usize, GdkRasterError> {
        self.render(false, true)
    }

    /// Composite the source through the clip and optional path; returns touched pixels.
    fn render(&self, use_path: bool, preserve: bool) -> Result<usize, GdkRasterError> {
        let mut state = self.state()?;
        let path = if use_path {
            Some(PathSnapshot::from_commands(state.path.clone())?)
        } else {
            None
        };
        let flattened = path
            .as_ref()
            .map(|path| path.flatten(FlattenOptions::default()))
            .transpose()?;
        let source = PreparedSource::new(&state.parameters.source)?;
        let mut clip = state.parameters.clip.clone();
        if let Some(path) = &path {
            clip = match path.control_bounds() {
                None => GdkWindowRegion::default(),
                Some(bounds) => {
                    let (minimum, maximum) = (bounds.minimum(), bounds.maximum());
                    clip.intersection(covering_rect(
                        minimum.x(),
                        minimum.y(),
                        maximum.x(),
                        maximum.y(),
                    )?)
                }
            };
        }
        let (rule, content) = (state.parameters.fill_rule, self.content());
        let count = self.with_target(&clip, |target, authority| {
            let clip = clip
                .intersection_region(authority)
                .intersection(target.dimensions().bounds());
            rasterize(target, &clip, flattened.as_ref(), rule, &source, content)
        })?;
        if use_path && !preserve {
            state.path.clear();
        }
        Ok(count)
    }

    // Direct targets upload the touched device region after the operation.
    fn with_target<T>(
        &self,
        touched: &GdkWindowRegion,
        operation: impl FnOnce(&mut CpuSurface, &GdkWindowRegion) -> Result<T, GdkRasterError>,
    ) -> Result<T, GdkRasterError> {
        self.ensure_valid()?;
        match &self.0.target {
            RasterTarget::Direct(direct) => direct.with_surface(touched, |pixels| {
                let authority = GdkWindowRegion::new([pixels.dimensions().bounds()]);
                operation(pixels, &authority)
            }),
            RasterTarget::Image(surface) => {
                let mut pixels = surface.0.pixels.borrow_mut();
                let authority = GdkWindowRegion::new([pixels.dimensions().bounds()]);
                operation(&mut pixels, &authority)
            }
            RasterTarget::Frame(frame) => frame
                .upgrade()
                .ok_or(GdkRasterError::InvalidContext)?
                .with_raster_surface(operation),
        }
    }

    // Widgets draw into an isolated copy of the target; only pixels inside the current clip
    // are committed back afterwards.
    pub fn draw_widget(&self, widget: &crate::widget::WidgetState) -> Result<bool, GdkRasterError> {
        let parameters = self.state()?.parameters.clone();
        let transform = parameters.user_transform.then(self.0.base_transform)?;
        let (scale, profile, frame) = match &self.0.target {
            RasterTarget::Image(surface) => (surface.device_scale(), surface.profile(), None),
            RasterTarget::Direct(direct) => {
                let window = direct.window().ok_or(GdkRasterError::InvalidContext)?;
                (window.get_scale_factor(), window.raster_profile(), None)
            }
            RasterTarget::Frame(frame) => {
                let live = frame.upgrade().ok_or(GdkRasterError::InvalidContext)?;
                (
                    live.get_window().get_scale_factor(),
                    RgbProfile::Srgb,
                    Some(frame.clone()),
                )
            }
        };
        let (copy, clip) = self.with_target(&GdkWindowRegion::default(), |target, authority| {
            let bounds = target.dimensions().bounds();
            Ok((
                target.clone(),
                parameters
                    .clip
                    .intersection_region(authority)
                    .intersection(bounds),
            ))
        })?;
        let Some(first) = clip.rectangles().first() else {
            return Ok(false);
        };
        let (mut left, mut top, mut right, mut bottom) =
            (first.x(), first.y(), first.right(), first.bottom());
        for rectangle in clip.rectangles() {
            (left, top) = (left.min(rectangle.x()), top.min(rectangle.y()));
            (right, bottom) = (right.max(rectangle.right()), bottom.max(rectangle.bottom()));
        }
        let bounds = covering_rect(left as f64, top as f64, right as f64, bottom as f64)?;
        let completed = Rc::new(RefCell::new(copy));
        let marked = self.0.marked_for_widget_draw.replace(true);
        let handled = crate::widget::WidgetDrawContext::from_device_transform(
            completed.clone(),
            bounds,
            transform,
            scale,
            profile,
            frame,
        )
        .map_err(GdkRasterError::from)
        .and_then(|context| {
            let context = context.with_widget_renderer(widget);
            widget
                .draw_checked(&context)
                .map_err(|error| GdkRasterError::WidgetClass(Box::new(error)))
        });
        self.0.marked_for_widget_draw.set(marked);
        self.0.state.borrow_mut().parameters = parameters;
        let handled = handled?;
        let completed = completed.borrow();
        let content = self.content();
        self.with_target(&clip, |target, _| {
            for rectangle in clip.rectangles() {
                for y in rectangle.y()..rectangle.bottom() {
                    for x in rectangle.x()..rectangle.right() {
                        let (x, y) = (x as u32, y as u32);
                        let pixel = completed.pixel(x, y).ok_or(SurfaceError::OutOfBounds)?;
                        target.set_pixel(x, y, content_pixel(pixel, content))?;
                    }
                }
            }
            Ok(handled)
        })
    }

    /// Fill a vector-render polygon set with its color converted to the target profile.
    /// The context's path and drawing parameters are restored afterwards.
    pub fn fill_vector(
        &self,
        fill: &crate::vector_render::VectorFill,
    ) -> Result<usize, GdkRasterError> {
        let mut builder = crate::vector_path::PathBuilder::new();
        for index in 0..fill.path.contours().len() {
            let points = fill
                .path
                .contour_points(index)
                .ok_or(GdkRasterError::InvalidContext)?;
            if let Some((first, rest)) = points.split_first() {
                builder.push(PathCommand::Move(*first))?;
                for point in rest {
                    builder.push(PathCommand::Line(*point))?;
                }
                builder.push(PathCommand::Close)?;
            }
        }
        let path = builder.snapshot();
        let profile = match &self.0.target {
            RasterTarget::Image(surface) => surface.profile(),
            RasterTarget::Direct(direct) => direct
                .window()
                .ok_or(GdkRasterError::InvalidContext)?
                .raster_profile(),
            RasterTarget::Frame(frame) => frame
                .upgrade()
                .ok_or(GdkRasterError::InvalidContext)?
                .get_window()
                .raster_profile(),
        };
        let color = fill.color.convert(profile).color;
        let [red, green, blue] = color.channels();
        let saved = {
            let mut state = self.state()?;
            (std::mem::take(&mut state.path), state.parameters.clone())
        };
        let result = self
            .set_source_rgba(GdkRgba::new(red, green, blue, color.alpha()))
            .and_then(|()| self.set_fill_rule(fill.rule))
            .and_then(|()| self.append_path(&path))
            .and_then(|()| self.fill());
        let mut state = self.0.state.borrow_mut();
        (state.path, state.parameters) = saved;
        result
    }
}

enum PreparedSource {
    Solid([f64; 4]),
    Image {
        pixels: Arc<ImagePixels>,
        device_to_image: VectorTransform,
    },
}

impl PreparedSource {
    fn new(source: &RasterSource) -> Result<Self, GdkRasterError> {
        Ok(match source {
            RasterSource::Solid(color) => Self::Solid([
                color.red * color.alpha,
                color.green * color.alpha,
                color.blue * color.alpha,
                color.alpha,
            ]),
            RasterSource::Image {
                surface,
                device_to_image,
            } => Self::Image {
                pixels: surface.snapshot()?,
                device_to_image: *device_to_image,
            },
        })
    }

    /// Bilinear premultiplied sample; pixels outside the image are transparent.
    fn sample(&self, point: PathPoint) -> Result<[f64; 4], GdkRasterError> {
        let (pixels, device_to_image) = match self {
            Self::Solid(color) => return Ok(*color),
            Self::Image {
                pixels,
                device_to_image,
            } => (pixels, device_to_image),
        };
        let point = device_to_image.apply(point)?;
        let x = point.x() - 0.5;
        let y = point.y() - 0.5;
        let left = x.floor() as i64;
        let top = y.floor() as i64;
        let horizontal = x - left as f64;
        let vertical = y - top as f64;
        let mut result = [0.0; 4];
        for (x, wx) in [(left, 1.0 - horizontal), (left + 1, horizontal)] {
            for (y, wy) in [(top, 1.0 - vertical), (top + 1, vertical)] {
                let pixel = u32::try_from(x)
                    .ok()
                    .zip(u32::try_from(y).ok())
                    .and_then(|(x, y)| pixels.surface().pixel(x, y))
                    .unwrap_or(RgbaPixel::TRANSPARENT);
                let weight = wx * wy;
                for (channel, value) in [pixel.red, pixel.green, pixel.blue].into_iter().enumerate()
                {
                    let premultiplied = f64::from(premultiplied_channel(value, pixel.alpha));
                    result[channel] += premultiplied / RASTER_BYTE_MAX * weight;
                }
                result[3] += f64::from(pixel.alpha) / RASTER_BYTE_MAX * weight;
            }
        }
        Ok(result)
    }
}

fn rasterize(
    target: &mut CpuSurface,
    clip: &GdkWindowRegion,
    path: Option<&FlattenedPath>,
    rule: PathFillRule,
    source: &PreparedSource,
    content: GdkRasterContent,
) -> Result<usize, GdkRasterError> {
    let mut count = 0;
    for rectangle in clip.rectangles() {
        for y in rectangle.y()..rectangle.bottom() {
            for x in rectangle.x()..rectangle.right() {
                // As Cairo, the samples give the path coverage and the source is read once at
                // the pixel centre, so integer-aligned images copy their pixels exactly.
                let mut covered = 0;
                for [dx, dy] in RASTER_SAMPLE_OFFSETS {
                    let point = PathPoint::new(x as f64 + dx, y as f64 + dy)?;
                    let inside = match path {
                        None => true,
                        Some(path) => {
                            let evaluation = path.evaluate(point, rule);
                            match rule {
                                PathFillRule::NonZero => evaluation.winding != 0,
                                PathFillRule::EvenOdd => evaluation.parity,
                            }
                        }
                    };
                    covered += usize::from(inside);
                }
                if covered == 0 {
                    continue;
                }
                let coverage = covered as f64 / RASTER_SAMPLE_OFFSETS.len() as f64;
                let centre = PathPoint::new(
                    x as f64 + RASTER_PIXEL_CENTER,
                    y as f64 + RASTER_PIXEL_CENTER,
                )?;
                let color = source.sample(centre)?.map(|channel| channel * coverage);
                if color[3] <= 0.0 {
                    continue;
                }
                let pixel = RgbaPixel::new(
                    normalized_byte(color[0] / color[3]),
                    normalized_byte(color[1] / color[3]),
                    normalized_byte(color[2] / color[3]),
                    normalized_byte(color[3]),
                );
                let (x, y) = (x as u32, y as u32);
                let destination = target.pixel(x, y).ok_or(SurfaceError::OutOfBounds)?;
                target.set_pixel(x, y, content_pixel(pixel.source_over(destination), content))?;
                count += 1;
            }
        }
    }
    Ok(count)
}

/// During a paint the context draws into that frame, clipped to the paint region. Otherwise it
/// draws unbuffered over the whole window and every operation is submitted to the server at once.
pub async fn cairo_create(window: &GdkWindow) -> Result<GdkRasterContext, GdkRasterError> {
    if let Some(paint) = window.current_paint() {
        return GdkRasterContext::for_frame(&paint);
    }
    let direct = window.begin_direct_drawing().await?;
    let clip = GdkWindowRegion::new([direct.dimensions().bounds()]);
    Ok(GdkRasterContext::from_target(
        RasterTarget::Direct(direct),
        VectorTransform::from_scale(window.get_scale_factor()),
        clip,
    ))
}

/// The source is the window's current paint pixels, or else its on-screen server contents with
/// descendants; the window origin lands at x, y and nothing extends past the window.
pub async fn cairo_set_source_window(
    context: &GdkRasterContext,
    window: &GdkWindow,
    x: f64,
    y: f64,
) -> Result<(), GdkRasterError> {
    context.ensure_valid()?;
    let surface = window_contents(window).await?;
    context.set_source_surface(&surface, x, y)
}

/// GDK's software path: paint the framebuffer's GL-coordinate source rectangle OVER at the context
/// origin with device scale buffer_scale, restoring context state; no alpha means opaque.
pub fn cairo_draw_from_gl(
    context: &GdkRasterContext,
    window: &GdkWindow,
    framebuffer: &crate::gdk_gl::GdkGlFramebuffer,
    session: &crate::gdk_gl::GdkGlSession,
    buffer_scale: i32,
    source: GdkRectangle,
) -> Result<(), GdkRasterError> {
    let GdkRectangle {
        x,
        y,
        width,
        height,
    } = source;
    context.ensure_valid()?;
    if window.is_destroyed() {
        return Err(GdkRasterError::InvalidContext);
    }
    let scale = u32::try_from(buffer_scale)
        .ok()
        .filter(|scale| *scale > 0)
        .and_then(|scale| ScaleFactor::new(scale, 1).ok())
        .ok_or(GdkRasterError::InvalidScale)?;
    if width <= 0 || height <= 0 {
        return Err(GdkRasterError::InvalidSize);
    }
    let pixels = framebuffer
        .read_pixels(session)
        .map_err(|_| GdkRasterError::Unsupported("GL framebuffer readback failed"))?;
    let source = pixels.dimensions();
    let top = i64::from(source.height()) - i64::from(y) - i64::from(height);
    let read = PixelRect::new(i64::from(x), top, width as u32, height as u32)?;
    let mut image = CpuSurface::new(
        PixelDimensions::new(width as u32, height as u32)?,
        RgbaPixel::TRANSPARENT,
    )?;
    if let Some(visible) = read.intersection(source.bounds()) {
        image.blit(
            &pixels,
            visible,
            visible.x() - read.x(),
            visible.y() - read.y(),
        )?;
    }
    let content = if framebuffer.options().alpha {
        GdkRasterContent::ColorAlpha
    } else {
        GdkRasterContent::Color
    };
    let surface =
        GdkRasterSurface::new_with_content(image, scale, [0.0; 2], RgbProfile::Srgb, content)?;
    context.save()?;
    let painted = context
        .set_source_surface(&surface, 0.0, 0.0)
        .and_then(|()| context.paint());
    context.restore()?;
    painted.map(drop)
}

pub fn cairo_get_drawing_context(context: &GdkRasterContext) -> Option<GdkDrawingContext> {
    context.drawing_context()
}

pub fn cairo_get_clip_rectangle(
    context: &GdkRasterContext,
) -> Result<Option<GdkRectangle>, GdkRasterError> {
    context.clip_rectangle()
}

pub fn cairo_set_source_rgba(
    context: &GdkRasterContext,
    color: &GdkRgba,
) -> Result<(), GdkRasterError> {
    context.set_source_rgba(*color)
}

pub fn cairo_set_source_color(
    context: &GdkRasterContext,
    color: &GdkColor,
) -> Result<(), GdkRasterError> {
    let channel = |value: u16| f64::from(value) / f64::from(u16::MAX);
    context.set_source_rgba(GdkRgba::new(
        channel(color.red),
        channel(color.green),
        channel(color.blue),
        1.0,
    ))
}

pub fn cairo_rectangle(
    context: &GdkRasterContext,
    rectangle: &GdkRectangle,
) -> Result<(), GdkRasterError> {
    context.rectangle(*rectangle)
}

pub fn cairo_region(
    context: &GdkRasterContext,
    region: &GdkWindowRegion,
) -> Result<(), GdkRasterError> {
    context.region(region)
}

pub fn cairo_set_source_pixbuf(
    context: &GdkRasterContext,
    pixbuf: &ImagePixels,
    x: f64,
    y: f64,
) -> Result<(), GdkRasterError> {
    context.set_source_surface(&cairo_surface_create_from_pixbuf(pixbuf, 1, None)?, x, y)
}

/// Region of the surface's mostly opaque pixels in logical coordinates, built from row runs.
pub fn cairo_region_create_from_surface(
    surface: &GdkRasterSurface,
) -> Result<GdkWindowRegion, GdkRasterError> {
    let dimensions = surface.dimensions();
    let inverse = surface.transform()?.inverse()?;
    let start = inverse.apply(PathPoint::new(0.0, 0.0)?)?;
    let end = inverse.apply(PathPoint::new(
        f64::from(dimensions.width()),
        f64::from(dimensions.height()),
    )?)?;
    let extent = covering_rect(start.x(), start.y(), end.x(), end.y())?;
    // An opaque surface's region is its whole extent, as GDK returns for color-only content.
    if surface.content() == GdkRasterContent::Color {
        return Ok(GdkWindowRegion::new([extent]));
    }
    let offset = surface.device_offset();
    let source = if surface.device_scale() == ScaleFactor::default()
        && offset.iter().all(|offset| offset.fract() == 0.0)
    {
        RegionAlphaSource::Pixels {
            pixels: surface.0.pixels.borrow(),
            offset: offset.map(|offset| offset as i64),
        }
    } else {
        RegionAlphaSource::Filtered(PreparedSource::Image {
            pixels: surface.snapshot()?,
            device_to_image: surface.transform()?,
        })
    };
    let mut region = GdkWindowRegion::default();
    let mut active: Vec<PixelRect> = Vec::new();
    for row in extent.y()..extent.bottom() {
        let mut runs = Vec::new();
        let mut previous = 0;
        let mut column = extent.x();
        while column < extent.right() {
            if !source.opaque(column, row)? {
                column += 1;
                continue;
            }
            let first = column;
            column += 1;
            while column < extent.right() && source.opaque(column, row)? {
                column += 1;
            }
            let width = (column - first) as u32;
            // Both rows are sorted, disjoint runs. Retire completed runs once
            // instead of repeatedly searching/removing the preceding row.
            while previous < active.len() && active[previous].x() < first {
                region.union_rectangle(active[previous]);
                previous += 1;
            }
            let mut run = PixelRect::new(first, row, width, 1)?;
            if previous < active.len() && active[previous].x() == first {
                let old = active[previous];
                previous += 1;
                if old.width() == width {
                    run = PixelRect::new(first, old.y(), width, old.height() + 1)?;
                } else {
                    region.union_rectangle(old);
                }
            }
            runs.push(run);
        }
        for completed in &active[previous..] {
            region.union_rectangle(*completed);
        }
        active = runs;
    }
    for completed in active {
        region.union_rectangle(completed);
    }
    Ok(region)
}

// An unscaled surface with whole-pixel offset has exact A1 threshold semantics on its alpha bytes;
// fractional transforms use the bilinear adapter. Not Cairo's general filter/backend coercion.
enum RegionAlphaSource<'a> {
    Pixels {
        pixels: std::cell::Ref<'a, CpuSurface>,
        offset: [i64; 2],
    },
    Filtered(PreparedSource),
}

impl RegionAlphaSource<'_> {
    fn opaque(&self, x: i64, y: i64) -> Result<bool, GdkRasterError> {
        match self {
            Self::Pixels { pixels, offset } => {
                let x = u32::try_from(x + offset[0]).ok();
                let y = u32::try_from(y + offset[1]).ok();
                let pixel = x.zip(y).and_then(|(x, y)| pixels.pixel(x, y));
                Ok(pixel.ok_or(SurfaceError::OutOfBounds)?.alpha >= RASTER_REGION_MIN_ALPHA)
            }
            Self::Filtered(source) => {
                let center = PathPoint::new(
                    x as f64 + RASTER_PIXEL_CENTER,
                    y as f64 + RASTER_PIXEL_CENTER,
                )?;
                Ok(source.sample(center)?[3] > RASTER_REGION_HALF_OPAQUE)
            }
        }
    }
}

pub fn cairo_should_draw_window(
    context: &GdkRasterContext,
    window: &GdkWindow,
) -> Result<bool, GdkRasterError> {
    context.ensure_valid()?;
    if window.is_destroyed() {
        return Err(GdkRasterError::InvalidContext);
    }
    if context.0.marked_for_widget_draw.get() {
        return Ok(true);
    }
    let Some(frame) = context.drawing_context() else {
        return Ok(true);
    };
    let frame_window = frame.get_window();
    if same_raster_window(&frame_window, window) {
        return Ok(true);
    }
    // GTK walks a client-side child window up to its native toplevel; HexTk's child windows
    // stand in for GTK's client-side ones, so their logical toplevel is compared.
    let toplevel = std::pin::pin!(window.get_toplevel())
        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()));
    Ok(matches!(
        toplevel,
        std::task::Poll::Ready(Ok(toplevel)) if same_raster_window(&frame_window, &toplevel)
    ))
}

fn same_raster_window(left: &GdkWindow, right: &GdkWindow) -> bool {
    left.native_window() == right.native_window()
        && left.get_display() == right.get_display()
        && left
            .native_display()
            .worker()
            .shares_connection_with(&right.native_display().worker())
}

/// Translate the context from the window's space into the widget's; false when the widget's
/// window does not descend from the given window.
pub async fn cairo_transform_to_window(
    context: &GdkRasterContext,
    widget: &crate::widget::WidgetState,
    window: &GdkWindow,
) -> Result<bool, GdkRasterError> {
    context.ensure_valid()?;
    widget
        .ensure_ancestry_live()
        .map_err(GdkRasterError::Widget)?;
    let Some(widget_window) = widget.get_window() else {
        return Ok(false);
    };
    let ancestry = window.observe_native_ancestry(&widget_window).await?;
    if !ancestry.reached {
        return Ok(false);
    }
    let allocation = widget.allocation();
    let origin = if widget.get_has_window() {
        [0.0; 2]
    } else {
        [allocation.x, allocation.y].map(f64::from)
    };
    let scale = window.get_scale_factor();
    let x = scale.physical_to_logical(ancestry.offset[0]) - origin[0];
    let y = scale.physical_to_logical(ancestry.offset[1]) - origin[1];
    let original = context.transform()?;
    context.set_transform(VectorTransform::translation(x, y)?.then(original)?)?;
    Ok(true)
}
