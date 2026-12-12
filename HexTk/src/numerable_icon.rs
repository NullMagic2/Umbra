//! Module: hex_toolkit.numerable_icon
//! Purpose: Own numbered icon emblems, explicit font/icon services and live raster consumers.
//! Created: 2026-10-27
//! Architecture: An owned base ImageGicon and caller-supplied Rust services produce
//! profile-tagged Image pixels. Weak Image bindings consume property/style changes;
//! desktop theme/font discovery and exact Cairo/Pango appearance remain separate.
//! Provenance: GTK 3.24.52 gtknumerableicon.c, LGPL-2.0-or-later.

use crate::color::{ProfiledColor, RgbProfile};
use crate::font::Font;
use crate::geometry::PixelDimensions;
use crate::icon_set::IconSize;
use crate::image::{
    Image, ImageGicon, ImageIcon, ImageIconProvider, ImageIconRequest, ImagePixels, WeakImage,
    scale_icon_pixels,
};
use crate::signal::{HandlerId, Signal};
use crate::style_context::{StyleContext, StyleWatch};
use crate::surface::{CpuSurface, RgbaPixel};
use crate::text_layout::{ShapedTextLayout, ShapedTextLayoutOptions};
use crate::text_run::{TextShapeDirection, TextShapingConfig};
use crate::vector_cpu::render_vector_cpu;
use crate::vector_path::{FlattenOptions, PathCommand, PathFillRule, PathPoint, PathSnapshot};
use crate::vector_render::{VectorCoverage, VectorPaint, VectorPaintFill, VectorScene};
use std::cell::RefCell;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

pub const NUMERABLE_COUNT_LIMIT: i32 = 99;
const EMBLEM_SURFACE_SIZE: u32 = 256;
const NUMERABLE_ICON_NODE_NAME: &str = "GtkNumerableIcon";
const BACKGROUND_ICON_SIZE: u32 = 48;
const EMBLEM_BORDER_RATIO: f64 = 0.06;
const EMBLEM_TEXT_RATIO: f64 = 0.75;
const EMBLEM_COMPOSITE_DIVISOR: u32 = 2;
const BADGE_CIRCLE_SEGMENTS: usize = 128;
const INITIAL_FONT_SIZE: f64 = 64.0;
const SYMBOLIC_ICON_SUFFIX: &str = "-symbolic";

#[derive(Debug)]
pub enum NumerableIconError {
    InvalidValue,
    MissingBaseIcon,
    Render(String),
}

impl fmt::Display for NumerableIconError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "numerable icon operation rejected: {self:?}")
    }
}

impl std::error::Error for NumerableIconError {}

/// The service returns an exact retained bold font and explicit itemization.
/// No font fallback, bidi/script discovery or filesystem lookup is inferred.
pub struct NumerableFont {
    pub font: Arc<Font>,
    pub shaping: TextShapingConfig,
    pub direction: TextShapeDirection,
}

pub trait NumerableFontProvider {
    fn bold_font(
        &self,
        text: &str,
        style: Option<&StyleContext>,
    ) -> Result<NumerableFont, NumerableIconError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum NumerableIconProperty {
    Count,
    Label,
    StyleContext,
    BackgroundIcon,
    BackgroundIconName,
}

#[derive(Clone)]
pub enum NumerableIconPropertyValue {
    Count(i32),
    Label(Option<Arc<str>>),
    StyleContext(Option<StyleContext>),
    BackgroundIcon(Option<Arc<ImageGicon>>),
    BackgroundIconName(Option<Arc<str>>),
}

#[derive(Clone)]
struct NumerableState {
    base_icon: Arc<ImageGicon>,
    count: i32,
    label: Option<Arc<str>>,
    rendered_label: Option<Arc<str>>,
    style_context: Option<StyleContext>,
    background_icon: Option<Arc<ImageGicon>>,
    background_icon_name: Option<Arc<str>>,
    background_pattern: Option<crate::css::CssImage>,
}

/// An Image created by NumerableIcon::image; it is refreshed while it still shows the
/// pixels installed last, and dropped once its content is replaced by someone else.
struct NumerableBinding {
    image: WeakImage,
    dimensions: PixelDimensions,
    installed: std::sync::Weak<ImagePixels>,
}

struct NumerableCache {
    dimensions: PixelDimensions,
    pixels: Arc<ImagePixels>,
}

struct NumerableInner {
    state: RefCell<NumerableState>,
    icons: Rc<dyn ImageIconProvider>,
    fonts: Rc<dyn NumerableFontProvider>,
    notify: Signal<NumerableIconProperty>,
    // Notifications queued while a generic property write runs (GObject's notify freeze).
    frozen: RefCell<Option<Vec<NumerableIconProperty>>>,
    style_watch: RefCell<Option<StyleWatch>>,
    bindings: RefCell<Vec<NumerableBinding>>,
    cache: RefCell<Option<NumerableCache>>,
    last_error: RefCell<Option<String>>,
}

#[derive(Clone)]
pub struct NumerableIcon(Rc<NumerableInner>);

#[derive(Clone)]
pub struct WeakNumerableIcon(Weak<NumerableInner>);

impl WeakNumerableIcon {
    pub fn upgrade(&self) -> Option<NumerableIcon> {
        self.0.upgrade().map(NumerableIcon)
    }
}

impl NumerableIcon {
    pub fn new(
        base_icon: Arc<ImageGicon>,
        icons: Rc<dyn ImageIconProvider>,
        fonts: Rc<dyn NumerableFontProvider>,
    ) -> Result<Self, NumerableIconError> {
        validate_icon(&base_icon)?;
        Ok(Self(Rc::new(NumerableInner {
            state: RefCell::new(NumerableState {
                base_icon,
                count: 0,
                label: None,
                rendered_label: None,
                style_context: None,
                background_icon: None,
                background_icon_name: None,
                background_pattern: None,
            }),
            icons,
            fonts,
            notify: Signal::new(),
            frozen: RefCell::new(None),
            style_watch: RefCell::new(None),
            bindings: RefCell::new(Vec::new()),
            cache: RefCell::new(None),
            last_error: RefCell::new(None),
        })))
    }

    pub fn new_with_style_context(
        base_icon: Arc<ImageGicon>,
        style: StyleContext,
        icons: Rc<dyn ImageIconProvider>,
        fonts: Rc<dyn NumerableFontProvider>,
    ) -> Result<Self, NumerableIconError> {
        let result = Self::new(base_icon, icons, fonts)?;
        result.set_style_context(style);
        Ok(result)
    }

    pub fn downgrade(&self) -> WeakNumerableIcon {
        WeakNumerableIcon(Rc::downgrade(&self.0))
    }

    pub fn get_count(&self) -> i32 {
        self.0.state.borrow().count
    }

    pub fn get_label(&self) -> Option<Arc<str>> {
        self.0.state.borrow().label.clone()
    }

    pub fn get_style_context(&self) -> Option<StyleContext> {
        self.0.state.borrow().style_context.clone()
    }

    pub fn get_background_gicon(&self) -> Option<Arc<ImageGicon>> {
        let state = self.0.state.borrow();
        state
            .background_icon_name
            .is_none()
            .then(|| state.background_icon.clone())
            .flatten()
    }

    pub fn get_background_icon_name(&self) -> Option<Arc<str>> {
        self.0.state.borrow().background_icon_name.clone()
    }

    pub fn property(&self, property: NumerableIconProperty) -> NumerableIconPropertyValue {
        let state = self.0.state.borrow();
        match property {
            NumerableIconProperty::Count => NumerableIconPropertyValue::Count(state.count),
            NumerableIconProperty::Label => NumerableIconPropertyValue::Label(state.label.clone()),
            NumerableIconProperty::StyleContext => {
                NumerableIconPropertyValue::StyleContext(state.style_context.clone())
            }
            NumerableIconProperty::BackgroundIcon => {
                NumerableIconPropertyValue::BackgroundIcon(state.background_icon.clone())
            }
            NumerableIconProperty::BackgroundIconName => {
                NumerableIconPropertyValue::BackgroundIconName(state.background_icon_name.clone())
            }
        }
    }

    /// g_object_set: notifications freeze while the setter runs, the written property is
    /// queued even when its value is unchanged, and the thaw emits the queue newest first.
    pub fn set_property(
        &self,
        property: NumerableIconProperty,
        value: NumerableIconPropertyValue,
    ) -> Result<(), NumerableIconError> {
        let outer = self.0.frozen.replace(Some(Vec::new()));
        let result = self.write_property(property, value);
        let mut queue = self.0.frozen.replace(outer).unwrap_or_default();
        if result.is_ok() && !queue.contains(&property) {
            queue.push(property);
        }
        for queued in queue.iter().rev() {
            self.notify(*queued);
        }
        result
    }

    fn write_property(
        &self,
        property: NumerableIconProperty,
        value: NumerableIconPropertyValue,
    ) -> Result<(), NumerableIconError> {
        match (property, value) {
            (NumerableIconProperty::Count, NumerableIconPropertyValue::Count(value))
                if (-NUMERABLE_COUNT_LIMIT..=NUMERABLE_COUNT_LIMIT).contains(&value) =>
            {
                self.set_count(value);
                Ok(())
            }
            (NumerableIconProperty::Label, NumerableIconPropertyValue::Label(value)) => {
                self.set_label(value.as_deref());
                Ok(())
            }
            (
                NumerableIconProperty::StyleContext,
                NumerableIconPropertyValue::StyleContext(Some(value)),
            ) => {
                self.set_style_context(value);
                Ok(())
            }
            (
                NumerableIconProperty::BackgroundIcon,
                NumerableIconPropertyValue::BackgroundIcon(value),
            ) => self.set_background_gicon(value),
            (
                NumerableIconProperty::BackgroundIconName,
                NumerableIconPropertyValue::BackgroundIconName(value),
            ) => {
                self.set_background_icon_name(value.as_deref());
                Ok(())
            }
            _ => Err(NumerableIconError::InvalidValue),
        }
    }

    // These two setters preserve the pinned implementation's zero/NULL quirks:
    // removing a rendered emblem does not necessarily clear its stored getter.
    pub fn set_count(&self, count: i32) {
        if count == self.get_count() {
            return;
        }
        let clear_label = self.0.state.borrow().label.is_some() && count != 0;
        self.edit(|state| {
            state.rendered_label = None;
            if clear_label {
                state.label = None;
            }
        });
        if clear_label {
            self.notify(NumerableIconProperty::Label);
        }
        if count != 0 {
            let count = count.clamp(-NUMERABLE_COUNT_LIMIT, NUMERABLE_COUNT_LIMIT);
            self.edit(|state| {
                state.count = count;
                state.rendered_label = Some(Arc::from(count.to_string()));
            });
        }
        self.finish(NumerableIconProperty::Count);
    }

    pub fn set_label(&self, label: Option<&str>) {
        if label == self.get_label().as_deref() {
            return;
        }
        let clear_count = label.is_some() && self.get_count() != 0;
        self.edit(|state| {
            state.rendered_label = None;
            if clear_count {
                state.count = 0;
            }
        });
        if clear_count {
            self.notify(NumerableIconProperty::Count);
        }
        if let Some(label) = label {
            self.edit(|state| {
                state.label = (!label.is_empty()).then(|| Arc::from(label));
                state.rendered_label = state.label.clone();
            });
        }
        self.finish(NumerableIconProperty::Label);
    }

    pub fn set_background_gicon(
        &self,
        icon: Option<Arc<ImageGicon>>,
    ) -> Result<(), NumerableIconError> {
        if let Some(icon) = &icon {
            validate_icon(icon)?;
        }
        self.set_background(None, icon, NumerableIconProperty::BackgroundIcon);
        Ok(())
    }

    pub fn set_background_icon_name(&self, name: Option<&str>) {
        let icon = name.map(|name| Arc::new(themed_icon(name)));
        self.set_background(name, icon, NumerableIconProperty::BackgroundIconName);
    }

    fn set_background(
        &self,
        name: Option<&str>,
        icon: Option<Arc<ImageGicon>>,
        property: NumerableIconProperty,
    ) {
        let (changed, stale_name) = {
            let state = self.0.state.borrow();
            (
                state.background_icon != icon,
                state.background_icon_name.as_deref() != name,
            )
        };
        if changed || stale_name {
            self.edit(|state| {
                state.background_icon_name = name.map(Arc::from);
                state.background_icon = icon;
            });
        }
        if changed {
            self.finish(property);
        }
    }

    pub fn set_style_context(&self, style: StyleContext) {
        if self
            .get_style_context()
            .is_some_and(|current| current.id() == style.id())
        {
            return;
        }
        let watch = self.watch_style(&style);
        self.edit(|state| state.style_context = Some(style));
        self.retain_style_pattern();
        self.0.style_watch.replace(Some(watch));
        self.finish(NumerableIconProperty::StyleContext);
    }

    pub fn connect_notify(&self, callback: impl Fn(&NumerableIconProperty) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }

    /// The most recent failure to refresh bound Images after a change, cleared on success.
    pub fn last_error(&self) -> Option<String> {
        self.0.last_error.borrow().clone()
    }

    /// The returned concrete Image is updated while it still contains our last
    /// installed pixels. Replacing its content explicitly detaches that binding.
    pub fn image(&self, dimensions: PixelDimensions) -> Result<Image, NumerableIconError> {
        let pixels = self.render(dimensions)?;
        let image = Image::new_from_pixels(pixels.clone());
        let mut bindings = self.0.bindings.borrow_mut();
        bindings.retain(|binding| binding.image.upgrade().is_some());
        bindings.push(NumerableBinding {
            image: image.downgrade(),
            dimensions,
            installed: Arc::downgrade(&pixels),
        });
        Ok(image)
    }

    /// Composites the emblem over the bottom-right quarter of the scaled base icon.
    /// The result is cached until a property or the style context changes.
    pub fn render(
        &self,
        dimensions: PixelDimensions,
    ) -> Result<Arc<ImagePixels>, NumerableIconError> {
        if let Some(cache) = &*self.0.cache.borrow() {
            if cache.dimensions == dimensions {
                return Ok(cache.pixels.clone());
            }
        }
        let state = self.0.state.borrow().clone();
        let request = ImageIconRequest {
            icon: ImageIcon::Gicon(state.base_icon.clone()),
            semantic_size: IconSize::INVALID,
            width: dimensions.width(),
            height: dimensions.height(),
            use_fallback: true,
            force_size: true,
            symbolic: None,
        };
        let base = self
            .0
            .icons
            .load(&request)
            .map_err(render_error)?
            .ok_or(NumerableIconError::MissingBaseIcon)?;
        let base = scale_icon_pixels(base, dimensions.width(), dimensions.height())
            .map_err(render_error)?;
        let mut surface = copy_srgb(&base)?;
        if let Some(emblem) = self.emblem_for(&state)? {
            let size =
                (dimensions.width().min(dimensions.height()) / EMBLEM_COMPOSITE_DIVISOR).max(1);
            let emblem = scale_icon_pixels(emblem, size, size).map_err(render_error)?;
            surface
                .blit(
                    emblem.surface(),
                    emblem.dimensions().bounds(),
                    i64::from(dimensions.width() - size),
                    i64::from(dimensions.height() - size),
                )
                .map_err(render_error)?;
        }
        let pixels = Arc::new(ImagePixels::new(surface, RgbProfile::Srgb));
        self.0.cache.replace(Some(NumerableCache {
            dimensions,
            pixels: pixels.clone(),
        }));
        Ok(pixels)
    }

    pub fn emblem(&self) -> Result<Option<Arc<ImagePixels>>, NumerableIconError> {
        let state = self.0.state.borrow().clone();
        self.emblem_for(&state)
    }

    fn edit(&self, update: impl FnOnce(&mut NumerableState)) {
        update(&mut self.0.state.borrow_mut());
        self.0.cache.borrow_mut().take();
    }

    fn finish(&self, property: NumerableIconProperty) {
        let error = self.refresh_images().err().map(|error| error.to_string());
        *self.0.last_error.borrow_mut() = error;
        self.notify(property);
    }

    fn notify(&self, property: NumerableIconProperty) {
        if let Some(queue) = self.0.frozen.borrow_mut().as_mut() {
            if !queue.contains(&property) {
                queue.push(property);
            }
            return;
        }
        self.0.notify.emit(&property);
    }

    fn watch_style(&self, style: &StyleContext) -> StyleWatch {
        let weak = self.downgrade();
        style.watch_path(move |_| {
            if let Some(icon) = weak.upgrade() {
                icon.style_changed();
            }
        })
    }

    // GTK keeps the previous background pattern when the style supplies none.
    fn retain_style_pattern(&self) {
        let pattern = self
            .get_style_context()
            .and_then(|style| numerable_style(&style).ok())
            .and_then(|computed| computed.background_image)
            .and_then(|image| image.first_image().cloned());
        if pattern.is_some() {
            self.edit(|state| state.background_pattern = pattern);
        }
    }

    fn style_changed(&self) {
        self.0.cache.borrow_mut().take();
        self.retain_style_pattern();
        let result = self.get_style_context().map_or(Ok(()), |style| {
            self.0.style_watch.replace(Some(self.watch_style(&style)));
            self.refresh_images()
        });
        *self.0.last_error.borrow_mut() = result.err().map(|error| error.to_string());
    }

    fn refresh_images(&self) -> Result<(), NumerableIconError> {
        let bindings = std::mem::take(&mut *self.0.bindings.borrow_mut());
        let mut kept = Vec::new();
        let mut first_error = None;
        for mut binding in bindings {
            let Some(image) = binding.image.upgrade() else {
                continue;
            };
            let expected = image.snapshot();
            let showing_ours = binding
                .installed
                .upgrade()
                .zip(expected.storage.pixels())
                .is_some_and(|(ours, current)| Arc::ptr_eq(&ours, current));
            if image.widget().is_destroyed() || !showing_ours {
                continue;
            }
            let result = self.render(binding.dimensions).and_then(|pixels| {
                binding.installed = Arc::downgrade(&pixels);
                let same_format = expected.storage.pixels().is_some_and(|current| {
                    current.dimensions() == pixels.dimensions()
                        && current.profile() == pixels.profile()
                });
                let result = if same_format {
                    image.set_raster_frame(pixels, &expected).map(drop)
                } else {
                    image.set_from_pixels(Some(pixels)).map(drop)
                };
                result.map_err(render_error)
            });
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
            kept.push(binding);
        }
        let mut bindings = self.0.bindings.borrow_mut();
        kept.append(&mut bindings);
        *bindings = kept;
        first_error.map_or(Ok(()), Err)
    }

    /// Draws the 256-pixel badge: a style-colored ring (or gradient/background icon)
    /// with the label shaped to three quarters of the inner diameter.
    fn emblem_for(
        &self,
        state: &NumerableState,
    ) -> Result<Option<Arc<ImagePixels>>, NumerableIconError> {
        let Some(text) = &state.rendered_label else {
            return Ok(None);
        };
        let dimensions =
            PixelDimensions::new(EMBLEM_SURFACE_SIZE, EMBLEM_SURFACE_SIZE).map_err(render_error)?;
        let mut foreground =
            ProfiledColor::from_pixel(RgbaPixel::new(255, 255, 255, 255), RgbProfile::Srgb);
        let mut background =
            ProfiledColor::from_pixel(RgbaPixel::new(0, 0, 0, 255), RgbProfile::Srgb);
        let mut gradient = state.background_pattern.clone();
        if let Some(style) = &state.style_context {
            let computed = numerable_style(style)?;
            foreground = computed.color;
            background = computed.background;
            gradient = computed
                .background_image
                .and_then(|image| image.first_image().cloned())
                .or(gradient);
        }
        let mut image_background = None;
        if let Some(icon) = &state.background_icon {
            let request = ImageIconRequest {
                icon: ImageIcon::Gicon(icon.clone()),
                semantic_size: IconSize::INVALID,
                width: BACKGROUND_ICON_SIZE,
                height: BACKGROUND_ICON_SIZE,
                use_fallback: true,
                force_size: true,
                symbolic: None,
            };
            if let Some(pixels) = self.0.icons.load(&request).map_err(render_error)? {
                let scaled = scale_icon_pixels(pixels, EMBLEM_SURFACE_SIZE, EMBLEM_SURFACE_SIZE)
                    .map_err(render_error)?;
                image_background = Some(copy_srgb(&scaled)?);
            }
        }
        let mut fills = Vec::<VectorPaintFill>::new();
        let border = if image_background.is_some()
            || (state.background_icon.is_none() && gradient.is_some())
        {
            0.0
        } else {
            f64::from(EMBLEM_SURFACE_SIZE) * EMBLEM_BORDER_RATIO
        };
        if image_background.is_none() {
            let radius = f64::from(EMBLEM_SURFACE_SIZE) / 2.0;
            let size = f64::from(EMBLEM_SURFACE_SIZE);
            let area = crate::geometry::LogicalRect {
                x: 0.0,
                y: 0.0,
                width: size,
                height: size,
            };
            let ink = match gradient.filter(|_| state.background_icon.is_none()) {
                Some(image) => image.draw(area).map_err(render_error)?,
                None => None,
            };
            if let Some(ink) = ink {
                fills.push(circle_fill(radius, ink.paint)?);
            } else {
                fills.push(circle_fill(radius, VectorPaint::Solid(background))?);
                fills.push(circle_fill(
                    radius - border,
                    VectorPaint::Solid(foreground),
                )?);
                fills.push(circle_fill(
                    radius - 2.0 * border,
                    VectorPaint::Solid(background),
                )?);
            }
        }
        let selected_font = self.0.fonts.bold_font(text, state.style_context.as_ref())?;
        let origin = PathPoint::new(0.0, 0.0).map_err(render_error)?;
        let options = ShapedTextLayoutOptions::new(
            origin,
            f64::from(EMBLEM_SURFACE_SIZE),
            INITIAL_FONT_SIZE,
            selected_font.direction,
        );
        let initial = ShapedTextLayout::from_text(
            selected_font.font.clone(),
            text,
            options,
            &selected_font.shaping,
        )
        .map_err(render_error)?;
        let maximum = layout_width(&initial).max(initial.height());
        if maximum <= 0.0 || !maximum.is_finite() {
            return Err(NumerableIconError::InvalidValue);
        }
        let text_size = (f64::from(EMBLEM_SURFACE_SIZE) - 2.0 * border.trunc()) * EMBLEM_TEXT_RATIO;
        let options = ShapedTextLayoutOptions {
            font_size: INITIAL_FONT_SIZE * text_size / maximum,
            ..options
        };
        let fitted =
            ShapedTextLayout::from_text(selected_font.font, text, options, &selected_font.shaping)
                .map_err(render_error)?;
        let position = PathPoint::new(
            (f64::from(EMBLEM_SURFACE_SIZE) - layout_width(&fitted)) / 2.0,
            (f64::from(EMBLEM_SURFACE_SIZE) - fitted.height()) / 2.0,
        )
        .map_err(render_error)?;
        let text_fills = fitted
            .positioned(position)
            .map_err(render_error)?
            .vector_fills(FlattenOptions::default(), foreground)
            .map_err(render_error)?;
        fills.extend(text_fills.into_iter().map(VectorPaintFill::from));
        let scene = VectorScene::prepare_paints(
            dimensions,
            RgbaPixel::TRANSPARENT,
            RgbProfile::Srgb,
            VectorCoverage::FourSamples,
            &fills,
        )
        .map_err(render_error)?;
        let glyphs = render_vector_cpu(&scene).map_err(render_error)?;
        let surface = if let Some(mut background) = image_background {
            background
                .blit(&glyphs, dimensions.bounds(), 0, 0)
                .map_err(render_error)?;
            background
        } else {
            glyphs
        };
        Ok(Some(Arc::new(ImagePixels::new(surface, RgbProfile::Srgb))))
    }
}

/// Style of the GtkNumerableIcon element GTK appends to the context path while reading colors,
/// background pattern and font; the context itself keeps its path.
fn numerable_style(
    style: &StyleContext,
) -> Result<crate::css::CssComputedStyle, NumerableIconError> {
    let state = style.get_state();
    let capture = style.capture().map_err(render_error)?;
    Ok(capture
        .child(NUMERABLE_ICON_NODE_NAME, &[], state)
        .map_err(render_error)?
        .computed())
}

fn layout_width(layout: &ShapedTextLayout) -> f64 {
    layout
        .lines()
        .iter()
        .map(|line| line.width())
        .fold(0.0, f64::max)
}

fn validate_icon(icon: &ImageGicon) -> Result<(), NumerableIconError> {
    let empty = match icon {
        ImageGicon::Themed(names) => names.is_empty(),
        ImageGicon::File(path) => path.as_os_str().is_empty(),
        ImageGicon::Bytes { mime_type, bytes } => mime_type.is_empty() || bytes.is_empty(),
        _ => false,
    };
    if empty {
        Err(NumerableIconError::InvalidValue)
    } else {
        Ok(())
    }
}

/// Builds GThemedIcon's dash-truncated fallback list, followed by the opposite
/// symbolic/regular variant of every name.
fn themed_icon(name: &str) -> ImageGicon {
    let mut names = Vec::<Arc<str>>::new();
    let mut append = |name: String| {
        if !names.iter().any(|current| **current == *name) {
            names.push(Arc::from(name));
        }
    };
    let symbolic = name.ends_with(SYMBOLIC_ICON_SUFFIX);
    let mut current = name.strip_suffix(SYMBOLIC_ICON_SUFFIX).unwrap_or(name);
    let mut primaries = Vec::new();
    loop {
        primaries.push(current);
        let Some(index) = current.rfind('-') else {
            break;
        };
        current = &current[..index];
    }
    for primary in &primaries {
        append(if symbolic {
            format!("{primary}{SYMBOLIC_ICON_SUFFIX}")
        } else {
            (*primary).to_owned()
        });
    }
    for primary in &primaries {
        append(if symbolic {
            (*primary).to_owned()
        } else {
            format!("{primary}{SYMBOLIC_ICON_SUFFIX}")
        });
    }
    ImageGicon::Themed(names.into())
}

fn copy_srgb(pixels: &ImagePixels) -> Result<CpuSurface, NumerableIconError> {
    let dimensions = pixels.dimensions();
    let mut surface = CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT).map_err(render_error)?;
    for y in 0..dimensions.height() {
        for x in 0..dimensions.width() {
            let pixel = pixels.surface().pixel(x, y).expect("bounded source pixel");
            let pixel = ProfiledColor::from_pixel(pixel, pixels.profile())
                .convert(RgbProfile::Srgb)
                .color
                .to_pixel();
            surface.set_pixel(x, y, pixel).map_err(render_error)?;
        }
    }
    Ok(surface)
}

fn circle_fill(radius: f64, paint: VectorPaint) -> Result<VectorPaintFill, NumerableIconError> {
    let center = f64::from(EMBLEM_SURFACE_SIZE) / 2.0;
    let mut commands = Vec::with_capacity(BADGE_CIRCLE_SEGMENTS + 1);
    for index in 0..BADGE_CIRCLE_SEGMENTS {
        let angle = std::f64::consts::TAU * index as f64 / BADGE_CIRCLE_SEGMENTS as f64;
        let point = PathPoint::new(center + radius * angle.cos(), center + radius * angle.sin())
            .map_err(render_error)?;
        commands.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        });
    }
    commands.push(PathCommand::Close);
    let path = PathSnapshot::from_commands(commands)
        .map_err(render_error)?
        .flatten(FlattenOptions::default())
        .map_err(render_error)?;
    Ok(VectorPaintFill {
        path: Arc::new(path),
        paint,
        rule: PathFillRule::NonZero,
    })
}

fn render_error(error: impl fmt::Display) -> NumerableIconError {
    NumerableIconError::Render(error.to_string())
}
