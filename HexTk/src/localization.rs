//! Module: hex_toolkit.localization
//! Purpose: Own runtime locale metadata, message-language priorities and GNU catalogs.
//! Created: 2026-10-28
//! Architecture: Explicit contexts replace process-global gettext; catalog bytes are immutable.
//! A private boundary reads runtime locale/codepage metadata (no GLib or libintl); shared
//! language authorities load alias files once. Filename, printing and collation policies copy
//! POSIX locale text without installing a locale. Unsupported encodings stay visible errors.
//! Provenance: GNU gettext MO format; GLib2.84 language/gettext contracts.
//! Provenance: GLib2.82.5 gunicollate.c, LGPL-2.1-or-later.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard};

pub const GTK_COMPAT_TRANSLATION_DOMAIN: &str = "gtk30";
const DEFAULT_DIRECTION_MESSAGE: &str = "default:LTR";
const RTL_DIRECTION_MESSAGE: &str = "default:RTL";
const LOCALE_ALIAS_FILE: &str = "/usr/share/locale/locale.alias";
#[cfg(not(windows))]
const CHARSET_ALIAS_FILE: &str = "/usr/lib/charset.alias";
const CHARSET_ALIAS_TOKEN_BYTES: usize = 50;
const LOCALE_ALIAS_CHUNK: usize = 255;
const LOCALE_ALIAS_TRANSITIONS: usize = 31;
const LOCALE_CODESET: u8 = 1 << 0;
const LOCALE_TERRITORY: u8 = 1 << 1;
const LOCALE_MODIFIER: u8 = 1 << 2;
const LANGUAGE_ENVIRONMENT: [&str; 4] = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"];
const MESSAGE_LOCALE_ENVIRONMENT: [&str; 3] = ["LC_ALL", "LC_MESSAGES", "LANG"];
const DEFAULT_DOMAIN: &str = "messages";
const DEFAULT_LOCALE_DIRECTORY: &str = "/usr/share/locale";
const MESSAGE_CATEGORY_DIRECTORY: &str = "LC_MESSAGES";
const MO_SUFFIX: &str = ".mo";
const MO_MAGIC: u32 = 0x9504_12de;
const MO_HEADER_WORDS: usize = 7;
const MO_WORD_BYTES: usize = std::mem::size_of::<u32>();
const MO_DESCRIPTOR_BYTES: usize = 2 * MO_WORD_BYTES;
const MO_REVISION_WORD: usize = 1;
const MO_COUNT_WORD: usize = 2;
const MO_ORIGINALS_WORD: usize = 3;
const MO_TRANSLATIONS_WORD: usize = 4;
const MO_HASH_SIZE_WORD: usize = 5;
const MO_HASH_OFFSET_WORD: usize = 6;
const MO_MIN_HASH_SIZE: usize = 3;
const MO_SYSTEM_SEGMENT_COUNT_WORD: usize = 7;
const MO_SYSTEM_SEGMENTS_WORD: usize = 8;
const MO_SYSTEM_STRING_COUNT_WORD: usize = 9;
const MO_SYSTEM_ORIGINALS_WORD: usize = 10;
const MO_SYSTEM_TRANSLATIONS_WORD: usize = 11;
const MO_EXTENDED_HEADER_WORDS: usize = 12;
const MO_SYSTEM_SEGMENTS_END: usize = u32::MAX as usize;
const MO_MAJOR_SHIFT: u32 = 16;
const MESSAGE_CONTEXT_SEPARATOR: char = '\u{4}';
#[cfg(all(
    target_os = "linux",
    target_arch = "x86_64",
    target_pointer_width = "64"
))]
const LINUX_READ_NONBLOCK: i32 = 0o4000;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LocaleError {
    /// Converted text exceeded the caller's output limit.
    StringLimit,
    EmbeddedNul,
    InvalidEncoding,
    LocaleUnavailable,
    InvalidCatalog,
    UnsupportedRevision(u32),
    UnsupportedCharset(String),
    Conversion {
        errno: Option<i32>,
        input_read: usize,
        output_written: usize,
    },
    UnsafeComponent,
    NotRegularFile,
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
}

impl std::fmt::Display for LocaleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "localization: {self:?}")
    }
}

impl std::error::Error for LocaleError {}

impl From<std::io::Error> for LocaleError {
    fn from(error: std::io::Error) -> Self {
        Self::Io {
            kind: error.kind(),
            message: error.to_string(),
        }
    }
}

// Charset aliases are ordered, case-sensitive, single-hop pairs; a wildcard wins at its position.
// The scanner keeps libcharset's 50-byte token splitting, cross-line pairs and comments.
#[derive(Clone, Debug, Default)]
pub struct CharsetAliases(Vec<(String, String)>);

impl CharsetAliases {
    pub fn from_bytes(input: &[u8]) -> Result<Self, LocaleError> {
        let prefix = |value: &[u8]| -> Result<String, LocaleError> {
            let end = value
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(value.len());
            std::str::from_utf8(&value[..end])
                .map(str::to_owned)
                .map_err(|_| LocaleError::InvalidEncoding)
        };
        let mut cursor = 0;
        let mut aliases = Vec::new();
        while let Some(&byte) = input.get(cursor) {
            if matches!(byte, b'\n' | b' ' | b'\t') {
                cursor += 1;
                continue;
            }
            if byte == b'#' {
                cursor += input[cursor..]
                    .iter()
                    .position(|byte| *byte == b'\n')
                    .unwrap_or(input.len() - cursor);
                continue;
            }
            let Some(alias) = charset_alias_token(input, &mut cursor) else {
                break;
            };
            let Some(canonical) = charset_alias_token(input, &mut cursor) else {
                break;
            };
            let alias = prefix(alias)?;
            if alias.is_empty() {
                break;
            }
            aliases.push((alias, prefix(canonical)?));
        }
        Ok(Self(aliases))
    }

    fn canonical<'a>(&'a self, raw: &'a str) -> &'a str {
        let resolved = self
            .0
            .iter()
            .find(|(name, _)| name == raw || name == "*")
            .map_or(raw, |(_, canonical)| canonical.as_str());
        if resolved.is_empty() {
            "ASCII"
        } else {
            resolved
        }
    }

    #[cfg(windows)]
    fn windows() -> Self {
        const ALIASES: [(&str, &str); 23] = [
            ("CP936", "GBK"),
            ("CP1361", "JOHAB"),
            ("CP20127", "ASCII"),
            ("CP20866", "KOI8-R"),
            ("CP20936", "GB2312"),
            ("CP21866", "KOI8-RU"),
            ("CP28591", "ISO-8859-1"),
            ("CP28592", "ISO-8859-2"),
            ("CP28593", "ISO-8859-3"),
            ("CP28594", "ISO-8859-4"),
            ("CP28595", "ISO-8859-5"),
            ("CP28596", "ISO-8859-6"),
            ("CP28597", "ISO-8859-7"),
            ("CP28598", "ISO-8859-8"),
            ("CP28599", "ISO-8859-9"),
            ("CP28605", "ISO-8859-15"),
            ("CP38598", "ISO-8859-8"),
            ("CP51932", "EUC-JP"),
            ("CP51936", "GB2312"),
            ("CP51949", "EUC-KR"),
            ("CP51950", "EUC-TW"),
            ("CP54936", "GB18030"),
            ("CP65001", "UTF-8"),
        ];
        Self(
            ALIASES
                .into_iter()
                .map(|(a, b)| (a.to_owned(), b.to_owned()))
                .collect(),
        )
    }
}

fn charset_alias_token<'a>(input: &'a [u8], cursor: &mut usize) -> Option<&'a [u8]> {
    let space = |byte: &u8| matches!(*byte, b' ' | b'\t'..=b'\r');
    while input.get(*cursor).is_some_and(space) {
        *cursor += 1;
    }
    let start = *cursor;
    while *cursor - start < CHARSET_ALIAS_TOKEN_BYTES
        && input.get(*cursor).is_some_and(|byte| !space(byte))
    {
        *cursor += 1;
    }
    (start != *cursor).then_some(&input[start..*cursor])
}

/// The runtime codeset as reported by the host (raw) and after alias/CHARSET resolution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RuntimeCharsetSnapshot {
    pub raw: String,
    pub charset: String,
    pub is_utf8: bool,
}

#[derive(Clone, Debug)]
enum CharsetAliasSource {
    File(PathBuf),
    #[cfg(windows)]
    Windows,
}

#[derive(Debug)]
struct RuntimeCharsetState {
    source: Option<CharsetAliasSource>,
    aliases: Option<Arc<CharsetAliases>>,
}

/// Shared charset authority; clones share one lazily loaded alias table. Construction does no
/// I/O and every query reads the calling thread's current runtime codeset.
#[derive(Clone, Debug)]
pub struct RuntimeCharset(Arc<Mutex<RuntimeCharsetState>>);

impl Default for RuntimeCharset {
    fn default() -> Self {
        #[cfg(windows)]
        let source = CharsetAliasSource::Windows;
        #[cfg(not(windows))]
        let source = CharsetAliasSource::File(PathBuf::from(CHARSET_ALIAS_FILE));
        Self::from_state(Some(source), None)
    }
}

impl RuntimeCharset {
    fn from_state(source: Option<CharsetAliasSource>, aliases: Option<CharsetAliases>) -> Self {
        let aliases = aliases.map(Arc::new);
        Self(Arc::new(Mutex::new(RuntimeCharsetState {
            source,
            aliases,
        })))
    }

    pub fn with_alias_file(path: impl Into<PathBuf>) -> Self {
        Self::from_state(Some(CharsetAliasSource::File(path.into())), None)
    }

    pub fn with_aliases(aliases: CharsetAliases) -> Self {
        Self::from_state(None, Some(aliases))
    }

    pub(crate) fn shares_authority(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    fn state(&self) -> MutexGuard<'_, RuntimeCharsetState> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn aliases(&self) -> Result<Arc<CharsetAliases>, LocaleError> {
        let mut state = self.state();
        if let Some(aliases) = &state.aliases {
            return Ok(aliases.clone());
        }
        let aliases = match state.source.clone().ok_or(LocaleError::LocaleUnavailable)? {
            CharsetAliasSource::File(path) => match read_regular_file(&path) {
                Ok(bytes) => CharsetAliases::from_bytes(&bytes)?,
                Err(LocaleError::Io { .. } | LocaleError::NotRegularFile) => {
                    CharsetAliases::default()
                }
                Err(error) => return Err(error),
            },
            #[cfg(windows)]
            CharsetAliasSource::Windows => CharsetAliases::windows(),
        };
        let aliases = Arc::new(aliases);
        state.aliases = Some(aliases.clone());
        Ok(aliases)
    }

    /// A nonempty CHARSET environment value overrides the aliased runtime codeset.
    pub fn current(&self) -> Result<RuntimeCharsetSnapshot, LocaleError> {
        let raw = native_charset::raw()?;
        let charset = match first_environment(&["CHARSET"])? {
            Some(name) => name,
            None => self.aliases()?.canonical(&raw).to_owned(),
        };
        Ok(RuntimeCharsetSnapshot {
            raw,
            is_utf8: charset.contains("UTF-8"),
            charset,
        })
    }

    /// Filename policy for the current locale; Windows filenames always use UTF-8.
    pub fn filename_charsets(&self) -> Result<FilenameCharsets, LocaleError> {
        #[cfg(windows)]
        {
            Ok(FilenameCharsets::utf8())
        }
        #[cfg(not(windows))]
        {
            FilenameCharsets::from_charset_environment(&self.current()?)
        }
    }
}

/// GTK's locale direction is the translation of "default:LTR", not a language-code heuristic;
/// anything other than "default:RTL" yields LeftToRight.
pub fn get_locale_direction(
    translations: &TranslationContext,
) -> Result<crate::text_attributes::TextDirection, LocaleError> {
    use crate::text_attributes::TextDirection;
    let translated = translations.translate(
        Some(GTK_COMPAT_TRANSLATION_DOMAIN),
        DEFAULT_DIRECTION_MESSAGE,
    )?;
    Ok(if translated == RTL_DIRECTION_MESSAGE {
        TextDirection::RightToLeft
    } else {
        TextDirection::LeftToRight
    })
}

fn ascii_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// Ordered locale names with GLib variant expansion and a final "C"; raw native bytes are kept
/// and the UTF8 projection skips non-UTF8 names. Printing matches raw names ASCII-insensitively.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MessageLanguages {
    names: Vec<String>,
    raw_names: Vec<Vec<u8>>,
}

impl MessageLanguages {
    pub fn from_resolved(names: &[&str]) -> Result<Self, LocaleError> {
        let mut result = Self::empty();
        for name in names {
            if name.contains('\0') {
                return Err(LocaleError::EmbeddedNul);
            }
            result.push(name.as_bytes().to_vec());
        }
        Ok(result)
    }

    pub fn from_environment() -> Result<Self, LocaleError> {
        RuntimeLanguages::default().current()
    }

    /// Resolve a colon-separated LANGUAGE value, following at most 31 alias hops per entry.
    pub fn from_language_bytes(
        requested: &[u8],
        aliases: &LocaleAliases,
    ) -> Result<Self, LocaleError> {
        if requested.contains(&0) {
            return Err(LocaleError::EmbeddedNul);
        }
        let mut result = Self::empty();
        if !requested.is_empty() {
            for token in requested.split(|byte| *byte == b':') {
                let mut locale = token;
                for _ in 0..LOCALE_ALIAS_TRANSITIONS {
                    match aliases
                        .0
                        .get(locale)
                        .filter(|next| next.as_slice() != locale)
                    {
                        Some(next) => locale = next,
                        None => break,
                    }
                }
                result.append_variants(locale);
            }
        }
        result.push(b"C".to_vec());
        Ok(result)
    }

    fn empty() -> Self {
        Self {
            names: Vec::new(),
            raw_names: Vec::new(),
        }
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn includes(&self, locale: &str) -> bool {
        self.raw_names
            .iter()
            .any(|name| name.eq_ignore_ascii_case(locale.as_bytes()))
    }

    fn push(&mut self, name: Vec<u8>) {
        if let Ok(text) = std::str::from_utf8(&name) {
            self.names.push(text.to_owned());
        }
        self.raw_names.push(name);
    }

    /// Append language[_territory][.codeset][@modifier] variants, most specific first.
    fn append_variants(&mut self, locale: &[u8]) {
        let find = |from: usize, byte: u8| {
            locale[from..]
                .iter()
                .position(|b| *b == byte)
                .map(|offset| from + offset)
        };
        let underscore = find(0, b'_');
        let dot = find(underscore.unwrap_or(0), b'.');
        let at = find(dot.or(underscore).unwrap_or(0), b'@');
        let at_end = at.unwrap_or(locale.len());
        let dot_end = dot.filter(|dot| *dot < at_end).unwrap_or(at_end);
        let language_end = underscore
            .filter(|underscore| *underscore < dot_end)
            .unwrap_or(dot_end);
        let mut mask = 0;
        if at.is_some() {
            mask |= LOCALE_MODIFIER;
        }
        if dot_end < at_end {
            mask |= LOCALE_CODESET;
        }
        if language_end < dot_end {
            mask |= LOCALE_TERRITORY;
        }
        for bits in (0..=mask).rev().filter(|bits| bits & !mask == 0) {
            let mut variant = locale[..language_end].to_vec();
            if bits & LOCALE_TERRITORY != 0 {
                variant.extend_from_slice(&locale[language_end..dot_end]);
            }
            if bits & LOCALE_CODESET != 0 {
                variant.extend_from_slice(&locale[dot_end..at_end]);
            }
            if bits & LOCALE_MODIFIER != 0 {
                variant.extend_from_slice(&locale[at_end..]);
            }
            self.push(variant);
        }
    }
}

// Alias files use 255-byte fgets payloads, including physical newlines. NUL ends
// a chunk's visible pair; arbitrary native bytes and first-definition wins survive.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LocaleAliases(BTreeMap<Vec<u8>, Vec<u8>>);

impl LocaleAliases {
    pub fn from_bytes(input: &[u8]) -> Self {
        let trim = |chunk: &[u8]| -> Vec<u8> {
            let start = chunk
                .iter()
                .position(|byte| !ascii_space(*byte))
                .unwrap_or(chunk.len());
            let end = chunk
                .iter()
                .rposition(|byte| !ascii_space(*byte))
                .map_or(start, |i| i + 1);
            chunk[start..end].to_vec()
        };
        let mut aliases = BTreeMap::new();
        for physical in input.split_inclusive(|byte| *byte == b'\n') {
            for chunk in physical.chunks(LOCALE_ALIAS_CHUNK) {
                let chunk = chunk.split(|byte| *byte == 0).next().unwrap_or(&[]);
                let chunk = trim(chunk);
                if chunk.is_empty() || chunk.starts_with(b"#") {
                    continue;
                }
                let Some(split) = chunk
                    .iter()
                    .position(|byte| matches!(*byte, b' ' | b'\t' | b':'))
                else {
                    continue;
                };
                let key = &chunk[..split];
                let value = chunk[split + 1..]
                    .split(|byte| matches!(*byte, b' ' | b'\t'))
                    .find(|part| !part.is_empty())
                    .unwrap_or(&[]);
                if !value.is_empty() && !aliases.contains_key(key) {
                    aliases.insert(key.to_vec(), value.to_vec());
                }
            }
        }
        Self(aliases)
    }

    /// glibc _nl_expand_alias: the value of a case-insensitively matching alias name.
    pub(crate) fn expand(&self, name: &[u8]) -> Option<&[u8]> {
        self.0
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_slice())
    }
}

#[derive(Debug)]
struct RuntimeLanguagesState {
    alias_file: Option<PathBuf>,
    aliases: Option<Arc<LocaleAliases>>,
}

/// Shared language authority; clones share one lazily loaded alias table and construction does
/// no I/O. Alias-file edits after the first load are not observed.
#[derive(Clone, Debug)]
pub struct RuntimeLanguages(Arc<Mutex<RuntimeLanguagesState>>);

impl Default for RuntimeLanguages {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(RuntimeLanguagesState {
            alias_file: cfg!(unix).then(|| PathBuf::from(LOCALE_ALIAS_FILE)),
            aliases: (!cfg!(unix)).then(|| Arc::new(LocaleAliases::default())),
        })))
    }
}

impl RuntimeLanguages {
    pub fn with_alias_file(path: impl Into<PathBuf>) -> Self {
        Self(Arc::new(Mutex::new(RuntimeLanguagesState {
            alias_file: Some(path.into()),
            aliases: None,
        })))
    }

    pub fn with_aliases(aliases: LocaleAliases) -> Self {
        Self(Arc::new(Mutex::new(RuntimeLanguagesState {
            alias_file: None,
            aliases: Some(Arc::new(aliases)),
        })))
    }

    /// Resolve LANGUAGE, LC_ALL, LC_MESSAGES or LANG (Windows: the thread locale; else "C").
    pub fn current(&self) -> Result<MessageLanguages, LocaleError> {
        let requested = match first_environment_bytes(&LANGUAGE_ENVIRONMENT) {
            Some(requested) => requested,
            #[cfg(windows)]
            None => native_charset::language()?.into_bytes(),
            #[cfg(not(windows))]
            None => b"C".to_vec(),
        };
        self.resolve(&requested)
    }

    pub fn resolve(&self, requested: &[u8]) -> Result<MessageLanguages, LocaleError> {
        if requested.is_empty() {
            return MessageLanguages::from_language_bytes(requested, &LocaleAliases::default());
        }
        let aliases = {
            let mut state = self
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &state.aliases {
                Some(aliases) => aliases.clone(),
                None => {
                    let path = state
                        .alias_file
                        .as_ref()
                        .ok_or(LocaleError::LocaleUnavailable)?;
                    let aliases = match read_regular_file(path) {
                        Ok(input) => LocaleAliases::from_bytes(&input),
                        Err(LocaleError::Io { .. } | LocaleError::NotRegularFile) => {
                            LocaleAliases::default()
                        }
                        Err(error) => return Err(error),
                    };
                    let aliases = Arc::new(aliases);
                    state.aliases = Some(aliases.clone());
                    aliases
                }
            }
        };
        MessageLanguages::from_language_bytes(requested, &aliases)
    }
}

fn first_environment_bytes(names: &[&str]) -> Option<Vec<u8>> {
    names
        .iter()
        .filter_map(std::env::var_os)
        .find(|value| !value.is_empty())
        .map(|value| value.as_encoded_bytes().to_vec())
}

/// Whether the environment locale (LC_ALL, LC_CTYPE, then LANG, as setlocale would pick it)
/// names a UTF-8 codeset; C, POSIX and unset locales do not.
pub(crate) fn environment_locale_is_utf8() -> bool {
    let Ok(Some(locale)) = first_environment(&LOCALE_CTYPE_ENVIRONMENT) else {
        return false;
    };
    let codeset = locale.split_once('.').map_or("", |(_, rest)| rest);
    let codeset = codeset.split('@').next().unwrap_or_default();
    codeset.eq_ignore_ascii_case(UTF8_CODESET) || codeset.eq_ignore_ascii_case(UTF8_CODESET_ALIAS)
}

/// The environment variables that choose LC_CTYPE, in setlocale's order.
const LOCALE_CTYPE_ENVIRONMENT: [&str; 3] = ["LC_ALL", "LC_CTYPE", "LANG"];
const UTF8_CODESET: &str = "UTF-8";
const UTF8_CODESET_ALIAS: &str = "UTF8";

fn first_environment(names: &[&str]) -> Result<Option<String>, LocaleError> {
    for name in names {
        match std::env::var(name) {
            Ok(value) if !value.is_empty() => return Ok(Some(value)),
            Err(std::env::VarError::NotUnicode(_)) => return Err(LocaleError::InvalidEncoding),
            _ => {}
        }
    }
    Ok(None)
}

// GNU dimensions follow the calling thread's locale; the fallback name uses LC_PAPER on GNU,
// LC_MESSAGES on musl/BSD/Apple, or Windows policy. Other Unix name APIs remain unavailable.
pub fn runtime_paper_dimensions() -> Result<Option<(u32, u32)>, LocaleError> {
    #[cfg(all(unix, target_env = "gnu", any(target_os = "linux", target_os = "hurd")))]
    {
        native_charset::paper_dimensions().map(Some)
    }
    #[cfg(not(all(unix, target_env = "gnu", any(target_os = "linux", target_os = "hurd"))))]
    {
        Ok(None)
    }
}

pub fn runtime_paper_locale() -> Result<String, LocaleError> {
    #[cfg(windows)]
    {
        match first_environment(&MESSAGE_LOCALE_ENVIRONMENT)? {
            Some(locale) => Ok(locale),
            None => native_charset::language(),
        }
    }
    #[cfg(unix)]
    {
        native_charset::paper_locale()
    }
    #[cfg(not(any(windows, unix)))]
    {
        Err(LocaleError::LocaleUnavailable)
    }
}

/// Copy the first numeric decimal scalar without changing a process/thread locale.
/// Android follows Pango's literal dot policy; unavailable target services refuse.
pub fn runtime_decimal_point() -> Result<char, LocaleError> {
    native_charset::decimal_point()
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocaleCollationError {
    UnsupportedPlatform,
    LocaleUnavailable,
    InvalidText,
}

impl std::fmt::Display for LocaleCollationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "locale collation: {self:?}")
    }
}

impl std::error::Error for LocaleCollationError {}

// One sort run keeps a private, thread-bound copy of the thread's locale; NFKC is Rust-owned and
// the runtime gives weights. No locale is installed or changed and no process-global cache exists.
pub(crate) struct RuntimeCollation {
    native: native_charset::Collator,
}

impl RuntimeCollation {
    pub(crate) fn capture() -> Result<Self, LocaleCollationError> {
        Ok(Self {
            native: native_charset::Collator::capture()?,
        })
    }

    /// Embedded NUL is rejected because the runtime compares terminated strings.
    pub(crate) fn compare(
        &self,
        left: &str,
        right: &str,
    ) -> Result<std::cmp::Ordering, LocaleCollationError> {
        use crate::unicode_normalization::{NormalizationForm, normalize};
        if left.contains('\0') || right.contains('\0') {
            return Err(LocaleCollationError::InvalidText);
        }
        let nfkc = |text| normalize(text, NormalizationForm::Nfkc);
        self.native.compare(&nfkc(left), &nfkc(right))
    }
}

/// Read a regular file; on Linux the open does not block on FIFOs or devices.
fn read_regular_file(path: &Path) -> Result<Vec<u8>, LocaleError> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(all(
        target_os = "linux",
        target_arch = "x86_64",
        target_pointer_width = "64"
    ))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(LINUX_READ_NONBLOCK);
    }
    let mut file: File = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(LocaleError::NotRegularFile);
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[derive(Clone, Copy)]
enum TextEncoding {
    Utf8,
    Ascii,
    Latin1,
    Windows1252,
}

impl TextEncoding {
    fn from_header(header: &[u8]) -> Result<Self, LocaleError> {
        let header = String::from_utf8_lossy(header).to_ascii_lowercase();
        let Some(start) = header.find("charset=") else {
            return Ok(Self::Ascii);
        };
        let name = header[start + "charset=".len()..]
            .trim_start()
            .trim_start_matches(['\'', '"'])
            .split(|character: char| {
                character.is_ascii_whitespace() || matches!(character, ';' | '\'' | '"')
            })
            .next()
            .unwrap_or("");
        Self::from_name(name)
    }

    fn from_name(name: &str) -> Result<Self, LocaleError> {
        match name.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Ok(Self::Utf8),
            "ascii" | "us-ascii" | "ansi_x3.4-1968" => Ok(Self::Ascii),
            "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" => Ok(Self::Latin1),
            "windows-1252" | "cp1252" => Ok(Self::Windows1252),
            _ => Err(LocaleError::UnsupportedCharset(name.to_owned())),
        }
    }

    // Like iconv, the first unrepresentable character fails with the bytes read before it.
    #[cfg(not(unix))]
    fn encode(self, text: &str) -> Result<Vec<u8>, LocaleError> {
        let mut output = Vec::with_capacity(text.len());
        for (offset, character) in text.char_indices() {
            let byte = match self {
                Self::Utf8 => {
                    output.extend_from_slice(character.encode_utf8(&mut [0; 4]).as_bytes());
                    continue;
                }
                Self::Ascii => u8::try_from(character).ok().filter(u8::is_ascii),
                Self::Latin1 => u8::try_from(character).ok(),
                Self::Windows1252 => (0..=u8::MAX).find(|byte| {
                    self.decode(&[*byte])
                        .is_ok_and(|decoded| decoded.chars().eq([character]))
                }),
            };
            let Some(byte) = byte else {
                return Err(LocaleError::Conversion {
                    errno: None,
                    input_read: offset,
                    output_written: output.len(),
                });
            };
            output.push(byte);
        }
        Ok(output)
    }

    fn decode(self, bytes: &[u8]) -> Result<String, LocaleError> {
        const WINDOWS_1252_CONTROLS: [u32; 32] = [
            0x20ac, 0x81, 0x201a, 0x192, 0x201e, 0x2026, 0x2020, 0x2021, 0x2c6, 0x2030, 0x160,
            0x2039, 0x152, 0x8d, 0x17d, 0x8f, 0x90, 0x2018, 0x2019, 0x201c, 0x201d, 0x2022, 0x2013,
            0x2014, 0x2dc, 0x2122, 0x161, 0x203a, 0x153, 0x9d, 0x17e, 0x178,
        ];
        match self {
            Self::Utf8 => std::str::from_utf8(bytes)
                .map(str::to_owned)
                .map_err(|_| LocaleError::InvalidEncoding),
            Self::Ascii if !bytes.is_ascii() => Err(LocaleError::InvalidEncoding),
            Self::Ascii | Self::Latin1 => Ok(bytes.iter().map(|byte| char::from(*byte)).collect()),
            Self::Windows1252 => Ok(bytes
                .iter()
                .map(|byte| match byte {
                    0x80..=0x9f => char::from_u32(WINDOWS_1252_CONTROLS[usize::from(byte - 0x80)])
                        .expect("Windows-1252 table holds scalars"),
                    _ => char::from(*byte),
                })
                .collect()),
        }
    }
}

/// Filename conversion policy captured independent of later locale changes;
/// strict uses the primary charset. Display tries each charset, then replaces invalid UTF-8.
#[derive(Clone, Debug)]
pub struct FilenameCharsets {
    names: Vec<String>,
    is_utf8: bool,
}

impl FilenameCharsets {
    pub fn utf8() -> Self {
        Self {
            names: vec!["UTF-8".to_owned()],
            is_utf8: true,
        }
    }

    /// The first name is the primary charset; an empty list means UTF-8.
    pub fn from_names(names: &[&str]) -> Self {
        let Some(first) = names.first() else {
            return Self::utf8();
        };
        Self {
            names: names.iter().map(|name| (*name).to_owned()).collect(),
            is_utf8: *first == "UTF-8",
        }
    }

    // GLib order: G_FILENAME_ENCODING (with @locale), then G_BROKEN_FILENAMES, then the locale.
    #[cfg(not(windows))]
    fn from_charset_environment(current: &RuntimeCharsetSnapshot) -> Result<Self, LocaleError> {
        let encoding = std::env::var_os("G_FILENAME_ENCODING")
            .map(|value| {
                value
                    .into_string()
                    .map_err(|_| LocaleError::InvalidEncoding)
            })
            .transpose()?;
        if let Some(encoding) = encoding.filter(|value| !value.is_empty()) {
            let names: Vec<_> = encoding
                .split(',')
                .map(|name| {
                    if name == "@locale" {
                        current.charset.as_str()
                    } else {
                        name
                    }
                })
                .collect();
            Ok(Self::from_names(&names))
        } else if std::env::var_os("G_BROKEN_FILENAMES").is_some() {
            Ok(Self {
                names: vec![current.charset.clone()],
                is_utf8: current.is_utf8,
            })
        } else if current.is_utf8 {
            Ok(Self::utf8())
        } else {
            Ok(Self::from_names(&["UTF-8", &current.charset]))
        }
    }

    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn is_utf8(&self) -> bool {
        self.is_utf8
    }

    pub fn to_utf8(&self, filename: &[u8]) -> Result<String, LocaleError> {
        if filename.contains(&0) {
            return Err(LocaleError::EmbeddedNul);
        }
        let converted = if self.is_utf8 {
            TextEncoding::Utf8.decode(filename)
        } else {
            decode_filename_charset(&self.names[0], filename)
        }?;
        if converted.contains('\0') {
            return Err(LocaleError::EmbeddedNul);
        }
        Ok(converted)
    }

    /// Like GLib, each byte that is not valid UTF-8 becomes one replacement character.
    pub fn display_name(&self, filename: &[u8]) -> Result<String, LocaleError> {
        if filename.contains(&0) {
            return Err(LocaleError::EmbeddedNul);
        }
        if self.is_utf8 {
            if let Ok(name) = std::str::from_utf8(filename) {
                return Ok(name.to_owned());
            }
        }
        for name in self.names.iter().skip(usize::from(self.is_utf8)) {
            if let Ok(mut name) = decode_filename_charset(name, filename) {
                // Native display names are C strings; strict filename conversion
                // rejects this case instead of silently accepting the prefix.
                if let Some(end) = name.find('\0') {
                    name.truncate(end);
                }
                return Ok(name);
            }
        }
        let mut name = String::with_capacity(filename.len());
        let mut remaining = filename;
        while !remaining.is_empty() {
            match std::str::from_utf8(remaining) {
                Ok(valid) => {
                    name.push_str(valid);
                    break;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    name.push_str(std::str::from_utf8(&remaining[..valid]).expect("UTF-8 prefix"));
                    name.push(char::REPLACEMENT_CHARACTER);
                    remaining = &remaining[valid + 1..];
                }
            }
        }
        Ok(name)
    }
}

fn decode_filename_charset(name: &str, bytes: &[u8]) -> Result<String, LocaleError> {
    decode_runtime_text(name, bytes, usize::MAX)
}

/// Host-runtime conversion for declared text encodings; output above output_limit bytes fails
/// with StringLimit. Embedded NUL is protocol data here; filename policy checks it separately.
pub(crate) fn decode_runtime_text(
    name: &str,
    bytes: &[u8],
    output_limit: usize,
) -> Result<String, LocaleError> {
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "iso10646-1"
    ) {
        let value = std::str::from_utf8(bytes).map_err(|_| LocaleError::InvalidEncoding)?;
        if value.len() > output_limit {
            return Err(LocaleError::StringLimit);
        }
        return Ok(value.to_owned());
    }
    #[cfg(unix)]
    {
        native_charset::convert_utf8(name, bytes, output_limit)
    }
    #[cfg(not(unix))]
    {
        let value = TextEncoding::from_name(name)?.decode(bytes)?;
        if value.len() > output_limit {
            return Err(LocaleError::StringLimit);
        }
        Ok(value)
    }
}

/// g_convert_with_fallback with NULL fallback: unrepresentable characters become backslash-u
/// (4 hex) or backslash-U (8 hex) escapes in the charset; other failures stay errors.
pub(crate) fn encode_runtime_text_with_fallback(
    name: &str,
    text: &str,
    output_limit: usize,
) -> Result<Vec<u8>, LocaleError> {
    if matches!(
        name.to_ascii_lowercase().as_str(),
        "utf-8" | "utf8" | "iso10646-1"
    ) {
        if text.len() > output_limit {
            return Err(LocaleError::StringLimit);
        }
        return Ok(text.as_bytes().to_vec());
    }
    let mut output = Vec::new();
    let mut remaining = text;
    while !remaining.is_empty() {
        let limit = output_limit.saturating_sub(output.len());
        match encode_runtime_text(name, remaining, limit) {
            Ok(encoded) => {
                output.extend(encoded);
                break;
            }
            Err(LocaleError::Conversion { input_read, .. })
                if input_read < remaining.len() && remaining.is_char_boundary(input_read) =>
            {
                let (convertible, rest) = remaining.split_at(input_read);
                let character = rest.chars().next().ok_or(LocaleError::InvalidEncoding)?;
                output.extend(encode_runtime_text(name, convertible, limit)?);
                let escape = if u32::from(character) <= u32::from(u16::MAX) {
                    format!("\\u{:04x}", u32::from(character))
                } else {
                    format!("\\U{:08x}", u32::from(character))
                };
                let limit = output_limit.saturating_sub(output.len());
                output.extend(encode_runtime_text(name, &escape, limit)?);
                remaining = &rest[character.len_utf8()..];
            }
            Err(error) => return Err(error),
        }
    }
    Ok(output)
}

pub(crate) fn encode_runtime_text(
    name: &str,
    text: &str,
    output_limit: usize,
) -> Result<Vec<u8>, LocaleError> {
    #[cfg(unix)]
    {
        native_charset::convert_from_utf8(name, text, output_limit)
    }
    #[cfg(not(unix))]
    {
        let value = TextEncoding::from_name(name)?.encode(text)?;
        if value.len() > output_limit {
            return Err(LocaleError::StringLimit);
        }
        Ok(value)
    }
}

/// MO byte order and table offsets are validated before indexing; context keys keep their EOT
/// separator. Singular gettext uses the first translated form and never evaluates a plural rule.
#[derive(Clone, Debug)]
pub struct TranslationCatalog {
    messages: BTreeMap<String, String>,
}

impl TranslationCatalog {
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, LocaleError> {
        if bytes.len() < MO_HEADER_WORDS * MO_WORD_BYTES {
            return Err(LocaleError::InvalidCatalog);
        }
        let magic: [u8; MO_WORD_BYTES] = bytes[..MO_WORD_BYTES]
            .try_into()
            .map_err(|_| LocaleError::InvalidCatalog)?;
        let little = if u32::from_le_bytes(magic) == MO_MAGIC {
            true
        } else if u32::from_be_bytes(magic) == MO_MAGIC {
            false
        } else {
            return Err(LocaleError::InvalidCatalog);
        };
        let word = |offset: usize| -> Result<usize, LocaleError> {
            let end = offset
                .checked_add(MO_WORD_BYTES)
                .ok_or(LocaleError::InvalidCatalog)?;
            let value = bytes
                .get(offset..end)
                .ok_or(LocaleError::InvalidCatalog)?
                .try_into()
                .map_err(|_| LocaleError::InvalidCatalog)?;
            Ok(if little {
                u32::from_le_bytes(value)
            } else {
                u32::from_be_bytes(value)
            } as usize)
        };
        let revision = word(MO_REVISION_WORD * MO_WORD_BYTES)? as u32;
        if revision >> MO_MAJOR_SHIFT > 1 {
            return Err(LocaleError::UnsupportedRevision(revision));
        }
        let count = word(MO_COUNT_WORD * MO_WORD_BYTES)?;
        let originals = word(MO_ORIGINALS_WORD * MO_WORD_BYTES)?;
        let translations = word(MO_TRANSLATIONS_WORD * MO_WORD_BYTES)?;
        catalog_table(bytes, originals, count, MO_DESCRIPTOR_BYTES)?;
        catalog_table(bytes, translations, count, MO_DESCRIPTOR_BYTES)?;
        let entry = |table: usize, index: usize| -> Result<&[u8], LocaleError> {
            let descriptor = table + index * MO_DESCRIPTOR_BYTES;
            let length = word(descriptor)?;
            let offset = word(descriptor + MO_WORD_BYTES)?;
            let end = offset
                .checked_add(length)
                .ok_or(LocaleError::InvalidCatalog)?;
            if bytes.get(end) != Some(&0) {
                return Err(LocaleError::InvalidCatalog);
            }
            bytes.get(offset..end).ok_or(LocaleError::InvalidCatalog)
        };
        let mut header = &[][..];
        for index in 0..count {
            if entry(originals, index)?.is_empty() {
                header = entry(translations, index)?;
                break;
            }
        }
        let encoding = TextEncoding::from_header(header)?;
        let mut messages = BTreeMap::new();
        for index in 0..count {
            let original = entry(originals, index)?;
            let translated = entry(translations, index)?;
            insert_catalog_message(&mut messages, encoding, original, translated)?;
        }
        if revision & u32::from(u16::MAX) != 0 {
            insert_system_messages(bytes, &word, encoding, &mut messages)?;
        }
        Ok(Self { messages })
    }

    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, LocaleError> {
        Self::from_bytes(&read_regular_file(path.as_ref())?)
    }

    pub fn get(&self, message: &str) -> Option<&str> {
        self.messages.get(message).map(String::as_str)
    }

    pub fn get_with_context(&self, context: &str, message: &str) -> Option<&str> {
        self.get(&format!("{context}{MESSAGE_CONTEXT_SEPARATOR}{message}"))
    }
}

/// Store the first plural form; every form must decode and duplicate originals are invalid.
fn insert_catalog_message(
    messages: &mut BTreeMap<String, String>,
    encoding: TextEncoding,
    original: &[u8],
    translated: &[u8],
) -> Result<(), LocaleError> {
    let original = encoding.decode(original.split(|byte| *byte == 0).next().unwrap_or(&[]))?;
    let mut forms = translated.split(|byte| *byte == 0);
    let first = encoding.decode(forms.next().unwrap_or(&[]))?;
    for form in forms {
        encoding.decode(form)?;
    }
    if messages.insert(original, first).is_some() {
        return Err(LocaleError::InvalidCatalog);
    }
    Ok(())
}

// GNU minor-revision extensions alternate static spans with ABI format segments, all validated.
// Strings using a segment unavailable on this target are skipped, not the static messages.
fn insert_system_messages(
    bytes: &[u8],
    word: &impl Fn(usize) -> Result<usize, LocaleError>,
    encoding: TextEncoding,
    messages: &mut BTreeMap<String, String>,
) -> Result<(), LocaleError> {
    if bytes.len() < MO_EXTENDED_HEADER_WORDS * MO_WORD_BYTES {
        return Err(LocaleError::InvalidCatalog);
    }
    let hash_size = word(MO_HASH_SIZE_WORD * MO_WORD_BYTES)?;
    let hash_offset = word(MO_HASH_OFFSET_WORD * MO_WORD_BYTES)?;
    if hash_size < MO_MIN_HASH_SIZE {
        return Err(LocaleError::InvalidCatalog);
    }
    catalog_table(bytes, hash_offset, hash_size, MO_WORD_BYTES)?;
    let count = word(MO_SYSTEM_STRING_COUNT_WORD * MO_WORD_BYTES)?;
    if count == 0 {
        return Ok(());
    }
    let segment_count = word(MO_SYSTEM_SEGMENT_COUNT_WORD * MO_WORD_BYTES)?;
    let segments_offset = word(MO_SYSTEM_SEGMENTS_WORD * MO_WORD_BYTES)?;
    catalog_table(bytes, segments_offset, segment_count, MO_DESCRIPTOR_BYTES)?;
    let mut segments = Vec::with_capacity(segment_count);
    for index in 0..segment_count {
        let descriptor = segments_offset + index * MO_DESCRIPTOR_BYTES;
        let length = word(descriptor)?;
        let offset = word(descriptor + MO_WORD_BYTES)?;
        let end = offset
            .checked_add(length)
            .ok_or(LocaleError::InvalidCatalog)?;
        let name = bytes.get(offset..end).ok_or(LocaleError::InvalidCatalog)?;
        let Some((0, name)) = name.split_last() else {
            return Err(LocaleError::InvalidCatalog);
        };
        let name = name.split(|byte| *byte == 0).next().unwrap_or(&[]);
        segments.push(std::str::from_utf8(name).ok().and_then(system_segment));
    }
    let originals = word(MO_SYSTEM_ORIGINALS_WORD * MO_WORD_BYTES)?;
    let translations = word(MO_SYSTEM_TRANSLATIONS_WORD * MO_WORD_BYTES)?;
    catalog_table(bytes, originals, count, MO_WORD_BYTES)?;
    catalog_table(bytes, translations, count, MO_WORD_BYTES)?;
    for index in 0..count {
        let string = |table: usize| {
            system_string(bytes, word, word(table + index * MO_WORD_BYTES)?, &segments)
        };
        if let (Some(original), Some(translated)) = (string(originals)?, string(translations)?) {
            insert_catalog_message(messages, encoding, &original, &translated)?;
        }
    }
    Ok(())
}

fn catalog_table(
    bytes: &[u8],
    offset: usize,
    count: usize,
    stride: usize,
) -> Result<(), LocaleError> {
    let length = count
        .checked_mul(stride)
        .ok_or(LocaleError::InvalidCatalog)?;
    if offset
        .checked_add(length)
        .is_none_or(|end| end > bytes.len())
    {
        return Err(LocaleError::InvalidCatalog);
    }
    Ok(())
}

/// Expand one system string; None when it references a segment unavailable on this target.
/// Each step reads a further descriptor, so malformed input ends at the catalog bounds.
fn system_string(
    bytes: &[u8],
    word: &impl Fn(usize) -> Result<usize, LocaleError>,
    descriptor: usize,
    segments: &[Option<String>],
) -> Result<Option<Vec<u8>>, LocaleError> {
    let mut static_offset = word(descriptor)?;
    let mut pair = descriptor
        .checked_add(MO_WORD_BYTES)
        .ok_or(LocaleError::InvalidCatalog)?;
    let mut result = Vec::new();
    let mut available = true;
    loop {
        let length = word(pair)?;
        let reference = word(
            pair.checked_add(MO_WORD_BYTES)
                .ok_or(LocaleError::InvalidCatalog)?,
        )?;
        let end = static_offset
            .checked_add(length)
            .ok_or(LocaleError::InvalidCatalog)?;
        let literal = bytes
            .get(static_offset..end)
            .ok_or(LocaleError::InvalidCatalog)?;
        result.extend_from_slice(literal);
        static_offset = end;
        if reference == MO_SYSTEM_SEGMENTS_END {
            if literal.last() != Some(&0) {
                return Err(LocaleError::InvalidCatalog);
            }
            result.pop();
            return Ok(available.then_some(result));
        }
        match segments.get(reference).ok_or(LocaleError::InvalidCatalog)? {
            Some(segment) => result.extend_from_slice(segment.as_bytes()),
            None => available = false,
        }
        pair = pair
            .checked_add(MO_DESCRIPTOR_BYTES)
            .ok_or(LocaleError::InvalidCatalog)?;
    }
}

fn system_segment(name: &str) -> Option<String> {
    if name == "I" {
        let expansion = if cfg!(all(target_os = "linux", target_env = "gnu")) {
            "I"
        } else {
            ""
        };
        return Some(expansion.to_owned());
    }
    if !cfg!(all(
        target_os = "linux",
        target_env = "gnu",
        target_arch = "x86_64",
        target_pointer_width = "64"
    )) {
        return None;
    }
    let suffix = name.strip_prefix("PRI")?;
    let format = *suffix.as_bytes().first()?;
    if !b"diouxX".contains(&format) {
        return None;
    }
    // These are the Linux GNU x86-64 LP64 inttypes expansion facts, not host C
    // calls. FAST16/32 use long here; narrow and LEAST8/16/32 use promoted int.
    let modifier = match &suffix[1..] {
        "8" | "16" | "32" | "LEAST8" | "LEAST16" | "LEAST32" | "FAST8" => "",
        "64" | "LEAST64" | "FAST16" | "FAST32" | "FAST64" | "MAX" | "PTR" => "l",
        _ => return None,
    };
    Some(format!("{modifier}{}", char::from(format)))
}

struct LocaleSelection {
    languages: MessageLanguages,
    message_locale: String,
    explicit: bool,
}

type CatalogKey = (String, String);

struct TranslationState {
    default_domain: String,
    root: PathBuf,
    bindings: BTreeMap<String, PathBuf>,
    locale: Option<LocaleSelection>,
    catalogs: BTreeMap<CatalogKey, Option<Rc<TranslationCatalog>>>,
    supplied: BTreeMap<CatalogKey, Rc<TranslationCatalog>>,
}

struct TranslationInner {
    state: RefCell<TranslationState>,
    translate_libraries: Cell<Option<bool>>,
    runtime_languages: RuntimeLanguages,
}

/// Context owning locale/default-domain bindings and catalog caching; changes invalidate cached
/// results. An untranslated non-English app domain suppresses library translations (as GLib).
#[derive(Clone)]
pub struct TranslationContext(Rc<TranslationInner>);

impl Default for TranslationContext {
    fn default() -> Self {
        Self::new()
    }
}

impl TranslationContext {
    pub fn new() -> Self {
        Self::with_language_runtime(&RuntimeLanguages::default())
    }

    pub fn with_language_runtime(runtime: &RuntimeLanguages) -> Self {
        Self(Rc::new(TranslationInner {
            state: RefCell::new(TranslationState {
                default_domain: DEFAULT_DOMAIN.to_owned(),
                root: PathBuf::from(DEFAULT_LOCALE_DIRECTORY),
                bindings: BTreeMap::new(),
                locale: None,
                catalogs: BTreeMap::new(),
                supplied: BTreeMap::new(),
            }),
            translate_libraries: Cell::new(None),
            runtime_languages: runtime.clone(),
        }))
    }

    pub fn set_languages(&self, languages: MessageLanguages, message_locale: &str) {
        self.0.state.borrow_mut().locale = Some(LocaleSelection {
            languages,
            message_locale: message_locale.to_owned(),
            explicit: true,
        });
        self.invalidate();
    }

    /// The message locale chosen by set_languages (gtk_init's selection), if any.
    pub fn selected_message_locale(&self) -> Option<String> {
        let state = self.0.state.borrow();
        let locale = state.locale.as_ref().filter(|locale| locale.explicit)?;
        Some(locale.message_locale.clone())
    }

    pub fn use_runtime_languages(&self) {
        self.0.state.borrow_mut().locale = None;
        self.invalidate();
    }

    pub fn set_default_domain(&self, domain: &str) -> Result<(), LocaleError> {
        component(domain)?;
        self.0.state.borrow_mut().default_domain = domain.to_owned();
        self.invalidate();
        Ok(())
    }

    pub fn bind_domain(&self, domain: &str, root: impl AsRef<Path>) -> Result<(), LocaleError> {
        component(domain)?;
        self.0
            .state
            .borrow_mut()
            .bindings
            .insert(domain.to_owned(), root.as_ref().to_owned());
        self.invalidate();
        Ok(())
    }

    pub fn install_catalog(
        &self,
        domain: &str,
        locale: &str,
        catalog: TranslationCatalog,
    ) -> Result<(), LocaleError> {
        component(domain)?;
        component(locale)?;
        let key = (domain.to_owned(), locale.to_owned());
        self.0
            .state
            .borrow_mut()
            .supplied
            .insert(key, Rc::new(catalog));
        self.invalidate();
        Ok(())
    }

    pub fn invalidate(&self) {
        self.0.state.borrow_mut().catalogs.clear();
        self.0.translate_libraries.set(None);
    }

    pub fn translate(&self, domain: Option<&str>, message: &str) -> Result<String, LocaleError> {
        Ok(self
            .lookup_translation(domain, message)?
            .unwrap_or_else(|| message.to_owned()))
    }

    pub fn translate_with_context(
        &self,
        domain: Option<&str>,
        context: &str,
        message: &str,
    ) -> Result<String, LocaleError> {
        let key = format!("{context}{MESSAGE_CONTEXT_SEPARATOR}{message}");
        Ok(self
            .lookup_translation(domain, &key)?
            .unwrap_or_else(|| message.to_owned()))
    }

    fn lookup_translation(
        &self,
        domain: Option<&str>,
        message: &str,
    ) -> Result<Option<String>, LocaleError> {
        let (default, locale) = self.locale()?;
        let chosen = domain.unwrap_or(&default);
        if chosen.is_empty() {
            return Ok(None);
        }
        component(chosen)?;
        if domain.is_some() && !self.library_translations_enabled(&default, &locale)? {
            return Ok(None);
        }
        self.lookup(chosen, message)
    }

    /// Refresh a runtime (non-explicit) locale from the environment and return the default
    /// domain and message locale.
    fn locale(&self) -> Result<(String, String), LocaleError> {
        let explicit = self
            .0
            .state
            .borrow()
            .locale
            .as_ref()
            .is_some_and(|locale| locale.explicit);
        if !explicit {
            let message_locale = match first_environment(&MESSAGE_LOCALE_ENVIRONMENT)? {
                Some(locale) => locale,
                #[cfg(windows)]
                None => native_charset::language()?,
                #[cfg(not(windows))]
                None => "C".to_owned(),
            };
            let languages = self.0.runtime_languages.current()?;
            let mut state = self.0.state.borrow_mut();
            let changed = state.locale.as_ref().is_none_or(|locale| {
                locale.languages != languages || locale.message_locale != message_locale
            });
            if changed {
                state.locale = Some(LocaleSelection {
                    languages,
                    message_locale,
                    explicit: false,
                });
            }
        }
        let state = self.0.state.borrow();
        let locale = state.locale.as_ref().expect("resolved locale");
        Ok((state.default_domain.clone(), locale.message_locale.clone()))
    }

    fn library_translations_enabled(
        &self,
        default: &str,
        locale: &str,
    ) -> Result<bool, LocaleError> {
        if let Some(enabled) = self.0.translate_libraries.get() {
            return Ok(enabled);
        }
        let english = matches!(locale, "C" | "POSIX") || locale.starts_with("en_");
        let enabled = default == DEFAULT_DOMAIN
            || english
            || self
                .lookup(default, "")?
                .is_some_and(|header| !header.is_empty());
        self.0.translate_libraries.set(Some(enabled));
        Ok(enabled)
    }

    /// Search each language's catalog in priority order; unreadable catalogs are skipped.
    fn lookup(&self, domain: &str, message: &str) -> Result<Option<String>, LocaleError> {
        let languages = {
            let state = self.0.state.borrow();
            let locale = state
                .locale
                .as_ref()
                .expect("locale resolved before lookup");
            let message_locale = locale.message_locale.as_str();
            if matches!(message_locale, "C" | "POSIX") || message_locale.starts_with("C.") {
                return Ok(None);
            }
            locale.languages.clone()
        };
        for locale in languages.names() {
            if matches!(locale.as_str(), "C" | "POSIX") {
                break;
            }
            component(locale)?;
            let catalog = self.catalog(domain, locale);
            if let Some(translated) = catalog.as_ref().and_then(|catalog| catalog.get(message)) {
                return Ok(Some(translated.to_owned()));
            }
        }
        Ok(None)
    }

    fn catalog(&self, domain: &str, locale: &str) -> Option<Rc<TranslationCatalog>> {
        let key = (domain.to_owned(), locale.to_owned());
        let path = {
            let state = self.0.state.borrow();
            if let Some(catalog) = state.supplied.get(&key) {
                return Some(catalog.clone());
            }
            if let Some(catalog) = state.catalogs.get(&key) {
                return catalog.clone();
            }
            state
                .bindings
                .get(domain)
                .unwrap_or(&state.root)
                .join(locale)
                .join(MESSAGE_CATEGORY_DIRECTORY)
                .join(format!("{domain}{MO_SUFFIX}"))
        };
        let catalog = TranslationCatalog::from_file(&path).ok().map(Rc::new);
        self.0
            .state
            .borrow_mut()
            .catalogs
            .insert(key, catalog.clone());
        catalog
    }
}

/// Domain and locale names become path components, so separators and dot names are rejected.
fn component(value: &str) -> Result<(), LocaleError> {
    if value.contains('\0') {
        return Err(LocaleError::EmbeddedNul);
    }
    if value.is_empty() || matches!(value, "." | "..") || value.contains(['/', '\\']) {
        return Err(LocaleError::UnsafeComponent);
    }
    Ok(())
}

#[allow(unsafe_code)]
mod native_charset {
    use super::LocaleError;

    #[cfg(target_os = "android")]
    pub(super) fn decimal_point() -> Result<char, LocaleError> {
        Ok('.')
    }

    #[cfg(not(any(unix, windows)))]
    pub(super) fn decimal_point() -> Result<char, LocaleError> {
        Err(LocaleError::LocaleUnavailable)
    }

    #[cfg(all(unix, not(target_os = "android")))]
    pub(super) use posix::decimal_point;

    #[cfg(unix)]
    pub(super) use posix::{convert_from_utf8, convert_utf8, paper_locale, raw};

    #[cfg(all(unix, target_env = "gnu", any(target_os = "linux", target_os = "hurd")))]
    pub(super) use posix::paper_dimensions;

    #[cfg(not(any(unix, windows)))]
    pub(super) fn raw() -> Result<String, LocaleError> {
        Err(LocaleError::LocaleUnavailable)
    }

    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "hurd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    pub(super) use posix::collation::Collator;

    /// Targets without a 32-bit wide locale comparison cannot capture a collator.
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "hurd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    pub(super) enum Collator {}

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "hurd",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    impl Collator {
        pub(super) fn capture() -> Result<Self, super::LocaleCollationError> {
            Err(super::LocaleCollationError::UnsupportedPlatform)
        }

        pub(super) fn compare(
            &self,
            _left: &str,
            _right: &str,
        ) -> Result<std::cmp::Ordering, super::LocaleCollationError> {
            match *self {}
        }
    }

    // The caller keeps the native terminated string and its API lease valid.
    // Decode one scalar only, without an allocation, callback or native re-entry.
    #[cfg(any(windows, all(unix, not(target_os = "android"))))]
    unsafe fn copy_numeric_scalar(data: *const std::ffi::c_char) -> Result<char, LocaleError> {
        if data.is_null() {
            return Err(LocaleError::LocaleUnavailable);
        }
        let mut bytes = [0u8; char::MAX.len_utf8()];
        for offset in 0..bytes.len() {
            // SAFETY: Native numeric string is terminated; reading stops at a zero byte, a complete
            // scalar, or the UTF8 limit. No read goes past either boundary.
            let byte = unsafe { data.add(offset).read() as u8 };
            if byte == 0 {
                return Err(LocaleError::InvalidEncoding);
            }
            bytes[offset] = byte;
            match std::str::from_utf8(&bytes[..=offset]) {
                Ok(text) => return text.chars().next().ok_or(LocaleError::InvalidEncoding),
                Err(error) if error.error_len().is_some() => {
                    return Err(LocaleError::InvalidEncoding);
                }
                Err(_) => (),
            }
        }
        Err(LocaleError::InvalidEncoding)
    }

    #[cfg(windows)]
    pub(super) fn decimal_point() -> Result<char, LocaleError> {
        use std::ffi::c_char;
        #[repr(C)]
        struct LocaleConvPrefix {
            decimal_point: *const c_char,
        }
        type Query = unsafe extern "C" fn() -> *const LocaleConvPrefix;
        #[cfg(target_feature = "crt-static")]
        let query: Query = {
            unsafe extern "C" {
                fn localeconv() -> *const LocaleConvPrefix;
            }
            localeconv
        };
        #[cfg(not(target_feature = "crt-static"))]
        let library = {
            use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
            #[cfg(target_env = "msvc")]
            const CRT_LIBRARY: &str = "ucrtbase.dll";
            #[cfg(not(target_env = "msvc"))]
            const CRT_LIBRARY: &str = "msvcrt.dll";
            // SAFETY: The fixed target CRT is loaded only from System32. Its
            // lease outlives the copied function pointer and every native byte.
            unsafe { Library::load_with_flags(CRT_LIBRARY, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|_| LocaleError::LocaleUnavailable)?
        };
        #[cfg(not(target_feature = "crt-static"))]
        // SAFETY: localeconv has the C ABI and returns its documented lconv
        // record, whose first field is a character pointer on both target CRTs.
        let query = unsafe { library.get::<Query>(b"localeconv\0") }
            .map(|query| *query)
            .map_err(|_| LocaleError::LocaleUnavailable)?;
        // SAFETY: The live CRT export takes no arguments. Only its standard
        // first field is read; a null result or pointer is rejected below.
        let result = unsafe { query() };
        if result.is_null() {
            return Err(LocaleError::LocaleUnavailable);
        }
        // SAFETY: A nonnull localeconv result owns a properly aligned lconv
        // prefix. Copy the pointer before any further native or user call.
        let data = unsafe { (*result).decimal_point };
        // SAFETY: The CRT thread-local result is valid until another locale update; the immediate
        // scalar copy makes no native calls, allocations or callbacks, and the CRT stays loaded.
        unsafe { copy_numeric_scalar(data) }
    }

    #[cfg(windows)]
    fn windows_library() -> Result<libloading::os::windows::Library, LocaleError> {
        use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
        // SAFETY: A fixed system DLL is loaded exclusively from System32; its
        // owner spans every borrowed symbol and no function pointer escapes it.
        unsafe { Library::load_with_flags("kernel32.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }
            .map_err(|_| LocaleError::LocaleUnavailable)
    }

    #[cfg(windows)]
    pub(super) fn raw() -> Result<String, LocaleError> {
        type GetAcp = unsafe extern "system" fn() -> u32;
        let library = windows_library()?;
        // SAFETY: GetACP has the documented system fn()->UINT ABI. No function
        // pointer escapes this loaded library and no locale/codepage is changed.
        let get = unsafe { library.get::<GetAcp>(b"GetACP\0") }
            .map_err(|_| LocaleError::LocaleUnavailable)?;
        // SAFETY: The live system export takes no arguments or borrowed pointers.
        let codepage = unsafe { get() };
        Ok(format!("CP{codepage}"))
    }

    #[cfg(windows)]
    pub(super) fn language() -> Result<String, LocaleError> {
        type GetThreadLocale = unsafe extern "system" fn() -> u32;
        type GetLocaleInfo = unsafe extern "system" fn(u32, u32, *mut u16, i32) -> i32;
        const ISO_LANGUAGE: u32 = 0x59;
        const ISO_TERRITORY: u32 = 0x5a;
        const LANGUAGE_ID_MASK: u32 = 0xffff;
        const PRIMARY_LANGUAGE_BITS: u32 = 10;
        const PRIMARY_LANGUAGE_MASK: u32 = (1 << PRIMARY_LANGUAGE_BITS) - 1;
        const AZERI: u32 = 0x2c;
        const UZBEK: u32 = 0x43;
        const SERBIAN: u32 = 0x1a;
        const LATIN_SUBLANGUAGE: u32 = 1;
        const CYRILLIC_SUBLANGUAGE: u32 = 2;
        const SERBIAN_LATIN: u32 = 2;
        const SERBIAN_LATIN_BOSNIA: u32 = 6;

        let library = windows_library()?;
        // SAFETY: The documented system ABIs use DWORD/LCID, UTF16 WCHAR and
        // character counts. Both symbols remain borrowed from the live lease.
        let (current, information) = unsafe {
            (
                library.get::<GetThreadLocale>(b"GetThreadLocale\0"),
                library.get::<GetLocaleInfo>(b"GetLocaleInfoW\0"),
            )
        };
        let current = current.map_err(|_| LocaleError::LocaleUnavailable)?;
        let information = information.map_err(|_| LocaleError::LocaleUnavailable)?;
        // SAFETY: This query has no arguments and does not change the locale.
        let locale = unsafe { current() };
        let read = |kind: u32| -> Result<Option<String>, LocaleError> {
            // SAFETY: A null output with zero capacity requests a character
            // count. The fixed flags request text, never a numeric payload.
            let required = unsafe { information(locale, kind, std::ptr::null_mut(), 0) };
            if required <= 0 {
                return Ok(None);
            }
            let count = required as usize;
            let mut value = vec![0u16; count];
            // SAFETY: The initialized owned buffer has exactly the supplied
            // UTF16 capacity and remains live exclusively through this call.
            let written = unsafe { information(locale, kind, value.as_mut_ptr(), required) };
            if written <= 0 {
                return Ok(None);
            }
            let written = written as usize;
            if written > count || value[written - 1] != 0 {
                return Err(LocaleError::InvalidEncoding);
            }
            String::from_utf16(&value[..written - 1])
                .map(Some)
                .map_err(|_| LocaleError::InvalidEncoding)
        };
        let Some(language) = read(ISO_LANGUAGE)? else {
            return Ok("C".to_owned());
        };
        let Some(territory) = read(ISO_TERRITORY)? else {
            return Ok("C".to_owned());
        };
        let id = locale & LANGUAGE_ID_MASK;
        let primary = id & PRIMARY_LANGUAGE_MASK;
        let sublanguage = id >> PRIMARY_LANGUAGE_BITS;
        let script = match (primary, sublanguage) {
            (AZERI | UZBEK, LATIN_SUBLANGUAGE) => "@Latn",
            (AZERI | UZBEK, CYRILLIC_SUBLANGUAGE) => "@Cyrl",
            (SERBIAN, SERBIAN_LATIN | SERBIAN_LATIN_BOSNIA) => "@Latn",
            _ => "",
        };
        Ok(format!("{language}_{territory}{script}"))
    }

    #[cfg(unix)]
    mod posix {
        use super::LocaleError;
        use libloading::os::unix::Library;
        use std::ffi::{CStr, c_char, c_void};
        use std::ptr;

        const ICONV_OUTPUT_TOO_SMALL: i32 = 7;
        const ICONV_UNSUPPORTED_CONVERSION: i32 = 22;
        const ICONV_MINIMUM_OUTPUT_BYTES: usize = 32;
        type IconvOpen = unsafe extern "C" fn(*const c_char, *const c_char) -> *mut c_void;
        type IconvConvert = unsafe extern "C" fn(
            *mut c_void,
            *mut *mut c_char,
            *mut usize,
            *mut *mut c_char,
            *mut usize,
        ) -> usize;
        type IconvClose = unsafe extern "C" fn(*mut c_void) -> std::ffi::c_int;

        struct IconvApi {
            _library: Option<Library>,
            open: IconvOpen,
            convert: IconvConvert,
            close: IconvClose,
        }

        impl IconvApi {
            fn open() -> Result<Self, LocaleError> {
                #[cfg(all(
                    target_feature = "crt-static",
                    any(
                        all(target_os = "linux", any(target_env = "gnu", target_env = "musl")),
                        target_os = "hurd",
                    )
                ))]
                {
                    unsafe extern "C" {
                        fn iconv_open(to: *const c_char, from: *const c_char) -> *mut c_void;
                        fn iconv(
                            handle: *mut c_void,
                            input: *mut *mut c_char,
                            input_left: *mut usize,
                            output: *mut *mut c_char,
                            output_left: *mut usize,
                        ) -> usize;
                        fn iconv_close(handle: *mut c_void) -> std::ffi::c_int;
                    }
                    Ok(Self {
                        _library: None,
                        open: iconv_open,
                        convert: iconv,
                        close: iconv_close,
                    })
                }
                #[cfg(all(
                    target_feature = "crt-static",
                    not(any(
                        all(target_os = "linux", any(target_env = "gnu", target_env = "musl")),
                        target_os = "hurd",
                    ))
                ))]
                {
                    Err(LocaleError::LocaleUnavailable)
                }
                #[cfg(not(target_feature = "crt-static"))]
                {
                    let library = process_image()?;
                    // SAFETY: POSIX exports use opaque iconv_t, C char arrays and size_t counters;
                    // const qualifications do not change the ABI. Copies stay within this lease.
                    let (open, convert, close) = unsafe {
                        (
                            *library
                                .get::<IconvOpen>(b"iconv_open\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                            *library
                                .get::<IconvConvert>(b"iconv\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                            *library
                                .get::<IconvClose>(b"iconv_close\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                        )
                    };
                    Ok(Self {
                        _library: Some(library),
                        open,
                        convert,
                        close,
                    })
                }
            }
        }

        #[cfg(not(target_feature = "crt-static"))]
        fn process_image() -> Result<Library, LocaleError> {
            use libloading::os::unix::{RTLD_LAZY, RTLD_LOCAL};
            // SAFETY: A null filename retains the current process image; no new library image,
            // initializer or application-selected codec path is loaded.
            unsafe { Library::open(None::<&std::ffi::OsStr>, RTLD_LAZY | RTLD_LOCAL) }
                .map_err(|_| LocaleError::LocaleUnavailable)
        }

        struct OwnedIconv<'a> {
            api: &'a IconvApi,
            handle: *mut c_void,
        }

        impl Drop for OwnedIconv<'_> {
            fn drop(&mut self) {
                // SAFETY: A successful open transfers one unique descriptor to this scope.
                // The library stays borrowed until close finishes, even on unwind.
                unsafe {
                    (self.api.close)(self.handle);
                }
            }
        }

        /// Strict conversion to UTF-8 including the final shift-state flush; nonreversible
        /// replacements and incomplete input fail with the native progress retained.
        pub(in crate::localization) fn convert_utf8(
            name: &str,
            bytes: &[u8],
            limit: usize,
        ) -> Result<String, LocaleError> {
            let output = convert(name, false, bytes, limit)?;
            String::from_utf8(output).map_err(|_| LocaleError::InvalidEncoding)
        }

        /// Strict conversion of UTF-8 text to the named charset, with the same failure rules.
        pub(in crate::localization) fn convert_from_utf8(
            name: &str,
            text: &str,
            limit: usize,
        ) -> Result<Vec<u8>, LocaleError> {
            convert(name, true, text.as_bytes(), limit)
        }

        // One iconv pass between UTF-8 and name; to_charset selects the direction.
        fn convert(
            name: &str,
            to_charset: bool,
            bytes: &[u8],
            limit: usize,
        ) -> Result<Vec<u8>, LocaleError> {
            let name_c = std::ffi::CString::new(name).map_err(|_| LocaleError::EmbeddedNul)?;
            let (to, from) = if to_charset {
                (name_c.as_c_str(), c"UTF-8")
            } else {
                (c"UTF-8", name_c.as_c_str())
            };
            let api = IconvApi::open()?;
            // SAFETY: Both charset names are terminated, live immutable arrays.
            // The returned opaque descriptor is never dereferenced by Rust.
            let handle = unsafe { (api.open)(to.as_ptr(), from.as_ptr()) };
            if handle as usize == usize::MAX {
                let errno = std::io::Error::last_os_error().raw_os_error();
                return Err(if errno == Some(ICONV_UNSUPPORTED_CONVERSION) {
                    LocaleError::UnsupportedCharset(name.to_owned())
                } else {
                    LocaleError::Conversion {
                        errno,
                        input_read: 0,
                        output_written: 0,
                    }
                });
            }
            let descriptor = OwnedIconv { api: &api, handle };
            let mut output = vec![0; bytes.len().max(ICONV_MINIMUM_OUTPUT_BYTES).min(limit)];
            let mut consumed = 0;
            let mut written = 0;
            let mut reset = false;
            loop {
                let old_input = bytes.len() - consumed;
                let old_output = output.len() - written;
                let mut input_left = old_input;
                let mut output_left = old_output;
                // SAFETY: Offsets are bounded by initialized owned buffers; iconv changes only
                // these pointers. Recompute both pointers after any output reallocation.
                let mut input = unsafe { bytes.as_ptr().add(consumed) }
                    .cast_mut()
                    .cast::<c_char>();
                // SAFETY: written never exceeds this initialized output length.
                let mut target = unsafe { output.as_mut_ptr().add(written) }.cast::<c_char>();
                // SAFETY: The descriptor is unique, on this thread; counter pointers are valid and
                // distinct. Null input requests final shift-state flushing.
                let result = unsafe {
                    (api.convert)(
                        descriptor.handle,
                        if reset { ptr::null_mut() } else { &mut input },
                        &mut input_left,
                        &mut target,
                        &mut output_left,
                    )
                };
                let errno = if result == usize::MAX {
                    std::io::Error::last_os_error().raw_os_error()
                } else {
                    None
                };
                let failure = |consumed, written| LocaleError::Conversion {
                    errno,
                    input_read: consumed,
                    output_written: written,
                };
                if input_left > old_input || output_left > old_output {
                    return Err(failure(consumed, written));
                }
                if !reset {
                    consumed += old_input - input_left;
                }
                written += old_output - output_left;
                if result == usize::MAX {
                    if errno != Some(ICONV_OUTPUT_TOO_SMALL) {
                        return Err(failure(consumed, written));
                    }
                    if output.len() == limit {
                        return Err(LocaleError::StringLimit);
                    }
                    output.resize(output.len().saturating_mul(2).min(limit), 0);
                } else if result != 0 || consumed != bytes.len() {
                    return Err(failure(consumed, written));
                } else if reset {
                    break;
                } else {
                    reset = true;
                }
            }
            drop(descriptor);
            output.truncate(written);
            Ok(output)
        }

        #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
        type Item = std::ffi::c_long;
        #[cfg(not(any(target_os = "netbsd", target_os = "openbsd")))]
        type Item = std::ffi::c_int;
        type Handle = *mut c_void;
        type Current = unsafe extern "C" fn(Handle) -> Handle;
        type Duplicate = unsafe extern "C" fn(Handle) -> Handle;
        type Information = unsafe extern "C" fn(Item, Handle) -> *const c_char;
        #[cfg(target_vendor = "apple")]
        type Free = unsafe extern "C" fn(Handle) -> std::ffi::c_int;
        #[cfg(not(target_vendor = "apple"))]
        type Free = unsafe extern "C" fn(Handle);

        #[cfg(all(target_os = "linux", not(target_env = "uclibc")))]
        const CODESET: Option<Item> = Some(14);
        #[cfg(all(target_os = "linux", target_env = "uclibc"))]
        const CODESET: Option<Item> = Some(10);
        #[cfg(target_os = "android")]
        const CODESET: Option<Item> = Some(1);
        #[cfg(any(
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "dragonfly"
        ))]
        const CODESET: Option<Item> = Some(0);
        #[cfg(any(target_os = "netbsd", target_os = "openbsd"))]
        const CODESET: Option<Item> = Some(51);
        #[cfg(any(target_os = "solaris", target_os = "illumos", target_os = "aix"))]
        const CODESET: Option<Item> = Some(49);
        #[cfg(target_os = "hurd")]
        const CODESET: Option<Item> = Some(14);
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_vendor = "apple",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "solaris",
            target_os = "illumos",
            target_os = "aix",
            target_os = "hurd",
        )))]
        const CODESET: Option<Item> = None;

        struct Api {
            _library: Option<Library>,
            current: Current,
            duplicate: Duplicate,
            information: Information,
            free: Free,
        }

        impl Api {
            fn open() -> Result<Self, LocaleError> {
                #[cfg(target_feature = "crt-static")]
                {
                    unsafe extern "C" {
                        fn uselocale(locale: Handle) -> Handle;
                        fn duplocale(locale: Handle) -> Handle;
                        fn nl_langinfo_l(item: Item, locale: Handle) -> *const c_char;
                        #[cfg(target_vendor = "apple")]
                        fn freelocale(locale: Handle) -> std::ffi::c_int;
                        #[cfg(not(target_vendor = "apple"))]
                        fn freelocale(locale: Handle);
                    }
                    Ok(Self {
                        _library: None,
                        current: uselocale,
                        duplicate: duplocale,
                        information: nl_langinfo_l,
                        free: freelocale,
                    })
                }
                #[cfg(not(target_feature = "crt-static"))]
                {
                    let library = process_image()?;
                    // SAFETY: Fixed POSIX exports use the target's nl_item width, opaque locale
                    // pointers, C ABI. Apple freelocale returns int; copies stay within the lease.
                    let (current, duplicate, information, free) = unsafe {
                        (
                            *library
                                .get::<Current>(b"uselocale\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                            *library
                                .get::<Duplicate>(b"duplocale\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                            *library
                                .get::<Information>(b"nl_langinfo_l\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                            *library
                                .get::<Free>(b"freelocale\0")
                                .map_err(|_| LocaleError::LocaleUnavailable)?,
                        )
                    };
                    Ok(Self {
                        _library: Some(library),
                        current,
                        duplicate,
                        information,
                        free,
                    })
                }
            }
        }

        struct OwnedLocale<'a> {
            api: &'a Api,
            handle: Handle,
        }

        impl Drop for OwnedLocale<'_> {
            fn drop(&mut self) {
                // SAFETY: This scope exclusively owns the nonnull duplocale result, never
                // installed, shared, freed or mutated. The borrowed API stays live through release.
                unsafe {
                    (self.api.free)(self.handle);
                }
            }
        }

        impl<'a> OwnedLocale<'a> {
            fn current(api: &'a Api) -> Result<Self, LocaleError> {
                // SAFETY: Null only queries the calling thread's current locale.
                // The returned live handle/global sentinel is accepted by duplocale.
                let current = unsafe { (api.current)(ptr::null_mut()) };
                if current.is_null() {
                    return Err(LocaleError::LocaleUnavailable);
                }
                Self::duplicate(api, current)
            }

            #[cfg(any(
                all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")),
                all(target_os = "linux", target_env = "musl"),
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly"
            ))]
            fn global(api: &'a Api) -> Result<Self, LocaleError> {
                const GLOBAL_LOCALE: Handle = usize::MAX as Handle;
                Self::duplicate(api, GLOBAL_LOCALE)
            }

            fn duplicate(api: &'a Api, source: Handle) -> Result<Self, LocaleError> {
                // SAFETY: Callers pass only the live current handle or the LC_GLOBAL_LOCALE
                // sentinel. The duplicate is never installed or shared; the lease spans release.
                let handle = unsafe { (api.duplicate)(source) };
                if handle.is_null() {
                    return Err(LocaleError::LocaleUnavailable);
                }
                Ok(Self { api, handle })
            }

            fn string(&self, item: Item) -> Result<String, LocaleError> {
                // SAFETY: Callers pass only CODESET, RADIXCHAR or locale-name items (terminated
                // strings). Integer-valued paper items never reach this decoding path.
                let data = unsafe { (self.api.information)(item, self.handle) };
                self.copy_string(data)
            }

            fn copy_string(&self, data: *const c_char) -> Result<String, LocaleError> {
                if data.is_null() {
                    return Err(LocaleError::LocaleUnavailable);
                }
                // SAFETY: The live locale owns this terminated string; it is copied before the
                // locale or its API lease is released.
                let text = unsafe { CStr::from_ptr(data) };
                text.to_str()
                    .map(str::to_owned)
                    .map_err(|_| LocaleError::InvalidEncoding)
            }

            #[cfg(any(
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly"
            ))]
            fn message_name(&self) -> Result<String, LocaleError> {
                #[cfg(target_vendor = "apple")]
                const MESSAGE_CATEGORY_MASK: std::ffi::c_int = 1 << 2;
                #[cfg(not(target_vendor = "apple"))]
                const MESSAGE_CATEGORY_MASK: std::ffi::c_int = 1 << 5;
                #[cfg(target_feature = "crt-static")]
                let data = {
                    unsafe extern "C" {
                        fn querylocale(mask: std::ffi::c_int, locale: Handle) -> *const c_char;
                    }
                    // SAFETY: The fixed category mask and private live duplicate are valid. The
                    // static runtime owns the returned category string for this locale's lifetime.
                    unsafe { querylocale(MESSAGE_CATEGORY_MASK, self.handle) }
                };
                #[cfg(not(target_feature = "crt-static"))]
                let data = {
                    type Query = unsafe extern "C" fn(std::ffi::c_int, Handle) -> *const c_char;
                    let library = self
                        .api
                        ._library
                        .as_ref()
                        .ok_or(LocaleError::LocaleUnavailable)?;
                    // SAFETY: Documented BSD/Apple C ABI with an int mask and opaque locale
                    // pointer. Dispatch stays inside this live process-image owner and its locale.
                    let query = unsafe { library.get::<Query>(b"querylocale\0") }
                        .map_err(|_| LocaleError::LocaleUnavailable)?;
                    // SAFETY: The exact target LC_MESSAGES mask and never-mutated
                    // duplicate are live for this synchronous call and copying.
                    unsafe { query(MESSAGE_CATEGORY_MASK, self.handle) }
                };
                self.copy_string(data)
            }

            #[cfg(all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")))]
            fn word(&self, item: Item) -> u32 {
                // SAFETY: Only GNU paper width/height items go to the live owned locale.
                // GNU encodes these words in the pointer representation; never dereference as text.
                let value = unsafe { (self.api.information)(item, self.handle) };
                let bytes = (value as usize).to_ne_bytes();
                u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
            }
        }

        pub(in crate::localization) fn raw() -> Result<String, LocaleError> {
            let item = CODESET.ok_or(LocaleError::LocaleUnavailable)?;
            let api = Api::open()?;
            let locale = OwnedLocale::current(&api)?;
            locale.string(item)
        }

        #[cfg(not(target_os = "android"))]
        pub(in crate::localization) fn decimal_point() -> Result<char, LocaleError> {
            #[cfg(any(
                all(target_os = "linux", not(target_env = "uclibc")),
                target_os = "hurd"
            ))]
            const RADIXCHAR: Option<Item> = Some(0x10000);
            #[cfg(all(target_os = "linux", target_env = "uclibc"))]
            const RADIXCHAR: Option<Item> = Some(0x100);
            #[cfg(any(
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly"
            ))]
            const RADIXCHAR: Option<Item> = Some(50);
            #[cfg(any(target_os = "netbsd", target_os = "openbsd", target_os = "aix"))]
            const RADIXCHAR: Option<Item> = Some(44);
            #[cfg(any(target_os = "solaris", target_os = "illumos"))]
            const RADIXCHAR: Option<Item> = Some(39);
            #[cfg(target_os = "nto")]
            const RADIXCHAR: Option<Item> = Some(51);
            #[cfg(not(any(
                target_os = "linux",
                target_os = "hurd",
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "aix",
                target_os = "solaris",
                target_os = "illumos",
                target_os = "nto"
            )))]
            const RADIXCHAR: Option<Item> = None;
            let item = RADIXCHAR.ok_or(LocaleError::LocaleUnavailable)?;
            let api = Api::open()?;
            let locale = OwnedLocale::current(&api)?;
            // SAFETY: RADIXCHAR returns terminated text from this unique owned locale; locale and
            // API lease stay live through the bounded copy. No locale is installed or changed.
            let data = unsafe { (api.information)(item, locale.handle) };
            // SAFETY: The returned text is still owned by the live locale above.
            unsafe { super::copy_numeric_scalar(data) }
        }

        #[cfg(any(
            all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")),
            all(target_os = "linux", target_env = "musl")
        ))]
        mod locale_items {
            use super::Item;
            const CATEGORY_SHIFT: Item = 16;
            const INDEX_MASK: Item = (1 << CATEGORY_SHIFT) - 1;
            #[cfg(target_env = "gnu")]
            const NAME_CATEGORY: Item = 7;
            #[cfg(target_env = "musl")]
            const NAME_CATEGORY: Item = 5;
            #[cfg(target_env = "gnu")]
            pub(super) const HEIGHT: Item = NAME_CATEGORY << CATEGORY_SHIFT;
            #[cfg(target_env = "gnu")]
            pub(super) const WIDTH: Item = HEIGHT | 1;
            pub(super) const NAME: Item = (NAME_CATEGORY << CATEGORY_SHIFT) | INDEX_MASK;
        }

        #[cfg(all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")))]
        pub(in crate::localization) fn paper_dimensions() -> Result<(u32, u32), LocaleError> {
            let api = Api::open()?;
            let locale = OwnedLocale::current(&api)?;
            Ok((
                locale.word(locale_items::WIDTH),
                locale.word(locale_items::HEIGHT),
            ))
        }

        pub(in crate::localization) fn paper_locale() -> Result<String, LocaleError> {
            #[cfg(any(
                all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")),
                all(target_os = "linux", target_env = "musl")
            ))]
            {
                let api = Api::open()?;
                let locale = OwnedLocale::global(&api)?;
                locale.string(locale_items::NAME)
            }
            #[cfg(any(
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly"
            ))]
            {
                let api = Api::open()?;
                let locale = OwnedLocale::global(&api)?;
                locale.message_name()
            }
            #[cfg(not(any(
                all(target_env = "gnu", any(target_os = "linux", target_os = "hurd")),
                all(target_os = "linux", target_env = "musl"),
                target_vendor = "apple",
                target_os = "freebsd",
                target_os = "dragonfly"
            )))]
            {
                Err(LocaleError::LocaleUnavailable)
            }
        }

        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "hurd",
            target_os = "freebsd",
            target_os = "dragonfly",
            target_os = "netbsd",
            target_os = "openbsd"
        ))]
        pub(in crate::localization) mod collation {
            use super::{Api, Handle, OwnedLocale};
            use crate::localization::LocaleCollationError as E;

            type WideCompare =
                unsafe extern "C" fn(*const i32, *const i32, Handle) -> std::ffi::c_int;

            /// Owns a private duplicate of the capturing thread's locale. The Rc marker keeps
            /// the collator on that thread, so the duplicate never crosses threads.
            pub(in crate::localization) struct Collator {
                api: Api,
                handle: Handle,
                compare: WideCompare,
                _local: std::marker::PhantomData<std::rc::Rc<()>>,
            }

            impl Drop for Collator {
                fn drop(&mut self) {
                    // SAFETY: Unique locale duplicate owned by this object; no result outlives
                    // this scope. The process-image lease stays live through the release.
                    unsafe {
                        (self.api.free)(self.handle);
                    }
                }
            }

            impl Collator {
                pub(in crate::localization) fn capture() -> Result<Self, E> {
                    let api = Api::open().map_err(|_| E::LocaleUnavailable)?;
                    #[cfg(target_feature = "crt-static")]
                    let compare: WideCompare = {
                        unsafe extern "C" {
                            fn wcscoll_l(
                                left: *const i32,
                                right: *const i32,
                                locale: Handle,
                            ) -> std::ffi::c_int;
                        }
                        wcscoll_l
                    };
                    #[cfg(not(target_feature = "crt-static"))]
                    let compare = {
                        let library = api._library.as_ref().ok_or(E::LocaleUnavailable)?;
                        // SAFETY: These targets use 32-bit wchar_t, matching i32; the function
                        // borrows only terminated arrays. The API owns the lease.
                        unsafe {
                            *library
                                .get::<WideCompare>(b"wcscoll_l\0")
                                .map_err(|_| E::LocaleUnavailable)?
                        }
                    };
                    let locale = OwnedLocale::current(&api).map_err(|_| E::LocaleUnavailable)?;
                    let handle = locale.handle;
                    // Transfer the unique duplicate to this owning object. Its Drop
                    // uses the same API, and no subsequent fallible step can leak it.
                    std::mem::forget(locale);
                    Ok(Self {
                        api,
                        handle,
                        compare,
                        _local: std::marker::PhantomData,
                    })
                }

                pub(in crate::localization) fn compare(
                    &self,
                    left: &str,
                    right: &str,
                ) -> Result<std::cmp::Ordering, E> {
                    let wide = |text: &str| -> Vec<i32> {
                        text.chars()
                            .map(|character| character as i32)
                            .chain([0])
                            .collect()
                    };
                    let (left, right) = (wide(left), wide(right));
                    // SAFETY: Both owned arrays hold valid scalars plus a terminator, live for the
                    // call; libc retains none. The private locale is never installed or shared.
                    let result =
                        unsafe { (self.compare)(left.as_ptr(), right.as_ptr(), self.handle) };
                    Ok(result.cmp(&0))
                }
            }
        }
    }
}
