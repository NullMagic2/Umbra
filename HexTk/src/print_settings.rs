//! Module: hex_toolkit.print_settings
//! Purpose: Own printing settings, paper definitions, page geometry and portable data files.
//! Created: 2026-10-25
//! Architecture: Independent Rust data models share millimeter conversion and key-file/dictionary
//! serialization; file I/O only on explicit calls. Display names use explicit translation
//! contexts (default may read system catalogs). No printer or GLib is loaded; malformed
//! key-file values keep raw bytes and spare valid settings.
//! Behavioral reference: GTK3 gtkprintsettings.c, gtkpapersize.c, gtkpagesetup.c and
//! gtkprintutils.c, Red Hat/GTK contributors, LGPL-2.0-or-later. PWG/PPD paper facts
//! follow GTK's paper_names.c catalogue; display labels are untranslated source labels.

use crate::localization::{LocaleError, MessageLanguages, RuntimeLanguages, TranslationContext};
use crate::widget::WidgetDirectionDefaults;
use crate::widget_layout::WidgetLayoutDirection;
use std::collections::BTreeMap;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

pub const PRINT_MM_PER_INCH: f64 = 25.4;
pub const PRINT_POINTS_PER_INCH: f64 = 72.0;
pub const PRINT_SETTINGS_GROUP: &str = "Print Settings";
pub const PAGE_SETUP_GROUP: &str = "Page Setup";
const DEFAULT_RESOLUTION_DPI: i32 = 300;
const DEFAULT_PRINTER_LPI: f64 = 150.0;
const DEFAULT_SCALE_PERCENT: f64 = 100.0;
const DEFAULT_MARGIN_INCH: f64 = 0.25;
const DEFAULT_LARGE_BOTTOM_MARGIN_INCH: f64 = 0.56;
const PAPER_SIZE_TOLERANCE_POINTS: f64 = 5.0;
const DEFAULT_A4_WIDTH_MM: f64 = 210.0;
const DEFAULT_A4_HEIGHT_MM: f64 = 297.0;
const PAPER_A4_LOCALE_MM: (u32, u32) = (DEFAULT_A4_WIDTH_MM as u32, DEFAULT_A4_HEIGHT_MM as u32);
const PAPER_LETTER_LOCALE_MM: (u32, u32) = (216, 279);
const CUSTOM_FORMAT_PREFIX: &str = "custom-";
const PRINT_DOUBLE_SIGNIFICANT_DIGITS: usize = 17;
const PRINT_FIXED_MIN_EXPONENT: i32 = -4;
const PPD_CUSTOM_PREFIX: &str = "ppd_";
const PPD_TRANSVERSE_SUFFIX: &str = ".Transverse";
const DEFAULT_PAPER_A4: &str = "iso_a4";
const DEFAULT_PAPER_LETTER: &str = "na_letter";
const PAPER_TRANSLATION_CONTEXT: &str = "paper size";
const CUSTOM_PAPER_DIRECTORY: &str = "gtk-3.0";
const CUSTOM_PAPER_FILENAME: &str = "custom-papers";
const LEGACY_CUSTOM_PAPER_FILENAME: &str = ".gtk-custom-papers";
const DECIMAL_RADIX: u64 = 10;

#[derive(Debug)]
pub enum PrintDataError {
    EmbeddedNul,
    InvalidGroup,
    InvalidKey,
    InvalidEncoding,
    InvalidFormat { line: usize },
    MissingGroup,
    MissingValue(&'static str),
    InvalidNumber,
    NotCustom,
    HomeDirectoryUnavailable,
    NotRegularFile,
    Locale(LocaleError),
    Io(io::Error),
}

impl fmt::Display for PrintDataError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "printing data rejected: {self:?}")
    }
}

impl std::error::Error for PrintDataError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Locale(error) => Some(error),
            Self::Io(error) => Some(error),
            _ => None,
        }
    }
}

impl From<io::Error> for PrintDataError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<LocaleError> for PrintDataError {
    fn from(error: LocaleError) -> Self {
        Self::Locale(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrintUnit {
    Millimeters,
    Inches,
    Points,
}

impl PrintUnit {
    fn mm_per_unit(self) -> f64 {
        match self {
            Self::Millimeters => 1.0,
            Self::Inches => PRINT_MM_PER_INCH,
            Self::Points => PRINT_MM_PER_INCH / PRINT_POINTS_PER_INCH,
        }
    }

    pub fn to_mm(self, value: f64) -> f64 {
        value * self.mm_per_unit()
    }

    pub fn from_mm(self, value: f64) -> f64 {
        value / self.mm_per_unit()
    }
}

/// Owned schema values for GTK a{sv} printing dictionaries; unsupported kinds can be retained or
/// ignored on import without native GVariant. String/Double keep their distinct source types.
#[derive(Clone, Debug, PartialEq)]
pub enum PrintVariantValue {
    String(String),
    Double(f64),
    Bool(bool),
    Integer(i64),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PrintVariantDictionary {
    entries: BTreeMap<String, PrintVariantValue>,
}

impl PrintVariantDictionary {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &str) -> Option<&PrintVariantValue> {
        self.entries.get(key)
    }

    pub fn insert(&mut self, key: &str, value: PrintVariantValue) {
        self.entries.insert(key.to_owned(), value);
    }

    pub fn entries(&self) -> impl Iterator<Item = (&str, &PrintVariantValue)> {
        self.entries
            .iter()
            .map(|(key, value)| (key.as_str(), value))
    }

    fn string(&self, key: &str) -> Option<&str> {
        match self.get(key) {
            Some(PrintVariantValue::String(value)) => Some(value),
            _ => None,
        }
    }

    fn double(&self, key: &str) -> Option<f64> {
        match self.get(key) {
            Some(PrintVariantValue::Double(value)) => Some(*value),
            _ => None,
        }
    }
}

/// Ordered groups keep the first group's identity; duplicate groups/keys merge, last wins. GTK
/// string escapes and comments supported; malformed values keep raw bytes and decode to None.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PrintKeyFile {
    groups: Vec<PrintKeyGroup>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PrintKeyGroup {
    name: String,
    entries: BTreeMap<String, PrintKeyValue>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PrintKeyValue {
    raw: Vec<u8>,
    decoded: Option<String>,
}

type LocaleFilter<'a> = dyn FnMut(&str) -> Result<bool, PrintDataError> + 'a;

/// Keeps localized keys for the calling thread's message languages, resolved only when the
/// first localized key appears.
fn current_languages_filter() -> impl FnMut(&str) -> Result<bool, PrintDataError> {
    let mut languages: Option<MessageLanguages> = None;
    move |locale| {
        if languages.is_none() {
            languages = Some(RuntimeLanguages::default().current()?);
        }
        Ok(languages
            .as_ref()
            .is_some_and(|languages| languages.includes(locale)))
    }
}

impl PrintKeyFile {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parses data, keeping every translation.
    pub fn from_bytes(data: &[u8]) -> Result<Self, PrintDataError> {
        Self::parse(data, &mut |_| Ok(true))
    }

    pub fn from_bytes_for_languages(
        data: &[u8],
        names: &MessageLanguages,
    ) -> Result<Self, PrintDataError> {
        Self::parse(data, &mut |locale| Ok(names.includes(locale)))
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, PrintDataError> {
        Self::from_bytes(&read_regular_file(path.as_ref())?)
    }

    pub fn from_file_for_languages(
        path: impl AsRef<Path>,
        names: &MessageLanguages,
    ) -> Result<Self, PrintDataError> {
        Self::from_bytes_for_languages(&read_regular_file(path.as_ref())?, names)
    }

    pub fn from_file_for_current_languages(path: impl AsRef<Path>) -> Result<Self, PrintDataError> {
        let data = read_regular_file(path.as_ref())?;
        Self::parse(&data, &mut current_languages_filter())
    }

    fn parse(data: &[u8], locales: &mut LocaleFilter<'_>) -> Result<Self, PrintDataError> {
        if data.contains(&0) {
            return Err(PrintDataError::EmbeddedNul);
        }
        let mut file = Self::new();
        let mut current = None;
        // Only LF ends a physical line. CR is removed immediately before LF;
        // a final unpaired CR remains part of a nonempty raw value.
        for (index, physical) in data.split_inclusive(|byte| *byte == b'\n').enumerate() {
            let invalid = PrintDataError::InvalidFormat { line: index + 1 };
            let line = match physical.strip_suffix(b"\n") {
                Some(line) => line.strip_suffix(b"\r").unwrap_or(line),
                None => physical,
            };
            let line = keyfile_trim_start(line);
            if line.is_empty() || line.starts_with(b"#") {
                continue;
            }
            if line.starts_with(b"[") {
                let Some(end) = line.iter().position(|byte| *byte == b']') else {
                    return Err(invalid);
                };
                if line[end + 1..]
                    .iter()
                    .any(|byte| !matches!(*byte, b' ' | b'\t'))
                {
                    return Err(invalid);
                }
                let group = std::str::from_utf8(&line[1..end])
                    .map_err(|_| PrintDataError::InvalidEncoding)?;
                file.ensure_group(group)?;
                current = Some(group.to_owned());
                continue;
            }
            let Some(group) = current.as_deref() else {
                return Err(invalid);
            };
            let Some(equal) = line.iter().position(|byte| *byte == b'=') else {
                return Err(invalid);
            };
            let key = std::str::from_utf8(keyfile_trim_end(&line[..equal]))
                .map_err(|_| PrintDataError::InvalidEncoding)?;
            validate_keyfile_key(key)?;
            let value = keyfile_trim_start(&line[equal + 1..]);
            if file.first_group() == Some(group)
                && key == "Encoding"
                && !value.eq_ignore_ascii_case(b"UTF-8")
            {
                return Err(PrintDataError::InvalidEncoding);
            }
            let locale = key.rfind('[').and_then(|start| {
                key[start + 1..]
                    .strip_suffix(']')
                    .filter(|locale| !locale.is_empty())
            });
            if let Some(locale) = locale {
                if !locales(locale)? {
                    continue;
                }
            }
            file.set_raw_bytes(group, key, value)?;
        }
        Ok(file)
    }

    pub fn first_group(&self) -> Option<&str> {
        self.groups.first().map(|group| group.name.as_str())
    }

    pub fn has_group(&self, group: &str) -> bool {
        self.group(group).is_some()
    }

    fn group(&self, group: &str) -> Option<&PrintKeyGroup> {
        self.groups.iter().find(|entry| entry.name == group)
    }

    pub fn get(&self, group: &str, key: &str) -> Option<&str> {
        self.group(group)?.entries.get(key)?.decoded.as_deref()
    }

    /// Keys of one group in key order; None when the group is absent.
    pub fn keys(&self, group: &str) -> Option<Vec<&str>> {
        Some(
            self.group(group)?
                .entries
                .keys()
                .map(String::as_str)
                .collect(),
        )
    }

    /// The raw value text without escape decoding, as GKeyFile get_value returns it.
    pub fn get_value(&self, group: &str, key: &str) -> Option<&str> {
        std::str::from_utf8(&self.group(group)?.entries.get(key)?.raw).ok()
    }

    pub fn set(&mut self, group: &str, key: &str, value: &str) -> Result<(), PrintDataError> {
        self.set_raw_bytes(group, key, escape_value(value).as_bytes())
    }

    fn set_raw_bytes(
        &mut self,
        group: &str,
        key: &str,
        value: &[u8],
    ) -> Result<(), PrintDataError> {
        validate_keyfile_key(key)?;
        if value.contains(&0) {
            return Err(PrintDataError::EmbeddedNul);
        }
        let decoded = std::str::from_utf8(value).ok().and_then(unescape_value);
        let index = self.ensure_group(group)?;
        self.groups[index].entries.insert(
            key.to_owned(),
            PrintKeyValue {
                raw: value.to_vec(),
                decoded,
            },
        );
        Ok(())
    }

    pub fn group_entries(
        &self,
        group: &str,
    ) -> Result<impl Iterator<Item = (&str, &str)>, PrintDataError> {
        let group = self.group(group).ok_or(PrintDataError::MissingGroup)?;
        Ok(group
            .entries
            .iter()
            .filter_map(|(key, value)| value.decoded.as_deref().map(|value| (key.as_str(), value))))
    }

    pub fn to_bytes(&self) -> Vec<u8> {
        let mut data = Vec::new();
        for group in &self.groups {
            data.push(b'[');
            data.extend_from_slice(group.name.as_bytes());
            data.extend_from_slice(b"]\n");
            for (key, value) in &group.entries {
                data.extend_from_slice(key.as_bytes());
                data.push(b'=');
                data.extend_from_slice(&value.raw);
                data.push(b'\n');
            }
            data.push(b'\n');
        }
        data
    }

    pub fn to_file(&self, path: impl AsRef<Path>) -> Result<(), PrintDataError> {
        File::create(path)?.write_all(&self.to_bytes())?;
        Ok(())
    }

    /// Returns the index of the named group, appending it when absent.
    fn ensure_group(&mut self, group: &str) -> Result<usize, PrintDataError> {
        if group.is_empty()
            || group.contains(['[', ']'])
            || group.chars().any(|character| character.is_ascii_control())
        {
            return Err(PrintDataError::InvalidGroup);
        }
        if let Some(index) = self.groups.iter().position(|entry| entry.name == group) {
            return Ok(index);
        }
        self.groups.push(PrintKeyGroup {
            name: group.to_owned(),
            entries: BTreeMap::new(),
        });
        Ok(self.groups.len() - 1)
    }

    fn raw_value(&self, group: &str, key: &str) -> Option<&[u8]> {
        Some(self.group(group)?.entries.get(key)?.raw.as_slice())
    }
}

fn read_regular_file(path: &Path) -> Result<Vec<u8>, PrintDataError> {
    let mut file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(PrintDataError::NotRegularFile);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Native defaults prefer recognized GNU paper dimensions, then the locale territory; queries
/// never change locale. Default falls back to A4; from_locale does no native lookup.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaperDefaults {
    name: String,
}

impl Default for PaperDefaults {
    fn default() -> Self {
        Self::current().unwrap_or_else(|_| Self::from_locale(None, None))
    }
}

impl PaperDefaults {
    pub fn current() -> Result<Self, PrintDataError> {
        let observed = crate::localization::runtime_paper_dimensions()?;
        if observed == Some(PAPER_A4_LOCALE_MM) || observed == Some(PAPER_LETTER_LOCALE_MM) {
            return Ok(Self::from_locale(None, observed));
        }
        let locale = crate::localization::runtime_paper_locale()?;
        Ok(Self::from_locale(Some(&locale), observed))
    }

    pub fn from_locale(locale: Option<&str>, observed_mm: Option<(u32, u32)>) -> Self {
        let name = match observed_mm {
            Some(PAPER_A4_LOCALE_MM) => DEFAULT_PAPER_A4,
            Some(PAPER_LETTER_LOCALE_MM) => DEFAULT_PAPER_LETTER,
            _ => {
                let territory =
                    locale
                        .unwrap_or("")
                        .split_once('_')
                        .and_then(|(language, rest)| {
                            ((2..=3).contains(&language.chars().count())
                                && !language.contains(['.', '@']))
                            .then_some(rest.get(..2))
                            .flatten()
                        });
                let letter = [
                    "BZ", "CA", "CL", "CO", "CR", "GT", "MX", "NI", "PA", "PH", "PR", "SV", "US",
                    "VE",
                ];
                if territory.is_some_and(|territory| letter.contains(&territory)) {
                    DEFAULT_PAPER_LETTER
                } else {
                    DEFAULT_PAPER_A4
                }
            }
        };
        Self {
            name: name.to_owned(),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }
}

const ROOT_DIRECTORY: &str = "/";
const USER_DATABASE: &str = "/etc/passwd";
const USER_DATABASE_UID_FIELD: usize = 2;
const USER_DATABASE_HOME_FIELD: usize = 5;

/// The passwd-file home of the process owner (the owner of /proc/self), as getpwuid finds it
/// for local accounts; other name services are not consulted.
#[cfg(unix)]
fn user_database_home() -> Option<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let uid = std::fs::metadata("/proc/self").ok()?.uid().to_string();
    let database = std::fs::read_to_string(USER_DATABASE).ok()?;
    database.lines().find_map(|line| {
        let fields: Vec<&str> = line.split(':').collect();
        (fields.get(USER_DATABASE_UID_FIELD) == Some(&uid.as_str()))
            .then(|| fields.get(USER_DATABASE_HOME_FIELD))
            .flatten()
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
    })
}

#[cfg(not(unix))]
fn user_database_home() -> Option<PathBuf> {
    None
}

/// GTK's custom paper locations. Loading is explicit; a readable current file suppresses the
/// legacy fallback even when every page group is invalid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CustomPaperFiles {
    pub current: PathBuf,
    pub legacy: PathBuf,
}

impl CustomPaperFiles {
    pub fn new(config_directory: &Path, home_directory: &Path) -> Self {
        Self {
            current: config_directory
                .join(CUSTOM_PAPER_DIRECTORY)
                .join(CUSTOM_PAPER_FILENAME),
            legacy: home_directory.join(LEGACY_CUSTOM_PAPER_FILENAME),
        }
    }

    /// g_get_home_dir order: HOME, then the user database entry, then the root directory.
    pub fn from_environment() -> Result<Self, PrintDataError> {
        let home = std::env::var_os("HOME")
            .filter(|home| cfg!(unix) || !home.is_empty())
            .map(PathBuf::from)
            .or_else(user_database_home)
            .unwrap_or_else(|| PathBuf::from(ROOT_DIRECTORY));
        let config = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|config| !config.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"));
        Ok(Self::new(&config, &home))
    }

    /// Returns the valid page setups of the first readable file; invalid groups are skipped.
    pub fn load(&self) -> Vec<PageSetup> {
        [&self.current, &self.legacy]
            .into_iter()
            .find_map(|path| PrintKeyFile::from_file_for_current_languages(path).ok())
            .map(|file| {
                file.groups
                    .iter()
                    .filter_map(|group| PageSetup::new_from_key_file(&file, Some(&group.name)).ok())
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// Standard dimensions keep GTK's f32 facts promoted to f64, custom keep supplied f64 conversions.
/// Equality compares names, so same-named custom papers can be equal at different sizes.
#[derive(Clone, Debug, PartialEq)]
pub struct PaperSize {
    name: String,
    display_name: String,
    ppd_name: Option<String>,
    width_mm: f64,
    height_mm: f64,
    custom: bool,
    ipp: bool,
    catalog_display_name: bool,
}

impl PaperSize {
    pub fn new(name: Option<&str>) -> Self {
        let defaults = if name.is_some() {
            PaperDefaults::from_locale(None, None)
        } else {
            PaperDefaults::default()
        };
        Self::new_with_defaults(name, &defaults)
    }

    pub fn new_with_defaults(name: Option<&str>, defaults: &PaperDefaults) -> Self {
        let name = name.unwrap_or(defaults.name());
        if let Some((short, width_mm, height_mm)) = parse_full_media_name(name) {
            return standard_paper(short)
                .filter(|standard| standard.width_mm == width_mm && standard.height_mm == height_mm)
                .unwrap_or_else(|| Self {
                    custom: short.starts_with("custom"),
                    ..Self::literal(short, short, width_mm, height_mm)
                });
        }
        standard_paper(name)
            .unwrap_or_else(|| Self::literal(name, name, DEFAULT_A4_WIDTH_MM, DEFAULT_A4_HEIGHT_MM))
    }

    fn literal(name: &str, display_name: &str, width_mm: f64, height_mm: f64) -> Self {
        Self {
            name: name.to_owned(),
            display_name: display_name.to_owned(),
            ppd_name: None,
            width_mm,
            height_mm,
            custom: false,
            ipp: false,
            catalog_display_name: false,
        }
    }

    pub fn new_custom(
        name: &str,
        display_name: &str,
        width: f64,
        height: f64,
        unit: PrintUnit,
    ) -> Self {
        Self {
            custom: true,
            ..Self::literal(name, display_name, unit.to_mm(width), unit.to_mm(height))
        }
    }

    pub fn new_from_ppd(
        ppd_name: &str,
        display_name: &str,
        width_points: f64,
        height_points: f64,
    ) -> Self {
        let lookup = ppd_name
            .strip_suffix(PPD_TRANSVERSE_SUFFIX)
            .unwrap_or(ppd_name);
        let alias = match lookup {
            "C4" => Some("iso_c4"),
            "C5" => Some("iso_c5"),
            "C6" => Some("iso_c6"),
            "Comm10" => Some("na_number-10"),
            "DL" => Some("iso_dl"),
            "Monarch" => Some("na_monarch"),
            _ => None,
        };
        let mut size = standard_papers()
            .find(|paper| paper.ppd_name.as_deref() == Some(lookup))
            .or_else(|| alias.and_then(standard_paper))
            .unwrap_or_else(|| {
                Self::new_custom(
                    &format!("{PPD_CUSTOM_PREFIX}{ppd_name}"),
                    &improve_paper_display_name(display_name),
                    width_points,
                    height_points,
                    PrintUnit::Points,
                )
            });
        size.ppd_name = Some(ppd_name.to_owned());
        size
    }

    pub fn new_from_ipp(
        name: &str,
        width_points: f64,
        height_points: f64,
    ) -> Result<Self, PrintDataError> {
        Self::new_from_ipp_with_context(
            name,
            width_points,
            height_points,
            &TranslationContext::new(),
        )
    }

    pub fn new_from_ipp_with_context(
        name: &str,
        width_points: f64,
        height_points: f64,
        translations: &TranslationContext,
    ) -> Result<Self, PrintDataError> {
        let near = |a: f64, b: f64| (f64::from(a as f32) - b).abs() <= PAPER_SIZE_TOLERANCE_POINTS;
        let matched = standard_paper(name).or_else(|| {
            standard_papers().find(|paper| {
                near(paper.width(PrintUnit::Points), width_points)
                    && near(paper.height(PrintUnit::Points), height_points)
            })
        });
        let display_name = match &matched {
            Some(paper) => paper.get_display_name_with_context(translations)?,
            None => name.to_owned(),
        };
        let mut size = Self::new_custom(
            name,
            &display_name,
            width_points,
            height_points,
            PrintUnit::Points,
        );
        size.custom = matched.is_none();
        size.ipp = matched.is_some();
        Ok(size)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    // Catalog-backed standard names translate at query time; custom, unknown and imported IPP
    // labels keep their literal names even if they coincide with a standard name.
    pub fn get_display_name(&self) -> Result<String, PrintDataError> {
        self.get_display_name_with_context(&TranslationContext::new())
    }

    pub fn get_display_name_with_context(
        &self,
        translations: &TranslationContext,
    ) -> Result<String, PrintDataError> {
        if !self.catalog_display_name {
            return Ok(self.display_name.clone());
        }
        Ok(translations.translate_with_context(
            Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
            PAPER_TRANSLATION_CONTEXT,
            &self.display_name,
        )?)
    }

    pub fn ppd_name(&self) -> Option<&str> {
        self.ppd_name.as_deref()
    }

    pub fn width(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.width_mm)
    }

    pub fn height(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.height_mm)
    }

    pub fn is_custom(&self) -> bool {
        self.custom
    }

    pub fn is_ipp(&self) -> bool {
        self.ipp
    }

    pub fn is_equal(&self, other: &Self) -> bool {
        self.name == other.name
    }

    pub fn set_size(
        &mut self,
        width: f64,
        height: f64,
        unit: PrintUnit,
    ) -> Result<(), PrintDataError> {
        if !self.custom {
            return Err(PrintDataError::NotCustom);
        }
        self.width_mm = unit.to_mm(width);
        self.height_mm = unit.to_mm(height);
        Ok(())
    }

    pub fn default_top_margin(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(DEFAULT_MARGIN_INCH * PRINT_MM_PER_INCH)
    }

    pub fn default_left_margin(&self, unit: PrintUnit) -> f64 {
        self.default_top_margin(unit)
    }

    pub fn default_right_margin(&self, unit: PrintUnit) -> f64 {
        self.default_top_margin(unit)
    }

    pub fn default_bottom_margin(&self, unit: PrintUnit) -> f64 {
        let margin = if matches!(self.name(), "na_letter" | "na_legal" | "iso_a4") {
            DEFAULT_LARGE_BOTTOM_MARGIN_INCH
        } else {
            DEFAULT_MARGIN_INCH
        };
        unit.from_mm(margin * PRINT_MM_PER_INCH)
    }

    /// Custom papers first, then the standard catalogue.
    pub fn known_sizes(custom: &[PaperSize]) -> Vec<Self> {
        custom.iter().cloned().chain(standard_papers()).collect()
    }

    pub fn get_paper_sizes_from_files(include_custom: bool, files: &CustomPaperFiles) -> Vec<Self> {
        if !include_custom {
            return Self::known_sizes(&[]);
        }
        let custom: Vec<_> = files.load().into_iter().map(|setup| setup.paper).collect();
        Self::known_sizes(&custom)
    }

    pub fn get_paper_sizes_current(include_custom: bool) -> Result<Vec<Self>, PrintDataError> {
        if !include_custom || !cfg!(unix) {
            return Ok(Self::known_sizes(&[]));
        }
        let files = CustomPaperFiles::from_environment()?;
        Ok(Self::get_paper_sizes_from_files(true, &files))
    }

    pub fn get_default_current() -> String {
        PaperDefaults::default().name
    }

    pub fn to_key_file(&self, file: &mut PrintKeyFile, group: &str) -> Result<(), PrintDataError> {
        self.to_key_file_with_context(file, group, &TranslationContext::new())
    }

    pub fn to_key_file_with_context(
        &self,
        file: &mut PrintKeyFile,
        group: &str,
        translations: &TranslationContext,
    ) -> Result<(), PrintDataError> {
        let display_name = self.get_display_name_with_context(translations)?;
        match self.ppd_name() {
            Some(ppd) => file.set(group, "PPDName", ppd)?,
            None => file.set(group, "Name", self.name())?,
        }
        file.set(group, "DisplayName", &display_name)?;
        file.set(group, "Width", &format_double(self.width_mm))?;
        file.set(group, "Height", &format_double(self.height_mm))
    }

    pub fn new_from_key_file(
        file: &PrintKeyFile,
        group: Option<&str>,
    ) -> Result<Self, PrintDataError> {
        let group = group
            .or_else(|| file.first_group())
            .filter(|group| file.has_group(group))
            .ok_or(PrintDataError::MissingGroup)?;
        Self::from_fields(
            file.get(group, "PPDName"),
            file.get(group, "Name"),
            file.get(group, "DisplayName"),
            required_key_double(file, group, "Width")?,
            required_key_double(file, group, "Height")?,
        )
    }

    pub fn to_gvariant(&self) -> Result<PrintVariantDictionary, PrintDataError> {
        self.to_gvariant_with_context(&TranslationContext::new())
    }

    pub fn to_gvariant_with_context(
        &self,
        translations: &TranslationContext,
    ) -> Result<PrintVariantDictionary, PrintDataError> {
        let mut dictionary = PrintVariantDictionary::new();
        let (key, value) = self
            .ppd_name()
            .map_or(("Name", self.name()), |ppd| ("PPDName", ppd));
        dictionary.insert(key, PrintVariantValue::String(value.to_owned()));
        dictionary.insert(
            "DisplayName",
            PrintVariantValue::String(self.get_display_name_with_context(translations)?),
        );
        dictionary.insert("Width", PrintVariantValue::Double(self.width_mm));
        dictionary.insert("Height", PrintVariantValue::Double(self.height_mm));
        Ok(dictionary)
    }

    pub fn new_from_gvariant(dictionary: &PrintVariantDictionary) -> Result<Self, PrintDataError> {
        Self::from_fields(
            dictionary.string("PPDName"),
            dictionary.string("Name"),
            dictionary.string("DisplayName"),
            dictionary
                .double("Width")
                .ok_or(PrintDataError::MissingValue("Width"))?,
            dictionary
                .double("Height")
                .ok_or(PrintDataError::MissingValue("Height"))?,
        )
    }

    /// Shared key-file/dictionary import: a PPD name wins, otherwise Name is required.
    fn from_fields(
        ppd: Option<&str>,
        name: Option<&str>,
        display: Option<&str>,
        width_mm: f64,
        height_mm: f64,
    ) -> Result<Self, PrintDataError> {
        let display = display.or(name).unwrap_or("");
        if let Some(ppd) = ppd {
            let points = PrintUnit::Points;
            return Ok(Self::new_from_ppd(
                ppd,
                display,
                points.from_mm(width_mm),
                points.from_mm(height_mm),
            ));
        }
        let name = name.ok_or(PrintDataError::MissingValue("Name"))?;
        Ok(Self::new_custom(
            name,
            display,
            width_mm,
            height_mm,
            PrintUnit::Millimeters,
        ))
    }
}

const STANDARD_PAPER_DATA: &str = "\
asme_f|28x40in|asme_f|
iso_2a0|1189x1682mm|A0×2|
iso_a0|841x1189mm|A0|A0
iso_a0x3|1189x2523mm|A0×3|
iso_a1|594x841mm|A1|A1
iso_a10|26x37mm|A10|A10
iso_a1x3|841x1783mm|A1×3|
iso_a1x4|841x2378mm|A1×4|
iso_a2|420x594mm|A2|A2
iso_a2x3|594x1261mm|A2×3|
iso_a2x4|594x1682mm|A2×4|
iso_a2x5|594x2102mm|A2×5|
iso_a3|297x420mm|A3|A3
iso_a3-extra|322x445mm|A3 Extra|A3Extra
iso_a3x3|420x891mm|A3×3|
iso_a3x4|420x1189mm|A3×4|
iso_a3x5|420x1486mm|A3×5|
iso_a3x6|420x1783mm|A3×6|
iso_a3x7|420x2080mm|A3×7|
iso_a4|210x297mm|A4|A4
iso_a4-extra|235.5x322.3mm|A4 Extra|A4Extra
iso_a4-tab|225x297mm|A4 Tab|A4Tab
iso_a4x3|297x630mm|A4×3|
iso_a4x4|297x841mm|A4×4|
iso_a4x5|297x1051mm|A4×5|
iso_a4x6|297x1261mm|A4×6|
iso_a4x7|297x1471mm|A4×7|
iso_a4x8|297x1682mm|A4×8|
iso_a4x9|297x1892mm|A4×9|
iso_a5|148x210mm|A5|A5
iso_a5-extra|174x235mm|A5 Extra|A5Extra
iso_a6|105x148mm|A6|A6
iso_a7|74x105mm|A7|A7
iso_a8|52x74mm|A8|A8
iso_a9|37x52mm|A9|A9
iso_b0|1000x1414mm|B0|ISOB0
iso_b1|707x1000mm|B1|ISOB1
iso_b10|31x44mm|B10|ISOB10
iso_b2|500x707mm|B2|ISOB2
iso_b3|353x500mm|B3|ISOB3
iso_b4|250x353mm|B4|ISOB4
iso_b5|176x250mm|B5|ISOB5
iso_b5-extra|201x276mm|B5 Extra|ISOB5Extra
iso_b6|125x176mm|B6|ISOB6
iso_b6c4|125x324mm|B6/C4|
iso_b7|88x125mm|B7|ISOB7
iso_b8|62x88mm|B8|ISOB8
iso_b9|44x62mm|B9|ISOB9
iso_c0|917x1297mm|C0|EnvC0
iso_c1|648x917mm|C1|EnvC1
iso_c10|28x40mm|C10|EnvC10
iso_c2|458x648mm|C2|EnvC2
iso_c3|324x458mm|C3|EnvC3
iso_c4|229x324mm|C4|EnvC4
iso_c5|162x229mm|C5|EnvC5
iso_c6|114x162mm|C6|EnvC6
iso_c6c5|114x229mm|C6/C5|EnvC65
iso_c7|81x114mm|C7|EnvC7
iso_c7c6|81x162mm|C7/C6|
iso_c8|57x81mm|C8|EnvC8
iso_c9|40x57mm|C9|EnvC9
iso_dl|110x220mm|DL Envelope|EnvDL
iso_ra0|860x1220mm|RA0|
iso_ra1|610x860mm|RA1|
iso_ra2|430x610mm|RA2|
iso_ra3|305x430mm|RA3|
iso_ra4|215x305mm|RA4|
iso_sra0|900x1280mm|SRA0|
iso_sra1|640x900mm|SRA1|
iso_sra2|450x640mm|SRA2|
iso_sra3|320x450mm|SRA3|
iso_sra4|225x320mm|SRA4|
jis_b0|1030x1456mm|JB0|B0
jis_b1|728x1030mm|JB1|B1
jis_b10|32x45mm|JB10|B10
jis_b2|515x728mm|JB2|B2
jis_b3|364x515mm|JB3|B3
jis_b4|257x364mm|JB4|B4
jis_b5|182x257mm|JB5|B5
jis_b6|128x182mm|JB6|B6
jis_b7|91x128mm|JB7|B7
jis_b8|64x91mm|JB8|B8
jis_b9|45x64mm|JB9|B9
jis_exec|216x330mm|jis exec|
jpn_chou2|111.1x146mm|Choukei 2 Envelope|
jpn_chou3|120x235mm|Choukei 3 Envelope|EnvChou3
jpn_chou4|90x205mm|Choukei 4 Envelope|EnvChou4
jpn_chou40|90x225mm|Choukei 40 Envelope|EnvChou40
jpn_hagaki|100x148mm|hagaki (postcard)|Postcard
jpn_kahu|240x322.1mm|kahu Envelope|
jpn_kaku2|240x332mm|kaku2 Envelope|EnvKaku2
jpn_kaku3|216x277mm|kaku3 Envelope|EnvKaku3
jpn_kaku4|197x267mm|kaku4 Envelope|EnvKaku4
jpn_kaku5|190x240mm|kaku5 Envelope|EnvKaku5
jpn_kaku7|142x205mm|kaku7 Envelope|EnvKaku7
jpn_kaku8|119x197mm|kaku8 Envelope|EnvKaku8
jpn_oufuku|148x200mm|oufuku (reply postcard)|DoublePostcard
jpn_you4|105x235mm|you4 Envelope|EnvYou4
jpn_you6|98x190mm|you6 Envelope|EnvYou6
na_10x11|10x11in|10×11|10x11
na_10x13|10x13in|10×13|10x13
na_10x14|10x14in|10×14|10x14
na_10x15|10x15in|10×15|10x15
na_11x12|11x12in|11×12|12x11
na_11x15|11x15in|11×15|15x11
na_12x19|12x19in|12×19|12x19
na_5x7|5x7in|5×7|5x7
na_6x9|6x9in|6×9 Envelope|6x9
na_7x9|7x9in|7×9 Envelope|7x9
na_8x10|8x10in|8×10 Envelope|8x10
na_9x11|9x11in|9×11 Envelope|9x11
na_9x12|9x12in|9×12 Envelope|9x12
na_a2|4.375x5.75in|a2 Envelope|EnvA2
na_arch-a|9x12in|Arch A|ARCHA
na_arch-b|12x18in|Arch B|ARCHB
na_arch-c|18x24in|Arch C|ARCHC
na_arch-d|24x36in|Arch D|ARCHD
na_arch-e|36x48in|Arch E|ARCHE
na_b-plus|12x19.17in|b-plus|SuperB
na_c|17x22in|c|AnsiC
na_c5|6.5x9.5in|c5 Envelope|6.5x9.5
na_d|22x34in|d|AnsiD
na_e|34x44in|e|AnsiE
na_edp|11x14in|edp|11x14
na_eur-edp|12x14in|European edp|
na_executive|7.25x10.5in|Executive|Executive
na_f|44x68in|f|AnsiF
na_fanfold-eur|8.5x12in|Fan-Fold European|FanFoldGerman
na_fanfold-us|11x14.875in|Fan-Fold US|FanFoldUS
na_foolscap|8.5x13in|Fan-Fold German Legal|FanFoldGermanLegal
na_govt-legal|8x13in|Government Legal|8x13
na_govt-letter|8x10in|Government Letter|8x10
na_index-3x5|3x5in|Index 3×5|3x5
na_index-4x6|4x6in|Index 4×6 (postcard)|4x6
na_index-4x6-ext|6x8in|Index 4×6 ext|
na_index-5x8|5x8in|Index 5×8|5x8
na_invoice|5.5x8.5in|Invoice|Statement
na_ledger|11x17in|Tabloid|Ledger
na_legal|8.5x14in|US Legal|Legal
na_legal-extra|9.5x15in|US Legal Extra|LegalExtra
na_letter|8.5x11in|US Letter|Letter
na_letter-extra|9.5x12in|US Letter Extra|LetterExtra
na_letter-plus|8.5x12.69in|US Letter Plus|LetterPlus
na_monarch|3.875x7.5in|Monarch Envelope|EnvMonarch
na_number-10|4.125x9.5in|#10 Envelope|Env10
na_number-11|4.5x10.375in|#11 Envelope|Env11
na_number-12|4.75x11in|#12 Envelope|Env12
na_number-14|5x11.5in|#14 Envelope|Env14
na_number-9|3.875x8.875in|#9 Envelope|Env9
na_oficio|8.5x13.4in|Oficio|Oficio
na_personal|3.625x6.5in|Personal Envelope|EnvPersonal
na_quarto|8.5x10.83in|Quarto|Quarto
na_super-a|8.94x14in|Super A|SuperA
na_super-b|13x19in|Super B|SuperB
na_wide-format|30x42in|Wide Format|
oe_photo-l|3.5x5in|Photo L|3.5x5
om_dai-pa-kai|275x395mm|Dai-pa-kai|
om_folio|210x330mm|Folio|Folio
om_folio-sp|215x315mm|Folio sp|FolioSP
om_invite|220x220mm|Invite Envelope|EnvInvite
om_italian|110x230mm|Italian Envelope|EnvItalian
om_juuro-ku-kai|198x275mm|juuro-ku-kai|
om_large-photo|200x300mm|Large Photo|om_large-photo
om_medium-photo|130x180mm|Medium Photo|
om_pa-kai|267x389mm|pa-kai|
om_postfix|114x229mm|Postfix Envelope|
om_small-photo|100x150mm|Small Photo|om_small-photo
om_wide-photo|100x200mm|Wide Photo|om_wide-photo
prc_1|102x165mm|prc1 Envelope|EnvPRC1
prc_10|324x458mm|prc10 Envelope|EnvPRC10
prc_16k|146x215mm|prc 16k|PRC16K
prc_2|102x176mm|prc2 Envelope|EnvPRC2
prc_3|125x176mm|prc3 Envelope|EnvPRC3
prc_32k|97x151mm|prc 32k|PRC32K
prc_4|110x208mm|prc4 Envelope|EnvPRC4
prc_5|110x220mm|prc5 Envelope|EnvPRC5
prc_6|120x230mm|prc6 Envelope|EnvPRC6
prc_7|160x230mm|prc7 Envelope|EnvPRC7
prc_8|120x309mm|prc8 Envelope|EnvPRC8
prc_9|229x324mm|prc9 Envelope|EnvPRC9
roc_16k|7.75x10.75in|ROC 16k|roc16k
roc_8k|10.75x15.5in|ROC 8k|roc8k
";

/// Declares a settings enum with its GTK string tokens; unknown tokens parse to None.
macro_rules! settings_enum {
    ($name:ident, default $default:ident, { $($variant:ident => $token:literal),+ $(,)? }) => {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name {
            $($variant),+
        }

        impl Default for $name {
            fn default() -> Self {
                Self::$default
            }
        }

        impl $name {
            fn token(self) -> &'static str {
                match self {
                    $(Self::$variant => $token),+
                }
            }

            fn parse(token: Option<&str>) -> Option<Self> {
                match token? {
                    $($token => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

settings_enum!(PageOrientation, default Portrait, {
    Portrait => "portrait",
    Landscape => "landscape",
    ReversePortrait => "reverse_portrait",
    ReverseLandscape => "reverse_landscape",
});

settings_enum!(PrintDuplex, default Simplex, {
    Simplex => "simplex",
    Horizontal => "horizontal",
    Vertical => "vertical",
});

settings_enum!(PrintQuality, default Normal, {
    Low => "low",
    Normal => "normal",
    High => "high",
    Draft => "draft",
});

settings_enum!(PrintPageSet, default All, {
    All => "all",
    Even => "even",
    Odd => "odd",
});

settings_enum!(PrintPages, default All, {
    All => "all",
    Current => "current",
    Ranges => "ranges",
    Selection => "selection",
});

settings_enum!(NumberUpLayout, default LeftToRightTopToBottom, {
    LeftToRightTopToBottom => "lrtb",
    LeftToRightBottomToTop => "lrbt",
    RightToLeftTopToBottom => "rltb",
    RightToLeftBottomToTop => "rlbt",
    TopToBottomLeftToRight => "tblr",
    TopToBottomRightToLeft => "tbrl",
    BottomToTopLeftToRight => "btlr",
    BottomToTopRightToLeft => "btrl",
});

impl PageOrientation {
    pub fn is_landscape(self) -> bool {
        matches!(self, Self::Landscape | Self::ReverseLandscape)
    }

    /// Page-setup files spell the reverse orientations with hyphens.
    fn file_token(self) -> String {
        self.token().replace('_', "-")
    }

    /// GTK's page-setup reader matches the hyphenated names ignoring ASCII case and treating
    /// underscores as hyphens; anything else is portrait.
    fn from_file(value: &str) -> Self {
        Self::parse(Some(&value.to_ascii_lowercase().replace('-', "_"))).unwrap_or_default()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PrintPageRange {
    pub start: i32,
    pub end: i32,
}

/// Getters follow GTK's absent-value defaults and prefix numeric conversion (malformed values
/// become zero, integers wrap as atoi does). Equality compares values and default direction.
#[derive(Clone)]
pub struct PrintSettings {
    values: BTreeMap<String, String>,
    direction: WidgetLayoutDirection,
    direction_defaults: Option<WidgetDirectionDefaults>,
}

impl Default for PrintSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for PrintSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PrintSettings")
            .field("values", &self.values)
            .field("default_direction", &self.default_direction())
            .finish()
    }
}

impl PartialEq for PrintSettings {
    fn eq(&self, other: &Self) -> bool {
        self.values == other.values && self.default_direction() == other.default_direction()
    }
}

impl Eq for PrintSettings {}

impl PrintSettings {
    pub fn new() -> Self {
        Self {
            values: BTreeMap::new(),
            direction: WidgetLayoutDirection::LeftToRight,
            direction_defaults: None,
        }
    }

    pub fn new_with_direction_defaults(defaults: &WidgetDirectionDefaults) -> Self {
        Self {
            direction_defaults: Some(defaults.clone()),
            ..Self::new()
        }
    }

    /// Binds the default direction to an application's widget direction domain.
    pub fn set_direction_defaults(&mut self, defaults: Option<&WidgetDirectionDefaults>) {
        self.direction_defaults = defaults.cloned();
    }

    pub fn set_default_direction(&mut self, direction: WidgetLayoutDirection) {
        self.direction = direction;
        self.direction_defaults = None;
    }

    pub fn default_direction(&self) -> WidgetLayoutDirection {
        self.direction_defaults.as_ref().map_or(
            self.direction,
            WidgetDirectionDefaults::get_default_direction,
        )
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.values.get(key).map(String::as_str)
    }

    pub fn has_key(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    /// Stores a value; None removes the key.
    pub fn set(&mut self, key: &str, value: Option<&str>) {
        match value {
            Some(value) => {
                self.values.insert(key.to_owned(), value.to_owned());
            }
            None => {
                self.unset(key);
            }
        }
    }

    pub fn unset(&mut self, key: &str) -> bool {
        self.values.remove(key).is_some()
    }

    pub fn foreach(&self, mut callback: impl FnMut(&str, &str)) {
        for (key, value) in &self.values {
            callback(key, value);
        }
    }

    pub fn get_bool(&self, key: &str) -> bool {
        self.get(key) == Some("true")
    }

    pub fn set_bool(&mut self, key: &str, value: bool) {
        self.set(key, Some(if value { "true" } else { "false" }));
    }

    fn bool_with_default(&self, key: &str, default: bool) -> bool {
        match self.get(key) {
            Some("true") => true,
            Some("false") => false,
            _ => default,
        }
    }

    pub fn get_int_with_default(&self, key: &str, default: i32) -> i32 {
        self.get(key).map_or(default, |value| int_prefix(value).0)
    }

    pub fn get_int(&self, key: &str) -> i32 {
        self.get_int_with_default(key, 0)
    }

    pub fn set_int(&mut self, key: &str, value: i32) {
        self.set(key, Some(&value.to_string()));
    }

    pub fn get_double_with_default(&self, key: &str, default: f64) -> f64 {
        self.get(key)
            .map_or(default, |value| double_prefix(value).0)
    }

    pub fn get_double(&self, key: &str) -> f64 {
        self.get_double_with_default(key, 0.0)
    }

    pub fn set_double(&mut self, key: &str, value: f64) {
        self.set(key, Some(&format_double(value)));
    }

    pub fn get_length(&self, key: &str, unit: PrintUnit) -> f64 {
        unit.from_mm(self.get_double(key))
    }

    pub fn set_length(&mut self, key: &str, value: f64, unit: PrintUnit) {
        self.set_double(key, unit.to_mm(value));
    }

    pub fn get_page_ranges(&self) -> Vec<PrintPageRange> {
        let value = self.get(keys::PAGE_RANGES).unwrap_or("");
        if value.is_empty() {
            return Vec::new();
        }
        value
            .split(',')
            .map(|piece| {
                let (start, consumed) = int_prefix(piece);
                let end = piece
                    .get(consumed..)
                    .and_then(|rest| rest.strip_prefix('-'))
                    .map_or(start, |value| int_prefix(value).0);
                PrintPageRange { start, end }
            })
            .collect()
    }

    pub fn set_page_ranges(&mut self, ranges: &[PrintPageRange]) {
        let value = ranges
            .iter()
            .map(|range| {
                if range.start == range.end {
                    range.start.to_string()
                } else {
                    format!("{}-{}", range.start, range.end)
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        self.set(keys::PAGE_RANGES, Some(&value));
    }

    pub fn get_paper_size(&self) -> Option<PaperSize> {
        let format = self.get(keys::PAPER_FORMAT)?;
        Some(match format.strip_prefix(CUSTOM_FORMAT_PREFIX) {
            Some(name) => PaperSize::new_custom(
                name,
                name,
                self.get_paper_width(PrintUnit::Millimeters),
                self.get_paper_height(PrintUnit::Millimeters),
                PrintUnit::Millimeters,
            ),
            None => PaperSize::new(Some(format)),
        })
    }

    pub fn set_paper_size(&mut self, paper: Option<&PaperSize>) {
        match paper {
            None => {
                self.unset(keys::PAPER_FORMAT);
                self.unset(keys::PAPER_WIDTH);
                self.unset(keys::PAPER_HEIGHT);
            }
            Some(paper) if paper.is_custom() => {
                let format = format!("{CUSTOM_FORMAT_PREFIX}{}", paper.name());
                self.set(keys::PAPER_FORMAT, Some(&format));
                self.set_paper_width(paper.width_mm, PrintUnit::Millimeters);
                self.set_paper_height(paper.height_mm, PrintUnit::Millimeters);
            }
            Some(paper) => self.set(keys::PAPER_FORMAT, Some(paper.name())),
        }
    }

    pub fn set_resolution(&mut self, dpi: i32) {
        self.set_resolution_xy(dpi, dpi);
    }

    pub fn set_resolution_xy(&mut self, x: i32, y: i32) {
        self.set_int(keys::RESOLUTION_X, x);
        self.set_int(keys::RESOLUTION_Y, y);
        self.set_int(keys::RESOLUTION, x);
    }

    pub fn new_from_key_file(
        file: &PrintKeyFile,
        group: Option<&str>,
    ) -> Result<Self, PrintDataError> {
        let mut settings = Self::new();
        settings.load_key_file(file, group)?;
        Ok(settings)
    }

    pub fn load_key_file(
        &mut self,
        file: &PrintKeyFile,
        group: Option<&str>,
    ) -> Result<(), PrintDataError> {
        for (key, value) in file.group_entries(group.unwrap_or(PRINT_SETTINGS_GROUP))? {
            self.set(key, Some(value));
        }
        Ok(())
    }

    pub fn to_key_file(
        &self,
        file: &mut PrintKeyFile,
        group: Option<&str>,
    ) -> Result<(), PrintDataError> {
        let group = group.unwrap_or(PRINT_SETTINGS_GROUP);
        for (key, value) in &self.values {
            file.set(group, key, value)?;
        }
        Ok(())
    }

    pub fn new_from_file(path: impl AsRef<Path>) -> Result<Self, PrintDataError> {
        let mut settings = Self::new();
        settings.load_file(path)?;
        Ok(settings)
    }

    /// Loads the settings group, keeping translations for the current message languages.
    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<(), PrintDataError> {
        self.load_key_file(&PrintKeyFile::from_file_for_current_languages(path)?, None)
    }

    pub fn to_file(&self, path: impl AsRef<Path>) -> Result<(), PrintDataError> {
        let mut file = PrintKeyFile::new();
        self.to_key_file(&mut file, None)?;
        file.to_file(path)
    }

    pub fn to_gvariant(&self) -> PrintVariantDictionary {
        let mut dictionary = PrintVariantDictionary::new();
        for (key, value) in &self.values {
            dictionary.insert(key, PrintVariantValue::String(value.clone()));
        }
        dictionary
    }

    pub fn new_from_gvariant(dictionary: &PrintVariantDictionary) -> Self {
        let mut settings = Self::new();
        for (key, value) in dictionary.entries() {
            if let PrintVariantValue::String(value) = value {
                settings.set(key, Some(value));
            }
        }
        settings
    }

    pub fn get_number_up_layout(&self) -> NumberUpLayout {
        NumberUpLayout::parse(self.get(keys::NUMBER_UP_LAYOUT)).unwrap_or(
            match self.default_direction() {
                WidgetLayoutDirection::LeftToRight => NumberUpLayout::LeftToRightTopToBottom,
                WidgetLayoutDirection::RightToLeft => NumberUpLayout::RightToLeftTopToBottom,
            },
        )
    }

    pub fn set_number_up_layout(&mut self, value: NumberUpLayout) {
        self.set(keys::NUMBER_UP_LAYOUT, Some(value.token()));
    }

    pub fn get_paper_width(&self, unit: PrintUnit) -> f64 {
        self.get_length(keys::PAPER_WIDTH, unit)
    }

    pub fn set_paper_width(&mut self, value: f64, unit: PrintUnit) {
        self.set_length(keys::PAPER_WIDTH, value, unit);
    }

    pub fn get_paper_height(&self, unit: PrintUnit) -> f64 {
        self.get_length(keys::PAPER_HEIGHT, unit)
    }

    pub fn set_paper_height(&mut self, value: f64, unit: PrintUnit) {
        self.set_length(keys::PAPER_HEIGHT, value, unit);
    }

    pub fn get_resolution(&self) -> i32 {
        self.get_int_with_default(keys::RESOLUTION, DEFAULT_RESOLUTION_DPI)
    }

    pub fn get_resolution_x(&self) -> i32 {
        self.get_int_with_default(keys::RESOLUTION_X, DEFAULT_RESOLUTION_DPI)
    }

    pub fn get_resolution_y(&self) -> i32 {
        self.get_int_with_default(keys::RESOLUTION_Y, DEFAULT_RESOLUTION_DPI)
    }
}

/// Generates GTK's typed PrintSettings accessor pairs over the string store.
macro_rules! settings_accessors {
    (str $get:ident, $set:ident, $key:ident) => {
        pub fn $get(&self) -> Option<&str> {
            self.get(keys::$key)
        }

        pub fn $set(&mut self, value: Option<&str>) {
            self.set(keys::$key, value);
        }
    };
    (int $get:ident, $set:ident, $key:ident, $default:expr) => {
        pub fn $get(&self) -> i32 {
            self.get_int_with_default(keys::$key, $default)
        }

        pub fn $set(&mut self, value: i32) {
            self.set_int(keys::$key, value);
        }
    };
    (double $get:ident, $set:ident, $key:ident, $default:expr) => {
        pub fn $get(&self) -> f64 {
            self.get_double_with_default(keys::$key, $default)
        }

        pub fn $set(&mut self, value: f64) {
            self.set_double(keys::$key, value);
        }
    };
    (bool $get:ident, $set:ident, $key:ident, $default:expr) => {
        pub fn $get(&self) -> bool {
            self.bool_with_default(keys::$key, $default)
        }

        pub fn $set(&mut self, value: bool) {
            self.set_bool(keys::$key, value);
        }
    };
    (enum $get:ident, $set:ident, $key:ident, $type:ty) => {
        pub fn $get(&self) -> $type {
            <$type>::parse(self.get(keys::$key)).unwrap_or_default()
        }

        pub fn $set(&mut self, value: $type) {
            self.set(keys::$key, Some(value.token()));
        }
    };
}

impl PrintSettings {
    settings_accessors!(str get_printer, set_printer, PRINTER);
    settings_accessors!(str get_default_source, set_default_source, DEFAULT_SOURCE);
    settings_accessors!(str get_media_type, set_media_type, MEDIA_TYPE);
    settings_accessors!(str get_dither, set_dither, DITHER);
    settings_accessors!(str get_finishings, set_finishings, FINISHINGS);
    settings_accessors!(str get_output_bin, set_output_bin, OUTPUT_BIN);
    settings_accessors!(int get_n_copies, set_n_copies, N_COPIES, 1);
    settings_accessors!(int get_number_up, set_number_up, NUMBER_UP, 1);
    settings_accessors!(double get_printer_lpi, set_printer_lpi, PRINTER_LPI, DEFAULT_PRINTER_LPI);
    settings_accessors!(double get_scale, set_scale, SCALE, DEFAULT_SCALE_PERCENT);
    settings_accessors!(bool get_use_color, set_use_color, USE_COLOR, true);
    settings_accessors!(bool get_collate, set_collate, COLLATE, true);
    settings_accessors!(bool get_reverse, set_reverse, REVERSE, false);
    settings_accessors!(enum get_orientation, set_orientation, ORIENTATION, PageOrientation);
    settings_accessors!(enum get_duplex, set_duplex, DUPLEX, PrintDuplex);
    settings_accessors!(enum get_quality, set_quality, QUALITY, PrintQuality);
    settings_accessors!(enum get_page_set, set_page_set, PAGE_SET, PrintPageSet);
    settings_accessors!(enum get_print_pages, set_print_pages, PRINT_PAGES, PrintPages);
}

pub mod keys {
    pub const COLLATE: &str = "collate";
    pub const DEFAULT_SOURCE: &str = "default-source";
    pub const DITHER: &str = "dither";
    pub const DUPLEX: &str = "duplex";
    pub const FINISHINGS: &str = "finishings";
    pub const MEDIA_TYPE: &str = "media-type";
    pub const N_COPIES: &str = "n-copies";
    pub const NUMBER_UP: &str = "number-up";
    pub const NUMBER_UP_LAYOUT: &str = "number-up-layout";
    pub const ORIENTATION: &str = "orientation";
    pub const OUTPUT_BIN: &str = "output-bin";
    pub const PAGE_RANGES: &str = "page-ranges";
    pub const PAGE_SET: &str = "page-set";
    pub const PAPER_FORMAT: &str = "paper-format";
    pub const PAPER_HEIGHT: &str = "paper-height";
    pub const PAPER_WIDTH: &str = "paper-width";
    pub const PRINT_PAGES: &str = "print-pages";
    pub const PRINTER: &str = "printer";
    pub const PRINTER_LPI: &str = "printer-lpi";
    pub const QUALITY: &str = "quality";
    pub const RESOLUTION: &str = "resolution";
    pub const RESOLUTION_X: &str = "resolution-x";
    pub const RESOLUTION_Y: &str = "resolution-y";
    pub const REVERSE: &str = "reverse";
    pub const SCALE: &str = "scale";
    pub const USE_COLOR: &str = "use-color";
}

/// Margins stay in unrotated paper coordinates; landscape extents swap top/bottom with
/// left/right. Negative or oversized values stay literal as in GTK; validate before rendering.
#[derive(Clone, Debug, PartialEq)]
pub struct PageSetup {
    orientation: PageOrientation,
    paper: PaperSize,
    top_mm: f64,
    bottom_mm: f64,
    left_mm: f64,
    right_mm: f64,
}

impl Default for PageSetup {
    fn default() -> Self {
        Self::new()
    }
}

impl PageSetup {
    pub fn new() -> Self {
        Self::new_with_defaults(&PaperDefaults::default())
    }

    pub fn new_with_defaults(defaults: &PaperDefaults) -> Self {
        let mut setup = Self {
            orientation: PageOrientation::Portrait,
            paper: PaperSize::new_with_defaults(None, defaults),
            top_mm: 0.0,
            bottom_mm: 0.0,
            left_mm: 0.0,
            right_mm: 0.0,
        };
        setup.set_paper_size_and_default_margins(&setup.paper.clone());
        setup
    }

    pub fn get_orientation(&self) -> PageOrientation {
        self.orientation
    }

    pub fn set_orientation(&mut self, orientation: PageOrientation) {
        self.orientation = orientation;
    }

    pub fn get_paper_size(&self) -> &PaperSize {
        &self.paper
    }

    pub fn paper_size_mut(&mut self) -> &mut PaperSize {
        &mut self.paper
    }

    pub fn set_paper_size(&mut self, paper: &PaperSize) {
        self.paper = paper.clone();
    }

    pub fn set_paper_size_and_default_margins(&mut self, paper: &PaperSize) {
        self.paper = paper.clone();
        self.top_mm = paper.default_top_margin(PrintUnit::Millimeters);
        self.bottom_mm = paper.default_bottom_margin(PrintUnit::Millimeters);
        self.left_mm = paper.default_left_margin(PrintUnit::Millimeters);
        self.right_mm = paper.default_right_margin(PrintUnit::Millimeters);
    }

    pub fn get_top_margin(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.top_mm)
    }

    pub fn get_bottom_margin(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.bottom_mm)
    }

    pub fn get_left_margin(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.left_mm)
    }

    pub fn get_right_margin(&self, unit: PrintUnit) -> f64 {
        unit.from_mm(self.right_mm)
    }

    pub fn set_top_margin(&mut self, value: f64, unit: PrintUnit) {
        self.top_mm = unit.to_mm(value);
    }

    pub fn set_bottom_margin(&mut self, value: f64, unit: PrintUnit) {
        self.bottom_mm = unit.to_mm(value);
    }

    pub fn set_left_margin(&mut self, value: f64, unit: PrintUnit) {
        self.left_mm = unit.to_mm(value);
    }

    pub fn set_right_margin(&mut self, value: f64, unit: PrintUnit) {
        self.right_mm = unit.to_mm(value);
    }

    pub fn get_paper_width(&self, unit: PrintUnit) -> f64 {
        if self.orientation.is_landscape() {
            self.paper.height(unit)
        } else {
            self.paper.width(unit)
        }
    }

    pub fn get_paper_height(&self, unit: PrintUnit) -> f64 {
        if self.orientation.is_landscape() {
            self.paper.width(unit)
        } else {
            self.paper.height(unit)
        }
    }

    pub fn get_page_width(&self, unit: PrintUnit) -> f64 {
        let margins = if self.orientation.is_landscape() {
            self.top_mm + self.bottom_mm
        } else {
            self.left_mm + self.right_mm
        };
        unit.from_mm(self.get_paper_width(PrintUnit::Millimeters) - margins)
    }

    pub fn get_page_height(&self, unit: PrintUnit) -> f64 {
        let margins = if self.orientation.is_landscape() {
            self.left_mm + self.right_mm
        } else {
            self.top_mm + self.bottom_mm
        };
        unit.from_mm(self.get_paper_height(PrintUnit::Millimeters) - margins)
    }

    pub fn new_from_file(path: impl AsRef<Path>) -> Result<Self, PrintDataError> {
        Self::new_from_key_file(&PrintKeyFile::from_file(path)?, None)
    }

    pub fn new_from_key_file(
        file: &PrintKeyFile,
        group: Option<&str>,
    ) -> Result<Self, PrintDataError> {
        let mut setup = Self::new();
        setup.load_key_file(file, group)?;
        Ok(setup)
    }

    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<(), PrintDataError> {
        self.load_key_file(&PrintKeyFile::from_file(path)?, None)
    }

    /// Replaces paper and margins only when every required value parses.
    pub fn load_key_file(
        &mut self,
        file: &PrintKeyFile,
        group: Option<&str>,
    ) -> Result<(), PrintDataError> {
        let group = group.unwrap_or(PAGE_SETUP_GROUP);
        if !file.has_group(group) {
            return Err(PrintDataError::MissingGroup);
        }
        let top = required_key_double(file, group, "MarginTop")?;
        let bottom = required_key_double(file, group, "MarginBottom")?;
        let left = required_key_double(file, group, "MarginLeft")?;
        let right = required_key_double(file, group, "MarginRight")?;
        self.paper = PaperSize::new_from_key_file(file, Some(group))?;
        (self.top_mm, self.bottom_mm, self.left_mm, self.right_mm) = (top, bottom, left, right);
        if let Some(orientation) = file.get(group, "Orientation") {
            self.orientation = PageOrientation::from_file(orientation);
        }
        Ok(())
    }

    pub fn to_key_file(
        &self,
        file: &mut PrintKeyFile,
        group: Option<&str>,
    ) -> Result<(), PrintDataError> {
        let group = group.unwrap_or(PAGE_SETUP_GROUP);
        self.paper.to_key_file(file, group)?;
        for (key, value) in self.margin_entries() {
            file.set(group, key, &format_double(value))?;
        }
        file.set(group, "Orientation", &self.orientation.file_token())
    }

    pub fn to_file(&self, path: impl AsRef<Path>) -> Result<(), PrintDataError> {
        let mut file = PrintKeyFile::new();
        self.to_key_file(&mut file, None)?;
        file.to_file(path)
    }

    pub fn to_gvariant(&self) -> Result<PrintVariantDictionary, PrintDataError> {
        let mut dictionary = self.paper.to_gvariant()?;
        for (key, value) in self.margin_entries() {
            dictionary.insert(key, PrintVariantValue::Double(value));
        }
        dictionary.insert(
            "Orientation",
            PrintVariantValue::String(self.orientation.file_token()),
        );
        Ok(dictionary)
    }

    /// Imports present values over the defaults; an unusable paper keeps the default paper.
    pub fn new_from_gvariant(dictionary: &PrintVariantDictionary) -> Self {
        let mut setup = Self::new();
        if let Ok(paper) = PaperSize::new_from_gvariant(dictionary) {
            setup.paper = paper;
        }
        let margins = [
            ("MarginTop", &mut setup.top_mm),
            ("MarginBottom", &mut setup.bottom_mm),
            ("MarginLeft", &mut setup.left_mm),
            ("MarginRight", &mut setup.right_mm),
        ];
        for (key, margin) in margins {
            if let Some(value) = dictionary.double(key) {
                *margin = value;
            }
        }
        if let Some(value) = dictionary.string("Orientation") {
            setup.orientation = PageOrientation::from_file(value);
        }
        setup
    }

    fn margin_entries(&self) -> [(&'static str, f64); 4] {
        [
            ("MarginTop", self.top_mm),
            ("MarginBottom", self.bottom_mm),
            ("MarginLeft", self.left_mm),
            ("MarginRight", self.right_mm),
        ]
    }
}

fn validate_keyfile_key(key: &str) -> Result<(), PrintDataError> {
    if key.is_empty() || key.contains('=') || key.starts_with(' ') || key.ends_with(' ') {
        return Err(PrintDataError::InvalidKey);
    }
    if let Some(open) = key.find('[') {
        let base = &key[..open];
        let locale = key[open + 1..]
            .strip_suffix(']')
            .ok_or(PrintDataError::InvalidKey)?;
        if base.is_empty()
            || base.ends_with(' ')
            || base.contains(']')
            || locale.chars().any(|character| {
                !crate::text_boundaries::is_unicode_alphanumeric(character)
                    && !matches!(character, '-' | '_' | '.' | '@')
            })
        {
            return Err(PrintDataError::InvalidKey);
        }
    } else if key.contains(']') {
        return Err(PrintDataError::InvalidKey);
    }
    Ok(())
}

fn keyfile_trim_start(value: &[u8]) -> &[u8] {
    let start = value
        .iter()
        .position(|byte| !ascii_space(char::from(*byte)))
        .unwrap_or(value.len());
    &value[start..]
}

fn keyfile_trim_end(value: &[u8]) -> &[u8] {
    let end = value
        .iter()
        .rposition(|byte| !ascii_space(char::from(*byte)))
        .map_or(0, |index| index + 1);
    &value[..end]
}

/// g_key_file_set_string's escaping: blanks only while just blanks and line breaks came
/// before; newlines, carriage returns and backslashes always.
fn escape_value(value: &str) -> String {
    let mut output = String::new();
    let mut leading = true;
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            '\t' if leading => output.push_str("\\t"),
            ' ' if leading => output.push_str("\\s"),
            _ => output.push(character),
        }
        leading &= matches!(character, ' ' | '\t' | '\n' | '\r');
    }
    output
}

/// Decodes GTK key-file escapes; an unknown escape leaves the value undecodable.
fn unescape_value(value: &str) -> Option<String> {
    let mut output = String::new();
    let mut characters = value.chars();
    while let Some(character) = characters.next() {
        if character != '\\' {
            output.push(character);
            continue;
        }
        output.push(match characters.next()? {
            's' => ' ',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            '\\' => '\\',
            _ => return None,
        });
    }
    Some(output)
}

/// Formats like g_ascii_dtostr: 17 significant digits in %g style.
fn format_double(value: f64) -> String {
    let sign = if value.is_sign_negative() { "-" } else { "" };
    if value.is_nan() {
        return format!("{sign}nan");
    }
    if value.is_infinite() {
        return format!("{sign}inf");
    }
    if value == 0.0 {
        return format!("{sign}0");
    }
    let scientific = format!("{:.*e}", PRINT_DOUBLE_SIGNIFICANT_DIGITS - 1, value.abs());
    let (mantissa, exponent) = scientific
        .split_once('e')
        .expect("finite scientific formatting includes an exponent");
    let exponent: i32 = exponent
        .parse()
        .expect("binary64 decimal exponent fits i32");
    let digits = mantissa.replace('.', "");
    let digits = digits.trim_end_matches('0');
    let mut output = sign.to_owned();
    if exponent < PRINT_FIXED_MIN_EXPONENT || exponent >= PRINT_DOUBLE_SIGNIFICANT_DIGITS as i32 {
        output.push_str(&digits[..1]);
        if digits.len() > 1 {
            output.push('.');
            output.push_str(&digits[1..]);
        }
        output.push_str(&format!("e{exponent:+03}"));
    } else if exponent < 0 {
        output.push_str("0.");
        output.push_str(&"0".repeat((-exponent - 1) as usize));
        output.push_str(digits);
    } else {
        let point = exponent as usize + 1;
        if point >= digits.len() {
            output.push_str(digits);
            output.push_str(&"0".repeat(point - digits.len()));
        } else {
            output.push_str(&digits[..point]);
            output.push('.');
            output.push_str(&digits[point..]);
        }
    }
    output
}

fn required_key_double(
    file: &PrintKeyFile,
    group: &str,
    key: &'static str,
) -> Result<f64, PrintDataError> {
    let value = file
        .raw_value(group, key)
        .ok_or(PrintDataError::MissingValue(key))?;
    let value = std::str::from_utf8(value).map_err(|_| PrintDataError::InvalidNumber)?;
    match double_prefix(value) {
        (number, end) if end != 0 && end == value.len() => Ok(number),
        _ => Err(PrintDataError::InvalidNumber),
    }
}

fn standard_paper(name: &str) -> Option<PaperSize> {
    standard_papers().find(|paper| paper.name() == name)
}

fn standard_papers() -> impl Iterator<Item = PaperSize> {
    STANDARD_PAPER_DATA.lines().map(|line| {
        let mut fields = line.split('|');
        let mut field = || {
            fields
                .next()
                .expect("static paper catalogue has four fields")
        };
        let (name, dimensions, display_name, ppd) = (field(), field(), field(), field());
        let (width_mm, height_mm) =
            parse_media_dimensions(dimensions).expect("static PWG dimensions are well formed");
        PaperSize {
            ppd_name: (!ppd.is_empty()).then(|| ppd.to_owned()),
            catalog_display_name: true,
            ..PaperSize::literal(
                name,
                display_name,
                f64::from(width_mm as f32),
                f64::from(height_mm as f32),
            )
        }
    })
}

fn parse_full_media_name(name: &str) -> Option<(&str, f64, f64)> {
    let first = name.find('_')?;
    let separator = first + 1 + name[first + 1..].find('_')?;
    let (width, height) = parse_media_dimensions(&name[separator + 1..])?;
    Some((&name[..separator], width, height))
}

fn parse_media_dimensions(value: &str) -> Option<(f64, f64)> {
    let (width, end) = double_prefix(value);
    if end == 0 || value.as_bytes().get(end) != Some(&b'x') {
        return None;
    }
    let (height, consumed) = double_prefix(&value[end + 1..]);
    if consumed == 0 {
        return None;
    }
    let unit = match &value[end + 1 + consumed..] {
        "in" => PrintUnit::Inches,
        "mm" => PrintUnit::Millimeters,
        _ => return None,
    };
    Some((unit.to_mm(width), unit.to_mm(height)))
}

fn improve_paper_display_name(value: &str) -> String {
    if let Some(index) = value.rfind('x') {
        let bytes = value.as_bytes();
        if index > 0
            && bytes[index - 1].is_ascii_digit()
            && bytes.get(index + 1).is_some_and(u8::is_ascii_digit)
        {
            return format!("{}×{}", &value[..index], &value[index + 1..]);
        }
    }
    value.to_owned()
}

fn ascii_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}')
}

/// Like GTK's atoi and (gint) strtol on LP64: the decimal prefix saturates at the 64-bit
/// range, then keeps its low 32 bits. Returns (value, consumed bytes), (0, 0) without digits.
fn int_prefix(value: &str) -> (i32, usize) {
    let start = value.len() - value.trim_start_matches(ascii_space).len();
    let bytes = value.as_bytes();
    let mut position = start;
    let negative = bytes.get(position) == Some(&b'-');
    if matches!(bytes.get(position), Some(b'+' | b'-')) {
        position += 1;
    }
    let digits = position;
    let mut number = 0u64;
    while let Some(digit) = bytes.get(position).filter(|digit| digit.is_ascii_digit()) {
        number = number
            .saturating_mul(DECIMAL_RADIX)
            .saturating_add(u64::from(*digit - b'0'));
        position += 1;
    }
    if position == digits {
        return (0, 0);
    }
    let result = if negative {
        number.min(i64::MAX as u64 + 1).wrapping_neg() as i64
    } else {
        number.min(i64::MAX as u64) as i64
    };
    (result as i32, position)
}

/// g_ascii_strtod prefix: (value, consumed bytes), (0.0, 0) when no number is present.
fn double_prefix(value: &str) -> (f64, usize) {
    crate::color::ascii_double_prefix(value).unwrap_or((0.0, 0))
}
