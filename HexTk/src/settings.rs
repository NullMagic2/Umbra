//! Module: hex_toolkit.settings
//! Purpose: Own display settings, typed defaults and layered application overrides.
//! Created: 2026-10-27
//! Architecture: An explicit registry shares display identities and property schemas;
//! session/default sources survive application reset and queued legacy inputs replay on schema
//! install. XSettings hydration supplies the session layer; four Xft options share one typed
//! resolver. settings.ini files fill the default/theme layers; explicit bindings drive theme,
//! key theme, user CSS, icon theme and input-method consumers.
//! GTK3.24.52 gtksettings.c defines the retained deprecated ignored settings below; no legacy
//! module loader, GTK implementation or GLib registry is included.

use crate::gdk_desktop::GdkScreen;
use crate::signal::{HandlerId, Signal};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub const ALTERNATIVE_BUTTON_ORDER_SETTING: &str = "gtk-alternative-button-order";

pub const XFT_ANTIALIAS_SETTING: &str = "gtk-xft-antialias";
pub const XFT_HINTING_SETTING: &str = "gtk-xft-hinting";
pub const XFT_HINTSTYLE_SETTING: &str = "gtk-xft-hintstyle";
pub const XFT_RGBA_SETTING: &str = "gtk-xft-rgba";
pub const XFT_FONT_OPTIONS_SETTINGS: [&str; 4] = [
    XFT_ANTIALIAS_SETTING,
    XFT_HINTING_SETTING,
    XFT_HINTSTYLE_SETTING,
    XFT_RGBA_SETTING,
];

pub const CURSOR_ASPECT_RATIO_SETTING: &str = "gtk-cursor-aspect-ratio";
pub const SPLIT_CURSOR_SETTING: &str = "gtk-split-cursor";
pub const DEFAULT_CURSOR_ASPECT_RATIO: f32 = 0.04;

pub const DEFAULT_DOUBLE_CLICK_MILLISECONDS: u32 = 400;
pub const DEFAULT_DOUBLE_CLICK_DISTANCE: u32 = 5;
pub const DEFAULT_LONG_PRESS_MILLISECONDS: u32 = 500;
pub const PRIMARY_BUTTON_WARPS_SLIDER_SETTING: &str = "gtk-primary-button-warps-slider";
pub const DEFAULT_PRIMARY_BUTTON_WARPS_SLIDER: bool = true;
pub const ENABLE_PRIMARY_PASTE_SETTING: &str = "gtk-enable-primary-paste";
pub const DEFAULT_ENABLE_PRIMARY_PASTE: bool = true;
pub const ERROR_BELL_SETTING: &str = "gtk-error-bell";
pub const DEFAULT_ERROR_BELL: bool = true;
pub const OVERLAY_SCROLLING_SETTING: &str = "gtk-overlay-scrolling";
pub const DEFAULT_OVERLAY_SCROLLING: bool = true;
pub const THEME_NAME_SETTING: &str = "gtk-theme-name";
pub const PREFER_DARK_THEME_SETTING: &str = "gtk-application-prefer-dark-theme";
pub const KEY_THEME_NAME_SETTING: &str = "gtk-key-theme-name";
pub const ICON_THEME_NAME_SETTING: &str = "gtk-icon-theme-name";
pub const IM_MODULE_SETTING: &str = "gtk-im-module";
pub const MODULES_SETTING: &str = "gtk-modules";
pub const FONTCONFIG_TIMESTAMP_SETTING: &str = "gtk-fontconfig-timestamp";
pub const PRINT_BACKENDS_SETTING: &str = "gtk-print-backends";
pub const PRINT_PREVIEW_COMMAND_SETTING: &str = "gtk-print-preview-command";
pub const DEFAULT_THEME_NAME: &str = "Adwaita";
pub const DEFAULT_ICON_THEME_NAME: &str = "Adwaita";
pub const DEFAULT_PRINT_BACKENDS: &str = "file,cups";
pub const DEFAULT_PRINT_PREVIEW_COMMAND: &str =
    "evince --unlink-tempfile --preview --print-settings %s %f";
/// GTK style provider priorities for theme, settings and user CSS admissions.
pub const STYLE_PROVIDER_PRIORITY_THEME: u32 = 200;
pub const STYLE_PROVIDER_PRIORITY_SETTINGS: u32 = 400;
pub const STYLE_PROVIDER_PRIORITY_USER: u32 = 800;
const THEME_ENVIRONMENT: &str = "GTK_THEME";
const IM_MODULE_ENVIRONMENT: &str = "GTK_IM_MODULE";
const DATA_PREFIX_ENVIRONMENT: &str = "GTK_DATA_PREFIX";
const DARK_THEME_VARIANT: &str = "dark";
const KEY_THEME_VARIANT: &str = "keys";
const THEME_VARIANT_SEPARATOR: char = ':';
const IM_MODULE_SEPARATOR: char = ':';
const SETTINGS_KEY_FILE_GROUP: &str = "Settings";
const SETTINGS_FILE_NAME: &str = "settings.ini";
const USER_CSS_FILE_NAME: &str = "gtk.css";
const GTK_CONFIG_DIRECTORY: &str = "gtk-3.0";
const THEME_DIRECTORY: &str = "themes";
const HOME_THEME_DIRECTORY: &str = ".themes";
const ICON_DIRECTORY: &str = "icons";
const HOME_ICON_DIRECTORY: &str = ".icons";
const PIXMAP_DIRECTORY: &str = "pixmaps";
const SHARE_DIRECTORY: &str = "share";
/// Theme CSS lookup walks gtk-3.N directories down by two, then falls back to gtk-3.0.
const THEME_VERSION_STEP: u32 = 2;
const THEME_VERSION_FLOOR: u32 = 14;
const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share/:/usr/share/";
const XDG_DEFAULT_CONFIG_DIRS: &str = "/etc/xdg";
const DEFAULT_DATA_PREFIX: &str = "/usr";
const DEFAULT_SYSCONF_DIRECTORY: &str = "/etc";
const ROOT_DIRECTORY: &str = "/";
pub const DEFAULT_LEGACY_COLOR_PALETTE: &str = "black:white:gray50:red:purple:blue:light blue:green:yellow:orange:lavender:brown:goldenrod4:dodger blue:pink:light green:gray10:gray30:gray75:gray90";
const SETTINGS_PARSER_FRACTION_DIGITS: usize = 6;
const SETTINGS_I64_UPPER_EXCLUSIVE: f64 = 9_223_372_036_854_775_808.0;
const SETTINGS_U64_UPPER_EXCLUSIVE: f64 = 18_446_744_073_709_551_616.0;
pub const DEFAULT_DND_DRAG_THRESHOLD: i64 = 8;
const DEFAULT_TIMEOUT_INITIAL_MS: i64 = 500;
const DEFAULT_TIMEOUT_REPEAT_MS: i64 = 50;
const DEFAULT_TIMEOUT_EXPAND_MS: i64 = 500;
const DEFAULT_TOOLTIP_TIMEOUT_MS: i64 = 500;
const DEFAULT_TOOLTIP_BROWSE_TIMEOUT_MS: i64 = 60;
const DEFAULT_TOOLTIP_BROWSE_MODE_TIMEOUT_MS: i64 = 500;
const DEFAULT_MENU_POPUP_DELAY_MS: i64 = 225;
const DEFAULT_MENU_POPDOWN_DELAY_MS: i64 = 1000;
const DEFAULT_RECENT_FILES_LIMIT: i64 = 50;

/// Type-qualified owned payloads replace boxed/object pointers; equality is identity.
#[derive(Clone)]
pub struct SettingBoxedValue {
    type_id: std::any::TypeId,
    value: Option<Rc<dyn std::any::Any>>,
}

impl SettingBoxedValue {
    pub fn new<T: std::any::Any>(value: T) -> Self {
        Self::from_rc(Rc::new(value))
    }

    pub fn from_rc<T: std::any::Any>(value: Rc<T>) -> Self {
        Self {
            type_id: std::any::TypeId::of::<T>(),
            value: Some(value),
        }
    }

    pub fn null<T: std::any::Any>() -> Self {
        Self {
            type_id: std::any::TypeId::of::<T>(),
            value: None,
        }
    }

    pub fn type_id(&self) -> std::any::TypeId {
        self.type_id
    }

    pub fn downcast<T: std::any::Any>(&self) -> Option<Rc<T>> {
        self.value.as_ref()?.clone().downcast::<T>().ok()
    }

    pub fn is_null(&self) -> bool {
        self.value.is_none()
    }
}

impl std::fmt::Debug for SettingBoxedValue {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SettingBoxedValue")
            .field("type_id", &self.type_id)
            .field("is_null", &self.is_null())
            .finish()
    }
}

impl PartialEq for SettingBoxedValue {
    fn eq(&self, other: &Self) -> bool {
        self.type_id == other.type_id
            && match (&self.value, &other.value) {
                (Some(left), Some(right)) => Rc::ptr_eq(left, right),
                (None, None) => true,
                _ => false,
            }
    }
}

impl Eq for SettingBoxedValue {}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingValue {
    Boolean(bool),
    Integer(i64),
    Unsigned(u64),
    Boxed(SettingBoxedValue),
    Float(f32),
    Double(f64),
    Expression(Option<String>),
    Text(Option<String>),
    Colors(BTreeMap<String, crate::gdk_values::GdkColor>),
}

/// Numeric storage is explicit, not the host C ABI. The legacy signed domain keeps full i64; sized
/// domains apply source casts before range validation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SettingIntegerWidth {
    Byte,
    Int32,
    Long64,
}

impl SettingIntegerWidth {
    fn signed_bounds(self) -> (i64, i64) {
        match self {
            Self::Byte => (i64::from(i8::MIN), i64::from(i8::MAX)),
            Self::Int32 => (i64::from(i32::MIN), i64::from(i32::MAX)),
            Self::Long64 => (i64::MIN, i64::MAX),
        }
    }

    fn unsigned_maximum(self) -> u64 {
        match self {
            Self::Byte => u64::from(u8::MAX),
            Self::Int32 => u64::from(u32::MAX),
            Self::Long64 => u64::MAX,
        }
    }

    fn cast_signed(self, value: i64) -> i64 {
        match self {
            Self::Byte => i64::from(value as i8),
            Self::Int32 => i64::from(value as i32),
            Self::Long64 => value,
        }
    }

    pub(crate) fn cast_unsigned(self, value: i64) -> u64 {
        match self {
            Self::Byte => u64::from(value as u8),
            Self::Int32 => u64::from(value as u32),
            Self::Long64 => value as u64,
        }
    }

    pub(crate) fn unsigned_value(self, value: u64) -> SettingValue {
        match self {
            Self::Byte | Self::Int32 => SettingValue::Integer(value as i64),
            Self::Long64 => SettingValue::Unsigned(value),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum SettingDomain {
    Boolean,
    Integer {
        minimum: i64,
        maximum: i64,
    },
    SignedInteger {
        width: SettingIntegerWidth,
        minimum: i64,
        maximum: i64,
    },
    UnsignedInteger {
        width: SettingIntegerWidth,
        minimum: u64,
        maximum: u64,
    },
    Enumeration(Vec<crate::style_values::RcEnumValue>),
    Flags(Vec<crate::style_values::RcFlagsValue>),
    Boxed(std::any::TypeId),
    Double {
        minimum: f64,
        maximum: f64,
    },
    Float {
        minimum: f32,
        maximum: f32,
    },
    Text,
    Colors,
}

fn valid_text(text: &str) -> bool {
    !text.contains('\0')
}

impl SettingDomain {
    fn accepts(&self, value: &SettingValue) -> bool {
        match (self, value) {
            (Self::Boolean, SettingValue::Boolean(_)) => true,
            (Self::Integer { minimum, maximum }, SettingValue::Integer(value)) => {
                value >= minimum && value <= maximum
            }
            (
                Self::SignedInteger {
                    width,
                    minimum,
                    maximum,
                },
                SettingValue::Integer(value),
            ) => {
                let (storage_minimum, storage_maximum) = width.signed_bounds();
                value >= minimum
                    && value <= maximum
                    && *value >= storage_minimum
                    && *value <= storage_maximum
            }
            (
                Self::UnsignedInteger {
                    width,
                    minimum,
                    maximum,
                },
                value,
            ) => {
                let unsigned = match value {
                    SettingValue::Integer(value)
                        if *width != SettingIntegerWidth::Long64 && *value >= 0 =>
                    {
                        Some(*value as u64)
                    }
                    SettingValue::Unsigned(value) if *width == SettingIntegerWidth::Long64 => {
                        Some(*value)
                    }
                    _ => None,
                };
                unsigned.is_some_and(|value| {
                    value >= *minimum && value <= *maximum && value <= width.unsigned_maximum()
                })
            }
            (Self::Enumeration(values), SettingValue::Integer(value)) => i32::try_from(*value)
                .is_ok_and(|value| values.iter().any(|entry| entry.value == value)),
            (Self::Flags(values), SettingValue::Integer(value)) => {
                u32::try_from(*value).is_ok_and(|value| {
                    value & !values.iter().fold(0, |bits, entry| bits | entry.value) == 0
                })
            }
            (Self::Boxed(expected), SettingValue::Boxed(value)) => *expected == value.type_id(),
            (Self::Double { minimum, maximum }, SettingValue::Double(value)) => {
                value.is_finite() && value >= minimum && value <= maximum
            }
            (Self::Float { minimum, maximum }, SettingValue::Double(value)) => {
                value.is_finite() && *value >= f64::from(*minimum) && *value <= f64::from(*maximum)
            }
            (Self::Text, SettingValue::Text(value)) => value.as_deref().is_none_or(valid_text),
            (Self::Colors, SettingValue::Colors(values)) => {
                values.keys().all(|name| valid_text(name))
            }
            _ => false,
        }
    }

    fn coerce(&self, value: SettingValue) -> Result<SettingValue, SettingsError> {
        // The declared single-precision type is resolved before range validation.
        let value = match (self, value) {
            (Self::Double { .. }, SettingValue::Float(value)) => {
                SettingValue::Double(f64::from(value))
            }
            (Self::Float { .. }, SettingValue::Float(value)) => {
                SettingValue::Double(f64::from(value))
            }
            (Self::Float { .. }, SettingValue::Double(value)) => {
                SettingValue::Double(f64::from(value as f32))
            }
            (Self::UnsignedInteger { width, .. }, SettingValue::Unsigned(value))
                if value <= width.unsigned_maximum() =>
            {
                width.unsigned_value(value)
            }
            (
                Self::UnsignedInteger {
                    width: SettingIntegerWidth::Long64,
                    ..
                },
                SettingValue::Integer(value),
            ) if value >= 0 => SettingValue::Unsigned(value as u64),
            (_, value) => value,
        };
        self.accepts(&value)
            .then_some(value)
            .ok_or(SettingsError::InvalidValue)
    }

    // Schema validation: finite float bounds, ordered integer bounds and named enum/flag values.
    fn validate(&self) -> Result<(), SettingsError> {
        let named = |name: &str, nickname: &str| {
            !name.is_empty() && valid_text(name) && valid_text(nickname)
        };
        let valid = match self {
            Self::Float { minimum, maximum } => minimum.is_finite() && maximum.is_finite(),
            Self::Double { minimum, maximum } => minimum.is_finite() && maximum.is_finite(),
            Self::SignedInteger {
                width,
                minimum,
                maximum,
            } => {
                let (storage_minimum, storage_maximum) = width.signed_bounds();
                minimum <= maximum && *minimum >= storage_minimum && *maximum <= storage_maximum
            }
            Self::UnsignedInteger {
                width,
                minimum,
                maximum,
            } => minimum <= maximum && *maximum <= width.unsigned_maximum(),
            Self::Enumeration(values) => {
                !values.is_empty()
                    && values
                        .iter()
                        .all(|value| named(&value.name, &value.nickname))
            }
            Self::Flags(values) => values
                .iter()
                .all(|value| named(&value.name, &value.nickname)),
            _ => true,
        };
        valid.then_some(()).ok_or(SettingsError::InvalidValue)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingSpec {
    pub name: String,
    pub domain: SettingDomain,
    pub default: SettingValue,
    pub read_only: bool,
    pub ignored: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum SettingSource {
    Default,
    Theme,
    Session,
    Application,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SettingObservation {
    pub value: SettingValue,
    pub source: SettingSource,
    pub origin: Option<String>,
}

// Detailed notices read the effective current value at each delivery/restart;
// previous retains the first request's preceding observation for Rust callers.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingNotification {
    pub name: String,
    pub previous: SettingObservation,
    pub current: SettingObservation,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SettingsError {
    UnknownProperty,
    InvalidName,
    InvalidValue,
    ReadOnly,
    Duplicate,
    ParserRequired,
    ScreenClosed,
}

impl std::fmt::Display for SettingsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "settings: {self:?}")
    }
}

impl std::error::Error for SettingsError {}

pub type SettingParser = dyn Fn(&str) -> Result<SettingValue, SettingsError>;

struct SettingSchema {
    spec: SettingSpec,
    parser: Option<Rc<SettingParser>>,
}

struct RegistryInner {
    schemas: RefCell<BTreeMap<String, Rc<SettingSchema>>>,
    screens: RefCell<Vec<(GdkScreen, Rc<SettingsInner>)>>,
    default: RefCell<Option<GdkScreen>>,
    numeric_decimal_separator: RefCell<Rc<str>>,
}

#[derive(Clone)]
pub struct SettingsRegistry(Rc<RegistryInner>);

impl Default for SettingsRegistry {
    fn default() -> Self {
        Self::new()
    }
}

struct SettingsInner {
    screen: GdkScreen,
    values: RefCell<BTreeMap<String, BTreeMap<SettingSource, SettingObservation>>>,
    notify: Signal<SettingNotification>,
    queued: RefCell<BTreeMap<String, QueuedSetting>>,
    // Restart flags of notifications currently being delivered, by setting name.
    active_notifications: RefCell<BTreeMap<String, Rc<Cell<bool>>>>,
}

#[derive(Clone)]
pub struct Settings(Rc<SettingsInner>, SettingsRegistry);

impl SettingsRegistry {
    pub fn new() -> Self {
        let registry = Self(Rc::new(RegistryInner {
            schemas: RefCell::new(BTreeMap::new()),
            screens: RefCell::new(Vec::new()),
            default: RefCell::new(None),
            numeric_decimal_separator: RefCell::new(Rc::from(".")),
        }));
        for spec in builtin_specs() {
            let parser = settings_domain_parser(&spec.domain);
            registry
                .install_schema(spec, parser)
                .expect("valid builtin setting schema");
        }
        registry
    }

    /// RC double tokens and numeric-to-text transforms share this caller-owned locale convention
    /// (default C decimal point).
    pub fn set_numeric_decimal_separator(&self, separator: &str) -> Result<(), SettingsError> {
        if separator.is_empty() || !valid_text(separator) {
            return Err(SettingsError::InvalidValue);
        }
        self.0
            .numeric_decimal_separator
            .replace(Rc::from(separator));
        Ok(())
    }

    pub fn numeric_decimal_separator(&self) -> Rc<str> {
        self.0.numeric_decimal_separator.borrow().clone()
    }

    pub fn set_default_screen(&self, screen: Option<&GdkScreen>) -> Result<(), SettingsError> {
        if screen.is_some_and(|screen| screen.display().is_closed()) {
            return Err(SettingsError::ScreenClosed);
        }
        self.0.default.replace(screen.cloned());
        Ok(())
    }

    pub fn get_default(&self) -> Result<Option<Settings>, SettingsError> {
        let screen = self.0.default.borrow().clone();
        screen
            .map(|screen| self.get_for_screen(&screen))
            .transpose()
    }

    pub fn get_for_screen(&self, screen: &GdkScreen) -> Result<Settings, SettingsError> {
        if screen.display().is_closed() {
            return Err(SettingsError::ScreenClosed);
        }
        let mut screens = self.0.screens.borrow_mut();
        if let Some((_, inner)) = screens
            .iter()
            .find(|(candidate, _)| candidate.display() == screen.display())
        {
            return Ok(Settings(inner.clone(), self.clone()));
        }
        let inner = Rc::new(SettingsInner {
            screen: screen.clone(),
            values: RefCell::new(BTreeMap::new()),
            notify: Signal::new(),
            queued: RefCell::new(BTreeMap::new()),
            active_notifications: RefCell::new(BTreeMap::new()),
        });
        screens.push((screen.clone(), inner.clone()));
        Ok(Settings(inner, self.clone()))
    }

    pub fn install_property(&self, spec: SettingSpec) -> Result<(), SettingsError> {
        let parser = settings_domain_parser(&spec.domain);
        self.install_schema(spec, parser)
    }

    /// gtk_settings_install_property_parser refuses a missing parser (g_return_if_fail);
    /// install_property picks the type's parser itself.
    pub fn install_property_parser(
        &self,
        spec: SettingSpec,
        parser: Option<Rc<SettingParser>>,
    ) -> Result<(), SettingsError> {
        if parser.is_none() {
            return Err(SettingsError::ParserRequired);
        }
        self.install_schema(spec, parser)
    }

    /// Install a schema; every display then notifies the property once, after replaying any
    /// queued legacy input for it.
    fn install_schema(
        &self,
        mut spec: SettingSpec,
        parser: Option<Rc<SettingParser>>,
    ) -> Result<(), SettingsError> {
        if !spec
            .name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphabetic)
        {
            return Err(SettingsError::InvalidName);
        }
        spec.name = spec.name.replace('_', "-");
        check_name(&spec.name)?;
        spec.domain.validate()?;
        let parser_required = match &spec.domain {
            SettingDomain::Flags(_) | SettingDomain::Boxed(_) => true,
            SettingDomain::Colors => spec.name != "color-hash",
            _ => false,
        };
        if parser_required && parser.is_none() {
            return Err(SettingsError::ParserRequired);
        }
        spec.default = spec.domain.coerce(spec.default)?;
        if self.0.schemas.borrow().contains_key(&spec.name) {
            return Err(SettingsError::Duplicate);
        }
        let name = spec.name.clone();
        self.0
            .schemas
            .borrow_mut()
            .insert(name.clone(), Rc::new(SettingSchema { spec, parser }));
        let settings: Vec<_> = self
            .0
            .screens
            .borrow()
            .iter()
            .map(|(_, inner)| Settings(inner.clone(), self.clone()))
            .collect();
        for instance in settings {
            let previous = instance.observation(&name)?;
            if instance.0.queued.borrow().contains_key(&name) {
                let _ = instance.apply_queued_property(&name, false);
            }
            let current = instance.observation(&name)?;
            instance.notify(SettingNotification {
                name: name.clone(),
                previous,
                current,
            });
        }
        Ok(())
    }

    pub fn list_properties(&self) -> Vec<SettingSpec> {
        self.0
            .schemas
            .borrow()
            .values()
            .map(|schema| schema.spec.clone())
            .collect()
    }

    fn schema(&self, name: &str) -> Result<Rc<SettingSchema>, SettingsError> {
        self.0
            .schemas
            .borrow()
            .get(name)
            .cloned()
            .ok_or(SettingsError::UnknownProperty)
    }
}

impl Settings {
    // The four Xft settings resolve together: unknown keywords keep defaults, disabled hinting
    // overrides style, and a known RGB order selects subpixel only when antialiasing is on.
    pub fn font_options(&self) -> Result<crate::gdk_desktop::GdkFontOptions, SettingsError> {
        use crate::gdk_desktop::{
            GdkFontAntialias, GdkFontHintMetrics, GdkFontHintStyle, GdkFontOptions,
            GdkFontSubpixelOrder,
        };
        let integer = |name| match self.get(name)? {
            SettingValue::Integer(value) => Ok(value),
            _ => Err(SettingsError::InvalidValue),
        };
        let text = |name| match self.get(name)? {
            SettingValue::Text(value) => Ok(value),
            _ => Err(SettingsError::InvalidValue),
        };
        let antialias = integer(XFT_ANTIALIAS_SETTING)?;
        let hinting = integer(XFT_HINTING_SETTING)?;
        let hint_style = text(XFT_HINTSTYLE_SETTING)?;
        let rgba = text(XFT_RGBA_SETTING)?;
        let hint_style = match hinting {
            0 => GdkFontHintStyle::None,
            1 => match hint_style.as_deref() {
                Some("hintnone") => GdkFontHintStyle::None,
                Some("hintslight") => GdkFontHintStyle::Slight,
                Some("hintmedium") => GdkFontHintStyle::Medium,
                Some("hintfull") => GdkFontHintStyle::Full,
                _ => GdkFontHintStyle::Default,
            },
            _ => GdkFontHintStyle::Default,
        };
        let subpixel_order = match rgba.as_deref() {
            Some("rgb") => GdkFontSubpixelOrder::Rgb,
            Some("bgr") => GdkFontSubpixelOrder::Bgr,
            Some("vrgb") => GdkFontSubpixelOrder::Vrgb,
            Some("vbgr") => GdkFontSubpixelOrder::Vbgr,
            _ => GdkFontSubpixelOrder::Default,
        };
        let antialias = match antialias {
            0 => GdkFontAntialias::None,
            1 if subpixel_order != GdkFontSubpixelOrder::Default => GdkFontAntialias::Subpixel,
            1 => GdkFontAntialias::Gray,
            _ => GdkFontAntialias::Default,
        };
        Ok(GdkFontOptions {
            antialias,
            subpixel_order,
            hint_style,
            hint_metrics: GdkFontHintMetrics::On,
            variations: None,
        })
    }

    pub fn screen(&self) -> GdkScreen {
        self.0.screen.clone()
    }

    pub fn shares_settings_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn observation(&self, name: &str) -> Result<SettingObservation, SettingsError> {
        let layered = self
            .0
            .values
            .borrow()
            .get(name)
            .and_then(|sources| sources.last_key_value())
            .map(|(_, value)| value.clone());
        if let Some(value) = layered {
            return Ok(value);
        }
        Ok(SettingObservation {
            value: self.1.schema(name)?.spec.default.clone(),
            source: SettingSource::Default,
            origin: None,
        })
    }

    pub fn source_observation(
        &self,
        name: &str,
        source: SettingSource,
    ) -> Result<Option<SettingObservation>, SettingsError> {
        self.1.schema(name)?;
        Ok(self
            .0
            .values
            .borrow()
            .get(name)
            .and_then(|values| values.get(&source))
            .cloned())
    }

    pub fn get(&self, name: &str) -> Result<SettingValue, SettingsError> {
        Ok(self.observation(name)?.value)
    }

    /// Direct typed properties bypass RC parsing and use application precedence; reads return owned
    /// observations. Native propagation stays with display services.
    pub fn property(&self, name: &str) -> Result<SettingValue, SettingsError> {
        self.get(name)
    }

    pub fn set_property(&self, name: &str, value: SettingValue) -> Result<(), SettingsError> {
        self.commit_source_value(name, value, SettingSource::Application, None, false, true)
    }

    pub fn set_property_value(
        &self,
        name: &str,
        value: SettingValue,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        let input = match value {
            SettingValue::Integer(value) => SettingInput::Long(value),
            SettingValue::Float(value) => SettingInput::Float(value),
            SettingValue::Double(value) => SettingInput::Double(value),
            SettingValue::Expression(value) => SettingInput::Expression(value),
            SettingValue::Text(value) => SettingInput::String(value),
            _ => return Err(SettingsError::InvalidValue),
        };
        self.set_input_property(name, input, origin)
    }

    pub fn set_long_property(
        &self,
        name: &str,
        value: i64,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        self.set_property_value(name, SettingValue::Integer(value), origin)
    }

    pub fn set_double_property(
        &self,
        name: &str,
        value: f64,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        self.set_property_value(name, SettingValue::Double(value), origin)
    }

    pub fn set_string_property(
        &self,
        name: &str,
        value: Option<&str>,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        let value = value.ok_or(SettingsError::InvalidValue)?;
        self.set_property_value(name, SettingValue::Text(Some(value.to_owned())), origin)
    }

    pub fn set_source_value(
        &self,
        name: &str,
        value: SettingValue,
        source: SettingSource,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        self.commit_source_value(name, value, source, origin, false, true)
    }

    // Queued legacy input may write read-only settings. A layer below the effective source
    // changes nothing visible and does not notify.
    fn commit_source_value(
        &self,
        name: &str,
        value: SettingValue,
        source: SettingSource,
        origin: Option<&str>,
        queued: bool,
        notify: bool,
    ) -> Result<(), SettingsError> {
        if source != SettingSource::Application && self.0.screen.display().is_closed() {
            return Err(SettingsError::ScreenClosed);
        }
        if origin.is_some_and(|origin| !valid_text(origin)) {
            return Err(SettingsError::InvalidValue);
        }
        let schema = self.1.schema(name)?;
        if schema.spec.read_only && !queued {
            return Err(SettingsError::ReadOnly);
        }
        let value = schema.spec.domain.coerce(value)?;
        let previous = self.observation(name)?;
        self.0
            .values
            .borrow_mut()
            .entry(name.to_owned())
            .or_default()
            .insert(
                source,
                SettingObservation {
                    value,
                    source,
                    origin: origin.map(str::to_owned),
                },
            );
        if notify && source >= previous.source {
            self.notify_change(name, previous)?;
        }
        Ok(())
    }

    fn notify_change(&self, name: &str, previous: SettingObservation) -> Result<(), SettingsError> {
        let current = self.observation(name)?;
        self.notify(SettingNotification {
            name: name.to_owned(),
            previous,
            current,
        });
        Ok(())
    }

    pub fn clear_source_value(
        &self,
        name: &str,
        source: SettingSource,
    ) -> Result<bool, SettingsError> {
        self.clear_source_value_qualified(name, source, None)
    }

    pub fn clear_source_value_if_origin(
        &self,
        name: &str,
        source: SettingSource,
        origin: &str,
    ) -> Result<bool, SettingsError> {
        self.clear_source_value_qualified(name, source, Some(origin))
    }

    fn clear_source_value_qualified(
        &self,
        name: &str,
        source: SettingSource,
        required_origin: Option<&str>,
    ) -> Result<bool, SettingsError> {
        if self.0.screen.display().is_closed() {
            return Err(SettingsError::ScreenClosed);
        }
        let previous = self.observation(name)?;
        let removed = {
            let mut values = self.0.values.borrow_mut();
            let Some(sources) = values.get_mut(name) else {
                return Ok(false);
            };
            let matches = sources.get(&source).is_some_and(|observation| {
                required_origin.is_none_or(|origin| observation.origin.as_deref() == Some(origin))
            });
            matches.then(|| sources.remove(&source))
        };
        if removed.is_none() {
            return Ok(false);
        }
        if source >= previous.source {
            self.notify_change(name, previous)?;
        }
        Ok(true)
    }

    pub fn reset_property(&self, name: &str) -> Result<(), SettingsError> {
        let previous = self.observation(name)?;
        let retired = self
            .0
            .values
            .borrow_mut()
            .get_mut(name)
            .and_then(|sources| sources.remove(&SettingSource::Application));
        drop(retired);
        self.notify_change(name, previous)
    }

    pub fn parse_and_set(
        &self,
        name: &str,
        text: &str,
        source: SettingSource,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        if !valid_text(text) {
            return Err(SettingsError::InvalidValue);
        }
        let schema = self.1.schema(name)?;
        let value = if let Some(parser) = schema.parser.as_ref() {
            parser(text)?
        } else {
            match &schema.spec.domain {
                SettingDomain::Boolean => {
                    let parsed = match text.trim().to_ascii_lowercase().as_str() {
                        "1" | "t" | "true" | "y" | "yes" => Ok(true),
                        "0" | "f" | "false" | "n" | "no" => Ok(false),
                        _ => Err(()),
                    };
                    SettingValue::Boolean(parsed.map_err(invalid)?)
                }
                SettingDomain::Integer { .. } | SettingDomain::SignedInteger { .. } => {
                    SettingValue::Integer(text.trim().parse().map_err(invalid)?)
                }
                SettingDomain::UnsignedInteger { width, .. } => {
                    width.unsigned_value(text.trim().parse().map_err(invalid)?)
                }
                SettingDomain::Enumeration(values) => SettingValue::Integer(i64::from(
                    crate::style_values::rc_property_parse_enum(text, values).map_err(invalid)?,
                )),
                SettingDomain::Flags(values) => SettingValue::Integer(i64::from(
                    crate::style_values::rc_property_parse_flags(text, values).map_err(invalid)?,
                )),
                SettingDomain::Boxed(_) => return Err(SettingsError::ParserRequired),
                SettingDomain::Double { .. } | SettingDomain::Float { .. } => {
                    SettingValue::Double(text.trim().parse().map_err(invalid)?)
                }
                SettingDomain::Text => SettingValue::Text(Some(text.to_owned())),
                SettingDomain::Colors => return Err(SettingsError::ReadOnly),
            }
        };
        self.set_source_value(name, value, source, origin)
    }

    pub fn connect_changed(&self, callback: impl Fn(&SettingNotification) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.notify.disconnect(id)
    }
}

fn invalid<E>(_: E) -> SettingsError {
    SettingsError::InvalidValue
}

fn check_name(name: &str) -> Result<(), SettingsError> {
    if name.is_empty()
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    {
        return Err(SettingsError::InvalidName);
    }
    Ok(())
}

const I32_MAX: i64 = i32::MAX as i64;

fn builtin_spec(
    name: &str,
    domain: SettingDomain,
    default: SettingValue,
    ignored: bool,
) -> SettingSpec {
    SettingSpec {
        name: name.to_owned(),
        domain,
        default,
        read_only: false,
        ignored,
    }
}

fn int32_domain(minimum: i64, maximum: i64) -> SettingDomain {
    SettingDomain::SignedInteger {
        width: SettingIntegerWidth::Int32,
        minimum,
        maximum,
    }
}

fn builtin_specs() -> Vec<SettingSpec> {
    let mut specs = Vec::new();
    let boolean = |name, default, ignored| {
        builtin_spec(
            name,
            SettingDomain::Boolean,
            SettingValue::Boolean(default),
            ignored,
        )
    };
    let text = |name, default: Option<&str>, ignored| {
        let default = SettingValue::Text(default.map(str::to_owned));
        builtin_spec(name, SettingDomain::Text, default, ignored)
    };
    let int32 = |name, minimum, maximum, default, ignored| {
        let domain = int32_domain(minimum, maximum);
        builtin_spec(name, domain, SettingValue::Integer(default), ignored)
    };
    for (name, default) in [
        ("gtk-show-input-method-menu", false),
        ("gtk-show-unicode-menu", false),
        ("gtk-can-change-accels", false),
        ("gtk-keynav-wrap-around", true),
        ("gtk-keynav-cursor-only", false),
        ("gtk-touchscreen-mode", false),
    ] {
        specs.push(boolean(name, default, true));
    }
    for (name, minimum, maximum, default) in [
        (
            "gtk-timeout-initial",
            0,
            I32_MAX,
            DEFAULT_TIMEOUT_INITIAL_MS,
        ),
        ("gtk-timeout-repeat", 0, I32_MAX, DEFAULT_TIMEOUT_REPEAT_MS),
        ("gtk-timeout-expand", 0, I32_MAX, DEFAULT_TIMEOUT_EXPAND_MS),
        (
            "gtk-tooltip-timeout",
            0,
            I32_MAX,
            DEFAULT_TOOLTIP_TIMEOUT_MS,
        ),
        (
            "gtk-tooltip-browse-timeout",
            0,
            I32_MAX,
            DEFAULT_TOOLTIP_BROWSE_TIMEOUT_MS,
        ),
        (
            "gtk-tooltip-browse-mode-timeout",
            0,
            I32_MAX,
            DEFAULT_TOOLTIP_BROWSE_MODE_TIMEOUT_MS,
        ),
        ("gtk-menu-bar-popup-delay", 0, I32_MAX, 0),
        (
            "gtk-menu-popup-delay",
            0,
            I32_MAX,
            DEFAULT_MENU_POPUP_DELAY_MS,
        ),
        (
            "gtk-menu-popdown-delay",
            0,
            I32_MAX,
            DEFAULT_MENU_POPDOWN_DELAY_MS,
        ),
        (
            "gtk-recent-files-limit",
            -1,
            I32_MAX,
            DEFAULT_RECENT_FILES_LIMIT,
        ),
        ("gtk-scrolled-window-placement", 0, 3, 0),
        ("gtk-visible-focus", 0, 2, 1),
        ("gtk-im-preedit-style", 0, 2, 1),
        ("gtk-im-status-style", 0, 2, 1),
    ] {
        specs.push(int32(name, minimum, maximum, default, true));
    }
    for (name, default) in [
        ("gtk-fallback-icon-theme", None),
        ("gtk-file-chooser-backend", None),
        ("gtk-icon-sizes", None),
        ("gtk-color-scheme", Some("")),
    ] {
        specs.push(text(name, default, true));
    }
    specs.push(SettingSpec {
        read_only: true,
        ..builtin_spec(
            "color-hash",
            SettingDomain::Colors,
            SettingValue::Colors(BTreeMap::new()),
            true,
        )
    });
    specs.push(int32(
        "gtk-dnd-drag-threshold",
        1,
        I32_MAX,
        DEFAULT_DND_DRAG_THRESHOLD,
        false,
    ));
    for (name, default) in [
        ("gtk-enable-animations", true),
        (ERROR_BELL_SETTING, DEFAULT_ERROR_BELL),
        ("gtk-entry-select-on-focus", true),
        ("gtk-button-images", false),
    ] {
        specs.push(boolean(name, default, false));
    }
    for (name, default) in [
        ("gtk-double-click-time", DEFAULT_DOUBLE_CLICK_MILLISECONDS),
        ("gtk-double-click-distance", DEFAULT_DOUBLE_CLICK_DISTANCE),
        ("gtk-long-press-time", DEFAULT_LONG_PRESS_MILLISECONDS),
    ] {
        specs.push(int32(name, 0, I32_MAX, i64::from(default), false));
    }
    for (name, default, ignored) in [
        // Dialog and MessageDialog read this to apply set_alternative_button_order.
        (
            ALTERNATIVE_BUTTON_ORDER_SETTING,
            crate::dialog_actions::DEFAULT_ALTERNATIVE_BUTTON_ORDER,
            false,
        ),
        ("gtk-alternative-sort-arrows", false, false),
        ("gtk-application-prefer-dark-theme", false, false),
        ("gtk-auto-mnemonics", true, true),
        ("gtk-cursor-blink", true, false),
        ("gtk-dialogs-use-header", false, false),
        ("gtk-enable-accels", true, false),
        ("gtk-enable-event-sounds", true, false),
        ("gtk-enable-input-feedback-sounds", true, false),
        ("gtk-enable-mnemonics", true, false),
        (
            ENABLE_PRIMARY_PASTE_SETTING,
            DEFAULT_ENABLE_PRIMARY_PASTE,
            false,
        ),
        ("gtk-enable-tooltips", true, true),
        ("gtk-keynav-use-caret", false, false),
        ("gtk-label-select-on-focus", true, false),
        ("gtk-menu-images", false, false),
        (OVERLAY_SCROLLING_SETTING, DEFAULT_OVERLAY_SCROLLING, false),
        (
            PRIMARY_BUTTON_WARPS_SLIDER_SETTING,
            DEFAULT_PRIMARY_BUTTON_WARPS_SLIDER,
            false,
        ),
        ("gtk-recent-files-enabled", true, false),
        ("gtk-shell-shows-app-menu", false, false),
        ("gtk-shell-shows-desktop", true, false),
        ("gtk-shell-shows-menubar", false, false),
        (SPLIT_CURSOR_SETTING, true, false),
    ] {
        specs.push(boolean(name, default, ignored));
    }
    for (name, minimum, maximum, default, ignored) in [
        ("gtk-cursor-blink-time", 100, I32_MAX, 1200, false),
        ("gtk-cursor-blink-timeout", 1, I32_MAX, 10, false),
        ("gtk-cursor-theme-size", 0, 128, 0, false),
        ("gtk-recent-files-max-age", -1, I32_MAX, 30, false),
        ("gtk-toolbar-icon-size", 0, 6, 3, true),
        ("gtk-toolbar-style", 0, 3, 3, true),
        (XFT_ANTIALIAS_SETTING, -1, 1, -1, false),
        ("gtk-xft-dpi", -1, 1024 * 1024, -1, false),
        (XFT_HINTING_SETTING, -1, 1, -1, false),
    ] {
        specs.push(int32(name, minimum, maximum, default, ignored));
    }
    for name in [
        "gtk-entry-password-hint-timeout",
        "gtk-fontconfig-timestamp",
    ] {
        let domain = SettingDomain::UnsignedInteger {
            width: SettingIntegerWidth::Int32,
            minimum: 0,
            maximum: u64::from(u32::MAX),
        };
        specs.push(builtin_spec(name, domain, SettingValue::Integer(0), false));
    }
    for (name, default) in [
        ("gtk-color-palette", Some(DEFAULT_LEGACY_COLOR_PALETTE)),
        ("gtk-cursor-theme-name", None),
        (
            "gtk-decoration-layout",
            Some("menu:minimize,maximize,close"),
        ),
        ("gtk-font-name", Some("Sans 10")),
        (ICON_THEME_NAME_SETTING, Some(DEFAULT_ICON_THEME_NAME)),
        ("gtk-im-module", None),
        ("gtk-key-theme-name", None),
        ("gtk-menu-bar-accel", Some("F10")),
        ("gtk-modules", None),
        (PRINT_BACKENDS_SETTING, Some(DEFAULT_PRINT_BACKENDS)),
        (
            PRINT_PREVIEW_COMMAND_SETTING,
            Some(DEFAULT_PRINT_PREVIEW_COMMAND),
        ),
        ("gtk-sound-theme-name", Some("freedesktop")),
        (THEME_NAME_SETTING, Some(DEFAULT_THEME_NAME)),
        ("gtk-titlebar-double-click", Some("toggle-maximize")),
        ("gtk-titlebar-middle-click", Some("none")),
        ("gtk-titlebar-right-click", Some("menu")),
        (XFT_HINTSTYLE_SETTING, None),
        (XFT_RGBA_SETTING, None),
    ] {
        specs.push(text(name, default, false));
    }
    let aspect = SettingDomain::Float {
        minimum: 0.0,
        maximum: 1.0,
    };
    let default = SettingValue::Double(f64::from(DEFAULT_CURSOR_ASPECT_RATIO));
    specs.push(builtin_spec(
        CURSOR_ASPECT_RATIO_SETTING,
        aspect,
        default,
        false,
    ));
    for spec in &mut specs {
        if let Some(values) = builtin_enum_values(&spec.name) {
            spec.domain = SettingDomain::Enumeration(values);
        }
    }
    specs
}

fn builtin_enum_values(name: &str) -> Option<Vec<crate::style_values::RcEnumValue>> {
    let names: &'static [(&str, &str, i64)] = match name {
        "gtk-toolbar-style" => &[
            ("GTK_TOOLBAR_ICONS", "icons", 0),
            ("GTK_TOOLBAR_TEXT", "text", 1),
            ("GTK_TOOLBAR_BOTH", "both", 2),
            ("GTK_TOOLBAR_BOTH_HORIZ", "both-horiz", 3),
        ],
        "gtk-toolbar-icon-size" => &[
            ("GTK_ICON_SIZE_INVALID", "invalid", 0),
            ("GTK_ICON_SIZE_MENU", "menu", 1),
            ("GTK_ICON_SIZE_SMALL_TOOLBAR", "small-toolbar", 2),
            ("GTK_ICON_SIZE_LARGE_TOOLBAR", "large-toolbar", 3),
            ("GTK_ICON_SIZE_BUTTON", "button", 4),
            ("GTK_ICON_SIZE_DND", "dnd", 5),
            ("GTK_ICON_SIZE_DIALOG", "dialog", 6),
        ],
        "gtk-visible-focus" => &[
            ("GTK_POLICY_ALWAYS", "always", 0),
            ("GTK_POLICY_AUTOMATIC", "automatic", 1),
            ("GTK_POLICY_NEVER", "never", 2),
            ("GTK_POLICY_EXTERNAL", "external", 3),
        ],
        "gtk-scrolled-window-placement" => &[
            ("GTK_CORNER_TOP_LEFT", "top-left", 0),
            ("GTK_CORNER_BOTTOM_LEFT", "bottom-left", 1),
            ("GTK_CORNER_TOP_RIGHT", "top-right", 2),
            ("GTK_CORNER_BOTTOM_RIGHT", "bottom-right", 3),
        ],
        "gtk-im-preedit-style" => &[
            ("GTK_IM_PREEDIT_NOTHING", "nothing", 0),
            ("GTK_IM_PREEDIT_CALLBACK", "callback", 1),
            ("GTK_IM_PREEDIT_NONE", "none", 2),
        ],
        "gtk-im-status-style" => &[
            ("GTK_IM_STATUS_NOTHING", "nothing", 0),
            ("GTK_IM_STATUS_CALLBACK", "callback", 1),
            ("GTK_IM_STATUS_NONE", "none", 2),
        ],
        _ => return None,
    };
    Some(
        names
            .iter()
            .map(|(name, nickname, value)| crate::style_values::RcEnumValue {
                value: *value as i32,
                name: (*name).to_owned(),
                nickname: (*nickname).to_owned(),
            })
            .collect(),
    )
}

fn settings_enum_parser(values: &[crate::style_values::RcEnumValue]) -> Rc<SettingParser> {
    let values = values.to_vec();
    Rc::new(move |input| {
        crate::style_values::rc_property_parse_enum(input, &values)
            .map(|value| SettingValue::Integer(i64::from(value)))
            .map_err(|_| SettingsError::InvalidValue)
    })
}

fn boxed_settings_parser<T: std::any::Any>(
    parser: fn(&str) -> Result<T, crate::style_values::StyleValueError>,
) -> Rc<SettingParser> {
    Rc::new(move |input| {
        parser(input)
            .map(|value| SettingValue::Boxed(SettingBoxedValue::new(value)))
            .map_err(|_| SettingsError::InvalidValue)
    })
}

fn settings_domain_parser(domain: &SettingDomain) -> Option<Rc<SettingParser>> {
    match domain {
        SettingDomain::Enumeration(values) => Some(settings_enum_parser(values)),
        SettingDomain::Flags(values) => {
            let values = values.clone();
            Some(Rc::new(move |input| {
                crate::style_values::rc_property_parse_flags(input, &values)
                    .map(|value| SettingValue::Integer(i64::from(value)))
                    .map_err(|_| SettingsError::InvalidValue)
            }))
        }
        SettingDomain::Boxed(type_id)
            if *type_id == std::any::TypeId::of::<crate::gdk_values::GdkColor>() =>
        {
            Some(boxed_settings_parser(
                crate::style_values::rc_property_parse_color,
            ))
        }
        SettingDomain::Boxed(type_id)
            if *type_id == std::any::TypeId::of::<crate::widget_layout::Border>() =>
        {
            Some(boxed_settings_parser(
                crate::style_values::rc_property_parse_border,
            ))
        }
        SettingDomain::Boxed(type_id)
            if *type_id == std::any::TypeId::of::<crate::style_values::RcRequisition>() =>
        {
            Some(boxed_settings_parser(
                crate::style_values::rc_property_parse_requisition,
            ))
        }
        _ => None,
    }
}

// Legacy settings keep the latest raw value even before the schema exists. Failed conversion
// preserves the queue and prior effective value.
#[derive(Clone, Debug, PartialEq)]
pub enum SettingInput {
    Long(i64),
    Float(f32),
    Double(f64),
    String(Option<String>),
    Expression(Option<String>),
}

#[derive(Clone, Debug, PartialEq)]
struct QueuedSetting {
    input: SettingInput,
    origin: Option<String>,
    source: SettingSource,
}

impl Settings {
    // A notification raised for a setting already being delivered restarts that delivery with
    // the current value instead of nesting.
    fn notify(&self, mut notification: SettingNotification) {
        let running = self
            .0
            .active_notifications
            .borrow()
            .get(&notification.name)
            .cloned();
        if let Some(restart) = running {
            restart.set(true);
            return;
        }
        let restart = Rc::new(Cell::new(true));
        self.0
            .active_notifications
            .borrow_mut()
            .insert(notification.name.clone(), restart.clone());
        while restart.replace(false) {
            let Ok(current) = self.observation(&notification.name) else {
                break;
            };
            notification.current = current;
            let handlers = self.0.notify.snapshot_ids();
            self.0
                .notify
                .emit_in(&notification, &handlers, |_, ()| false, || restart.get());
        }
        self.0
            .active_notifications
            .borrow_mut()
            .remove(&notification.name);
    }

    pub fn set_input_property(
        &self,
        name: &str,
        input: SettingInput,
        origin: Option<&str>,
    ) -> Result<(), SettingsError> {
        self.set_source_input_property(name, input, origin, SettingSource::Application)
    }

    /// Queues one raw input for a source layer, as GTK's internal set_property_value does for
    /// settings files and theme settings, then converts it when the schema exists.
    pub fn set_source_input_property(
        &self,
        name: &str,
        input: SettingInput,
        origin: Option<&str>,
        source: SettingSource,
    ) -> Result<(), SettingsError> {
        if self.0.screen.display().is_closed() {
            return Err(SettingsError::ScreenClosed);
        }
        if name.is_empty() || !valid_text(name) {
            return Err(SettingsError::InvalidName);
        }
        if origin.is_some_and(|value| !valid_text(value)) {
            return Err(SettingsError::InvalidValue);
        }
        if matches!(&input, SettingInput::String(Some(text)) | SettingInput::Expression(Some(text))
            if !valid_text(text))
        {
            return Err(SettingsError::InvalidValue);
        }
        let name: String = name
            .bytes()
            .map(|byte| {
                if byte.is_ascii_alphanumeric() || byte == b'-' {
                    char::from(byte)
                } else {
                    '-'
                }
            })
            .collect();
        self.0.queued.borrow_mut().insert(
            name.clone(),
            QueuedSetting {
                input,
                origin: origin.map(str::to_owned),
                source,
            },
        );
        self.apply_queued_property(&name, true)
    }

    // A queued input without an installed schema stays pending for install_property.
    fn apply_queued_property(&self, name: &str, notify: bool) -> Result<(), SettingsError> {
        let queued = self
            .0
            .queued
            .borrow()
            .get(name)
            .cloned()
            .ok_or(SettingsError::UnknownProperty)?;
        let Ok(schema) = self.1.schema(name) else {
            return Ok(());
        };
        let decimal_separator = self.1.numeric_decimal_separator();
        let value = convert_queued_setting(&schema, &queued.input, &decimal_separator)?;
        self.commit_source_value(
            name,
            value,
            queued.source,
            queued.origin.as_deref(),
            true,
            notify,
        )
    }

    pub fn queued_property(&self, name: &str) -> Option<(SettingInput, Option<String>)> {
        self.0
            .queued
            .borrow()
            .get(name)
            .map(|queued| (queued.input.clone(), queued.origin.clone()))
    }
}

fn convert_queued_setting(
    schema: &SettingSchema,
    input: &SettingInput,
    decimal_separator: &str,
) -> Result<SettingValue, SettingsError> {
    if let Some(parser) = &schema.parser {
        let token = match input {
            SettingInput::Long(value) => value.to_string(),
            SettingInput::Double(value) => setting_decimal(*value, decimal_separator),
            SettingInput::String(value) => setting_quoted(value.as_deref().unwrap_or("")),
            SettingInput::Expression(Some(value)) => value.clone(),
            SettingInput::Float(_) | SettingInput::Expression(None) => {
                return Err(SettingsError::InvalidValue);
            }
        };
        return schema.spec.domain.coerce(parser(&token)?);
    }
    let value = match (&schema.spec.domain, input) {
        (SettingDomain::Boolean, SettingInput::Long(value)) => SettingValue::Boolean(*value != 0),
        (SettingDomain::Integer { .. }, SettingInput::Long(value)) => SettingValue::Integer(*value),
        (SettingDomain::SignedInteger { width, .. }, SettingInput::Long(value)) => {
            SettingValue::Integer(width.cast_signed(*value))
        }
        (SettingDomain::SignedInteger { width, .. }, SettingInput::Float(value)) => {
            SettingValue::Integer(setting_sized_integer(f64::from(*value), *width)?)
        }
        (SettingDomain::SignedInteger { width, .. }, SettingInput::Double(value)) => {
            SettingValue::Integer(setting_sized_integer(*value, *width)?)
        }
        (SettingDomain::UnsignedInteger { width, .. }, SettingInput::Long(value)) => {
            width.unsigned_value(width.cast_unsigned(*value))
        }
        (SettingDomain::UnsignedInteger { width, .. }, SettingInput::Float(value)) => {
            width.unsigned_value(setting_unsigned(f64::from(*value), *width)?)
        }
        (SettingDomain::UnsignedInteger { width, .. }, SettingInput::Double(value)) => {
            width.unsigned_value(setting_unsigned(*value, *width)?)
        }
        (SettingDomain::Enumeration(_), SettingInput::Long(value)) => {
            SettingValue::Integer(i64::from(*value as i32))
        }
        (SettingDomain::Integer { .. }, SettingInput::Float(value)) => {
            SettingValue::Integer(setting_integer(f64::from(*value))?)
        }
        (SettingDomain::Integer { .. }, SettingInput::Double(value)) => {
            SettingValue::Integer(setting_integer(*value)?)
        }
        (SettingDomain::Double { .. }, SettingInput::Long(value)) => {
            SettingValue::Double(*value as f64)
        }
        (SettingDomain::Float { .. }, SettingInput::Long(value)) => {
            SettingValue::Double(f64::from(*value as f32))
        }
        (
            SettingDomain::Double { .. } | SettingDomain::Float { .. },
            SettingInput::Float(value),
        ) => SettingValue::Double(f64::from(*value)),
        (
            SettingDomain::Double { .. } | SettingDomain::Float { .. },
            SettingInput::Double(value),
        ) => SettingValue::Double(*value),
        (SettingDomain::Text, SettingInput::Long(value)) => {
            SettingValue::Text(Some(value.to_string()))
        }
        (SettingDomain::Text, SettingInput::Float(value)) => {
            SettingValue::Text(Some(setting_decimal(f64::from(*value), decimal_separator)))
        }
        (SettingDomain::Text, SettingInput::Double(value)) => {
            SettingValue::Text(Some(setting_decimal(*value, decimal_separator)))
        }
        (SettingDomain::Text, SettingInput::String(value) | SettingInput::Expression(value)) => {
            SettingValue::Text(value.clone())
        }
        _ => return Err(SettingsError::InvalidValue),
    };
    schema.spec.domain.coerce(value)
}

// Out-of-domain float-to-integer casts are undefined in C, so safe Rust refuses them. Truncation
// precedes the range check so fractions just below zero keep source conversion.
fn setting_sized_integer(value: f64, width: SettingIntegerWidth) -> Result<i64, SettingsError> {
    let value = value.trunc();
    let (minimum, maximum) = width.signed_bounds();
    if !value.is_finite()
        || value < minimum as f64
        || width == SettingIntegerWidth::Long64 && value >= SETTINGS_I64_UPPER_EXCLUSIVE
        || width != SettingIntegerWidth::Long64 && value > maximum as f64
    {
        return Err(SettingsError::InvalidValue);
    }
    Ok(value as i64)
}

fn setting_unsigned(value: f64, width: SettingIntegerWidth) -> Result<u64, SettingsError> {
    let value = value.trunc();
    if !value.is_finite()
        || value < 0.0
        || width == SettingIntegerWidth::Long64 && value >= SETTINGS_U64_UPPER_EXCLUSIVE
        || width != SettingIntegerWidth::Long64 && value > width.unsigned_maximum() as f64
    {
        return Err(SettingsError::InvalidValue);
    }
    Ok(value as u64)
}

fn setting_integer(value: f64) -> Result<i64, SettingsError> {
    if !value.is_finite() || value < i64::MIN as f64 || value >= SETTINGS_I64_UPPER_EXCLUSIVE {
        return Err(SettingsError::InvalidValue);
    }
    Ok(value as i64)
}

fn setting_decimal(value: f64, decimal_separator: &str) -> String {
    crate::color::ascii_fixed_to_string(value, SETTINGS_PARSER_FRACTION_DIGITS, decimal_separator)
}

fn setting_quoted(value: &str) -> String {
    let mut quoted = String::from('"');
    for byte in value.bytes() {
        match byte {
            b'\n' => quoted.push_str("\\n"),
            b'\r' => quoted.push_str("\\r"),
            b'\t' => quoted.push_str("\\t"),
            b'\x08' => quoted.push_str("\\b"),
            b'\x0c' => quoted.push_str("\\f"),
            b'\x0b' => quoted.push_str("\\v"),
            b'\\' => quoted.push_str("\\\\"),
            b'"' => quoted.push_str("\\\""),
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => {
                use std::fmt::Write;
                let _ = write!(quoted, "\\{byte:03o}");
            }
        }
    }
    quoted.push('"');
    quoted
}

/// XDG and GTK installation directories captured once, as GLib caches its directory queries.
/// Empty or unset XDG variables fall back to the XDG base-directory defaults.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SettingsDirectories {
    pub home: PathBuf,
    pub user_data: PathBuf,
    pub user_config: PathBuf,
    pub system_data: Vec<PathBuf>,
    pub system_config: Vec<PathBuf>,
    pub data_prefix: PathBuf,
    pub sysconf: PathBuf,
}

impl SettingsDirectories {
    pub fn from_environment() -> Self {
        let variable = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let home = variable("HOME").map_or_else(|| PathBuf::from(ROOT_DIRECTORY), PathBuf::from);
        let list = |name: &str, default: &str| -> Vec<PathBuf> {
            let value = variable(name).unwrap_or_else(|| default.into());
            std::env::split_paths(&value)
                .filter(|path| !path.as_os_str().is_empty())
                .collect()
        };
        Self {
            user_data: variable("XDG_DATA_HOME")
                .map_or_else(|| home.join(".local").join(SHARE_DIRECTORY), PathBuf::from),
            user_config: variable("XDG_CONFIG_HOME")
                .map_or_else(|| home.join(".config"), PathBuf::from),
            system_data: list("XDG_DATA_DIRS", XDG_DEFAULT_DATA_DIRS),
            system_config: list("XDG_CONFIG_DIRS", XDG_DEFAULT_CONFIG_DIRS),
            data_prefix: variable(DATA_PREFIX_ENVIRONMENT)
                .map_or_else(|| PathBuf::from(DEFAULT_DATA_PREFIX), PathBuf::from),
            sysconf: PathBuf::from(DEFAULT_SYSCONF_DIRECTORY),
            home,
        }
    }

    /// GTK's settings.ini files, lowest precedence first: data prefix, sysconf, XDG config
    /// directories from least to most important, then the user configuration.
    pub fn settings_files(&self) -> Vec<PathBuf> {
        let mut files = vec![
            self.data_prefix
                .join(SHARE_DIRECTORY)
                .join(GTK_CONFIG_DIRECTORY)
                .join(SETTINGS_FILE_NAME),
            self.sysconf
                .join(GTK_CONFIG_DIRECTORY)
                .join(SETTINGS_FILE_NAME),
        ];
        files.extend(self.system_config.iter().rev().map(|directory| {
            directory
                .join(GTK_CONFIG_DIRECTORY)
                .join(SETTINGS_FILE_NAME)
        }));
        files.push(
            self.user_config
                .join(GTK_CONFIG_DIRECTORY)
                .join(SETTINGS_FILE_NAME),
        );
        files
    }

    pub fn user_css_file(&self) -> PathBuf {
        self.user_config
            .join(GTK_CONFIG_DIRECTORY)
            .join(USER_CSS_FILE_NAME)
    }

    /// GTK's default icon search path: user data, home, then system data icons and pixmaps.
    pub fn icon_search_path(&self) -> Vec<PathBuf> {
        let mut paths = vec![
            self.user_data.join(ICON_DIRECTORY),
            self.home.join(HOME_ICON_DIRECTORY),
        ];
        paths.extend(
            self.system_data
                .iter()
                .map(|path| path.join(ICON_DIRECTORY)),
        );
        paths.extend(
            self.system_data
                .iter()
                .map(|path| path.join(PIXMAP_DIRECTORY)),
        );
        paths
    }

    /// The first existing theme stylesheet: user data, ~/.themes, system data, then the data
    /// prefix theme directory, each probing gtk-3.N subdirectories from the current minor down.
    pub fn find_theme(&self, name: &str, variant: Option<&str>) -> Option<PathBuf> {
        let mut bases = vec![
            self.user_data.join(THEME_DIRECTORY).join(name),
            self.home.join(HOME_THEME_DIRECTORY).join(name),
        ];
        bases.extend(
            self.system_data
                .iter()
                .map(|directory| directory.join(THEME_DIRECTORY).join(name)),
        );
        bases.push(
            self.data_prefix
                .join(SHARE_DIRECTORY)
                .join(THEME_DIRECTORY)
                .join(name),
        );
        let file =
            variant.map_or_else(|| USER_CSS_FILE_NAME.to_owned(), |v| format!("gtk-{v}.css"));
        bases.iter().find_map(|base| {
            let mut minor = Some(crate::application::get_minor_version());
            while let Some(current) = minor {
                let version = if current < THEME_VERSION_FLOOR {
                    0
                } else {
                    current
                };
                let path = base
                    .join(format!(
                        "gtk-{}.{version}",
                        crate::application::get_major_version()
                    ))
                    .join(&file);
                if path.exists() {
                    return Some(path);
                }
                minor = version.checked_sub(THEME_VERSION_STEP);
            }
            None
        })
    }
}

#[derive(Debug)]
pub enum SettingsKeyFileError {
    Read(std::io::Error),
    MissingGroup,
    Settings(SettingsError),
}

impl std::fmt::Display for SettingsKeyFileError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "settings key file: {self:?}")
    }
}

impl std::error::Error for SettingsKeyFileError {}

fn parse_ini_group(text: &str, group: &str) -> Option<Vec<(String, String)>> {
    let mut in_group = false;
    let mut found = false;
    let mut entries: Vec<(String, String)> = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if let Some(name) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            in_group = name == group;
            found |= in_group;
            continue;
        }
        if !in_group {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim().to_owned();
            let value = value.trim_start().to_owned();
            if let Some(slot) = entries.iter_mut().find(|(k, _)| k == &key) {
                slot.1 = value;
            } else {
                entries.push((key, value));
            }
        }
    }
    found.then_some(entries)
}

// GKeyFile typed readers: booleans accept true/false/1/0 and integers must fit 32 bits; trailing
// whitespace is ignored and any other trailing text is an error.
fn key_file_boolean(value: &str) -> Option<bool> {
    match value.trim_end() {
        "true" | "1" => Some(true),
        "false" | "0" => Some(false),
        _ => None,
    }
}

fn key_file_integer(value: &str) -> Option<i64> {
    value.trim().parse::<i32>().ok().map(i64::from)
}

fn key_file_double(value: &str) -> Option<f64> {
    value.trim_start().parse::<f64>().ok()
}

impl Settings {
    /// Loads a key file's [Settings] group into one source layer like GTK's settings.ini reader:
    /// typed boolean/integer/double reads, raw text otherwise; bad keys warn and are skipped.
    pub fn load_from_key_file(
        &self,
        path: &Path,
        source: SettingSource,
    ) -> Result<(), SettingsKeyFileError> {
        let text = std::fs::read_to_string(path).map_err(SettingsKeyFileError::Read)?;
        let entries = parse_ini_group(&text, SETTINGS_KEY_FILE_GROUP)
            .ok_or(SettingsKeyFileError::MissingGroup)?;
        let origin = path.to_string_lossy();
        for (key, raw) in &entries {
            let Ok(schema) = self.1.schema(key) else {
                warn_settings_file(&format!("Unknown key {key} in {origin}"));
                continue;
            };
            let input = match &schema.spec.domain {
                SettingDomain::Boolean => {
                    key_file_boolean(raw).map(|value| SettingInput::Long(i64::from(value)))
                }
                SettingDomain::Integer { .. }
                | SettingDomain::SignedInteger { .. }
                | SettingDomain::UnsignedInteger { .. } => {
                    key_file_integer(raw).map(SettingInput::Long)
                }
                SettingDomain::Double { .. } | SettingDomain::Float { .. } => {
                    key_file_double(raw).map(SettingInput::Double)
                }
                _ => Some(SettingInput::Expression(Some(raw.to_owned()))),
            };
            let result = input.ok_or(SettingsError::InvalidValue).and_then(|input| {
                self.set_source_input_property(key, input, Some(&origin), source)
            });
            if let Err(error) = result {
                warn_settings_file(&format!("Error setting {key} in {origin}: {error}"));
            }
        }
        Ok(())
    }

    /// Loads every existing settings.ini in GTK order into the default source layer.
    pub fn load_default_files(&self, directories: &SettingsDirectories) {
        for path in directories.settings_files() {
            if !path.exists() {
                continue;
            }
            if let Err(error) = self.load_from_key_file(&path, SettingSource::Default) {
                warn_settings_file(&format!("{}: {error}", path.display()));
            }
        }
    }

    fn text_setting(&self, name: &str) -> Option<String> {
        match self.get(name) {
            Ok(SettingValue::Text(Some(value))) => Some(value),
            _ => None,
        }
    }

    fn boolean_setting(&self, name: &str) -> bool {
        matches!(self.get(name), Ok(SettingValue::Boolean(true)))
    }

    fn integer_setting(&self, name: &str) -> Option<i64> {
        match self.get(name) {
            Ok(SettingValue::Integer(value)) => Some(value),
            Ok(SettingValue::Unsigned(value)) => i64::try_from(value).ok(),
            _ => None,
        }
    }

    /// GTK's theme selection: a nonempty GTK_THEME (name[:variant]) wins; otherwise the
    /// theme-name setting (Adwaita when empty) with the dark variant when preferred.
    pub fn theme_name(&self) -> (String, Option<String>) {
        let environment = std::env::var(THEME_ENVIRONMENT).ok();
        if let Some(theme) = environment.filter(|theme| !theme.is_empty()) {
            return match theme.rsplit_once(THEME_VARIANT_SEPARATOR) {
                Some((name, variant)) => (name.to_owned(), Some(variant.to_owned())),
                None => (theme, None),
            };
        }
        let variant = self
            .boolean_setting(PREFER_DARK_THEME_SETTING)
            .then(|| DARK_THEME_VARIANT.to_owned());
        let name = self
            .text_setting(THEME_NAME_SETTING)
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| DEFAULT_THEME_NAME.to_owned());
        (name, variant)
    }

    /// Owned print backend names from gtk-print-backends, split at commas and trimmed.
    pub fn print_backend_names(&self) -> Vec<String> {
        self.text_setting(PRINT_BACKENDS_SETTING)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .collect()
    }

    pub fn print_preview_command(&self) -> Option<String> {
        self.text_setting(PRINT_PREVIEW_COMMAND_SETTING)
    }

    /// Admits GTK's theme, key theme and user CSS providers for this screen and keeps them in
    /// step with theme-name, prefer-dark, key-theme-name and fontconfig-timestamp changes.
    pub fn bind_style(
        &self,
        environment: &crate::style_context::StyleEnvironment,
        providers: &crate::css::CssProviders,
        directories: &SettingsDirectories,
    ) -> SettingsStyleBinding {
        let user = crate::css::CssProvider::new();
        let user_file = directories.user_css_file();
        if user_file.is_file() {
            let _ = user.load_from_path(&user_file, STYLE_PROVIDER_PRIORITY_USER);
        }
        let screen = self.screen();
        environment.add_css_provider_for_screen(&screen, &user, STYLE_PROVIDER_PRIORITY_USER);
        let inner = Rc::new(StyleBindingInner {
            settings: self.clone(),
            environment: environment.clone(),
            providers: providers.clone(),
            directories: directories.clone(),
            theme: RefCell::new(None),
            key_theme: RefCell::new(None),
            user,
            fontconfig_timestamp: Cell::new(self.integer_setting(FONTCONFIG_TIMESTAMP_SETTING)),
            handler: Cell::new(None),
        });
        let weak = Rc::downgrade(&inner);
        let handler = self.connect_changed(move |change| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            match change.name.as_str() {
                THEME_NAME_SETTING | PREFER_DARK_THEME_SETTING => inner.update_theme(),
                KEY_THEME_NAME_SETTING => inner.update_key_theme(),
                FONTCONFIG_TIMESTAMP_SETTING => inner.update_fontconfig(),
                _ => {}
            }
        });
        inner.handler.set(Some(handler));
        inner.update_theme();
        inner.update_key_theme();
        SettingsStyleBinding(inner)
    }

    /// Makes the icon theme follow gtk-icon-theme-name on this screen; an empty search path
    /// receives GTK's default XDG icon directories first.
    pub fn bind_icon_theme(
        &self,
        theme: &crate::icon_theme::IconTheme,
        directories: &SettingsDirectories,
    ) -> Result<SettingsIconThemeBinding, crate::icon_theme::IconThemeError> {
        theme.set_screen(Some(&self.screen()))?;
        if theme.get_search_path().is_empty() {
            theme.set_search_path(&directories.icon_search_path())?;
        }
        apply_icon_theme_name(self, theme)?;
        let weak_settings = Rc::downgrade(&self.0);
        let registry = self.1.clone();
        let theme = theme.clone();
        let handler = self.connect_changed(move |change| {
            if change.name != ICON_THEME_NAME_SETTING {
                return;
            }
            if let Some(inner) = weak_settings.upgrade() {
                let _ = apply_icon_theme_name(&Settings(inner, registry.clone()), &theme);
            }
        });
        Ok(SettingsIconThemeBinding {
            settings: self.clone(),
            handler,
        })
    }

    /// Selects the default input method as GTK does: GTK_IM_MODULE, then gtk-im-module, each a
    /// colon-separated list whose first known module wins; otherwise the system choice.
    pub fn bind_im_modules(
        &self,
        registry: &crate::im_context::ImModuleRegistry,
    ) -> SettingsImModuleBinding {
        apply_im_module(self, registry);
        let weak_settings = Rc::downgrade(&self.0);
        let settings_registry = self.1.clone();
        let registry = registry.clone();
        let handler = self.connect_changed(move |change| {
            if change.name != IM_MODULE_SETTING {
                return;
            }
            if let Some(inner) = weak_settings.upgrade() {
                apply_im_module(&Settings(inner, settings_registry.clone()), &registry);
            }
        });
        SettingsImModuleBinding {
            settings: self.clone(),
            handler,
        }
    }
}

fn warn_settings_file(message: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr().lock(), "Hex Toolkit settings: {message}");
}

fn apply_icon_theme_name(
    settings: &Settings,
    theme: &crate::icon_theme::IconTheme,
) -> Result<(), crate::icon_theme::IconThemeError> {
    let name = settings
        .text_setting(ICON_THEME_NAME_SETTING)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| DEFAULT_ICON_THEME_NAME.to_owned());
    theme.set_custom_theme(Some(&name))
}

fn apply_im_module(settings: &Settings, registry: &crate::im_context::ImModuleRegistry) {
    let environment = std::env::var(IM_MODULE_ENVIRONMENT).ok();
    let selected = environment
        .as_deref()
        .and_then(|list| registry.lookup_context_id(list, IM_MODULE_SEPARATOR))
        .or_else(|| {
            settings
                .text_setting(IM_MODULE_SETTING)
                .and_then(|list| registry.lookup_context_id(&list, IM_MODULE_SEPARATOR))
        });
    let _ = registry.select_default_context(selected.as_deref());
}

struct StyleBindingInner {
    settings: Settings,
    environment: crate::style_context::StyleEnvironment,
    providers: crate::css::CssProviders,
    directories: SettingsDirectories,
    theme: RefCell<Option<crate::css::CssProvider>>,
    key_theme: RefCell<Option<crate::css::CssProvider>>,
    user: crate::css::CssProvider,
    fontconfig_timestamp: Cell<Option<i64>>,
    handler: Cell<Option<HandlerId>>,
}

impl Drop for StyleBindingInner {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.settings.disconnect(handler);
        }
        let screen = self.settings.screen();
        let admitted = [self.theme.get_mut().take(), self.key_theme.get_mut().take()];
        for provider in admitted.iter().flatten().chain([&self.user]) {
            self.environment
                .remove_css_provider_for_screen(&screen, provider);
        }
    }
}

const BUILTIN_GTK4_LIGHT_CSS: &str = r#"
window { background-color: #edeef0; color: #202329; font-size: 14px; }
window.popup { background-color: transparent; }
button { background-color: #ffffff; color: #202329; border: 1px solid #abb2be; border-radius: 6px; padding: 5px 9px; }
button:hover { background-color: #d8e5f8; border-color: #3869bb; }
button:active { background-color: #bfd6f6; border-color: #2b5499; }
button:focus, entry:focus { border-color: #3869bb; }
button:disabled, entry:disabled { color: #8c93a0; background-color: #f3f4f6; }
entry { background-color: #ffffff; color: #202329; border: 1px solid #abb2be; border-radius: 6px; padding: 5px 9px; }
textview, text { background-color: #ffffff; color: #202329; }
textview selection, text selection, entry selection { background-color: #bfd6fb; color: #10274a; }
scrollbar { background-color: #f3f4f5; }
scrollbar button { min-width: 12px; min-height: 12px; padding: 1px; border: 0; border-radius: 3px; background-color: transparent; }
scrollbar button:hover { background-color: #e2e5ea; border: 0; }
scrollbar button:active { background-color: #cfd4dc; border: 0; }
switch { background-color: #8a9099; border-radius: 10px; padding: 2px; }
switch:checked { background-color: #316bca; }
switch slider { background-color: #ffffff; border-radius: 8px; }
scrollbar slider { background-color: #8a9099; min-width: 8px; min-height: 8px; border-radius: 4px; }
scrollbar.vertical slider { min-height: 20px; }
scrollbar.horizontal slider { min-width: 20px; }
scrollbar:hover slider { background-color: #687789; }
menu { background-color: #ffffff; color: #2e3436; border: 1px solid #d5d7dc; border-radius: 12px; padding: 6px; }
menuitem { background-color: transparent; color: #2e3436; border-radius: 6px; padding: 6px 12px; margin: 1px 0; }
menuitem:hover, menuitem:selected { background-color: #d8e5f8; color: #1e2226; }
menuitem:disabled { color: #9a9fa8; }
menu separator { min-height: 1px; background-color: #e4e6ea; margin: 5px 6px; }
menubar { background-color: #f6f6f7; color: #2e3436; border-bottom: 1px solid #dcdee2; padding: 0 6px; }
menubar > menuitem { border-radius: 6px; padding: 5px 10px; margin: 0 1px; }
menubar > menuitem:hover, menubar > menuitem:selected { background-color: #d8e5f8; color: #1e2226; }
.titlebar.default-decoration { background-color: #f3f4f6; color: #202329; border-bottom: 1px solid #d5d7dc; padding: 4px 8px; min-height: 32px; }
.titlebar.default-decoration .title { color: #202329; font-weight: bold; }
.titlebar.default-decoration button.titlebutton { background-color: #e4e6eb; color: #202329; border: 0; border-radius: 12px; min-width: 24px; min-height: 24px; padding: 0; }
.titlebar.default-decoration button.titlebutton:hover { background-color: #d3d7df; }
.titlebar.default-decoration button.titlebutton.close:hover { background-color: #e05252; color: #ffffff; }
"#;

const BUILTIN_GTK4_DARK_CSS: &str = r#"
window { background-color: #272a30; color: #eceff4; font-size: 14px; }
window.popup { background-color: transparent; }
notebook > header { background-color: #202328; }
notebook tab { background-color: #30353d; }
notebook tab:hover { background-color: #394961; }
notebook tab:checked { background-color: #444d5c; border-bottom-color: #73baff; }
button { background-color: #343942; color: #eceff4; border: 1px solid #4c5361; border-radius: 6px; padding: 5px 9px; }
button:hover { background-color: #294360; border-color: #4cc2ff; color: #ffffff; }
button:active { background-color: #1f3650; border-color: #38a8e8; color: #ffffff; }
button:focus, entry:focus { border-color: #4cc2ff; }
button:disabled, entry:disabled { color: #7c8391; background-color: #2c3038; }
entry { background-color: #22252b; color: #eceff4; border: 1px solid #4c5361; border-radius: 6px; padding: 5px 9px; }
textview, text { background-color: #22252b; color: #eceff4; }
textview selection, text selection, entry selection { background-color: #394961; color: #ffffff; }
scrollbar { background-color: #23262c; }
scrollbar button { min-width: 12px; min-height: 12px; padding: 1px; border: 0; border-radius: 3px; background-color: transparent; color: #b5bdc9; }
scrollbar button:hover { background-color: #363c46; border: 0; }
scrollbar button:active { background-color: #454d5a; border: 0; }
switch { background-color: #5c6370; border-radius: 10px; padding: 2px; }
switch:checked { background-color: #316bca; }
switch slider { background-color: #ffffff; border-radius: 8px; }
scrollbar slider { background-color: #5c6370; min-width: 8px; min-height: 8px; border-radius: 4px; }
scrollbar.vertical slider { min-height: 20px; }
scrollbar.horizontal slider { min-width: 20px; }
scrollbar:hover slider { background-color: #7c8594; }
menu { background-color: #2e3239; color: #eceff4; border: 1px solid #454b56; border-radius: 12px; padding: 6px; }
menuitem { background-color: transparent; color: #eceff4; border-radius: 6px; padding: 6px 12px; margin: 1px 0; }
menuitem:hover, menuitem:selected { background-color: #3f4550; color: #ffffff; }
menuitem:disabled { color: #7c8391; }
menu separator { min-height: 1px; background-color: #434954; margin: 5px 6px; }
menubar { background-color: #23262c; color: #eceff4; border-bottom: 1px solid #383d46; padding: 0 6px; }
menubar > menuitem { border-radius: 6px; padding: 5px 10px; margin: 0 1px; }
menubar > menuitem:hover, menubar > menuitem:selected { background-color: #294360; color: #ffffff; }
.titlebar.default-decoration { background-color: #2c3038; color: #eceff4; border-bottom: 1px solid #3c424d; padding: 4px 8px; min-height: 32px; }
.titlebar.default-decoration .title { color: #eceff4; font-weight: bold; }
.titlebar.default-decoration button.titlebutton { background-color: #3a3f4a; color: #eceff4; border: 0; border-radius: 12px; min-width: 24px; min-height: 24px; padding: 0; }
.titlebar.default-decoration button.titlebutton:hover { background-color: #4c5361; }
.titlebar.default-decoration button.titlebutton.close:hover { background-color: #d94b4b; color: #ffffff; }
"#;

impl StyleBindingInner {
    // GTK's named load copies a registered named sheet or a theme directory stylesheet; a missing
    // variant retries without it and a missing or empty stub theme falls back to built-in defaults.
    fn load_named(
        &self,
        name: &str,
        variant: Option<&str>,
    ) -> (crate::css::CssProvider, Option<PathBuf>) {
        let builtin = |variant: Option<&str>| {
            if variant == Some(DARK_THEME_VARIANT) {
                BUILTIN_GTK4_DARK_CSS
            } else {
                BUILTIN_GTK4_LIGHT_CSS
            }
        };
        if let Some(named) = self.providers.get_named(name, variant) {
            let directory = named.theme_directory();
            return (named, directory);
        }
        if let Some(path) = self.directories.find_theme(name, variant) {
            let provider = crate::css::CssProvider::new();
            let _ = provider.load_from_path(&path, STYLE_PROVIDER_PRIORITY_THEME);
            if provider.stylesheet().rule_count() == 0 && variant != Some(KEY_THEME_VARIANT) {
                let _ = provider.load_from_data(builtin(variant), STYLE_PROVIDER_PRIORITY_THEME);
            }
            return (provider, path.parent().map(Path::to_path_buf));
        }
        if variant.is_some() && name != DEFAULT_THEME_NAME {
            return self.load_named(name, None);
        }
        if name != DEFAULT_THEME_NAME {
            return self.load_named(DEFAULT_THEME_NAME, variant);
        }
        let provider = crate::css::CssProvider::new();
        if variant != Some(KEY_THEME_VARIANT) {
            let _ = provider.load_from_data(builtin(variant), STYLE_PROVIDER_PRIORITY_THEME);
        }
        (provider, None)
    }

    fn replace(
        &self,
        slot: &RefCell<Option<crate::css::CssProvider>>,
        next: Option<crate::css::CssProvider>,
    ) {
        let screen = self.settings.screen();
        let unchanged = match (&*slot.borrow(), &next) {
            (Some(old), Some(new)) => old.same_provider(new),
            (None, None) => true,
            _ => false,
        };
        if unchanged {
            return;
        }
        if let Some(new) = &next {
            self.environment.add_css_provider_for_screen(
                &screen,
                new,
                STYLE_PROVIDER_PRIORITY_THEME,
            );
        }
        if let Some(old) = slot.replace(next) {
            self.environment
                .remove_css_provider_for_screen(&screen, &old);
        }
    }

    /// Reloads the theme provider, then the theme directory settings.ini into the theme layer.
    fn update_theme(&self) {
        let (name, variant) = self.settings.theme_name();
        let (provider, directory) = self.load_named(&name, variant.as_deref());
        self.replace(&self.theme, Some(provider));
        let settings_file = directory.map(|directory| directory.join(SETTINGS_FILE_NAME));
        if let Some(path) = settings_file.filter(|path| path.exists()) {
            if let Err(error) = self
                .settings
                .load_from_key_file(&path, SettingSource::Theme)
            {
                warn_settings_file(&format!("{}: {error}", path.display()));
            }
        }
    }

    /// A nonempty key theme loads its keys variant through the named-theme lookup; an empty
    /// one retires the key theme provider.
    fn update_key_theme(&self) {
        let name = self
            .settings
            .text_setting(KEY_THEME_NAME_SETTING)
            .filter(|name| !name.is_empty());
        let next = name.map(|name| self.load_named(&name, Some(KEY_THEME_VARIANT)).0);
        self.replace(&self.key_theme, next);
    }

    /// A changed fontconfig timestamp invalidates every style context of the screen so font
    /// descriptions resolve again; an unchanged timestamp does nothing.
    fn update_fontconfig(&self) {
        let timestamp = self.settings.integer_setting(FONTCONFIG_TIMESTAMP_SETTING);
        if self.fontconfig_timestamp.replace(timestamp) != timestamp {
            self.environment.reset_widgets(&self.settings.screen());
        }
    }
}

/// Keeps the theme, key theme and user CSS admissions of one screen; dropping it retires them.
pub struct SettingsStyleBinding(Rc<StyleBindingInner>);

impl SettingsStyleBinding {
    pub fn theme_provider(&self) -> Option<crate::css::CssProvider> {
        self.0.theme.borrow().clone()
    }

    pub fn key_theme_provider(&self) -> Option<crate::css::CssProvider> {
        self.0.key_theme.borrow().clone()
    }

    pub fn user_provider(&self) -> crate::css::CssProvider {
        self.0.user.clone()
    }
}

/// Keeps an icon theme following gtk-icon-theme-name; dropping it stops following.
pub struct SettingsIconThemeBinding {
    settings: Settings,
    handler: HandlerId,
}

impl Drop for SettingsIconThemeBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

/// Keeps an input-method registry following gtk-im-module; dropping it stops following.
pub struct SettingsImModuleBinding {
    settings: Settings,
    handler: HandlerId,
}

impl Drop for SettingsImModuleBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_light_and_dark_themes_parse_cleanly() {
        let light = crate::css::CssStylesheet::parse(
            BUILTIN_GTK4_LIGHT_CSS,
            STYLE_PROVIDER_PRIORITY_THEME,
        )
        .expect("valid built-in light CSS");
        let dark = crate::css::CssStylesheet::parse(
            BUILTIN_GTK4_DARK_CSS,
            STYLE_PROVIDER_PRIORITY_THEME,
        )
        .expect("valid built-in dark CSS");
        assert!(light.rule_count() > 0);
        assert!(dark.rule_count() > 0);
    }
}
