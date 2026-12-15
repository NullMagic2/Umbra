//! Module: hex_toolkit.color_chooser
//! Purpose: Own color editors, palette buttons, swatches and previous-color selection.
//! Created: 2026-10-25
//! Architecture: ColorChooser follows the GTK widget template: default palettes, a custom row
//! persisted through ColorChooserSettings (org.gtk.Settings.ColorChooser keys, memory or GLib
//! keyfile backend) and a ColorEditor of raster plane/hue/alpha areas, entry and spin popups.
//! Swatches, ColorButton and ColorSelection samples exchange application/x-color drags.
//! ColorSelection mirrors gtkcolorsel: HSV triangle, samples, spins, palette and an eyedropper
//! that grabs the seat on an off-screen popup and reads root (else pointer-window) pixels.
//! Provenance: GTK 3.24.52 colorchooser/colorbutton/colorsel/gtkhsv, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::color::{GdkRgba, HsvColor, RgbProfile};
use crate::entry::Entry;
use crate::event_controller::{
    ControllerError, EventController, EventControllerClass, PropagationPhase,
};
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::gdk_values::GdkColor;
use crate::geometry::PixelDimensions;
use crate::grid::{Grid, GridAttachment};
use crate::image::Image;
use crate::scale::Scale;
use crate::signal::{HandlerId, Signal};
use crate::spin_button::SpinButton;
use crate::surface::{CpuSurface, RgbaPixel};
use crate::widget::{Button, Label, WidgetError, WidgetFocusDirection, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId};
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis, WidgetMargins};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::Window;
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};

pub const LEGACY_COLOR_PALETTE_COLUMNS: usize = 10;
pub const LEGACY_COLOR_PALETTE_ROWS: usize = 2;
pub const LEGACY_COLOR_PALETTE_SLOTS: usize =
    LEGACY_COLOR_PALETTE_COLUMNS * LEGACY_COLOR_PALETTE_ROWS;
const LEGACY_COLOR_PALETTE_SETTING: &str = "gtk-color-palette";
const LEGACY_COLOR_PALETTE_ORIGIN: &str = "hex_toolkit.color_selection.palette";
const PALETTE_CHANNEL_SHIFT: u32 = 8;
const SWATCH_WIDTH: u32 = 24;
const SWATCH_HEIGHT: u32 = 16;
const SIXTEEN_BIT_SCALE: f64 = u16::MAX as f64;
/// color-set notifies color, alpha and rgba under a freeze, which GObject thaws newest first.
const COLOR_SET_NOTIFIES: [&str; 3] = ["rgba", "alpha", "color"];
const BYTE_SCALE: f64 = u8::MAX as f64;
const PERCENT_SCALE: f64 = 100.0;
const DEGREE_SCALE: f64 = 360.0;
const HALF: f64 = 0.5;

/// GTK INTENSITY weights: marks on brighter colors are drawn black, otherwise white.
const INTENSITY_WEIGHTS: [f64; 3] = [0.30, 0.59, 0.11];
const CHECKER_SIZE: u32 = 8;
const CHECKER_DARK: f64 = 0.33;
const CHECKER_LIGHT: f64 = 0.66;
const SWATCH_EMPTY_GRAY: f64 = 0.85;
const SWATCH_ICON_GRAY: f64 = 0.2;
const MARK_HALF_WIDTH: f64 = 1.0;

const COLOR_DND_TARGET: &str = "application/x-color";
const COLOR_DND_CHANNELS: usize = 4;
const COLOR_DND_BYTES: usize = COLOR_DND_CHANNELS * std::mem::size_of::<u16>();
const COLOR_DRAG_ICON_WIDTH: u32 = 48;
const COLOR_DRAG_ICON_HEIGHT: u32 = 32;

const COLOR_SETTINGS_GROUP: &str = "org/gtk/settings/color-chooser";
const CUSTOM_COLORS_KEY: &str = "custom-colors";
const SELECTED_COLOR_KEY: &str = "selected-color";
const GSETTINGS_BACKEND_VARIABLE: &str = "GSETTINGS_BACKEND";
const GSETTINGS_KEYFILE_BACKEND: &str = "keyfile";
const GLIB_KEYFILE_RELATIVE_PATH: &str = "glib-2.0/settings/keyfile";

#[derive(Debug)]
pub enum ColorChooserError {
    Widget(WidgetError),
    InvalidColor,
    InvalidPalette,
    InvalidTitle,
    InvalidProperty,
    Source(String),
}

impl std::fmt::Display for ColorChooserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "color control: {self:?}")
    }
}

impl std::error::Error for ColorChooserError {}

impl From<WidgetError> for ColorChooserError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn source(error: impl std::fmt::Debug) -> ColorChooserError {
    ColorChooserError::Source(format!("{error:?}"))
}

fn clamped(color: GdkRgba) -> Result<GdkRgba, ColorChooserError> {
    let channels = [color.red, color.green, color.blue, color.alpha];
    if !channels.iter().all(|value| value.is_finite()) {
        return Err(ColorChooserError::InvalidColor);
    }
    let [red, green, blue, alpha] = channels.map(|value| value.clamp(0.0, 1.0));
    Ok(GdkRgba::new(red, green, blue, alpha))
}

/// Rounded (property reads): GTK's scale_round, clamped. Unrounded (the typed getters): GTK's
/// (guint16) cast, which truncates through int and wraps out-of-range channels.
fn legacy(color: GdkRgba, rounded: bool) -> GdkColor {
    let channel = |value: f64| {
        if rounded {
            (value * SIXTEEN_BIT_SCALE + HALF) as u16
        } else {
            guint16_cast(value * SIXTEEN_BIT_SCALE)
        }
    };
    GdkColor {
        pixel: 0,
        red: channel(color.red),
        green: channel(color.green),
        blue: channel(color.blue),
    }
}

fn guint16_cast(value: f64) -> u16 {
    value as i32 as u16
}

fn from_legacy(color: GdkColor, alpha: f64) -> GdkRgba {
    GdkRgba::new(
        f64::from(color.red) / SIXTEEN_BIT_SCALE,
        f64::from(color.green) / SIXTEEN_BIT_SCALE,
        f64::from(color.blue) / SIXTEEN_BIT_SCALE,
        alpha,
    )
}

fn alpha16(alpha: f64) -> u16 {
    (alpha * SIXTEEN_BIT_SCALE + HALF) as u16
}

/// GTK scale_round: floor(value * scale + 0.5) clamped to the scale.
fn scale_round(value: f64, scale: f64) -> u32 {
    (value * scale + HALF).floor().clamp(0.0, scale) as u32
}

fn rgb_of(color: GdkRgba) -> [f64; 3] {
    [color.red, color.green, color.blue]
}

fn intensity(rgb: [f64; 3]) -> f64 {
    rgb.iter().zip(INTENSITY_WEIGHTS).map(|(c, w)| c * w).sum()
}

fn contrast(rgb: [f64; 3]) -> [f64; 3] {
    if intensity(rgb) > HALF {
        [0.0; 3]
    } else {
        [1.0; 3]
    }
}

fn checker(x: u32, y: u32) -> f64 {
    if (x / CHECKER_SIZE + y / CHECKER_SIZE) % 2 == 0 {
        CHECKER_DARK
    } else {
        CHECKER_LIGHT
    }
}

/// Composites a translucent color over the GTK checkerboard used behind alpha previews.
fn over_checker(rgb: [f64; 3], alpha: f64, x: u32, y: u32) -> [f64; 3] {
    let back = checker(x, y);
    rgb.map(|channel| channel * alpha + back * (1.0 - alpha))
}

fn opaque_pixel(rgb: [f64; 3]) -> RgbaPixel {
    let channel = |value: f64| (value.clamp(0.0, 1.0) * BYTE_SCALE + HALF) as u8;
    RgbaPixel::new(channel(rgb[0]), channel(rgb[1]), channel(rgb[2]), u8::MAX)
}

fn segment_distance(point: [f64; 2], start: [f64; 2], end: [f64; 2]) -> f64 {
    let axis = [end[0] - start[0], end[1] - start[1]];
    let length = axis[0] * axis[0] + axis[1] * axis[1];
    let t = if length == 0.0 {
        0.0
    } else {
        (((point[0] - start[0]) * axis[0] + (point[1] - start[1]) * axis[1]) / length)
            .clamp(0.0, 1.0)
    };
    (point[0] - start[0] - t * axis[0]).hypot(point[1] - start[1] - t * axis[1])
}

fn blank_surface(width: u32, height: u32) -> Result<CpuSurface, ColorChooserError> {
    let dimensions = PixelDimensions::new(width, height).map_err(source)?;
    CpuSurface::new(dimensions, RgbaPixel::TRANSPARENT).map_err(source)
}

fn show_surface(image: &Image, surface: CpuSurface) -> Result<(), ColorChooserError> {
    let pixels = crate::image::ImagePixels::new(surface, RgbProfile::Srgb);
    image
        .set_from_pixels(Some(std::sync::Arc::new(pixels)))
        .map_err(source)?;
    image.widget().queue_draw()?;
    Ok(())
}

fn swatch(color: GdkRgba, use_alpha: bool) -> Result<Image, ColorChooserError> {
    let image = Image::new_from_surface(
        swatch_surface(color, use_alpha, SWATCH_WIDTH, SWATCH_HEIGHT)?,
        RgbProfile::Srgb,
    );
    image.widget().set_visible(true)?;
    Ok(image)
}

fn swatch_surface(
    color: GdkRgba,
    use_alpha: bool,
    width: u32,
    height: u32,
) -> Result<CpuSurface, ColorChooserError> {
    let color = clamped(color)?;
    let alpha = if use_alpha { color.alpha } else { 1.0 };
    let mut surface = blank_surface(width, height)?;
    for y in 0..height {
        for x in 0..width {
            let rgb = over_checker(rgb_of(color), alpha, x, y);
            surface.set_pixel(x, y, opaque_pixel(rgb)).map_err(source)?;
        }
    }
    Ok(surface)
}

/// Shows a fresh swatch on a button that always displays its image.
fn show_swatch(button: &Button, color: GdkRgba, use_alpha: bool) -> Result<(), ColorChooserError> {
    button.set_image(Some(&swatch(color, use_alpha)?))?;
    button.set_always_show_image(true)?;
    Ok(())
}

fn visible<T: WidgetObject>(object: &T) -> Result<(), ColorChooserError> {
    object.widget_state().set_visible(true)?;
    Ok(())
}

fn align(widget: &WidgetState, horizontal: WidgetAlignment) -> Result<(), ColorChooserError> {
    widget
        .set_alignment(WidgetLayoutAxis::Horizontal, horizontal)
        .map_err(source)
}

fn margins(widget: &WidgetState, all: i16) -> Result<(), ColorChooserError> {
    let margins = WidgetMargins {
        left: all,
        right: all,
        top: all,
        bottom: all,
    };
    widget.set_margins(margins).map_err(source)
}

fn attach(
    grid: &Grid,
    object: OwnedWidget,
    [left, top, width, height]: [i32; 4],
) -> Result<(), ColorChooserError> {
    let attachment = GridAttachment::new(left, top, width as u32, height as u32).map_err(source)?;
    grid.attach_object(object, attachment).map_err(source)?;
    Ok(())
}

fn key_name(event: &GdkEvent) -> Option<String> {
    event.get_keyval().and_then(crate::keysym::keyval_name)
}

fn event_modifiers(event: &GdkEvent) -> u32 {
    event.get_state().unwrap_or(0)
}

/// GtkWidget popup-menu bindings: the Menu key and Shift+F10.
fn is_popup_menu_key(event: &GdkEvent) -> bool {
    let shifted = event_modifiers(event) & crate::accelerator::ACCEL_SHIFT != 0;
    match key_name(event).as_deref() {
        Some("Menu") => true,
        Some("F10") => shifted,
        _ => false,
    }
}

fn is_activate_key(event: &GdkEvent) -> bool {
    matches!(
        key_name(event).as_deref(),
        Some("space" | "Return" | "ISO_Enter" | "KP_Enter" | "KP_Space")
    )
}

// application/x-color carries four native-endian 16-bit channels, red to alpha.

fn color_drag_targets()
-> Result<[crate::selection_data::SelectionTargetEntry; 1], ColorChooserError> {
    let flags = crate::selection_data::SelectionTargetFlags::new(0).map_err(source)?;
    let entry = crate::selection_data::SelectionTargetEntry::new(COLOR_DND_TARGET, flags, 0)
        .map_err(source)?;
    Ok([entry])
}

fn color_drag_actions() -> crate::gdk_drag::GdkDragActions {
    crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Copy])
}

fn color_drag_bytes(rgba: GdkRgba) -> [u8; COLOR_DND_BYTES] {
    let mut bytes = [0; COLOR_DND_BYTES];
    let channels = [rgba.red, rgba.green, rgba.blue, rgba.alpha];
    for (chunk, channel) in bytes.chunks_exact_mut(2).zip(channels) {
        chunk.copy_from_slice(&((channel * SIXTEEN_BIT_SCALE) as u16).to_ne_bytes());
    }
    bytes
}

/// GTK accepts any format with exactly eight bytes, since KDE drops format 8 colors.
fn dropped_color(event: &crate::widget::WidgetDragDataReceived) -> Option<GdkRgba> {
    let data = event.data().ok()?;
    let bytes = data.data()?;
    if bytes.len() != COLOR_DND_BYTES {
        return None;
    }
    let mut channels = bytes
        .chunks_exact(2)
        .map(|chunk| f64::from(u16::from_ne_bytes([chunk[0], chunk[1]])) / SIXTEEN_BIT_SCALE);
    let mut next = || channels.next().unwrap_or(1.0);
    Some(GdkRgba::new(next(), next(), next(), next()))
}

fn color_drag_icon(rgba: GdkRgba) -> Result<Image, ColorChooserError> {
    let pixel = clamped(rgba)?
        .to_profiled(RgbProfile::Srgb)
        .map_err(source)?
        .to_pixel();
    let dimensions =
        PixelDimensions::new(COLOR_DRAG_ICON_WIDTH, COLOR_DRAG_ICON_HEIGHT).map_err(source)?;
    let surface = CpuSurface::new(dimensions, pixel).map_err(source)?;
    Ok(Image::new_from_surface(surface, RgbProfile::Srgb))
}

type ColorSourceFn = Rc<dyn Fn() -> Option<GdkRgba>>;
type ErrorSinkFn = Rc<dyn Fn(ColorChooserError)>;

/// Makes a widget a button-1/button-3 copy source whose drag icon is a 48x32 color patch and
/// whose data is the color served at request time.
fn install_color_drag_source(
    widget: &WidgetState,
    color: ColorSourceFn,
    record: ErrorSinkFn,
) -> Result<(), ColorChooserError> {
    let buttons = crate::gdk_event::GDK_BUTTON1_MASK | crate::gdk_event::GDK_BUTTON3_MASK;
    widget
        .drag_source_set(buttons, &color_drag_targets()?, color_drag_actions())
        .map_err(source)?;
    let (begin_color, begin_record) = (color.clone(), record.clone());
    widget
        .connect_drag_begin(move |event| {
            let Some(rgba) = begin_color() else {
                return;
            };
            let result = color_drag_icon(rgba)
                .and_then(|icon| event.context.set_icon(&icon, (0, 0)).map_err(source));
            if let Err(error) = result {
                begin_record(error);
            }
        })
        .map_err(source)?;
    widget
        .connect_drag_data_get(move |request| {
            let Some(rgba) = color() else {
                return;
            };
            let result = request.data().and_then(|mut data| {
                let target = data.target().clone();
                let format = crate::selection_data::SelectionFormat::Bits16;
                data.set(target, format, &color_drag_bytes(rgba));
                request.set_data(data)
            });
            if let Err(error) = result {
                record(source(error));
            }
        })
        .map_err(source)?;
    Ok(())
}

/// Default motion, highlight and drop handling for application/x-color copies.
fn install_color_drop_target(
    widget: &WidgetState,
    dropped: Rc<dyn Fn(GdkRgba)>,
) -> Result<(), ColorChooserError> {
    set_color_drop_site(widget, true)?;
    connect_color_drop(widget, dropped)
}

fn set_color_drop_site(widget: &WidgetState, enabled: bool) -> Result<(), ColorChooserError> {
    if !enabled {
        return widget.drag_dest_unset().map_err(source);
    }
    widget
        .drag_dest_set(
            crate::widget::WidgetDragDefaults::ALL,
            Some(&color_drag_targets()?),
            color_drag_actions(),
        )
        .map_err(source)
}

fn connect_color_drop(
    widget: &WidgetState,
    dropped: Rc<dyn Fn(GdkRgba)>,
) -> Result<(), ColorChooserError> {
    widget
        .connect_drag_data_received(false, move |event| {
            if let Some(rgba) = dropped_color(event) {
                dropped(rgba);
            }
        })
        .map_err(source)?;
    Ok(())
}

/// The org.gtk.Settings.ColorChooser values: up to eight custom colors and a selection.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ColorChooserSettingsValues {
    pub custom_colors: Vec<GdkRgba>,
    pub selected_color: Option<GdkRgba>,
}

struct ColorSettingsInner {
    values: RefCell<ColorChooserSettingsValues>,
    keyfile: Option<PathBuf>,
    changed: Signal<&'static str>,
}

/// Shared GSettings-equivalent store for color choosers. The memory backend keeps values for
/// the thread; the keyfile backend reads and rewrites GLib's settings keyfile group.
#[derive(Clone)]
pub struct ColorChooserSettings(Rc<ColorSettingsInner>);

thread_local! {
    static DEFAULT_COLOR_SETTINGS: RefCell<Option<ColorChooserSettings>> =
        const { RefCell::new(None) };
}

impl ColorChooserSettings {
    pub fn new_memory() -> Self {
        Self::with_values(ColorChooserSettingsValues::default(), None)
    }

    fn with_values(values: ColorChooserSettingsValues, keyfile: Option<PathBuf>) -> Self {
        Self(Rc::new(ColorSettingsInner {
            values: RefCell::new(values),
            keyfile,
            changed: Signal::new(),
        }))
    }

    /// Loads the color-chooser group of a GLib keyfile backend file; a missing file is empty.
    pub fn with_keyfile(path: impl Into<PathBuf>) -> Result<Self, ColorChooserError> {
        let path = path.into();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(source(error)),
        };
        let values = parse_color_settings(&text);
        Ok(Self::with_values(values, Some(path)))
    }

    /// GLib's keyfile backend location: XDG_CONFIG_HOME, else HOME/.config.
    pub fn default_keyfile_path() -> Option<PathBuf> {
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;
        Some(config.join(GLIB_KEYFILE_RELATIVE_PATH))
    }

    /// The thread's shared store, as g_settings_new returns one schema view per process.
    /// GSETTINGS_BACKEND=keyfile selects the keyfile backend, otherwise memory.
    pub fn get_default() -> Self {
        DEFAULT_COLOR_SETTINGS.with(|slot| {
            slot.borrow_mut()
                .get_or_insert_with(|| {
                    let keyfile = std::env::var(GSETTINGS_BACKEND_VARIABLE)
                        .ok()
                        .filter(|backend| backend == GSETTINGS_KEYFILE_BACKEND)
                        .and_then(|_| Self::default_keyfile_path());
                    keyfile
                        .and_then(|path| Self::with_keyfile(path).ok())
                        .unwrap_or_else(Self::new_memory)
                })
                .clone()
        })
    }

    pub fn set_default(settings: &Self) {
        DEFAULT_COLOR_SETTINGS.with(|slot| {
            slot.replace(Some(settings.clone()));
        });
    }

    pub fn values(&self) -> ColorChooserSettingsValues {
        self.0.values.borrow().clone()
    }

    pub fn custom_colors(&self) -> Vec<GdkRgba> {
        self.0.values.borrow().custom_colors.clone()
    }

    pub fn selected_color(&self) -> Option<GdkRgba> {
        self.0.values.borrow().selected_color
    }

    pub fn set_custom_colors(&self, colors: &[GdkRgba]) -> Result<(), ColorChooserError> {
        let colors = colors
            .iter()
            .copied()
            .map(clamped)
            .collect::<Result<Vec<_>, _>>()?;
        self.update(CUSTOM_COLORS_KEY, |values| values.custom_colors = colors)
    }

    pub fn set_selected_color(&self, color: Option<GdkRgba>) -> Result<(), ColorChooserError> {
        let color = color.map(clamped).transpose()?;
        self.update(SELECTED_COLOR_KEY, |values| values.selected_color = color)
    }

    fn update(
        &self,
        key: &'static str,
        change: impl FnOnce(&mut ColorChooserSettingsValues),
    ) -> Result<(), ColorChooserError> {
        let previous = self.values();
        change(&mut self.0.values.borrow_mut());
        if self.values() == previous {
            return Ok(());
        }
        let persisted = self.persist();
        self.0.changed.emit(&key);
        persisted
    }

    fn persist(&self) -> Result<(), ColorChooserError> {
        let Some(path) = &self.0.keyfile else {
            return Ok(());
        };
        let existing = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(error) => return Err(source(error)),
        };
        let text = write_color_settings(&existing, &self.values());
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(source)?;
        }
        std::fs::write(path, text).map_err(source)
    }

    /// Emits the changed key name after the value is stored and persisted.
    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

fn variant_double(value: f64) -> String {
    format!("{value:?}")
}

fn variant_rgba(color: GdkRgba) -> String {
    [color.red, color.green, color.blue, color.alpha]
        .map(variant_double)
        .join(", ")
}

fn variant_custom_colors(colors: &[GdkRgba]) -> String {
    if colors.is_empty() {
        return "@a(dddd) []".to_owned();
    }
    let tuples: Vec<_> = colors
        .iter()
        .map(|color| format!("({})", variant_rgba(*color)))
        .collect();
    format!("[{}]", tuples.join(", "))
}

/// The schema default is (false, 1.0, 1.0, 1.0, 1.0).
fn variant_selected_color(color: Option<GdkRgba>) -> String {
    match color {
        Some(color) => format!("(true, {})", variant_rgba(color)),
        None => format!(
            "(false, {})",
            variant_rgba(GdkRgba::new(1.0, 1.0, 1.0, 1.0))
        ),
    }
}

/// Splits GVariant text into its parenthesized tuples' comma-separated fields.
fn variant_tuples(text: &str) -> Vec<Vec<String>> {
    let mut tuples = Vec::new();
    let mut current: Option<String> = None;
    for character in text.chars() {
        match (character, current.as_mut()) {
            ('(', _) => current = Some(String::new()),
            (')', Some(_)) => {
                let fields = current.take().unwrap_or_default();
                tuples.push(fields.split(',').map(|f| f.trim().to_owned()).collect());
            }
            (_, Some(fields)) => fields.push(character),
            _ => {}
        }
    }
    tuples
}

fn variant_color(fields: &[String]) -> Option<GdkRgba> {
    let numbers: Vec<f64> = fields
        .iter()
        .map(|field| field.parse::<f64>().ok())
        .collect::<Option<_>>()?;
    let [red, green, blue, alpha] = numbers.as_slice() else {
        return None;
    };
    clamped(GdkRgba::new(*red, *green, *blue, *alpha)).ok()
}

fn settings_group_lines(text: &str) -> Vec<(String, String)> {
    let mut inside = false;
    let mut entries = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(group) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = group == COLOR_SETTINGS_GROUP;
        } else if let (true, Some((key, value))) = (inside, line.split_once('=')) {
            entries.push((key.trim().to_owned(), value.trim().to_owned()));
        }
    }
    entries
}

fn parse_color_settings(text: &str) -> ColorChooserSettingsValues {
    let mut values = ColorChooserSettingsValues::default();
    for (key, value) in settings_group_lines(text) {
        if key == CUSTOM_COLORS_KEY {
            values.custom_colors = variant_tuples(&value)
                .iter()
                .filter_map(|fields| variant_color(fields))
                .collect();
        } else if key == SELECTED_COLOR_KEY {
            values.selected_color = variant_tuples(&value).first().and_then(|fields| {
                let (flag, color) = fields.split_first()?;
                (flag == "true").then(|| variant_color(color)).flatten()
            });
        }
    }
    values
}

/// Rewrites only the two color keys of the color-chooser group, keeping every other line.
fn write_color_settings(existing: &str, values: &ColorChooserSettingsValues) -> String {
    let entries = [
        (
            CUSTOM_COLORS_KEY,
            variant_custom_colors(&values.custom_colors),
        ),
        (
            SELECTED_COLOR_KEY,
            variant_selected_color(values.selected_color),
        ),
    ];
    let mut output = Vec::new();
    let mut inside = false;
    let mut found = false;
    for line in existing.lines() {
        let trimmed = line.trim();
        if let Some(group) = trimmed.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            inside = group == COLOR_SETTINGS_GROUP;
            output.push(line.to_owned());
            if inside {
                found = true;
                output.extend(entries.iter().map(|(key, value)| format!("{key}={value}")));
            }
            continue;
        }
        let ours = trimmed
            .split_once('=')
            .is_some_and(|(key, _)| entries.iter().any(|(name, _)| *name == key.trim()));
        if !(inside && ours) {
            output.push(line.to_owned());
        }
    }
    if !found {
        if output.last().is_some_and(|line| !line.trim().is_empty()) {
            output.push(String::new());
        }
        output.push(format!("[{COLOR_SETTINGS_GROUP}]"));
        output.extend(entries.iter().map(|(key, value)| format!("{key}={value}")));
    }
    let mut text = output.join("\n");
    text.push('\n');
    text
}

pub const CHOOSER_SWATCH_SIZE: u32 = 48;
const SWATCH_MENU_MARGIN: i16 = 10;
const SWATCH_CUSTOMIZE_LABEL: &str = "_Customize";
const PLUS_ARM_FRACTION: f64 = 0.25;
const CHECK_MARK_POINTS: [[f64; 2]; 3] = [[0.3, 0.5], [0.45, 0.65], [0.7, 0.35]];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorSwatchIcon {
    None,
    Add,
}

struct SwatchState {
    color: Option<GdkRgba>,
    icon: ColorSwatchIcon,
    use_alpha: bool,
    selectable: bool,
    has_menu: bool,
    can_drop: bool,
    menu_always: bool,
    menu_label: String,
}

struct SwatchInner {
    image: Image,
    width: u32,
    height: u32,
    state: RefCell<SwatchState>,
    controller: RefCell<Option<EventController>>,
    long_press: RefCell<Option<crate::gesture::GestureLongPress>>,
    popover: RefCell<Option<crate::popover::Popover>>,
    activated: Signal<()>,
    customized: Signal<()>,
    selected: Signal<()>,
    color_changed: Signal<GdkRgba>,
    dropped: Signal<GdkRgba>,
    last_error: RefCell<Option<ColorChooserError>>,
}

impl Drop for SwatchInner {
    fn drop(&mut self) {
        if let Some(controller) = self.controller.get_mut().take() {
            let _ = controller.detach();
        }
    }
}

/// GtkColorSwatch: a focusable raster patch with GTK's primary action, double-click and
/// Enter activation, a Customize popover, a selected badge and color drag-and-drop.
#[derive(Clone)]
pub struct ColorSwatch(Rc<SwatchInner>);

#[derive(Clone)]
struct WeakColorSwatch(Weak<SwatchInner>);

impl WeakColorSwatch {
    fn upgrade(&self) -> Option<ColorSwatch> {
        self.0.upgrade().map(ColorSwatch)
    }
}

impl WidgetObject for ColorSwatch {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl ColorSwatch {
    pub fn new(width: u32, height: u32) -> Result<Self, ColorChooserError> {
        let image = Image::new_from_surface(blank_surface(width, height)?, RgbProfile::Srgb);
        image
            .widget()
            .set_constructed_type("GtkColorSwatch", "colorswatch");
        image.widget().set_can_focus(true)?;
        let swatch = Self(Rc::new(SwatchInner {
            image,
            width,
            height,
            state: RefCell::new(SwatchState {
                color: None,
                icon: ColorSwatchIcon::None,
                use_alpha: true,
                selectable: true,
                has_menu: true,
                can_drop: false,
                menu_always: false,
                menu_label: SWATCH_CUSTOMIZE_LABEL.to_owned(),
            }),
            controller: RefCell::new(None),
            long_press: RefCell::new(None),
            popover: RefCell::new(None),
            activated: Signal::new(),
            customized: Signal::new(),
            selected: Signal::new(),
            color_changed: Signal::new(),
            dropped: Signal::new(),
            last_error: RefCell::new(None),
        }));
        let controller =
            EventController::with_class(&swatch.widget(), Rc::new(SwatchInput(swatch.downgrade())))
                .map_err(source)?;
        controller
            .set_propagation_phase(PropagationPhase::Target)
            .map_err(source)?;
        swatch.0.controller.replace(Some(controller));
        let long_press = crate::gesture::GestureLongPress::new(&swatch.widget()).map_err(source)?;
        let weak = swatch.downgrade();
        long_press.connect_long_pressed(move |_| {
            if let Some(swatch) = weak.upgrade() {
                let result = swatch.hold();
                swatch.record(result);
            }
        });
        swatch.0.long_press.replace(Some(long_press));
        let weak = swatch.downgrade();
        let dropped = move |rgba| {
            if let Some(swatch) = weak.upgrade() {
                swatch.receive_drop(rgba);
            }
        };
        connect_color_drop(&swatch.widget(), Rc::new(dropped))?;
        swatch.render()?;
        visible(&swatch)?;
        Ok(swatch)
    }

    fn downgrade(&self) -> WeakColorSwatch {
        WeakColorSwatch(Rc::downgrade(&self.0))
    }

    fn record(&self, result: Result<(), ColorChooserError>) {
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.0.image.widget()
    }

    pub fn image(&self) -> Image {
        self.0.image.clone()
    }

    pub fn rgba(&self) -> Option<GdkRgba> {
        self.0.state.borrow().color
    }

    /// The first color makes the swatch a drag source, as gtk_color_swatch_set_rgba does.
    pub fn set_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        let rgba = clamped(rgba)?;
        let first = self.0.state.borrow_mut().color.replace(rgba).is_none();
        if first {
            let weak = self.downgrade();
            let color: ColorSourceFn = Rc::new(move || weak.upgrade().and_then(|s| s.rgba()));
            let weak = self.downgrade();
            let record: ErrorSinkFn = Rc::new(move |error| {
                if let Some(swatch) = weak.upgrade() {
                    swatch.0.last_error.replace(Some(error));
                }
            });
            install_color_drag_source(&self.widget(), color, record)?;
        }
        self.render()?;
        self.0.color_changed.emit(&rgba);
        Ok(())
    }

    pub fn icon(&self) -> ColorSwatchIcon {
        self.0.state.borrow().icon
    }

    pub fn set_icon(&self, icon: ColorSwatchIcon) -> Result<(), ColorChooserError> {
        self.0.state.borrow_mut().icon = icon;
        self.render()
    }

    pub fn use_alpha(&self) -> bool {
        self.0.state.borrow().use_alpha
    }

    pub fn set_use_alpha(&self, use_alpha: bool) -> Result<(), ColorChooserError> {
        self.0.state.borrow_mut().use_alpha = use_alpha;
        self.render()
    }

    pub fn selectable(&self) -> bool {
        self.0.state.borrow().selectable
    }

    pub fn set_selectable(&self, selectable: bool) {
        self.0.state.borrow_mut().selectable = selectable;
    }

    pub fn has_menu(&self) -> bool {
        self.0.state.borrow().has_menu
    }

    pub fn set_has_menu(&self, has_menu: bool) {
        self.0.state.borrow_mut().has_menu = has_menu;
    }

    /// Offers the secondary-press and long-press menu even when has-menu is unset.
    pub fn set_menu_always(&self, menu_always: bool) {
        self.0.state.borrow_mut().menu_always = menu_always;
    }

    fn offers_menu(&self) -> bool {
        let state = self.0.state.borrow();
        state.color.is_some() && (state.has_menu || state.menu_always)
    }

    pub fn set_menu_label(&self, label: &str) {
        self.0.state.borrow_mut().menu_label = label.to_owned();
        self.0.popover.take();
    }

    pub fn can_drop(&self) -> bool {
        self.0.state.borrow().can_drop
    }

    /// gtk_color_swatch_set_can_drop: installs or removes the application/x-color drop site.
    pub fn set_can_drop(&self, can_drop: bool) -> Result<(), ColorChooserError> {
        let previous = std::mem::replace(&mut self.0.state.borrow_mut().can_drop, can_drop);
        if previous == can_drop {
            return Ok(());
        }
        set_color_drop_site(&self.widget(), can_drop)
    }

    pub fn is_selected(&self) -> bool {
        self.widget()
            .get_state_flags()
            .contains(crate::widget::WidgetStateFlags::SELECTED)
    }

    /// Sets or clears the SELECTED state flag; becoming selected emits the selected signal.
    pub fn set_selected(&self, selected: bool) -> Result<(), ColorChooserError> {
        let flag = crate::widget::WidgetStateFlags::SELECTED;
        let was = self.is_selected();
        if selected {
            self.widget().set_state_flags(flag, false)?;
        } else {
            self.widget().unset_state_flags(flag)?;
        }
        self.render()?;
        if selected && !was {
            self.0.selected.emit(&());
        }
        Ok(())
    }

    fn receive_drop(&self, rgba: GdkRgba) {
        if !self.can_drop() {
            return;
        }
        let result = self.set_rgba(rgba);
        self.record(result);
        self.0.dropped.emit(&rgba);
    }

    pub fn activate(&self) {
        self.0.activated.emit(&());
    }

    pub fn customize(&self) {
        self.0.customized.emit(&());
    }

    /// swatch_primary_action: menu-less swatches activate, unselected selectable ones select.
    pub fn primary_action(&self) -> Result<bool, ColorChooserError> {
        let (has_menu, selectable) = {
            let state = self.0.state.borrow();
            (state.has_menu, state.selectable)
        };
        if !has_menu {
            self.activate();
            Ok(true)
        } else if selectable && !self.is_selected() {
            self.set_selected(true)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn hold(&self) -> Result<(), ColorChooserError> {
        if self.offers_menu() {
            self.popup_menu()?;
        }
        Ok(())
    }

    /// do_popup: a popover with one Customize item that emits customize.
    pub fn popup_menu(&self) -> Result<crate::popover::Popover, ColorChooserError> {
        let existing = self.0.popover.borrow().clone();
        let popover = match existing {
            Some(popover) => popover,
            None => {
                let popover = self.build_menu()?;
                self.0.popover.replace(Some(popover.clone()));
                popover
            }
        };
        popover.popup().map_err(source)?;
        Ok(popover)
    }

    fn build_menu(&self) -> Result<crate::popover::Popover, ColorChooserError> {
        use crate::model_button::{ModelButton, ModelButtonValue};
        let popover = crate::popover::Popover::new(Some(&self.widget())).map_err(source)?;
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        margins(&body.widget(), SWATCH_MENU_MARGIN)?;
        let item = ModelButton::new().map_err(source)?;
        let label = self.0.state.borrow().menu_label.clone();
        item.set_property("text", ModelButtonValue::Text(Some(label)))
            .map_err(source)?;
        let weak = self.downgrade();
        let popover_weak = popover.downgrade();
        item.button().connect_clicked(move |_| {
            let Some(swatch) = weak.upgrade() else {
                return;
            };
            if let Some(popover) = popover_weak.upgrade() {
                swatch.record(popover.popdown().map_err(source));
            }
            swatch.customize();
        })?;
        body.pack_start(OwnedWidget::new(item), false, true, 0)
            .map_err(source)?;
        body.show_all_children()?;
        visible(&body)?;
        popover
            .set_child(Some(&OwnedWidget::new(body)))
            .map_err(source)?;
        Ok(popover)
    }

    fn render(&self) -> Result<(), ColorChooserError> {
        let (color, icon, use_alpha) = {
            let state = self.0.state.borrow();
            (state.color, state.icon, state.use_alpha)
        };
        let selected = self.is_selected();
        let (width, height) = (self.0.width, self.0.height);
        let mut surface = blank_surface(width, height)?;
        let size = [f64::from(width), f64::from(height)];
        let arm = size[0].min(size[1]) * PLUS_ARM_FRACTION;
        let center = [size[0] / 2.0, size[1] / 2.0];
        let check = CHECK_MARK_POINTS.map(|[x, y]| [x * size[0], y * size[1]]);
        for y in 0..height {
            for x in 0..width {
                let point = [f64::from(x) + HALF, f64::from(y) + HALF];
                let base = match color {
                    Some(rgba) => {
                        let alpha = if use_alpha { rgba.alpha } else { 1.0 };
                        over_checker(rgb_of(rgba), alpha, x, y)
                    }
                    None => [SWATCH_EMPTY_GRAY; 3],
                };
                let mark = match color {
                    Some(rgba) => contrast(rgb_of(rgba)),
                    None => [SWATCH_ICON_GRAY; 3],
                };
                let on_plus = icon == ColorSwatchIcon::Add
                    && ((point[0] - center[0]).abs() <= MARK_HALF_WIDTH
                        && (point[1] - center[1]).abs() <= arm
                        || (point[1] - center[1]).abs() <= MARK_HALF_WIDTH
                            && (point[0] - center[0]).abs() <= arm);
                let on_check = selected
                    && color.is_some()
                    && check
                        .windows(2)
                        .any(|pair| segment_distance(point, pair[0], pair[1]) <= MARK_HALF_WIDTH);
                let rgb = if on_plus || on_check { mark } else { base };
                surface.set_pixel(x, y, opaque_pixel(rgb)).map_err(source)?;
            }
        }
        show_surface(&self.0.image, surface)
    }

    fn key_press(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        if is_activate_key(event) {
            let activates = {
                let state = self.0.state.borrow();
                state.color.is_some() && state.selectable
            } && self.is_selected();
            if activates {
                self.activate();
            } else {
                self.primary_action()?;
            }
            return Ok(true);
        }
        if is_popup_menu_key(event) {
            self.popup_menu()?;
            return Ok(true);
        }
        Ok(false)
    }

    /// tap_action: primary single press runs the primary action, repeated presses activate,
    /// a secondary press opens the menu of a colored swatch.
    fn button_press(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        let button = event.get_button();
        let presses = event.get_click_count().unwrap_or(1);
        if event.get_event_type() == GdkEventType::ButtonPress {
            self.widget().grab_focus()?;
        }
        match button {
            Some(crate::gdk_event::GDK_BUTTON_PRIMARY) if presses == 1 => {
                self.primary_action()?;
                Ok(true)
            }
            Some(crate::gdk_event::GDK_BUTTON_PRIMARY) => {
                self.activate();
                Ok(true)
            }
            Some(crate::gdk_event::GDK_BUTTON_SECONDARY) if presses == 1 => {
                if self.offers_menu() {
                    self.popup_menu()?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    pub fn connect_activate(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_customize(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.customized.connect(callback)
    }

    pub fn connect_selected(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.selected.connect(callback)
    }

    /// Every stored color, programmatic or dropped (GTK notify::rgba).
    pub fn connect_rgba_changed(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.color_changed.connect(callback)
    }

    pub fn connect_dropped(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.dropped.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
            || self.0.customized.disconnect(handler)
            || self.0.selected.disconnect(handler)
            || self.0.color_changed.disconnect(handler)
            || self.0.dropped.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        self.0.last_error.borrow_mut().take()
    }
}

struct SwatchInput(WeakColorSwatch);

impl EventControllerClass for SwatchInput {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        let Some(swatch) = self.0.upgrade() else {
            return Ok(false);
        };
        let result = match event.get_event_type() {
            GdkEventType::KeyPress => swatch.key_press(event),
            GdkEventType::ButtonPress | GdkEventType::DoubleButtonPress => {
                swatch.button_press(event)
            }
            _ => Ok(false),
        };
        result.map_err(|error| {
            swatch.0.last_error.replace(Some(error));
            ControllerError::InvalidEvent
        })
    }
}

pub const COLOR_PLANE_SIZE: u32 = 300;
pub const COLOR_SCALE_THICKNESS: u32 = 24;
const COLOR_AREA_STEP: f64 = 0.01;
const COLOR_AREA_ALT_STEP: f64 = 0.1;
const COLOR_AREA_PAGE: f64 = 0.1;
const EDITOR_SPACING: u32 = 12;
const EDITOR_SWATCH_SIZE: u32 = 48;
const EDITOR_ENTRY_WIDTH: i32 = 8;
const EDITOR_POPUP_GAP: i64 = 6;
const EDITOR_POPUP_SPACING: i16 = 6;
const EDITOR_POPUP_MARGIN: i16 = 12;
const EDITOR_SPIN_CLIMB: f64 = 1.0;
const EDITOR_SPIN_STEP: f64 = 1.0;
const EDITOR_SPIN_PAGE: f64 = 10.0;

/// The three GtkColorEditor input surfaces: saturation/value plane, hue and alpha scales.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorAreaKind {
    Plane,
    Hue,
    Alpha,
}

struct ColorAreaInner {
    kind: ColorAreaKind,
    image: Image,
    width: u32,
    height: u32,
    hsv: Cell<HsvColor>,
    alpha: Cell<f64>,
    dragging: Cell<bool>,
    controller: RefCell<Option<EventController>>,
    long_press: RefCell<Option<crate::gesture::GestureLongPress>>,
    moved: Signal<(HsvColor, f64)>,
    popup: Signal<()>,
    last_error: RefCell<Option<ColorChooserError>>,
}

impl Drop for ColorAreaInner {
    fn drop(&mut self) {
        if let Some(controller) = self.controller.get_mut().take() {
            let _ = controller.detach();
        }
    }
}

/// GtkColorPlane / GtkColorScale: a raster area whose pointer, keys and long press propose
/// new HSV/alpha values to the owning editor, which stores them and repaints every area.
#[derive(Clone)]
pub struct ColorArea(Rc<ColorAreaInner>);

#[derive(Clone)]
struct WeakColorArea(Weak<ColorAreaInner>);

impl WeakColorArea {
    fn upgrade(&self) -> Option<ColorArea> {
        self.0.upgrade().map(ColorArea)
    }
}

impl WidgetObject for ColorArea {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl ColorArea {
    fn new(kind: ColorAreaKind) -> Result<Self, ColorChooserError> {
        let (width, height, name) = match kind {
            ColorAreaKind::Plane => (COLOR_PLANE_SIZE, COLOR_PLANE_SIZE, "GtkColorPlane"),
            ColorAreaKind::Hue => (COLOR_SCALE_THICKNESS, COLOR_PLANE_SIZE, "GtkColorScale"),
            ColorAreaKind::Alpha => (COLOR_PLANE_SIZE, COLOR_SCALE_THICKNESS, "GtkColorScale"),
        };
        let image = Image::new_from_surface(blank_surface(width, height)?, RgbProfile::Srgb);
        image.widget().set_constructed_type(name, "widget");
        image.widget().set_can_focus(true)?;
        let area = Self(Rc::new(ColorAreaInner {
            kind,
            image,
            width,
            height,
            hsv: Cell::new(HsvColor {
                hue: 0.0,
                saturation: 0.0,
                value: 0.0,
            }),
            alpha: Cell::new(1.0),
            dragging: Cell::new(false),
            controller: RefCell::new(None),
            long_press: RefCell::new(None),
            moved: Signal::new(),
            popup: Signal::new(),
            last_error: RefCell::new(None),
        }));
        let controller = EventController::with_class(
            &area.widget(),
            Rc::new(ColorAreaInput(WeakColorArea(Rc::downgrade(&area.0)))),
        )
        .map_err(source)?;
        controller
            .set_propagation_phase(PropagationPhase::Target)
            .map_err(source)?;
        area.0.controller.replace(Some(controller));
        let long_press = crate::gesture::GestureLongPress::new(&area.widget()).map_err(source)?;
        let weak = WeakColorArea(Rc::downgrade(&area.0));
        long_press.connect_long_pressed(move |_| {
            if let Some(area) = weak.upgrade() {
                area.0.dragging.set(false);
                area.0.popup.emit(&());
            }
        });
        area.0.long_press.replace(Some(long_press));
        area.render()?;
        visible(&area)?;
        Ok(area)
    }

    pub fn kind(&self) -> ColorAreaKind {
        self.0.kind
    }

    pub fn widget(&self) -> WidgetState {
        self.0.image.widget()
    }

    pub fn image(&self) -> Image {
        self.0.image.clone()
    }

    fn set_values(&self, hsv: HsvColor, alpha: f64) -> Result<(), ColorChooserError> {
        self.0.hsv.set(hsv);
        self.0.alpha.set(alpha);
        self.render()
    }

    fn propose(&self, hsv: HsvColor, alpha: f64) {
        self.0.moved.emit(&(hsv, alpha));
    }

    // Maps an area point to values: the plane is saturation by inverted value, the hue scale
    // runs bottom to top and the alpha scale left to right.
    fn point_values(&self, point: [f64; 2]) -> (HsvColor, f64) {
        let mut hsv = self.0.hsv.get();
        let mut alpha = self.0.alpha.get();
        let span = |extent: u32| f64::from(extent.saturating_sub(1).max(1));
        let x = (point[0] / span(self.0.width)).clamp(0.0, 1.0);
        let y = (point[1] / span(self.0.height)).clamp(0.0, 1.0);
        match self.0.kind {
            ColorAreaKind::Plane => {
                hsv.saturation = x;
                hsv.value = 1.0 - y;
            }
            ColorAreaKind::Hue => hsv.hue = 1.0 - y,
            ColorAreaKind::Alpha => alpha = x,
        }
        (hsv, alpha)
    }

    fn pointer(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        let Some(point) = event.get_coords() else {
            return Ok(false);
        };
        let primary = event.get_button() == Some(crate::gdk_event::GDK_BUTTON_PRIMARY);
        match event.get_event_type() {
            GdkEventType::ButtonPress if primary => {
                self.widget().grab_focus()?;
                self.0.dragging.set(true);
            }
            GdkEventType::MotionNotify if self.0.dragging.get() => {}
            GdkEventType::ButtonRelease if primary && self.0.dragging.get() => {
                self.0.dragging.set(false);
            }
            _ => return Ok(false),
        }
        let (hsv, alpha) = self.point_values([point.x, point.y]);
        self.propose(hsv, alpha);
        Ok(true)
    }

    /// plane_key_press steps saturation/value by 0.01 (0.1 with Alt); scales follow GtkRange
    /// arrow, page and Home/End steps.
    fn key_press(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        if is_popup_menu_key(event) {
            self.0.popup.emit(&());
            return Ok(true);
        }
        let Some(name) = key_name(event) else {
            return Ok(false);
        };
        let alt = event_modifiers(event) & crate::accelerator::ACCEL_ALT != 0;
        let step = if alt {
            COLOR_AREA_ALT_STEP
        } else {
            COLOR_AREA_STEP
        };
        let mut hsv = self.0.hsv.get();
        let mut alpha = self.0.alpha.get();
        let name = name.trim_start_matches("KP_");
        if self.0.kind == ColorAreaKind::Plane {
            match name {
                "Up" => hsv.value = (hsv.value + step).min(1.0),
                "Down" => hsv.value = (hsv.value - step).max(0.0),
                "Left" => hsv.saturation = (hsv.saturation - step).max(0.0),
                "Right" => hsv.saturation = (hsv.saturation + step).min(1.0),
                _ => return Ok(false),
            }
        } else {
            let current = if self.0.kind == ColorAreaKind::Hue {
                hsv.hue
            } else {
                alpha
            };
            let next = match name {
                "Up" | "Right" => current + COLOR_AREA_STEP,
                "Down" | "Left" => current - COLOR_AREA_STEP,
                "Page_Up" | "Prior" => current + COLOR_AREA_PAGE,
                "Page_Down" | "Next" => current - COLOR_AREA_PAGE,
                "Home" => 0.0,
                "End" => 1.0,
                _ => return Ok(false),
            }
            .clamp(0.0, 1.0);
            if self.0.kind == ColorAreaKind::Hue {
                hsv.hue = next;
            } else {
                alpha = next;
            }
        }
        self.propose(hsv, alpha);
        Ok(true)
    }

    fn render(&self) -> Result<(), ColorChooserError> {
        let (width, height) = (self.0.width, self.0.height);
        let hsv = self.0.hsv.get();
        let alpha = self.0.alpha.get();
        let current = hsv_to_rgb(hsv)?;
        let marker = contrast(current);
        let span = |extent: u32| f64::from(extent.saturating_sub(1).max(1));
        let marker_x = match self.0.kind {
            ColorAreaKind::Plane => Some(hsv.saturation * span(width)),
            ColorAreaKind::Alpha => Some(alpha * span(width)),
            ColorAreaKind::Hue => None,
        };
        let marker_y = match self.0.kind {
            ColorAreaKind::Plane => Some((1.0 - hsv.value) * span(height)),
            ColorAreaKind::Hue => Some((1.0 - hsv.hue) * span(height)),
            ColorAreaKind::Alpha => None,
        };
        let mut surface = blank_surface(width, height)?;
        for y in 0..height {
            for x in 0..width {
                let fx = f64::from(x) / span(width);
                let fy = f64::from(y) / span(height);
                let base = match self.0.kind {
                    ColorAreaKind::Plane => hsv_to_rgb(HsvColor {
                        hue: hsv.hue,
                        saturation: fx,
                        value: 1.0 - fy,
                    })?,
                    ColorAreaKind::Hue => hsv_to_rgb(HsvColor {
                        hue: 1.0 - fy,
                        saturation: 1.0,
                        value: 1.0,
                    })?,
                    ColorAreaKind::Alpha => over_checker(current, fx, x, y),
                };
                let near = |position: Option<f64>, coordinate: u32| {
                    position.is_some_and(|p| (f64::from(coordinate) - p).abs() <= MARK_HALF_WIDTH)
                };
                let rgb = if near(marker_x, x) || near(marker_y, y) {
                    marker
                } else {
                    base
                };
                surface.set_pixel(x, y, opaque_pixel(rgb)).map_err(source)?;
            }
        }
        show_surface(&self.0.image, surface)
    }
}

struct ColorAreaInput(WeakColorArea);

impl EventControllerClass for ColorAreaInput {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        let Some(area) = self.0.upgrade() else {
            return Ok(false);
        };
        let result = match event.get_event_type() {
            GdkEventType::KeyPress => area.key_press(event),
            GdkEventType::GrabBroken => {
                area.0.dragging.set(false);
                Ok(true)
            }
            _ => area.pointer(event),
        };
        result.map_err(|error| {
            area.0.last_error.replace(Some(error));
            ControllerError::InvalidEvent
        })
    }

    fn reset(&self, _controller: &EventController) -> Result<(), ControllerError> {
        if let Some(area) = self.0.upgrade() {
            area.0.dragging.set(false);
        }
        Ok(())
    }
}

struct EditorPopup {
    body: WidgetBox,
    focus: SpinButton,
    area: ColorArea,
}

struct EditorInner {
    overlay: crate::overlay::Overlay,
    grid: Grid,
    swatch: ColorSwatch,
    entry: Entry,
    plane: ColorArea,
    hue: ColorArea,
    alpha_area: ColorArea,
    spins: [SpinButton; 4],
    popups: [EditorPopup; 3],
    hsv: Cell<HsvColor>,
    alpha: Cell<f64>,
    use_alpha: Cell<bool>,
    syncing: Cell<bool>,
    text_changed: Cell<bool>,
    current_popup: Cell<Option<usize>>,
    changed: Signal<GdkRgba>,
    last_error: RefCell<Option<ColorChooserError>>,
}

const SPIN_SATURATION: usize = 0;
const SPIN_VALUE: usize = 1;
const SPIN_HUE: usize = 2;
const SPIN_ALPHA: usize = 3;
const POPUP_PLANE: usize = 0;
const POPUP_HUE: usize = 1;

/// GtkColorEditor: swatch and hex entry above the hue scale and saturation/value plane, the
/// alpha scale below; S/V, H and A spin popups float in an overlay next to their area.
#[derive(Clone)]
pub struct ColorEditor(Rc<EditorInner>);

#[derive(Clone)]
struct WeakColorEditor(Weak<EditorInner>);

impl WeakColorEditor {
    fn upgrade(&self) -> Option<ColorEditor> {
        self.0.upgrade().map(ColorEditor)
    }
}

impl WidgetObject for ColorEditor {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.overlay.show_all_children()
    }
}

fn editor_spin(upper: f64) -> Result<SpinButton, ColorChooserError> {
    let adjustment = Adjustment::new(0.0, 0.0, upper, EDITOR_SPIN_STEP, EDITOR_SPIN_PAGE, 0.0)
        .map_err(source)?;
    let spin = SpinButton::new(Some(adjustment), EDITOR_SPIN_CLIMB, 0).map_err(source)?;
    visible(&spin)?;
    Ok(spin)
}

fn editor_popup(
    labels: &[(&str, &SpinButton)],
    area: &ColorArea,
) -> Result<EditorPopup, ColorChooserError> {
    let body = WidgetBox::new(BoxOrientation::Horizontal, EDITOR_POPUP_SPACING);
    margins(&body.widget(), EDITOR_POPUP_MARGIN)?;
    body.widget().set_no_show_all(true)?;
    let style = body.widget().get_style_context().map_err(source)?;
    style.add_class("popover").map_err(source)?;
    for (text, spin) in labels {
        let label = Label::new(*text);
        visible(&label)?;
        body.pack_start(OwnedWidget::new(label), false, true, 0)
            .map_err(source)?;
        body.pack_start(OwnedWidget::new((*spin).clone()), false, true, 0)
            .map_err(source)?;
    }
    let focus = labels
        .first()
        .map(|(_, spin)| (*spin).clone())
        .ok_or(ColorChooserError::InvalidProperty)?;
    Ok(EditorPopup {
        body,
        focus,
        area: area.clone(),
    })
}

impl ColorEditor {
    pub fn new() -> Result<Self, ColorChooserError> {
        let plane = ColorArea::new(ColorAreaKind::Plane)?;
        let hue = ColorArea::new(ColorAreaKind::Hue)?;
        let alpha_area = ColorArea::new(ColorAreaKind::Alpha)?;
        let swatch = ColorSwatch::new(EDITOR_SWATCH_SIZE, EDITOR_SWATCH_SIZE)?;
        swatch.widget().set_name(Some("editor-color-sample"))?;
        swatch.set_selectable(false);
        swatch.set_has_menu(false);
        swatch.widget().set_can_focus(false)?;
        let entry = Entry::new("").map_err(source)?;
        entry.set_width_chars(EDITOR_ENTRY_WIDTH);
        visible(&entry)?;
        let spins = [
            editor_spin(PERCENT_SCALE)?,
            editor_spin(PERCENT_SCALE)?,
            editor_spin(DEGREE_SCALE)?,
            editor_spin(PERCENT_SCALE)?,
        ];
        let popups = [
            editor_popup(
                &[("S", &spins[SPIN_SATURATION]), ("V", &spins[SPIN_VALUE])],
                &plane,
            )?,
            editor_popup(&[("H", &spins[SPIN_HUE])], &hue)?,
            editor_popup(&[("A", &spins[SPIN_ALPHA])], &alpha_area)?,
        ];
        let grid = Grid::new();
        grid.set_row_spacing(EDITOR_SPACING).map_err(source)?;
        grid.set_column_spacing(EDITOR_SPACING).map_err(source)?;
        attach(&grid, OwnedWidget::new(swatch.clone()), [0, 0, 1, 1])?;
        attach(&grid, OwnedWidget::new(entry.clone()), [1, 0, 1, 1])?;
        attach(&grid, OwnedWidget::new(hue.clone()), [0, 1, 1, 1])?;
        attach(&grid, OwnedWidget::new(plane.clone()), [1, 1, 1, 1])?;
        attach(&grid, OwnedWidget::new(alpha_area.clone()), [1, 2, 1, 1])?;
        visible(&grid)?;
        let overlay = crate::overlay::Overlay::new();
        overlay
            .widget()
            .set_constructed_type("GtkColorEditor", "box");
        overlay
            .add(&OwnedWidget::new(grid.clone()))
            .map_err(source)?;
        for popup in &popups {
            overlay
                .add_overlay(&OwnedWidget::new(popup.body.clone()))
                .map_err(source)?;
        }
        let editor = Self(Rc::new(EditorInner {
            overlay,
            grid,
            swatch,
            entry,
            plane,
            hue,
            alpha_area,
            spins,
            popups,
            hsv: Cell::new(HsvColor {
                hue: 0.0,
                saturation: 0.0,
                value: 0.0,
            }),
            alpha: Cell::new(1.0),
            use_alpha: Cell::new(true),
            syncing: Cell::new(false),
            text_changed: Cell::new(false),
            current_popup: Cell::new(None),
            changed: Signal::new(),
            last_error: RefCell::new(None),
        }));
        editor.connect_parts()?;
        editor.synchronize()?;
        Ok(editor)
    }

    fn downgrade(&self) -> WeakColorEditor {
        WeakColorEditor(Rc::downgrade(&self.0))
    }

    fn record(&self, result: Result<(), ColorChooserError>) {
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    fn connect_parts(&self) -> Result<(), ColorChooserError> {
        for (index, area) in [&self.0.plane, &self.0.hue, &self.0.alpha_area]
            .into_iter()
            .enumerate()
        {
            let weak = self.downgrade();
            area.0.moved.connect(move |(hsv, alpha)| {
                if let Some(editor) = weak.upgrade() {
                    let result = editor.set_hsva(*hsv, *alpha);
                    editor.record(result);
                }
            });
            let weak = self.downgrade();
            area.0.popup.connect(move |_| {
                if let Some(editor) = weak.upgrade() {
                    let result = editor.popup_edit(index);
                    editor.record(result);
                }
            });
        }
        for (index, spin) in self.0.spins.iter().enumerate() {
            let weak = self.downgrade();
            spin.connect_value_changed(move |_| {
                let Some(editor) = weak.upgrade() else {
                    return;
                };
                if editor.0.syncing.get() {
                    return;
                }
                let result = editor.spin_changed(index);
                editor.record(result);
            });
            let weak = self.downgrade();
            spin.widget().connect_specific_event(
                crate::widget::WidgetEventKind::KeyPress,
                move |event| {
                    let escape = key_name(&event.event).as_deref() == Some("Escape");
                    if let (true, Some(editor)) = (escape, weak.upgrade()) {
                        let result = editor.dismiss_popup();
                        editor.record(result);
                    }
                    escape
                },
            )?;
        }
        let weak = self.downgrade();
        self.0.entry.connect_activate(move |_| {
            if let Some(editor) = weak.upgrade() {
                let result = editor.entry_apply();
                editor.record(result);
            }
        });
        let weak = self.downgrade();
        self.0.entry.widget().connect_specific_event(
            crate::widget::WidgetEventKind::FocusOut,
            move |_| {
                if let Some(editor) = weak.upgrade() {
                    let result = editor.entry_apply();
                    editor.record(result);
                }
                false
            },
        )?;
        let weak = self.downgrade();
        self.0.entry.editable().connect_text_changed(move |_| {
            if let Some(editor) = weak.upgrade() {
                if !editor.0.syncing.get() {
                    editor.0.text_changed.set(true);
                }
            }
        });
        let weak = self.downgrade();
        self.0.overlay.connect_get_child_position(move |query| {
            let Some(editor) = weak.upgrade() else {
                return Ok(None);
            };
            editor.popup_position(query)
        });
        let weak = self.downgrade();
        self.widget().connect_mapping_changed(move |change| {
            if let (false, Some(editor)) = (change.current, weak.upgrade()) {
                let result = editor.dismiss_popup();
                editor.record(result);
            }
        })?;
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.overlay.widget()
    }

    pub fn grid(&self) -> Grid {
        self.0.grid.clone()
    }

    pub fn swatch(&self) -> ColorSwatch {
        self.0.swatch.clone()
    }

    pub fn entry(&self) -> Entry {
        self.0.entry.clone()
    }

    pub fn area(&self, kind: ColorAreaKind) -> ColorArea {
        match kind {
            ColorAreaKind::Plane => self.0.plane.clone(),
            ColorAreaKind::Hue => self.0.hue.clone(),
            ColorAreaKind::Alpha => self.0.alpha_area.clone(),
        }
    }

    /// The S, V, H and A spin buttons, in that order.
    pub fn spin_buttons(&self) -> [SpinButton; 4] {
        self.0.spins.clone()
    }

    pub fn get_rgba(&self) -> Result<GdkRgba, ColorChooserError> {
        let [red, green, blue] = hsv_to_rgb(self.0.hsv.get())?;
        Ok(GdkRgba::new(red, green, blue, self.0.alpha.get()))
    }

    pub fn set_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        let rgba = clamped(rgba)?;
        self.set_hsva(rgb_to_hsv(rgba)?, rgba.alpha)
    }

    pub fn hsv(&self) -> HsvColor {
        self.0.hsv.get()
    }

    pub fn get_use_alpha(&self) -> bool {
        self.0.use_alpha.get()
    }

    /// use-alpha shows the alpha scale and lets the sample swatch show translucency.
    pub fn set_use_alpha(&self, use_alpha: bool) -> Result<(), ColorChooserError> {
        self.0.use_alpha.set(use_alpha);
        self.0.alpha_area.widget().set_visible(use_alpha)?;
        self.0.swatch.set_use_alpha(use_alpha)
    }

    fn set_hsva(&self, hsv: HsvColor, alpha: f64) -> Result<(), ColorChooserError> {
        hsv_to_rgb(hsv)?;
        if !alpha.is_finite() {
            return Err(ColorChooserError::InvalidColor);
        }
        let unchanged = self.0.hsv.get() == hsv && self.0.alpha.get() == alpha;
        self.0.hsv.set(hsv);
        self.0.alpha.set(alpha.clamp(0.0, 1.0));
        if unchanged {
            return Ok(());
        }
        self.synchronize()?;
        let rgba = self.get_rgba()?;
        self.0.changed.emit(&rgba);
        Ok(())
    }

    // Pushes the stored color into the areas, spins, swatch and entry text.
    fn synchronize(&self) -> Result<(), ColorChooserError> {
        if self.0.syncing.replace(true) {
            return Ok(());
        }
        let result = self.synchronize_parts();
        self.0.syncing.set(false);
        result
    }

    fn synchronize_parts(&self) -> Result<(), ColorChooserError> {
        let hsv = self.0.hsv.get();
        let alpha = self.0.alpha.get();
        for area in [&self.0.plane, &self.0.hue, &self.0.alpha_area] {
            area.set_values(hsv, alpha)?;
        }
        let values = [
            hsv.saturation * PERCENT_SCALE,
            hsv.value * PERCENT_SCALE,
            hsv.hue * DEGREE_SCALE,
            alpha * PERCENT_SCALE,
        ];
        for (spin, value) in self.0.spins.iter().zip(values) {
            spin.set_value(value).map_err(source)?;
        }
        let rgba = self.get_rgba()?;
        self.0.swatch.set_rgba(rgba)?;
        self.0.entry.set_text(&hex_text(rgba)).map_err(source)?;
        self.0.text_changed.set(false);
        Ok(())
    }

    fn spin_changed(&self, index: usize) -> Result<(), ColorChooserError> {
        let mut hsv = self.0.hsv.get();
        let mut alpha = self.0.alpha.get();
        let value = self.0.spins[index].value();
        match index {
            SPIN_SATURATION => hsv.saturation = value / PERCENT_SCALE,
            SPIN_VALUE => hsv.value = value / PERCENT_SCALE,
            SPIN_HUE => hsv.hue = value / DEGREE_SCALE,
            _ => alpha = value / PERCENT_SCALE,
        }
        self.set_hsva(hsv, alpha)
    }

    /// entry_apply: a parsable changed text replaces the color, keeping the current alpha;
    /// the text is then rewritten from the stored color.
    fn entry_apply(&self) -> Result<(), ColorChooserError> {
        if !self.0.text_changed.get() {
            return Ok(());
        }
        let text = self.0.entry.get_text().map_err(source)?;
        if let Ok(mut rgba) = GdkRgba::parse(&text) {
            rgba.alpha = self.0.alpha.get();
            self.set_rgba(rgba)?;
        }
        self.0.text_changed.set(false);
        self.synchronize()
    }

    /// popup_edit: toggles the area's spin popup, dismissing any other and focusing its spin.
    pub fn popup_edit(&self, index: usize) -> Result<(), ColorChooserError> {
        let Some(popup) = self.0.popups.get(index) else {
            return Err(ColorChooserError::InvalidProperty);
        };
        if self.0.current_popup.get() == Some(index) {
            return self.dismiss_popup();
        }
        self.dismiss_popup()?;
        self.0.current_popup.set(Some(index));
        popup.body.show_all_children()?;
        popup.body.widget().set_visible(true)?;
        popup.focus.widget().grab_focus()?;
        self.widget().queue_resize()?;
        Ok(())
    }

    /// dismiss_current_popup: hides the popup and returns focus to its area.
    pub fn dismiss_popup(&self) -> Result<(), ColorChooserError> {
        let Some(index) = self.0.current_popup.take() else {
            return Ok(());
        };
        let popup = &self.0.popups[index];
        popup.body.widget().set_visible(false)?;
        if popup.area.widget().is_drawable() {
            popup.area.widget().grab_focus()?;
        }
        Ok(())
    }

    pub fn current_popup(&self) -> Option<ColorAreaKind> {
        self.0.current_popup.get().map(|index| match index {
            POPUP_PLANE => ColorAreaKind::Plane,
            POPUP_HUE => ColorAreaKind::Hue,
            _ => ColorAreaKind::Alpha,
        })
    }

    // get_child_position: S/V above the plane, H left of the hue marker, A above the alpha
    // marker, each six pixels away and clamped inside the overlay.
    fn popup_position(
        &self,
        query: &crate::overlay::OverlayPositionQuery,
    ) -> Result<Option<crate::geometry::PixelRect>, crate::overlay::OverlayError> {
        let Some(index) = self.0.current_popup.get() else {
            return Ok(None);
        };
        let popup = &self.0.popups[index];
        let Some(object) = query.object.upgrade() else {
            return Ok(None);
        };
        if !object
            .widget_state()
            .shares_state_with(&popup.body.widget())
        {
            return Ok(None);
        }
        let (_, natural) = popup
            .body
            .widget()
            .get_preferred_size()
            .map_err(invalid_position)?;
        let (width, height) = (i64::from(natural.width), i64::from(natural.height));
        let origin = popup
            .area
            .widget()
            .translate_coordinates(&self.widget(), 0, 0)
            .map_err(invalid_position)?
            .unwrap_or((0, 0));
        let (x, y) = (i64::from(origin.0), i64::from(origin.1));
        let hsv = self.0.hsv.get();
        let span = |extent: u32| i64::from(extent);
        let (x, y) = match index {
            POPUP_PLANE => (x, y - height - EDITOR_POPUP_GAP),
            POPUP_HUE => {
                let marker = ((1.0 - hsv.hue) * f64::from(COLOR_PLANE_SIZE)) as i64;
                (x - width - EDITOR_POPUP_GAP, y + marker - height / 2)
            }
            _ => {
                let marker = (self.0.alpha.get() * f64::from(COLOR_PLANE_SIZE)) as i64;
                (x + marker - width / 2, y - height - EDITOR_POPUP_GAP)
            }
        };
        let reference = query.reference;
        let max_x = (span(reference.width()) - width).max(0);
        let max_y = (span(reference.height()) - height).max(0);
        crate::geometry::PixelRect::new(
            reference.x() + x.clamp(0, max_x),
            reference.y() + y.clamp(0, max_y),
            natural.width.max(0) as u32,
            natural.height.max(0) as u32,
        )
        .map(Some)
        .map_err(invalid_position)
    }

    /// GTK notify::rgba: every stored change, from any part or caller.
    pub fn connect_changed(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        let parts = [
            self.0.plane.0.last_error.borrow_mut().take(),
            self.0.hue.0.last_error.borrow_mut().take(),
            self.0.alpha_area.0.last_error.borrow_mut().take(),
            self.0.swatch.take_source_error(),
        ];
        self.0
            .last_error
            .borrow_mut()
            .take()
            .or_else(|| parts.into_iter().flatten().next())
    }
}

fn invalid_position<E>(_error: E) -> crate::overlay::OverlayError {
    crate::overlay::OverlayError::InvalidPosition
}

/// The editor entry text: #RRGGBB of the rounded 8-bit channels.
fn hex_text(rgba: GdkRgba) -> String {
    format!(
        "#{:02X}{:02X}{:02X}",
        scale_round(rgba.red, BYTE_SCALE),
        scale_round(rgba.green, BYTE_SCALE),
        scale_round(rgba.blue, BYTE_SCALE)
    )
}

const PALETTE_ROW_SPACING: i16 = 2;
const PALETTE_COLUMN_SPACING: i16 = 4;
const PALETTE_MARGIN_BOTTOM: i16 = 12;
const CUSTOM_SPACING: i16 = 4;
const CUSTOM_MARGIN_TOP: i16 = 12;
const CUSTOM_LABEL: &str = "Custom";
const ADD_BUTTON_NAME: &str = "add-color-button";
const ADD_BUTTON_ACCESSIBLE_NAME: &str = "Custom color";
/// The custom row holds the add button plus eight colors.
const MAX_CUSTOM_CHILDREN: usize = 9;
const MAX_LOADED_CUSTOM_COLORS: usize = 8;
const NEW_CUSTOM_COLOR: GdkRgba = GdkRgba::new(0.75, 0.25, 0.25, 1.0);
const DEFAULT_PALETTE_SHADES: usize = 3;

/// Tango hues, light to dark, as gtkcolorchooserwidget add_default_palette lists them.
const DEFAULT_PALETTE: [(&str, &str); 27] = [
    ("#ef2929", "Light Scarlet Red"),
    ("#cc0000", "Scarlet Red"),
    ("#a40000", "Dark Scarlet Red"),
    ("#fcaf3e", "Light Orange"),
    ("#f57900", "Orange"),
    ("#ce5c00", "Dark Orange"),
    ("#fce94f", "Light Butter"),
    ("#edd400", "Butter"),
    ("#c4a000", "Dark Butter"),
    ("#8ae234", "Light Chameleon"),
    ("#73d216", "Chameleon"),
    ("#4e9a06", "Dark Chameleon"),
    ("#729fcf", "Light Sky Blue"),
    ("#3465a4", "Sky Blue"),
    ("#204a87", "Dark Sky Blue"),
    ("#ad7fa8", "Light Plum"),
    ("#75507b", "Plum"),
    ("#5c3566", "Dark Plum"),
    ("#e9b96e", "Light Chocolate"),
    ("#c17d11", "Chocolate"),
    ("#8f5902", "Dark Chocolate"),
    ("#888a85", "Light Aluminum 1"),
    ("#555753", "Aluminum 1"),
    ("#2e3436", "Dark Aluminum 1"),
    ("#eeeeec", "Light Aluminum 2"),
    ("#d3d7cf", "Aluminum 2"),
    ("#babdb6", "Dark Aluminum 2"),
];

const DEFAULT_GRAYS: [(&str, &str); 9] = [
    ("#000000", "Black"),
    ("#2e3436", "Very Dark Gray"),
    ("#555753", "Darker Gray"),
    ("#888a85", "Dark Gray"),
    ("#babdb6", "Medium Gray"),
    ("#d3d7cf", "Light Gray"),
    ("#eeeeec", "Lighter Gray"),
    ("#f3f3f3", "Very Light Gray"),
    ("#ffffff", "White"),
];

/// accessible_color_name: channel percentages, with alpha only for translucent colors.
fn accessible_color_name(color: GdkRgba) -> String {
    let percent = |value| scale_round(value, PERCENT_SCALE);
    let (red, green, blue) = (
        percent(color.red),
        percent(color.green),
        percent(color.blue),
    );
    if color.alpha < 1.0 {
        let alpha = percent(color.alpha);
        format!("Red {red}%, Green {green}%, Blue {blue}%, Alpha {alpha}%")
    } else {
        format!("Red {red}%, Green {green}%, Blue {blue}%")
    }
}

fn set_accessible_name(widget: &WidgetState, name: &str) -> Result<(), ColorChooserError> {
    widget
        .get_accessible()
        .map_err(source)?
        .set_name(Some(name));
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ColorChooserChange {
    pub rgba: GdkRgba,
    pub property: &'static str,
}

impl ColorChooserChange {
    fn new(rgba: GdkRgba, property: &'static str) -> Self {
        Self { rgba, property }
    }
}

#[derive(Clone, Debug)]
pub enum ColorControlValue {
    Rgba(GdkRgba),
    Color(GdkColor),
    Alpha(u16),
    Bool(bool),
    String(Option<String>),
}

pub trait ColorChooserClass {
    fn get_rgba(&self, chooser: &ColorChooser) -> GdkRgba {
        chooser.rgba_default()
    }

    fn set_rgba(&self, chooser: &ColorChooser, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        chooser.set_rgba_default(rgba)
    }

    fn add_palette(
        &self,
        chooser: &ColorChooser,
        orientation: BoxOrientation,
        colors_per_line: usize,
        colors: Option<&[GdkRgba]>,
    ) -> Result<(), ColorChooserError> {
        chooser.add_palette_default(orientation, colors_per_line, colors)
    }

    fn color_activated(&self, _chooser: &ColorChooser, _rgba: GdkRgba) {}
}

struct StandardColorChooser;

impl ColorChooserClass for StandardColorChooser {}

#[derive(Clone)]
pub struct ColorPalette {
    pub orientation: BoxOrientation,
    pub colors_per_line: usize,
    pub colors: Vec<GdkRgba>,
    pub swatches: Vec<ColorSwatch>,
    pub default: bool,
    body: WidgetBox,
    admission: WidgetBoxChildId,
}

impl ColorPalette {
    pub fn body(&self) -> WidgetBox {
        self.body.clone()
    }
}

struct CustomSwatch {
    swatch: ColorSwatch,
    admission: WidgetBoxChildId,
}

struct ChooserState {
    use_alpha: bool,
    has_default_palette: bool,
    palettes: Vec<ColorPalette>,
    custom: Vec<CustomSwatch>,
    current: Option<ColorSwatch>,
}

struct ChooserInner {
    body: WidgetBox,
    palette: WidgetBox,
    custom_label: Label,
    custom_box: WidgetBox,
    add_button: ColorSwatch,
    editor: ColorEditor,
    settings: ColorChooserSettings,
    size_group: crate::size_group::SizeGroup,
    state: RefCell<ChooserState>,
    class: Rc<dyn ColorChooserClass>,
    changed: Signal<ColorChooserChange>,
    activated: Signal<GdkRgba>,
    last_error: RefCell<Option<ColorChooserError>>,
}

impl Drop for ChooserInner {
    fn drop(&mut self) {
        self.body.widget().destroy();
    }
}

/// GtkColorChooserWidget: palettes and the custom row, or the editor when show-editor is set.
#[derive(Clone)]
pub struct ColorChooser(Rc<ChooserInner>);

impl WidgetObject for ColorChooser {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }
}

impl ColorChooser {
    pub fn new() -> Result<Self, ColorChooserError> {
        Self::with_class(Rc::new(StandardColorChooser))
    }

    pub fn with_class(class: Rc<dyn ColorChooserClass>) -> Result<Self, ColorChooserError> {
        Self::with_settings(class, &ColorChooserSettings::get_default())
    }

    /// gtk_color_chooser_widget_init over an explicit settings store.
    pub fn with_settings(
        class: Rc<dyn ColorChooserClass>,
        settings: &ColorChooserSettings,
    ) -> Result<Self, ColorChooserError> {
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        body.widget()
            .set_constructed_type("GtkColorChooserWidget", "colorchooser");
        let palette = WidgetBox::new(BoxOrientation::Vertical, 0);
        body.pack_start(OwnedWidget::new(palette.clone()), false, true, 0)
            .map_err(source)?;
        let custom_box = WidgetBox::new(BoxOrientation::Horizontal, CUSTOM_SPACING);
        custom_box
            .widget()
            .set_margin_top(CUSTOM_MARGIN_TOP)
            .map_err(source)?;
        palette
            .pack_end(OwnedWidget::new(custom_box.clone()), false, false, 0)
            .map_err(source)?;
        let custom_label = Label::new(CUSTOM_LABEL);
        align(custom_label.widget(), WidgetAlignment::Start)?;
        palette
            .pack_end(OwnedWidget::new(custom_label.clone()), false, false, 0)
            .map_err(source)?;
        let add_button = ColorSwatch::new(CHOOSER_SWATCH_SIZE, CHOOSER_SWATCH_SIZE)?;
        add_button.widget().set_name(Some(ADD_BUTTON_NAME))?;
        set_accessible_name(&add_button.widget(), ADD_BUTTON_ACCESSIBLE_NAME)?;
        add_button.set_icon(ColorSwatchIcon::Add)?;
        add_button.set_selectable(false);
        add_button.set_has_menu(false);
        custom_box
            .pack_start(OwnedWidget::new(add_button.clone()), false, false, 0)
            .map_err(source)?;
        let editor = ColorEditor::new()?;
        align(&editor.widget(), WidgetAlignment::Center)?;
        editor
            .widget()
            .set_expand(WidgetLayoutAxis::Horizontal, true)
            .map_err(source)?;
        body.pack_start(OwnedWidget::new(editor.clone()), false, true, 0)
            .map_err(source)?;
        let size_group = crate::size_group::SizeGroupRegistry::new()
            .create_group(crate::size_group::SizeGroupMode::Both)
            .map_err(source)?;
        size_group.add_widget(&palette.widget()).map_err(source)?;
        size_group.add_widget(&editor.widget()).map_err(source)?;
        let chooser = Self(Rc::new(ChooserInner {
            body,
            palette,
            custom_label,
            custom_box,
            add_button,
            editor,
            settings: settings.clone(),
            size_group,
            state: RefCell::new(ChooserState {
                use_alpha: true,
                has_default_palette: false,
                palettes: Vec::new(),
                custom: Vec::new(),
                current: None,
            }),
            class,
            changed: Signal::new(),
            activated: Signal::new(),
            last_error: RefCell::new(None),
        }));
        chooser.add_default_palette()?;
        chooser.connect_parts()?;
        let customs = settings.custom_colors();
        for color in customs.into_iter().take(MAX_LOADED_CUSTOM_COLORS) {
            chooser.append_custom_swatch(color)?;
        }
        chooser.body().show_all_children()?;
        chooser.0.editor.show_all_children()?;
        chooser.0.editor.widget().set_visible(false)?;
        chooser.0.editor.widget().set_no_show_all(true)?;
        if let Some(color) = settings.selected_color() {
            chooser.set_rgba(color)?;
        }
        let weak = chooser.downgrade_inner();
        chooser.widget().connect_changed(move |change| {
            let destroyed = matches!(change, crate::widget::WidgetChange::Destroyed);
            if let (true, Some(inner)) = (destroyed, weak.upgrade()) {
                // GObject dispose drops every handler, pending ones of an emission included.
                inner.changed.disconnect_all();
                inner.activated.disconnect_all();
            }
        })?;
        Ok(chooser)
    }

    fn downgrade_inner(&self) -> Weak<ChooserInner> {
        Rc::downgrade(&self.0)
    }

    fn record(&self, result: Result<(), ColorChooserError>) {
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    fn connect_parts(&self) -> Result<(), ColorChooserError> {
        let weak = self.downgrade_inner();
        self.0.add_button.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let chooser = ColorChooser(inner);
                let result = chooser.add_custom();
                chooser.record(result);
            }
        });
        let weak = self.downgrade_inner();
        self.0.editor.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let chooser = ColorChooser(inner);
                if chooser.editor_visible() {
                    chooser.notify("rgba");
                }
            }
        });
        Ok(())
    }

    fn connect_swatch(&self, swatch: &ColorSwatch, custom: bool) {
        let weak = self.downgrade_inner();
        let handle = Rc::downgrade(&swatch.0);
        swatch.connect_activate(move |_| {
            let (Some(inner), Some(swatch)) = (weak.upgrade(), handle.upgrade()) else {
                return;
            };
            let chooser = ColorChooser(inner);
            if let Some(rgba) = ColorSwatch(swatch).rgba() {
                let result = chooser.emit_color_activated(rgba);
                chooser.record(result);
            }
        });
        let weak = self.downgrade_inner();
        let handle = Rc::downgrade(&swatch.0);
        swatch.connect_customize(move |_| {
            let (Some(inner), Some(swatch)) = (weak.upgrade(), handle.upgrade()) else {
                return;
            };
            let chooser = ColorChooser(inner);
            let result = chooser.customize_color(&ColorSwatch(swatch));
            chooser.record(result);
        });
        let weak = self.downgrade_inner();
        let handle = Rc::downgrade(&swatch.0);
        swatch.connect_selected(move |_| {
            let (Some(inner), Some(swatch)) = (weak.upgrade(), handle.upgrade()) else {
                return;
            };
            let chooser = ColorChooser(inner);
            let result = chooser.select_swatch(&ColorSwatch(swatch));
            chooser.record(result);
        });
        if custom {
            let weak = self.downgrade_inner();
            swatch.connect_rgba_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let chooser = ColorChooser(inner);
                    let result = chooser.save_custom_colors();
                    chooser.record(result);
                }
            });
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn palette_area(&self) -> WidgetBox {
        self.0.palette.clone()
    }

    pub fn custom_label(&self) -> Label {
        self.0.custom_label.clone()
    }

    pub fn custom_box(&self) -> WidgetBox {
        self.0.custom_box.clone()
    }

    pub fn add_button(&self) -> ColorSwatch {
        self.0.add_button.clone()
    }

    pub fn editor(&self) -> ColorEditor {
        self.0.editor.clone()
    }

    pub fn settings(&self) -> ColorChooserSettings {
        self.0.settings.clone()
    }

    pub fn size_group(&self) -> crate::size_group::SizeGroup {
        self.0.size_group.clone()
    }

    /// Custom swatches, newest first, excluding the add button.
    pub fn custom_swatches(&self) -> Vec<ColorSwatch> {
        let state = self.0.state.borrow();
        state.custom.iter().map(|c| c.swatch.clone()).collect()
    }

    pub fn current_swatch(&self) -> Option<ColorSwatch> {
        self.0.state.borrow().current.clone()
    }

    /// gtk_color_chooser_widget_get_rgba: the editor color while it shows, else the selected
    /// swatch, else white; alpha is opaque without use-alpha.
    pub fn rgba_default(&self) -> GdkRgba {
        let mut color = if self.editor_visible() {
            self.0
                .editor
                .get_rgba()
                .unwrap_or(GdkRgba::new(1.0, 1.0, 1.0, 1.0))
        } else {
            self.current_swatch()
                .and_then(|swatch| swatch.rgba())
                .unwrap_or(GdkRgba::new(1.0, 1.0, 1.0, 1.0))
        };
        if !self.get_use_alpha() {
            color.alpha = 1.0;
        }
        color
    }

    pub fn get_rgba(&self) -> GdkRgba {
        self.0.class.clone().get_rgba(self)
    }

    pub fn set_rgba(&self, color: GdkRgba) -> Result<(), ColorChooserError> {
        self.0.class.clone().set_rgba(self, color)
    }

    /// gtk_color_chooser_widget_set_rgba: selects the first palette or custom swatch with
    /// that color (alpha ignored without use-alpha), otherwise adds a custom color.
    pub fn set_rgba_default(&self, color: GdkRgba) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        let color = clamped(color)?;
        let use_alpha = self.get_use_alpha();
        let candidates: Vec<ColorSwatch> = {
            let state = self.0.state.borrow();
            let palettes = state.palettes.iter().flat_map(|p| p.swatches.iter());
            palettes
                .chain(state.custom.iter().map(|c| &c.swatch))
                .cloned()
                .collect()
        };
        for swatch in candidates {
            let Some(mut existing) = swatch.rgba() else {
                continue;
            };
            if !use_alpha {
                existing.alpha = color.alpha;
            }
            if existing == color {
                return self.select_swatch(&swatch);
            }
        }
        self.add_custom_color(color)
    }

    fn select_swatch(&self, swatch: &ColorSwatch) -> Result<(), ColorChooserError> {
        let previous = {
            let mut state = self.0.state.borrow_mut();
            if state
                .current
                .as_ref()
                .is_some_and(|current| Rc::ptr_eq(&current.0, &swatch.0))
            {
                return Ok(());
            }
            state.current.replace(swatch.clone())
        };
        if let Some(previous) = previous {
            previous.set_selected(false)?;
        }
        swatch.set_selected(true)?;
        let color = swatch.rgba();
        self.0.settings.set_selected_color(color)?;
        match (self.editor_visible(), color) {
            (true, Some(color)) => self.0.editor.set_rgba(color),
            _ => {
                self.notify("rgba");
                Ok(())
            }
        }
    }

    fn new_custom_swatch(&self, color: GdkRgba) -> Result<ColorSwatch, ColorChooserError> {
        let swatch = ColorSwatch::new(CHOOSER_SWATCH_SIZE, CHOOSER_SWATCH_SIZE)?;
        swatch.set_rgba(color)?;
        swatch.set_use_alpha(self.get_use_alpha())?;
        swatch.set_can_drop(true)?;
        self.connect_swatch(&swatch, true);
        Ok(swatch)
    }

    fn append_custom_swatch(&self, color: GdkRgba) -> Result<(), ColorChooserError> {
        let swatch = self.new_custom_swatch(color)?;
        let admission = self
            .0
            .custom_box
            .pack_start(OwnedWidget::new(swatch.clone()), false, false, 0)
            .map_err(source)?;
        self.0
            .state
            .borrow_mut()
            .custom
            .push(CustomSwatch { swatch, admission });
        self.refresh_custom_names()
    }

    /// add_custom_color: a full row drops its last color (sparing the selected one), the new
    /// swatch goes right after the add button, becomes selected and the row is saved.
    fn add_custom_color(&self, color: GdkRgba) -> Result<(), ColorChooserError> {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            if state.custom.len() + 1 >= MAX_CUSTOM_CHILDREN {
                let current = state.current.clone();
                let is_current = |entry: &CustomSwatch| {
                    current
                        .as_ref()
                        .is_some_and(|c| Rc::ptr_eq(&c.0, &entry.swatch.0))
                };
                let last = state.custom.len() - 1;
                let index = if last > 0 && is_current(&state.custom[last]) {
                    last - 1
                } else {
                    last
                };
                Some(state.custom.remove(index))
            } else {
                None
            }
        };
        if let Some(retired) = retired {
            self.0
                .custom_box
                .remove(retired.admission)
                .map_err(source)?;
            retired.swatch.widget().destroy();
        }
        let swatch = self.new_custom_swatch(color)?;
        let admission = self
            .0
            .custom_box
            .pack_start(OwnedWidget::new(swatch.clone()), false, false, 0)
            .map_err(source)?;
        self.0
            .custom_box
            .reorder_child(admission, 1)
            .map_err(source)?;
        self.0.state.borrow_mut().custom.insert(
            0,
            CustomSwatch {
                swatch: swatch.clone(),
                admission,
            },
        );
        self.refresh_custom_names()?;
        self.select_swatch(&swatch)?;
        self.save_custom_colors()
    }

    fn refresh_custom_names(&self) -> Result<(), ColorChooserError> {
        let swatches = self.custom_swatches();
        for (index, swatch) in swatches.iter().enumerate() {
            if let Some(color) = swatch.rgba() {
                let name = format!(
                    "Custom color {}: {}",
                    index + 1,
                    accessible_color_name(color)
                );
                set_accessible_name(&swatch.widget(), &name)?;
            }
        }
        Ok(())
    }

    fn save_custom_colors(&self) -> Result<(), ColorChooserError> {
        let colors: Vec<_> = self
            .custom_swatches()
            .iter()
            .filter_map(ColorSwatch::rgba)
            .collect();
        self.0.settings.set_custom_colors(&colors)
    }

    /// The add button: the editor opens on GTK's new-color red.
    fn add_custom(&self) -> Result<(), ColorChooserError> {
        self.0.editor.set_rgba(NEW_CUSTOM_COLOR)?;
        self.show_editor_page(true)
    }

    fn customize_color(&self, swatch: &ColorSwatch) -> Result<(), ColorChooserError> {
        if let Some(color) = swatch.rgba() {
            self.0.editor.set_rgba(color)?;
        }
        self.show_editor_page(true)
    }

    fn show_editor_page(&self, show: bool) -> Result<(), ColorChooserError> {
        self.0.palette.widget().set_visible(!show)?;
        self.0.editor.widget().set_visible(show)?;
        self.notify("show-editor");
        Ok(())
    }

    pub fn editor_visible(&self) -> bool {
        self.0.editor.widget().is_visible()
    }

    /// show-editor: showing loads the selected color (or the new-color red) into the editor.
    pub fn set_editor_visible(&self, visible: bool) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        if visible {
            let color = self
                .current_swatch()
                .and_then(|swatch| swatch.rgba())
                .unwrap_or(NEW_CUSTOM_COLOR);
            self.0.editor.set_rgba(color)?;
        }
        self.show_editor_page(visible)
    }

    pub fn get_property(&self, name: &str) -> Result<ColorControlValue, ColorChooserError> {
        match name {
            "rgba" => Ok(ColorControlValue::Rgba(self.get_rgba())),
            "use-alpha" => Ok(ColorControlValue::Bool(self.get_use_alpha())),
            "show-editor" => Ok(ColorControlValue::Bool(self.editor_visible())),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ColorControlValue,
    ) -> Result<(), ColorChooserError> {
        match (name, value) {
            ("rgba", ColorControlValue::Rgba(rgba)) => self.set_rgba(rgba),
            ("use-alpha", ColorControlValue::Bool(value)) => self.set_use_alpha(value),
            ("show-editor", ColorControlValue::Bool(value)) => self.set_editor_visible(value),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    pub fn get_use_alpha(&self) -> bool {
        self.0.state.borrow().use_alpha
    }

    /// use-alpha reaches the editor and every swatch, then notifies; an equal write is silent
    /// (GTK's explicit-notify property).
    pub fn set_use_alpha(&self, use_alpha: bool) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        if self.get_use_alpha() == use_alpha {
            return Ok(());
        }
        self.0.state.borrow_mut().use_alpha = use_alpha;
        self.0.editor.set_use_alpha(use_alpha)?;
        let swatches: Vec<ColorSwatch> = {
            let state = self.0.state.borrow();
            let palettes = state.palettes.iter().flat_map(|p| p.swatches.iter());
            palettes
                .chain(state.custom.iter().map(|c| &c.swatch))
                .cloned()
                .collect()
        };
        for swatch in swatches {
            swatch.set_use_alpha(use_alpha)?;
        }
        self.notify("use-alpha");
        Ok(())
    }

    fn notify(&self, property: &'static str) {
        let change = ColorChooserChange::new(self.get_rgba(), property);
        self.0.changed.emit(&change);
    }

    fn add_default_palette(&self) -> Result<(), ColorChooserError> {
        let parse = |entries: &[(&str, &str)]| -> Result<Vec<GdkRgba>, ColorChooserError> {
            entries
                .iter()
                .map(|(spec, _)| GdkRgba::parse(spec).map_err(source))
                .collect()
        };
        let names = |entries: &[(&'static str, &'static str)]| -> Vec<&'static str> {
            entries.iter().map(|(_, name)| *name).collect()
        };
        let colors = parse(&DEFAULT_PALETTE)?;
        self.add_palette_with_names(
            BoxOrientation::Vertical,
            DEFAULT_PALETTE_SHADES,
            &colors,
            &names(&DEFAULT_PALETTE),
            true,
        )?;
        let grays = parse(&DEFAULT_GRAYS)?;
        self.add_palette_with_names(
            BoxOrientation::Horizontal,
            DEFAULT_GRAYS.len(),
            &grays,
            &names(&DEFAULT_GRAYS),
            true,
        )?;
        self.0.state.borrow_mut().has_default_palette = true;
        Ok(())
    }

    pub fn add_palette(
        &self,
        orientation: BoxOrientation,
        colors_per_line: usize,
        colors: Option<&[GdkRgba]>,
    ) -> Result<(), ColorChooserError> {
        self.0
            .class
            .clone()
            .add_palette(self, orientation, colors_per_line, colors)
    }

    /// The widget's add_palette: the default palette goes away first; None removes every
    /// palette, keeping the custom row last.
    pub fn add_palette_default(
        &self,
        orientation: BoxOrientation,
        colors_per_line: usize,
        colors: Option<&[GdkRgba]>,
    ) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        if self.0.state.borrow().has_default_palette {
            self.remove_palettes()?;
            self.0.state.borrow_mut().has_default_palette = false;
        }
        let Some(colors) = colors else {
            return self.remove_palettes();
        };
        let colors = colors
            .iter()
            .copied()
            .map(clamped)
            .collect::<Result<Vec<_>, _>>()?;
        self.add_palette_with_names(orientation, colors_per_line, &colors, &[], false)
    }

    fn remove_palettes(&self) -> Result<(), ColorChooserError> {
        let retired = {
            let mut state = self.0.state.borrow_mut();
            let retired = std::mem::take(&mut state.palettes);
            let in_palette = state.current.as_ref().is_some_and(|current| {
                retired
                    .iter()
                    .any(|p| p.swatches.iter().any(|s| Rc::ptr_eq(&s.0, &current.0)))
            });
            if in_palette {
                state.current = None;
            }
            retired
        };
        for palette in retired {
            self.0.palette.remove(palette.admission).map_err(source)?;
            palette.body.widget().destroy();
        }
        Ok(())
    }

    // Lines of colors_per_line swatches run along the orientation; lines stack across it with
    // GTK's two-pixel row and four-pixel column spacing.
    fn add_palette_with_names(
        &self,
        orientation: BoxOrientation,
        colors_per_line: usize,
        colors: &[GdkRgba],
        names: &[&str],
        default: bool,
    ) -> Result<(), ColorChooserError> {
        if colors_per_line == 0 {
            return Err(ColorChooserError::InvalidPalette);
        }
        let (line_orientation, line_spacing, stack_spacing) =
            if orientation == BoxOrientation::Horizontal {
                (
                    BoxOrientation::Vertical,
                    PALETTE_COLUMN_SPACING,
                    PALETTE_ROW_SPACING,
                )
            } else {
                (
                    BoxOrientation::Horizontal,
                    PALETTE_ROW_SPACING,
                    PALETTE_COLUMN_SPACING,
                )
            };
        let body = WidgetBox::new(line_orientation, stack_spacing);
        body.widget()
            .set_margin_bottom(PALETTE_MARGIN_BOTTOM)
            .map_err(source)?;
        let use_alpha = self.get_use_alpha();
        let mut swatches = Vec::new();
        for (line_index, chunk) in colors.chunks(colors_per_line).enumerate() {
            let line = WidgetBox::new(orientation, line_spacing);
            for (offset, &rgba) in chunk.iter().enumerate() {
                let swatch = ColorSwatch::new(CHOOSER_SWATCH_SIZE, CHOOSER_SWATCH_SIZE)?;
                swatch.set_rgba(rgba)?;
                swatch.set_use_alpha(use_alpha)?;
                let index = line_index * colors_per_line + offset;
                let name = match names.get(index) {
                    Some(name) => (*name).to_owned(),
                    None => accessible_color_name(rgba),
                };
                set_accessible_name(&swatch.widget(), &name)?;
                self.connect_swatch(&swatch, false);
                line.pack_start(OwnedWidget::new(swatch.clone()), false, false, 0)
                    .map_err(source)?;
                swatches.push(swatch);
            }
            body.pack_start(OwnedWidget::new(line), false, false, 0)
                .map_err(source)?;
        }
        body.show_all_children()?;
        visible(&body)?;
        let admission = self
            .0
            .palette
            .pack_start(OwnedWidget::new(body.clone()), false, false, 0)
            .map_err(source)?;
        self.0.state.borrow_mut().palettes.push(ColorPalette {
            orientation,
            colors_per_line,
            colors: colors.to_vec(),
            swatches,
            default,
            body,
            admission,
        });
        Ok(())
    }

    pub fn palettes(&self) -> Vec<ColorPalette> {
        self.0.state.borrow().palettes.clone()
    }

    fn emit_color_activated(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        let rgba = clamped(rgba)?;
        self.0.class.clone().color_activated(self, rgba);
        self.0.activated.emit(&rgba);
        Ok(())
    }

    /// Programmatic swatch activation: selects (or adds) the color, then emits color-activated.
    pub fn activate_color(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.widget().ensure_interactive()?;
        let rgba = clamped(rgba)?;
        self.set_rgba(rgba)?;
        self.emit_color_activated(rgba)
    }

    pub fn connect_changed(&self, callback: impl Fn(&ColorChooserChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_color_activated(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id) || self.0.activated.disconnect(id)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        let own = self.0.last_error.borrow_mut().take();
        own.or_else(|| self.0.editor.take_source_error())
    }

    pub fn downgrade(&self) -> WeakColorChooser {
        WeakColorChooser(Rc::downgrade(&self.0))
    }
}

#[derive(Clone)]
pub struct WeakColorChooser(Weak<ChooserInner>);

impl WeakColorChooser {
    pub fn upgrade(&self) -> Option<ColorChooser> {
        self.0.upgrade().map(ColorChooser)
    }
}

const COLOR_DIALOG_CANCEL_LABEL: &str = "_Cancel";
const COLOR_SELECTION_DIALOG_HELP_LABEL: &str = "_Help";
const COLOR_SELECTION_DIALOG_TITLE: &str = "Color Selection";
const COLOR_SELECTION_DIALOG_CONTENT_SPACING: i16 = 2;
const COLOR_DIALOG_SELECT_LABEL: &str = "_Select";

/// Non-resizable dialog delegating rgba, use-alpha and show-editor to its chooser. OK and
/// activation re-set (save) the color; mapping returns to the palette; responses never hide.
#[derive(Clone)]
pub struct ColorChooserDialog {
    dialog: crate::dialog::DialogWindow,
    chooser: ColorChooser,
    select: Button,
    cancel: Button,
}

impl ColorChooserDialog {
    pub fn new(title: Option<&str>, parent: Option<&Window>) -> Result<Self, ColorChooserError> {
        use crate::dialog::ResponseId;
        // The header preference comes from the parent's screen settings, as GTK's builtin dialogs.
        let settings = parent
            .map(|parent| parent.widget().bound_settings())
            .transpose()
            .map_err(source)?
            .flatten();
        let environment = parent.map(Window::environment);
        let dialog = crate::dialog::DialogWindow::with_preferences(
            title,
            None,
            environment.as_ref(),
            settings.as_ref(),
        )
        .map_err(source)?;
        let window = dialog.window();
        window
            .widget()
            .set_constructed_type("GtkColorChooserDialog", "window");
        window.set_resizable(false);
        window.set_transient_for(parent).map_err(source)?;
        let chooser = ColorChooser::new()?;
        chooser.widget().set_visible(true)?;
        dialog
            .get_content_area()
            .pack_start(OwnedWidget::new(chooser.clone()), true, true, 0)
            .map_err(source)?;
        let cancel = dialog
            .add_button(COLOR_DIALOG_CANCEL_LABEL, ResponseId::CANCEL)
            .map_err(source)?;
        let select = dialog
            .add_button(COLOR_DIALOG_SELECT_LABEL, ResponseId::OK)
            .map_err(source)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(source)?;
        let weak = chooser.downgrade();
        dialog.connect_response(move |(_, response)| {
            if *response == ResponseId::OK {
                if let Some(chooser) = weak.upgrade() {
                    if let Err(error) = save_chooser_color(&chooser) {
                        chooser.0.last_error.replace(Some(error));
                    }
                }
            }
        });
        let weak = dialog.downgrade();
        let weak_chooser = chooser.downgrade();
        chooser.connect_color_activated(move |_| {
            let (Some(dialog), Some(chooser)) = (weak.upgrade(), weak_chooser.upgrade()) else {
                return;
            };
            let result = save_chooser_color(&chooser)
                .and_then(|()| dialog.response(ResponseId::OK).map_err(source));
            if let Err(error) = result {
                chooser.0.last_error.replace(Some(error));
            }
        });
        let weak = chooser.downgrade();
        window.widget().connect_mapping_changed(move |change| {
            if let (true, Some(chooser)) = (change.current, weak.upgrade()) {
                if let Err(error) = chooser.set_editor_visible(false) {
                    chooser.0.last_error.replace(Some(error));
                }
            }
        })?;
        Ok(Self {
            dialog,
            chooser,
            select,
            cancel,
        })
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.dialog.clone()
    }

    pub fn window(&self) -> Window {
        self.dialog.window()
    }

    pub fn chooser(&self) -> ColorChooser {
        self.chooser.clone()
    }

    pub fn select_button(&self) -> Button {
        self.select.clone()
    }

    pub fn cancel_button(&self) -> Button {
        self.cancel.clone()
    }

    pub fn get_rgba(&self) -> GdkRgba {
        self.chooser.get_rgba()
    }

    pub fn set_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.chooser.set_rgba(rgba)
    }

    pub fn get_use_alpha(&self) -> bool {
        self.chooser.get_use_alpha()
    }

    pub fn set_use_alpha(&self, use_alpha: bool) -> Result<(), ColorChooserError> {
        self.chooser.set_use_alpha(use_alpha)
    }

    pub fn get_show_editor(&self) -> bool {
        self.chooser.editor_visible()
    }

    pub fn set_show_editor(&self, show_editor: bool) -> Result<(), ColorChooserError> {
        self.chooser.set_editor_visible(show_editor)
    }

    pub fn get_property(&self, name: &str) -> Result<ColorControlValue, ColorChooserError> {
        self.chooser.get_property(name)
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ColorControlValue,
    ) -> Result<(), ColorChooserError> {
        self.chooser.set_property(name, value)
    }

    /// Chooser notifications are the dialog's notifications, as GTK forwards them by name.
    pub fn connect_changed(&self, callback: impl Fn(&ColorChooserChange) + 'static) -> HandlerId {
        self.chooser.connect_changed(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.chooser.disconnect(id) || self.dialog.disconnect(id)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        self.chooser.take_source_error()
    }
}

impl WidgetObject for ColorChooserDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.forall_children()
    }
}

/// GTK save_color: reading then re-setting the chooser color stores the selection.
fn save_chooser_color(chooser: &ColorChooser) -> Result<(), ColorChooserError> {
    chooser.set_rgba(chooser.get_rgba())
}

pub trait ColorButtonClass {
    fn color_set(&self, _button: &ColorButton) {}
}

struct StandardColorButton;

impl ColorButtonClass for StandardColorButton {}

struct ButtonState {
    rgba: GdkRgba,
    use_alpha: bool,
    title: Option<String>,
    show_editor: bool,
    editor: Option<ColorChooserDialog>,
}

struct ColorButtonInner {
    button: Button,
    state: RefCell<ButtonState>,
    class: Rc<dyn ColorButtonClass>,
    color_set: Signal<GdkRgba>,
    changed: Signal<ColorChooserChange>,
    last_error: RefCell<Option<ColorChooserError>>,
}

impl Drop for ColorButtonInner {
    fn drop(&mut self) {
        if let Some(editor) = self.state.get_mut().editor.take() {
            editor.window().widget().destroy();
        }
        self.button.widget().destroy();
    }
}

#[derive(Clone)]
pub struct ColorButton(Rc<ColorButtonInner>);

impl WidgetObject for ColorButton {
    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        crate::widget_object::WidgetActivationConnection::for_button(&self.button(), callback)
            .map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.button.show_all_children()
    }
}

impl ColorButton {
    pub fn new() -> Result<Self, ColorChooserError> {
        Self::new_with_rgba(GdkRgba::new(0.0, 0.0, 0.0, 1.0))
    }

    pub fn new_with_rgba(rgba: GdkRgba) -> Result<Self, ColorChooserError> {
        Self::with_class(rgba, Rc::new(StandardColorButton))
    }

    pub fn new_with_color(color: GdkColor) -> Result<Self, ColorChooserError> {
        Self::new_with_rgba(from_legacy(color, 1.0))
    }

    pub fn with_class(
        rgba: GdkRgba,
        class: Rc<dyn ColorButtonClass>,
    ) -> Result<Self, ColorChooserError> {
        clamped(rgba)?;
        let button = Self(Rc::new(ColorButtonInner {
            button: Button::new(""),
            state: RefCell::new(ButtonState {
                rgba,
                use_alpha: false,
                title: Some("Pick a Color".to_owned()),
                show_editor: false,
                editor: None,
            }),
            class,
            color_set: Signal::new(),
            changed: Signal::new(),
            last_error: RefCell::new(None),
        }));
        button
            .widget()
            .set_constructed_type("GtkColorButton", "button");
        let weak = Rc::downgrade(&button.0);
        button.0.button.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let button = ColorButton(inner);
            if let Err(error) = button.open_editor() {
                button.0.last_error.replace(Some(error));
            }
        })?;
        let weak = Rc::downgrade(&button.0);
        button.widget().connect_changed(move |change| {
            // As GObject's dispose: destroy drops the handlers, also those pending in an emission.
            if let (crate::widget::WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade())
            {
                inner.color_set.disconnect_all();
                inner.changed.disconnect_all();
            }
        })?;
        button.connect_color_dnd()?;
        button.refresh_swatch()?;
        Ok(button)
    }

    /// gtk_color_button_init: an application/x-color drop target and a button-1/button-3 copy
    /// source; a drop stores the color, emits color-set and notifies color, alpha and rgba.
    fn connect_color_dnd(&self) -> Result<(), ColorChooserError> {
        let weak = Rc::downgrade(&self.0);
        let color: ColorSourceFn =
            Rc::new(move || weak.upgrade().map(|inner| inner.state.borrow().rgba));
        let weak = Rc::downgrade(&self.0);
        let record: ErrorSinkFn = Rc::new(move |error| {
            if let Some(inner) = weak.upgrade() {
                inner.last_error.replace(Some(error));
            }
        });
        let widget = self.widget();
        install_color_drag_source(&widget, color, record)?;
        let weak = Rc::downgrade(&self.0);
        install_color_drop_target(
            &widget,
            Rc::new(move |rgba| {
                if let Some(inner) = weak.upgrade() {
                    let button = ColorButton(inner);
                    let result = button.drop_color(rgba);
                    if let Err(error) = result {
                        button.0.last_error.replace(Some(error));
                    }
                }
            }),
        )
    }

    fn drop_color(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.0.state.borrow_mut().rgba = clamped(rgba)?;
        self.refresh_swatch()?;
        self.0.class.clone().color_set(self);
        self.0.color_set.emit(&rgba);
        self.notify(&COLOR_SET_NOTIFIES);
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.button.widget().clone()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn get_rgba(&self) -> GdkRgba {
        self.0.state.borrow().rgba
    }

    pub fn get_color(&self) -> GdkColor {
        legacy(self.get_rgba(), false)
    }

    pub fn get_alpha(&self) -> u16 {
        guint16_cast(self.get_rgba().alpha * SIXTEEN_BIT_SCALE)
    }

    pub fn get_use_alpha(&self) -> bool {
        self.0.state.borrow().use_alpha
    }

    pub fn get_title(&self) -> Option<String> {
        self.0.state.borrow().title.clone()
    }

    pub fn show_editor(&self) -> bool {
        self.0.state.borrow().show_editor
    }

    pub fn get_property(&self, name: &str) -> Result<ColorControlValue, ColorChooserError> {
        match name {
            "rgba" => Ok(ColorControlValue::Rgba(self.get_rgba())),
            "color" => Ok(ColorControlValue::Color(legacy(self.get_rgba(), true))),
            "alpha" => Ok(ColorControlValue::Alpha(alpha16(self.get_rgba().alpha))),
            "title" => Ok(ColorControlValue::String(self.get_title())),
            "use-alpha" => Ok(ColorControlValue::Bool(self.get_use_alpha())),
            "show-editor" => Ok(ColorControlValue::Bool(self.show_editor())),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ColorControlValue,
    ) -> Result<(), ColorChooserError> {
        // A property write runs under GObject's notify freeze, which emits the queued names
        // newest first: the rgba setters' lists are reversed here.
        match (name, value) {
            ("rgba", ColorControlValue::Rgba(rgba)) => {
                clamped(rgba)?;
                self.update_rgba(rgba, &["rgba", "alpha", "color"])
            }
            ("color", ColorControlValue::Color(color)) => {
                self.update_rgba(from_legacy(color, 1.0), &["rgba", "alpha", "color"])
            }
            ("alpha", ColorControlValue::Alpha(alpha)) => {
                let mut rgba = self.get_rgba();
                rgba.alpha = f64::from(alpha) / SIXTEEN_BIT_SCALE;
                self.update_rgba(rgba, &["rgba", "alpha"])
            }
            ("title", ColorControlValue::String(title)) => self.set_title(title.as_deref()),
            ("use-alpha", ColorControlValue::Bool(value)) => self.set_use_alpha(value),
            ("show-editor", ColorControlValue::Bool(value)) => self.set_show_editor(value),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    fn refresh_swatch(&self) -> Result<(), ColorChooserError> {
        let (rgba, use_alpha) = {
            let state = self.0.state.borrow();
            (state.rgba, state.use_alpha)
        };
        show_swatch(&self.0.button, rgba, use_alpha)
    }

    fn notify(&self, properties: &[&'static str]) {
        let rgba = self.get_rgba();
        for property in properties {
            self.0
                .changed
                .emit(&ColorChooserChange::new(rgba, property));
        }
    }

    /// Stores a color, refreshes the swatch and notifies the named properties.
    fn update_rgba(
        &self,
        rgba: GdkRgba,
        properties: &[&'static str],
    ) -> Result<(), ColorChooserError> {
        // Terminal destroy: a destroyed color button keeps its last color.
        self.widget().ensure_live()?;
        self.0.state.borrow_mut().rgba = rgba;
        self.refresh_swatch()?;
        self.notify(properties);
        Ok(())
    }

    pub fn set_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        clamped(rgba)?;
        self.update_rgba(rgba, &["color", "alpha", "rgba"])
    }

    pub fn set_color(&self, color: GdkColor) -> Result<(), ColorChooserError> {
        let rgba = from_legacy(color, self.get_rgba().alpha);
        self.update_rgba(rgba, &["color", "rgba"])
    }

    pub fn set_alpha(&self, alpha: u16) -> Result<(), ColorChooserError> {
        let mut rgba = self.get_rgba();
        rgba.alpha = f64::from(alpha) / SIXTEEN_BIT_SCALE;
        self.update_rgba(rgba, &["alpha", "rgba"])
    }

    pub fn set_use_alpha(&self, use_alpha: bool) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        if self.get_use_alpha() == use_alpha {
            return Ok(());
        }
        self.0.state.borrow_mut().use_alpha = use_alpha;
        self.refresh_swatch()?;
        self.notify(&["use-alpha"]);
        Ok(())
    }

    pub fn set_title(&self, title: Option<&str>) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        if title.is_some_and(|title| title.contains('\0')) {
            return Err(ColorChooserError::InvalidTitle);
        }
        self.0.state.borrow_mut().title = title.map(str::to_owned);
        if let Some(editor) = self.editor_window() {
            editor.window().set_title(title).map_err(source)?;
        }
        self.notify(&["title"]);
        Ok(())
    }

    // GTK stores the flag and applies it to the dialog at the next click.
    // show-editor notifies only a change (explicit notify).
    pub fn set_show_editor(&self, show_editor: bool) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        let previous = std::mem::replace(&mut self.0.state.borrow_mut().show_editor, show_editor);
        if previous != show_editor {
            self.notify(&["show-editor"]);
        }
        Ok(())
    }

    pub fn editor_window(&self) -> Option<ColorChooserDialog> {
        self.0.state.borrow().editor.clone()
    }

    /// GTK clicked handler: reuse or create the chooser dialog titled by this button, push
    /// show-editor, use-alpha and the current color into it, then present it.
    pub fn open_editor(&self) -> Result<ColorChooserDialog, ColorChooserError> {
        self.widget().ensure_interactive()?;
        let existing = self
            .editor_window()
            .filter(|editor| !editor.window().widget().is_destroyed());
        let editor = match existing {
            Some(editor) => editor,
            None => {
                let editor = self.create_editor()?;
                self.0.state.borrow_mut().editor = Some(editor.clone());
                editor
            }
        };
        editor.set_show_editor(self.show_editor())?;
        editor.set_use_alpha(self.get_use_alpha())?;
        editor.set_rgba(self.get_rgba())?;
        editor.window().widget().set_visible(true)?;
        Ok(editor)
    }

    /// OK copies the dialog color and emits color-set; every other response, including the
    /// delete request, only hides the retained dialog.
    fn create_editor(&self) -> Result<ColorChooserDialog, ColorChooserError> {
        // As gtk_color_button_clicked: a Window toplevel becomes the parent and lends its modality.
        let parent = self.widget().containing_window()?;
        let editor = ColorChooserDialog::new(self.get_title().as_deref(), parent.as_ref())?;
        if let Some(parent) = &parent {
            editor
                .window()
                .inherit_modality(parent)
                .map_err(|error| ColorChooserError::Source(error.to_string()))?;
        }
        let weak = Rc::downgrade(&self.0);
        let chooser = editor.chooser().downgrade();
        editor.dialog().connect_response(move |(dialog, response)| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let button = ColorButton(inner);
            let result = if *response == crate::dialog::ResponseId::OK {
                match chooser.upgrade() {
                    Some(chooser) => {
                        button.accept_color_from_editor(chooser.get_rgba(), Some(&dialog.window()))
                    }
                    None => Err(ColorChooserError::Widget(WidgetError::Destroyed)),
                }
            } else if *response == crate::dialog::ResponseId::CANCEL {
                dialog
                    .window()
                    .widget()
                    .set_visible(false)
                    .map_err(ColorChooserError::from)
            } else {
                Ok(())
            };
            if let Err(error) = result {
                button.0.last_error.replace(Some(error));
            }
        });
        // As gtk_widget_hide_on_delete: closing hides the retained dialog; a programmatic
        // delete response alone leaves it shown.
        let window = editor.window().downgrade();
        editor.window().widget().connect_specific_event(
            crate::widget::WidgetEventKind::Delete,
            move |_| {
                if let Some(window) = window.upgrade() {
                    let _ = window.widget().set_visible(false);
                }
                true
            },
        )?;
        Ok(editor)
    }

    pub fn accept_color(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.accept_color_from_editor(rgba, None)
    }

    fn accept_color_from_editor(
        &self,
        rgba: GdkRgba,
        window: Option<&Window>,
    ) -> Result<(), ColorChooserError> {
        // Terminal destroy: a destroyed button takes no dialog color and runs no handler.
        self.widget().ensure_live()?;
        let rgba = clamped(rgba)?;
        self.0.state.borrow_mut().rgba = rgba;
        self.refresh_swatch()?;
        if let Some(window) = window {
            window.widget().set_visible(false)?;
        }
        self.0.class.clone().color_set(self);
        self.0.color_set.emit(&rgba);
        self.notify(&COLOR_SET_NOTIFIES);
        Ok(())
    }

    pub fn connect_color_set(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.color_set.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&ColorChooserChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.color_set.disconnect(id) || self.0.changed.disconnect(id)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        self.0.last_error.borrow_mut().take()
    }
}

pub type ColorPaletteWithScreenHook =
    Rc<dyn Fn(&crate::gdk_desktop::GdkScreen, &[GdkColor]) -> Result<(), ColorChooserError>>;

struct PaletteHooksInner {
    registry: crate::settings::SettingsRegistry,
    hook: RefCell<Option<ColorPaletteWithScreenHook>>,
}

/// One explicit hook authority shared across selections; replacing returns the original owner.
/// Without a hook, saving updates the screen's Settings only.
#[derive(Clone)]
pub struct ColorPaletteHooks(Rc<PaletteHooksInner>);

impl ColorPaletteHooks {
    pub fn new(registry: &crate::settings::SettingsRegistry) -> Self {
        Self(Rc::new(PaletteHooksInner {
            registry: registry.clone(),
            hook: RefCell::new(None),
        }))
    }

    pub fn set_change_palette_with_screen_hook(
        &self,
        hook: Option<ColorPaletteWithScreenHook>,
    ) -> Option<ColorPaletteWithScreenHook> {
        self.0.hook.replace(hook)
    }

    pub fn save_palette(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        colors: &[GdkColor],
    ) -> Result<(), ColorChooserError> {
        let settings = self.0.registry.get_for_screen(screen).map_err(source)?;
        let hook = self.0.hook.borrow().clone();
        if let Some(hook) = hook {
            return hook(screen, colors);
        }
        let text = ColorSelection::palette_to_string(colors);
        settings
            .set_string_property(
                LEGACY_COLOR_PALETTE_SETTING,
                Some(&text),
                Some(LEGACY_COLOR_PALETTE_ORIGIN),
            )
            .map_err(source)
    }
}

struct SelectionPaletteBinding {
    settings: crate::settings::Settings,
    screen: crate::gdk_desktop::GdkScreen,
    hooks: ColorPaletteHooks,
    handler: HandlerId,
}

impl Drop for SelectionPaletteBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

const SELECTION_HSV_SIZE: i32 = 174;
const SELECTION_HSV_RING_WIDTH: i32 = 15;
const SELECTION_SPACING: i16 = 12;
const SELECTION_COLUMN_SPACING: i16 = 6;
const SELECTION_GRID_ROW_SPACING: u32 = 6;
const SELECTION_GRID_COLUMN_SPACING: u32 = 12;
const SAMPLE_WIDTH: u32 = 64;
const SAMPLE_HEIGHT: u32 = 28;
const PALETTE_ENTRY_SIZE: u32 = 20;
const PALETTE_GRID_SPACING: u32 = 1;
const OPACITY_ENTRY_WIDTH: i32 = 40;
const HEX_ENTRY_WIDTH: i32 = 7;
const SELECTION_SPIN_CLIMB: f64 = 10.0;
const SELECTION_SPIN_STEP: f64 = 1.0;
const SELECTION_TABLE_COLUMNS: i32 = 8;
const SELECTION_RGB_COLUMN: i32 = 6;
const SELECTION_SEPARATOR_ROW: i32 = 3;
const SELECTION_NAME_ROW: i32 = 4;
const SELECTION_OPACITY_ROW: i32 = 5;
const SELECTION_OPACITY_SPAN: i32 = 6;
const SELECTION_NAME_SPAN: i32 = 4;
const SAVE_COLOR_LABEL: &str = "_Save color here";
const EYEDROPPER_ICON: &str = "gtk-color-picker";
const EYEDROPPER_TOOLTIP: &str =
    "Click the eyedropper, then click a color anywhere on your screen to select that color.";
const PICKER_CURSOR_NAME: &str = "color-picker";
// GDK_CROSSHAIR, used when the cursor theme has no color-picker cursor.
const CROSSHAIR_CURSOR: i32 = 34;
const EYEDROPPER_BIG_STEP: i32 = 20;
// gtkcolorsel moves its 1x1 grab popup to (-100, -100), off every screen.
const EYEDROPPER_POPUP_ORIGIN: i64 = -100;
const EYEDROPPER_POPUP_EXTENT: i64 = 1;
const PRIMARY_BUTTON: u32 = 1;
const MOD1_MASK: u32 = 1 << 3;
const COLOR_BYTE_MAXIMUM: f64 = 255.0;
const KEY_SPACE: u32 = 0x0020;
const KEY_KP_SPACE: u32 = 0xff80;
const KEY_RETURN: u32 = 0xff0d;
const KEY_ISO_ENTER: u32 = 0xfe34;
const KEY_KP_ENTER: u32 = 0xff8d;
const KEY_ESCAPE: u32 = 0xff1b;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;
const KEY_KP_LEFT: u32 = 0xff96;
const KEY_KP_UP: u32 = 0xff97;
const KEY_KP_RIGHT: u32 = 0xff98;
const KEY_KP_DOWN: u32 = 0xff99;
const EYEDROPPER_EVENTS: [crate::widget::WidgetEventKind; 5] = [
    crate::widget::WidgetEventKind::ButtonPress,
    crate::widget::WidgetEventKind::ButtonRelease,
    crate::widget::WidgetEventKind::Motion,
    crate::widget::WidgetEventKind::KeyPress,
    crate::widget::WidgetEventKind::GrabBroken,
];

// The active eyedropper: the off-screen grab popup with its native window, registration and
// event handlers, plus the root window read; pressed starts after a primary press.
struct EyedropperGrab {
    seat: crate::gdk_device::GdkSeat,
    display: crate::gdk_desktop::GdkNativeDisplay,
    window: crate::gdk_window::GdkWindow,
    root: crate::x11::X11PeerWindow,
    popup: Window,
    native: Option<crate::window::WindowNativePopup>,
    runtime: Option<crate::context::EventRuntime>,
    handlers: Vec<HandlerId>,
    pressed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SelectionChannel {
    Hue,
    Saturation,
    Value,
    Red,
    Green,
    Blue,
    Opacity,
}

/// Mnemonic label, tooltip and range of the six gtkcolorsel spin buttons, in table order.
const SELECTION_SPINS: [(SelectionChannel, &str, &str, f64); 6] = [
    (
        SelectionChannel::Hue,
        "_Hue:",
        "Position on the color wheel.",
        DEGREE_SCALE,
    ),
    (
        SelectionChannel::Saturation,
        "S_aturation:",
        "Intensity of the color.",
        PERCENT_SCALE,
    ),
    (
        SelectionChannel::Value,
        "_Value:",
        "Brightness of the color.",
        PERCENT_SCALE,
    ),
    (
        SelectionChannel::Red,
        "_Red:",
        "Amount of red light in the color.",
        BYTE_SCALE,
    ),
    (
        SelectionChannel::Green,
        "_Green:",
        "Amount of green light in the color.",
        BYTE_SCALE,
    ),
    (
        SelectionChannel::Blue,
        "_Blue:",
        "Amount of blue light in the color.",
        BYTE_SCALE,
    ),
];

pub trait ColorSelectionClass {
    fn color_changed(&self, _selection: &ColorSelection) {}
}

struct StandardColorSelection;

impl ColorSelectionClass for StandardColorSelection {}

struct SelectionState {
    hsv: HsvColor,
    rgba: GdkRgba,
    previous: GdkRgba,
    default_set: bool,
    default_alpha_set: bool,
    has_opacity: bool,
    has_palette: bool,
    palette: Vec<GdkColor>,
}

struct SelectionParts {
    selector: Hsv,
    previous_sample: ColorSwatch,
    current_sample: ColorSwatch,
    eyedropper: Button,
    spins: Vec<(SelectionChannel, SpinButton)>,
    hex_entry: Entry,
    opacity_label: Label,
    opacity_slider: Scale,
    opacity_entry: Entry,
    palette_frame: WidgetBox,
    palette_entries: Vec<ColorSwatch>,
}

struct SelectionInner {
    body: WidgetBox,
    parts: SelectionParts,
    state: RefCell<SelectionState>,
    changing: Cell<bool>,
    changed: Signal<GdkRgba>,
    properties: Signal<ColorChooserChange>,
    class: Rc<dyn ColorSelectionClass>,
    last_error: RefCell<Option<ColorChooserError>>,
    palette_binding: RefCell<Option<SelectionPaletteBinding>>,
    eyedropper: RefCell<Option<EyedropperGrab>>,
}

impl Drop for SelectionInner {
    fn drop(&mut self) {
        if let Some(grab) = self.eyedropper.take() {
            release_eyedropper(grab);
        }
        self.body.widget().destroy();
    }
}

// The physical 1x1 rectangle of a logical position in a window of the given scale.
fn pixel_rectangle(
    window: &crate::gdk_window::GdkWindow,
    x: f64,
    y: f64,
) -> Result<crate::x11::X11WindowGeometry, ColorChooserError> {
    let logical = crate::geometry::PixelRect::new(x.floor() as i64, y.floor() as i64, 1, 1)
        .map_err(source)?;
    let physical = window
        .get_scale_factor()
        .damage_rect(logical)
        .map_err(source)?;
    let range = |_| ColorChooserError::InvalidColor;
    Ok(crate::x11::X11WindowGeometry {
        x: i16::try_from(physical.x()).map_err(range)?,
        y: i16::try_from(physical.y()).map_err(range)?,
        width: 1,
        height: 1,
    })
}

// gtkcolorsel shutdown_eyedropper: release the seat grab, the widget grab and the handlers;
// the popup and its native window then go away.
fn release_eyedropper(grab: EyedropperGrab) {
    let widget = grab.popup.widget();
    for handler in grab.handlers {
        widget.disconnect_event(handler);
    }
    let _ = widget.grab_remove();
    let worker = grab.window.native_display().worker();
    drop(worker.wait_native(grab.seat.ungrab()));
    if let Some(runtime) = &grab.runtime {
        let id = u64::from(grab.window.native_window().id());
        if let Ok(device_window) =
            crate::gdk_device::GdkDeviceWindow::new(&grab.window.get_display(), id)
        {
            runtime.unregister_window(&device_window);
        }
    }
    drop(grab.native);
    widget.destroy();
}

/// GtkColorSelection: HSV triangle with previous/current samples and eyedropper button, the
/// HSV/RGB spin table with color name and opacity rows, and the 10x2 custom palette.
#[derive(Clone)]
pub struct ColorSelection(Rc<SelectionInner>);

impl WidgetObject for ColorSelection {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }
}

fn mnemonic_label(text: &str, target: &WidgetState) -> Result<Label, ColorChooserError> {
    let label = Label::new_with_mnemonic(text)?;
    label.set_mnemonic_widget(Some(target))?;
    Ok(label)
}

fn selection_parts() -> Result<(WidgetBox, SelectionParts), ColorChooserError> {
    let selector = Hsv::new()?;
    selector.set_metrics(HsvMetrics {
        size: SELECTION_HSV_SIZE,
        ring_width: SELECTION_HSV_RING_WIDTH,
    })?;
    let sample = |selectable| -> Result<ColorSwatch, ColorChooserError> {
        let swatch = ColorSwatch::new(SAMPLE_WIDTH, SAMPLE_HEIGHT)?;
        swatch.set_selectable(selectable);
        swatch.set_has_menu(false);
        swatch.widget().set_can_focus(false)?;
        Ok(swatch)
    };
    let previous_sample = sample(false)?;
    let current_sample = sample(false)?;
    current_sample.set_can_drop(true)?;
    let samples = WidgetBox::new(BoxOrientation::Horizontal, 0);
    samples
        .pack_start(OwnedWidget::new(previous_sample.clone()), true, true, 0)
        .map_err(source)?;
    samples
        .pack_start(OwnedWidget::new(current_sample.clone()), true, true, 0)
        .map_err(source)?;
    let frame = crate::frame::Frame::new(None).map_err(source)?;
    frame
        .set_shadow_type(crate::frame::FrameShadowType::In)
        .map_err(source)?;
    frame
        .set_child(
            crate::frame::FrameSlot::Content,
            Some(OwnedWidget::new(samples)),
        )
        .map_err(source)?;
    let eyedropper = Button::new("");
    let picker = Image::new();
    picker
        .set_from_icon_name(Some(EYEDROPPER_ICON), crate::icon_set::IconSize::BUTTON)
        .map_err(source)?;
    eyedropper.set_image(Some(&picker))?;
    eyedropper.set_always_show_image(true)?;
    eyedropper
        .widget()
        .set_tooltip_text(Some(EYEDROPPER_TOOLTIP))?;
    let sample_row = WidgetBox::new(BoxOrientation::Horizontal, SELECTION_COLUMN_SPACING);
    sample_row
        .pack_start(OwnedWidget::new(frame), true, true, 0)
        .map_err(source)?;
    sample_row
        .pack_start(OwnedWidget::new(eyedropper.clone()), false, false, 0)
        .map_err(source)?;
    let left = WidgetBox::new(BoxOrientation::Vertical, SELECTION_COLUMN_SPACING);
    left.pack_start(OwnedWidget::new(selector.clone()), false, false, 0)
        .map_err(source)?;
    left.pack_start(OwnedWidget::new(sample_row), false, false, 0)
        .map_err(source)?;

    let table = Grid::new();
    table
        .set_row_spacing(SELECTION_GRID_ROW_SPACING)
        .map_err(source)?;
    table
        .set_column_spacing(SELECTION_GRID_COLUMN_SPACING)
        .map_err(source)?;
    let mut spins = Vec::new();
    for (index, (channel, text, tooltip, upper)) in SELECTION_SPINS.iter().enumerate() {
        let adjustment = Adjustment::new(
            0.0,
            0.0,
            *upper,
            SELECTION_SPIN_STEP,
            SELECTION_SPIN_STEP,
            0.0,
        )
        .map_err(source)?;
        let spin = SpinButton::new(Some(adjustment), SELECTION_SPIN_CLIMB, 0).map_err(source)?;
        if *channel == SelectionChannel::Hue {
            spin.set_wrap(true).map_err(source)?;
        }
        spin.widget().set_tooltip_text(Some(tooltip))?;
        let label = mnemonic_label(text, &spin.widget())?;
        align(label.widget(), WidgetAlignment::End)?;
        let row = (index % 3) as i32;
        let column = if index < 3 { 0 } else { SELECTION_RGB_COLUMN };
        attach(&table, OwnedWidget::new(label), [column, row, 1, 1])?;
        attach(
            &table,
            OwnedWidget::new(spin.clone()),
            [column + 1, row, 1, 1],
        )?;
        spins.push((*channel, spin));
    }
    let separator = crate::separator::Separator::new(BoxOrientation::Horizontal);
    attach(
        &table,
        OwnedWidget::new(separator),
        [0, SELECTION_SEPARATOR_ROW, SELECTION_TABLE_COLUMNS, 1],
    )?;
    let hex_entry = Entry::new("").map_err(source)?;
    hex_entry.set_width_chars(HEX_ENTRY_WIDTH);
    hex_entry.widget().set_tooltip_text(Some(
        "You can enter an HTML-style hexadecimal color value, or simply a color name such as \
         \u{201c}orange\u{201d} in this entry.",
    ))?;
    let name_label = mnemonic_label("Color _name:", &hex_entry.widget())?;
    align(name_label.widget(), WidgetAlignment::Start)?;
    attach(
        &table,
        OwnedWidget::new(name_label),
        [0, SELECTION_NAME_ROW, 1, 1],
    )?;
    attach(
        &table,
        OwnedWidget::new(hex_entry.clone()),
        [1, SELECTION_NAME_ROW, SELECTION_NAME_SPAN, 1],
    )?;
    let opacity = Adjustment::new(
        0.0,
        0.0,
        BYTE_SCALE,
        SELECTION_SPIN_STEP,
        SELECTION_SPIN_STEP,
        0.0,
    )
    .map_err(source)?;
    let opacity_slider = Scale::new(BoxOrientation::Horizontal, Some(opacity)).map_err(source)?;
    opacity_slider.set_draw_value(false).map_err(source)?;
    opacity_slider
        .widget()
        .set_tooltip_text(Some("Transparency of the color."))?;
    let opacity_label = mnemonic_label("Op_acity:", &opacity_slider.widget())?;
    align(opacity_label.widget(), WidgetAlignment::Start)?;
    let opacity_entry = Entry::new("").map_err(source)?;
    opacity_entry
        .widget()
        .set_tooltip_text(Some("Transparency of the color."))?;
    opacity_entry
        .widget()
        .set_size_request(OPACITY_ENTRY_WIDTH, -1)
        .map_err(source)?;
    attach(
        &table,
        OwnedWidget::new(opacity_label.clone()),
        [0, SELECTION_OPACITY_ROW, 1, 1],
    )?;
    attach(
        &table,
        OwnedWidget::new(opacity_slider.clone()),
        [1, SELECTION_OPACITY_ROW, SELECTION_OPACITY_SPAN, 1],
    )?;
    attach(
        &table,
        OwnedWidget::new(opacity_entry.clone()),
        [SELECTION_TABLE_COLUMNS - 1, SELECTION_OPACITY_ROW, 1, 1],
    )?;

    let palette_grid = Grid::new();
    palette_grid
        .set_row_spacing(PALETTE_GRID_SPACING)
        .map_err(source)?;
    palette_grid
        .set_column_spacing(PALETTE_GRID_SPACING)
        .map_err(source)?;
    let mut palette_entries = Vec::new();
    for index in 0..LEGACY_COLOR_PALETTE_SLOTS {
        let entry = ColorSwatch::new(PALETTE_ENTRY_SIZE, PALETTE_ENTRY_SIZE)?;
        entry.set_selectable(false);
        entry.set_has_menu(false);
        entry.set_can_drop(true)?;
        entry.set_menu_always(true);
        entry.set_menu_label(SAVE_COLOR_LABEL);
        let column = (index % LEGACY_COLOR_PALETTE_COLUMNS) as i32;
        let row = (index / LEGACY_COLOR_PALETTE_COLUMNS) as i32;
        attach(
            &palette_grid,
            OwnedWidget::new(entry.clone()),
            [column, row, 1, 1],
        )?;
        palette_entries.push(entry);
    }
    let palette_frame = WidgetBox::new(BoxOrientation::Vertical, SELECTION_COLUMN_SPACING);
    let first = palette_entries
        .first()
        .map(ColorSwatch::widget)
        .ok_or(ColorChooserError::InvalidPalette)?;
    let palette_label = mnemonic_label("_Palette:", &first)?;
    align(palette_label.widget(), WidgetAlignment::Start)?;
    palette_frame
        .pack_start(OwnedWidget::new(palette_label), false, false, 0)
        .map_err(source)?;
    palette_frame
        .pack_start(OwnedWidget::new(palette_grid), false, false, 0)
        .map_err(source)?;
    let right = WidgetBox::new(BoxOrientation::Vertical, SELECTION_COLUMN_SPACING);
    right
        .pack_start(OwnedWidget::new(table), false, false, 0)
        .map_err(source)?;
    right
        .pack_end(OwnedWidget::new(palette_frame.clone()), false, false, 0)
        .map_err(source)?;
    let top = WidgetBox::new(BoxOrientation::Horizontal, SELECTION_SPACING);
    top.pack_start(OwnedWidget::new(left), false, false, 0)
        .map_err(source)?;
    top.pack_start(OwnedWidget::new(right), false, false, 0)
        .map_err(source)?;
    let body = WidgetBox::new(BoxOrientation::Vertical, 0);
    body.pack_start(OwnedWidget::new(top.clone()), false, false, 0)
        .map_err(source)?;
    top.show_all_children()?;
    visible(&top)?;
    let parts = SelectionParts {
        selector,
        previous_sample,
        current_sample,
        eyedropper,
        spins,
        hex_entry,
        opacity_label,
        opacity_slider,
        opacity_entry,
        palette_frame,
        palette_entries,
    };
    Ok((body, parts))
}

impl ColorSelection {
    /// gtk_color_selection_new: white with an opacity control, the default colors still unset
    /// (the first current color also becomes the previous one).
    pub fn new() -> Result<Self, ColorChooserError> {
        let selection = Self::with_class(Rc::new(StandardColorSelection))?;
        let white = GdkRgba::new(1.0, 1.0, 1.0, 1.0);
        {
            let mut state = selection.0.state.borrow_mut();
            state.rgba = white;
            state.previous = white;
            state.hsv = rgb_to_hsv(white)?;
            state.has_opacity = true;
        }
        selection.refresh_visibility()?;
        selection.update_color(false)?;
        Ok(selection)
    }

    fn live(&self) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        Ok(())
    }

    pub fn with_class(class: Rc<dyn ColorSelectionClass>) -> Result<Self, ColorChooserError> {
        let (body, parts) = selection_parts()?;
        let palette = Self::palette_from_string(crate::settings::DEFAULT_LEGACY_COLOR_PALETTE)?;
        let black = GdkRgba::new(0.0, 0.0, 0.0, 1.0);
        let selection = Self(Rc::new(SelectionInner {
            body,
            parts,
            state: RefCell::new(SelectionState {
                hsv: rgb_to_hsv(black)?,
                rgba: black,
                previous: black,
                default_set: false,
                default_alpha_set: false,
                has_opacity: false,
                has_palette: false,
                palette,
            }),
            changing: Cell::new(false),
            changed: Signal::new(),
            properties: Signal::new(),
            class,
            last_error: RefCell::new(None),
            palette_binding: RefCell::new(None),
            eyedropper: RefCell::new(None),
        }));
        selection
            .widget()
            .set_constructed_type("GtkColorSelection", "box");
        selection.connect_parts()?;
        let weak = selection.weak();
        selection.widget().connect_changed(move |change| {
            let destroyed = matches!(change, crate::widget::WidgetChange::Destroyed);
            if let (true, Some(inner)) = (destroyed, weak.upgrade()) {
                // GObject dispose drops every handler, pending ones of an emission included.
                inner.changed.disconnect_all();
                inner.properties.disconnect_all();
            }
        })?;
        selection.refresh_palette_entries()?;
        selection.refresh_visibility()?;
        selection.update_color(false)?;
        Ok(selection)
    }

    fn weak(&self) -> Weak<SelectionInner> {
        Rc::downgrade(&self.0)
    }

    fn record(&self, result: Result<(), ColorChooserError>) {
        if let Err(error) = result {
            self.0.last_error.replace(Some(error));
        }
    }

    fn connect_parts(&self) -> Result<(), ColorChooserError> {
        let parts = &self.0.parts;
        let weak = self.weak();
        parts.selector.connect_changed(move |hsv| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.hsv_changed(*hsv);
                selection.record(result);
            }
        });
        for (channel, spin) in &parts.spins {
            let (weak, channel) = (self.weak(), *channel);
            spin.connect_value_changed(move |snapshot| {
                if let Some(inner) = weak.upgrade() {
                    let selection = ColorSelection(inner);
                    let value = snapshot.adjustment.value;
                    let result = selection.adjustment_changed(channel, value);
                    selection.record(result);
                }
            });
        }
        let weak = self.weak();
        parts.opacity_slider.connect_value_changed(move |value| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.adjustment_changed(SelectionChannel::Opacity, *value);
                selection.record(result);
            }
        });
        let weak = self.weak();
        parts.opacity_entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.opacity_entry_changed();
                selection.record(result);
            }
        });
        let weak = self.weak();
        parts.hex_entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.hex_changed();
                selection.record(result);
            }
        });
        let weak = self.weak();
        parts.hex_entry.widget().connect_specific_event(
            crate::widget::WidgetEventKind::FocusOut,
            move |_| {
                if let Some(inner) = weak.upgrade() {
                    let selection = ColorSelection(inner);
                    let result = selection.hex_changed();
                    selection.record(result);
                }
                false
            },
        )?;
        let weak = self.weak();
        parts.eyedropper.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.start_eyedropper();
                selection.record(result);
            }
        })?;
        let weak = self.weak();
        parts.current_sample.connect_dropped(move |rgba| {
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.set_color_internal(*rgba);
                selection.record(result);
            }
        });
        for (index, entry) in parts.palette_entries.iter().enumerate() {
            let weak = self.weak();
            entry.connect_activate(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let selection = ColorSelection(inner);
                    let result = selection.palette_activate(index);
                    selection.record(result);
                }
            });
            let weak = self.weak();
            entry.connect_customize(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let selection = ColorSelection(inner);
                    let result = selection.save_current_to_palette(index);
                    selection.record(result);
                }
            });
            let weak = self.weak();
            entry.connect_dropped(move |rgba| {
                if let Some(inner) = weak.upgrade() {
                    let selection = ColorSelection(inner);
                    let result = selection.palette_change_color(index, *rgba);
                    selection.record(result);
                }
            });
        }
        let weak = self.weak();
        self.widget().connect_settings_changed(move |settings| {
            if let Some(inner) = weak.upgrade() {
                ColorSelection(inner).widget_settings_changed(settings.as_ref());
            }
        })?;
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn hsv(&self) -> Hsv {
        self.0.parts.selector.clone()
    }

    pub fn previous_sample(&self) -> ColorSwatch {
        self.0.parts.previous_sample.clone()
    }

    pub fn current_sample(&self) -> ColorSwatch {
        self.0.parts.current_sample.clone()
    }

    pub fn eyedropper_button(&self) -> Button {
        self.0.parts.eyedropper.clone()
    }

    pub fn hex_entry(&self) -> Entry {
        self.0.parts.hex_entry.clone()
    }

    pub fn opacity_slider(&self) -> Scale {
        self.0.parts.opacity_slider.clone()
    }

    pub fn opacity_entry(&self) -> Entry {
        self.0.parts.opacity_entry.clone()
    }

    /// The hue, saturation, value, red, green and blue spin buttons.
    pub fn spin_buttons(&self) -> Vec<SpinButton> {
        self.0.parts.spins.iter().map(|(_, s)| s.clone()).collect()
    }

    pub fn palette_entries(&self) -> Vec<ColorSwatch> {
        self.0.parts.palette_entries.clone()
    }

    pub fn is_adjusting(&self) -> bool {
        self.0.parts.selector.is_adjusting()
    }

    fn hsv_changed(&self, hsv: HsvColor) -> Result<(), ColorChooserError> {
        if self.0.changing.get() {
            return Ok(());
        }
        let [red, green, blue] = hsv_to_rgb(hsv)?;
        {
            let mut state = self.0.state.borrow_mut();
            state.hsv = hsv;
            let alpha = state.rgba.alpha;
            state.rgba = GdkRgba::new(red, green, blue, alpha);
        }
        self.update_color(true)
    }

    /// adjustment_changed: HSV channels recompute RGB, RGB channels recompute HSV.
    fn adjustment_changed(
        &self,
        channel: SelectionChannel,
        value: f64,
    ) -> Result<(), ColorChooserError> {
        if self.0.changing.get() {
            return Ok(());
        }
        {
            let mut state = self.0.state.borrow_mut();
            let mut hsv = state.hsv;
            let mut rgba = state.rgba;
            match channel {
                SelectionChannel::Hue => hsv.hue = value / DEGREE_SCALE,
                SelectionChannel::Saturation => hsv.saturation = value / PERCENT_SCALE,
                SelectionChannel::Value => hsv.value = value / PERCENT_SCALE,
                SelectionChannel::Red => rgba.red = value / BYTE_SCALE,
                SelectionChannel::Green => rgba.green = value / BYTE_SCALE,
                SelectionChannel::Blue => rgba.blue = value / BYTE_SCALE,
                SelectionChannel::Opacity => rgba.alpha = value / BYTE_SCALE,
            }
            match channel {
                SelectionChannel::Hue | SelectionChannel::Saturation | SelectionChannel::Value => {
                    let [red, green, blue] = hsv_to_rgb(hsv)?;
                    rgba = GdkRgba::new(red, green, blue, rgba.alpha);
                }
                SelectionChannel::Opacity => {}
                _ => hsv = rgb_to_hsv(clamped(rgba)?)?,
            }
            state.hsv = hsv;
            state.rgba = clamped(rgba)?;
        }
        self.update_color(true)
    }

    /// opacity_entry_changed: the text is read with strtod and sets the 0-255 slider.
    fn opacity_entry_changed(&self) -> Result<(), ColorChooserError> {
        let text = self.0.parts.opacity_entry.get_text().map_err(source)?;
        let value = leading_number(&text);
        self.0
            .parts
            .opacity_slider
            .set_value(value)
            .map_err(source)?;
        self.update_color(true)
    }

    /// hex_changed: text that gdk_color_parse accepts replaces RGB, keeping the opacity.
    fn hex_changed(&self) -> Result<(), ColorChooserError> {
        if self.0.changing.get() {
            return Ok(());
        }
        let text = self.0.parts.hex_entry.get_text().map_err(source)?;
        let Ok(color) = GdkColor::parse(text.trim()) else {
            return Ok(());
        };
        let alpha = self.0.state.borrow().rgba.alpha;
        self.set_color_internal(from_legacy(color, alpha))
    }

    /// gtkcolorsel get_screen_color: a shown 1x1 popup at (-100, -100) in the toplevel's group
    /// takes the seat grab (picker, else crosshair cursor) and the widget grab.
    pub fn start_eyedropper(&self) -> Result<(), ColorChooserError> {
        use crate::gdk_desktop::{GdkCursor, GdkCursorTheme, GdkCursorType};
        if self.0.eyedropper.borrow().is_some() {
            return Ok(());
        }
        let Some(toplevel) = self.widget().containing_window()? else {
            return Ok(());
        };
        let Some(parent) = toplevel.widget().get_window() else {
            return Ok(());
        };
        let identity = parent.get_display();
        let Some(display) = identity.native_display() else {
            return Ok(());
        };
        let seat = display
            .get_default_seat()
            .ok_or(ColorChooserError::InvalidProperty)?;
        let worker = parent.native_display().worker();
        let root = worker
            .wait_native(self.widget().get_root_window(&display))
            .map_err(source)?
            .map_err(source)?;
        let runtime = self
            .widget()
            .current_event_runtime()?
            .or_else(|| toplevel.decoration_runtime());
        let popup = Window::with_type_environment(
            crate::window::WindowType::Popup,
            &toplevel.environment(),
        )
        .map_err(source)?;
        if toplevel.has_group() {
            toplevel.get_group().add_window(&popup).map_err(source)?;
        }
        let scale = parent.get_scale_factor();
        let origin = i16::try_from(scale.snap_edge(EYEDROPPER_POPUP_ORIGIN).map_err(source)?)
            .map_err(source)?;
        let extent = u16::try_from(scale.snap_edge(EYEDROPPER_POPUP_EXTENT).map_err(source)?)
            .map_err(source)?
            .max(1);
        let geometry = crate::x11::X11WindowGeometry {
            x: origin,
            y: origin,
            width: extent,
            height: extent,
        };
        let owner = popup.clone();
        let registrar = runtime.clone();
        let created = worker.wait_native(async move {
            let native = crate::window::WindowNative::create_popup(
                &owner,
                &parent,
                geometry,
                crate::x11::X11EventMask::DEFAULT,
            )
            .await
            .map_err(source)?;
            let window = native.adapter().native_window();
            if let Some(runtime) = &registrar {
                runtime
                    .register_owned_native_window(&window, &owner.widget())
                    .await
                    .map_err(source)?;
            }
            Ok::<_, ColorChooserError>((native, window))
        });
        let (native, window) = match created.map_err(source) {
            Ok(Ok(created)) => created,
            Ok(Err(error)) | Err(error) => {
                popup.widget().destroy();
                return Err(error);
            }
        };
        let mut grab = EyedropperGrab {
            seat,
            display,
            window,
            root,
            popup,
            native: Some(native),
            runtime,
            handlers: Vec::new(),
            pressed: false,
        };
        let theme = GdkCursorTheme::default();
        let cursor = GdkCursor::new_from_name(&identity, PICKER_CURSOR_NAME, &theme)
            .ok()
            .or_else(|| {
                let crosshair = GdkCursorType::from_raw(CROSSHAIR_CURSOR).ok()?;
                GdkCursor::new_for_display(&identity, crosshair, &theme).ok()
            });
        let shown = (|| {
            let widget = grab.popup.widget();
            let allocation = crate::geometry::GdkRectangle {
                x: 0,
                y: 0,
                width: 1,
                height: 1,
            };
            widget
                .size_allocate_with_baseline(allocation, crate::widget_layout::NO_WIDGET_BASELINE)
                .map_err(source)?;
            widget.show()?;
            worker
                .wait_native(widget.map())
                .map_err(source)?
                .map_err(source)?;
            grab.seat
                .ensure_native_grab_window(&grab.window)
                .map_err(source)?;
            let capabilities = crate::gdk_device::GdkSeatCapabilities::ALL;
            worker
                .wait_native(grab.seat.grab(
                    &grab.window,
                    capabilities,
                    false,
                    cursor.as_ref(),
                    None,
                    None,
                ))
                .map_err(source)?
                .map_err(source)
        })();
        match shown {
            Ok(crate::gdk_device::GdkGrabStatus::Success) => {}
            Ok(_) => {
                release_eyedropper(grab);
                return Ok(());
            }
            Err(error) => {
                release_eyedropper(grab);
                return Err(error);
            }
        }
        let widget = grab.popup.widget();
        let _ = widget.grab_add();
        for kind in EYEDROPPER_EVENTS {
            let weak = self.weak();
            let handler = widget.connect_specific_event(kind, move |event| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                let selection = ColorSelection(inner);
                match selection.eyedropper_event(&event.event) {
                    Ok(handled) => handled,
                    Err(error) => {
                        selection.record(Err(error));
                        true
                    }
                }
            });
            match handler {
                Ok(handler) => grab.handlers.push(handler),
                Err(error) => {
                    release_eyedropper(grab);
                    return Err(error.into());
                }
            }
        }
        self.0.eyedropper.replace(Some(grab));
        Ok(())
    }

    pub fn eyedropper_active(&self) -> bool {
        self.0.eyedropper.borrow().is_some()
    }

    fn stop_eyedropper(&self) {
        if let Some(grab) = self.0.eyedropper.take() {
            release_eyedropper(grab);
        }
    }

    // gtkcolorsel mouse and key handlers: primary press, motion previews, release picks; Space
    // or Return pick at the pointer, Escape stops, arrows warp 1 (Alt: 20) pixels.
    fn eyedropper_event(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        let pressed = match self.0.eyedropper.borrow().as_ref() {
            Some(grab) => grab.pressed,
            None => return Ok(false),
        };
        let root = event.get_root_coords();
        match event.get_event_type() {
            GdkEventType::ButtonPress if event.get_button() == Some(PRIMARY_BUTTON) => {
                if let Some(grab) = self.0.eyedropper.borrow_mut().as_mut() {
                    grab.pressed = true;
                }
                Ok(true)
            }
            GdkEventType::MotionNotify if pressed => {
                if let Some(point) = root {
                    self.grab_color_at(point.x, point.y)?;
                }
                Ok(true)
            }
            GdkEventType::ButtonRelease
                if pressed && event.get_button() == Some(PRIMARY_BUTTON) =>
            {
                let picked = root.map(|point| self.grab_color_at(point.x, point.y));
                self.stop_eyedropper();
                picked.transpose().map(|_| true)
            }
            GdkEventType::GrabBroken => {
                self.stop_eyedropper();
                Ok(true)
            }
            GdkEventType::KeyPress if !pressed => self.eyedropper_key(event),
            _ => Ok(true),
        }
    }

    fn eyedropper_key(&self, event: &GdkEvent) -> Result<bool, ColorChooserError> {
        let pointer = self
            .0
            .eyedropper
            .borrow()
            .as_ref()
            .and_then(|grab| grab.seat.get_pointer())
            .ok_or(ColorChooserError::InvalidProperty)?;
        let step = if event.get_state().unwrap_or(0) & MOD1_MASK != 0 {
            EYEDROPPER_BIG_STEP
        } else {
            1
        };
        let (dx, dy) = match event.get_keyval().unwrap_or(0) {
            KEY_SPACE | KEY_KP_SPACE | KEY_RETURN | KEY_ISO_ENTER | KEY_KP_ENTER => {
                let picked = pointer
                    .get_position()
                    .map_err(source)
                    .and_then(|(_, x, y)| self.grab_color_at(f64::from(x), f64::from(y)));
                self.stop_eyedropper();
                return picked.map(|()| true);
            }
            KEY_ESCAPE => {
                self.stop_eyedropper();
                return Ok(true);
            }
            KEY_UP | KEY_KP_UP => (0, -step),
            KEY_DOWN | KEY_KP_DOWN => (0, step),
            KEY_LEFT | KEY_KP_LEFT => (-step, 0),
            KEY_RIGHT | KEY_KP_RIGHT => (step, 0),
            _ => return Ok(false),
        };
        let (screen, x, y) = pointer.get_position().map_err(source)?;
        pointer.warp(&screen, x + dx, y + dy).map_err(source)?;
        Ok(true)
    }

    // gtkcolorsel grab_color_at_pointer: the root pixel at the position, else the pixel of the
    // device window under the pointer; no pixel leaves the color unchanged. Opacity is kept.
    fn grab_color_at(&self, x: f64, y: f64) -> Result<(), ColorChooserError> {
        let (display, window, root, seat) = match self.0.eyedropper.borrow().as_ref() {
            Some(grab) => (
                grab.display.clone(),
                grab.window.clone(),
                grab.root,
                grab.seat.clone(),
            ),
            None => return Ok(()),
        };
        let worker = window.native_display().worker();
        let rectangle = pixel_rectangle(&window, x, y)?;
        let root_pixel = worker
            .wait_native(display.read_root_image(root, rectangle))
            .ok()
            .and_then(Result::ok)
            .and_then(|pixels| pixels.pixel(0, 0));
        let pixel = match root_pixel {
            Some(pixel) => pixel,
            None => {
                let Some(pointer) = seat.get_pointer() else {
                    return Ok(());
                };
                let Some(found) = pointer.get_window_at_position().map_err(source)? else {
                    return Ok(());
                };
                let target = u32::try_from(found.window.native_id()).ok().and_then(|id| {
                    display
                        .native_window_registry()
                        .and_then(|windows| windows.lookup_native_window(id))
                });
                let Some(target) = target else {
                    return Ok(());
                };
                let rectangle = pixel_rectangle(&target, f64::from(found.x), f64::from(found.y))?;
                let read = worker.wait_native(target.read_image(rectangle));
                match read
                    .ok()
                    .and_then(Result::ok)
                    .and_then(|pixels| pixels.pixel(0, 0))
                {
                    Some(pixel) => pixel,
                    None => return Ok(()),
                }
            }
        };
        let alpha = self.0.state.borrow().rgba.alpha;
        let channel = |value: u8| f64::from(value) / COLOR_BYTE_MAXIMUM;
        let rgba = GdkRgba::new(
            channel(pixel.red),
            channel(pixel.green),
            channel(pixel.blue),
            alpha,
        );
        self.set_color_internal(rgba)
    }

    fn set_color_internal(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        let rgba = clamped(rgba)?;
        let hsv = rgb_to_hsv(rgba)?;
        {
            let mut state = self.0.state.borrow_mut();
            state.rgba = rgba;
            state.hsv = hsv;
        }
        self.update_color(true)
    }

    fn palette_activate(&self, index: usize) -> Result<(), ColorChooserError> {
        let color = self.0.state.borrow().palette.get(index).copied();
        match color {
            Some(color) => {
                let alpha = self.0.state.borrow().rgba.alpha;
                self.set_color_internal(from_legacy(color, alpha))
            }
            None => Ok(()),
        }
    }

    /// update_color: pushes the color into the triangle, spins, slider, entries and samples,
    /// then emits color-changed and notifies current-color and current-alpha.
    fn update_color(&self, emit: bool) -> Result<(), ColorChooserError> {
        self.update_color_notifying(emit, None)
    }

    // GTK update_color notifies current-color then current-alpha inside a freeze, which thaws
    // newest first; a current-rgba property write queues its own notify after them.
    fn update_color_notifying(
        &self,
        emit: bool,
        written: Option<&'static str>,
    ) -> Result<(), ColorChooserError> {
        if self.0.changing.replace(true) {
            return Ok(());
        }
        let result = self.push_color();
        self.0.changing.set(false);
        result?;
        if emit {
            self.emit_changed();
            let written = written.filter(|name| *name == "current-rgba");
            self.notify_properties(&written.into_iter().collect::<Vec<_>>());
            self.notify_properties(&["current-alpha", "current-color"]);
        }
        Ok(())
    }

    fn push_color(&self) -> Result<(), ColorChooserError> {
        let (hsv, rgba, previous, has_opacity) = {
            let state = self.0.state.borrow();
            (state.hsv, state.rgba, state.previous, state.has_opacity)
        };
        let parts = &self.0.parts;
        if !parts.selector.is_adjusting() {
            parts.selector.set_color(hsv)?;
        }
        for (channel, spin) in &parts.spins {
            let value = match channel {
                SelectionChannel::Hue => scale_round(hsv.hue, DEGREE_SCALE),
                SelectionChannel::Saturation => scale_round(hsv.saturation, PERCENT_SCALE),
                SelectionChannel::Value => scale_round(hsv.value, PERCENT_SCALE),
                SelectionChannel::Red => scale_round(rgba.red, BYTE_SCALE),
                SelectionChannel::Green => scale_round(rgba.green, BYTE_SCALE),
                SelectionChannel::Blue => scale_round(rgba.blue, BYTE_SCALE),
                SelectionChannel::Opacity => scale_round(rgba.alpha, BYTE_SCALE),
            };
            spin.set_value(f64::from(value)).map_err(source)?;
        }
        let opacity = scale_round(rgba.alpha, BYTE_SCALE);
        parts
            .opacity_slider
            .set_value(f64::from(opacity))
            .map_err(source)?;
        parts
            .opacity_entry
            .set_text(&opacity.to_string())
            .map_err(source)?;
        parts.hex_entry.set_text(&hex_text(rgba)).map_err(source)?;
        let shown = |mut color: GdkRgba| {
            if !has_opacity {
                color.alpha = 1.0;
            }
            color
        };
        parts.current_sample.set_use_alpha(has_opacity)?;
        parts.previous_sample.set_use_alpha(has_opacity)?;
        parts.current_sample.set_rgba(shown(rgba))?;
        parts.previous_sample.set_rgba(shown(previous))?;
        Ok(())
    }

    fn refresh_visibility(&self) -> Result<(), ColorChooserError> {
        let (opacity, palette) = {
            let state = self.0.state.borrow();
            (state.has_opacity, state.has_palette)
        };
        let parts = &self.0.parts;
        parts.opacity_label.widget().set_visible(opacity)?;
        parts.opacity_slider.widget().set_visible(opacity)?;
        parts.opacity_entry.widget().set_visible(opacity)?;
        parts.palette_frame.widget().set_visible(palette)?;
        Ok(())
    }

    fn refresh_palette_entries(&self) -> Result<(), ColorChooserError> {
        let palette = self.0.state.borrow().palette.clone();
        for (entry, color) in self.0.parts.palette_entries.iter().zip(palette) {
            entry.set_rgba(from_legacy(color, 1.0))?;
            entry.set_use_alpha(false)?;
        }
        Ok(())
    }

    // A bound selection follows the widget's Settings; a failed rebind drops the binding.
    fn widget_settings_changed(&self, settings: Option<&crate::settings::Settings>) {
        let bound = self
            .0
            .palette_binding
            .borrow()
            .as_ref()
            .map(|binding| (binding.settings.clone(), binding.hooks.clone()));
        let Some((bound, hooks)) = bound else {
            return;
        };
        let result = match settings {
            Some(settings) if settings.shares_settings_with(&bound) => return,
            Some(settings) => self.bind_palette_settings(settings, &hooks),
            None => self.unbind_palette_settings(),
        };
        if result.is_err() {
            self.0.palette_binding.take();
        }
        self.record(result);
    }

    pub fn with_palette_settings(
        settings: &crate::settings::Settings,
        hooks: &ColorPaletteHooks,
    ) -> Result<Self, ColorChooserError> {
        let selection = Self::new()?;
        selection.bind_palette_settings(settings, hooks)?;
        Ok(selection)
    }

    /// The binding commits before the widget adopts the Settings; the palette entries are
    /// then reloaded from gtk-color-palette.
    pub fn bind_palette_settings(
        &self,
        settings: &crate::settings::Settings,
        hooks: &ColorPaletteHooks,
    ) -> Result<(), ColorChooserError> {
        self.bind_palette_settings_for_screen(settings, hooks, &settings.screen())
    }

    pub fn bind_palette_settings_for_screen(
        &self,
        settings: &crate::settings::Settings,
        hooks: &ColorPaletteHooks,
        screen: &crate::gdk_desktop::GdkScreen,
    ) -> Result<(), ColorChooserError> {
        let registered = hooks.0.registry.get_for_screen(screen).map_err(source)?;
        if !registered.shares_settings_with(settings) {
            return Err(ColorChooserError::InvalidProperty);
        }
        let weak = self.weak();
        let handler = settings.connect_changed(move |event| {
            if event.name != LEGACY_COLOR_PALETTE_SETTING {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                let selection = ColorSelection(inner);
                let result = selection.refresh_palette_settings();
                selection.record(result);
            }
        });
        let binding = SelectionPaletteBinding {
            settings: settings.clone(),
            screen: screen.clone(),
            hooks: hooks.clone(),
            handler,
        };
        let retired = self.0.palette_binding.replace(Some(binding));
        drop(retired);
        self.widget().set_settings(Some(settings.clone()))?;
        self.refresh_palette_settings()
    }

    pub fn unbind_palette_settings(&self) -> Result<(), ColorChooserError> {
        let retired = self.0.palette_binding.take();
        drop(retired);
        Ok(())
    }

    fn bound_settings(&self) -> Option<crate::settings::Settings> {
        let binding = self.0.palette_binding.borrow();
        binding.as_ref().map(|binding| binding.settings.clone())
    }

    // Default palette entries are replaced slot by slot by a valid custom palette string.
    fn settings_palette(
        settings: &crate::settings::Settings,
    ) -> Result<Vec<GdkColor>, ColorChooserError> {
        let value = settings
            .observation(LEGACY_COLOR_PALETTE_SETTING)
            .map_err(source)?
            .value;
        let mut colors = Self::palette_from_string(crate::settings::DEFAULT_LEGACY_COLOR_PALETTE)?;
        if let crate::settings::SettingValue::Text(Some(text)) = value {
            if let Ok(custom) = Self::palette_from_string(&text) {
                if custom.len() > LEGACY_COLOR_PALETTE_SLOTS {
                    return Err(ColorChooserError::InvalidPalette);
                }
                colors[..custom.len()].copy_from_slice(&custom);
            }
        }
        Ok(colors)
    }

    fn refresh_palette_settings(&self) -> Result<(), ColorChooserError> {
        let Some(settings) = self.bound_settings() else {
            return Ok(());
        };
        self.0.state.borrow_mut().palette = Self::settings_palette(&settings)?;
        self.refresh_palette_entries()
    }

    /// palette_change_color: a bound selection saves through its hooks (which update the
    /// Settings and so every bound palette); an unbound one updates its own entries.
    fn palette_change_color(&self, index: usize, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        if index >= LEGACY_COLOR_PALETTE_SLOTS {
            return Err(ColorChooserError::InvalidPalette);
        }
        let binding = {
            let binding = self.0.palette_binding.borrow();
            binding.as_ref().map(|binding| {
                (
                    binding.settings.clone(),
                    binding.screen.clone(),
                    binding.hooks.clone(),
                )
            })
        };
        let color = legacy(clamped(rgba)?, true);
        match binding {
            Some((settings, screen, hooks)) => {
                let mut colors = Self::settings_palette(&settings)?;
                colors[index] = color;
                hooks.save_palette(&screen, &colors)
            }
            None => {
                self.0.state.borrow_mut().palette[index] = color;
                self.refresh_palette_entries()
            }
        }
    }

    /// The palette popup's Save color here: writes the current color into a palette slot.
    pub fn save_current_to_palette(&self, index: usize) -> Result<(), ColorChooserError> {
        self.palette_change_color(index, self.get_current_rgba())
    }

    pub fn get_property(&self, name: &str) -> Result<ColorControlValue, ColorChooserError> {
        match name {
            "current-rgba" => Ok(ColorControlValue::Rgba(self.get_current_rgba())),
            "current-color" => Ok(ColorControlValue::Color(self.get_current_color())),
            "current-alpha" => Ok(ColorControlValue::Alpha(self.get_current_alpha())),
            "has-opacity-control" => Ok(ColorControlValue::Bool(self.get_has_opacity_control())),
            "has-palette" => Ok(ColorControlValue::Bool(self.get_has_palette())),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        value: ColorControlValue,
    ) -> Result<(), ColorChooserError> {
        match (name, value) {
            ("current-rgba", ColorControlValue::Rgba(rgba)) => {
                self.store_current_rgba(rgba)?;
                self.update_color_notifying(true, Some("current-rgba"))
            }
            ("current-color", ColorControlValue::Color(color)) => self.set_current_color(color),
            ("current-alpha", ColorControlValue::Alpha(alpha)) => self.set_current_alpha(alpha),
            ("has-opacity-control", ColorControlValue::Bool(value)) => {
                self.set_has_opacity_control(value)
            }
            ("has-palette", ColorControlValue::Bool(value)) => self.set_has_palette(value),
            _ => Err(ColorChooserError::InvalidProperty),
        }
    }

    fn notify_properties(&self, properties: &[&'static str]) {
        let rgba = self.get_current_rgba();
        for property in properties {
            self.0
                .properties
                .emit(&ColorChooserChange::new(rgba, property));
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ColorChooserChange) + 'static,
    ) -> HandlerId {
        self.0.properties.connect(callback)
    }

    pub fn get_current_color(&self) -> GdkColor {
        legacy(self.0.state.borrow().rgba, true)
    }

    pub fn get_previous_color(&self) -> GdkColor {
        legacy(self.0.state.borrow().previous, true)
    }

    fn opaque_unless_alpha(&self, mut rgba: GdkRgba) -> GdkRgba {
        if !self.get_has_opacity_control() {
            rgba.alpha = 1.0;
        }
        rgba
    }

    pub fn get_current_rgba(&self) -> GdkRgba {
        self.opaque_unless_alpha(self.0.state.borrow().rgba)
    }

    pub fn get_previous_rgba(&self) -> GdkRgba {
        self.opaque_unless_alpha(self.0.state.borrow().previous)
    }

    pub fn get_current_alpha(&self) -> u16 {
        alpha16(self.get_current_rgba().alpha)
    }

    pub fn get_previous_alpha(&self) -> u16 {
        alpha16(self.get_previous_rgba().alpha)
    }

    pub fn get_has_opacity_control(&self) -> bool {
        self.0.state.borrow().has_opacity
    }

    pub fn get_has_palette(&self) -> bool {
        self.0.state.borrow().has_palette
    }

    /// The first current color also becomes the previous color unless one was set.
    pub fn set_current_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.store_current_rgba(rgba)?;
        self.update_color(true)
    }

    fn store_current_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.live()?;
        let rgba = clamped(rgba)?;
        let hsv = rgb_to_hsv(rgba)?;
        {
            let mut state = self.0.state.borrow_mut();
            state.rgba = rgba;
            state.hsv = hsv;
            if !state.default_set {
                state.previous = rgba;
            }
            state.default_set = true;
            state.default_alpha_set = true;
        }
        Ok(())
    }

    pub fn set_current_color(&self, color: GdkColor) -> Result<(), ColorChooserError> {
        self.live()?;
        let rgba = from_legacy(color, self.0.state.borrow().rgba.alpha);
        let hsv = rgb_to_hsv(rgba)?;
        {
            let mut state = self.0.state.borrow_mut();
            state.rgba = rgba;
            state.hsv = hsv;
            if !state.default_set {
                let alpha = state.previous.alpha;
                state.previous = GdkRgba::new(rgba.red, rgba.green, rgba.blue, alpha);
            }
            state.default_set = true;
        }
        self.update_color(true)
    }

    pub fn set_current_alpha(&self, alpha: u16) -> Result<(), ColorChooserError> {
        self.live()?;
        {
            let mut state = self.0.state.borrow_mut();
            state.rgba.alpha = f64::from(alpha) / SIXTEEN_BIT_SCALE;
            if !state.default_alpha_set {
                state.previous.alpha = state.rgba.alpha;
            }
            state.default_alpha_set = true;
        }
        self.update_color(true)
    }

    pub fn set_previous_rgba(&self, rgba: GdkRgba) -> Result<(), ColorChooserError> {
        self.live()?;
        let rgba = clamped(rgba)?;
        {
            let mut state = self.0.state.borrow_mut();
            state.previous = rgba;
            state.default_set = true;
            state.default_alpha_set = true;
        }
        self.update_color(false)
    }

    pub fn set_previous_color(&self, color: GdkColor) -> Result<(), ColorChooserError> {
        self.live()?;
        let alpha = self.0.state.borrow().previous.alpha;
        {
            let mut state = self.0.state.borrow_mut();
            state.previous = from_legacy(color, alpha);
            state.default_set = true;
        }
        self.update_color(false)
    }

    pub fn set_previous_alpha(&self, alpha: u16) -> Result<(), ColorChooserError> {
        self.live()?;
        {
            let mut state = self.0.state.borrow_mut();
            state.previous.alpha = f64::from(alpha) / SIXTEEN_BIT_SCALE;
            state.default_alpha_set = true;
        }
        self.update_color(false)
    }

    /// has-opacity-control shows the opacity row and makes the samples show translucency.
    pub fn set_has_opacity_control(&self, opacity: bool) -> Result<(), ColorChooserError> {
        self.live()?;
        if self.get_has_opacity_control() == opacity {
            return Ok(());
        }
        self.0.state.borrow_mut().has_opacity = opacity;
        self.refresh_visibility()?;
        self.update_color(false)?;
        self.notify_properties(&["has-opacity-control"]);
        Ok(())
    }

    pub fn set_has_palette(&self, palette: bool) -> Result<(), ColorChooserError> {
        self.live()?;
        if self.get_has_palette() == palette {
            return Ok(());
        }
        self.0.state.borrow_mut().has_palette = palette;
        self.refresh_visibility()?;
        self.notify_properties(&["has-palette"]);
        Ok(())
    }

    fn emit_changed(&self) {
        let rgba = self.get_current_rgba();
        self.0.class.clone().color_changed(self);
        self.0.changed.emit(&rgba);
    }

    pub fn palette_from_string(palette: &str) -> Result<Vec<GdkColor>, ColorChooserError> {
        palette
            .split(':')
            .map(|entry| GdkColor::parse(entry).map_err(|_| ColorChooserError::InvalidPalette))
            .collect()
    }

    pub fn palette_to_string(colors: &[GdkColor]) -> String {
        colors
            .iter()
            .map(|color| {
                format!(
                    "#{:02X}{:02X}{:02X}",
                    color.red >> PALETTE_CHANNEL_SHIFT,
                    color.green >> PALETTE_CHANNEL_SHIFT,
                    color.blue >> PALETTE_CHANNEL_SHIFT
                )
            })
            .collect::<Vec<_>>()
            .join(":")
    }

    pub fn connect_color_changed(&self, callback: impl Fn(&GdkRgba) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id) || self.0.properties.disconnect(id)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        self.0.last_error.borrow_mut().take()
    }
}

/// C strtod prefix: leading whitespace, then the longest decimal number, else zero.
fn leading_number(text: &str) -> f64 {
    let text = text.trim_start();
    let end = text
        .char_indices()
        .take_while(|(index, c)| {
            c.is_ascii_digit() || *c == '.' || (*index == 0 && (*c == '-' || *c == '+'))
        })
        .map(|(index, c)| index + c.len_utf8())
        .last()
        .unwrap_or(0);
    (0..=end)
        .rev()
        .find_map(|length| text[..length].parse::<f64>().ok())
        .unwrap_or(0.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ColorSelectionDialogProperty {
    ColorSelection,
    OkButton,
    CancelButton,
    HelpButton,
}

#[derive(Clone)]
pub enum ColorSelectionDialogValue {
    Selection(ColorSelection),
    Button(Button),
}

// DialogWindow owns the same selection and action bodies returned by the legacy
// accessors. Buttons use its real response dispatch and Windows action ordering.
#[derive(Clone)]
pub struct ColorSelectionDialog {
    dialog: crate::dialog::DialogWindow,
    selection: ColorSelection,
    ok: Button,
    cancel: Button,
    help: Button,
}

impl ColorSelectionDialog {
    /// GTK init then new: palette and opacity off, Cancel before default Select, hidden Help,
    /// "Color Selection" unless a title is given, and a non-resizable window.
    pub fn new(title: Option<&str>) -> Result<Self, ColorChooserError> {
        use crate::dialog::ResponseId;
        let title = title.unwrap_or(COLOR_SELECTION_DIALOG_TITLE);
        let dialog = crate::dialog::DialogWindow::new(Some(title), false).map_err(source)?;
        dialog
            .window()
            .widget()
            .set_constructed_type("GtkColorSelectionDialog", "window");
        dialog
            .get_content_area()
            .set_spacing(COLOR_SELECTION_DIALOG_CONTENT_SPACING)
            .map_err(source)?;
        let selection = ColorSelection::new()?;
        selection.set_has_palette(false)?;
        selection.set_has_opacity_control(false)?;
        dialog
            .get_content_area()
            .pack_start(OwnedWidget::new(selection.clone()), true, true, 0)
            .map_err(source)?;
        selection.widget().show()?;
        let cancel = dialog
            .add_button(COLOR_DIALOG_CANCEL_LABEL, ResponseId::CANCEL)
            .map_err(source)?;
        let ok = dialog
            .add_button(COLOR_DIALOG_SELECT_LABEL, ResponseId::OK)
            .map_err(source)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(source)?;
        let help = dialog
            .add_button(COLOR_SELECTION_DIALOG_HELP_LABEL, ResponseId::HELP)
            .map_err(source)?;
        help.widget().hide()?;
        dialog.window().set_resizable(false);
        Ok(Self {
            dialog,
            selection,
            ok,
            cancel,
            help,
        })
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.dialog.clone()
    }

    pub fn window(&self) -> Window {
        self.dialog.window()
    }

    pub fn color_selection(&self) -> ColorSelection {
        self.selection.clone()
    }

    pub fn property(&self, property: ColorSelectionDialogProperty) -> ColorSelectionDialogValue {
        use ColorSelectionDialogProperty as P;
        match property {
            P::ColorSelection => ColorSelectionDialogValue::Selection(self.color_selection()),
            P::OkButton => ColorSelectionDialogValue::Button(self.ok.clone()),
            P::CancelButton => ColorSelectionDialogValue::Button(self.cancel.clone()),
            P::HelpButton => ColorSelectionDialogValue::Button(self.help.clone()),
        }
    }
}

impl WidgetObject for ColorSelectionDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.dialog.forall_children()
    }
}

pub const DEFAULT_HSV_SIZE: i32 = 100;
pub const DEFAULT_HSV_RING_WIDTH: i32 = 10;
const HSV_HUE_KEY_STEP: f64 = 0.002;
const HSV_TRIANGLE_VERTICES: usize = 3;
const HSV_PIXEL_CENTER: f64 = 0.5;
const HSV_PICKER_RADIUS: f64 = 4.0;
const HSV_PICKER_OUTLINE: f64 = 1.0;
const HSV_HUE_MARKER_HALF_WIDTH: f64 = 0.75;
const HSV_PRIMARY_BUTTON: u32 = 1;

type Triangle = [[f64; 2]; HSV_TRIANGLE_VERTICES];

fn hsv_to_rgb(color: HsvColor) -> Result<[f64; 3], ColorChooserError> {
    crate::color::hsv_to_rgb(color).map_err(|_| ColorChooserError::InvalidColor)
}

fn rgb_to_hsv(rgba: GdkRgba) -> Result<HsvColor, ColorChooserError> {
    crate::color::rgb_to_hsv(rgba.red, rgba.green, rgba.blue)
        .map_err(|_| ColorChooserError::InvalidColor)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HsvMetrics {
    pub size: i32,
    pub ring_width: i32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HsvDrag {
    None,
    Hue,
    SaturationValue,
}

pub trait HsvClass {
    fn changed(&self, _selector: &Hsv) {}

    fn move_color(
        &self,
        selector: &Hsv,
        direction: WidgetFocusDirection,
    ) -> Result<(), ColorChooserError> {
        selector.move_default(direction)
    }
}

struct DefaultHsvClass;

impl HsvClass for DefaultHsvClass {}

struct HsvInner {
    image: Image,
    color: Cell<HsvColor>,
    metrics: Cell<HsvMetrics>,
    drag: Cell<HsvDrag>,
    focus_ring: Cell<bool>,
    class: RefCell<Rc<dyn HsvClass>>,
    changed: Signal<HsvColor>,
    moved: Signal<WidgetFocusDirection>,
    controller: RefCell<Option<crate::event_controller::EventController>>,
    latest: RefCell<Option<ColorChooserError>>,
}

impl Drop for HsvInner {
    fn drop(&mut self) {
        if let Some(controller) = self.controller.get_mut().take() {
            let _ = controller.detach();
        }
    }
}

/// Local ring/triangle selector with an owned profiled raster body and weak input
/// controller. Native cross-window pointer grabs and CSS focus chrome stay external.
#[derive(Clone)]
pub struct Hsv(Rc<HsvInner>);

#[derive(Clone)]
pub struct WeakHsv(Weak<HsvInner>);

impl WeakHsv {
    pub fn upgrade(&self) -> Option<Hsv> {
        self.0.upgrade().map(Hsv)
    }
}

impl WidgetObject for Hsv {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl Hsv {
    pub fn new() -> Result<Self, ColorChooserError> {
        Self::with_class(Rc::new(DefaultHsvClass))
    }

    pub fn with_class(class: Rc<dyn HsvClass>) -> Result<Self, ColorChooserError> {
        use crate::widget::{PropertyChange, WidgetChange};
        let metrics = HsvMetrics {
            size: DEFAULT_HSV_SIZE,
            ring_width: DEFAULT_HSV_RING_WIDTH,
        };
        let color = HsvColor {
            hue: 0.0,
            saturation: 0.0,
            value: 0.0,
        };
        let image = Image::new_from_surface(hsv_surface(color, metrics)?, RgbProfile::Srgb);
        image.widget().set_constructed_type("GtkHSV", "widget");
        image.widget().set_can_focus(true)?;
        let owner = Self(Rc::new(HsvInner {
            image,
            color: Cell::new(color),
            metrics: Cell::new(metrics),
            drag: Cell::new(HsvDrag::None),
            focus_ring: Cell::new(false),
            class: RefCell::new(class),
            changed: Signal::new(),
            moved: Signal::new(),
            controller: RefCell::new(None),
            latest: RefCell::new(None),
        }));
        let controller = crate::event_controller::EventController::with_class(
            &owner.widget(),
            Rc::new(HsvInput(owner.downgrade())),
        )
        .map_err(source)?;
        controller
            .set_propagation_phase(crate::event_controller::PropagationPhase::Target)
            .map_err(source)?;
        owner.0.controller.replace(Some(controller));
        let weak = owner.downgrade();
        owner.widget().connect_focus(move |request| {
            let Some(owner) = weak.upgrade() else {
                return false;
            };
            owner.focus(request.direction).unwrap_or_else(|error| {
                owner.0.latest.replace(Some(error));
                false
            })
        })?;
        // Hiding, desensitizing or destroying the selector ends any drag in progress.
        let weak = owner.downgrade();
        owner.widget().connect_changed(move |change| {
            let ends_drag = matches!(
                change,
                WidgetChange::Destroyed
                    | WidgetChange::Visible(PropertyChange { current: false, .. })
                    | WidgetChange::ChildVisible(PropertyChange { current: false, .. })
                    | WidgetChange::Sensitive(PropertyChange { current: false, .. })
            );
            if let (true, Some(owner)) = (ends_drag, weak.upgrade()) {
                owner.0.drag.set(HsvDrag::None);
                if matches!(change, WidgetChange::Destroyed) {
                    // GObject dispose drops every handler, pending ones of an emission included.
                    owner.0.changed.disconnect_all();
                    owner.0.moved.disconnect_all();
                }
            }
        })?;
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.image.widget()
    }

    pub fn image(&self) -> Image {
        self.0.image.clone()
    }

    pub fn downgrade(&self) -> WeakHsv {
        WeakHsv(Rc::downgrade(&self.0))
    }

    pub fn get_color(&self) -> HsvColor {
        self.0.color.get()
    }

    pub fn get_metrics(&self) -> HsvMetrics {
        self.0.metrics.get()
    }

    pub fn is_adjusting(&self) -> bool {
        self.0.drag.get() != HsvDrag::None && !self.widget().is_destroyed()
    }

    fn refresh(&self) -> Result<(), ColorChooserError> {
        let surface = hsv_surface(self.get_color(), self.get_metrics())?;
        let pixels = crate::image::ImagePixels::new(surface, RgbProfile::Srgb);
        self.0
            .image
            .set_from_pixels(Some(std::sync::Arc::new(pixels)))
            .map_err(source)?;
        self.widget().queue_draw()?;
        Ok(())
    }

    /// Terminal destroy: a destroyed selector refuses color, metrics and move requests.
    pub fn set_color(&self, color: HsvColor) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        hsv_to_rgb(color)?;
        self.0.color.set(color);
        let class = self.0.class.borrow().clone();
        class.changed(self);
        self.0.changed.emit(&color);
        self.refresh()
    }

    pub fn set_metrics(&self, metrics: HsvMetrics) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        let ring_fits = metrics
            .ring_width
            .checked_mul(2)
            .and_then(|width| width.checked_add(1))
            .is_some_and(|width| width <= metrics.size);
        if metrics.size <= 0 || metrics.ring_width <= 0 || !ring_fits {
            return Err(ColorChooserError::InvalidColor);
        }
        let same_size = self.get_metrics().size == metrics.size;
        self.0.metrics.set(metrics);
        self.refresh()?;
        if !same_size {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    fn triangle(&self) -> Triangle {
        hsv_triangle(self.get_color().hue, self.get_metrics(), self.center())
    }

    fn center(&self) -> [f64; 2] {
        [
            f64::from(self.widget().allocated_width()) / 2.0,
            f64::from(self.widget().allocated_height()) / 2.0,
        ]
    }

    pub fn move_color(&self, direction: WidgetFocusDirection) -> Result<(), ColorChooserError> {
        self.widget().ensure_live()?;
        self.0.moved.emit(&direction);
        let class = self.0.class.borrow().clone();
        class.move_color(self, direction)
    }

    pub fn move_default(&self, direction: WidgetFocusDirection) -> Result<(), ColorChooserError> {
        use WidgetFocusDirection as D;
        let mut color = self.get_color();
        let triangle = self.triangle();
        let on_ring = self.0.focus_ring.get();
        let mut point =
            hsv_picker(color, triangle).map(|coordinate| (coordinate + HSV_PIXEL_CENTER).floor());
        match direction {
            D::Up | D::Left if on_ring => color.hue += HSV_HUE_KEY_STEP,
            D::Down | D::Right if on_ring => color.hue -= HSV_HUE_KEY_STEP,
            D::Up => point[1] -= 1.0,
            D::Down => point[1] += 1.0,
            D::Left => point[0] -= 1.0,
            D::Right => point[0] += 1.0,
            _ => {}
        }
        if !on_ring && matches!(direction, D::Up | D::Down | D::Left | D::Right) {
            [color.saturation, color.value] = hsv_sv(point, triangle, self.center())?;
        }
        if color.hue < 0.0 {
            color.hue = 1.0;
        } else if color.hue > 1.0 {
            color.hue = 0.0;
        }
        self.set_color(color)
    }

    fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, ColorChooserError> {
        use WidgetFocusDirection as D;
        let on_ring = self.0.focus_ring.get();
        let next = if !self.widget().has_focus() {
            direction != D::TabBackward
        } else {
            match direction {
                D::Up | D::Left | D::TabBackward if !on_ring => true,
                D::Down | D::Right | D::TabForward if on_ring => false,
                _ => return Ok(false),
            }
        };
        self.0.focus_ring.set(next);
        self.widget().grab_focus()?;
        self.widget().queue_draw()?;
        Ok(true)
    }

    fn pointer(
        &self,
        kind: crate::gdk_event::GdkEventType,
        point: [f64; 2],
        primary: bool,
    ) -> Result<bool, ColorChooserError> {
        use crate::gdk_event::GdkEventType as E;
        if point.iter().any(|coordinate| !coordinate.is_finite()) {
            return Err(ColorChooserError::InvalidColor);
        }
        let mode = self.0.drag.get();
        let next = match kind {
            E::ButtonPress if primary && mode == HsvDrag::None => {
                let center = self.center();
                let radius = (point[0] - center[0]).hypot(point[1] - center[1]);
                let outer = f64::from(self.get_metrics().size) / 2.0;
                let inner = outer - f64::from(self.get_metrics().ring_width);
                if radius >= inner && radius <= outer {
                    HsvDrag::Hue
                } else if hsv_weights(point, self.triangle())
                    .is_some_and(|weights| weights.iter().all(|weight| *weight >= 0.0))
                {
                    HsvDrag::SaturationValue
                } else {
                    return Ok(false);
                }
            }
            E::MotionNotify if mode != HsvDrag::None => mode,
            E::ButtonRelease if primary && mode != HsvDrag::None => mode,
            _ => return Ok(false),
        };
        let released = kind == E::ButtonRelease;
        self.0.drag.set(if released { HsvDrag::None } else { next });
        let mut color = self.get_color();
        if next == HsvDrag::Hue {
            color.hue = hsv_hue(point, self.center());
        } else {
            [color.saturation, color.value] = hsv_sv(point, self.triangle(), self.center())?;
        }
        self.set_color(color)?;
        if kind == E::ButtonPress {
            self.widget().grab_focus()?;
            if self.0.drag.get() == next {
                self.0.focus_ring.set(next == HsvDrag::Hue);
            }
        }
        Ok(true)
    }

    pub fn set_class(&self, class: Rc<dyn HsvClass>) {
        let retired = self.0.class.replace(class);
        drop(retired);
    }

    pub fn connect_changed(&self, function: impl Fn(&HsvColor) + 'static) -> HandlerId {
        self.0.changed.connect(function)
    }

    pub fn connect_move(&self, function: impl Fn(&WidgetFocusDirection) + 'static) -> HandlerId {
        self.0.moved.connect(function)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler) || self.0.moved.disconnect(handler)
    }

    pub fn take_source_error(&self) -> Option<ColorChooserError> {
        self.0.latest.borrow_mut().take()
    }
}

struct HsvInput(WeakHsv);

impl crate::event_controller::EventControllerClass for HsvInput {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        use crate::accelerator as a;
        use crate::gdk_event::GdkEventType as E;
        let Some(owner) = self.0.upgrade() else {
            return Ok(false);
        };
        let modifiers = a::ACCEL_SHIFT
            | a::ACCEL_CONTROL
            | a::ACCEL_ALT
            | a::ACCEL_MOD4
            | a::ACCEL_SUPER
            | a::ACCEL_HYPER
            | a::ACCEL_META;
        let result = if event.get_event_type() == E::GrabBroken {
            owner.0.drag.set(HsvDrag::None);
            Ok(true)
        } else if event.get_event_type() == E::KeyPress
            && event.get_state().unwrap_or(0) & modifiers == 0
        {
            let name = event.get_keyval().and_then(crate::keysym::keyval_name);
            let direction = match name.as_deref() {
                Some("Up" | "KP_Up") => Some(WidgetFocusDirection::Up),
                Some("Down" | "KP_Down") => Some(WidgetFocusDirection::Down),
                Some("Left" | "KP_Left") => Some(WidgetFocusDirection::Left),
                Some("Right" | "KP_Right") => Some(WidgetFocusDirection::Right),
                _ => None,
            };
            match direction {
                Some(direction) => owner.move_color(direction).map(|_| true),
                None => Ok(false),
            }
        } else if let Some(point) = event.get_coords() {
            owner.pointer(
                event.get_event_type(),
                [point.x, point.y],
                event.get_button() == Some(HSV_PRIMARY_BUTTON),
            )
        } else {
            Ok(false)
        };
        result.map_err(|error| {
            owner.0.latest.replace(Some(error));
            crate::event_controller::ControllerError::InvalidEvent
        })
    }

    fn reset(
        &self,
        _controller: &crate::event_controller::EventController,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(owner) = self.0.upgrade() {
            owner.0.drag.set(HsvDrag::None);
        }
        Ok(())
    }
}

fn hsv_triangle(hue: f64, metrics: HsvMetrics, center: [f64; 2]) -> Triangle {
    let inner = f64::from(metrics.size) / 2.0 - f64::from(metrics.ring_width);
    std::array::from_fn(|index| {
        let angle = hue * std::f64::consts::TAU
            + index as f64 * std::f64::consts::TAU / HSV_TRIANGLE_VERTICES as f64;
        [
            (center[0] + angle.cos() * inner + HSV_PIXEL_CENTER).floor(),
            (center[1] - angle.sin() * inner + HSV_PIXEL_CENTER).floor(),
        ]
    })
}

fn hsv_hue(point: [f64; 2], center: [f64; 2]) -> f64 {
    (center[1] - point[1])
        .atan2(point[0] - center[0])
        .rem_euclid(std::f64::consts::TAU)
        / std::f64::consts::TAU
}

fn hsv_picker(color: HsvColor, [hue, black, white]: Triangle) -> [f64; 2] {
    std::array::from_fn(|axis| {
        black[axis]
            + (white[axis] - black[axis]) * color.value
            + (hue[axis] - white[axis]) * color.saturation * color.value
    })
}

fn hsv_weights(point: [f64; 2], [hue, black, white]: Triangle) -> Option<[f64; 3]> {
    let determinant =
        (white[0] - black[0]) * (hue[1] - black[1]) - (white[1] - black[1]) * (hue[0] - black[0]);
    if determinant == 0.0 {
        return None;
    }
    let white_weight = ((point[0] - black[0]) * (hue[1] - black[1])
        - (point[1] - black[1]) * (hue[0] - black[0]))
        / determinant;
    let hue_weight = ((white[0] - black[0]) * (point[1] - black[1])
        - (white[1] - black[1]) * (point[0] - black[0]))
        / determinant;
    Some([hue_weight, 1.0 - white_weight - hue_weight, white_weight])
}

fn hsv_sv(
    point: [f64; 2],
    [hue, black, white]: Triangle,
    center: [f64; 2],
) -> Result<[f64; 2], ColorChooserError> {
    let dot = |a: [f64; 2], b: [f64; 2]| a[0] * b[0] + a[1] * b[1];
    let subtract = |a: [f64; 2], b: [f64; 2]| [a[0] - b[0], a[1] - b[1]];
    let projection = |start: [f64; 2], end: [f64; 2]| {
        let axis = subtract(end, start);
        (dot(subtract(point, start), axis) / dot(axis, axis)).clamp(0.0, 1.0)
    };
    let result = if dot(subtract(white, center), subtract(point, black)) < 0.0 {
        [1.0, projection(black, hue)]
    } else if dot(subtract(hue, center), subtract(point, black)) < 0.0 {
        [0.0, projection(black, white)]
    } else if dot(subtract(black, center), subtract(point, hue)) < 0.0 {
        [projection(white, hue), 1.0]
    } else {
        let denominator = (white[0] - black[0]) * (hue[1] - white[1])
            - (white[1] - black[1]) * (hue[0] - white[0]);
        if denominator == 0.0 {
            return Err(ColorChooserError::InvalidColor);
        }
        let raw_value = ((point[0] - black[0]) * (hue[1] - white[1])
            - (point[1] - black[1]) * (hue[0] - white[0]))
            / denominator;
        if raw_value <= 0.0 {
            [0.0, 0.0]
        } else {
            let value = raw_value.min(1.0);
            let axis = usize::from((hue[1] - white[1]).abs() >= (hue[0] - white[0]).abs());
            let saturation = (point[axis] - black[axis] - value * (white[axis] - black[axis]))
                / (value * (hue[axis] - white[axis]));
            [saturation.clamp(0.0, 1.0), value]
        }
    };
    if result.iter().any(|value| !value.is_finite()) {
        Err(ColorChooserError::InvalidColor)
    } else {
        Ok(result)
    }
}

/// Black or white marker color contrasting with the current value.
fn hsv_marker(color: HsvColor) -> [f64; 3] {
    if color.value > HSV_PIXEL_CENTER {
        [0.0; 3]
    } else {
        [1.0; 3]
    }
}

fn hsv_surface(color: HsvColor, metrics: HsvMetrics) -> Result<CpuSurface, ColorChooserError> {
    let size = metrics.size as u32;
    let mut surface = CpuSurface::new(
        PixelDimensions::new(size, size).map_err(source)?,
        crate::surface::RgbaPixel::TRANSPARENT,
    )
    .map_err(source)?;
    let center = [f64::from(size) / 2.0; 2];
    let outer = f64::from(size) / 2.0;
    let inner = outer - f64::from(metrics.ring_width);
    let triangle = hsv_triangle(color.hue, metrics, center);
    let picker = hsv_picker(color, triangle);
    let full = |hue| {
        hsv_to_rgb(HsvColor {
            hue,
            saturation: 1.0,
            value: 1.0,
        })
    };
    let hue_rgb = full(color.hue)?;
    let angle = color.hue * std::f64::consts::TAU;
    let channel =
        |value: f64| (value.clamp(0.0, 1.0) * f64::from(u8::MAX) + HSV_PIXEL_CENTER) as u8;
    for y in 0..size {
        for x in 0..size {
            let point = [f64::from(x), f64::from(y)];
            let [dx, dy] = [point[0] - center[0], point[1] - center[1]];
            let radius = dx.hypot(dy);
            let rgb = if radius >= inner && radius <= outer {
                let distance = (dx * angle.sin() + dy * angle.cos()).abs();
                let radial = dx * angle.cos() - dy * angle.sin();
                if distance <= HSV_HUE_MARKER_HALF_WIDTH && radial >= inner {
                    hsv_marker(color)
                } else {
                    full(hsv_hue(point, center))?
                }
            } else if let Some(weights) = hsv_weights(point, triangle)
                .filter(|weights| weights.iter().all(|weight| *weight >= 0.0))
            {
                let picker_distance = (point[0] - picker[0]).hypot(point[1] - picker[1]);
                if (picker_distance - HSV_PICKER_RADIUS).abs() <= HSV_PICKER_OUTLINE {
                    hsv_marker(color)
                } else {
                    hue_rgb.map(|channel| channel * weights[0] + weights[2])
                }
            } else {
                continue;
            };
            let pixel = crate::surface::RgbaPixel::new(
                channel(rgb[0]),
                channel(rgb[1]),
                channel(rgb[2]),
                u8::MAX,
            );
            surface.set_pixel(x, y, pixel).map_err(source)?;
        }
    }
    Ok(surface)
}
