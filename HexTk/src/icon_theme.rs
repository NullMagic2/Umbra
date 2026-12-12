//! Module: hex_toolkit.icon_theme
//! Purpose: Resolve owned icon themes and load immutable raster assets.
//! Created: 2026-10-27
//! Architecture: An IconTheme owns XDG search paths, resource paths and the current theme from
//! a custom name or the screen's gtk-icon-theme-name setting. Themes load lazily into ordered
//! directory tables (current, Adwaita, gnome, hicolor with inherits, then unthemed icons) and
//! rescan after five seconds when directory times change. IconInfo freezes a match and loads
//! PNG/JPEG/GIF/XPM/SVG through the image decoders, scaling and recoloring symbolic icons;
//! asynchronous loads decode on a worker thread. Provenance: GTK3.24.52 gtkicontheme.c and the
//! freedesktop Icon Theme Specification; behavior only, no C code.

use crate::color::{ProfiledColor, RgbProfile};
use crate::context::MainContext;
use crate::gdk_desktop::GdkScreen;
use crate::geometry::GdkRectangle;
use crate::image::{
    DecodeFailure, ImageError, ImageGicon, ImageIcon, ImageIconProvider, ImageIconRequest,
    ImagePixels, ImageResourceProvider,
};
use crate::settings::{Settings, SettingsRegistry};
use crate::signal::{HandlerId, Signal};
use crate::surface::CpuSurface;
use crate::svg::{SvgDocument, SvgError, SvgSymbolicPalette};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant, SystemTime};

pub const MAX_ICON_THEME_INDEX_BYTES: usize = 1_048_576;
pub const MAX_ICON_THEME_SOURCE_BYTES: usize = 67_108_864;
pub const DEFAULT_ICON_RESOURCE_PATH: &str = "/org/gtk/libgtk/icons/";
pub const ICON_THEME_NAME_SETTING: &str = "gtk-icon-theme-name";
pub const MISSING_IMAGE_ICON: &str = "image-missing";
const DEFAULT_ICON_THRESHOLD: u32 = 2;
const DEFAULT_ICON_SCALE: u32 = 1;
const FALLBACK_THEME: &str = "hicolor";
const DEFAULT_THEME: &str = "Adwaita";
const GNOME_THEME: &str = "gnome";
const BUILTIN_THEME: &str = "builtin";

thread_local! {
    /// GTK's builtin icon table is process-wide: every theme, also one created later, sees it.
    static BUILTIN_ICONS: RefCell<Vec<IconAsset>> = const { RefCell::new(Vec::new()) };
}

/// The builtin icons registered under one name, in registration order.
fn builtin_assets(icon_name: &str) -> Vec<IconAsset> {
    BUILTIN_ICONS.with(|icons| {
        icons
            .borrow()
            .iter()
            .filter(|asset| asset.name == icon_name)
            .cloned()
            .collect()
    })
}
const SYMBOLIC_SUFFIX: &str = "-symbolic";
const SYMBOLIC_PNG_SUFFIX: &str = ".symbolic.png";
const MAX_THEME_COUNT: usize = 256;
const RESCAN_INTERVAL: Duration = Duration::from_secs(5);
const ROUNDING_HALF: f64 = 0.5;
const SYMBOLIC_SUCCESS: [f64; 3] = [0.3046921492332342, 0.6015716792553597, 0.023437857633325704];
const SYMBOLIC_WARNING: [f64; 3] = [0.9570458533607996, 0.47266346227206835, 0.2421911955443656];
const SYMBOLIC_ERROR: [f64; 3] = [0.796887159533074, 0.0, 0.0];

// GTK's compiled-in hicolor index, used when no hicolor index.theme is installed.
const BUILTIN_HICOLOR_INDEX: &str = "[Icon Theme]\nName=Hicolor\nHidden=True\n\
Directories=16x16/actions,16x16/status,22x22/actions,24x24/actions,24x24/status,32x32/actions,\
32x32/status,48x48/status,64x64/actions\n\
[16x16/actions]\nSize=16\nType=Threshold\n[16x16/status]\nSize=16\nType=Threshold\n\
[22x22/actions]\nSize=22\nType=Threshold\n[24x24/actions]\nSize=24\nType=Threshold\n\
[24x24/status]\nSize=24\nType=Threshold\n[32x32/actions]\nSize=32\nType=Threshold\n\
[32x32/status]\nSize=32\nType=Threshold\n[48x48/status]\nSize=48\nType=Threshold\n\
[64x64/actions]\nSize=64\nType=Threshold\n";

// Library icons served under the default resource path: hicolor subdirectory and pixel size.
const LIBRARY_MISSING_IMAGE_DIRS: [(&str, u32); 4] = [
    ("16x16/status", 16),
    ("24x24/status", 24),
    ("32x32/status", 32),
    ("48x48/status", 48),
];
const MISSING_IMAGE_BORDER: crate::surface::RgbaPixel =
    crate::surface::RgbaPixel::new(136, 138, 133, 255);
const MISSING_IMAGE_PAPER: crate::surface::RgbaPixel =
    crate::surface::RgbaPixel::new(238, 238, 236, 255);
const MISSING_IMAGE_CROSS: crate::surface::RgbaPixel =
    crate::surface::RgbaPixel::new(204, 0, 0, 255);
const MISSING_IMAGE_STROKE_DIVISOR: u32 = 8;
const MISSING_IMAGE_INSET_DIVISOR: u32 = 4;

#[derive(Debug)]
pub enum IconThemeError {
    InvalidName,
    InvalidSize,
    InvalidFlags,
    InvalidIndex,
    FileTooLarge,
    MissingIcon,
    UnsupportedFormat,
    UnsupportedSymbolic,
    ForeignResult,
    Consumed,
    Io(std::io::Error),
    Image(ImageError),
}

impl std::fmt::Display for IconThemeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "icon theme: {self:?}")
    }
}

impl std::error::Error for IconThemeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Image(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ImageError> for IconThemeError {
    fn from(value: ImageError) -> Self {
        Self::Image(value)
    }
}

impl From<std::io::Error> for IconThemeError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

// Theme and icon names become path components, so separators and dot entries are rejected.
fn name(value: &str) -> Result<(), IconThemeError> {
    if value.is_empty() || value.contains(['\0', '/', '\\']) || matches!(value, "." | "..") {
        return Err(IconThemeError::InvalidName);
    }
    Ok(())
}

fn path(value: &Path) -> Result<(), IconThemeError> {
    if value.as_os_str().is_empty() {
        return Err(IconThemeError::InvalidName);
    }
    Ok(())
}

// A missing or non-directory path observes as None, like GTK's exists flag.
fn directory_time(file: &Path) -> Option<SystemTime> {
    std::fs::metadata(file)
        .ok()
        .filter(|metadata| metadata.is_dir())
        .and_then(|metadata| metadata.modified().ok())
}

fn is_svg_name(file: &str) -> bool {
    file.ends_with(".svg")
}

fn is_symbolic_name(name: &str) -> bool {
    name.ends_with(SYMBOLIC_SUFFIX)
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct IconLookupFlags {
    pub force_size: bool,
    pub allow_builtin: bool,
    pub no_svg: bool,
    pub force_svg: bool,
    pub generic_fallback: bool,
    pub force_regular: bool,
    pub force_symbolic: bool,
    pub direction: Option<crate::icon_set::IconDirection>,
}

impl IconLookupFlags {
    fn validate(self) -> Result<(), IconThemeError> {
        if self.no_svg && self.force_svg || self.force_regular && self.force_symbolic {
            return Err(IconThemeError::InvalidFlags);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconDirectoryType {
    Fixed,
    Scalable,
    Threshold,
    Unthemed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IconDirectory {
    pub size: u32,
    pub scale: u32,
    pub minimum: u32,
    pub maximum: u32,
    pub threshold: u32,
    pub kind: IconDirectoryType,
    pub context: Option<String>,
}

impl IconDirectory {
    pub fn fixed(size: u32, scale: u32) -> Result<Self, IconThemeError> {
        if size == 0 || scale == 0 || size.checked_mul(scale).is_none() {
            return Err(IconThemeError::InvalidSize);
        }
        Ok(Self {
            size,
            scale,
            minimum: size,
            maximum: size,
            threshold: DEFAULT_ICON_THRESHOLD,
            kind: IconDirectoryType::Fixed,
            context: None,
        })
    }

    fn unthemed(size: u32) -> Self {
        Self {
            size,
            scale: DEFAULT_ICON_SCALE,
            minimum: size,
            maximum: size,
            threshold: DEFAULT_ICON_THRESHOLD,
            kind: IconDirectoryType::Unthemed,
            context: None,
        }
    }

    /// The "smaller" flag of GTK theme_dir_size_difference: the request is below this
    /// directory's sizes (fixed sizes compare unscaled, as GTK does).
    fn is_larger_than(&self, size: u32, scale: u32) -> bool {
        let target = u64::from(size) * u64::from(scale);
        let scaled = |value: u32| u64::from(value) * u64::from(self.scale);
        match self.kind {
            IconDirectoryType::Fixed | IconDirectoryType::Unthemed => size < self.size,
            IconDirectoryType::Scalable => target < scaled(self.minimum),
            IconDirectoryType::Threshold => {
                target < scaled(self.size).saturating_sub(scaled(self.threshold))
            }
        }
    }

    /// GTK theme_dir_size_difference in device pixels; unthemed entries never rank.
    fn size_difference(&self, size: u32, scale: u32) -> u64 {
        let target = i64::from(size) * i64::from(scale);
        let scaled = |value: u32| i64::from(value) * i64::from(self.scale);
        let outside = |minimum: i64, maximum: i64| {
            if target < minimum {
                (minimum - target) as u64
            } else if target > maximum {
                (target - maximum) as u64
            } else {
                0
            }
        };
        match self.kind {
            IconDirectoryType::Fixed | IconDirectoryType::Unthemed => {
                target.abs_diff(scaled(self.size))
            }
            IconDirectoryType::Scalable => outside(scaled(self.minimum), scaled(self.maximum)),
            IconDirectoryType::Threshold => outside(
                scaled(self.size) - scaled(self.threshold),
                scaled(self.size) + scaled(self.threshold),
            ),
        }
    }
}

#[derive(Clone)]
pub enum IconAssetSource {
    Pixels(Arc<ImagePixels>),
    File(PathBuf),
    Resource(String),
    Bytes(Arc<[u8]>),
}

impl IconAssetSource {
    fn is_svg(&self) -> bool {
        match self {
            Self::File(file) => file.to_str().is_some_and(is_svg_name),
            Self::Resource(resource) => is_svg_name(resource),
            Self::Bytes(bytes) => crate::svg::is_svg(bytes),
            Self::Pixels(_) => false,
        }
    }
}

#[derive(Clone)]
pub struct IconAsset {
    pub theme: String,
    pub name: String,
    pub directory: IconDirectory,
    pub source: IconAssetSource,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IconSymbolicColors {
    pub foreground: ProfiledColor,
    pub success: Option<ProfiledColor>,
    pub warning: Option<ProfiledColor>,
    pub error: Option<ProfiledColor>,
}

impl IconSymbolicColors {
    // Missing semantic colors take GTK's default icon palette.
    fn palette(&self) -> [ProfiledColor; 4] {
        let fallback = |color: Option<ProfiledColor>, default: [f64; 3]| {
            color.unwrap_or_else(|| {
                ProfiledColor::new(default, 1.0, RgbProfile::Srgb)
                    .expect("default symbolic palette color is in range")
            })
        };
        [
            self.foreground,
            fallback(self.success, SYMBOLIC_SUCCESS),
            fallback(self.warning, SYMBOLIC_WARNING),
            fallback(self.error, SYMBOLIC_ERROR),
        ]
    }

    pub(crate) fn svg_palette(&self) -> SvgSymbolicPalette {
        let rgba = |color: ProfiledColor| {
            let color = color.convert(RgbProfile::Srgb).color;
            let [red, green, blue] = color.channels();
            [red, green, blue, color.alpha()]
        };
        let [foreground, success, warning, error] = self.palette().map(rgba);
        SvgSymbolicPalette {
            foreground,
            success,
            warning,
            error,
        }
    }
}

/// Encoded source bytes for a custom decoder. SVG requests carry the square box the image must
/// fit and an optional symbolic palette; raster requests decode at natural size.
pub struct IconDecodeRequest<'a> {
    pub bytes: &'a [u8],
    pub svg: bool,
    pub fit: Option<u32>,
    pub symbolic: Option<&'a IconSymbolicColors>,
}

pub trait IconAssetDecoder {
    fn decode(&self, request: &IconDecodeRequest<'_>) -> Result<Arc<ImagePixels>, IconThemeError>;

    fn supports_svg(&self) -> bool {
        false
    }
}

/// Symbolic PNG RGB encodes success/warning/error weights; the rest is foreground, alpha is
/// coverage. GTK 3.24.52 gtkicontheme.c defines truncation and defaults.
pub(crate) fn recolor_symbolic_pixels(
    pixels: &ImagePixels,
    colors: &IconSymbolicColors,
) -> Result<ImagePixels, ImageError> {
    use crate::surface::{MAX_COLOR_CHANNEL, RgbaPixel};
    let output_profile = colors.foreground.profile();
    let encoded = colors.palette().map(|color| {
        let channels = color.convert(output_profile).color.channels();
        channels.map(|value| (value * f64::from(MAX_COLOR_CHANNEL)) as u32)
    });
    let alpha = (colors.foreground.alpha() * f64::from(MAX_COLOR_CHANNEL)) as u32;
    let mut surface = CpuSurface::new(pixels.dimensions(), RgbaPixel::TRANSPARENT)?;
    for y in 0..pixels.dimensions().height() {
        for x in 0..pixels.dimensions().width() {
            let source = pixels
                .surface()
                .pixel(x, y)
                .ok_or(crate::surface::SurfaceError::OutOfBounds)?;
            if source.alpha == 0 {
                continue;
            }
            let semantic = [
                u32::from(source.red),
                u32::from(source.green),
                u32::from(source.blue),
            ];
            let sum = semantic.into_iter().sum::<u32>();
            if sum > MAX_COLOR_CHANNEL {
                return Err(ImageError::InvalidSource);
            }
            let weights = [
                MAX_COLOR_CHANNEL - sum,
                semantic[0],
                semantic[1],
                semantic[2],
            ];
            let channels: [u8; 3] = std::array::from_fn(|channel| {
                (weights
                    .into_iter()
                    .zip(encoded)
                    .map(|(weight, color)| weight * color[channel])
                    .sum::<u32>()
                    / MAX_COLOR_CHANNEL) as u8
            });
            surface.set_pixel(
                x,
                y,
                RgbaPixel::new(
                    channels[0],
                    channels[1],
                    channels[2],
                    (u32::from(source.alpha) * alpha / MAX_COLOR_CHANNEL) as u8,
                ),
            )?;
        }
    }
    Ok(ImagePixels::new(surface, output_profile))
}

fn read_bounded(filename: &Path, maximum: usize) -> Result<Vec<u8>, IconThemeError> {
    let mut bytes = Vec::new();
    std::fs::File::open(filename)?
        .take((maximum as u64) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > maximum {
        return Err(IconThemeError::FileTooLarge);
    }
    Ok(bytes)
}

fn read_resource(
    provider: Option<&Rc<dyn ImageResourceProvider>>,
    resource: &str,
) -> Result<Vec<u8>, IconThemeError> {
    let provider = provider.ok_or(IconThemeError::MissingIcon)?;
    let mut bytes = Vec::new();
    provider
        .open(resource)?
        .take((MAX_ICON_THEME_SOURCE_BYTES as u64) + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_ICON_THEME_SOURCE_BYTES {
        return Err(IconThemeError::FileTooLarge);
    }
    Ok(bytes)
}

pub trait IconThemeClass {
    fn changed(&self, _theme: &IconTheme) -> Result<(), IconThemeError> {
        Ok(())
    }
}

struct DefaultIconThemeClass;

impl IconThemeClass for DefaultIconThemeClass {}

/// Files of one icon name inside one theme directory, by GTK suffix kind.
#[derive(Clone, Default)]
struct IconFiles {
    symbolic_png: Option<IconAssetSource>,
    png: Option<IconAssetSource>,
    svg: Option<IconAssetSource>,
    xpm: Option<IconAssetSource>,
}

impl IconFiles {
    // GTK best_suffix: symbolic PNG, PNG, SVG when allowed, then XPM.
    fn best(&self, allow_svg: bool) -> Option<&IconAssetSource> {
        self.symbolic_png
            .as_ref()
            .or(self.png.as_ref())
            .or(self.svg.as_ref().filter(|_| allow_svg))
            .or(self.xpm.as_ref())
    }

    fn has_any(&self) -> bool {
        self.best(true).is_some()
    }

    // Returns false for names that are not icon files.
    fn insert(&mut self, file: &str, source: IconAssetSource) -> bool {
        let slot = if file.ends_with(SYMBOLIC_PNG_SUFFIX) {
            &mut self.symbolic_png
        } else if file.ends_with(".png") {
            &mut self.png
        } else if file.ends_with(".svg") {
            &mut self.svg
        } else if file.ends_with(".xpm") {
            &mut self.xpm
        } else {
            return false;
        };
        slot.get_or_insert(source);
        true
    }
}

// GTK strip_suffix: ".symbolic.png" first, otherwise the last extension.
fn icon_base_name(file: &str) -> Option<&str> {
    if let Some(base) = file.strip_suffix(SYMBOLIC_PNG_SUFFIX) {
        return Some(base);
    }
    let base = file.rsplit_once('.')?.0;
    (!base.is_empty()).then_some(base)
}

struct ThemeDir {
    directory: IconDirectory,
    icons: BTreeMap<String, IconFiles>,
}

struct LoadedTheme {
    name: String,
    example: Option<String>,
    dirs: Vec<ThemeDir>,
}

#[derive(Default)]
struct UnthemedIcon {
    svg: Option<IconAssetSource>,
    other: Option<IconAssetSource>,
}

struct LoadedThemes {
    themes: Vec<LoadedTheme>,
    unthemed: BTreeMap<String, UnthemedIcon>,
    watched: Vec<(PathBuf, Option<SystemTime>)>,
    last_stat: Cell<Instant>,
}

impl LoadedThemes {
    // GTK rescan_themes: any watched directory created, removed or modified.
    fn changed(&self) -> bool {
        self.watched
            .iter()
            .any(|(directory, time)| directory_time(directory) != *time)
    }
}

struct ThemeState {
    revision: u64,
    custom_theme: bool,
    current_theme: Option<String>,
    screen: Option<GdkScreen>,
    settings_registry: Option<SettingsRegistry>,
    settings: Option<(Settings, HandlerId)>,
    paths: Vec<PathBuf>,
    resources: Vec<String>,
    resource_provider: Option<Rc<dyn ImageResourceProvider>>,
    assets: Vec<IconAsset>,
    inherited: BTreeMap<String, Vec<String>>,
    loaded: Option<Rc<LoadedThemes>>,
}

struct ThemeInner {
    state: RefCell<ThemeState>,
    decoder: Option<Rc<dyn IconAssetDecoder>>,
    class: Rc<dyn IconThemeClass>,
    changed: Signal<u64>,
    /// True while changed runs: GTK queues one idle emission and clears it only after the
    /// handlers ran, so edits made by a handler emit no second changed.
    emitting: Cell<bool>,
}

impl Drop for ThemeInner {
    fn drop(&mut self) {
        if let Some((settings, handler)) = self.state.get_mut().settings.take() {
            settings.disconnect(handler);
        }
    }
}

#[derive(Clone)]
pub struct IconTheme(Rc<ThemeInner>);

impl Default for IconTheme {
    fn default() -> Self {
        Self::new()
    }
}

/// One lookup candidate: the directory it ranks with and the chosen source.
struct Candidate {
    directory: IconDirectory,
    source: IconAssetSource,
    builtin: bool,
}

impl IconTheme {
    /// GTK gtk_icon_theme_new: XDG user and system icon directories plus pixmaps, the library
    /// resource path, and no screen; the built-in decoders handle every format.
    pub fn new() -> Self {
        Self::build(None, Rc::new(DefaultIconThemeClass))
    }

    pub fn with_services(decoder: Rc<dyn IconAssetDecoder>, class: Rc<dyn IconThemeClass>) -> Self {
        Self::build(Some(decoder), class)
    }

    fn build(decoder: Option<Rc<dyn IconAssetDecoder>>, class: Rc<dyn IconThemeClass>) -> Self {
        let paths = crate::settings::SettingsDirectories::from_environment().icon_search_path();
        Self(Rc::new(ThemeInner {
            state: RefCell::new(ThemeState {
                revision: 0,
                custom_theme: false,
                current_theme: None,
                screen: None,
                settings_registry: None,
                settings: None,
                paths,
                resources: vec![DEFAULT_ICON_RESOURCE_PATH.to_owned()],
                resource_provider: None,
                assets: Vec::new(),
                inherited: BTreeMap::new(),
                loaded: None,
            }),
            decoder,
            class,
            changed: Signal::new(),
            emitting: Cell::new(false),
        }))
    }

    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub(crate) fn same_theme(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn supports_svg(&self) -> bool {
        self.0
            .decoder
            .as_ref()
            .is_none_or(|decoder| decoder.supports_svg())
    }

    /// GTK do_theme_change: lookups see the mutation at once; changed and the class hook run
    /// only when themes had been loaded, after which they reload lazily.
    fn update(&self, mutate: impl FnOnce(&mut ThemeState)) -> Result<(), IconThemeError> {
        let (revision, was_loaded) = {
            let mut state = self.0.state.borrow_mut();
            mutate(&mut state);
            state.revision = state.revision.wrapping_add(1);
            (state.revision, state.loaded.take().is_some())
        };
        if !was_loaded || self.0.emitting.replace(true) {
            return Ok(());
        }
        self.0.changed.emit(&revision);
        let result = self.0.class.changed(self);
        self.0.emitting.set(false);
        result
    }

    pub fn connect_changed(&self, callback: impl Fn(&u64) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    /// A custom theme overrides the screen setting until it is unset again.
    pub fn set_custom_theme(&self, theme: Option<&str>) -> Result<(), IconThemeError> {
        let Some(theme) = theme else {
            let custom = std::mem::take(&mut self.0.state.borrow_mut().custom_theme);
            if custom {
                self.update_current_theme()?;
            }
            return Ok(());
        };
        name(theme)?;
        self.0.state.borrow_mut().custom_theme = true;
        if self.0.state.borrow().current_theme.as_deref() == Some(theme) {
            return Ok(());
        }
        self.update(|state| state.current_theme = Some(theme.to_owned()))
    }

    pub fn current_theme(&self) -> Option<String> {
        self.0.state.borrow().current_theme.clone()
    }

    /// Settings registry used to find a screen's GtkSettings; GTK uses the global per-screen
    /// settings object, which this crate passes explicitly.
    pub fn set_settings_registry(
        &self,
        registry: Option<&SettingsRegistry>,
    ) -> Result<(), IconThemeError> {
        self.0.state.borrow_mut().settings_registry = registry.cloned();
        let screen = self.screen();
        self.attach_settings(screen.as_ref());
        self.update_current_theme()
    }

    /// GTK set_screen: follow that screen's gtk-icon-theme-name unless a custom theme is set.
    pub fn set_screen(&self, screen: Option<&GdkScreen>) -> Result<(), IconThemeError> {
        if self.0.state.borrow().screen.as_ref() == screen {
            return Ok(());
        }
        self.0.state.borrow_mut().screen = screen.cloned();
        self.attach_settings(screen);
        self.update_current_theme()
    }

    fn attach_settings(&self, screen: Option<&GdkScreen>) {
        let previous = self.0.state.borrow_mut().settings.take();
        if let Some((settings, handler)) = previous {
            settings.disconnect(handler);
        }
        let registry = self.0.state.borrow().settings_registry.clone();
        let (Some(registry), Some(screen)) = (registry, screen) else {
            return;
        };
        let Ok(settings) = registry.get_for_screen(screen) else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let handler = settings.connect_changed(move |change| {
            if change.name != ICON_THEME_NAME_SETTING {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                let _ = IconTheme(inner).update_current_theme();
            }
        });
        self.0.state.borrow_mut().settings = Some((settings, handler));
    }

    fn update_current_theme(&self) -> Result<(), IconThemeError> {
        let theme = {
            let state = self.0.state.borrow();
            if state.custom_theme {
                return Ok(());
            }
            state
                .settings
                .as_ref()
                .and_then(|(settings, _)| settings.get(ICON_THEME_NAME_SETTING).ok())
                .and_then(|value| match value {
                    crate::settings::SettingValue::Text(text) => text,
                    _ => None,
                })
        };
        if self.0.state.borrow().current_theme == theme {
            return Ok(());
        }
        self.update(|state| state.current_theme = theme)
    }

    pub fn screen(&self) -> Option<GdkScreen> {
        self.0.state.borrow().screen.clone()
    }

    pub fn get_search_path(&self) -> Vec<PathBuf> {
        self.0.state.borrow().paths.clone()
    }

    pub fn set_search_path(&self, paths: &[PathBuf]) -> Result<(), IconThemeError> {
        for value in paths {
            path(value)?;
        }
        if self.0.state.borrow().paths == paths {
            return Ok(());
        }
        self.update(|state| state.paths = paths.to_vec())
    }

    pub fn append_search_path(&self, value: &Path) -> Result<(), IconThemeError> {
        let mut paths = self.get_search_path();
        paths.push(value.to_owned());
        self.set_search_path(&paths)
    }

    pub fn prepend_search_path(&self, value: &Path) -> Result<(), IconThemeError> {
        let mut paths = self.get_search_path();
        paths.insert(0, value.to_owned());
        self.set_search_path(&paths)
    }

    /// Resource icons are part of hicolor (path/16x16/actions/name.png); files directly in the
    /// path are unthemed fallbacks. The provider must enumerate children for discovery.
    pub fn add_resource_path(&self, value: &str) -> Result<(), IconThemeError> {
        if !value.starts_with('/') || value.contains('\0') {
            return Err(IconThemeError::InvalidName);
        }
        self.update(|state| state.resources.push(value.to_owned()))
    }

    pub fn resource_paths(&self) -> Vec<String> {
        self.0.state.borrow().resources.clone()
    }

    pub fn set_resource_provider(
        &self,
        provider: Option<Rc<dyn ImageResourceProvider>>,
    ) -> Result<(), IconThemeError> {
        self.update(|state| state.resource_provider = provider)
    }

    /// Explicit registrations join their theme's directory list ahead of discovered files.
    pub fn register_asset(&self, asset: IconAsset) -> Result<(), IconThemeError> {
        name(&asset.name)?;
        name(&asset.theme)?;
        validate_directory(&asset.directory)?;
        match &asset.source {
            IconAssetSource::File(value) => path(value)?,
            IconAssetSource::Resource(value) if value.contains('\0') || !value.starts_with('/') => {
                return Err(IconThemeError::InvalidName);
            }
            _ => {}
        }
        self.update(|state| state.assets.push(asset))
    }

    // GTK's builtin icon table changes no theme lookup result, so no changed signal runs.
    pub fn add_builtin_icon(
        &self,
        icon_name: &str,
        size: u32,
        pixels: Arc<ImagePixels>,
    ) -> Result<(), IconThemeError> {
        name(icon_name)?;
        let directory = IconDirectory::fixed(size, DEFAULT_ICON_SCALE)?;
        let mut state = self.0.state.borrow_mut();
        state.revision = state.revision.wrapping_add(1);
        BUILTIN_ICONS.with(|icons| {
            icons.borrow_mut().push(IconAsset {
                theme: BUILTIN_THEME.to_owned(),
                name: icon_name.to_owned(),
                directory,
                source: IconAssetSource::Pixels(pixels),
            })
        });
        Ok(())
    }

    /// Replaces the Inherits list read from a theme's index.
    pub fn set_inherits(&self, theme: &str, parents: &[String]) -> Result<(), IconThemeError> {
        name(theme)?;
        for parent in parents {
            name(parent)?;
        }
        self.update(|state| {
            state.inherited.insert(theme.to_owned(), parents.to_vec());
        })
    }

    /// GTK ensure_valid_themes: load on demand; a loaded set older than five seconds is
    /// rechecked and reloaded, emitting changed, when a watched directory changed.
    fn themes(&self) -> Rc<LoadedThemes> {
        let current = self.0.state.borrow().loaded.clone();
        if let Some(loaded) = &current {
            if loaded.last_stat.get().elapsed() <= RESCAN_INTERVAL {
                return loaded.clone();
            }
            if !loaded.changed() {
                loaded.last_stat.set(Instant::now());
                return loaded.clone();
            }
        }
        let loaded = Rc::new(load_themes(&self.0.state.borrow()));
        self.0.state.borrow_mut().loaded = Some(loaded.clone());
        if current.is_some() && !self.0.emitting.replace(true) {
            let revision = {
                let mut state = self.0.state.borrow_mut();
                state.revision = state.revision.wrapping_add(1);
                state.revision
            };
            self.0.changed.emit(&revision);
            let _ = self.0.class.changed(self);
            self.0.emitting.set(false);
        }
        loaded
    }

    /// GTK rescan_if_needed: true and a theme change only when loaded directories changed.
    pub fn rescan_if_needed(&self) -> Result<bool, IconThemeError> {
        let Some(loaded) = self.0.state.borrow().loaded.clone() else {
            return Ok(false);
        };
        if !loaded.changed() {
            loaded.last_stat.set(Instant::now());
            return Ok(false);
        }
        self.update(|_| {})?;
        Ok(true)
    }

    // Candidates of one theme for one icon name in GTK directory order.
    fn candidates(
        &self,
        theme: &LoadedTheme,
        icon: &str,
        allow_svg: bool,
        allow_builtin: bool,
    ) -> Vec<Candidate> {
        let state = self.0.state.borrow();
        let builtins = if allow_builtin && theme.name == FALLBACK_THEME {
            builtin_assets(icon)
        } else {
            Vec::new()
        };
        let builtin = builtins.iter().map(|asset| (asset, true));
        let registered = state
            .assets
            .iter()
            .filter(|asset| asset.theme == theme.name && asset.name == icon)
            .filter(|asset| allow_svg || !asset.source.is_svg())
            .map(|asset| (asset, false));
        let mut result: Vec<Candidate> = builtin
            .chain(registered)
            .map(|(asset, builtin)| Candidate {
                directory: asset.directory.clone(),
                source: asset.source.clone(),
                builtin,
            })
            .collect();
        for dir in &theme.dirs {
            if let Some(source) = dir.icons.get(icon).and_then(|files| files.best(allow_svg)) {
                result.push(Candidate {
                    directory: dir.directory.clone(),
                    source: source.clone(),
                    builtin: false,
                });
            }
        }
        result
    }

    /// GTK theme_lookup_icon: exact scalable unless sized came first, closest sized match, else
    /// directories larger than the request first, then the smallest difference.
    fn theme_lookup(
        &self,
        theme: &LoadedTheme,
        icon: &str,
        size: u32,
        scale: u32,
        allow_svg: bool,
        allow_builtin: bool,
    ) -> Option<Candidate> {
        let mut minimum = u64::MAX;
        let mut chosen: Option<Candidate> = None;
        let mut matched = false;
        let mut has_larger = false;
        for candidate in self.candidates(theme, icon, allow_svg, allow_builtin) {
            let difference = candidate.directory.size_difference(size, scale);
            if difference == 0 {
                if candidate.directory.kind == IconDirectoryType::Scalable {
                    if !matched {
                        return Some(candidate);
                    }
                } else {
                    let nominal = (u64::from(size) * u64::from(scale)).abs_diff(
                        u64::from(candidate.directory.size) * u64::from(candidate.directory.scale),
                    );
                    if !matched || nominal < minimum {
                        matched = true;
                        minimum = nominal;
                        chosen = Some(candidate);
                    }
                    if nominal == 0 {
                        return chosen;
                    }
                }
                continue;
            }
            if matched {
                continue;
            }
            let larger = candidate.directory.is_larger_than(size, scale);
            let better = if has_larger {
                difference < minimum && larger
            } else {
                difference < minimum || larger
            };
            if better {
                minimum = difference;
                chosen = Some(candidate);
                has_larger = has_larger || larger;
            }
        }
        chosen
    }

    /// GTK real_choose_icon: a leading symbolic name is tried in every theme first, then each
    /// theme tries all names, then unthemed icons (SVG only beats XPM there).
    fn real_choose(
        &self,
        names: &[String],
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Option<IconInfo> {
        let loaded = self.themes();
        let allow_svg = if flags.no_svg {
            false
        } else {
            flags.force_svg || self.supports_svg()
        };
        let mut found = None;
        if let Some(first) = names.first().filter(|name| is_symbolic_name(name)) {
            found = loaded.themes.iter().find_map(|theme| {
                self.theme_lookup(theme, first, size, scale, allow_svg, flags.allow_builtin)
            });
        }
        if found.is_none() {
            found = loaded.themes.iter().find_map(|theme| {
                names.iter().find_map(|icon| {
                    self.theme_lookup(theme, icon, size, scale, allow_svg, flags.allow_builtin)
                })
            });
        }
        if found.is_none() {
            found = names.iter().find_map(|icon| {
                let unthemed = loaded.unthemed.get(icon)?;
                let other_is_xpm = unthemed
                    .other
                    .as_ref()
                    .is_none_or(|source| source_has_suffix(source, ".xpm"));
                let source = match (&unthemed.svg, &unthemed.other) {
                    (Some(svg), _) if allow_svg && other_is_xpm => svg.clone(),
                    (_, Some(other)) => other.clone(),
                    _ => return None,
                };
                Some(Candidate {
                    directory: IconDirectory::unthemed(size),
                    source,
                    builtin: false,
                })
            });
        }
        let candidate = found?;
        let mut info = InfoData::new(candidate, size, scale, flags.force_size, self);
        if scale != DEFAULT_ICON_SCALE
            && !flags.force_size
            && info.directory.kind != IconDirectoryType::Scalable
        {
            let unscaled = self.real_choose(names, size, DEFAULT_ICON_SCALE, flags);
            if let Some(unscaled) = unscaled {
                info.unscaled_scale = f64::from(unscaled.0.directory.size) * f64::from(scale)
                    / (f64::from(info.directory.size) * f64::from(info.directory.scale));
            }
        }
        Some(IconInfo(Rc::new(info)))
    }

    /// GTK choose_icon: direction suffixes precede each name, and forced regular or symbolic
    /// variants are tried before the names as given.
    pub fn choose_icon_for_scale(
        &self,
        names: &[&str],
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        if size == 0 || scale == 0 || size.checked_mul(scale).is_none() {
            return Err(IconThemeError::InvalidSize);
        }
        flags.validate()?;
        for value in names {
            name(value)?;
        }
        let suffix = match flags.direction {
            Some(crate::icon_set::IconDirection::LeftToRight) => Some("-ltr"),
            Some(crate::icon_set::IconDirection::RightToLeft) => Some("-rtl"),
            _ => None,
        };
        let add = |list: &mut Vec<String>, value: String| {
            if let Some(suffix) = suffix {
                list.push(format!("{value}{suffix}"));
            }
            list.push(value);
        };
        let has_symbolic = names.iter().any(|name| is_symbolic_name(name));
        let has_regular = names.iter().any(|name| !is_symbolic_name(name));
        let mut expanded = Vec::new();
        if flags.force_regular && has_symbolic {
            for value in names {
                let base = value.strip_suffix(SYMBOLIC_SUFFIX).unwrap_or(value);
                add(&mut expanded, base.to_owned());
            }
            for value in names.iter().filter(|name| is_symbolic_name(name)) {
                add(&mut expanded, (*value).to_owned());
            }
        } else if flags.force_symbolic && has_regular {
            for value in names {
                if is_symbolic_name(value) {
                    add(&mut expanded, (*value).to_owned());
                } else {
                    add(&mut expanded, format!("{value}{SYMBOLIC_SUFFIX}"));
                }
            }
            for value in names.iter().filter(|name| !is_symbolic_name(name)) {
                add(&mut expanded, (*value).to_owned());
            }
        } else {
            for value in names {
                add(&mut expanded, (*value).to_owned());
            }
        }
        let flags = IconLookupFlags {
            force_regular: false,
            force_symbolic: false,
            ..flags
        };
        Ok(self.real_choose(&expanded, size, scale, flags))
    }

    pub fn choose_icon(
        &self,
        names: &[&str],
        size: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        self.choose_icon_for_scale(names, size, DEFAULT_ICON_SCALE, flags)
    }

    /// Generic fallback drops trailing dash components; symbolic names try every shortened
    /// symbolic name before the shortened regular names, as GTK does.
    pub fn lookup_icon_for_scale(
        &self,
        icon_name: &str,
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        name(icon_name)?;
        if !flags.generic_fallback {
            return self.choose_icon_for_scale(&[icon_name], size, scale, flags);
        }
        let symbolic = is_symbolic_name(icon_name);
        let base = icon_name.strip_suffix(SYMBOLIC_SUFFIX).unwrap_or(icon_name);
        let mut regular = vec![base.to_owned()];
        let mut shorter = base;
        while let Some((head, _)) = shorter.rsplit_once('-') {
            regular.push(head.to_owned());
            shorter = head;
        }
        let mut names: Vec<String> = Vec::new();
        if symbolic {
            names.extend(
                regular
                    .iter()
                    .map(|name| format!("{name}{SYMBOLIC_SUFFIX}")),
            );
        }
        names.extend(regular);
        let names: Vec<&str> = names
            .iter()
            .map(String::as_str)
            .filter(|name| !name.is_empty())
            .collect();
        self.choose_icon_for_scale(&names, size, scale, flags)
    }

    pub fn lookup_icon(
        &self,
        icon_name: &str,
        size: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        self.lookup_icon_for_scale(icon_name, size, DEFAULT_ICON_SCALE, flags)
    }

    /// Themed icons choose among their names; file and bytes icons become unthemed infos that
    /// load at natural size up to the request unless force-size scales them exactly.
    pub fn lookup_by_gicon_for_scale(
        &self,
        icon: &ImageGicon,
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        if size == 0 || scale == 0 || size.checked_mul(scale).is_none() {
            return Err(IconThemeError::InvalidSize);
        }
        flags.validate()?;
        let source = match icon {
            ImageGicon::Themed(names) => {
                let names: Vec<&str> = names.iter().map(AsRef::as_ref).collect();
                return self.choose_icon_for_scale(&names, size, scale, flags);
            }
            ImageGicon::File(file) => {
                path(file)?;
                IconAssetSource::File(file.clone())
            }
            ImageGicon::Bytes { bytes, .. } => IconAssetSource::Bytes(bytes.clone()),
            ImageGicon::Custom(_) => return Err(IconThemeError::UnsupportedFormat),
        };
        let candidate = Candidate {
            directory: IconDirectory::unthemed(size),
            source,
            builtin: false,
        };
        let info = InfoData::new(candidate, size, scale, flags.force_size, self);
        Ok(Some(IconInfo(Rc::new(info))))
    }

    pub fn lookup_by_gicon(
        &self,
        icon: &ImageGicon,
        size: u32,
        flags: IconLookupFlags,
    ) -> Result<Option<IconInfo>, IconThemeError> {
        self.lookup_by_gicon_for_scale(icon, size, DEFAULT_ICON_SCALE, flags)
    }

    /// GTK load_icon_for_scale: builtin icons are always allowed; no match is MissingIcon.
    pub fn load_icon_for_scale(
        &self,
        icon_name: &str,
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Result<Arc<ImagePixels>, IconThemeError> {
        let flags = IconLookupFlags {
            allow_builtin: true,
            ..flags
        };
        self.lookup_icon_for_scale(icon_name, size, scale, flags)?
            .ok_or(IconThemeError::MissingIcon)?
            .load_icon()
    }

    pub fn load_icon(
        &self,
        icon_name: &str,
        size: u32,
        flags: IconLookupFlags,
    ) -> Result<Arc<ImagePixels>, IconThemeError> {
        self.load_icon_for_scale(icon_name, size, DEFAULT_ICON_SCALE, flags)
    }

    /// GTK load_surface: the icon as a CPU surface whose device scale is the requested scale.
    pub fn load_surface(
        &self,
        icon_name: &str,
        size: u32,
        scale: u32,
        flags: IconLookupFlags,
    ) -> Result<IconSurface, IconThemeError> {
        let flags = IconLookupFlags {
            allow_builtin: true,
            ..flags
        };
        self.lookup_icon_for_scale(icon_name, size, scale, flags)?
            .ok_or(IconThemeError::MissingIcon)?
            .load_surface()
    }

    pub fn has_icon(&self, icon_name: &str) -> bool {
        let loaded = self.themes();
        let state = self.0.state.borrow();
        loaded.themes.iter().any(|theme| {
            theme
                .dirs
                .iter()
                .any(|dir| dir.icons.get(icon_name).is_some_and(IconFiles::has_any))
                || state
                    .assets
                    .iter()
                    .any(|asset| asset.theme == theme.name && asset.name == icon_name)
        }) || loaded.unthemed.contains_key(icon_name)
            || !builtin_assets(icon_name).is_empty()
    }

    pub fn list_icons(&self, context: Option<&str>) -> Vec<String> {
        let loaded = self.themes();
        let state = self.0.state.borrow();
        let wanted = |directory: &IconDirectory| {
            context.is_none_or(|context| directory.context.as_deref() == Some(context))
        };
        let mut names = BTreeSet::new();
        for theme in &loaded.themes {
            for dir in theme.dirs.iter().filter(|dir| wanted(&dir.directory)) {
                names.extend(dir.icons.keys().cloned());
            }
            names.extend(
                state
                    .assets
                    .iter()
                    .filter(|asset| asset.theme == theme.name && wanted(&asset.directory))
                    .map(|asset| asset.name.clone()),
            );
        }
        if context.is_none() {
            names.extend(loaded.unthemed.keys().cloned());
        }
        names.into_iter().collect()
    }

    pub fn list_contexts(&self) -> Vec<String> {
        let loaded = self.themes();
        let state = self.0.state.borrow();
        let mut contexts = BTreeSet::new();
        for theme in &loaded.themes {
            contexts.extend(
                theme
                    .dirs
                    .iter()
                    .filter_map(|dir| dir.directory.context.clone()),
            );
            contexts.extend(
                state
                    .assets
                    .iter()
                    .filter(|asset| asset.theme == theme.name)
                    .filter_map(|asset| asset.directory.context.clone()),
            );
        }
        contexts.into_iter().collect()
    }

    /// Directory sizes holding the icon; -1 marks an SVG, as in GTK.
    pub fn get_icon_sizes(&self, icon_name: &str) -> Vec<i32> {
        let loaded = self.themes();
        let state = self.0.state.borrow();
        let size_of = |source: &IconAssetSource, directory: &IconDirectory| {
            if source.is_svg() {
                Some(-1)
            } else {
                i32::try_from(directory.size).ok()
            }
        };
        let mut sizes = BTreeSet::new();
        for theme in &loaded.themes {
            for dir in &theme.dirs {
                if let Some(source) = dir.icons.get(icon_name).and_then(|files| files.best(true)) {
                    sizes.extend(size_of(source, &dir.directory));
                }
            }
        }
        let names: BTreeSet<&str> = loaded
            .themes
            .iter()
            .map(|theme| theme.name.as_str())
            .collect();
        for asset in state
            .assets
            .iter()
            .filter(|asset| asset.name == icon_name && names.contains(asset.theme.as_str()))
        {
            sizes.extend(size_of(&asset.source, &asset.directory));
        }
        for asset in builtin_assets(icon_name) {
            sizes.extend(size_of(&asset.source, &asset.directory));
        }
        sizes.into_iter().collect()
    }

    pub fn get_example_icon_name(&self) -> Option<String> {
        self.themes()
            .themes
            .iter()
            .find_map(|theme| theme.example.clone())
    }
}

/// GTK load_themes: the current theme, Adwaita, gnome and hicolor with their inherits, then
/// unthemed files from search path roots and resource path children.
fn load_themes(state: &ThemeState) -> LoadedThemes {
    let mut loaded = LoadedThemes {
        themes: Vec::new(),
        unthemed: BTreeMap::new(),
        watched: Vec::new(),
        last_stat: Cell::new(Instant::now()),
    };
    let roots = [state.current_theme.as_deref(), Some(DEFAULT_THEME)]
        .into_iter()
        .flatten()
        .chain([GNOME_THEME, FALLBACK_THEME]);
    for theme in roots {
        insert_theme(state, &mut loaded, theme);
    }
    for root in &state.paths {
        loaded.watched.push((root.clone(), directory_time(root)));
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        let mut files: Vec<(String, PathBuf)> = entries
            .filter_map(Result::ok)
            .filter_map(|entry| Some((entry.file_name().into_string().ok()?, entry.path())))
            .collect();
        files.sort();
        for (file, full) in files {
            add_unthemed(&mut loaded.unthemed, &file, IconAssetSource::File(full));
        }
    }
    for resource in &state.resources {
        for file in resource_children(state, resource) {
            let full = format!("{}/{file}", resource.trim_end_matches('/'));
            add_unthemed(&mut loaded.unthemed, &file, IconAssetSource::Resource(full));
        }
    }
    loaded
}

// GTK add_unthemed_icon: the first SVG and the first other file per base name are kept, with a
// later PNG replacing an XPM.
fn add_unthemed(
    unthemed: &mut BTreeMap<String, UnthemedIcon>,
    file: &str,
    source: IconAssetSource,
) {
    let mut files = IconFiles::default();
    if !files.insert(file, source.clone()) {
        return;
    }
    let Some(base) = icon_base_name(file) else {
        return;
    };
    if name(base).is_err() {
        return;
    }
    let entry = unthemed.entry(base.to_owned()).or_default();
    if files.svg.is_some() {
        entry.svg.get_or_insert(source);
    } else if entry
        .other
        .as_ref()
        .is_none_or(|old| source_has_suffix(old, ".xpm") && !file.ends_with(".xpm"))
    {
        entry.other = Some(source);
    }
}

fn source_has_suffix(source: &IconAssetSource, suffix: &str) -> bool {
    match source {
        IconAssetSource::File(file) => file.to_str().is_some_and(|file| file.ends_with(suffix)),
        IconAssetSource::Resource(resource) => resource.ends_with(suffix),
        _ => false,
    }
}

fn resource_children(state: &ThemeState, resource: &str) -> Vec<String> {
    let Some(provider) = &state.resource_provider else {
        return Vec::new();
    };
    let mut children = provider
        .enumerate_children(resource.trim_end_matches('/'))
        .unwrap_or_default();
    children.retain(|child| !child.ends_with('/') && name(child).is_ok());
    children
}

/// GTK insert_theme: watch every root/theme directory, read the first index.theme found (or the
/// builtin hicolor index), load its directories, then insert inherited themes depth first.
fn insert_theme(state: &ThemeState, loaded: &mut LoadedThemes, theme: &str) {
    if loaded.themes.len() >= MAX_THEME_COUNT
        || loaded.themes.iter().any(|old| old.name == theme)
        || name(theme).is_err()
    {
        return;
    }
    for root in &state.paths {
        let base = root.join(theme);
        loaded.watched.push((base.clone(), directory_time(&base)));
    }
    let index = state.paths.iter().find_map(|root| {
        let bytes = read_bounded(
            &root.join(theme).join("index.theme"),
            MAX_ICON_THEME_INDEX_BYTES,
        );
        String::from_utf8(bytes.ok()?).ok()
    });
    let registered = state.assets.iter().any(|asset| asset.theme == theme)
        || state.inherited.contains_key(theme);
    let index = match index {
        Some(index) => index,
        None if theme == FALLBACK_THEME => BUILTIN_HICOLOR_INDEX.to_owned(),
        None if registered => String::new(),
        None => return,
    };
    let groups = parse_index(&index);
    let header = groups.get("Icon Theme");
    let list = |key: &str| {
        header
            .and_then(|header| header.get(key))
            .map(|value| split_list(value))
            .unwrap_or_default()
    };
    let mut dirs = Vec::new();
    for subdir in list("Directories")
        .into_iter()
        .chain(list("ScaledDirectories"))
    {
        theme_subdir_load(state, theme, &groups, &subdir, &mut dirs);
    }
    loaded.themes.push(LoadedTheme {
        name: theme.to_owned(),
        example: header.and_then(|header| header.get("Example")).cloned(),
        dirs,
    });
    let parents = state
        .inherited
        .get(theme)
        .cloned()
        .unwrap_or_else(|| list("Inherits"));
    for parent in parents {
        insert_theme(state, loaded, &parent);
    }
}

// One index subdirectory: every search root holding it, then hicolor resource directories.
fn theme_subdir_load(
    state: &ThemeState,
    theme: &str,
    groups: &BTreeMap<String, BTreeMap<String, String>>,
    subdir: &str,
    dirs: &mut Vec<ThemeDir>,
) {
    if Path::new(subdir)
        .components()
        .any(|part| !matches!(part, Component::Normal(_)))
    {
        return;
    }
    let Some(group) = groups.get(subdir) else {
        return;
    };
    let Some(directory) = parse_directory(group) else {
        return;
    };
    for root in &state.paths {
        let full = root.join(theme).join(subdir);
        let Ok(entries) = std::fs::read_dir(&full) else {
            continue;
        };
        let mut icons = BTreeMap::new();
        for entry in entries.filter_map(Result::ok) {
            let Ok(file) = entry.file_name().into_string() else {
                continue;
            };
            add_theme_file(&mut icons, &file, IconAssetSource::File(entry.path()));
        }
        dirs.push(ThemeDir {
            directory: directory.clone(),
            icons,
        });
    }
    if theme != FALLBACK_THEME {
        return;
    }
    for resource in &state.resources {
        let full = format!("{}/{subdir}", resource.trim_end_matches('/'));
        let mut icons = BTreeMap::new();
        for file in resource_children(state, &full) {
            let source = IconAssetSource::Resource(format!("{full}/{file}"));
            add_theme_file(&mut icons, &file, source);
        }
        if resource == DEFAULT_ICON_RESOURCE_PATH {
            if let Some((_, size)) = LIBRARY_MISSING_IMAGE_DIRS
                .iter()
                .find(|(library, _)| *library == subdir)
            {
                if let Ok(pixels) = missing_image_pixels(*size) {
                    let files = icons.entry(MISSING_IMAGE_ICON.to_owned()).or_default();
                    files.png.get_or_insert(IconAssetSource::Pixels(pixels));
                }
            }
        }
        dirs.push(ThemeDir {
            directory: directory.clone(),
            icons,
        });
    }
}

fn add_theme_file(icons: &mut BTreeMap<String, IconFiles>, file: &str, source: IconAssetSource) {
    let Some(base) = icon_base_name(file) else {
        return;
    };
    if name(base).is_err() {
        return;
    }
    let mut files = icons.remove(base).unwrap_or_default();
    files.insert(file, source);
    if files.has_any() {
        icons.insert(base.to_owned(), files);
    }
}

/// GTK theme_subdir_load keys: Size is required; Type defaults to Threshold, MinSize/MaxSize
/// to Size, Threshold to 2 and Scale to 1. Malformed numbers skip the directory.
fn parse_directory(group: &BTreeMap<String, String>) -> Option<IconDirectory> {
    let number = |key: &str, default: Option<u32>| -> Option<u32> {
        match group.get(key) {
            Some(value) => value.parse().ok(),
            None => default,
        }
    };
    let size = number("Size", None).filter(|size| *size > 0)?;
    let directory = IconDirectory {
        size,
        scale: number("Scale", Some(DEFAULT_ICON_SCALE))?.max(DEFAULT_ICON_SCALE),
        minimum: number("MinSize", Some(size))?,
        maximum: number("MaxSize", Some(size))?,
        threshold: number("Threshold", Some(DEFAULT_ICON_THRESHOLD))?,
        kind: match group.get("Type").map(String::as_str) {
            Some("Fixed") => IconDirectoryType::Fixed,
            Some("Scalable") => IconDirectoryType::Scalable,
            _ => IconDirectoryType::Threshold,
        },
        context: group.get("Context").cloned(),
    };
    validate_directory(&directory).ok()?;
    Some(directory)
}

/// The library image-missing glyph: a gray-bordered page crossed in red, drawn at side pixels.
fn missing_image_pixels(side: u32) -> Result<Arc<ImagePixels>, IconThemeError> {
    use crate::surface::RgbaPixel;
    let dimensions = crate::geometry::PixelDimensions::new(side, side).map_err(ImageError::from)?;
    let mut surface =
        CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT).map_err(ImageError::from)?;
    let stroke = (side / MISSING_IMAGE_STROKE_DIVISOR).max(1);
    let inset = side / MISSING_IMAGE_INSET_DIVISOR;
    for y in 0..side {
        for x in 0..side {
            let border = x < stroke || y < stroke || x >= side - stroke || y >= side - stroke;
            let inside = x >= inset && y >= inset && x < side - inset && y < side - inset;
            let diagonal = x.abs_diff(y) < stroke || (x + y).abs_diff(side - 1) < stroke;
            let pixel = if inside && diagonal {
                MISSING_IMAGE_CROSS
            } else if border {
                MISSING_IMAGE_BORDER
            } else {
                MISSING_IMAGE_PAPER
            };
            surface.set_pixel(x, y, pixel).map_err(ImageError::from)?;
        }
    }
    Ok(Arc::new(ImagePixels::new(surface, RgbProfile::Srgb)))
}

/// Raster image from a theme for Image widgets: builtin icons are allowed, use-fallback adds
/// generic fallback, pixel sizes force the size and symbolic colors recolor symbolic icons.
impl ImageIconProvider for IconTheme {
    fn available_icon_sizes(&self, name: &str) -> Result<Vec<i32>, ImageError> {
        Ok(self.get_icon_sizes(name))
    }

    fn load_icon_names(
        &self,
        request: &crate::icon_set::IconNameRequest<'_>,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        let flags = IconLookupFlags {
            allow_builtin: request.allow_builtin,
            ..Default::default()
        };
        let theme_error = |error| ImageError::Theme(Box::new(error));
        let info = self
            .choose_icon_for_scale(request.names, request.logical_size, request.scale, flags)
            .map_err(theme_error)?;
        info.map(|info| info.load_icon().map_err(theme_error))
            .transpose()
    }

    fn load_for_scale(
        &self,
        request: &ImageIconRequest,
        scale: crate::scaling::ScaleFactor,
    ) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        if scale == crate::scaling::ScaleFactor::default() {
            return self.load(request);
        }
        let integer = scale.numerator().div_ceil(scale.denominator()).max(1);
        let side = request.width.min(request.height);
        let flags = IconLookupFlags {
            force_size: true,
            allow_builtin: true,
            generic_fallback: request.use_fallback,
            ..Default::default()
        };
        let theme_error = |error| ImageError::Theme(Box::new(error));
        let info = match &request.icon {
            ImageIcon::Name(name) | ImageIcon::Stock(name) => {
                self.lookup_icon_for_scale(name, side, integer, flags)
            }
            ImageIcon::Gicon(icon) => self.lookup_by_gicon_for_scale(icon, side, integer, flags),
        }
        .map_err(theme_error)?;
        let Some(info) = info else {
            return Ok(None);
        };
        let pixels = match &request.symbolic {
            Some(colors) => info.load_symbolic(colors).map(|(pixels, _)| pixels),
            None => info.load_icon(),
        }
        .map_err(theme_error)?;
        let dimensions = crate::image::scaled_icon_dimensions(
            crate::geometry::PixelDimensions::new(request.width, request.height)?,
            scale,
        )?;
        crate::image::scale_icon_pixels(pixels, dimensions.width(), dimensions.height()).map(Some)
    }

    fn load(&self, request: &ImageIconRequest) -> Result<Option<Arc<ImagePixels>>, ImageError> {
        let side = request.width.min(request.height);
        let flags = IconLookupFlags {
            force_size: request.force_size,
            allow_builtin: true,
            generic_fallback: request.use_fallback,
            ..Default::default()
        };
        let theme_error = |error| ImageError::Theme(Box::new(error));
        let info = match &request.icon {
            ImageIcon::Name(name) | ImageIcon::Stock(name) => self.lookup_icon(name, side, flags),
            ImageIcon::Gicon(icon) => self.lookup_by_gicon(icon, side, flags),
        }
        .map_err(theme_error)?;
        let Some(info) = info else {
            return Ok(None);
        };
        let pixels = match &request.symbolic {
            Some(colors) => info.load_symbolic(colors).map(|(pixels, _)| pixels),
            None => info.load_icon(),
        };
        pixels.map(Some).map_err(theme_error)
    }
}

/// A CPU surface for an icon; scale is the device scale the pixels were loaded for.
pub struct IconSurface {
    pub surface: CpuSurface,
    pub profile: RgbProfile,
    pub scale: u32,
}

/// Scaling decided before decoding (GTK icon_info_ensure_scale_and_pixbuf): SVGs render into
/// a square box; rasters scale by a fixed factor or by the image's longest side.
#[derive(Clone, Copy)]
enum LoadPlan {
    Svg {
        side: u32,
    },
    Raster {
        scale: Option<f64>,
        target: u32,
        clamp: bool,
    },
}

/// Thread-safe failure of the decode pipeline, converted to IconThemeError on the UI thread.
#[derive(Debug)]
enum LoadFailure {
    Decode(DecodeFailure),
    Svg(SvgError),
    Size,
    Symbolic,
}

impl From<LoadFailure> for IconThemeError {
    fn from(failure: LoadFailure) -> Self {
        match failure {
            LoadFailure::Decode(failure) => Self::Image(failure.into()),
            LoadFailure::Svg(error) => Self::Image(ImageError::Svg(error)),
            LoadFailure::Size => Self::InvalidSize,
            LoadFailure::Symbolic => Self::UnsupportedSymbolic,
        }
    }
}

/// Owned inputs of one load, movable to the worker thread: resources are read beforehand.
struct LoadJob {
    source: LoadSource,
    svg: bool,
    plan: LoadPlan,
    symbolic: Option<IconSymbolicColors>,
}

enum LoadSource {
    Pixels(Arc<ImagePixels>),
    File(PathBuf),
    Bytes(Arc<[u8]>),
}

fn fit_square(width: f64, height: f64, side: u32) -> (u32, u32) {
    let natural = |value: f64| ((value + ROUNDING_HALF).floor() as u32).max(1);
    let (width, height) = (f64::from(natural(width)), f64::from(natural(height)));
    let side_f = f64::from(side);
    let (fit_width, fit_height) = if height * side_f > width * side_f {
        (ROUNDING_HALF + width * side_f / height, side_f)
    } else {
        (side_f, ROUNDING_HALF + height * side_f / width)
    };
    ((fit_width as u32).max(1), (fit_height as u32).max(1))
}

impl LoadJob {
    fn bytes(&self) -> Result<Arc<[u8]>, LoadFailure> {
        match &self.source {
            LoadSource::Bytes(bytes) => Ok(bytes.clone()),
            LoadSource::File(file) => read_bounded(file, MAX_ICON_THEME_SOURCE_BYTES)
                .map(Arc::from)
                .map_err(|error| match error {
                    IconThemeError::Io(error) => LoadFailure::Decode(DecodeFailure::Io(error)),
                    _ => LoadFailure::Decode(DecodeFailure::ByteLimit),
                }),
            LoadSource::Pixels(_) => Err(LoadFailure::Size),
        }
    }

    /// Decodes, scales and recolors with the built-in codecs; symbolic PNGs recolor after
    /// scaling and symbolic SVGs render with the GTK palette stylesheet.
    fn run(self) -> Result<Arc<ImagePixels>, LoadFailure> {
        if let LoadPlan::Svg { side } = self.plan {
            if !matches!(self.source, LoadSource::Pixels(_)) {
                let bytes = self.bytes()?;
                let document = SvgDocument::parse(&bytes).map_err(LoadFailure::Svg)?;
                let (width, height) = document.intrinsic_size();
                let (width, height) = fit_square(width, height, side);
                let palette = self.symbolic.as_ref().map(IconSymbolicColors::svg_palette);
                let pixels = document
                    .render(width, height, palette.as_ref())
                    .map_err(LoadFailure::Svg)?;
                return Ok(Arc::new(pixels));
            }
        }
        let pixels = match &self.source {
            LoadSource::Pixels(pixels) => pixels.clone(),
            _ => crate::image::decode_icon_bytes(&self.bytes()?).map_err(LoadFailure::Decode)?,
        };
        let pixels = scale_planned(pixels, self.plan)?;
        match &self.symbolic {
            Some(colors) => recolor_symbolic_pixels(&pixels, colors)
                .map(Arc::new)
                .map_err(|_| LoadFailure::Symbolic),
            None => Ok(pixels),
        }
    }
}

// GTK scales a raster by plan factor, or by target over the longest side (capped at 1 for
// unforced unthemed icons), to max(1, 0.5 + factor * side) pixels.
fn scale_planned(
    pixels: Arc<ImagePixels>,
    plan: LoadPlan,
) -> Result<Arc<ImagePixels>, LoadFailure> {
    let LoadPlan::Raster {
        scale,
        target,
        clamp,
    } = plan
    else {
        return Ok(pixels);
    };
    let dimensions = pixels.dimensions();
    let factor = scale.unwrap_or_else(|| {
        let longest = dimensions.width().max(dimensions.height());
        let factor = f64::from(target) / f64::from(longest);
        if clamp { factor.min(1.0) } else { factor }
    });
    if factor == 1.0 {
        return Ok(pixels);
    }
    let side = |value: u32| ((ROUNDING_HALF + factor * f64::from(value)) as u32).max(1);
    crate::image::scale_icon_pixels(pixels, side(dimensions.width()), side(dimensions.height()))
        .map_err(|_| LoadFailure::Size)
}

struct InfoData {
    source: IconAssetSource,
    svg: bool,
    builtin: bool,
    preloaded: bool,
    directory: IconDirectory,
    desired_size: u32,
    desired_scale: u32,
    forced_size: bool,
    unscaled_scale: f64,
    decoder: Option<Rc<dyn IconAssetDecoder>>,
    resources: Option<Rc<dyn ImageResourceProvider>>,
    loaded: RefCell<Option<Arc<ImagePixels>>>,
}

impl InfoData {
    fn new(
        candidate: Candidate,
        size: u32,
        scale: u32,
        forced_size: bool,
        theme: &IconTheme,
    ) -> Self {
        Self {
            svg: candidate.source.is_svg(),
            source: candidate.source,
            builtin: candidate.builtin,
            preloaded: false,
            directory: candidate.directory,
            desired_size: size,
            desired_scale: scale,
            forced_size,
            unscaled_scale: 1.0,
            decoder: theme.0.decoder.clone(),
            resources: theme.0.state.borrow().resource_provider.clone(),
            loaded: RefCell::new(None),
        }
    }

    /// The GTK scale factor: none when forced or unthemed, the unscaled scale for sized
    /// directories, or the clamped request over the scalable directory size.
    fn plan(&self) -> LoadPlan {
        let target = self.desired_size.saturating_mul(self.desired_scale);
        let directory = &self.directory;
        let scale = if self.forced_size || directory.kind == IconDirectoryType::Unthemed {
            None
        } else if directory.kind == IconDirectoryType::Scalable {
            let scale = if self.svg {
                self.desired_scale
            } else {
                directory.scale
            };
            let nominal = f64::from(directory.size) * f64::from(scale);
            Some(if target < directory.minimum.saturating_mul(scale) {
                f64::from(directory.minimum) / f64::from(directory.size)
            } else if target > directory.maximum.saturating_mul(scale) {
                f64::from(directory.maximum) / f64::from(directory.size)
            } else {
                f64::from(target) / nominal
            })
        } else {
            Some(self.unscaled_scale)
        };
        if self.svg {
            let side = match scale {
                None => target,
                Some(factor) => {
                    let scale = if directory.kind == IconDirectoryType::Scalable {
                        self.desired_scale
                    } else {
                        directory.scale
                    };
                    (f64::from(directory.size) * f64::from(scale) * factor) as u32
                }
            };
            return LoadPlan::Svg { side: side.max(1) };
        }
        LoadPlan::Raster {
            scale,
            target,
            clamp: directory.kind == IconDirectoryType::Unthemed && !self.forced_size,
        }
    }

    fn job(&self, symbolic: Option<&IconSymbolicColors>) -> Result<LoadJob, IconThemeError> {
        let source = match &self.source {
            IconAssetSource::Pixels(pixels) => LoadSource::Pixels(pixels.clone()),
            IconAssetSource::File(file) => LoadSource::File(file.clone()),
            IconAssetSource::Bytes(bytes) => LoadSource::Bytes(bytes.clone()),
            IconAssetSource::Resource(resource) => {
                LoadSource::Bytes(Arc::from(read_resource(self.resources.as_ref(), resource)?))
            }
        };
        let plan = if self.preloaded {
            LoadPlan::Raster {
                scale: Some(1.0),
                target: 0,
                clamp: false,
            }
        } else {
            self.plan()
        };
        Ok(LoadJob {
            source,
            svg: self.svg,
            plan,
            symbolic: symbolic.cloned(),
        })
    }

    // A custom decoder sees bytes and the plan's SVG box; rasters still scale and recolor here.
    fn decode_custom(
        &self,
        decoder: &dyn IconAssetDecoder,
        job: LoadJob,
    ) -> Result<Arc<ImagePixels>, IconThemeError> {
        let bytes = match &job.source {
            LoadSource::Pixels(pixels) => {
                let pixels = scale_planned(pixels.clone(), job.plan)?;
                return match &job.symbolic {
                    Some(colors) => Ok(Arc::new(recolor_symbolic_pixels(&pixels, colors)?)),
                    None => Ok(pixels),
                };
            }
            _ => job.bytes()?,
        };
        let fit = match job.plan {
            LoadPlan::Svg { side } => Some(side),
            LoadPlan::Raster { .. } => None,
        };
        let request = IconDecodeRequest {
            bytes: &bytes,
            svg: job.svg,
            fit,
            symbolic: job.symbolic.as_ref().filter(|_| job.svg),
        };
        let pixels = decoder.decode(&request)?;
        if job.svg {
            return Ok(pixels);
        }
        let pixels = scale_planned(pixels, job.plan)?;
        match &job.symbolic {
            Some(colors) => Ok(Arc::new(recolor_symbolic_pixels(&pixels, colors)?)),
            None => Ok(pixels),
        }
    }

    fn load(
        &self,
        symbolic: Option<&IconSymbolicColors>,
    ) -> Result<Arc<ImagePixels>, IconThemeError> {
        if symbolic.is_none() {
            if let Some(pixels) = self.loaded.borrow().clone() {
                return Ok(pixels);
            }
        }
        let job = self.job(symbolic)?;
        let pixels = match &self.decoder {
            Some(decoder) => self.decode_custom(decoder.as_ref(), job)?,
            None => job.run()?,
        };
        if symbolic.is_none() {
            self.loaded.replace(Some(pixels.clone()));
        }
        Ok(pixels)
    }
}

#[derive(Clone)]
pub struct IconInfo(Rc<InfoData>);

impl IconInfo {
    /// GTK new_for_pixbuf: an unthemed info whose load returns the pixels unchanged.
    pub fn new_for_pixbuf(theme: &IconTheme, pixels: Arc<ImagePixels>) -> Self {
        let candidate = Candidate {
            directory: IconDirectory::unthemed(0),
            source: IconAssetSource::Pixels(pixels),
            builtin: false,
        };
        let mut data = InfoData::new(candidate, 0, DEFAULT_ICON_SCALE, false, theme);
        data.preloaded = true;
        Self(Rc::new(data))
    }

    pub fn copy(&self) -> Self {
        self.clone()
    }

    pub fn free(self) {}

    pub fn get_base_size(&self) -> u32 {
        self.0.directory.size
    }

    pub fn get_base_scale(&self) -> u32 {
        self.0.directory.scale
    }

    /// The file path, or the resource path for resource icons, as GTK reports it.
    pub fn get_filename(&self) -> Option<PathBuf> {
        match &self.0.source {
            IconAssetSource::File(path) => Some(path.clone()),
            IconAssetSource::Resource(resource) => Some(PathBuf::from(resource)),
            _ => None,
        }
    }

    pub fn get_builtin_pixbuf(&self) -> Option<Arc<ImagePixels>> {
        match &self.0.source {
            IconAssetSource::Pixels(pixels) if self.0.builtin => Some(pixels.clone()),
            _ => None,
        }
    }

    pub fn get_attach_points(&self) -> Option<Vec<(i32, i32)>> {
        None
    }

    pub fn get_embedded_rect(&self) -> Option<GdkRectangle> {
        None
    }

    pub fn get_display_name(&self) -> Option<String> {
        None
    }

    pub fn set_raw_coordinates(&self, _raw: bool) {}

    pub fn is_symbolic(&self) -> bool {
        let name = match &self.0.source {
            IconAssetSource::File(file) => file.file_name().and_then(|name| name.to_str()),
            IconAssetSource::Resource(resource) => resource.rsplit('/').next(),
            _ => None,
        };
        name.is_some_and(|name| {
            [
                "-symbolic.svg",
                "-symbolic-ltr.svg",
                "-symbolic-rtl.svg",
                SYMBOLIC_PNG_SUFFIX,
            ]
            .iter()
            .any(|suffix| name.ends_with(suffix))
        })
    }

    pub fn load_icon(&self) -> Result<Arc<ImagePixels>, IconThemeError> {
        self.0.load(None)
    }

    pub fn load_surface(&self) -> Result<IconSurface, IconThemeError> {
        let pixels = self.load_icon()?;
        let surface =
            CpuSurface::from_pixels(pixels.dimensions(), pixels.surface().pixels().to_vec())
                .map_err(ImageError::from)?;
        Ok(IconSurface {
            surface,
            profile: pixels.profile(),
            scale: self.0.desired_scale,
        })
    }

    /// Symbolic icons recolor with the given colors; others load unchanged. The flag reports
    /// whether recoloring applied.
    pub fn load_symbolic(
        &self,
        colors: &IconSymbolicColors,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        let symbolic = self.is_symbolic();
        Ok((self.0.load(symbolic.then_some(colors))?, symbolic))
    }

    /// GTK load_symbolic_for_context: the foreground is the context color in its current
    /// state; success, warning and error use the default icon palette.
    pub fn load_symbolic_for_context(
        &self,
        context: &crate::style_context::StyleContext,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        self.load_symbolic(&context_colors(context)?)
    }

    /// GTK load_symbolic_for_style: the style's state foreground and its success_color,
    /// warning_color and error_color named colors.
    pub fn load_symbolic_for_style(
        &self,
        style: &crate::legacy_style::LegacyStyle,
        state: crate::style_context::LegacyStyleState,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        let style_error = |_| IconThemeError::UnsupportedSymbolic;
        let foreground = style.get_foreground_color(state).map_err(style_error)?;
        let unit = |value: u16| f64::from(value) / f64::from(u16::MAX);
        let foreground = ProfiledColor::new(foreground.map(unit), 1.0, RgbProfile::Srgb)
            .map_err(|_| IconThemeError::UnsupportedSymbolic)?;
        let named = |key: &str| style.lookup_color(key).ok().flatten();
        self.load_symbolic(&IconSymbolicColors {
            foreground,
            success: named("success_color"),
            warning: named("warning_color"),
            error: named("error_color"),
        })
    }

    pub fn load_icon_async(&self, context: &MainContext) -> IconLoadFuture {
        self.schedule(context, None)
    }

    pub fn load_symbolic_async(
        &self,
        context: &MainContext,
        colors: &IconSymbolicColors,
    ) -> IconLoadFuture {
        self.schedule(context, Some(colors.clone()))
    }

    pub fn load_symbolic_for_context_async(
        &self,
        main_context: &MainContext,
        context: &crate::style_context::StyleContext,
    ) -> Result<IconLoadFuture, IconThemeError> {
        Ok(self.load_symbolic_async(main_context, &context_colors(context)?))
    }

    /// Built-in codecs decode on a worker thread (resources are read first on this thread);
    /// custom decoders and cached pixels complete through the caller's MainContext.
    fn schedule(
        &self,
        context: &MainContext,
        colors: Option<IconSymbolicColors>,
    ) -> IconLoadFuture {
        let symbolic = colors.filter(|_| self.is_symbolic());
        let was_symbolic = symbolic.is_some();
        let cached = self.0.loaded.borrow().clone().filter(|_| !was_symbolic);
        let state = Arc::new(Mutex::new(AsyncResult::default()));
        if self.0.decoder.is_none() && cached.is_none() {
            match self.0.job(symbolic.as_ref()) {
                Ok(job) => {
                    let destination = state.clone();
                    let worker = std::thread::Builder::new()
                        .name("icon-load".to_owned())
                        .spawn(move || complete(&destination, AsyncOutcome::Worker(job.run())));
                    if worker.is_ok() {
                        return IconLoadFuture {
                            info: self.clone(),
                            state,
                            was_symbolic,
                            local: None,
                        };
                    }
                }
                Err(error) => {
                    return IconLoadFuture {
                        info: self.clone(),
                        state,
                        was_symbolic,
                        local: Some(Rc::new(RefCell::new(Some(Err(error))))),
                    };
                }
            }
        }
        let local = Rc::new(RefCell::new(None));
        let info = self.clone();
        let destination = Rc::downgrade(&local);
        let waker_state = state.clone();
        context.post(move || {
            let Some(destination) = destination.upgrade() else {
                return;
            };
            let loaded = match cached {
                Some(pixels) => Ok(pixels),
                None => info.0.load(symbolic.as_ref()),
            };
            destination.replace(Some(loaded));
            complete(&waker_state, AsyncOutcome::Local);
        });
        IconLoadFuture {
            info: self.clone(),
            state,
            was_symbolic,
            local: Some(local),
        }
    }

    pub fn load_icon_finish(
        &self,
        mut future: IconLoadFuture,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        if !Rc::ptr_eq(&self.0, &future.info.0) {
            return Err(IconThemeError::ForeignResult);
        }
        future.take_result().ok_or(IconThemeError::Consumed)?
    }

    pub fn load_symbolic_finish(
        &self,
        future: IconLoadFuture,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        self.load_icon_finish(future)
    }

    pub fn load_symbolic_for_context_finish(
        &self,
        future: IconLoadFuture,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        self.load_icon_finish(future)
    }
}

fn context_colors(
    context: &crate::style_context::StyleContext,
) -> Result<IconSymbolicColors, IconThemeError> {
    let foreground = context
        .get_color(context.get_state())
        .map_err(|_| IconThemeError::UnsupportedSymbolic)?;
    Ok(IconSymbolicColors {
        foreground,
        success: None,
        warning: None,
        error: None,
    })
}

enum AsyncOutcome {
    Worker(Result<Arc<ImagePixels>, LoadFailure>),
    Local,
}

#[derive(Default)]
struct AsyncResult {
    outcome: Option<AsyncOutcome>,
    waker: Option<Waker>,
}

fn complete(state: &Mutex<AsyncResult>, outcome: AsyncOutcome) {
    let waker = {
        let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());
        state.outcome = Some(outcome);
        state.waker.take()
    };
    if let Some(waker) = waker {
        waker.wake();
    }
}

type LocalResult = Rc<RefCell<Option<Result<Arc<ImagePixels>, IconThemeError>>>>;

/// Completion of an asynchronous icon load; worker results cache in the IconInfo when taken.
pub struct IconLoadFuture {
    info: IconInfo,
    state: Arc<Mutex<AsyncResult>>,
    was_symbolic: bool,
    local: Option<LocalResult>,
}

impl IconLoadFuture {
    pub fn take_result(&mut self) -> Option<Result<(Arc<ImagePixels>, bool), IconThemeError>> {
        if let Some(local) = &self.local {
            if let Some(result) = local.borrow_mut().take() {
                return Some(self.finish(result));
            }
        }
        let outcome = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .outcome
            .take();
        match outcome? {
            AsyncOutcome::Worker(result) => Some(self.finish(result.map_err(Into::into))),
            AsyncOutcome::Local => {
                let result = self.local.as_ref()?.borrow_mut().take()?;
                Some(self.finish(result))
            }
        }
    }

    fn finish(
        &self,
        result: Result<Arc<ImagePixels>, IconThemeError>,
    ) -> Result<(Arc<ImagePixels>, bool), IconThemeError> {
        let pixels = result?;
        if !self.was_symbolic {
            self.info.0.loaded.replace(Some(pixels.clone()));
        }
        Ok((pixels, self.was_symbolic))
    }
}

impl Future for IconLoadFuture {
    type Output = Result<(Arc<ImagePixels>, bool), IconThemeError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .waker = Some(context.waker().clone());
        match self.take_result() {
            Some(result) => Poll::Ready(result),
            None => Poll::Pending,
        }
    }
}

/// Per-screen themes; each follows its screen's settings when a settings registry is given.
#[derive(Clone, Default)]
pub struct IconThemeRegistry(Rc<RegistryInner>);

#[derive(Default)]
struct RegistryInner {
    themes: RefCell<Vec<(Option<GdkScreen>, IconTheme)>>,
    settings: Option<SettingsRegistry>,
}

impl IconThemeRegistry {
    pub fn with_settings(settings: &SettingsRegistry) -> Self {
        Self(Rc::new(RegistryInner {
            themes: RefCell::new(Vec::new()),
            settings: Some(settings.clone()),
        }))
    }

    pub fn get_default(&self) -> IconTheme {
        self.get(None)
    }

    pub fn get_for_screen(&self, screen: &GdkScreen) -> IconTheme {
        self.get(Some(screen))
    }

    fn get(&self, screen: Option<&GdkScreen>) -> IconTheme {
        let known = self
            .0
            .themes
            .borrow()
            .iter()
            .find(|(known, _)| known.as_ref() == screen)
            .map(|(_, theme)| theme.clone());
        if let Some(theme) = known {
            return theme;
        }
        let theme = IconTheme::new();
        let _ = theme.set_settings_registry(self.0.settings.as_ref());
        let _ = theme.set_screen(screen);
        self.0
            .themes
            .borrow_mut()
            .push((screen.cloned(), theme.clone()));
        theme
    }
}

fn validate_directory(directory: &IconDirectory) -> Result<(), IconThemeError> {
    if directory.size == 0
        || directory.scale == 0
        || directory.minimum > directory.maximum
        || directory.size.checked_mul(directory.scale).is_none()
    {
        Err(IconThemeError::InvalidSize)
    } else {
        Ok(())
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Tolerant GKeyFile subset: comments, groups and key=value lines; localized keys and malformed
/// lines are ignored, as an unreadable entry would be in GTK.
fn parse_index(text: &str) -> BTreeMap<String, BTreeMap<String, String>> {
    let mut groups = BTreeMap::<String, BTreeMap<String, String>>::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some(group) = line
            .strip_prefix('[')
            .and_then(|line| line.strip_suffix(']'))
        {
            groups.entry(group.to_owned()).or_default();
            current = Some(group.to_owned());
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if let Some(group) = current.as_ref().and_then(|group| groups.get_mut(group)) {
            group
                .entry(key.trim().to_owned())
                .or_insert_with(|| value.trim().to_owned());
        }
    }
    groups
}
