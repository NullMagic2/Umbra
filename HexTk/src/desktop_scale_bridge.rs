//! Module: hex_toolkit::desktop_scale_bridge
//! Purpose: Publish compatible desktop scale policy through Xfce's existing settings service.
//! Created: 2026-11-26
//! Architecture: An opt-in profile produces a capability-checked global GTK/X11 plan. Native
//! Rust D-Bus calls update only selected Xfconf properties; xfsettingsd retains XSETTINGS and
//! RESOURCE_MANAGER ownership. Fractional, mixed and unmanaged layouts never get approximated.

use crate::desktop_bus::{BusValue, DesktopBusConnection, DesktopBusError};
use crate::display_scaling::{OutputScaleConfig, OutputScaleConfigError, replace_private_file};
use crate::xfconf::{XfconfChannel, XfconfError, XfconfValue};
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

const PROFILE_VERSION: u64 = 1;
const MAX_PROFILE_BYTES: usize = 4096;
const MAX_SETTING_TEXT: usize = 256;
pub(crate) const DEFAULT_FONT_DPI: u32 = 96;
pub const MIN_FONT_DPI: u32 = 36;
pub const MAX_FONT_DPI: u32 = 384;
const DEFAULT_CURSOR_SIZE: u32 = 24;
pub const MAX_LOGICAL_CURSOR_SIZE: u32 = 256;
const MAX_PHYSICAL_CURSOR_SIZE: u32 = 4096;
const MAX_BRIDGE_CHANGES_PER_PASS: usize = 64;
const CHANNEL: &str = "xsettings";
const SCALE: &str = "/Gdk/WindowScalingFactor";
const DPI: &str = "/Xft/DPI";
const CURSOR_SIZE: &str = "/Gtk/CursorThemeSize";
const FONT: &str = "/Gtk/FontName";
const MONOSPACE: &str = "/Gtk/MonospaceFontName";
const CURSOR_THEME: &str = "/Gtk/CursorThemeName";

/// Font DPI and cursor size are logical units, independent of output density. Optional names
/// leave existing desktop choices untouched. Missing profiles disable publication. Disabling
/// stops future writes; it does not reset the user's current Xfconf preferences.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesktopScaleBridgeProfile {
    pub enabled: bool,
    pub font_dpi: u32,
    pub cursor_size: u32,
    pub font_name: Option<String>,
    pub monospace_font: Option<String>,
    pub cursor_theme: Option<String>,
}

impl Default for DesktopScaleBridgeProfile {
    fn default() -> Self {
        Self {
            enabled: false,
            font_dpi: DEFAULT_FONT_DPI,
            cursor_size: DEFAULT_CURSOR_SIZE,
            font_name: None,
            monospace_font: None,
            cursor_theme: None,
        }
    }
}

impl DesktopScaleBridgeProfile {
    pub fn path_for(preferences: &Path) -> PathBuf {
        preferences.with_extension("bridge.json")
    }

    pub fn validate(&self) -> Result<(), OutputScaleConfigError> {
        if !(MIN_FONT_DPI..=MAX_FONT_DPI).contains(&self.font_dpi)
            || self.cursor_size == 0
            || self.cursor_size > MAX_LOGICAL_CURSOR_SIZE
        {
            return Err(OutputScaleConfigError::Invalid(
                "invalid bridge font DPI or cursor size",
            ));
        }
        for text in [&self.font_name, &self.monospace_font, &self.cursor_theme]
            .into_iter()
            .flatten()
        {
            if text.trim().is_empty()
                || text.len() > MAX_SETTING_TEXT
                || text.chars().any(char::is_control)
            {
                return Err(OutputScaleConfigError::Invalid(
                    "invalid bridge font or theme name",
                ));
            }
        }
        Ok(())
    }

    pub fn parse(bytes: &[u8]) -> Result<Self, OutputScaleConfigError> {
        use OutputScaleConfigError::Invalid;
        if bytes.len() > MAX_PROFILE_BYTES {
            return Err(Invalid("bridge profile is too large"));
        }
        let value: serde_json::Value = serde_json::from_slice(bytes)?;
        let root = value
            .as_object()
            .ok_or(Invalid("expected a bridge object"))?;
        let fields = [
            "version",
            "enabled",
            "font_dpi",
            "cursor_size",
            "font_name",
            "monospace_font",
            "cursor_theme",
        ];
        if root.len() != fields.len()
            || root.keys().any(|key| !fields.contains(&key.as_str()))
            || root.get("version").and_then(serde_json::Value::as_u64) != Some(PROFILE_VERSION)
        {
            return Err(Invalid("unknown bridge fields or unsupported version"));
        }
        let number = |name| {
            root.get(name)
                .and_then(serde_json::Value::as_u64)
                .and_then(|value| u32::try_from(value).ok())
                .ok_or(Invalid("invalid bridge number"))
        };
        let text = |name| match root.get(name) {
            Some(serde_json::Value::Null) => Ok(None),
            Some(serde_json::Value::String(value)) => Ok(Some(value.clone())),
            _ => Err(Invalid("invalid bridge name")),
        };
        let profile = Self {
            enabled: root
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .ok_or(Invalid("invalid bridge enable flag"))?,
            font_dpi: number("font_dpi")?,
            cursor_size: number("cursor_size")?,
            font_name: text("font_name")?,
            monospace_font: text("monospace_font")?,
            cursor_theme: text("cursor_theme")?,
        };
        profile.validate()?;
        Ok(profile)
    }

    pub fn encode(&self) -> Result<Vec<u8>, OutputScaleConfigError> {
        self.validate()?;
        let mut bytes = serde_json::to_vec_pretty(&serde_json::json!({
            "version": PROFILE_VERSION, "enabled": self.enabled, "font_dpi": self.font_dpi,
            "cursor_size": self.cursor_size, "font_name": self.font_name,
            "monospace_font": self.monospace_font, "cursor_theme": self.cursor_theme
        }))?;
        bytes.push(b'\n');
        Ok(bytes)
    }

    pub fn load(path: &Path) -> Result<Self, OutputScaleConfigError> {
        let file = match std::fs::File::open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => return Err(error.into()),
        };
        let mut bytes = Vec::new();
        file.take((MAX_PROFILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)?;
        Self::parse(&bytes)
    }

    pub fn save(&self, path: &Path) -> Result<(), OutputScaleConfigError> {
        replace_private_file(path, &self.encode()?)
    }

    /// Every active connector must have an explicit identical integer preference. Inherited
    /// settings cannot count as intent: writing a global scale would feed back into unmanaged
    /// HexTk outputs. Xfconf is shared across X screens, so multiple screens are unsupported.
    pub fn plan(
        &self,
        config: &OutputScaleConfig,
        active: &[&str],
        x_screens: usize,
    ) -> Result<DesktopScaleBridgePlan, OutputScaleConfigError> {
        self.validate()?;
        if !self.enabled {
            return Ok(DesktopScaleBridgePlan::Disabled);
        }
        let blocked = |reason| Ok(DesktopScaleBridgePlan::Blocked(reason));
        if x_screens != 1 {
            return blocked(DesktopScaleBridgeBlocker::MultipleScreens);
        }
        if active.is_empty() {
            return blocked(DesktopScaleBridgeBlocker::NoOutputs);
        }
        let mut scales = Vec::new();
        for name in active {
            let Some(Some(scale)) = config.preference(name) else {
                return blocked(DesktopScaleBridgeBlocker::UnmanagedOutput);
            };
            scales.push(scale);
        }
        let scale = scales[0];
        if scales.iter().any(|other| *other != scale) {
            return blocked(DesktopScaleBridgeBlocker::MixedScales);
        }
        if scale.denominator() != 1 {
            return blocked(DesktopScaleBridgeBlocker::FractionalScale);
        }
        let Ok(scale) = i32::try_from(scale.numerator()) else {
            return blocked(DesktopScaleBridgeBlocker::OutOfRange);
        };
        let mut settings = match self.appearance_plan(scale as u32) {
            Ok(settings) => settings,
            Err(_) => return blocked(DesktopScaleBridgeBlocker::OutOfRange),
        };
        settings.properties.insert(SCALE, BusValue::I32(scale));
        Ok(DesktopScaleBridgePlan::Publish(settings))
    }

    /// Shared appearance is independent of output layout. The existing GTK window scale is
    /// retained: only font DPI/names and cursor size/theme are selected. The caller must read
    /// the actual global factor; substituting a monitor factor would change logical cursor size.
    pub fn appearance_plan(
        &self,
        gtk_window_scale: u32,
    ) -> Result<XfceScaleSettings, OutputScaleConfigError> {
        self.validate()?;
        if !self.enabled || gtk_window_scale == 0 {
            return Err(OutputScaleConfigError::Invalid(
                "appearance bridge disabled or invalid GTK scale",
            ));
        }
        let cursor_size = self
            .cursor_size
            .checked_mul(gtk_window_scale)
            .filter(|size| *size <= MAX_PHYSICAL_CURSOR_SIZE)
            .ok_or(OutputScaleConfigError::Invalid(
                "physical bridge cursor size exceeds native limits",
            ))?;
        // GTK scales logical font DPI by the window factor; multiplying DPI here would scale
        // fonts twice. Xcursor sizes, conversely, are physical pixels (as in GTK's X11 backend).
        let mut properties = BTreeMap::from([
            (DPI, BusValue::I32(self.font_dpi as i32)),
            (CURSOR_SIZE, BusValue::I32(cursor_size as i32)),
        ]);
        for (key, value) in [
            (FONT, &self.font_name),
            (MONOSPACE, &self.monospace_font),
            (CURSOR_THEME, &self.cursor_theme),
        ] {
            if let Some(value) = value {
                properties.insert(key, BusValue::String(value.clone()));
            }
        }
        Ok(XfceScaleSettings { properties })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DesktopScaleBridgeBlocker {
    MultipleScreens,
    NoOutputs,
    UnmanagedOutput,
    MixedScales,
    FractionalScale,
    OutOfRange,
}

impl std::fmt::Display for DesktopScaleBridgeBlocker {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::MultipleScreens => "Xfconf is global across X screens; no settings published",
            Self::NoOutputs => "no active outputs; no settings published",
            Self::UnmanagedOutput => "every active output needs an explicit saved scale; no settings published",
            Self::MixedScales => "GTK 3/X11 has one global scale; mixed scales need component adaptation; GTK window scale retained",
            Self::FractionalScale => "GTK 3/X11 needs an integer scale; fractional scaling needs component adaptation; GTK window scale retained",
            Self::OutOfRange => "scale or cursor exceeds native limits; no settings published",
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DesktopScaleBridgePlan {
    Disabled,
    Blocked(DesktopScaleBridgeBlocker),
    Publish(XfceScaleSettings),
}

/// Validated publication produced only by the profile's capability check.
#[derive(Clone, Debug, PartialEq)]
pub struct XfceScaleSettings {
    properties: BTreeMap<&'static str, BusValue>,
}

impl XfceScaleSettings {
    pub fn properties(&self) -> impl Iterator<Item = (&'static str, &BusValue)> {
        self.properties.iter().map(|(key, value)| (*key, value))
    }
}

#[derive(Debug)]
pub enum DesktopScaleBridgeError {
    Profile(OutputScaleConfigError),
    Bus(DesktopBusError),
    Configuration(XfconfError),
    Protocol(String),
    Publication {
        property: &'static str,
        changed: usize,
        cause: String,
    },
}

impl std::fmt::Display for DesktopScaleBridgeError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Profile(error) => write!(formatter, "appearance bridge: {error}"),
            Self::Bus(error) => write!(formatter, "Xfconf bridge: {error}"),
            Self::Configuration(error) => write!(formatter, "Xfconf bridge: {error}"),
            Self::Protocol(message) => write!(formatter, "Xfconf bridge: {message}"),
            Self::Publication {
                property,
                changed,
                cause,
            } => write!(
                formatter,
                "Xfconf bridge failed at {property} after {changed} updates (not atomic; retry reconciliation): {cause}"
            ),
        }
    }
}

impl std::error::Error for DesktopScaleBridgeError {}

impl From<DesktopBusError> for DesktopScaleBridgeError {
    fn from(error: DesktopBusError) -> Self {
        Self::Bus(error)
    }
}

impl From<XfconfError> for DesktopScaleBridgeError {
    fn from(error: XfconfError) -> Self {
        Self::Configuration(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AppearancePublication {
    pub gtk_window_scale: u32,
    pub changed_properties: usize,
}

/// Blocking session-service client; call from the controller, never a UI callback. Activation
/// and publication pin one unique Xfconf owner. Each pass reads all selected values before
/// writing, skips unchanged values and preserves every unselected property. A failed pass may
/// have applied a prefix; the error reports this and the controller retries from observed state.
/// This client never owns an X selection, replaces RESOURCE_MANAGER or starts xfsettingsd.
pub struct XfceScaleBridge {
    channel: XfconfChannel,
}

impl XfceScaleBridge {
    pub fn connect_session() -> Result<Self, DesktopScaleBridgeError> {
        Self::connect(DesktopBusConnection::connect_session()?)
    }

    pub fn connect(bus: DesktopBusConnection) -> Result<Self, DesktopScaleBridgeError> {
        Ok(Self {
            channel: XfconfChannel::connect(bus, CHANNEL)?,
        })
    }

    pub fn publish(
        &mut self,
        settings: &XfceScaleSettings,
    ) -> Result<usize, DesktopScaleBridgeError> {
        for _ in 0..MAX_BRIDGE_CHANGES_PER_PASS {
            if self.channel.poll(std::time::Duration::ZERO)?.is_none() {
                break;
            }
        }
        let mut pending = Vec::new();
        for (property, value) in settings.properties() {
            let current = self.read(property)?;
            if let Some(current) = &current {
                if std::mem::discriminant(current) != std::mem::discriminant(value) {
                    return Err(DesktopScaleBridgeError::Protocol(format!(
                        "unexpected type for {property}; no updates issued"
                    )));
                }
            }
            if current.as_ref() != Some(value) {
                if self.channel.is_locked(property)? {
                    return Err(XfconfError::Locked(property.into()).into());
                }
                pending.push((property, value.clone()));
            }
        }
        for (changed, (property, value)) in pending.iter().enumerate() {
            if let Err(error) = self
                .channel
                .set(property, XfconfValue::try_from(value.clone())?)
            {
                return Err(DesktopScaleBridgeError::Publication {
                    property,
                    changed,
                    cause: format!("{error}; last update may have applied"),
                });
            }
        }
        Ok(pending.len())
    }

    /// Reconcile shared appearance on a fractional/mixed layout without changing GTK's global
    /// window scale. Reads and verifies that factor around publication; concurrent writers may
    /// still cause intermediate settings, as Xfconf offers no multi-property transaction.
    pub fn publish_appearance(
        &mut self,
        profile: &DesktopScaleBridgeProfile,
    ) -> Result<AppearancePublication, DesktopScaleBridgeError> {
        let scale = self.read_window_scale()?;
        let settings = profile
            .appearance_plan(scale)
            .map_err(DesktopScaleBridgeError::Profile)?;
        let changed_properties = self.publish(&settings)?;
        if self.read_window_scale()? != scale {
            return Err(DesktopScaleBridgeError::Protocol(
                "GTK window scale changed during appearance publication; reconcile again".into(),
            ));
        }
        Ok(AppearancePublication {
            gtk_window_scale: scale,
            changed_properties,
        })
    }

    fn read_window_scale(&mut self) -> Result<u32, DesktopScaleBridgeError> {
        match self.read(SCALE)? {
            None => Ok(1),
            Some(BusValue::I32(scale)) if scale > 0 => Ok(scale as u32),
            _ => Err(DesktopScaleBridgeError::Protocol(
                "invalid existing GTK window scale; no appearance updates issued".into(),
            )),
        }
    }

    fn read(&mut self, property: &str) -> Result<Option<BusValue>, DesktopScaleBridgeError> {
        self.channel
            .get(property)?
            .map(|value| value.to_bus())
            .transpose()
            .map_err(Into::into)
    }
}
