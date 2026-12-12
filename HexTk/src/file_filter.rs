/*
Module: hex_toolkit.file_filter
Purpose: Own ordered filters, MIME relationships/icon metadata and UTF-8 globs.
Created: 2026-10-25
Architecture: Filters inspect borrowed metadata against owned MIME snapshots.
Explicit XDG discovery/load reads cache, text and glob databases; snapshots guess content
types; a caller-owned service rechecks file timestamps after its refresh interval.
Filter callbacks run from live append-only rule traversal outside state borrows.
GTK rules, XDG relationships and globs are independently written Rust; no C is retained.
*/

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::ops::BitOr;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

/// Largest MIME database file read from disk.
pub const MAX_MIME_DATA_BYTES: usize = 1_048_576;
pub const MIME_SERVICE_REFRESH_INTERVAL: Duration = Duration::from_secs(5);
const MIME_WATCH_NAMES: &[&str] = &[
    "mime.cache",
    "aliases",
    "subclasses",
    "icons",
    "generic-icons",
    "globs",
    "globs2",
    "magic",
];
const MIME_TEXT_FILES: &[&str] = &["aliases", "subclasses", "icons", "generic-icons"];
const MIME_GLOB_FILES: [(&str, bool); 2] = [("globs2", true), ("globs", false)];
const MIME_NO_GLOBS: &str = "__NOGLOBS__";
const MIME_GLOB_DEFAULT_WEIGHT: u32 = 50;
const MIME_GLOB_CASE_FLAG: &str = "cs";
/// Bytes read from a file whose name does not settle its type, as GIO sniffs.
pub const MIME_SNIFF_BYTES: usize = 4096;
const MIME_ZERO_SIZE: &str = "application/x-zerosize";
const MIME_DIRECTORY: &str = "inode/directory";
const MIME_COMMENT_OPEN: &str = "<comment";
const MIME_COMMENT_CLOSE: &str = "</comment>";
const MIME_LANG_ATTRIBUTE: &str = "xml:lang";
const ASCII_BACKSPACE: u8 = 0x08;
const MIME_CACHE_HEADER_BYTES: usize = 40;
const MIME_CACHE_WORD_BYTES: usize = 4;
const MIME_CACHE_PAIR_BYTES: usize = MIME_CACHE_WORD_BYTES * 2;
const MIME_CACHE_ALIAS_OFFSET: usize = MIME_CACHE_WORD_BYTES;
const MIME_CACHE_PARENT_OFFSET: usize = MIME_CACHE_ALIAS_OFFSET + MIME_CACHE_WORD_BYTES;
const MIME_CACHE_ICON_OFFSET: usize = 32;
const MIME_CACHE_GENERIC_ICON_OFFSET: usize = 36;
const MIME_CACHE_MAJOR: u16 = 1;
const MIME_CACHE_MINOR_MIN: u16 = 1;
const MIME_CACHE_MINOR_MAX: u16 = 2;
const XDG_DEFAULT_DATA_DIRS: &str = "/usr/local/share/:/usr/share/";
const MIME_PLAIN_TEXT: &str = "text/plain";
const MIME_BINARY_STREAM: &str = "application/octet-stream";
#[cfg(target_os = "linux")]
const MIME_OPEN_NONBLOCK: i32 = 0o4000;
const FILTER_DIR_SEPARATOR: char = if cfg!(windows) { '\\' } else { '/' };
const MIME_RULE: u32 = 1;
const PATTERN_RULE: u32 = 0;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FilterError {
    InvalidFlags,
    InvalidMime,
    InvalidMimeData { line: usize },
    MimeAliasCycle,
    InvalidMimeCache { offset: usize },
    MimeCacheVersion { major: u16, minor: u16 },
    UnnamedVariant,
}

impl fmt::Display for FilterError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "filter error: {self:?}")
    }
}

impl Error for FilterError {}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FileFilterFlags(u32);

impl FileFilterFlags {
    pub const NONE: Self = Self(0);
    pub const FILENAME: Self = Self(1);
    pub const URI: Self = Self(2);
    pub const DISPLAY_NAME: Self = Self(4);
    pub const MIME_TYPE: Self = Self(8);
    pub const ALL: Self =
        Self(Self::FILENAME.0 | Self::URI.0 | Self::DISPLAY_NAME.0 | Self::MIME_TYPE.0);

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn from_bits(bits: u32) -> Result<Self, FilterError> {
        if bits & !Self::ALL.0 != 0 {
            return Err(FilterError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl BitOr for FileFilterFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RecentFilterFlags(u32);

impl RecentFilterFlags {
    pub const NONE: Self = Self(0);
    pub const URI: Self = Self(1);
    pub const DISPLAY_NAME: Self = Self(2);
    pub const MIME_TYPE: Self = Self(4);
    pub const APPLICATION: Self = Self(8);
    pub const GROUP: Self = Self(16);
    pub const AGE: Self = Self(32);
    pub const ALL: Self = Self(63);

    pub fn bits(self) -> u32 {
        self.0
    }

    pub fn from_bits(bits: u32) -> Result<Self, FilterError> {
        if bits & !Self::ALL.0 != 0 {
            return Err(FilterError::InvalidFlags);
        }
        Ok(Self(bits))
    }

    pub fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl BitOr for RecentFilterFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

/// Option presence sets the contains mask, including empty fields; custom rules get the same
/// fields. An absent required field skips the rule; rules are ORed in order, first match stops.
#[derive(Clone, Copy, Debug, Default)]
pub struct FileFilterInfo<'a> {
    pub filename: Option<&'a str>,
    pub uri: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub mime_type: Option<&'a str>,
}

impl FileFilterInfo<'_> {
    pub fn contains(&self) -> FileFilterFlags {
        FileFilterFlags(
            u32::from(self.filename.is_some())
                | (u32::from(self.uri.is_some()) << 1)
                | (u32::from(self.display_name.is_some()) << 2)
                | (u32::from(self.mime_type.is_some()) << 3),
        )
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RecentFilterInfo<'a> {
    pub uri: Option<&'a str>,
    pub display_name: Option<&'a str>,
    pub mime_type: Option<&'a str>,
    pub applications: Option<&'a [String]>,
    pub groups: Option<&'a [String]>,
    pub age: Option<i32>,
}

impl RecentFilterInfo<'_> {
    pub fn contains(&self) -> RecentFilterFlags {
        RecentFilterFlags(
            u32::from(self.uri.is_some())
                | (u32::from(self.display_name.is_some()) << 1)
                | (u32::from(self.mime_type.is_some()) << 2)
                | (u32::from(self.applications.is_some()) << 3)
                | (u32::from(self.groups.is_some()) << 4)
                | (u32::from(self.age.is_some()) << 5),
        )
    }
}

// Search order is captured once; loading is explicit and synchronous, and matching a snapshot
// never reads files or environment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FilterMimeSearchPath {
    directories: Vec<PathBuf>,
}

#[derive(Debug)]
pub enum FilterMimeLoadError {
    UnsupportedPlatform,
    CurrentDirectory(io::Error),
    Database(FilterError),
}

impl fmt::Display for FilterMimeLoadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "MIME snapshot: {self:?}")
    }
}

impl Error for FilterMimeLoadError {}

impl From<FilterError> for FilterMimeLoadError {
    fn from(error: FilterError) -> Self {
        Self::Database(error)
    }
}

#[derive(Debug)]
pub struct FilterMimeSnapshot {
    pub search_path: FilterMimeSearchPath,
    pub database: FilterMimeDatabase,
    pub uses_caches: bool,
    // None when some file could not be observed; such a snapshot is never reused.
    stamps: Option<Vec<Option<SystemTime>>>,
}

// Clones share one cached snapshot. Like xdgmime, an expired snapshot is reused when no
// database file changed its modification time; invalidate forces a full reload.
#[derive(Clone)]
pub struct FilterMimeService(Rc<FilterMimeServiceInner>);

struct FilterMimeServiceInner {
    search_path: FilterMimeSearchPath,
    snapshot: RefCell<Option<Arc<FilterMimeSnapshot>>>,
    checked_at: Cell<Option<Instant>>,
    reusable: Cell<bool>,
}

impl FilterMimeService {
    pub fn new(search_path: FilterMimeSearchPath) -> Self {
        Self(Rc::new(FilterMimeServiceInner {
            search_path,
            snapshot: RefCell::new(None),
            checked_at: Cell::new(None),
            reusable: Cell::new(false),
        }))
    }

    pub fn from_environment() -> Result<Self, FilterMimeLoadError> {
        Ok(Self::new(FilterMimeSearchPath::from_environment()?))
    }

    pub fn search_path(&self) -> &FilterMimeSearchPath {
        &self.0.search_path
    }

    pub fn last_snapshot(&self) -> Option<Arc<FilterMimeSnapshot>> {
        self.0.snapshot.borrow().clone()
    }

    pub fn invalidate(&self) {
        self.0.reusable.set(false);
        self.0.checked_at.set(None);
    }

    pub fn snapshot_is_fresh(&self, snapshot: &Arc<FilterMimeSnapshot>) -> bool {
        self.0.reusable.get()
            && self
                .0
                .snapshot
                .borrow()
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, snapshot))
            && self
                .0
                .checked_at
                .get()
                .is_some_and(|checked| checked.elapsed() < MIME_SERVICE_REFRESH_INTERVAL)
    }

    pub fn get_snapshot(&self) -> Result<Arc<FilterMimeSnapshot>, FilterMimeLoadError> {
        if let Some(snapshot) = self.last_snapshot().filter(|_| self.0.reusable.get()) {
            if self.snapshot_is_fresh(&snapshot) {
                return Ok(snapshot);
            }
            let stamps = self.0.search_path.observe();
            if stamps.is_some() && stamps == snapshot.stamps {
                self.0.checked_at.set(Some(Instant::now()));
                return Ok(snapshot);
            }
        }
        let snapshot = Arc::new(self.0.search_path.load()?);
        *self.0.snapshot.borrow_mut() = Some(snapshot.clone());
        self.0.reusable.set(true);
        self.0.checked_at.set(Some(Instant::now()));
        Ok(snapshot)
    }
}

impl FilterMimeSearchPath {
    pub fn from_mime_directories(directories: &[PathBuf]) -> Result<Self, FilterMimeLoadError> {
        let current = std::env::current_dir().map_err(FilterMimeLoadError::CurrentDirectory)?;
        Ok(Self {
            directories: directories
                .iter()
                .map(|directory| current.join(directory))
                .collect(),
        })
    }

    pub fn from_environment() -> Result<Self, FilterMimeLoadError> {
        if !cfg!(unix) {
            return Err(FilterMimeLoadError::UnsupportedPlatform);
        }
        let mut directories = Vec::new();
        if let Some(mut directory) = std::env::var_os("XDG_DATA_HOME") {
            directory.push("/mime/");
            directories.push(PathBuf::from(directory));
        } else if let Some(mut directory) = std::env::var_os("HOME") {
            directory.push("/.local/share/mime/");
            directories.push(PathBuf::from(directory));
        }
        let data_dirs =
            std::env::var_os("XDG_DATA_DIRS").unwrap_or_else(|| XDG_DEFAULT_DATA_DIRS.into());
        directories.extend(
            std::env::split_paths(&data_dirs)
                .filter(|directory| !directory.as_os_str().is_empty())
                .map(|directory| directory.join("mime")),
        );
        Self::from_mime_directories(&directories)
    }

    pub fn directories(&self) -> &[PathBuf] {
        &self.directories
    }

    /// g_content_type_get_description: the untranslated comment of the first media XML file
    /// naming the canonical type, else "TYPE type". Reads small files synchronously, as GIO.
    pub fn content_type_description(&self, database: &FilterMimeDatabase, mime: &str) -> String {
        let canonical = database.canonical(mime);
        if validate_mime(canonical).is_ok() {
            for directory in &self.directories {
                let path = directory.join(format!("{canonical}.xml"));
                let Ok(Some(bytes)) = read_mime_file(&path) else {
                    continue;
                };
                if let Some(comment) = std::str::from_utf8(&bytes).ok().and_then(mime_comment) {
                    return comment;
                }
            }
        }
        format!("{mime} type")
    }

    // Stamps are taken before reading so a concurrent replacement shows up on the next refresh.
    fn observe(&self) -> Option<Vec<Option<SystemTime>>> {
        let mut stamps = Vec::new();
        for directory in &self.directories {
            let names = std::iter::once(None).chain(MIME_WATCH_NAMES.iter().map(Some));
            for name in names {
                let path = name.map_or_else(|| directory.clone(), |name| directory.join(name));
                stamps.push(match std::fs::metadata(path) {
                    Ok(metadata) => Some(metadata.modified().ok()?),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(_) => return None,
                });
            }
        }
        Some(stamps)
    }

    pub fn load(&self) -> Result<FilterMimeSnapshot, FilterMimeLoadError> {
        let mut stamps = self.observe();
        let mut cached = Vec::new();
        let mut text = Vec::new();
        let mut globs = Vec::new();
        let mut read = |path: PathBuf| match read_mime_file(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                stamps = None;
                None
            }
        };
        for directory in &self.directories {
            // Globs come from globs2 (or legacy globs) beside any cache, as xdgmime reads them.
            let glob_layer = MIME_GLOB_FILES.iter().find_map(|(name, weighted)| {
                let bytes = read(directory.join(name))?;
                let data = std::str::from_utf8(&bytes).ok()?;
                FilterMimeDatabase::from_globs(data, *weighted).ok()
            });
            globs.extend(glob_layer);
            let cache = read(directory.join("mime.cache"))
                .and_then(|bytes| FilterMimeDatabase::from_cache(&bytes).ok());
            if let Some(layer) = cache {
                cached.push(layer);
                continue;
            }
            for name in MIME_TEXT_FILES {
                let Some(bytes) = read(directory.join(name)) else {
                    continue;
                };
                let Ok(data) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                let layer = match *name {
                    "aliases" => FilterMimeDatabase::from_shared_mime_info(data, ""),
                    "subclasses" => FilterMimeDatabase::from_shared_mime_info("", data),
                    "icons" => FilterMimeDatabase::from_icon_metadata(data, ""),
                    _ => FilterMimeDatabase::from_icon_metadata("", data),
                };
                text.extend(layer.ok());
            }
        }
        // xdgmime switches relationship lookup to its cache list if any cache
        // opened successfully; text fallback layers are then not consulted.
        let uses_caches = !cached.is_empty();
        let mut database = FilterMimeDatabase::new();
        for layer in if uses_caches { &cached } else { &text } {
            database.merge_first(layer)?;
        }
        for layer in &globs {
            database.merge_first(layer)?;
        }
        Ok(FilterMimeSnapshot {
            search_path: self.clone(),
            database,
            uses_caches,
            stamps,
        })
    }
}

// Ok(None) is a missing file; other open or read failures and oversized files are errors.
fn read_mime_file(path: &Path) -> io::Result<Option<Vec<u8>>> {
    let mut options = File::options();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(MIME_OPEN_NONBLOCK);
    }
    let file = match options.open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_MIME_DATA_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_MIME_DATA_BYTES {
        return Err(io::ErrorKind::FileTooLarge.into());
    }
    Ok(Some(bytes))
}

// Relationships and icon names accept shared-mime-info text or v1.1/v1.2 caches; snapshots supply
// host relationships. Literal, wildcard and text/stream inheritance also work on an empty database.
#[derive(Clone, Debug, Default)]
pub struct FilterMimeDatabase {
    aliases: BTreeMap<String, String>,
    parents: BTreeMap<String, Vec<String>>,
    icons: BTreeMap<String, String>,
    generic_icons: BTreeMap<String, String>,
    globs: Vec<MimeGlob>,
    no_globs: BTreeSet<String>,
}

/// One shared-mime-info glob: weight, type, pattern and case sensitivity.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MimeGlob {
    pub weight: u32,
    pub mime: String,
    pub pattern: String,
    pub case_sensitive: bool,
}

impl MimeGlob {
    fn literal(&self) -> bool {
        !self.pattern.contains(['*', '?', '['])
    }

    // "*.ext" with no other wildcard: matched as a suffix, longest suffix first.
    fn suffix(&self) -> Option<&str> {
        let suffix = self.pattern.strip_prefix('*')?;
        (!suffix.is_empty() && !suffix.contains(['*', '?', '['])).then_some(suffix)
    }

    fn folded(&self, text: &str) -> String {
        if self.case_sensitive {
            text.to_owned()
        } else {
            text.to_lowercase()
        }
    }
}

impl FilterMimeDatabase {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_shared_mime_info(aliases: &str, subclasses: &str) -> Result<Self, FilterError> {
        let mut database = Self::new();
        for (text, alias) in [(aliases, true), (subclasses, false)] {
            for (line, row) in text.lines().enumerate() {
                let row = row.split('#').next().unwrap_or("").trim();
                if row.is_empty() {
                    continue;
                }
                let fields: Vec<&str> = row.split_whitespace().collect();
                let [child, parent] = fields[..] else {
                    return Err(FilterError::InvalidMimeData { line: line + 1 });
                };
                if alias {
                    database.add_alias(child, parent)?;
                } else {
                    database.add_subclass(child, parent)?;
                }
            }
        }
        Ok(database)
    }

    pub fn from_icon_metadata(icons: &str, generic_icons: &str) -> Result<Self, FilterError> {
        let mut database = Self::new();
        for (text, generic) in [(icons, false), (generic_icons, true)] {
            for (line, row) in text.split_terminator('\n').enumerate() {
                if row.starts_with('#') {
                    continue;
                }
                let Some((mime, name)) = row.split_once(':') else {
                    continue;
                };
                database
                    .add_icon_name(mime, name, generic)
                    .map_err(|_| FilterError::InvalidMimeData { line: line + 1 })?;
            }
        }
        Ok(database)
    }

    pub fn from_cache(bytes: &[u8]) -> Result<Self, FilterError> {
        let cache = MimeCacheReader::new(bytes)?;
        let mut database = Self::new();
        let (aliases, count) = cache.table(MIME_CACHE_ALIAS_OFFSET)?;
        for row in 0..count {
            let record = aliases + row * MIME_CACHE_PAIR_BYTES;
            database.add_alias(
                cache.string(cache.word(record)?)?,
                cache.string(cache.word(record + MIME_CACHE_WORD_BYTES)?)?,
            )?;
        }
        let (parents, count) = cache.table(MIME_CACHE_PARENT_OFFSET)?;
        for row in 0..count {
            let record = parents + row * MIME_CACHE_PAIR_BYTES;
            let child = cache.string(cache.word(record)?)?;
            let offset = cache.word(record + MIME_CACHE_WORD_BYTES)?;
            let (values, count) = cache.list(offset, MIME_CACHE_WORD_BYTES)?;
            for parent in 0..count {
                let offset = cache.word(values + parent * MIME_CACHE_WORD_BYTES)?;
                database.add_subclass(child, cache.string(offset)?)?;
            }
        }
        for (header, generic) in [
            (MIME_CACHE_ICON_OFFSET, false),
            (MIME_CACHE_GENERIC_ICON_OFFSET, true),
        ] {
            let (entries, count) = cache.table(header)?;
            for row in 0..count {
                let record = entries + row * MIME_CACHE_PAIR_BYTES;
                database.add_icon_name(
                    cache.string(cache.word(record)?)?,
                    cache.text(cache.word(record + MIME_CACHE_WORD_BYTES)?)?,
                    generic,
                )?;
            }
        }
        Ok(database)
    }

    // Earlier layers win for aliases and icons; subclass lists accumulate. All or nothing.
    fn merge_first(&mut self, layer: &Self) -> Result<(), FilterError> {
        let mut staged = self.clone();
        for (alias, canonical) in &layer.aliases {
            if !staged.aliases.contains_key(alias) {
                staged.add_alias(alias, canonical)?;
            }
        }
        for (child, parents) in &layer.parents {
            for parent in parents {
                staged.add_subclass(child, parent)?;
            }
        }
        for (mime, name) in &layer.icons {
            staged
                .icons
                .entry(mime.clone())
                .or_insert_with(|| name.clone());
        }
        for (mime, name) in &layer.generic_icons {
            staged
                .generic_icons
                .entry(mime.clone())
                .or_insert_with(|| name.clone());
        }
        for glob in &layer.globs {
            if !staged.no_globs.contains(&glob.mime) && !staged.globs.contains(glob) {
                staged.globs.push(glob.clone());
            }
        }
        staged.no_globs.extend(layer.no_globs.iter().cloned());
        *self = staged;
        Ok(())
    }

    /// Parses globs2 ("weight:type:pattern[:flags]") or legacy globs ("type:pattern", weight
    /// 50). __NOGLOBS__ hides that type's globs in later, lower-priority layers.
    pub fn from_globs(text: &str, weighted: bool) -> Result<Self, FilterError> {
        let mut database = Self::new();
        for (line, row) in text.lines().enumerate() {
            if row.is_empty() || row.starts_with('#') {
                continue;
            }
            let invalid = FilterError::InvalidMimeData { line: line + 1 };
            let mut fields = row.splitn(if weighted { 4 } else { 2 }, ':');
            let weight = if weighted {
                let value = fields.next().ok_or(invalid.clone())?;
                value.parse::<u32>().map_err(|_| invalid.clone())?
            } else {
                MIME_GLOB_DEFAULT_WEIGHT
            };
            let (Some(mime), Some(pattern)) = (fields.next(), fields.next()) else {
                return Err(invalid);
            };
            validate_mime(mime).map_err(|_| invalid.clone())?;
            if pattern == MIME_NO_GLOBS {
                database.no_globs.insert(mime.to_owned());
                continue;
            }
            let case_sensitive = fields
                .next()
                .is_some_and(|flags| flags.split(',').any(|flag| flag == MIME_GLOB_CASE_FLAG));
            database.add_glob(MimeGlob {
                weight,
                mime: mime.to_owned(),
                pattern: pattern.to_owned(),
                case_sensitive,
            })?;
        }
        Ok(database)
    }

    pub fn add_glob(&mut self, glob: MimeGlob) -> Result<(), FilterError> {
        validate_mime(&glob.mime)?;
        if glob.pattern.is_empty() {
            return Err(FilterError::InvalidMime);
        }
        if !self.globs.contains(&glob) {
            self.globs.push(glob);
        }
        Ok(())
    }

    pub fn globs(&self) -> &[MimeGlob] {
        &self.globs
    }

    /// xdgmime name lookup: a literal name wins, then the longest matching "*.ext" suffixes,
    /// then other globs; only the highest-weight candidates are returned, without duplicates.
    pub fn types_for_file_name(&self, name: &str) -> Vec<String> {
        if let Some(glob) = self
            .globs
            .iter()
            .find(|glob| glob.literal() && glob.folded(name) == glob.folded(&glob.pattern))
        {
            return vec![glob.mime.clone()];
        }
        let mut best_length = 0;
        let mut found: Vec<&MimeGlob> = Vec::new();
        for glob in &self.globs {
            let Some(suffix) = glob.suffix() else {
                continue;
            };
            if !glob.folded(name).ends_with(&glob.folded(suffix)) {
                continue;
            }
            let length = suffix.chars().count();
            if length > best_length {
                best_length = length;
                found.clear();
            }
            if length == best_length {
                found.push(glob);
            }
        }
        if found.is_empty() {
            found = self
                .globs
                .iter()
                .filter(|glob| !glob.literal() && glob.suffix().is_none())
                .filter(|glob| {
                    GlobPattern::new(&glob.folded(&glob.pattern)).matches(&glob.folded(name))
                })
                .collect();
        }
        let top = found.iter().map(|glob| glob.weight).max().unwrap_or(0);
        let mut types: Vec<String> = Vec::new();
        for glob in found.into_iter().filter(|glob| glob.weight == top) {
            if !types.contains(&glob.mime) {
                types.push(glob.mime.clone());
            }
        }
        types
    }

    /// g_content_type_guess: one name match is certain; otherwise sniffed data (text, empty or
    /// binary) picks among the name matches or stands alone. Returns (type, uncertain).
    pub fn guess_content_type(&self, name: Option<&str>, data: Option<&[u8]>) -> (String, bool) {
        let candidates = name.map_or_else(Vec::new, |name| self.types_for_file_name(name));
        if let [only] = &candidates[..] {
            return (only.clone(), false);
        }
        let sniffed = data.map(|data| {
            if data.is_empty() {
                MIME_ZERO_SIZE
            } else if looks_like_text(data) {
                MIME_PLAIN_TEXT
            } else {
                MIME_BINARY_STREAM
            }
        });
        match (candidates.first(), sniffed) {
            (None, Some(sniffed)) => (sniffed.to_owned(), sniffed == MIME_BINARY_STREAM),
            (None, None) => (MIME_BINARY_STREAM.to_owned(), true),
            (Some(first), sniffed) => {
                let chosen = sniffed
                    .and_then(|sniffed| {
                        candidates
                            .iter()
                            .find(|candidate| self.is_a(candidate, sniffed))
                    })
                    .unwrap_or(first);
                (chosen.clone(), true)
            }
        }
    }

    /// GIO local content type: inode types, x-zerosize when empty, then the name guess with
    /// sniffing of MIME_SNIFF_BYTES when uncertain. Blocking: callers run it on workers.
    pub fn query_file_content_type(&self, path: &Path) -> io::Result<String> {
        let link = std::fs::symlink_metadata(path)?;
        let metadata = match std::fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(_) if link.file_type().is_symlink() => return Ok("inode/symlink".to_owned()),
            Err(error) => return Err(error),
        };
        if let Some(special) = special_content_type(&metadata) {
            return Ok(special.to_owned());
        }
        if metadata.len() == 0 {
            return Ok(MIME_ZERO_SIZE.to_owned());
        }
        let name = path.file_name().map(|name| name.to_string_lossy());
        let (guess, uncertain) = self.guess_content_type(name.as_deref(), None);
        if !uncertain {
            return Ok(guess);
        }
        let mut data = Vec::new();
        File::open(path)?
            .take(MIME_SNIFF_BYTES as u64)
            .read_to_end(&mut data)?;
        Ok(self.guess_content_type(name.as_deref(), Some(&data)).0)
    }

    /// The generic icon name GIO derives for a type: the generic-icons entry or "MEDIA-x-generic".
    pub fn generic_icon_name(&self, mime: &str) -> String {
        let mime = self.canonical(mime);
        self.generic_icons.get(mime).cloned().unwrap_or_else(|| {
            let media = mime.split_once('/').map_or(mime, |(media, _)| media);
            format!("{media}-x-generic")
        })
    }

    pub fn add_icon_name(
        &mut self,
        mime: &str,
        name: &str,
        generic: bool,
    ) -> Result<(), FilterError> {
        validate_mime(mime)?;
        let names = if generic {
            &mut self.generic_icons
        } else {
            &mut self.icons
        };
        names.insert(mime.to_owned(), name.to_owned());
        Ok(())
    }

    // GIO preserves the supplied name order, then adds opposite symbolic variants.
    // Its duplicate check uses stripped symbolic names; retain that asymmetry.
    pub fn icon_names(&self, mime: &str) -> Vec<String> {
        let mime = self.canonical(mime);
        let mut initial = Vec::with_capacity(3);
        if let Some(name) = self.icons.get(mime) {
            initial.push(name.clone());
        }
        initial.push(mime.replace('/', "-"));
        initial.push(self.generic_icons.get(mime).cloned().unwrap_or_else(|| {
            let media = mime.split_once('/').map_or(mime, |(media, _)| media);
            format!("{media}-x-generic")
        }));
        let mut names: Vec<String> = Vec::with_capacity(6);
        // An empty MIME type (a recent item's empty mime-type) yields no empty icon name.
        for name in initial.into_iter().filter(|name| !name.is_empty()) {
            let base = name.strip_suffix("-symbolic").unwrap_or(&name);
            if !names.iter().any(|other| other == base) {
                names.push(name);
            }
        }
        let mut variants = Vec::with_capacity(3);
        for name in names.iter().rev() {
            let variant = name
                .strip_suffix("-symbolic")
                .map_or_else(|| format!("{name}-symbolic"), str::to_owned);
            if !names.contains(&variant) && !variants.contains(&variant) {
                variants.insert(0, variant);
            }
        }
        names.extend(variants);
        names
    }

    pub fn add_alias(&mut self, alias: &str, canonical: &str) -> Result<(), FilterError> {
        validate_mime(alias)?;
        validate_mime(canonical)?;
        let mut current = canonical;
        let mut visited = BTreeSet::new();
        while current != alias && visited.insert(current) {
            match self.aliases.get(current) {
                Some(next) => current = next,
                None => break,
            }
        }
        if current == alias || self.aliases.get(current).is_some() {
            return Err(FilterError::MimeAliasCycle);
        }
        self.aliases.insert(alias.to_owned(), canonical.to_owned());
        Ok(())
    }

    pub fn add_subclass(&mut self, child: &str, parent: &str) -> Result<(), FilterError> {
        validate_mime(child)?;
        validate_mime(parent)?;
        let parents = self.parents.entry(child.to_owned()).or_default();
        if !parents.iter().any(|entry| entry == parent) {
            parents.push(parent.to_owned());
        }
        Ok(())
    }

    fn unalias_once<'a>(&'a self, mime: &'a str) -> &'a str {
        self.aliases.get(mime).map_or(mime, String::as_str)
    }

    // GIO converts both filter MIME names once before XDG subclass matching; each recursive step
    // resolves both again. Each (candidate, base) state is explored once, so cycles terminate.
    fn matches_filter_mime(&self, mime: &str, parent: &str) -> bool {
        let mut pending = vec![(self.unalias_once(mime), self.unalias_once(parent))];
        let mut seen = BTreeSet::new();
        while let Some((candidate, base)) = pending.pop() {
            let candidate = self.unalias_once(candidate);
            let base = self.unalias_once(base);
            if !seen.insert((candidate, base)) {
                continue;
            }
            if mime_supertype_matches(candidate, base) {
                return true;
            }
            if let Some(parents) = self.parents.get(candidate) {
                pending.extend(parents.iter().rev().map(|parent| (parent.as_str(), base)));
            }
        }
        false
    }

    // add_alias rejects cycles, so the alias chain always ends.
    fn canonical<'a>(&'a self, mut mime: &'a str) -> &'a str {
        while let Some(next) = self.aliases.get(mime) {
            mime = next;
        }
        mime
    }

    pub fn is_a(&self, mime: &str, parent: &str) -> bool {
        let parent = self.canonical(parent);
        let mut pending = vec![mime];
        let mut visited = BTreeSet::new();
        while let Some(candidate) = pending.pop() {
            let candidate = self.canonical(candidate);
            if mime_supertype_matches(candidate, parent) {
                return true;
            }
            if !visited.insert(candidate) {
                continue;
            }
            // The source looks up the canonical query in the original parent
            // map. Canonicalizing every stored child would invent extra edges.
            if let Some(parents) = self.parents.get(candidate) {
                pending.extend(parents.iter().map(String::as_str));
            }
        }
        false
    }
}

// XDG compares the candidate's media prefix through its first slash. Rule
// strings are preserved at insertion, so do not substitute strict MIME parsing.
fn mime_supertype_matches(candidate: &str, parent: &str) -> bool {
    candidate == parent
        || parent == MIME_PLAIN_TEXT && candidate.starts_with("text/")
        || parent == MIME_BINARY_STREAM && !candidate.starts_with("inode/")
        || parent.ends_with("/*")
            && candidate.find('/').is_some_and(|slash| {
                parent
                    .as_bytes()
                    .starts_with(&candidate.as_bytes()[..=slash])
            })
}

// GIO looks_like_text: no ASCII control byte other than whitespace and backspace.
fn looks_like_text(data: &[u8]) -> bool {
    data.iter().all(|byte| {
        !byte.is_ascii_control() || byte.is_ascii_whitespace() || *byte == ASCII_BACKSPACE
    })
}

#[cfg(unix)]
fn special_content_type(metadata: &std::fs::Metadata) -> Option<&'static str> {
    use std::os::unix::fs::FileTypeExt;
    let kind = metadata.file_type();
    if kind.is_dir() {
        Some(MIME_DIRECTORY)
    } else if kind.is_char_device() {
        Some("inode/chardevice")
    } else if kind.is_block_device() {
        Some("inode/blockdevice")
    } else if kind.is_fifo() {
        Some("inode/fifo")
    } else if kind.is_socket() {
        Some("inode/socket")
    } else {
        None
    }
}

#[cfg(not(unix))]
fn special_content_type(metadata: &std::fs::Metadata) -> Option<&'static str> {
    metadata.is_dir().then_some(MIME_DIRECTORY)
}

// First comment element without an xml:lang attribute, with the five XML entities decoded.
fn mime_comment(xml: &str) -> Option<String> {
    let mut rest = xml;
    while let Some(start) = rest.find(MIME_COMMENT_OPEN) {
        let tail = &rest[start + MIME_COMMENT_OPEN.len()..];
        let close = tail.find('>')?;
        let attributes = &tail[..close];
        let body = &tail[close + 1..];
        let end = body.find(MIME_COMMENT_CLOSE)?;
        if !attributes.contains(MIME_LANG_ATTRIBUTE) && !attributes.ends_with('/') {
            let text = body[..end]
                .replace("&lt;", "<")
                .replace("&gt;", ">")
                .replace("&quot;", "\"")
                .replace("&apos;", "'")
                .replace("&amp;", "&");
            return Some(text.trim().to_owned());
        }
        rest = &body[end..];
    }
    None
}

struct MimeCacheReader<'a> {
    bytes: &'a [u8],
}

impl<'a> MimeCacheReader<'a> {
    fn new(bytes: &'a [u8]) -> Result<Self, FilterError> {
        if bytes.len() < MIME_CACHE_HEADER_BYTES {
            return Err(FilterError::InvalidMimeCache {
                offset: bytes.len(),
            });
        }
        let major = u16::from_be_bytes([bytes[0], bytes[1]]);
        let minor = u16::from_be_bytes([bytes[2], bytes[3]]);
        if major != MIME_CACHE_MAJOR
            || !(MIME_CACHE_MINOR_MIN..=MIME_CACHE_MINOR_MAX).contains(&minor)
        {
            return Err(FilterError::MimeCacheVersion { major, minor });
        }
        Ok(Self { bytes })
    }

    fn word(&self, offset: usize) -> Result<usize, FilterError> {
        let value = offset
            .checked_add(MIME_CACHE_WORD_BYTES)
            .and_then(|end| self.bytes.get(offset..end))
            .filter(|_| offset % MIME_CACHE_WORD_BYTES == 0)
            .ok_or(FilterError::InvalidMimeCache { offset })?;
        Ok(u32::from_be_bytes([value[0], value[1], value[2], value[3]]) as usize)
    }

    fn table(&self, header: usize) -> Result<(usize, usize), FilterError> {
        self.list(self.word(header)?, MIME_CACHE_PAIR_BYTES)
    }

    fn list(&self, offset: usize, width: usize) -> Result<(usize, usize), FilterError> {
        if offset < MIME_CACHE_HEADER_BYTES {
            return Err(FilterError::InvalidMimeCache { offset });
        }
        let count = self.word(offset)?;
        let entries = offset + MIME_CACHE_WORD_BYTES;
        count
            .checked_mul(width)
            .and_then(|length| entries.checked_add(length))
            .filter(|end| *end <= self.bytes.len())
            .ok_or(FilterError::InvalidMimeCache { offset })?;
        Ok((entries, count))
    }

    fn string(&self, offset: usize) -> Result<&'a str, FilterError> {
        let value = self.text(offset)?;
        validate_mime(value)?;
        Ok(value)
    }

    fn text(&self, offset: usize) -> Result<&'a str, FilterError> {
        let invalid = FilterError::InvalidMimeCache { offset };
        let tail = self
            .bytes
            .get(offset..)
            .filter(|_| offset >= MIME_CACHE_HEADER_BYTES)
            .ok_or(invalid.clone())?;
        let end = tail
            .iter()
            .position(|byte| *byte == 0)
            .ok_or(invalid.clone())?;
        std::str::from_utf8(&tail[..end]).map_err(|_| invalid)
    }
}

type FileCallback = dyn for<'a> Fn(&FileFilterInfo<'a>) -> bool;
type RecentCallback = dyn for<'a> Fn(&RecentFilterInfo<'a>) -> bool;

enum RuleValue {
    Pattern(GlobPattern),
    Mime(String),
    DecoderMime(Vec<String>),
    Application(String),
    Group(String),
    Age(i32),
    FileCustom(Box<FileCallback>),
    RecentCustom(Box<RecentCallback>),
}

struct FilterRule {
    needed: u32,
    value: RuleValue,
}

impl FilterRule {
    fn matches_common(
        &self,
        display_name: Option<&str>,
        mime_type: Option<&str>,
        mime: &FilterMimeDatabase,
    ) -> bool {
        match &self.value {
            RuleValue::Pattern(pattern) => display_name.is_some_and(|name| pattern.matches(name)),
            RuleValue::Mime(parent) => {
                mime_type.is_some_and(|value| mime.matches_filter_mime(value, parent))
            }
            RuleValue::DecoderMime(types) => {
                mime_type.is_some_and(|value| types.iter().any(|mime| mime == value))
            }
            _ => false,
        }
    }
}

#[derive(Default)]
struct FilterState {
    revision: u64,
    name: Option<String>,
    rules: Vec<Rc<FilterRule>>,
    needed: u32,
}

// Shared by both filter kinds. Rules are append-only; evaluation clones one rule at a time
// and releases the borrow, so callbacks may add rules that later steps still see, as in GTK.
#[derive(Clone, Default)]
struct FilterCore(Rc<RefCell<FilterState>>);

impl FilterCore {
    fn same(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn revision(&self) -> u64 {
        self.0.borrow().revision
    }

    fn name(&self) -> Option<String> {
        self.0.borrow().name.clone()
    }

    fn set_name(&self, name: Option<&str>) {
        let mut state = self.0.borrow_mut();
        state.name = name.map(str::to_owned);
        state.revision = state.revision.wrapping_add(1);
    }

    fn needed(&self) -> u32 {
        self.0.borrow().needed
    }

    fn add(&self, needed: u32, value: RuleValue) {
        let mut state = self.0.borrow_mut();
        state.needed |= needed;
        state.rules.push(Rc::new(FilterRule { needed, value }));
        state.revision = state.revision.wrapping_add(1);
    }

    fn evaluate(&self, contains: u32, mut matches: impl FnMut(&FilterRule) -> bool) -> bool {
        let mut index = 0;
        loop {
            let Some(rule) = self.0.borrow().rules.get(index).cloned() else {
                return false;
            };
            index += 1;
            if contains & rule.needed == rule.needed && matches(&rule) {
                return true;
            }
        }
    }
}

fn pixbuf_mime_types() -> RuleValue {
    let formats = crate::image::ImageFormat::supported();
    let loadable = formats.iter().filter(|format| format.is_loadable());
    let types = loadable.flat_map(|format| format.mime_types());
    RuleValue::DecoderMime(types.map(|mime| (*mime).to_owned()).collect())
}

fn decoder_types(types: &[&str]) -> Result<RuleValue, FilterError> {
    for mime in types {
        validate_mime(mime)?;
    }
    Ok(RuleValue::DecoderMime(
        types.iter().map(|mime| (*mime).to_owned()).collect(),
    ))
}

#[derive(Clone, Default)]
pub struct FileFilter(FilterCore);

#[derive(Clone, Default)]
pub struct RecentFilter(FilterCore);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileFilterVariantRule {
    pub kind: u32,
    pub value: String,
}

/// Owned counterpart of GTK's (s,a(us)) variant: type 0 is a display-name glob, type 1 a MIME rule.
/// Decoder inventories flatten to MIME rules and custom callbacks are omitted, as in GTK.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileFilterVariant {
    pub name: String,
    pub rules: Vec<FileFilterVariantRule>,
}

impl FileFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn same_filter(&self, other: &Self) -> bool {
        self.0.same(&other.0)
    }

    pub fn revision(&self) -> u64 {
        self.0.revision()
    }

    pub fn get_name(&self) -> Option<String> {
        self.0.name()
    }

    pub fn set_name(&self, name: Option<&str>) {
        self.0.set_name(name);
    }

    pub fn get_needed(&self) -> FileFilterFlags {
        FileFilterFlags(self.0.needed())
    }

    pub fn add_pattern(&self, pattern: &str) {
        let value = RuleValue::Pattern(GlobPattern::new(pattern));
        self.0.add(FileFilterFlags::DISPLAY_NAME.0, value);
    }

    // GTK stores MIME rule text verbatim; alias and subtype resolution happen at evaluation.
    pub fn add_mime_type(&self, mime: &str) {
        let value = RuleValue::Mime(mime.to_owned());
        self.0.add(FileFilterFlags::MIME_TYPE.0, value);
    }

    pub fn add_pixbuf_formats(&self) {
        self.0
            .add(FileFilterFlags::MIME_TYPE.0, pixbuf_mime_types());
    }

    pub fn add_decoder_mime_types(&self, types: &[&str]) -> Result<(), FilterError> {
        let value = decoder_types(types)?;
        self.0.add(FileFilterFlags::MIME_TYPE.0, value);
        Ok(())
    }

    pub fn add_custom<F>(&self, needed: FileFilterFlags, callback: F)
    where
        F: for<'a> Fn(&FileFilterInfo<'a>) -> bool + 'static,
    {
        self.0
            .add(needed.0, RuleValue::FileCustom(Box::new(callback)));
    }

    pub fn filter_with_service(
        &self,
        info: &FileFilterInfo<'_>,
        service: &FilterMimeService,
    ) -> Result<bool, FilterMimeLoadError> {
        Ok(self.filter(info, &service.get_snapshot()?.database))
    }

    pub fn filter(&self, info: &FileFilterInfo<'_>, mime: &FilterMimeDatabase) -> bool {
        self.0
            .evaluate(info.contains().0, |rule| match &rule.value {
                RuleValue::FileCustom(callback) => callback(info),
                _ => rule.matches_common(info.display_name, info.mime_type, mime),
            })
    }

    pub fn to_gvariant(&self) -> Result<FileFilterVariant, FilterError> {
        let state = self.0.0.borrow();
        let name = state.name.clone().ok_or(FilterError::UnnamedVariant)?;
        let rule = |kind: u32, value: &str| FileFilterVariantRule {
            kind,
            value: value.to_owned(),
        };
        let mut rules = Vec::new();
        for entry in &state.rules {
            match &entry.value {
                RuleValue::Pattern(pattern) => rules.push(rule(PATTERN_RULE, &pattern.source)),
                RuleValue::Mime(mime) => rules.push(rule(MIME_RULE, mime)),
                RuleValue::DecoderMime(types) => {
                    rules.extend(types.iter().map(|mime| rule(MIME_RULE, mime)));
                }
                _ => {}
            }
        }
        Ok(FileFilterVariant { name, rules })
    }

    pub fn new_from_gvariant(variant: &FileFilterVariant) -> Self {
        let filter = Self::new();
        filter.set_name(Some(&variant.name));
        for rule in &variant.rules {
            match rule.kind {
                PATTERN_RULE => filter.add_pattern(&rule.value),
                MIME_RULE => filter.add_mime_type(&rule.value),
                _ => {}
            }
        }
        filter
    }
}

impl RecentFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn same_filter(&self, other: &Self) -> bool {
        self.0.same(&other.0)
    }

    pub fn revision(&self) -> u64 {
        self.0.revision()
    }

    pub fn get_name(&self) -> Option<String> {
        self.0.name()
    }

    pub fn set_name(&self, name: Option<&str>) {
        self.0.set_name(name);
    }

    pub fn get_needed(&self) -> RecentFilterFlags {
        RecentFilterFlags(self.0.needed())
    }

    pub fn add_pattern(&self, pattern: &str) {
        let value = RuleValue::Pattern(GlobPattern::new(pattern));
        self.0.add(RecentFilterFlags::DISPLAY_NAME.0, value);
    }

    pub fn add_mime_type(&self, mime: &str) {
        let value = RuleValue::Mime(mime.to_owned());
        self.0.add(RecentFilterFlags::MIME_TYPE.0, value);
    }

    pub fn add_pixbuf_formats(&self) {
        self.0
            .add(RecentFilterFlags::MIME_TYPE.0, pixbuf_mime_types());
    }

    pub fn add_decoder_mime_types(&self, types: &[&str]) -> Result<(), FilterError> {
        let value = decoder_types(types)?;
        self.0.add(RecentFilterFlags::MIME_TYPE.0, value);
        Ok(())
    }

    pub fn add_application(&self, application: &str) {
        let value = RuleValue::Application(application.to_owned());
        self.0.add(RecentFilterFlags::APPLICATION.0, value);
    }

    pub fn add_group(&self, group: &str) {
        let value = RuleValue::Group(group.to_owned());
        self.0.add(RecentFilterFlags::GROUP.0, value);
    }

    pub fn add_age(&self, days: i32) {
        self.0.add(RecentFilterFlags::AGE.0, RuleValue::Age(days));
    }

    pub fn add_custom<F>(&self, needed: RecentFilterFlags, callback: F)
    where
        F: for<'a> Fn(&RecentFilterInfo<'a>) -> bool + 'static,
    {
        self.0
            .add(needed.0, RuleValue::RecentCustom(Box::new(callback)));
    }

    pub fn filter_with_service(
        &self,
        info: &RecentFilterInfo<'_>,
        service: &FilterMimeService,
    ) -> Result<bool, FilterMimeLoadError> {
        Ok(self.filter(info, &service.get_snapshot()?.database))
    }

    pub fn filter(&self, info: &RecentFilterInfo<'_>, mime: &FilterMimeDatabase) -> bool {
        self.0
            .evaluate(info.contains().0, |rule| match &rule.value {
                RuleValue::Application(name) => info
                    .applications
                    .is_some_and(|apps| apps.iter().any(|app| app == name)),
                RuleValue::Group(name) => info
                    .groups
                    .is_some_and(|groups| groups.iter().any(|group| group == name)),
                RuleValue::Age(days) => info.age.is_some_and(|age| age != -1 && age < *days),
                RuleValue::RecentCustom(callback) => callback(info),
                _ => rule.matches_common(info.display_name, info.mime_type, mime),
            })
    }
}

fn validate_mime(mime: &str) -> Result<(), FilterError> {
    let Some((media, subtype)) = mime.split_once('/') else {
        return Err(FilterError::InvalidMime);
    };
    let valid = |value: &str| {
        !value.is_empty()
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"!#$&^_.+-".contains(&byte))
    };
    if !valid(media) || !valid(subtype) {
        return Err(FilterError::InvalidMime);
    }
    Ok(())
}

enum GlobToken {
    Literal(char),
    Any,
    Star,
    Class {
        inverted: bool,
        ranges: Vec<(char, char)>,
    },
    Invalid,
}

// Both GTK filter classes use filename glob rules, including Unicode character
// classes and native separators. No leading-period exclusion is requested.
struct GlobPattern {
    source: String,
    tokens: Vec<GlobToken>,
}

impl GlobPattern {
    fn new(source: &str) -> Self {
        let chars: Vec<char> = source.chars().collect();
        let mut tokens = Vec::new();
        let mut index = 0;
        while index < chars.len() {
            let ch = chars[index];
            index += 1;
            tokens.push(match ch {
                '?' => GlobToken::Any,
                '*' => GlobToken::Star,
                '\\' if cfg!(unix) => match chars.get(index) {
                    Some(ch) => {
                        index += 1;
                        GlobToken::Literal(*ch)
                    }
                    None => GlobToken::Invalid,
                },
                '[' => parse_class(&chars, &mut index),
                ch => GlobToken::Literal(ch),
            });
        }
        Self {
            source: source.to_owned(),
            tokens,
        }
    }

    // Backtracking over star positions; each (token, position) state is explored once.
    fn matches(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut pending = vec![(0usize, 0usize)];
        let mut visited = BTreeSet::new();
        while let Some((mut token, mut position)) = pending.pop() {
            if !visited.insert((token, position)) {
                continue;
            }
            loop {
                let Some(next) = self.tokens.get(token) else {
                    if position == chars.len() {
                        return true;
                    }
                    break;
                };
                let value = chars.get(position).copied();
                match next {
                    GlobToken::Star => {
                        token += 1;
                        while let Some(GlobToken::Any | GlobToken::Star) = self.tokens.get(token) {
                            if matches!(self.tokens[token], GlobToken::Any) {
                                if chars
                                    .get(position)
                                    .is_none_or(|ch| *ch == FILTER_DIR_SEPARATOR)
                                {
                                    break;
                                }
                                position += 1;
                            }
                            token += 1;
                        }
                        if matches!(
                            self.tokens.get(token),
                            Some(GlobToken::Any | GlobToken::Star)
                        ) {
                            break;
                        }
                        if token == self.tokens.len() {
                            if !chars[position..].contains(&FILTER_DIR_SEPARATOR) {
                                return true;
                            }
                            break;
                        }
                        pending.extend((position..chars.len()).rev().map(|at| (token, at)));
                        break;
                    }
                    GlobToken::Any if value.is_some_and(|ch| ch != FILTER_DIR_SEPARATOR) => {}
                    GlobToken::Literal(expected)
                        if value.is_some_and(|ch| fold_char(ch) == fold_char(*expected)) => {}
                    GlobToken::Class { inverted, ranges }
                        if value.is_some_and(|ch| {
                            ch != FILTER_DIR_SEPARATOR
                                && (ranges.iter().any(|(first, last)| {
                                    let ch = fold_char(ch);
                                    ch >= fold_char(*first) && ch <= fold_char(*last)
                                }) != *inverted)
                        }) => {}
                    _ => break,
                }
                token += 1;
                position += 1;
            }
        }
        false
    }
}

fn fold_char(value: char) -> char {
    if cfg!(windows) {
        crate::unicode_normalization::simple_letter_lowercase(value)
    } else {
        value
    }
}

fn class_char(chars: &[char], index: &mut usize) -> Option<(char, bool)> {
    let ch = *chars.get(*index)?;
    *index += 1;
    if ch == '\\' && cfg!(unix) {
        let next = *chars.get(*index)?;
        *index += 1;
        Some((next, true))
    } else {
        Some((ch, false))
    }
}

fn parse_class(chars: &[char], index: &mut usize) -> GlobToken {
    let inverted = chars.get(*index).is_some_and(|ch| matches!(ch, '!' | '^'));
    *index += usize::from(inverted);
    let mut ranges = Vec::new();
    let Some((mut first, _)) = class_char(chars, index) else {
        return GlobToken::Invalid;
    };
    loop {
        let Some((mut next, mut escaped)) = class_char(chars, index) else {
            return GlobToken::Invalid;
        };
        let mut last = first;
        if next == '-' && !escaped && chars.get(*index) != Some(&']') {
            let Some((end, end_escaped)) = class_char(chars, index) else {
                return GlobToken::Invalid;
            };
            last = end;
            let Some(value) = chars.get(*index).copied() else {
                return GlobToken::Invalid;
            };
            *index += 1;
            next = value;
            escaped = end_escaped;
        }
        ranges.push((first, last));
        if next == ']' && !escaped {
            return GlobToken::Class { inverted, ranges };
        }
        first = next;
    }
}
