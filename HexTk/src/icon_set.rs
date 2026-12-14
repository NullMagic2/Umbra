//! Module: hex_toolkit.icon_set
//! Purpose: Own icon variants, source policies, named size registrations and factories.
//! Created: 2026-10-25
//! Architecture: Explicit registries replace ambient GTK globals; sources retain immutable
//! ImagePixels or path/name metadata. Metadata getters do no theme discovery or rendering.
//! Reference: GTK3 IconSource, IconSet, IconFactory, IconSize docs;
//! gtk/deprecated/gtkiconfactory.c, gtkstock.c, gtkrender.c, gtkcssenumvalue.c (gtk-3-24), GTK
//! contributors, LGPL-2.0-or-later.
//! Pixel effects follow pixman0.44.2 (Red Hat, Inc., Soren Sandmann Pedersen and SuSE; notices in
//! reference/pixman-icon-effects-LICENSE.txt). No GTK implementation or binding is retained.

use crate::css::CssIconEffect;
use crate::gdk_cairo::{GdkRasterError, GdkRasterServices, GdkRasterSurface};
use crate::gdk_window::GdkWindow;
use crate::identity::OwnerId;
use crate::image::{ImageError, ImageIconProvider, ImagePixels};
use crate::style_context::{StyleContext, StyleContextError, StyleDirection};
use crate::widget_path::WidgetPathState;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const STOCK_KEY_F1: u32 = 0xffbe;
const STOCK_PRIVATE_NON_STATIC_MASK: u32 = 1 << 29;
const STOCK_TRANSLATION_DOMAIN: &str = "gtk30";
const ICON_NATURAL_SIZE: i32 = -1;
const ICON_NATURAL_THEME_SIDE: u32 = 48;
const ICON_INVALID_THEME_SIDE: u32 = 24;
const ICON_MISSING_NAME: &str = "image-missing";
const ICON_DIM_OPACITY: f64 = 0.5;
const ICON_HIGHLIGHT_GRAY: f64 = 0.1;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct IconSize(pub i32);

impl IconSize {
    pub const NATURAL: Self = Self(ICON_NATURAL_SIZE);
    pub const INVALID: Self = Self(0);
    pub const MENU: Self = Self(1);
    pub const SMALL_TOOLBAR: Self = Self(2);
    pub const LARGE_TOOLBAR: Self = Self(3);
    pub const BUTTON: Self = Self(4);
    pub const DRAG_AND_DROP: Self = Self(5);
    pub const DIALOG: Self = Self(6);
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconDataError {
    InvalidName,
    InvalidFilename,
    InvalidSize,
    DuplicateName,
    UnknownSize,
    EmptySource,
}

#[derive(Clone, Debug)]
struct RegisteredSize {
    name: String,
    width: i32,
    height: i32,
}

/// IDs retain insertion order. Aliases resolve to the same ID; primary names and
/// dimensions remain stable. Per-desktop size overrides require a separate policy.
#[derive(Clone)]
pub struct IconSizes(Rc<RefCell<SizeRegistry>>);

struct SizeRegistry {
    sizes: Vec<RegisteredSize>,
    names: BTreeMap<String, IconSize>,
}

impl Default for IconSizes {
    fn default() -> Self {
        Self::new()
    }
}

impl IconSizes {
    pub fn new() -> Self {
        let sizes = Self(Rc::new(RefCell::new(SizeRegistry {
            sizes: Vec::new(),
            names: BTreeMap::new(),
        })));
        for (name, side) in [
            ("gtk-menu", 16),
            ("gtk-small-toolbar", 16),
            ("gtk-large-toolbar", 24),
            ("gtk-button", 16),
            ("gtk-dnd", 32),
            ("gtk-dialog", 48),
        ] {
            sizes.register(name, side, side).expect("builtin icon size");
        }
        sizes
    }

    fn entry<R>(&self, size: IconSize, read: impl FnOnce(&RegisteredSize) -> R) -> Option<R> {
        let index = usize::try_from(size.0.checked_sub(1)?).ok()?;
        self.0.borrow().sizes.get(index).map(read)
    }

    pub fn from_name(&self, name: &str) -> IconSize {
        let registry = self.0.borrow();
        registry
            .names
            .get(name)
            .copied()
            .unwrap_or(IconSize::INVALID)
    }

    pub fn get_name(&self, size: IconSize) -> Option<String> {
        self.entry(size, |size| size.name.clone())
    }

    pub fn lookup(&self, size: IconSize) -> Option<(i32, i32)> {
        self.entry(size, |size| (size.width, size.height))
    }

    // GTK3's deprecated settings lookup now uses the same semantic-size table.
    pub fn lookup_for_settings(&self, size: IconSize) -> Option<(i32, i32)> {
        self.lookup(size)
    }

    pub fn register(&self, name: &str, width: i32, height: i32) -> Result<IconSize, IconDataError> {
        validate_name(name)?;
        if width <= 0 || height <= 0 {
            return Err(IconDataError::InvalidSize);
        }
        let mut registry = self.0.borrow_mut();
        if registry.names.contains_key(name) {
            return Err(IconDataError::DuplicateName);
        }
        let size = IconSize(registry.sizes.len() as i32 + 1);
        registry.sizes.push(RegisteredSize {
            name: name.to_owned(),
            width,
            height,
        });
        registry.names.insert(name.to_owned(), size);
        Ok(size)
    }

    pub fn register_alias(&self, alias: &str, size: IconSize) -> Result<(), IconDataError> {
        validate_name(alias)?;
        if self.lookup(size).is_none() {
            return Err(IconDataError::UnknownSize);
        }
        let mut registry = self.0.borrow_mut();
        match registry.names.get(alias) {
            Some(known) if *known == size => Ok(()),
            Some(_) => Err(IconDataError::DuplicateName),
            None => {
                registry.names.insert(alias.to_owned(), size);
                Ok(())
            }
        }
    }

    pub fn all_sizes(&self) -> Vec<IconSize> {
        (1..=self.0.borrow().sizes.len())
            .map(|index| IconSize(index as i32))
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconDirection {
    #[default]
    None,
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconState {
    #[default]
    Normal,
    Active,
    Prelight,
    Selected,
    Insensitive,
    Inconsistent,
    Focused,
}

#[derive(Clone, Debug)]
enum SourceImage {
    Empty,
    Filename {
        path: PathBuf,
        cached: Option<Arc<ImagePixels>>,
    },
    Name(String),
    Pixels(Arc<ImagePixels>),
}

/// Direction/state/size and wildcard flags are independent. Replacing the image clears earlier
/// filename, name, pixel and cache ownership; copies share immutable pixels.
#[derive(Clone, Debug)]
pub struct IconSource {
    image: SourceImage,
    direction: IconDirection,
    state: IconState,
    size: IconSize,
    direction_wildcarded: bool,
    state_wildcarded: bool,
    size_wildcarded: bool,
}

impl Default for IconSource {
    fn default() -> Self {
        Self::new()
    }
}

impl IconSource {
    pub fn new() -> Self {
        Self {
            image: SourceImage::Empty,
            direction: IconDirection::None,
            state: IconState::Normal,
            size: IconSize::INVALID,
            direction_wildcarded: true,
            state_wildcarded: true,
            size_wildcarded: true,
        }
    }

    pub fn copy(&self) -> Self {
        self.clone()
    }

    pub fn free(self) {}

    pub fn get_direction(&self) -> IconDirection {
        self.direction
    }

    pub fn get_direction_wildcarded(&self) -> bool {
        self.direction_wildcarded
    }

    pub fn get_state(&self) -> IconState {
        self.state
    }

    pub fn get_state_wildcarded(&self) -> bool {
        self.state_wildcarded
    }

    pub fn get_size(&self) -> IconSize {
        self.size
    }

    pub fn get_size_wildcarded(&self) -> bool {
        self.size_wildcarded
    }

    pub fn set_direction(&mut self, direction: IconDirection) {
        self.direction = direction;
    }

    pub fn set_direction_wildcarded(&mut self, wildcarded: bool) {
        self.direction_wildcarded = wildcarded;
    }

    pub fn set_state(&mut self, state: IconState) {
        self.state = state;
    }

    pub fn set_state_wildcarded(&mut self, wildcarded: bool) {
        self.state_wildcarded = wildcarded;
    }

    pub fn set_size(&mut self, size: IconSize) {
        self.size = size;
    }

    pub fn set_size_wildcarded(&mut self, wildcarded: bool) {
        self.size_wildcarded = wildcarded;
    }

    pub fn get_filename(&self) -> Option<&Path> {
        match &self.image {
            SourceImage::Filename { path, .. } => Some(path),
            _ => None,
        }
    }

    pub fn get_icon_name(&self) -> Option<&str> {
        match &self.image {
            SourceImage::Name(name) => Some(name),
            _ => None,
        }
    }

    pub fn icon_names(&self) -> Vec<String> {
        let Some(name) = self.get_icon_name() else {
            return Vec::new();
        };
        match self.direction {
            IconDirection::None => vec![name.to_owned()],
            IconDirection::LeftToRight => vec![format!("{name}-ltr"), name.to_owned()],
            IconDirection::RightToLeft => vec![format!("{name}-rtl"), name.to_owned()],
        }
    }

    pub fn get_pixbuf(&self) -> Option<&Arc<ImagePixels>> {
        match &self.image {
            SourceImage::Pixels(pixels) => Some(pixels),
            SourceImage::Filename { cached, .. } => cached.as_ref(),
            _ => None,
        }
    }

    /// Render only this source's existing pixels. Wildcard flags independently
    /// control semantic-size scaling and CSS effects; no file/theme fallback runs.
    pub fn render_icon_pixbuf(
        &self,
        context: &StyleContext,
        size: IconSize,
        sizes: &IconSizes,
    ) -> Result<Arc<ImagePixels>, IconRenderError> {
        if size.0 <= IconSize::INVALID.0 && size.0 != ICON_NATURAL_SIZE {
            return Err(IconRenderError::InvalidSize);
        }
        let pixels = self
            .get_pixbuf()
            .cloned()
            .ok_or(IconRenderError::MissingIcon)?;
        let policy = IconRenderPolicy {
            direction: IconDirection::None,
            effect: current_icon_effect(context)?,
            size,
            scale: 1,
        };
        render_raster_icon(pixels, self, policy, sizes)
    }

    pub fn set_filename(&mut self, filename: Option<&Path>) -> Result<(), IconDataError> {
        self.image = match filename {
            None => SourceImage::Empty,
            Some(path) if !path.is_absolute() => return Err(IconDataError::InvalidFilename),
            Some(path) => SourceImage::Filename {
                path: path.to_owned(),
                cached: None,
            },
        };
        Ok(())
    }

    pub fn set_icon_name(&mut self, name: Option<&str>) -> Result<(), IconDataError> {
        if let Some(name) = name {
            validate_name(name)?;
        }
        self.image = name.map_or(SourceImage::Empty, |name| {
            SourceImage::Name(name.to_owned())
        });
        Ok(())
    }

    pub fn set_pixbuf(&mut self, pixels: Option<Arc<ImagePixels>>) {
        self.image = pixels.map_or(SourceImage::Empty, SourceImage::Pixels);
    }

    pub fn cache_filename_pixels(&mut self, pixels: Arc<ImagePixels>) -> bool {
        let SourceImage::Filename { cached, .. } = &mut self.image else {
            return false;
        };
        *cached = Some(pixels);
        true
    }

    pub fn matches(&self, direction: IconDirection, state: IconState, size: IconSize) -> bool {
        (self.direction_wildcarded || self.direction == direction)
            && (self.state_wildcarded || self.state == state)
            && (self.size_wildcarded || size.0 == ICON_NATURAL_SIZE || self.size == size)
    }

    fn specificity(&self) -> (bool, bool, bool) {
        (
            !self.direction_wildcarded,
            !self.state_wildcarded,
            !self.size_wildcarded,
        )
    }

    fn effect(&self, effect: CssIconEffect) -> CssIconEffect {
        if self.state_wildcarded {
            effect
        } else {
            CssIconEffect::None
        }
    }
}

/// References share sources and decoded files; copy duplicates source records. Rendering runs
/// outside source borrows; a source whose file fails to decode is removed from the set.
#[derive(Clone)]
pub struct IconSet(Rc<RefCell<Vec<IconSetEntry>>>);

#[derive(Clone)]
struct IconSetEntry {
    id: OwnerId,
    source: IconSource,
}

impl Default for IconSet {
    fn default() -> Self {
        Self::from_sources(Vec::new())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct IconNameRequest<'a> {
    pub names: &'a [&'a str],
    pub semantic_size: IconSize,
    pub logical_size: u32,
    pub scale: u32,
    pub allow_builtin: bool,
}

/// Decoders return immutable profiled pixels. The default is bounded Rust PNG
/// decoding; applications can explicitly supply additional format decoders.
pub trait IconFileDecoder {
    fn load(&self, path: &Path) -> Result<Arc<ImagePixels>, ImageError>;
}

pub struct IconRenderServices<'a> {
    pub sizes: &'a IconSizes,
    pub provider: Option<&'a dyn ImageIconProvider>,
    pub file_decoder: Option<&'a dyn IconFileDecoder>,
    pub raster: Option<&'a GdkRasterServices>,
}

impl<'a> IconRenderServices<'a> {
    pub fn new(sizes: &'a IconSizes, provider: Option<&'a dyn ImageIconProvider>) -> Self {
        Self {
            sizes,
            provider,
            file_decoder: None,
            raster: None,
        }
    }
}

#[derive(Debug)]
pub enum IconRenderError {
    Image(ImageError),
    Style(StyleContextError),
    Raster(GdkRasterError),
    InvalidSize,
    InvalidScale,
    MissingProvider,
    MissingIcon,
    Fallback {
        source: Option<Box<IconRenderError>>,
        fallback: Box<IconRenderError>,
    },
}

impl fmt::Display for IconRenderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "icon rendering rejected: {self:?}")
    }
}

impl std::error::Error for IconRenderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Image(error) => Some(error),
            Self::Style(error) => Some(error),
            Self::Raster(error) => Some(error),
            Self::Fallback { source, fallback } => {
                Some(source.as_deref().unwrap_or(fallback.as_ref()))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct IconRenderPolicy {
    direction: IconDirection,
    effect: CssIconEffect,
    size: IconSize,
    scale: u32,
}

fn current_icon_effect(context: &StyleContext) -> Result<CssIconEffect, IconRenderError> {
    let capture = context.capture().map_err(IconRenderError::Style)?;
    Ok(capture.computed().icon_effect)
}

impl IconSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn new_from_pixbuf(pixels: Arc<ImagePixels>) -> Self {
        let mut source = IconSource::new();
        source.set_pixbuf(Some(pixels));
        Self::from_sources(vec![source])
    }

    pub fn r#ref(&self) -> Self {
        self.clone()
    }

    pub fn unref(self) {}

    pub fn copy(&self) -> Self {
        Self::from_sources(self.sources())
    }

    fn from_sources(sources: Vec<IconSource>) -> Self {
        let entries = sources
            .into_iter()
            .map(|source| IconSetEntry {
                id: OwnerId::new(),
                source,
            })
            .collect();
        Self(Rc::new(RefCell::new(entries)))
    }

    pub fn add_source(&self, source: &IconSource) -> Result<(), IconDataError> {
        if matches!(source.image, SourceImage::Empty) {
            return Err(IconDataError::EmptySource);
        }
        let mut sources = self.0.borrow_mut();
        let position = sources
            .iter()
            .position(|known| known.source.specificity() <= source.specificity())
            .unwrap_or(sources.len());
        let entry = IconSetEntry {
            id: OwnerId::new(),
            source: source.clone(),
        };
        sources.insert(position, entry);
        Ok(())
    }

    pub fn sources(&self) -> Vec<IconSource> {
        self.0
            .borrow()
            .iter()
            .map(|entry| entry.source.clone())
            .collect()
    }

    pub fn select_sources(
        &self,
        direction: IconDirection,
        state: IconState,
        size: IconSize,
    ) -> Vec<IconSource> {
        let sources = self.0.borrow();
        sources
            .iter()
            .filter(|entry| entry.source.matches(direction, state, size))
            .map(|entry| entry.source.clone())
            .collect()
    }

    pub fn get_sizes(&self, registry: &IconSizes) -> Vec<IconSize> {
        let sources = self.0.borrow();
        if sources.iter().any(|entry| entry.source.size_wildcarded) {
            return registry.all_sizes();
        }
        sources
            .iter()
            .rev()
            .map(|entry| entry.source.size)
            .collect()
    }

    pub fn render_icon_pixbuf(
        &self,
        context: &StyleContext,
        size: IconSize,
        services: &IconRenderServices<'_>,
    ) -> Result<Arc<ImagePixels>, IconRenderError> {
        self.render_for_scale(context, size, 1, services)
    }

    pub fn render_icon_surface(
        &self,
        context: &StyleContext,
        size: IconSize,
        scale: u32,
        for_window: Option<&GdkWindow>,
        services: &IconRenderServices<'_>,
    ) -> Result<GdkRasterSurface, IconRenderError> {
        if scale == 0 || scale > i32::MAX as u32 {
            return Err(IconRenderError::InvalidScale);
        }
        if for_window.is_some_and(GdkWindow::is_destroyed) {
            return Err(IconRenderError::Raster(GdkRasterError::InvalidContext));
        }
        let pixels = self.render_for_scale(context, size, scale, services)?;
        let surface = match services.raster {
            Some(raster) => {
                raster.cairo_surface_create_from_pixbuf(&pixels, scale as i32, for_window)
            }
            None => crate::gdk_cairo::cairo_surface_create_from_pixbuf(
                &pixels,
                scale as i32,
                for_window,
            ),
        };
        surface.map_err(IconRenderError::Raster)
    }

    pub(crate) fn render_for_scale(
        &self,
        context: &StyleContext,
        size: IconSize,
        scale: u32,
        services: &IconRenderServices<'_>,
    ) -> Result<Arc<ImagePixels>, IconRenderError> {
        let policy = IconRenderPolicy {
            direction: match context.get_direction() {
                StyleDirection::None => IconDirection::None,
                StyleDirection::LeftToRight => IconDirection::LeftToRight,
                StyleDirection::RightToLeft => IconDirection::RightToLeft,
            },
            effect: current_icon_effect(context)?,
            size,
            scale,
        };
        self.render_sources(policy, services, false)
    }

    /// Legacy detail strings have no effect on rendering in GTK3. An absent context requests only
    /// the themed missing-image fallback; CSS state resolves immutably.
    pub fn render_icon(
        &self,
        context: Option<&StyleContext>,
        direction: IconDirection,
        state: IconState,
        size: IconSize,
        services: &IconRenderServices<'_>,
    ) -> Result<Arc<ImagePixels>, IconRenderError> {
        let flags = (match state {
            IconState::Prelight => WidgetPathState::PRELIGHT,
            IconState::Insensitive => WidgetPathState::INSENSITIVE,
            _ => WidgetPathState::NORMAL,
        })
        .union(match direction {
            IconDirection::None => WidgetPathState::NORMAL,
            IconDirection::LeftToRight => WidgetPathState::DIR_LTR,
            IconDirection::RightToLeft => WidgetPathState::DIR_RTL,
        });
        let effect = match context {
            Some(context) => {
                let computed = context.computed_for_state(flags);
                computed.map_err(IconRenderError::Style)?.icon_effect
            }
            None => CssIconEffect::None,
        };
        let policy = IconRenderPolicy {
            direction,
            effect,
            size,
            scale: 1,
        };
        self.render_sources(policy, services, context.is_none())
    }

    fn render_sources(
        &self,
        policy: IconRenderPolicy,
        services: &IconRenderServices<'_>,
        fallback_only: bool,
    ) -> Result<Arc<ImagePixels>, IconRenderError> {
        if policy.scale == 0 || policy.scale > i32::MAX as u32 {
            return Err(IconRenderError::InvalidScale);
        }
        // GTK3 selects PRELIGHT sources for both nontrivial CSS effects.
        let state = match policy.effect {
            CssIconEffect::None => IconState::Normal,
            CssIconEffect::Highlight | CssIconEffect::Dim => IconState::Prelight,
        };
        let entries = if fallback_only {
            Vec::new()
        } else {
            self.0.borrow().clone()
        };
        let mut failure = None;
        let matching = entries
            .iter()
            .filter(|entry| entry.source.matches(policy.direction, state, policy.size));
        for entry in matching {
            let source = &entry.source;
            let pixels = match &source.image {
                SourceImage::Empty => continue,
                SourceImage::Name(_) => match render_named_icon(source, policy, services) {
                    Ok(pixels) => return Ok(pixels),
                    Err(error) => {
                        failure = Some(error);
                        continue;
                    }
                },
                SourceImage::Pixels(pixels)
                | SourceImage::Filename {
                    cached: Some(pixels),
                    ..
                } => pixels.clone(),
                SourceImage::Filename { path, cached: None } => {
                    let decoded = match services.file_decoder {
                        Some(decoder) => decoder.load(path),
                        None => crate::image::load_icon_file_pixels(path),
                    };
                    let mut current = self.0.borrow_mut();
                    let position = current.iter().position(|known| known.id == entry.id);
                    match decoded {
                        Ok(pixels) => {
                            if let Some(position) = position {
                                current[position]
                                    .source
                                    .cache_filename_pixels(pixels.clone());
                            }
                            pixels
                        }
                        Err(error) => {
                            if let Some(position) = position {
                                current.remove(position);
                            }
                            failure = Some(IconRenderError::Image(error));
                            continue;
                        }
                    }
                }
            };
            match render_raster_icon(pixels, source, policy, services.sizes) {
                Ok(pixels) => return Ok(pixels),
                Err(error) => failure = Some(error),
            }
        }
        let mut fallback = IconSource::new();
        fallback.image = SourceImage::Name(ICON_MISSING_NAME.to_owned());
        let policy = IconRenderPolicy { scale: 1, ..policy };
        render_named_icon(&fallback, policy, services).map_err(|error| IconRenderError::Fallback {
            source: failure.map(Box::new),
            fallback: Box::new(error),
        })
    }
}

fn render_named_icon(
    source: &IconSource,
    policy: IconRenderPolicy,
    services: &IconRenderServices<'_>,
) -> Result<Arc<ImagePixels>, IconRenderError> {
    let provider = services.provider.ok_or(IconRenderError::MissingProvider)?;
    let logical_size = match services.sizes.lookup(policy.size) {
        Some((width, height)) => width.min(height) as u32,
        None if policy.size.0 == ICON_NATURAL_SIZE => {
            let name = source.get_icon_name().ok_or(IconRenderError::MissingIcon)?;
            let sizes = provider
                .available_icon_sizes(name)
                .map_err(IconRenderError::Image)?;
            if sizes.contains(&ICON_NATURAL_SIZE) {
                ICON_NATURAL_THEME_SIDE
            } else {
                sizes
                    .into_iter()
                    .filter_map(|size| u32::try_from(size).ok().filter(|size| *size > 0))
                    .min_by_key(|size| size.abs_diff(ICON_NATURAL_THEME_SIDE))
                    .unwrap_or(ICON_NATURAL_THEME_SIDE)
            }
        }
        None => ICON_INVALID_THEME_SIDE,
    };
    let names = source.icon_names();
    let names: Vec<_> = names.iter().map(String::as_str).collect();
    let request = IconNameRequest {
        names: &names,
        semantic_size: policy.size,
        logical_size,
        scale: policy.scale,
        allow_builtin: source.direction != IconDirection::None,
    };
    let loaded = provider
        .load_icon_names(&request)
        .map_err(IconRenderError::Image)?;
    let pixels = loaded.ok_or(IconRenderError::MissingIcon)?;
    apply_icon_effect(pixels, source.effect(policy.effect))
}

fn render_raster_icon(
    mut pixels: Arc<ImagePixels>,
    source: &IconSource,
    policy: IconRenderPolicy,
    sizes: &IconSizes,
) -> Result<Arc<ImagePixels>, IconRenderError> {
    if source.size_wildcarded && policy.size.0 != ICON_NATURAL_SIZE {
        let (width, height) = sizes
            .lookup(policy.size)
            .ok_or(IconRenderError::InvalidSize)?;
        pixels = crate::image::scale_icon_pixels(pixels, width as u32, height as u32)
            .map_err(IconRenderError::Image)?;
    }
    pixels = apply_icon_effect(pixels, source.effect(policy.effect))?;
    if policy.scale != 1 {
        let size = pixels.dimensions();
        let scaled = size
            .width()
            .checked_mul(policy.scale)
            .zip(size.height().checked_mul(policy.scale));
        let (width, height) = scaled.ok_or(IconRenderError::InvalidSize)?;
        pixels = crate::image::scale_icon_pixels(pixels, width, height)
            .map_err(IconRenderError::Image)?;
    }
    Ok(pixels)
}

// GTK effects use byte-premultiplied Cairo storage. Highlight follows pixman0.44.2's
// single-precision color-dodge path; solid gray keeps Cairo's 16-bit quantization.
pub(crate) fn apply_icon_effect(
    pixels: Arc<ImagePixels>,
    effect: CssIconEffect,
) -> Result<Arc<ImagePixels>, IconRenderError> {
    if effect == CssIconEffect::None {
        return Ok(pixels);
    }
    let mut surface = pixels.surface().clone();
    let dimensions = surface.dimensions();
    let rgba = pixels.has_alpha();
    let gray = (ICON_HIGHLIGHT_GRAY * f64::from(u16::MAX) + 0.5) as u16;
    let gray = f32::from(gray) * (1.0 / f32::from(u16::MAX));
    let dim_mask = (ICON_DIM_OPACITY * f64::from(u16::MAX) + 0.5) as u16;
    let dim_keep = u8::MAX - (dim_mask >> u8::BITS) as u8;
    for y in 0..dimensions.height() {
        for x in 0..dimensions.width() {
            let pixel = surface.pixel(x, y).ok_or(IconRenderError::InvalidSize)?;
            let premultiplied = [pixel.red, pixel.green, pixel.blue]
                .map(|channel| crate::gdk_cairo::premultiplied_channel(channel, pixel.alpha) as u8);
            let (channels, alpha) = match effect {
                CssIconEffect::None => unreachable!("effect-free sources return before copying"),
                CssIconEffect::Dim => (
                    premultiplied.map(|channel| {
                        crate::gdk_cairo::premultiplied_channel(channel, dim_keep) as u8
                    }),
                    if rgba {
                        crate::gdk_cairo::premultiplied_channel(pixel.alpha, dim_keep) as u8
                    } else {
                        u8::MAX
                    },
                ),
                CssIconEffect::Highlight => {
                    let da = f32::from(pixel.alpha) * (1.0 / f32::from(u8::MAX));
                    let sa = da;
                    let s = gray * sa;
                    let channels = premultiplied.map(|channel| {
                        let d = f32::from(channel) * (1.0 / f32::from(u8::MAX));
                        let outside = (1.0 - sa) * d + (1.0 - da) * s;
                        let blended = if d.abs() < f32::MIN_POSITIVE {
                            0.0
                        } else if d * sa >= sa * da - s * da || (sa - s).abs() < f32::MIN_POSITIVE {
                            sa * da
                        } else {
                            sa * sa * d / (sa - s)
                        };
                        icon_effect_float_byte(outside + blended)
                    });
                    let alpha = if rgba {
                        icon_effect_float_byte(da + sa - da * sa)
                    } else {
                        u8::MAX
                    };
                    (channels, alpha)
                }
            };
            let channels =
                channels.map(|channel| crate::gdk_cairo::unpremultiplied_channel(channel, alpha));
            surface
                .set_pixel(
                    x,
                    y,
                    crate::surface::RgbaPixel::new(channels[0], channels[1], channels[2], alpha),
                )
                .map_err(ImageError::from)
                .map_err(IconRenderError::Image)?;
        }
    }
    let result = ImagePixels::new_with_channels(surface, pixels.profile(), pixels.channels())
        .map_err(ImageError::from)
        .map_err(IconRenderError::Image)?;
    Ok(Arc::new(result))
}

fn icon_effect_float_byte(value: f32) -> u8 {
    let value = (value.clamp(0.0, 1.0) * (u32::from(u8::MAX) + 1) as f32) as u32;
    (value - (value >> u8::BITS)) as u8
}

type IconFactoryEntries = RefCell<BTreeMap<String, IconSet>>;

/// Construction records a weak inventory entry in the explicit registry. Inventory
/// membership never gives a factory default lookup priority or keeps it alive.
#[derive(Clone)]
pub struct IconFactory(Rc<IconFactoryEntries>);

impl IconFactory {
    pub fn new(registry: &IconFactories) -> Self {
        let factory = Self::detached();
        registry.admit_factory(&factory);
        factory
    }

    fn detached() -> Self {
        Self(Rc::new(RefCell::new(BTreeMap::new())))
    }

    pub fn add(&self, stock_id: &str, icons: &IconSet) -> Result<(), IconDataError> {
        validate_name(stock_id)?;
        self.0
            .borrow_mut()
            .insert(stock_id.to_owned(), icons.clone());
        Ok(())
    }

    pub fn lookup(&self, stock_id: &str) -> Option<IconSet> {
        self.0.borrow().get(stock_id).cloned()
    }

    pub fn add_default(&self, defaults: &IconFactories) {
        defaults.add(self);
    }

    pub fn remove_default(&self, defaults: &IconFactories) -> bool {
        defaults.remove(self)
    }
}

/// The most recently added factory wins; duplicate additions each count and removal releases
/// the first match. Builtin named sources are the final fallback and need a theme provider.
#[derive(Clone)]
pub struct IconFactories(Rc<IconFactoryRegistry>);

struct IconFactoryRegistry {
    callers: RefCell<Vec<IconFactory>>,
    all: RefCell<Vec<Weak<IconFactoryEntries>>>,
    // Built at the first stock lookup: every style context and image owns a
    // registry, and few of them ever serve one.
    builtin: std::cell::OnceCell<IconFactory>,
}

impl Default for IconFactories {
    fn default() -> Self {
        Self::new()
    }
}

impl IconFactories {
    pub fn new() -> Self {
        Self(Rc::new(IconFactoryRegistry {
            callers: RefCell::new(Vec::new()),
            all: RefCell::new(Vec::new()),
            builtin: std::cell::OnceCell::new(),
        }))
    }

    fn builtin(&self) -> &IconFactory {
        self.0.builtin.get_or_init(builtin_icon_factory)
    }

    pub fn add(&self, factory: &IconFactory) {
        self.admit_factory(factory);
        self.0.callers.borrow_mut().insert(0, factory.clone());
    }

    pub fn remove(&self, factory: &IconFactory) -> bool {
        let mut factories = self.0.callers.borrow_mut();
        let found = factories
            .iter()
            .position(|known| Rc::ptr_eq(&known.0, &factory.0));
        found.map(|position| factories.remove(position)).is_some()
    }

    pub fn lookup_default(&self, stock_id: &str) -> Option<IconSet> {
        let callers = self.0.callers.borrow();
        let found = callers.iter().find_map(|factory| factory.lookup(stock_id));
        found.or_else(|| self.builtin().lookup(stock_id))
    }

    pub fn list_ids(&self) -> Vec<String> {
        let mut names: BTreeSet<_> = self.builtin().0.borrow().keys().cloned().collect();
        let factories: Vec<_> = self
            .0
            .all
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .collect();
        for factory in factories {
            names.extend(factory.borrow().keys().cloned());
        }
        names.into_iter().collect()
    }

    fn admit_factory(&self, factory: &IconFactory) {
        let mut inventory = self.0.all.borrow_mut();
        inventory.retain(|known| known.strong_count() != 0);
        let weak = Rc::downgrade(&factory.0);
        if !inventory.iter().any(|known| Weak::ptr_eq(known, &weak)) {
            inventory.push(weak);
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StockItem {
    pub stock_id: String,
    pub label: Option<String>,
    pub modifier: u32,
    pub keyval: u32,
    pub translation_domain: Option<String>,
}

pub fn stock_list_ids(registry: &StockRegistry) -> Vec<String> {
    registry.list_ids()
}

impl StockItem {
    pub fn copy(&self) -> Self {
        self.clone()
    }

    pub fn free(self) {}
}

fn validate_name(name: &str) -> Result<(), IconDataError> {
    if name.contains('\0') {
        return Err(IconDataError::InvalidName);
    }
    Ok(())
}

pub type StockTranslate = Rc<dyn Fn(&str) -> String>;

struct StockRegistryInner {
    items: RefCell<BTreeMap<String, StockItem>>,
    translate: RefCell<BTreeMap<String, StockTranslate>>,
    factories: IconFactories,
}

/// An application registry owns copied stock records and per-domain translation callbacks;
/// no locale, theme discovery, icon loading or rendering occurs here.
#[derive(Clone)]
pub struct StockRegistry(Rc<StockRegistryInner>);

impl Default for StockRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl StockRegistry {
    pub fn new() -> Self {
        Self::with_services(
            &crate::accelerator::AcceleratorPolicy::default(),
            &IconFactories::new(),
        )
    }

    pub fn with_services(
        policy: &crate::accelerator::AcceleratorPolicy,
        factories: &IconFactories,
    ) -> Self {
        let primary = policy.primary_modifier();
        let items = BUILTIN_STOCK_ITEMS
            .iter()
            .map(|&(id, label, is_primary, keyval, context)| {
                let domain = match context {
                    Ordinary => STOCK_TRANSLATION_DOMAIN.to_owned(),
                    Navigation => format!("{STOCK_TRANSLATION_DOMAIN}-navigation"),
                    Media => format!("{STOCK_TRANSLATION_DOMAIN}-media"),
                };
                let item = StockItem {
                    stock_id: id.to_owned(),
                    label: Some(label.to_owned()),
                    modifier: if is_primary { primary } else { 0 },
                    keyval,
                    translation_domain: Some(domain),
                };
                (id.to_owned(), item)
            })
            .collect();
        Self(Rc::new(StockRegistryInner {
            items: RefCell::new(items),
            translate: RefCell::new(BTreeMap::new()),
            factories: factories.clone(),
        }))
    }

    pub fn icon_factories(&self) -> IconFactories {
        self.0.factories.clone()
    }

    pub fn add(&self, items: &[StockItem]) -> Result<(), IconDataError> {
        for item in items {
            if item.stock_id.is_empty() {
                return Err(IconDataError::InvalidName);
            }
            validate_name(&item.stock_id)?;
            for text in [&item.label, &item.translation_domain]
                .into_iter()
                .flatten()
            {
                validate_name(text)?;
            }
        }
        let mut known = self.0.items.borrow_mut();
        known.extend(
            items
                .iter()
                .map(|item| (item.stock_id.clone(), item.clone())),
        );
        Ok(())
    }

    pub fn add_static(&self, items: &'static [StockItem]) -> Result<(), IconDataError> {
        self.add(items)
    }

    pub fn set_translate_func(
        &self,
        domain: &str,
        callback: Option<StockTranslate>,
    ) -> Result<(), IconDataError> {
        validate_name(domain)?;
        let retired = match callback {
            Some(callback) => self
                .0
                .translate
                .borrow_mut()
                .insert(domain.to_owned(), callback),
            None => self.0.translate.borrow_mut().remove(domain),
        };
        drop(retired);
        Ok(())
    }

    pub fn lookup(&self, id: &str) -> Option<StockItem> {
        let mut item = self.0.items.borrow().get(id).cloned()?;
        item.modifier &= !STOCK_PRIVATE_NON_STATIC_MASK;
        let translator = item
            .translation_domain
            .as_ref()
            .and_then(|domain| self.0.translate.borrow().get(domain).cloned());
        if let (Some(translator), Some(label)) = (translator, item.label.as_ref()) {
            item.label = Some(translator(label));
        }
        Some(item)
    }

    pub fn list_ids(&self) -> Vec<String> {
        let mut names: BTreeSet<_> = self.0.items.borrow().keys().cloned().collect();
        names.extend(self.0.factories.list_ids());
        names.into_iter().rev().collect()
    }

    pub fn install_action(
        &self,
        environment: &crate::action::ActionEnvironment,
        id: &str,
        image: Option<Arc<ImagePixels>>,
    ) -> bool {
        let Some(item) = self.lookup(id) else {
            return false;
        };
        environment.register_stock(
            id,
            crate::action::ActionStockItem {
                label: item.label.unwrap_or_default(),
                accelerator: (item.keyval != 0).then_some(crate::accelerator::AcceleratorKey {
                    keyval: item.keyval,
                    modifiers: item.modifier,
                }),
                image,
            },
        );
        true
    }
}

#[derive(Clone, Copy)]
enum StockLabelContext {
    Ordinary,
    Navigation,
    Media,
}

use StockLabelContext::{Media, Navigation, Ordinary};

fn builtin_icon_factory() -> IconFactory {
    let factory = IconFactory::detached();
    for &(id, name, directional) in BUILTIN_STOCK_ICONS {
        let set = IconSet::new();
        let mut source = IconSource::new();
        source.image = SourceImage::Name(name.to_owned());
        if directional {
            source.set_direction_wildcarded(false);
            for direction in [IconDirection::LeftToRight, IconDirection::RightToLeft] {
                source.set_direction(direction);
                set.add_source(&source).expect("named builtin source");
            }
        } else {
            set.add_source(&source).expect("named builtin source");
        }
        factory.0.borrow_mut().insert(id.to_owned(), set);
    }
    factory
}

// (stock id, label, primary modifier, keyval, label context)
const BUILTIN_STOCK_ITEMS: &[(&str, &str, bool, u32, StockLabelContext)] = &[
    ("gtk-dialog-info", "Information", false, 0, Ordinary),
    ("gtk-dialog-warning", "Warning", false, 0, Ordinary),
    ("gtk-dialog-error", "Error", false, 0, Ordinary),
    ("gtk-dialog-question", "Question", false, 0, Ordinary),
    ("gtk-about", "_About", false, 0, Ordinary),
    ("gtk-add", "_Add", false, 0, Ordinary),
    ("gtk-apply", "_Apply", false, 0, Ordinary),
    ("gtk-bold", "_Bold", false, 0, Ordinary),
    ("gtk-cancel", "_Cancel", false, 0, Ordinary),
    ("gtk-cdrom", "_CD-ROM", false, 0, Ordinary),
    ("gtk-clear", "_Clear", false, 0, Ordinary),
    ("gtk-close", "_Close", true, 119, Ordinary),
    ("gtk-connect", "C_onnect", false, 0, Ordinary),
    ("gtk-convert", "_Convert", false, 0, Ordinary),
    ("gtk-copy", "_Copy", true, 99, Ordinary),
    ("gtk-cut", "Cu_t", true, 120, Ordinary),
    ("gtk-delete", "_Delete", false, 0, Ordinary),
    ("gtk-discard", "_Discard", false, 0, Ordinary),
    ("gtk-disconnect", "_Disconnect", false, 0, Ordinary),
    ("gtk-execute", "_Execute", false, 0, Ordinary),
    ("gtk-edit", "_Edit", false, 0, Ordinary),
    ("gtk-file", "_File", false, 0, Ordinary),
    ("gtk-find", "_Find", true, 102, Ordinary),
    (
        "gtk-find-and-replace",
        "Find and _Replace",
        true,
        114,
        Ordinary,
    ),
    ("gtk-floppy", "_Floppy", false, 0, Ordinary),
    ("gtk-fullscreen", "_Fullscreen", false, 0, Ordinary),
    (
        "gtk-leave-fullscreen",
        "_Leave Fullscreen",
        false,
        0,
        Ordinary,
    ),
    ("gtk-goto-bottom", "_Bottom", false, 0, Navigation),
    ("gtk-goto-first", "_First", false, 0, Navigation),
    ("gtk-goto-last", "_Last", false, 0, Navigation),
    ("gtk-goto-top", "_Top", false, 0, Navigation),
    ("gtk-go-back", "_Back", false, 0, Navigation),
    ("gtk-go-down", "_Down", false, 0, Navigation),
    ("gtk-go-forward", "_Forward", false, 0, Navigation),
    ("gtk-go-up", "_Up", false, 0, Navigation),
    ("gtk-harddisk", "_Hard Disk", false, 0, Ordinary),
    ("gtk-help", "_Help", false, STOCK_KEY_F1, Ordinary),
    ("gtk-home", "_Home", false, 0, Ordinary),
    ("gtk-indent", "Increase Indent", false, 0, Ordinary),
    ("gtk-unindent", "Decrease Indent", false, 0, Ordinary),
    ("gtk-index", "_Index", false, 0, Ordinary),
    ("gtk-info", "_Information", false, 0, Ordinary),
    ("gtk-italic", "_Italic", false, 0, Ordinary),
    ("gtk-jump-to", "_Jump to", false, 0, Ordinary),
    ("gtk-justify-center", "_Center", false, 0, Ordinary),
    ("gtk-justify-fill", "_Fill", false, 0, Ordinary),
    ("gtk-justify-left", "_Left", false, 0, Ordinary),
    ("gtk-justify-right", "_Right", false, 0, Ordinary),
    ("gtk-media-forward", "_Forward", false, 0, Media),
    ("gtk-media-next", "_Next", false, 0, Media),
    ("gtk-media-pause", "P_ause", false, 0, Media),
    ("gtk-media-play", "_Play", false, 0, Media),
    ("gtk-media-previous", "Pre_vious", false, 0, Media),
    ("gtk-media-record", "_Record", false, 0, Media),
    ("gtk-media-rewind", "R_ewind", false, 0, Media),
    ("gtk-media-stop", "_Stop", false, 0, Media),
    ("gtk-network", "_Network", false, 0, Ordinary),
    ("gtk-new", "_New", true, 110, Ordinary),
    ("gtk-no", "_No", false, 0, Ordinary),
    ("gtk-ok", "_OK", false, 0, Ordinary),
    ("gtk-open", "_Open", true, 111, Ordinary),
    ("gtk-orientation-landscape", "Landscape", false, 0, Ordinary),
    ("gtk-orientation-portrait", "Portrait", false, 0, Ordinary),
    (
        "gtk-orientation-reverse-landscape",
        "Reverse landscape",
        false,
        0,
        Ordinary,
    ),
    (
        "gtk-orientation-reverse-portrait",
        "Reverse portrait",
        false,
        0,
        Ordinary,
    ),
    ("gtk-page-setup", "Page Set_up", false, 0, Ordinary),
    ("gtk-paste", "_Paste", true, 118, Ordinary),
    ("gtk-preferences", "_Preferences", false, 0, Ordinary),
    ("gtk-print", "_Print", false, 0, Ordinary),
    ("gtk-print-preview", "Print Pre_view", false, 0, Ordinary),
    ("gtk-properties", "_Properties", false, 0, Ordinary),
    ("gtk-quit", "_Quit", true, 113, Ordinary),
    ("gtk-redo", "_Redo", false, 0, Ordinary),
    ("gtk-refresh", "_Refresh", false, 0, Ordinary),
    ("gtk-remove", "_Remove", false, 0, Ordinary),
    ("gtk-revert-to-saved", "_Revert", false, 0, Ordinary),
    ("gtk-save", "_Save", true, 115, Ordinary),
    ("gtk-save-as", "Save _As", false, 0, Ordinary),
    ("gtk-select-all", "Select _All", false, 0, Ordinary),
    ("gtk-select-color", "_Color", false, 0, Ordinary),
    ("gtk-select-font", "_Font", false, 0, Ordinary),
    ("gtk-sort-ascending", "_Ascending", false, 0, Ordinary),
    ("gtk-sort-descending", "_Descending", false, 0, Ordinary),
    ("gtk-spell-check", "_Spell Check", false, 0, Ordinary),
    ("gtk-stop", "_Stop", false, 0, Ordinary),
    ("gtk-strikethrough", "_Strikethrough", false, 0, Ordinary),
    ("gtk-undelete", "_Undelete", false, 0, Ordinary),
    ("gtk-underline", "_Underline", false, 0, Ordinary),
    ("gtk-undo", "_Undo", false, 0, Ordinary),
    ("gtk-yes", "_Yes", false, 0, Ordinary),
    ("gtk-zoom-100", "_Normal Size", false, 0, Ordinary),
    ("gtk-zoom-fit", "Best _Fit", false, 0, Ordinary),
    ("gtk-zoom-in", "Zoom _In", false, 0, Ordinary),
    ("gtk-zoom-out", "Zoom _Out", false, 0, Ordinary),
];

// (stock id, themed icon name, has -ltr/-rtl variants)
const BUILTIN_STOCK_ICONS: &[(&str, &str, bool)] = &[
    ("gtk-dialog-authentication", "dialog-password", false),
    ("gtk-dialog-error", "dialog-error", false),
    ("gtk-dialog-info", "dialog-information", false),
    ("gtk-dialog-question", "dialog-question", false),
    ("gtk-dialog-warning", "dialog-warning", false),
    ("gtk-dnd", "gtk-dnd", false),
    ("gtk-dnd-multiple", "gtk-dnd-multiple", false),
    ("gtk-apply", "gtk-apply", false),
    ("gtk-cancel", "gtk-cancel", false),
    ("gtk-no", "gtk-no", false),
    ("gtk-ok", "gtk-ok", false),
    ("gtk-yes", "gtk-yes", false),
    ("gtk-close", "window-close", false),
    ("gtk-add", "list-add", false),
    ("gtk-justify-center", "format-justify-center", false),
    ("gtk-justify-fill", "format-justify-fill", false),
    ("gtk-justify-left", "format-justify-left", false),
    ("gtk-justify-right", "format-justify-right", false),
    ("gtk-goto-bottom", "go-bottom", false),
    ("gtk-cdrom", "media-optical", false),
    ("gtk-convert", "gtk-convert", false),
    ("gtk-copy", "edit-copy", false),
    ("gtk-cut", "edit-cut", false),
    ("gtk-go-down", "go-down", false),
    ("gtk-execute", "system-run", false),
    ("gtk-quit", "application-exit", false),
    ("gtk-goto-first", "go-first", true),
    ("gtk-select-font", "gtk-select-font", false),
    ("gtk-fullscreen", "view-fullscreen", false),
    ("gtk-leave-fullscreen", "view-restore", false),
    ("gtk-harddisk", "drive-harddisk", false),
    ("gtk-help", "help-contents", false),
    ("gtk-home", "go-home", false),
    ("gtk-info", "dialog-information", false),
    ("gtk-jump-to", "go-jump", true),
    ("gtk-goto-last", "go-last", true),
    ("gtk-go-back", "go-previous", true),
    ("gtk-missing-image", "image-missing", false),
    ("gtk-network", "network-idle", false),
    ("gtk-new", "document-new", false),
    ("gtk-open", "document-open", false),
    (
        "gtk-orientation-portrait",
        "gtk-orientation-portrait",
        false,
    ),
    (
        "gtk-orientation-landscape",
        "gtk-orientation-landscape",
        false,
    ),
    (
        "gtk-orientation-reverse-portrait",
        "gtk-orientation-reverse-portrait",
        false,
    ),
    (
        "gtk-orientation-reverse-landscape",
        "gtk-orientation-reverse-landscape",
        false,
    ),
    ("gtk-page-setup", "gtk-page-setup", false),
    ("gtk-paste", "edit-paste", false),
    ("gtk-preferences", "gtk-preferences", false),
    ("gtk-print", "document-print", false),
    ("gtk-print-error", "printer-error", false),
    ("gtk-print-paused", "printer-paused", false),
    ("gtk-print-preview", "document-print-preview", false),
    ("gtk-print-report", "printer-info", false),
    ("gtk-print-warning", "printer-warning", false),
    ("gtk-properties", "document-properties", false),
    ("gtk-redo", "edit-redo", true),
    ("gtk-remove", "list-remove", false),
    ("gtk-refresh", "view-refresh", false),
    ("gtk-revert-to-saved", "document-revert", true),
    ("gtk-go-forward", "go-next", true),
    ("gtk-save", "document-save", false),
    ("gtk-floppy", "media-floppy", false),
    ("gtk-save-as", "document-save-as", false),
    ("gtk-find", "edit-find", false),
    ("gtk-find-and-replace", "edit-find-replace", false),
    ("gtk-sort-descending", "view-sort-descending", false),
    ("gtk-sort-ascending", "view-sort-ascending", false),
    ("gtk-spell-check", "tools-check-spelling", false),
    ("gtk-stop", "process-stop", false),
    ("gtk-bold", "format-text-bold", false),
    ("gtk-italic", "format-text-italic", false),
    ("gtk-strikethrough", "format-text-strikethrough", false),
    ("gtk-underline", "format-text-underline", false),
    ("gtk-indent", "format-indent-more", true),
    ("gtk-unindent", "format-indent-less", true),
    ("gtk-goto-top", "go-top", false),
    ("gtk-delete", "edit-delete", false),
    ("gtk-undelete", "gtk-undelete", true),
    ("gtk-undo", "edit-undo", true),
    ("gtk-go-up", "go-up", false),
    ("gtk-file", "text-x-generic", false),
    ("gtk-directory", "folder", false),
    ("gtk-about", "help-about", false),
    ("gtk-connect", "gtk-connect", false),
    ("gtk-disconnect", "gtk-disconnect", false),
    ("gtk-edit", "gtk-edit", false),
    ("gtk-caps-lock-warning", "gtk-caps-lock-warning", false),
    ("gtk-media-forward", "media-seek-forward", true),
    ("gtk-media-next", "media-skip-forward", true),
    ("gtk-media-pause", "media-playback-pause", false),
    ("gtk-media-play", "media-playback-start", true),
    ("gtk-media-previous", "media-skip-backward", true),
    ("gtk-media-record", "media-record", false),
    ("gtk-media-rewind", "media-seek-backward", true),
    ("gtk-media-stop", "media-playback-stop", false),
    ("gtk-index", "gtk-index", false),
    ("gtk-zoom-100", "zoom-original", false),
    ("gtk-zoom-in", "zoom-in", false),
    ("gtk-zoom-out", "zoom-out", false),
    ("gtk-zoom-fit", "zoom-fit-best", false),
    ("gtk-select-all", "edit-select-all", false),
    ("gtk-clear", "edit-clear", true),
    ("gtk-select-color", "gtk-select-color", false),
    ("gtk-color-picker", "gtk-color-picker", false),
];
