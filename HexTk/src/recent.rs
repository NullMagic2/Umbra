/*
Module: hex_toolkit.recent
Purpose: Own recent-resource metadata, manager state and model-backed choosers.
Created: 2026-10-25
Architecture: RecentInfo snapshots feed explicit manager and caller-loop XBEL storage.
Shared chooser policy drives a scrolled TreeView with filter combo and context menu, a
dialog and placeholder-anchored MenuItem rows that reload on manager and policy changes.
Registration defaults borrow GdkProgram authority instead of process-global names.
Filename display borrows shared locale codecs without changing native path bytes.
File workers own I/O outcomes; native popup lifecycle is separate.
GTK URI/name/age semantics follow gtkrecentmanager.c and GBookmark exec expansion.
*/

use crate::box_layout::BoxOrientation;
use crate::column_store::{ColumnListStore, ColumnType, ColumnValue};
use crate::file_filter::{
    FilterMimeDatabase, FilterMimeSnapshot, RecentFilter, RecentFilterFlags, RecentFilterInfo,
};
use crate::icon_theme::{IconLookupFlags, IconTheme, IconThemeError};
use crate::image::{ImageGicon, ImagePixels};
use crate::localization::{FilenameCharsets, LocaleError, RuntimeCharset};
use crate::signal::{HandlerId, NotifySignal, PropertyNotify, Signal};
use crate::widget::WidgetState;
use crate::widget_box::WidgetBox;
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

const SECONDS_PER_DAY: i128 = 86_400;
const DEFAULT_MIME_TYPE: &str = "application/octet-stream";
const RECENT_DIALOG_CONTENT_SPACING: i16 = 2;
const RECENT_NAME_COLUMN: usize = 0;
const RECENT_URI_COLUMN: usize = 1;
const RECENT_TIP_COLUMN: usize = 2;
const RECENT_ICON_COLUMN: usize = 3;
const RECENT_APPEND_POSITION: i32 = -1;
const RECENT_APP_FILE_ARGUMENT: &str = " %f";

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RecentError {
    InteriorNul,
    EmptyApplication,
    ApplicationIdentityRequired,
    DuplicateApplication,
    InvalidFileUri,
    NonUtf8Filename,
    FilenameEncoding(LocaleError),
    UnknownApplication(String),
    DefaultApplicationProviderRequired,
}

impl fmt::Display for RecentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "recent resource error: {self:?}")
    }
}

impl Error for RecentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::FilenameEncoding(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum RecentIconError {
    InvalidSize,
    Theme(IconThemeError),
}

impl fmt::Display for RecentIconError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "recent icon error: {self:?}")
    }
}

impl Error for RecentIconError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidSize => None,
            Self::Theme(error) => Some(error),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentData {
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub mime_type: String,
    pub app_name: String,
    pub app_exec: String,
    pub groups: Vec<String>,
    pub is_private: bool,
}

/// A shared program authority supplies the fallback for empty registration fields.
/// Resolving defaults does no file access, command execution or global registration.
#[derive(Clone)]
pub struct RecentApplicationDefaults {
    program: crate::gdk_program::GdkProgram,
    application_name: Option<String>,
}

impl RecentApplicationDefaults {
    pub fn new(
        program: &crate::gdk_program::GdkProgram,
        application_name: Option<&str>,
    ) -> Result<Self, RecentError> {
        if let Some(name) = application_name {
            check_text(name)?;
        }
        Ok(Self {
            program: program.clone(),
            application_name: application_name.map(str::to_owned),
        })
    }

    fn resolve(&self, source: &RecentData) -> Result<RecentData, RecentError> {
        let program = self.program.snapshot().program_name;
        let program = program.as_deref().filter(|name| !name.is_empty());
        let application = self.program.get_application_name();
        let mut data = source.clone();
        if data.app_name.is_empty() {
            // g_get_application_name: the program's localized name, else its program name.
            data.app_name = self
                .application_name
                .as_deref()
                .or(application.as_deref())
                .filter(|name| !name.is_empty())
                .ok_or(RecentError::ApplicationIdentityRequired)?
                .to_owned();
        }
        if data.app_exec.is_empty() {
            let program = program.ok_or(RecentError::ApplicationIdentityRequired)?;
            data.app_exec = format!("{program} %u");
        }
        validate_data(&data)?;
        Ok(data)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentApplication {
    pub name: String,
    pub command: String,
    pub count: u32,
    pub stamp: i64,
}

impl RecentApplication {
    pub fn from_template(
        name: &str,
        template: &str,
        uri: &str,
        count: u32,
        stamp: i64,
    ) -> Result<Self, RecentError> {
        check_text(name)?;
        check_text(template)?;
        check_text(uri)?;
        if name.is_empty() {
            return Err(RecentError::EmptyApplication);
        }
        let mut command = String::new();
        let mut chars = template.chars();
        while let Some(ch) = chars.next() {
            if ch != '%' {
                command.push(ch);
                continue;
            }
            match chars.next() {
                Some('u' | 'U') => command.push_str(uri),
                Some('f' | 'F') => {
                    let filename = decode_file_uri(uri)?;
                    let filename =
                        std::str::from_utf8(&filename).map_err(|_| RecentError::NonUtf8Filename)?;
                    command.push_str(filename);
                }
                Some(value) => command.push(value),
                None => break,
            }
        }
        Ok(Self {
            name: name.to_owned(),
            command,
            count,
            stamp,
        })
    }
}

struct RecentApplicationExpansion {
    value: RecentApplication,
    available: bool,
}

fn expand_recent_registration(
    name: &str,
    template: &str,
    uri: &str,
    count: u32,
    stamp: i64,
) -> Result<RecentApplicationExpansion, RecentError> {
    match RecentApplication::from_template(name, template, uri, count, stamp) {
        Ok(value) => Ok(RecentApplicationExpansion {
            value,
            available: true,
        }),
        Err(RecentError::InvalidFileUri | RecentError::NonUtf8Filename) => {
            Ok(RecentApplicationExpansion {
                value: RecentApplication {
                    name: name.to_owned(),
                    command: template.to_owned(),
                    count,
                    stamp,
                },
                available: false,
            })
        }
        Err(error) => Err(error),
    }
}

/// Application commands are launch templates, never implicit shell execution. Providers resolve
/// desktop defaults explicitly; the core cannot infer MIME registry entries or theme icons.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentAppInfo {
    pub name: String,
    pub command: String,
    pub supports_uris: bool,
}

impl RecentAppInfo {
    pub fn supports_files(&self) -> bool {
        self.command.contains("%f") || self.command.contains("%F")
    }

    /// Mirrors the desktop command's first-space-delimited binary metadata;
    /// this is not shell parsing or proof that an executable is installed.
    pub fn executable(&self) -> &str {
        self.command
            .trim_start_matches(' ')
            .split(' ')
            .next()
            .unwrap_or("")
    }
}

pub trait RecentAppProvider {
    fn default_for_mime(&self, mime_type: &str) -> Result<Option<RecentAppInfo>, RecentError>;
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentMetadata {
    pub uri: String,
    pub display_name: Option<String>,
    pub description: Option<String>,
    pub mime_type: Option<String>,
    pub added: i64,
    pub modified: i64,
    pub visited: i64,
    pub applications: Vec<RecentApplication>,
    pub groups: Vec<String>,
    pub is_private: bool,
}

/// Registration order is preserved and the latest registered application wins equal last-used
/// times (GTK). Clones share one snapshot; unexpandable filename commands keep their template.
#[derive(Clone, Debug)]
pub struct RecentInfo {
    metadata: Arc<RecentMetadata>,
    application_templates: Arc<std::collections::BTreeMap<String, String>>,
    unavailable_applications: Arc<std::collections::BTreeSet<String>>,
    filename_runtime: RuntimeCharset,
    display_name_cache: Arc<Mutex<Option<String>>>,
}

impl RecentInfo {
    pub fn new(metadata: &RecentMetadata) -> Result<Self, RecentError> {
        validate_metadata(metadata)?;
        Ok(Self {
            metadata: Arc::new(metadata.clone()),
            application_templates: Arc::new(std::collections::BTreeMap::new()),
            unavailable_applications: Arc::new(std::collections::BTreeSet::new()),
            filename_runtime: RuntimeCharset::default(),
            display_name_cache: Arc::new(Mutex::new(None)),
        })
    }

    pub fn from_data(uri: &str, data: &RecentData, now: i64) -> Result<Self, RecentError> {
        check_text(uri)?;
        validate_data(data)?;
        let expansion = expand_recent_registration(&data.app_name, &data.app_exec, uri, 1, now)?;
        let mut groups = Vec::new();
        for group in &data.groups {
            if !group.is_empty() && !groups.contains(group) {
                groups.push(group.clone());
            }
        }
        let mut info = Self::new(&RecentMetadata {
            uri: uri.to_owned(),
            display_name: data.display_name.clone(),
            description: data.description.clone(),
            mime_type: Some(data.mime_type.clone()),
            added: now,
            modified: now,
            visited: now,
            applications: vec![expansion.value],
            groups,
            is_private: data.is_private,
        })?;
        Arc::make_mut(&mut info.application_templates)
            .insert(data.app_name.clone(), data.app_exec.clone());
        if !expansion.available {
            Arc::make_mut(&mut info.unavailable_applications).insert(data.app_name.clone());
        }
        Ok(info)
    }

    pub fn registered(&self, data: &RecentData, now: i64) -> Result<Self, RecentError> {
        validate_data(data)?;
        let mut next = (*self.metadata).clone();
        let old = next
            .applications
            .iter()
            .position(|app| app.name == data.app_name);
        let count = old.map_or(1, |index| next.applications[index].count.wrapping_add(1));
        let expansion =
            expand_recent_registration(&data.app_name, &data.app_exec, &next.uri, count, now)?;
        if let Some(index) = old {
            next.applications[index] = expansion.value;
        } else {
            next.applications.insert(0, expansion.value);
        }
        if let Some(name) = &data.display_name {
            next.display_name = Some(name.clone());
        }
        if let Some(description) = &data.description {
            next.description = Some(description.clone());
        }
        next.mime_type = Some(data.mime_type.clone());
        next.modified = now;
        next.is_private = data.is_private;
        for group in &data.groups {
            if !group.is_empty() && !next.groups.contains(group) {
                next.groups.push(group.clone());
            }
        }
        let mut info = Self::new(&next)?;
        info.application_templates = self.application_templates.clone();
        info.unavailable_applications = self.unavailable_applications.clone();
        info.filename_runtime = self.filename_runtime.clone();
        if expansion.available {
            Arc::make_mut(&mut info.unavailable_applications).remove(&data.app_name);
        } else {
            Arc::make_mut(&mut info.unavailable_applications).insert(data.app_name.clone());
        }
        Arc::make_mut(&mut info.application_templates)
            .insert(data.app_name.clone(), data.app_exec.clone());
        Ok(info)
    }

    fn with_uri(&self, uri: &str, modified: i64) -> Result<Self, RecentError> {
        let mut metadata = self.metadata().clone();
        metadata.uri = uri.to_owned();
        metadata.modified = modified;
        let mut unavailable = (*self.unavailable_applications).clone();
        for application in &mut metadata.applications {
            if let Some(template) = self.application_templates.get(&application.name) {
                let expansion = expand_recent_registration(
                    &application.name,
                    template,
                    uri,
                    application.count,
                    application.stamp,
                )?;
                if expansion.available {
                    unavailable.remove(&application.name);
                } else {
                    unavailable.insert(application.name.clone());
                }
                *application = expansion.value;
            }
        }
        let mut info = Self::new(&metadata)?;
        info.application_templates = self.application_templates.clone();
        info.unavailable_applications = Arc::new(unavailable);
        info.filename_runtime = self.filename_runtime.clone();
        Ok(info)
    }

    pub fn metadata(&self) -> &RecentMetadata {
        &self.metadata
    }

    pub fn with_filename_runtime(&self, runtime: &RuntimeCharset) -> Self {
        let mut info = self.clone();
        info.bind_filename_runtime(runtime);
        info
    }

    fn bind_filename_runtime(&mut self, runtime: &RuntimeCharset) {
        if !self.filename_runtime.shares_authority(runtime) {
            self.filename_runtime = runtime.clone();
            self.display_name_cache = Arc::new(Mutex::new(None));
        }
    }

    pub fn get_uri(&self) -> &str {
        &self.metadata.uri
    }

    pub fn get_display_name(&self) -> String {
        if let Some(name) = &self.metadata.display_name {
            return name.clone();
        }
        if let Some(name) = self
            .display_name_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
        {
            return name.clone();
        }
        let name = self.get_short_name();
        self.display_name_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(name)
            .clone()
    }

    pub fn get_display_name_with_charsets(
        &self,
        charsets: &FilenameCharsets,
    ) -> Result<String, RecentError> {
        match &self.metadata.display_name {
            Some(name) => Ok(name.clone()),
            None => self.get_short_name_with_charsets(charsets),
        }
    }

    pub fn get_description(&self) -> Option<&str> {
        self.metadata.description.as_deref()
    }

    pub fn get_mime_type(&self) -> &str {
        self.metadata
            .mime_type
            .as_deref()
            .unwrap_or(DEFAULT_MIME_TYPE)
    }

    pub fn get_gicon(&self, database: &FilterMimeDatabase) -> Option<ImageGicon> {
        let mime = self.metadata.mime_type.as_deref()?;
        Some(ImageGicon::Themed(
            database
                .icon_names(mime)
                .into_iter()
                .map(Arc::<str>::from)
                .collect::<Vec<_>>()
                .into(),
        ))
    }

    // Theme/database services are explicit. A MIME lookup or decode failure uses
    // the literal source fallback; unavailable fallback pixels remain an error.
    pub fn get_icon(
        &self,
        size: i32,
        database: &FilterMimeDatabase,
        theme: &IconTheme,
    ) -> Result<Arc<ImagePixels>, RecentIconError> {
        if size <= 0 {
            return Err(RecentIconError::InvalidSize);
        }
        let flags = IconLookupFlags {
            allow_builtin: true,
            ..IconLookupFlags::default()
        };
        if let Some(icon) = self.get_gicon(database) {
            match theme.lookup_by_gicon(&icon, size as u32, flags) {
                Ok(Some(info)) => {
                    if let Ok(pixels) = info.load_icon() {
                        return Ok(pixels);
                    }
                }
                Ok(None) | Err(_) => {}
            }
        }
        let fallback = if self.metadata.mime_type.as_deref() == Some("x-directory/normal") {
            "folder"
        } else {
            "text-x-generic"
        };
        theme
            .load_icon(fallback, size as u32, flags)
            .map_err(RecentIconError::Theme)
    }

    pub fn get_added(&self) -> i64 {
        self.metadata.added
    }

    pub fn get_modified(&self) -> i64 {
        self.metadata.modified
    }

    pub fn get_visited(&self) -> i64 {
        self.metadata.visited
    }

    pub fn get_private_hint(&self) -> bool {
        self.metadata.is_private
    }

    pub fn get_application_info(&self, name: &str) -> Option<&RecentApplication> {
        self.metadata
            .applications
            .iter()
            .find(|app| app.name == name && !self.unavailable_applications.contains(name))
    }

    pub fn get_applications(&self) -> Vec<String> {
        self.metadata
            .applications
            .iter()
            .filter(|app| !self.unavailable_applications.contains(&app.name))
            .map(|app| app.name.clone())
            .collect()
    }

    pub fn has_application(&self, name: &str) -> bool {
        self.get_application_info(name).is_some()
    }

    pub fn get_groups(&self) -> Vec<String> {
        self.metadata.groups.clone()
    }

    pub fn has_group(&self, group: &str) -> bool {
        self.metadata
            .groups
            .iter()
            .any(|candidate| candidate == group)
    }

    /// GTK keeps applications newest registration first and the first wins a tie, so here
    /// (registration order) the latest registered of the tied applications wins.
    pub fn last_application(&self) -> Option<&str> {
        let mut stamp = -1;
        let mut name = None;
        for application in &self.metadata.applications {
            if !self.unavailable_applications.contains(&application.name)
                && (application.stamp > stamp || (name.is_some() && application.stamp == stamp))
            {
                stamp = application.stamp;
                name = Some(application.name.as_str());
            }
        }
        name
    }

    pub fn is_local(&self) -> bool {
        self.get_uri()
            .get(..6)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:/"))
    }

    pub fn matches(&self, other: &Self) -> bool {
        self.get_uri() == other.get_uri()
    }

    pub fn get_age_at(&self, now: i64) -> i32 {
        let days = (i128::from(now) - i128::from(self.get_modified())) / SECONDS_PER_DAY;
        days.clamp(i128::from(i32::MIN), i128::from(i32::MAX)) as i32
    }

    pub fn get_age(&self) -> i32 {
        let now = match SystemTime::now().duration_since(UNIX_EPOCH) {
            Ok(value) => value.as_secs().min(i64::MAX as u64) as i64,
            Err(error) => -(error.duration().as_secs().min(i64::MAX as u64) as i64),
        };
        self.get_age_at(now)
    }

    pub fn local_path(&self) -> Result<PathBuf, RecentError> {
        let bytes = decode_file_uri(self.get_uri())?;
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            Ok(std::ffi::OsString::from_vec(bytes).into())
        }
        #[cfg(not(unix))]
        {
            String::from_utf8(bytes)
                .map(PathBuf::from)
                .map_err(|_| RecentError::NonUtf8Filename)
        }
    }

    pub fn exists(&self) -> bool {
        self.local_path()
            .is_ok_and(|path| std::fs::metadata(path).is_ok())
    }

    pub fn get_short_name(&self) -> String {
        let charsets = self
            .filename_runtime
            .filename_charsets()
            .unwrap_or_else(|_| FilenameCharsets::utf8());
        self.get_short_name_with_charsets(&charsets)
            .unwrap_or_else(|_| basename(self.get_uri()).to_owned())
    }

    /// A captured policy keeps chooser rows independent of later locale changes. Invalid filename
    /// bytes are repaired for display only; local_path keeps the original native bytes.
    pub fn get_short_name_with_charsets(
        &self,
        charsets: &FilenameCharsets,
    ) -> Result<String, RecentError> {
        if let Ok(filename) = decode_file_uri(self.get_uri()) {
            return charsets
                .display_name(filename_basename(&filename))
                .map_err(RecentError::FilenameEncoding);
        }
        let uri = self.get_uri();
        let prefix_len = uri
            .bytes()
            .take_while(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
            .count();
        let has_scheme = uri.as_bytes().get(prefix_len) == Some(&b':')
            && !(cfg!(windows) && prefix_len == 1 && uri.as_bytes()[0].is_ascii_alphabetic());
        let (scheme, rest) = if has_scheme {
            (
                uri[..prefix_len].to_ascii_lowercase(),
                &uri[prefix_len + 1..],
            )
        } else {
            ("file".to_owned(), uri)
        };
        let name = charsets
            .display_name(filename_basename(rest.as_bytes()))
            .map_err(RecentError::FilenameEncoding)?;
        Ok(format!("{scheme}: {name}"))
    }

    pub fn get_uri_display(&self) -> Option<String> {
        if !self.is_local() {
            return Some(self.get_uri().to_owned());
        }
        let charsets = self.filename_runtime.filename_charsets().ok()?;
        self.get_uri_display_with_charsets(&charsets).ok()
    }

    pub fn get_uri_display_with_charsets(
        &self,
        charsets: &FilenameCharsets,
    ) -> Result<String, RecentError> {
        if self.is_local() {
            charsets
                .to_utf8(&decode_file_uri(self.get_uri())?)
                .map_err(RecentError::FilenameEncoding)
        } else {
            Ok(self.get_uri().to_owned())
        }
    }

    /// Named applications produce a fresh file-accepting command template;
    /// empty names use the MIME default. No launch, shell expansion or executable lookup.
    pub fn create_app_info(
        &self,
        app_name: Option<&str>,
        provider: Option<&dyn RecentAppProvider>,
    ) -> Result<RecentAppInfo, RecentError> {
        match app_name.filter(|name| !name.is_empty()) {
            Some(name) => {
                check_text(name)?;
                let app = self
                    .get_application_info(name)
                    .ok_or_else(|| RecentError::UnknownApplication(name.to_owned()))?;
                let command = format!("{}{RECENT_APP_FILE_ARGUMENT}", app.command);
                let supports_uris = command.contains("%u") || command.contains("%U");
                Ok(RecentAppInfo {
                    name: app.name.clone(),
                    command,
                    supports_uris,
                })
            }
            None => {
                let mime = self
                    .metadata
                    .mime_type
                    .as_deref()
                    .ok_or(RecentError::DefaultApplicationProviderRequired)?;
                let provider = provider.ok_or(RecentError::DefaultApplicationProviderRequired)?;
                let info = provider
                    .default_for_mime(mime)?
                    .filter(|info| info.supports_uris)
                    .ok_or(RecentError::DefaultApplicationProviderRequired)?;
                check_text(&info.name)?;
                check_text(&info.command)?;
                Ok(info)
            }
        }
    }
}

fn validate_data(data: &RecentData) -> Result<(), RecentError> {
    let fields = [
        data.display_name.as_deref(),
        data.description.as_deref(),
        Some(data.mime_type.as_str()),
        Some(data.app_name.as_str()),
        Some(data.app_exec.as_str()),
    ];
    fields
        .into_iter()
        .flatten()
        .chain(data.groups.iter().map(String::as_str))
        .try_for_each(check_text)
}

fn validate_metadata(metadata: &RecentMetadata) -> Result<(), RecentError> {
    let admit = check_text;
    admit(&metadata.uri)?;
    for text in [
        metadata.display_name.as_deref(),
        metadata.description.as_deref(),
        metadata.mime_type.as_deref(),
    ]
    .into_iter()
    .flatten()
    {
        admit(text)?;
    }
    for (index, application) in metadata.applications.iter().enumerate() {
        if application.name.is_empty() {
            return Err(RecentError::EmptyApplication);
        }
        if metadata.applications[..index]
            .iter()
            .any(|old| old.name == application.name)
        {
            return Err(RecentError::DuplicateApplication);
        }
        admit(&application.name)?;
        admit(&application.command)?;
    }
    for group in &metadata.groups {
        admit(group)?;
    }
    Ok(())
}

fn check_text(text: &str) -> Result<(), RecentError> {
    if text.contains('\0') {
        return Err(RecentError::InteriorNul);
    }
    Ok(())
}

fn basename(path: &str) -> &str {
    std::str::from_utf8(filename_basename(path.as_bytes())).expect("UTF-8 basename boundary")
}

fn filename_basename(path: &[u8]) -> &[u8] {
    if path.is_empty() {
        return b".";
    }
    let separator = |byte: &u8| *byte == b'/' || (cfg!(windows) && *byte == b'\\');
    let root: &[u8] = if cfg!(windows) { b"\\" } else { b"/" };
    let end = path
        .iter()
        .rposition(|byte| !separator(byte))
        .map_or(0, |index| index + 1);
    let has_drive = cfg!(windows)
        && path.first().is_some_and(u8::is_ascii_alphabetic)
        && path.get(1) == Some(&b':');
    if end == 0 || (has_drive && end == 2) {
        return root;
    }
    let start = path[..end]
        .iter()
        .rposition(separator)
        .map_or(if has_drive { 2 } else { 0 }, |index| index + 1);
    &path[start..end]
}

fn decode_file_uri(uri: &str) -> Result<Vec<u8>, RecentError> {
    if !uri
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"))
    {
        return Err(RecentError::InvalidFileUri);
    }
    // Current GLib filename-URI behavior excludes query and fragment components.
    let mut path = uri[5..].split(['?', '#']).next().unwrap_or("");
    if let Some(authority) = path.strip_prefix("//") {
        let separator = authority.find('/').ok_or(RecentError::InvalidFileUri)?;
        let hostname = &authority[..separator];
        if !valid_hostname(hostname) {
            return Err(RecentError::InvalidFileUri);
        }
        path = &authority[separator..];
    }
    if !path.starts_with('/') {
        return Err(RecentError::InvalidFileUri);
    }
    let mut result = Vec::with_capacity(path.len());
    let bytes = path.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        let value = if bytes[index] == b'%' {
            let high = bytes
                .get(index + 1)
                .and_then(|value| (*value as char).to_digit(16));
            let low = bytes
                .get(index + 2)
                .and_then(|value| (*value as char).to_digit(16));
            let value = high
                .zip(low)
                .map(|(high, low)| ((high << 4) | low) as u8)
                .ok_or(RecentError::InvalidFileUri)?;
            if value == b'/' {
                return Err(RecentError::InvalidFileUri);
            }
            index += 3;
            value
        } else {
            let value = bytes[index];
            index += 1;
            value
        };
        if value == 0 {
            return Err(RecentError::InvalidFileUri);
        }
        result.push(value);
    }
    #[cfg(windows)]
    {
        for byte in &mut result {
            if *byte == b'/' {
                *byte = b'\\';
            }
        }
        if result.get(1).is_some_and(u8::is_ascii_alphabetic)
            && result
                .get(2)
                .is_some_and(|byte| matches!(*byte, b':' | b'|'))
        {
            result[2] = b':';
            result.remove(0);
        }
    }
    Ok(result)
}

fn valid_hostname(hostname: &str) -> bool {
    if hostname.is_empty() {
        return true;
    }
    let hostname = hostname.strip_suffix('.').unwrap_or(hostname);
    if !hostname
        .rsplit('.')
        .next()
        .and_then(|label| label.as_bytes().first())
        .is_some_and(u8::is_ascii_alphabetic)
    {
        return false;
    }
    hostname.split('.').all(|label| {
        label
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    })
}

const DEFAULT_RECENT_CHOOSER_LIMIT: i32 = 20;
// GtkRecentChooserMenu's FALLBACK_ITEM_LIMIT and the gtk-recent-files-limit default.
const RECENT_MENU_LIMIT: i32 = 10;
const RECENT_FILES_LIMIT_FALLBACK: i64 = 50;
const DESTROYED_VIEW: &str = "the chooser's view was destroyed";

#[derive(Debug)]
pub enum RecentControlError {
    Storage(RecentStorageError),
    Metadata(RecentError),
    NotFound(String),
    Duplicate,
    InvalidValue,
    /// A view must be refreshed, or storage changed while an operation was pending.
    StaleOperation,
    UnsupportedSelectionMode,
    Widget(String),
}

impl fmt::Display for RecentControlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "recent control failed: {self:?}")
    }
}

impl Error for RecentControlError {}

impl From<RecentError> for RecentControlError {
    fn from(error: RecentError) -> Self {
        Self::Metadata(error)
    }
}

fn recent_widget_error(error: impl fmt::Display) -> RecentControlError {
    RecentControlError::Widget(error.to_string())
}

fn recent_combo_error(error: crate::combo_box::ComboTextError) -> RecentControlError {
    RecentControlError::Widget(format!("{error:?}"))
}

#[derive(Clone)]
pub struct RecentManagerChange {
    pub items: Vec<RecentInfo>,
}

struct RecentManagerState {
    revision: u64,
    items: Vec<RecentInfo>,
}

// Installs one changed emission's stop flag while its code runs, so stop_changed_emission
// reaches the innermost active emission.
struct RecentActiveEmission<'a> {
    stops: &'a RefCell<Vec<Rc<Cell<bool>>>>,
    stopped: Rc<Cell<bool>>,
}

impl<'a> RecentActiveEmission<'a> {
    fn begin(manager: &'a RecentManager, stopped: Rc<Cell<bool>>) -> Self {
        manager.0.changed_stops.borrow_mut().push(stopped.clone());
        Self {
            stops: &manager.0.changed_stops,
            stopped,
        }
    }
}

impl Drop for RecentActiveEmission<'_> {
    fn drop(&mut self) {
        self.stops
            .borrow_mut()
            .retain(|token| !Rc::ptr_eq(token, &self.stopped));
    }
}

struct RecentManagerInner {
    state: RefCell<RecentManagerState>,
    changed: Signal<RecentManagerChange>,
    changed_after: Signal<RecentManagerChange>,
    class: Rc<dyn RecentManagerClass>,
    services: RefCell<Option<Rc<RecentManagerServices>>>,
    application_defaults: RefCell<Option<RecentApplicationDefaults>>,
    content_type_query: RefCell<Option<RecentContentTypeQuery>>,
    changed_stops: RefCell<Vec<Rc<Cell<bool>>>>,
    filename_runtime: RuntimeCharset,
    notify: NotifySignal,
    /// GTK's priv->size: the size last published, which "size" notifications compare against.
    published_size: Cell<usize>,
}

/// Resolves a URI to its MIME type, standing in for the GIO standard::content-type query;
/// None means the query failed.
pub type RecentContentTypeQuery = Rc<dyn Fn(&str) -> Option<String>>;

/// Cloned recent-resource authority; the model constructor does no I/O, explicit open installs XBEL
/// persistence. RecentEnvironment owns a shared default manager without a process-global registry.
#[derive(Clone)]
pub struct RecentManager(Rc<RecentManagerInner>);

#[derive(Clone)]
pub struct WeakRecentManager(Weak<RecentManagerInner>);

impl WeakRecentManager {
    pub fn upgrade(&self) -> Option<RecentManager> {
        self.0.upgrade().map(RecentManager)
    }
}

impl Default for RecentManager {
    fn default() -> Self {
        Self::new()
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
        })
}

impl RecentManager {
    pub fn new() -> Self {
        Self::new_with_filename_runtime(&RuntimeCharset::default())
    }

    pub fn new_with_filename_runtime(runtime: &RuntimeCharset) -> Self {
        Self::with_parts(Vec::new(), runtime.clone(), None, None)
    }

    fn with_parts(
        items: Vec<RecentInfo>,
        filename_runtime: RuntimeCharset,
        services: Option<Rc<RecentManagerServices>>,
        class: Option<Rc<dyn RecentManagerClass>>,
    ) -> Self {
        Self(Rc::new(RecentManagerInner {
            state: RefCell::new(RecentManagerState { revision: 0, items }),
            changed: Signal::new(),
            changed_after: Signal::new(),
            class: class.unwrap_or_else(|| Rc::new(DefaultRecentManagerClass)),
            application_defaults: RefCell::new(None),
            content_type_query: RefCell::new(None),
            services: RefCell::new(services),
            changed_stops: RefCell::new(Vec::new()),
            filename_runtime,
            notify: NotifySignal::new(),
            published_size: Cell::new(0),
        }))
    }

    pub fn downgrade(&self) -> WeakRecentManager {
        WeakRecentManager(Rc::downgrade(&self.0))
    }

    pub fn same_manager(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Advances on every item commit; storage uses it to detect edits made during file I/O.
    pub fn revision(&self) -> u64 {
        self.0.state.borrow().revision
    }

    pub fn set_application_defaults(&self, defaults: Option<RecentApplicationDefaults>) {
        *self.0.application_defaults.borrow_mut() = defaults;
    }

    pub fn application_defaults(&self) -> Option<RecentApplicationDefaults> {
        self.0.application_defaults.borrow().clone()
    }

    pub fn size(&self) -> usize {
        self.0.state.borrow().items.len()
    }

    pub fn get_items(&self) -> Vec<RecentInfo> {
        self.0.state.borrow().items.iter().rev().cloned().collect()
    }

    pub fn has_item(&self, uri: &str) -> bool {
        self.0
            .state
            .borrow()
            .items
            .iter()
            .any(|info| info.get_uri() == uri)
    }

    pub fn lookup_item(&self, uri: &str) -> Result<RecentInfo, RecentControlError> {
        self.0
            .state
            .borrow()
            .items
            .iter()
            .find(|info| info.get_uri() == uri)
            .cloned()
            .ok_or_else(|| RecentControlError::NotFound(uri.to_owned()))
    }

    // Items are stored oldest first; get_items returns them most recent first. A new revision
    // marks content that did not come from this manager's own completed write.
    fn store_items(&self, items: impl IntoIterator<Item = RecentInfo>, new_revision: bool) {
        let mut state = self.0.state.borrow_mut();
        state.items = items
            .into_iter()
            .map(|mut item| {
                item.bind_filename_runtime(&self.0.filename_runtime);
                item
            })
            .collect();
        if new_revision {
            state.revision = state.revision.wrapping_add(1);
        }
    }

    // Data is committed before the change is scheduled; a scheduling failure is still returned.
    fn commit(&self, items: Vec<RecentInfo>) -> Result<(), RecentControlError> {
        self.store_items(items, true);
        self.publish_local_change()
    }

    fn publish_local_change(&self) -> Result<(), RecentControlError> {
        if let Some(services) = self.0.services.borrow().as_ref() {
            services.dirty.set(true);
        }
        self.queue_changed()
    }

    pub fn import_items(&self, items: &[RecentInfo]) -> Result<(), RecentControlError> {
        for (index, item) in items.iter().enumerate() {
            if items[..index].iter().any(|other| item.matches(other)) {
                return Err(RecentControlError::Duplicate);
            }
        }
        self.commit(items.iter().rev().cloned().collect())
    }

    pub fn add_full(
        &self,
        uri: &str,
        data: &RecentData,
        now: i64,
    ) -> Result<(), RecentControlError> {
        let enabled = self.0.services.borrow().as_ref().is_none_or(|services| {
            recent_setting_bool(services.settings.as_ref(), "gtk-recent-files-enabled", true)
        });
        validate_data(data)?;
        check_text(uri)?;
        if !enabled {
            return Ok(());
        }
        let prepared = if data.app_name.is_empty() || data.app_exec.is_empty() {
            Some(
                self.application_defaults()
                    .ok_or(RecentError::ApplicationIdentityRequired)?
                    .resolve(data)?,
            )
        } else {
            None
        };
        let data = prepared.as_ref().unwrap_or(data);
        let mut items = self.0.state.borrow().items.clone();
        if let Some(index) = items.iter().position(|item| item.get_uri() == uri) {
            items[index] = items[index].registered(data, now)?;
        } else {
            items.push(RecentInfo::from_data(uri, data, now)?);
        }
        self.commit(items)
    }

    pub fn set_content_type_query(&self, query: Option<RecentContentTypeQuery>) {
        drop(self.0.content_type_query.replace(query));
    }

    /// MIME from the content-type query (else application/octet-stream), name and "program %u"
    /// from registration defaults, no groups, not private. The query runs synchronously.
    pub fn add_item(&self, uri: &str) -> Result<(), RecentControlError> {
        check_text(uri)?;
        let query = self.0.content_type_query.borrow().clone();
        let mime_type = query
            .and_then(|query| query(uri))
            .filter(|mime| !mime.is_empty())
            .unwrap_or_else(|| DEFAULT_MIME_TYPE.to_owned());
        let data = RecentData {
            display_name: None,
            description: None,
            mime_type,
            app_name: String::new(),
            app_exec: String::new(),
            groups: Vec::new(),
            is_private: false,
        };
        self.add_full(uri, &data, unix_now())
    }

    pub fn remove_item(&self, uri: &str) -> Result<(), RecentControlError> {
        let mut items = self.0.state.borrow().items.clone();
        let index = items
            .iter()
            .position(|item| item.get_uri() == uri)
            .ok_or_else(|| RecentControlError::NotFound(uri.to_owned()))?;
        items.remove(index);
        self.commit(items)
    }

    pub fn move_item(&self, uri: &str, target: Option<&str>) -> Result<(), RecentControlError> {
        if let Some(target) = target {
            check_text(target)?;
        }
        let mut items = self.0.state.borrow().items.clone();
        let index = items
            .iter()
            .position(|item| item.get_uri() == uri)
            .ok_or_else(|| RecentControlError::NotFound(uri.to_owned()))?;
        let Some(target) = target.filter(|target| !target.is_empty()) else {
            items.remove(index);
            return self.commit(items);
        };
        if target == uri {
            return self.publish_local_change();
        }
        let moved = items[index].with_uri(target, unix_now())?;
        let other = items.iter().position(|item| item.get_uri() == target);
        items[index] = moved;
        if let Some(other) = other {
            items.remove(other);
        }
        self.commit(items)
    }

    /// Purging publishes size zero without a notification, as GTK's purge does.
    pub fn purge_items(&self) -> Result<i32, RecentControlError> {
        let size = i32::try_from(self.size()).unwrap_or(i32::MAX);
        if size != 0 {
            self.0.published_size.set(0);
            self.commit(Vec::new())?;
        }
        Ok(size)
    }

    pub fn connect_changed(&self, callback: impl Fn(&RecentManagerChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_changed_after(
        &self,
        callback: impl Fn(&RecentManagerChange) + 'static,
    ) -> HandlerId {
        self.0.changed_after.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler) || self.0.changed_after.disconnect(handler)
    }

    pub fn stop_changed_emission(&self) -> bool {
        self.0
            .changed_stops
            .borrow()
            .last()
            .is_some_and(|token| !token.replace(true))
    }

    pub fn block_changed(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.changed.set_blocked(handler, blocked)
            || self.0.changed_after.set_blocked(handler, blocked)
    }

    /// GObject "notify" (detail = one property name). Only "size" is ever notified: the
    /// construct-only "filename" never is.
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&PropertyNotify) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(detail, callback)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
    }

    // GTK's build_recent_items_list: "size" notifies when the count differs from the published
    // one. Default changed handling publishes; a class that never chains up publishes nothing.
    fn publish_size(&self) {
        let size = self.size();
        if self.0.published_size.replace(size) != size {
            self.0.notify.emit("size");
        }
    }

    // Ordinary then after handlers over the membership captured when the emission began.
    fn deliver_changed(&self, normal: &[HandlerId], after: &[HandlerId], stopped: &Rc<Cell<bool>>) {
        let _active = RecentActiveEmission::begin(self, stopped.clone());
        let event = RecentManagerChange {
            items: self.get_items(),
        };
        for (signal, ids) in [(&self.0.changed, normal), (&self.0.changed_after, after)] {
            if stopped.get() {
                return;
            }
            signal.emit_in(&event, ids, |_, ()| false, || stopped.get());
        }
    }

    /// Runs the class changed handler (persistence for opened managers), then the signal.
    pub async fn emit_changed(&self) -> Result<(), RecentControlError> {
        let normal = self.0.changed.snapshot_ids();
        let after = self.0.changed_after.snapshot_ids();
        let stopped = Rc::new(Cell::new(false));
        let class = self.0.class.clone();
        let future = {
            let _active = RecentActiveEmission::begin(self, stopped.clone());
            class.changed(self)
        };
        let result = RecentClassFuture {
            future,
            manager: self,
            stopped: stopped.clone(),
        }
        .await;
        self.deliver_changed(&normal, &after, &stopped);
        result
    }
}

// Polls the class future with its emission's stop flag installed.
struct RecentClassFuture<'a> {
    future: RecentManagerClassFuture<'a>,
    manager: &'a RecentManager,
    stopped: Rc<Cell<bool>>,
}

impl std::future::Future for RecentClassFuture<'_> {
    type Output = Result<(), RecentControlError>;

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let _active = RecentActiveEmission::begin(self.manager, self.stopped.clone());
        self.future.as_mut().poll(context)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecentSortType {
    None,
    Mru,
    Lru,
    Custom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecentChooserProperty {
    Filter,
    Limit,
    LocalOnly,
    SelectMultiple,
    ShowIcons,
    ShowNotFound,
    ShowPrivate,
    ShowTips,
    SortType,
}

#[derive(Clone)]
pub enum RecentChooserValue {
    Filter(Option<RecentFilter>),
    Integer(i32),
    Boolean(bool),
    SortType(RecentSortType),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RecentChooserSettings {
    pub limit: i32,
    pub local_only: bool,
    pub select_multiple: bool,
    pub show_icons: bool,
    pub show_not_found: bool,
    pub show_private: bool,
    pub show_tips: bool,
    pub sort_type: RecentSortType,
}

impl Default for RecentChooserSettings {
    fn default() -> Self {
        Self {
            limit: DEFAULT_RECENT_CHOOSER_LIMIT,
            local_only: true,
            select_multiple: false,
            show_icons: true,
            show_not_found: true,
            show_private: false,
            show_tips: false,
            sort_type: RecentSortType::None,
        }
    }
}

pub type RecentSortFunc = Rc<dyn Fn(&RecentInfo, &RecentInfo) -> Ordering>;

#[derive(Clone)]
pub struct RecentSelectionChange {
    pub uris: Vec<String>,
    pub current_uri: Option<String>,
}

#[derive(Clone)]
pub struct RecentChooserChange {
    pub property: RecentChooserProperty,
    pub settings: RecentChooserSettings,
}

pub trait RecentChooserClass {
    fn get_recent_manager(&self, chooser: &RecentChooser) -> RecentManager {
        chooser.0.manager.clone()
    }

    fn get_items(&self, chooser: &RecentChooser) -> Result<Vec<RecentInfo>, RecentControlError> {
        chooser.get_items_default()
    }

    fn get_current_uri(&self, chooser: &RecentChooser) -> Option<String> {
        chooser.current_uri_default()
    }

    fn add_filter(
        &self,
        chooser: &RecentChooser,
        filter: &RecentFilter,
    ) -> Result<(), RecentControlError> {
        chooser.add_filter_default(filter)
    }

    fn remove_filter(
        &self,
        chooser: &RecentChooser,
        filter: &RecentFilter,
    ) -> Result<(), RecentControlError> {
        chooser.remove_filter_default(filter)
    }

    fn list_filters(&self, chooser: &RecentChooser) -> Vec<RecentFilter> {
        chooser.0.state.borrow().filters.clone()
    }

    fn set_sort_func(
        &self,
        chooser: &RecentChooser,
        sort: Option<RecentSortFunc>,
    ) -> Result<(), RecentControlError> {
        chooser.set_sort_func_default(sort)
    }

    fn select_uri(&self, chooser: &RecentChooser, uri: &str) -> Result<(), RecentControlError> {
        chooser.select_uri_default(uri, false)
    }

    fn set_current_uri(
        &self,
        chooser: &RecentChooser,
        uri: &str,
    ) -> Result<(), RecentControlError> {
        chooser.select_uri_default(uri, true)
    }

    fn unselect_uri(&self, chooser: &RecentChooser, uri: &str) -> Result<(), RecentControlError> {
        chooser.unselect_uri_default(uri)
    }

    fn select_all(&self, chooser: &RecentChooser) -> Result<(), RecentControlError> {
        chooser.select_all_default()
    }

    fn unselect_all(&self, chooser: &RecentChooser) -> Result<(), RecentControlError> {
        chooser.replace_selection(Vec::new());
        Ok(())
    }

    fn selection_changed(&self, _chooser: &RecentChooser, _event: &RecentSelectionChange) {}

    fn item_activated(&self, _chooser: &RecentChooser, _uri: &str) {}
}

struct DefaultRecentChooserClass;

impl RecentChooserClass for DefaultRecentChooserClass {}

struct RecentChooserState {
    settings: RecentChooserSettings,
    filters: Vec<RecentFilter>,
    current_filter: Option<RecentFilter>,
    selected: Vec<String>,
    cursor: Option<String>,
    sort: Option<RecentSortFunc>,
    // set_limit was called: a view's own default limit no longer applies.
    limit_set: bool,
    // The owning view widget was destroyed: terminal destroy refuses every write.
    retired: bool,
}

struct RecentChooserInner {
    state: RefCell<RecentChooserState>,
    manager: RecentManager,
    mime: RefCell<FilterMimeDatabase>,
    mime_changed: Signal<()>,
    class: Rc<dyn RecentChooserClass>,
    manager_handler: Cell<Option<HandlerId>>,
    menus: RefCell<Vec<Weak<RecentMenuInner>>>,
    selection_changed: Signal<RecentSelectionChange>,
    activated: Signal<String>,
    view_changed: Signal<RecentChooserChange>,
    changed: Signal<RecentChooserChange>,
    filters_changed: Signal<()>,
}

impl Drop for RecentChooserInner {
    fn drop(&mut self) {
        if let Some(handler) = self.manager_handler.take() {
            self.manager.disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct RecentChooser(Rc<RecentChooserInner>);

#[derive(Clone)]
pub struct WeakRecentChooser(Weak<RecentChooserInner>);

impl WeakRecentChooser {
    pub fn upgrade(&self) -> Option<RecentChooser> {
        self.0.upgrade().map(RecentChooser)
    }
}

fn same_filter(a: Option<&RecentFilter>, b: Option<&RecentFilter>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => a.same_filter(b),
        _ => false,
    }
}

impl RecentChooser {
    pub fn new(manager: &RecentManager, mime: FilterMimeDatabase) -> Self {
        Self::with_class(manager, mime, Rc::new(DefaultRecentChooserClass))
    }

    pub fn with_class(
        manager: &RecentManager,
        mime: FilterMimeDatabase,
        class: Rc<dyn RecentChooserClass>,
    ) -> Self {
        let chooser = Self(Rc::new(RecentChooserInner {
            state: RefCell::new(RecentChooserState {
                settings: RecentChooserSettings::default(),
                filters: Vec::new(),
                current_filter: None,
                selected: Vec::new(),
                cursor: None,
                sort: None,
                limit_set: false,
                retired: false,
            }),
            manager: manager.clone(),
            mime: RefCell::new(mime),
            mime_changed: Signal::new(),
            class,
            manager_handler: Cell::new(None),
            menus: RefCell::new(Vec::new()),
            selection_changed: Signal::new(),
            activated: Signal::new(),
            view_changed: Signal::new(),
            changed: Signal::new(),
            filters_changed: Signal::new(),
        }));
        let weak = chooser.downgrade();
        let handler = manager.connect_changed(move |_| {
            if let Some(chooser) = weak.upgrade() {
                let _ = chooser.reconcile_selection();
            }
        });
        chooser.0.manager_handler.set(Some(handler));
        chooser
    }

    fn live(&self) -> Result<(), RecentControlError> {
        if self.0.state.borrow().retired {
            return Err(RecentControlError::Widget(DESTROYED_VIEW.to_owned()));
        }
        Ok(())
    }

    // The owning view widget's destroy: GObject dispose drops every handler (pending ones of
    // an emission included) and the destroyed chooser refuses every later write.
    fn retire(&self) {
        self.0.state.borrow_mut().retired = true;
        let inner = &self.0;
        inner.selection_changed.disconnect_all();
        inner.activated.disconnect_all();
        inner.view_changed.disconnect_all();
        inner.changed.disconnect_all();
        inner.filters_changed.disconnect_all();
        inner.mime_changed.disconnect_all();
    }

    // A view's own limit (GtkRecentChooserMenu's 10, gtk-recent-files-limit on a widget
    // reload) replaces the default silently until set_limit is called.
    fn apply_default_limit(&self, limit: i32) {
        let mut state = self.0.state.borrow_mut();
        if !state.limit_set {
            state.settings.limit = limit;
        }
    }

    pub fn downgrade(&self) -> WeakRecentChooser {
        WeakRecentChooser(Rc::downgrade(&self.0))
    }

    /// Installs a new MIME database, reconciles the selection, then lets views refresh. No I/O.
    pub fn apply_mime_snapshot(
        &self,
        snapshot: &FilterMimeSnapshot,
    ) -> Result<(), RecentControlError> {
        *self.0.mime.borrow_mut() = snapshot.database.clone();
        self.reconcile_selection()?;
        self.0.mime_changed.emit(&());
        Ok(())
    }

    pub fn settings(&self) -> RecentChooserSettings {
        self.0.state.borrow().settings.clone()
    }

    pub fn get_recent_manager(&self) -> RecentManager {
        self.0.class.get_recent_manager(self)
    }

    pub fn get_limit(&self) -> i32 {
        self.0.state.borrow().settings.limit
    }

    pub fn get_local_only(&self) -> bool {
        self.0.state.borrow().settings.local_only
    }

    pub fn get_select_multiple(&self) -> bool {
        self.0.state.borrow().settings.select_multiple
    }

    pub fn get_show_icons(&self) -> bool {
        self.0.state.borrow().settings.show_icons
    }

    pub fn get_show_not_found(&self) -> bool {
        self.0.state.borrow().settings.show_not_found
    }

    pub fn get_show_private(&self) -> bool {
        self.0.state.borrow().settings.show_private
    }

    pub fn get_show_tips(&self) -> bool {
        self.0.state.borrow().settings.show_tips
    }

    pub fn get_sort_type(&self) -> RecentSortType {
        self.0.state.borrow().settings.sort_type
    }

    pub fn get_filter(&self) -> Option<RecentFilter> {
        self.0.state.borrow().current_filter.clone()
    }

    pub fn property(&self, property: RecentChooserProperty) -> RecentChooserValue {
        use RecentChooserProperty as P;
        use RecentChooserValue as V;
        let settings = self.settings();
        match property {
            P::Filter => V::Filter(self.get_filter()),
            P::Limit => V::Integer(settings.limit),
            P::LocalOnly => V::Boolean(settings.local_only),
            P::SelectMultiple => V::Boolean(settings.select_multiple),
            P::ShowIcons => V::Boolean(settings.show_icons),
            P::ShowNotFound => V::Boolean(settings.show_not_found),
            P::ShowPrivate => V::Boolean(settings.show_private),
            P::ShowTips => V::Boolean(settings.show_tips),
            P::SortType => V::SortType(settings.sort_type),
        }
    }

    pub fn set_property(
        &self,
        property: RecentChooserProperty,
        value: RecentChooserValue,
    ) -> Result<(), RecentControlError> {
        use RecentChooserProperty as P;
        use RecentChooserValue as V;
        match (property, value) {
            (P::Filter, V::Filter(value)) => self.set_filter(value.as_ref()),
            (P::Limit, V::Integer(value)) => self.set_limit(value),
            (P::LocalOnly, V::Boolean(value)) => self.set_local_only(value),
            (P::SelectMultiple, V::Boolean(value)) => self.set_select_multiple(value),
            (P::ShowIcons, V::Boolean(value)) => self.set_show_icons(value),
            (P::ShowNotFound, V::Boolean(value)) => self.set_show_not_found(value),
            (P::ShowPrivate, V::Boolean(value)) => self.set_show_private(value),
            (P::ShowTips, V::Boolean(value)) => self.set_show_tips(value),
            (P::SortType, V::SortType(value)) => self.set_sort_type(value),
            _ => Err(RecentControlError::InvalidValue),
        }
    }

    // Views apply presentation first, then ordinary observers run; item policy changes
    // reconcile the selection against the new item list.
    fn update(
        &self,
        property: RecentChooserProperty,
        edit: impl FnOnce(&mut RecentChooserSettings),
    ) -> Result<(), RecentControlError> {
        self.live()?;
        let settings = {
            let mut state = self.0.state.borrow_mut();
            let previous = state.settings.clone();
            edit(&mut state.settings);
            if state.settings == previous {
                return Ok(());
            }
            state.settings.clone()
        };
        let change = RecentChooserChange { property, settings };
        self.0.view_changed.emit(&change);
        self.0.changed.emit(&change);
        if matches!(
            property,
            RecentChooserProperty::ShowTips | RecentChooserProperty::ShowIcons
        ) {
            Ok(())
        } else {
            self.reconcile_selection()
        }
    }

    pub fn set_limit(&self, limit: i32) -> Result<(), RecentControlError> {
        if limit < -1 {
            return Err(RecentControlError::InvalidValue);
        }
        self.live()?;
        self.0.state.borrow_mut().limit_set = true;
        self.update(RecentChooserProperty::Limit, |state| state.limit = limit)
    }

    pub fn set_local_only(&self, value: bool) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::LocalOnly, |state| {
            state.local_only = value
        })
    }

    /// Menus support only single selection, as in GTK.
    pub fn set_select_multiple(&self, value: bool) -> Result<(), RecentControlError> {
        if self
            .0
            .menus
            .borrow()
            .iter()
            .any(|menu| menu.strong_count() != 0)
        {
            return Err(RecentControlError::UnsupportedSelectionMode);
        }
        self.update(RecentChooserProperty::SelectMultiple, |state| {
            state.select_multiple = value
        })
    }

    pub fn set_show_icons(&self, value: bool) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::ShowIcons, |state| {
            state.show_icons = value
        })
    }

    pub fn set_show_not_found(&self, value: bool) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::ShowNotFound, |state| {
            state.show_not_found = value
        })
    }

    pub fn set_show_private(&self, value: bool) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::ShowPrivate, |state| {
            state.show_private = value
        })
    }

    pub fn set_show_tips(&self, value: bool) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::ShowTips, |state| {
            state.show_tips = value
        })
    }

    pub fn set_sort_type(&self, value: RecentSortType) -> Result<(), RecentControlError> {
        self.update(RecentChooserProperty::SortType, |state| {
            state.sort_type = value
        })
    }

    pub fn connect_changed(&self, callback: impl Fn(&RecentChooserChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_selection_changed(
        &self,
        callback: impl Fn(&RecentSelectionChange) + 'static,
    ) -> HandlerId {
        self.0.selection_changed.connect(callback)
    }

    pub fn connect_mime_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.mime_changed.connect(callback)
    }

    pub fn connect_item_activated(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
            || self.0.view_changed.disconnect(handler)
            || self.0.selection_changed.disconnect(handler)
            || self.0.mime_changed.disconnect(handler)
            || self.0.activated.disconnect(handler)
            || self.0.filters_changed.disconnect(handler)
    }

    pub fn list_filters(&self) -> Vec<RecentFilter> {
        self.0.class.list_filters(self)
    }

    pub fn add_filter(&self, filter: &RecentFilter) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.add_filter(self, filter)
    }

    pub fn remove_filter(&self, filter: &RecentFilter) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.remove_filter(self, filter)
    }

    // The first added filter becomes current when no listed filter is current.
    fn add_filter_default(&self, filter: &RecentFilter) -> Result<(), RecentControlError> {
        let change = {
            let mut state = self.0.state.borrow_mut();
            if state.filters.iter().any(|item| item.same_filter(filter)) {
                return Err(RecentControlError::Duplicate);
            }
            state.filters.push(filter.clone());
            let change = !state
                .current_filter
                .as_ref()
                .is_some_and(|active| state.filters.iter().any(|item| item.same_filter(active)));
            if change {
                state.current_filter = Some(filter.clone());
            }
            change
        };
        self.0.filters_changed.emit(&());
        if change {
            self.filter_changed()?;
        }
        Ok(())
    }

    fn remove_filter_default(&self, filter: &RecentFilter) -> Result<(), RecentControlError> {
        let change = {
            let mut state = self.0.state.borrow_mut();
            let Some(index) = state
                .filters
                .iter()
                .position(|item| item.same_filter(filter))
            else {
                return Ok(());
            };
            state.filters.remove(index);
            let change = state
                .current_filter
                .as_ref()
                .is_some_and(|item| item.same_filter(filter));
            if change {
                state.current_filter = state.filters.first().cloned();
            }
            change
        };
        self.0.filters_changed.emit(&());
        if change {
            self.filter_changed()?;
        }
        Ok(())
    }

    /// With listed filters, the current filter must be one of them.
    pub fn set_filter(&self, filter: Option<&RecentFilter>) -> Result<(), RecentControlError> {
        self.live()?;
        {
            let mut state = self.0.state.borrow_mut();
            if same_filter(state.current_filter.as_ref(), filter) {
                // The filter property is not explicit-notify: an equal write still notifies.
                let change = RecentChooserChange {
                    property: RecentChooserProperty::Filter,
                    settings: state.settings.clone(),
                };
                drop(state);
                self.0.changed.emit(&change);
                return Ok(());
            }
            if let Some(filter) = filter {
                if !state.filters.is_empty()
                    && !state.filters.iter().any(|item| item.same_filter(filter))
                {
                    return Err(RecentControlError::InvalidValue);
                }
            }
            state.current_filter = filter.cloned();
        }
        self.filter_changed()
    }

    // Views reload for the new filter before ordinary observers see the notification.
    fn filter_changed(&self) -> Result<(), RecentControlError> {
        let change = RecentChooserChange {
            property: RecentChooserProperty::Filter,
            settings: self.settings(),
        };
        self.0.view_changed.emit(&change);
        self.0.changed.emit(&change);
        self.reconcile_selection()
    }

    pub fn set_sort_func(&self, sort: Option<RecentSortFunc>) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.set_sort_func(self, sort)
    }

    fn set_sort_func_default(
        &self,
        sort: Option<RecentSortFunc>,
    ) -> Result<(), RecentControlError> {
        self.0.state.borrow_mut().sort = sort;
        self.reconcile_selection()
    }

    /// GTK3's chooser utility gates locality/private/existence only with an active filter, and
    /// reverses the filter list. Kept as a compatibility quirk.
    fn get_items_default(&self) -> Result<Vec<RecentInfo>, RecentControlError> {
        let (settings, filter, sort) = {
            let state = self.0.state.borrow();
            (
                state.settings.clone(),
                state.current_filter.clone(),
                state.sort.clone(),
            )
        };
        if settings.limit == 0 {
            return Ok(Vec::new());
        }
        let mime = self.0.mime.borrow().clone();
        let mut items = self.get_recent_manager().get_items();
        if let Some(filter) = &filter {
            let needed = filter.get_needed();
            let mut accepted = Vec::new();
            for info in items {
                let display_name = info.get_display_name();
                let applications = info.get_applications();
                let groups = info.get_groups();
                let selected = filter.filter(
                    &RecentFilterInfo {
                        uri: Some(info.get_uri()),
                        display_name: needed
                            .contains(RecentFilterFlags::DISPLAY_NAME)
                            .then_some(display_name.as_str()),
                        mime_type: Some(info.get_mime_type()),
                        applications: needed
                            .contains(RecentFilterFlags::APPLICATION)
                            .then_some(applications.as_slice()),
                        groups: needed
                            .contains(RecentFilterFlags::GROUP)
                            .then_some(groups.as_slice()),
                        age: needed
                            .contains(RecentFilterFlags::AGE)
                            .then(|| info.get_age()),
                    },
                    &mime,
                );
                if selected
                    && (!settings.local_only || info.is_local())
                    && (settings.show_private || !info.get_private_hint())
                    && (settings.show_not_found || info.exists())
                {
                    accepted.push(info);
                }
            }
            accepted.reverse();
            items = accepted;
        }
        // Stable insertion sort: std sorts may panic on an inconsistent application comparator.
        let compare = |a: &RecentInfo, b: &RecentInfo| match settings.sort_type {
            RecentSortType::None => Ordering::Equal,
            RecentSortType::Mru => a.get_modified().cmp(&b.get_modified()).reverse(),
            RecentSortType::Lru => a.get_modified().cmp(&b.get_modified()),
            RecentSortType::Custom => sort.as_ref().map_or(Ordering::Equal, |sort| sort(a, b)),
        };
        for index in 1..items.len() {
            let mut cursor = index;
            while cursor > 0 && compare(&items[cursor - 1], &items[cursor]) == Ordering::Greater {
                items.swap(cursor - 1, cursor);
                cursor -= 1;
            }
        }
        if settings.limit >= 0 {
            items.truncate(settings.limit as usize);
        }
        Ok(items)
    }

    pub fn get_items(&self) -> Result<Vec<RecentInfo>, RecentControlError> {
        self.0.class.get_items(self)
    }

    pub fn get_uris(&self) -> Result<Vec<String>, RecentControlError> {
        Ok(self
            .get_items()?
            .iter()
            .map(|item| item.get_uri().to_owned())
            .collect())
    }

    fn current_uri_default(&self) -> Option<String> {
        let state = self.0.state.borrow();
        if state.settings.select_multiple {
            return None;
        }
        state
            .cursor
            .clone()
            .filter(|uri| state.selected.contains(uri))
    }

    pub fn get_current_uri(&self) -> Option<String> {
        self.0.class.get_current_uri(self)
    }

    pub fn get_current_item(&self) -> Result<Option<RecentInfo>, RecentControlError> {
        self.get_current_uri()
            .map(|uri| self.get_recent_manager().lookup_item(&uri))
            .transpose()
    }

    pub fn selected_uris(&self) -> Vec<String> {
        self.0.state.borrow().selected.clone()
    }

    pub fn select_uri(&self, uri: &str) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.select_uri(self, uri)
    }

    pub fn set_current_uri(&self, uri: &str) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.set_current_uri(self, uri)
    }

    pub fn unselect_uri(&self, uri: &str) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.unselect_uri(self, uri)
    }

    pub fn select_all(&self) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.select_all(self)
    }

    pub fn unselect_all(&self) -> Result<(), RecentControlError> {
        self.live()?;
        self.0.class.unselect_all(self)
    }

    fn emit_activated(&self, uri: &str) {
        self.0.activated.emit(&uri.to_owned());
        self.0.class.item_activated(self, uri);
    }

    fn select_uri_default(&self, uri: &str, activate: bool) -> Result<(), RecentControlError> {
        if !self.get_items()?.iter().any(|item| item.get_uri() == uri) {
            return Err(RecentControlError::NotFound(uri.to_owned()));
        }
        if activate {
            self.emit_activated(uri);
        }
        let mut selected = if self.get_select_multiple() {
            self.selected_uris()
        } else {
            Vec::new()
        };
        if !selected.iter().any(|item| item == uri) {
            selected.push(uri.to_owned());
        }
        self.replace_selection(selected);
        Ok(())
    }

    fn unselect_uri_default(&self, uri: &str) -> Result<(), RecentControlError> {
        let mut selected = self.selected_uris();
        selected.retain(|item| item != uri);
        self.replace_selection(selected);
        Ok(())
    }

    fn select_all_default(&self) -> Result<(), RecentControlError> {
        if self.get_select_multiple() {
            self.replace_selection(self.get_uris()?);
        }
        Ok(())
    }

    fn replace_selection(&self, selected: Vec<String>) {
        let event = {
            let mut state = self.0.state.borrow_mut();
            if state.selected == selected {
                return;
            }
            state.cursor = selected.last().cloned();
            state.selected = selected;
            RecentSelectionChange {
                uris: state.selected.clone(),
                current_uri: state.cursor.clone(),
            }
        };
        self.0.selection_changed.emit(&event);
        self.0.class.selection_changed(self, &event);
    }

    fn reconcile_selection(&self) -> Result<(), RecentControlError> {
        let allowed = self.get_uris()?;
        let mut selected = self.selected_uris();
        selected.retain(|uri| allowed.contains(uri));
        if !self.get_select_multiple() && selected.len() > 1 {
            let anchor = self.0.state.borrow().cursor.clone();
            selected.retain(|uri| anchor.as_ref() == Some(uri));
        }
        self.replace_selection(selected);
        Ok(())
    }
}

#[derive(Clone)]
pub struct RecentChooserRow {
    pub uri: String,
    pub info: RecentInfo,
    pub path: Rc<crate::tree_path::TreePath>,
}

const RECENT_CHOOSER_SPACING: i16 = 6;
const RECENT_FILTER_BOX_SPACING: i16 = 12;
const RECENT_FILTER_TOOLTIP: &str = "Select which type of documents are shown";
const RECENT_UNTITLED_FILTER: &str = "Untitled filter";
const RECENT_PANGO_ELLIPSIZE_END: i32 = 3;
const RECENT_ROUNDING: f64 = 0.5;
const RECENT_WORKAREA_NUMERATOR: i32 = 3;
const RECENT_WORKAREA_DENOMINATOR: i32 = 4;
const RECENT_BUSY_CURSOR: &str = "progress";
const RECENT_FALLBACK_ICON_SIZE: i32 = 16;
const RECENT_DEFAULT_SIZE_CHARS: i32 = 40;
const RECENT_DEFAULT_SIZE_LINES: i32 = 9;
const RECENT_COPY_LOCATION_LABEL: &str = "Copy _Location";
const RECENT_REMOVE_ITEM_LABEL: &str = "_Remove From List";
const RECENT_CLEAR_LIST_LABEL: &str = "_Clear List";
const RECENT_SHOW_PRIVATE_LABEL: &str = "Show _Private Resources";

// The GtkRecentChooserDefault popup: copy, remove, clear and the show-private toggle.
struct RecentContextMenu {
    menu: crate::menu::Menu,
    show_private: crate::menu::CheckMenuItem,
}

struct RecentChooserWidgetInner {
    chooser: RecentChooser,
    root: WidgetBox,
    scrolled: crate::scrolled_window::ScrolledWindow,
    tree: crate::tree_view::TreeView,
    icon_column: crate::tree_view_column::TreeViewColumn,
    icon_renderer: crate::cell_renderer::CellRendererPixbuf,
    meta_column: crate::tree_view_column::TreeViewColumn,
    filter_box: WidgetBox,
    filter_combo: crate::combo_box::ComboBoxText,
    popup: RecentContextMenu,
    rows: RefCell<Vec<RecentChooserRow>>,
    tree_error: RefCell<Option<RecentControlError>>,
    dirty: Cell<bool>,
    shown_filter_revision: Cell<Option<u64>>,
    syncing: Cell<bool>,
    chooser_handlers: RefCell<Vec<HandlerId>>,
    manager_handler: Cell<Option<HandlerId>>,
    load_task: RefCell<Option<(crate::context::MainContext, crate::context::TaskId)>>,
}

impl Drop for RecentChooserWidgetInner {
    fn drop(&mut self) {
        if let Some((context, task)) = self.load_task.get_mut().take() {
            context.cancel(task);
        }
        for handler in self.chooser_handlers.get_mut().drain(..) {
            self.chooser.disconnect(handler);
        }
        if let Some(handler) = self.manager_handler.take() {
            self.chooser.0.manager.disconnect_changed(handler);
        }
        self.popup.menu.widget().destroy();
        self.root.widget().destroy();
    }
}

/// GtkRecentChooserDefault: a framed scrolled TreeView of icon and name columns over the
/// chooser's items, a filter combo shown once filters exist and a context menu.
#[derive(Clone)]
pub struct RecentChooserWidget(Rc<RecentChooserWidgetInner>);

impl WidgetObject for RecentChooserWidget {
    fn widget_state(&self) -> WidgetState {
        self.0.root.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, crate::widget::WidgetError> {
        self.0.root.show_all_children()
    }
}

fn selection_mode(multiple: bool) -> crate::list_selection::ListSelectionMode {
    if multiple {
        crate::list_selection::ListSelectionMode::Multiple
    } else {
        crate::list_selection::ListSelectionMode::Single
    }
}

fn model_uri(
    model: &crate::column_store::ColumnModel,
    iter: &crate::column_store::ColumnIter,
    column: usize,
) -> Result<Option<String>, RecentControlError> {
    match model.get_value(iter, column).map_err(recent_widget_error)? {
        ColumnValue::String(text) => Ok(text),
        _ => Err(RecentControlError::InvalidValue),
    }
}

// recent_view_search_func: a row matches when its display name starts with the key bytes.
fn recent_search_mismatch(
    model: &crate::column_store::ColumnModel,
    _column: usize,
    key: &str,
    iter: &crate::column_store::ColumnIter,
) -> bool {
    match model_uri(model, iter, RECENT_NAME_COLUMN) {
        Ok(Some(name)) => !name.starts_with(key),
        _ => true,
    }
}

fn recent_tree_columns() -> Result<
    (
        crate::tree_view::TreeView,
        crate::tree_view_column::TreeViewColumn,
        crate::cell_renderer::CellRendererPixbuf,
        crate::tree_view_column::TreeViewColumn,
    ),
    RecentControlError,
> {
    let tree = crate::tree_view::TreeView::new().map_err(recent_widget_error)?;
    let icon_renderer = crate::cell_renderer::CellRendererPixbuf::new();
    icon_renderer
        .renderer()
        .set_property(
            "stock-size",
            crate::cell_renderer::CellValue::U32(crate::icon_set::IconSize::BUTTON.0 as u32),
        )
        .map_err(recent_widget_error)?;
    let icon_column =
        crate::tree_view_column::TreeViewColumn::new().map_err(recent_widget_error)?;
    icon_column.set_expand(false);
    icon_column.set_resizable(false);
    icon_column
        .pack_start(&icon_renderer.renderer(), false)
        .map_err(recent_widget_error)?;
    icon_column
        .add_attribute(&icon_renderer.renderer(), "gicon", RECENT_ICON_COLUMN)
        .map_err(recent_widget_error)?;
    tree.append_column(&icon_column)
        .map_err(recent_widget_error)?;
    let renderer = crate::cell_renderer::CellRendererText::new().renderer();
    renderer
        .set_property(
            "ellipsize",
            crate::cell_renderer::CellValue::I32(RECENT_PANGO_ELLIPSIZE_END),
        )
        .map_err(recent_widget_error)?;
    let meta_column =
        crate::tree_view_column::TreeViewColumn::new().map_err(recent_widget_error)?;
    meta_column.set_expand(true);
    meta_column
        .pack_start(&renderer, true)
        .map_err(recent_widget_error)?;
    meta_column
        .add_attribute(&renderer, "text", RECENT_NAME_COLUMN)
        .map_err(recent_widget_error)?;
    tree.append_column(&meta_column)
        .map_err(recent_widget_error)?;
    tree.set_headers_visible(false)
        .map_err(recent_widget_error)?;
    tree.set_enable_search(true);
    tree.set_search_column(RECENT_NAME_COLUMN as i32)
        .map_err(recent_widget_error)?;
    tree.set_search_equal_closure(Rc::new(recent_search_mismatch));
    tree.widget()
        .set_has_tooltip(true)
        .map_err(recent_widget_error)?;
    tree.widget()
        .set_visible(true)
        .map_err(recent_widget_error)?;
    Ok((tree, icon_column, icon_renderer, meta_column))
}

fn recent_context_menu()
-> Result<(RecentContextMenu, [crate::menu::MenuItem; 3]), RecentControlError> {
    use crate::menu::{CheckMenuItem, Menu, MenuEnvironment, MenuItem, SeparatorMenuItem};
    let menu = Menu::new(&MenuEnvironment::default()).map_err(recent_widget_error)?;
    let copy =
        MenuItem::new_with_mnemonic(RECENT_COPY_LOCATION_LABEL).map_err(recent_widget_error)?;
    let remove =
        MenuItem::new_with_mnemonic(RECENT_REMOVE_ITEM_LABEL).map_err(recent_widget_error)?;
    let clear =
        MenuItem::new_with_mnemonic(RECENT_CLEAR_LIST_LABEL).map_err(recent_widget_error)?;
    let show_private =
        CheckMenuItem::new_with_mnemonic(RECENT_SHOW_PRIVATE_LABEL).map_err(recent_widget_error)?;
    let first = SeparatorMenuItem::new().map_err(recent_widget_error)?;
    let second = SeparatorMenuItem::new().map_err(recent_widget_error)?;
    let items = [
        copy.clone(),
        first.menu_item(),
        remove.clone(),
        clear.clone(),
        second.menu_item(),
        show_private.item().clone(),
    ];
    for item in &items {
        item.widget()
            .set_visible(true)
            .map_err(recent_widget_error)?;
        menu.shell().append(item).map_err(recent_widget_error)?;
    }
    Ok((
        RecentContextMenu { menu, show_private },
        [copy, remove, clear],
    ))
}

impl RecentChooserWidget {
    pub async fn new(
        environment: &RecentEnvironment,
        mime: FilterMimeDatabase,
    ) -> Result<Self, RecentControlError> {
        let manager = environment.get_default().await?;
        let view = Self::new_for_manager(&manager, mime)?;
        view.widget()
            .set_settings(environment.0.settings.clone())
            .map_err(recent_widget_error)?;
        Ok(view)
    }

    pub fn new_for_manager(
        manager: &RecentManager,
        mime: FilterMimeDatabase,
    ) -> Result<Self, RecentControlError> {
        Self::from_chooser(RecentChooser::new(manager, mime))
    }

    pub fn from_chooser(chooser: RecentChooser) -> Result<Self, RecentControlError> {
        let root = WidgetBox::new(BoxOrientation::Vertical, RECENT_CHOOSER_SPACING);
        root.widget()
            .set_constructed_type("GtkRecentChooserWidget", "box");
        let scrolled =
            crate::scrolled_window::ScrolledWindow::new().map_err(recent_widget_error)?;
        scrolled
            .set_shadow_type(crate::frame::FrameShadowType::In)
            .map_err(recent_widget_error)?;
        let (tree, icon_column, icon_renderer, meta_column) = recent_tree_columns()?;
        scrolled
            .set_child(Some(OwnedWidget::new(tree.clone())))
            .map_err(recent_widget_error)?;
        scrolled
            .widget()
            .set_visible(true)
            .map_err(recent_widget_error)?;
        root.pack_start(OwnedWidget::new(scrolled.clone()), true, true, 0)
            .map_err(recent_widget_error)?;
        let filter_box = WidgetBox::new(BoxOrientation::Horizontal, RECENT_FILTER_BOX_SPACING);
        let filter_combo = crate::combo_box::ComboBoxText::new().map_err(recent_combo_error)?;
        filter_combo
            .widget()
            .set_tooltip_text(Some(RECENT_FILTER_TOOLTIP))
            .map_err(recent_widget_error)?;
        filter_combo
            .widget()
            .set_visible(true)
            .map_err(recent_widget_error)?;
        filter_box
            .pack_end(OwnedWidget::new(filter_combo.clone()), false, false, 0)
            .map_err(recent_widget_error)?;
        filter_box
            .widget()
            .set_no_show_all(true)
            .map_err(recent_widget_error)?;
        root.pack_end(OwnedWidget::new(filter_box.clone()), false, false, 0)
            .map_err(recent_widget_error)?;
        let (popup, [copy, remove, clear]) = recent_context_menu()?;
        popup
            .menu
            .attach_to_widget(&tree.widget(), None)
            .map_err(recent_widget_error)?;
        let view = Self(Rc::new(RecentChooserWidgetInner {
            chooser,
            root,
            scrolled,
            tree,
            icon_column,
            icon_renderer,
            meta_column,
            filter_box,
            filter_combo,
            popup,
            rows: RefCell::new(Vec::new()),
            tree_error: RefCell::new(None),
            dirty: Cell::new(true),
            shown_filter_revision: Cell::new(None),
            syncing: Cell::new(false),
            chooser_handlers: RefCell::new(Vec::new()),
            manager_handler: Cell::new(None),
            load_task: RefCell::new(None),
        }));
        view.connect_chooser();
        view.connect_tree()?;
        view.connect_popup([copy, remove, clear]);
        view.connect_filter_combo();
        view.connect_presentation()?;
        view.synchronize_filters()?;
        view.refresh()?;
        Ok(view)
    }

    fn weak_action(
        &self,
        action: impl Fn(&Self) -> Result<(), RecentControlError> + 'static,
    ) -> impl Fn() + 'static {
        let weak = Rc::downgrade(&self.0);
        move || {
            if let Some(inner) = weak.upgrade() {
                let view = RecentChooserWidget(inner);
                let result = action(&view);
                view.record_tree_result(result);
            }
        }
    }

    fn connect_chooser(&self) {
        let chooser = &self.0.chooser;
        let apply = {
            let weak = Rc::downgrade(&self.0);
            move |change: &RecentChooserChange| {
                if let Some(inner) = weak.upgrade() {
                    let view = RecentChooserWidget(inner);
                    let result = view.apply_change(change);
                    view.record_tree_result(result);
                }
            }
        };
        let changed = chooser.0.view_changed.connect(apply);
        let synchronize = self.weak_action(Self::synchronize_selection);
        let selection = chooser.connect_selection_changed(move |_| synchronize());
        let reload = self.weak_action(Self::refresh);
        let mime = chooser.connect_mime_changed(move |()| reload());
        let filters = self.weak_action(Self::synchronize_filters);
        let listed = chooser.0.filters_changed.connect(move |()| filters());
        self.0
            .chooser_handlers
            .replace(vec![changed, selection, mime, listed]);
        let reload = self.weak_action(Self::reload);
        let manager = chooser.0.manager.connect_changed(move |_| reload());
        self.0.manager_handler.set(Some(manager));
    }

    pub fn chooser(&self) -> RecentChooser {
        self.0.chooser.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.root.clone()
    }

    pub fn scrolled_window(&self) -> crate::scrolled_window::ScrolledWindow {
        self.0.scrolled.clone()
    }

    pub fn filter_combo(&self) -> crate::combo_box::ComboBoxText {
        self.0.filter_combo.clone()
    }

    pub fn filter_box(&self) -> WidgetBox {
        self.0.filter_box.clone()
    }

    pub fn context_menu(&self) -> crate::menu::Menu {
        self.0.popup.menu.clone()
    }

    /// Binds the realized popup Window that presents the context menu, as the combo box does.
    pub fn bind_context_menu_native(
        &self,
        native: &crate::window::WindowNative,
        parent: &crate::window::Window,
        context: &crate::context::MainContext,
    ) -> Result<crate::menu::MenuNativePopup, RecentControlError> {
        native
            .owner()
            .set_transient_for(Some(parent))
            .map_err(recent_widget_error)?;
        crate::menu::MenuNativePopup::bind(&self.0.popup.menu, native, context)
            .map_err(recent_widget_error)
    }

    /// True until refresh shows the current items, filter and selection.
    pub fn is_dirty(&self) -> bool {
        self.0.dirty.get()
            || self.widget().is_destroyed()
            || self.0.shown_filter_revision.get()
                != self
                    .0
                    .chooser
                    .get_filter()
                    .as_ref()
                    .map(RecentFilter::revision)
    }

    pub fn rows(&self) -> Result<Vec<RecentChooserRow>, RecentControlError> {
        if self.is_dirty() {
            return Err(RecentControlError::StaleOperation);
        }
        Ok(self.0.rows.borrow().clone())
    }

    pub fn tree_view(&self) -> Result<crate::tree_view::TreeView, RecentControlError> {
        if self.is_dirty() {
            return Err(RecentControlError::StaleOperation);
        }
        Ok(self.0.tree.clone())
    }

    /// Takes the last error raised while applying chooser changes or tree callbacks.
    pub fn take_tree_error(&self) -> Option<RecentControlError> {
        self.0.tree_error.borrow_mut().take()
    }

    fn record_tree_result(&self, result: Result<(), RecentControlError>) {
        if let Err(error) = result {
            self.0.tree_error.replace(Some(error));
        }
    }

    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        self.0.icon_renderer.set_icon_provider(provider);
    }

    // GTK reload_recent_items: without set_limit, every reload (map, local-only, show-not-found,
    // show-private, sort-type, filter) adopts gtk-recent-files-limit.
    fn adopt_settings_limit(&self) {
        let settings = self.widget().bound_settings().ok().flatten();
        let limit = recent_setting_integer(
            settings.as_ref(),
            "gtk-recent-files-limit",
            RECENT_FILES_LIMIT_FALLBACK,
        );
        let limit = i32::try_from(limit).unwrap_or(DEFAULT_RECENT_CHOOSER_LIMIT);
        self.0.chooser.apply_default_limit(limit);
    }

    // Presentation policies apply to the shown tree in place; item policies reload, as GTK's
    // property setters call reload_recent_items.
    fn apply_change(&self, change: &RecentChooserChange) -> Result<(), RecentControlError> {
        use RecentChooserProperty as P;
        if matches!(
            change.property,
            P::LocalOnly | P::ShowNotFound | P::ShowPrivate | P::SortType | P::Filter
        ) {
            self.adopt_settings_limit();
        }
        match change.property {
            RecentChooserProperty::ShowTips => self.widget().notify_property("show-tips"),
            RecentChooserProperty::ShowIcons => {
                self.0.icon_column.set_visible(change.settings.show_icons);
                self.widget().notify_property("show-icons");
            }
            RecentChooserProperty::SelectMultiple => {
                self.0
                    .tree
                    .get_selection()
                    .set_mode(selection_mode(change.settings.select_multiple))
                    .map_err(recent_widget_error)?;
                self.widget().notify_property("select-multiple");
            }
            RecentChooserProperty::Filter => {
                self.synchronize_filters()?;
                self.refresh()?;
            }
            _ => self.refresh()?,
        }
        Ok(())
    }

    /// Rebuilds the filter combo from the listed filters and shows its row only when filters exist.
    fn synchronize_filters(&self) -> Result<(), RecentControlError> {
        let filters = self.0.chooser.list_filters();
        let current = self.0.chooser.get_filter();
        let combo = &self.0.filter_combo;
        let previous = self.0.syncing.replace(true);
        let result = (|| {
            combo.remove_all();
            for filter in &filters {
                let name = filter
                    .get_name()
                    .unwrap_or_else(|| RECENT_UNTITLED_FILTER.to_owned());
                combo.append_text(&name).map_err(recent_combo_error)?;
            }
            let active = current
                .as_ref()
                .and_then(|current| filters.iter().position(|item| item.same_filter(current)));
            combo.set_active(active).map_err(recent_combo_error)
        })();
        self.0.syncing.set(previous);
        result?;
        let shown = !filters.is_empty();
        self.0
            .filter_box
            .widget()
            .set_visible(shown)
            .map_err(recent_widget_error)?;
        if shown {
            self.0
                .filter_combo
                .widget()
                .set_visible(true)
                .map_err(recent_widget_error)?;
        }
        Ok(())
    }

    // filter_combo_changed_cb: the active index names the listed filter that becomes current.
    fn connect_filter_combo(&self) {
        let weak = Rc::downgrade(&self.0);
        self.0.filter_combo.connect_changed(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.syncing.get() {
                return;
            }
            let view = RecentChooserWidget(inner);
            let filter = view
                .0
                .filter_combo
                .active()
                .and_then(|index| view.0.chooser.list_filters().get(index).cloned());
            let result = view.0.chooser.set_filter(filter.as_ref());
            view.record_tree_result(result);
        });
    }

    /// Pushes the chooser selection into the shown tree without echoing it back.
    fn synchronize_selection(&self) -> Result<(), RecentControlError> {
        if self.0.syncing.get() || self.is_dirty() {
            return Ok(());
        }
        let selected = self.0.chooser.selected_uris();
        let rows = self.0.rows.borrow().clone();
        self.0.syncing.set(true);
        let result = (|| {
            let selection = self.0.tree.get_selection();
            selection.unselect_all().map_err(recent_widget_error)?;
            for row in rows.iter().filter(|row| selected.contains(&row.uri)) {
                selection
                    .select_path(&row.path)
                    .map_err(recent_widget_error)?;
            }
            Ok(())
        })();
        self.0.syncing.set(false);
        result
    }

    /// Loads every item at once into a new model, then restores cursor and selection.
    pub fn refresh(&self) -> Result<(), RecentControlError> {
        self.widget().ensure_live().map_err(recent_widget_error)?;
        self.cancel_load();
        self.0.dirty.set(true);
        let items = self.0.chooser.get_items()?;
        let store = recent_store()?;
        let mut rows = Vec::new();
        for info in items {
            self.append_row(&store, info, &mut rows)?;
        }
        self.install_store(&store, rows)
    }

    /// GTK reload_recent_items: under a busy cursor, one item per main-loop turn, then the model;
    /// without a bound event runtime it loads at once. A running reload is left alone.
    pub fn reload(&self) -> Result<(), RecentControlError> {
        self.widget().ensure_live().map_err(recent_widget_error)?;
        if self.0.load_task.borrow().is_some() {
            return Ok(());
        }
        let runtime = self
            .widget()
            .current_event_runtime()
            .map_err(recent_widget_error)?;
        let Some(runtime) = runtime else {
            return self.refresh();
        };
        self.0.dirty.set(true);
        self.0.tree.set_model(None).map_err(recent_widget_error)?;
        let items = self.0.chooser.get_items()?;
        self.set_busy_cursor(true);
        let context = runtime.context();
        let weak = Rc::downgrade(&self.0);
        let task = context.spawn_local(async move {
            let Ok(store) = recent_store() else {
                return;
            };
            let mut rows = Vec::new();
            for info in items {
                RecentLoadTurn(false).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let view = RecentChooserWidget(inner);
                if let Err(error) = view.append_row(&store, info, &mut rows) {
                    view.finish_load(Err(error));
                    return;
                }
            }
            if let Some(inner) = weak.upgrade() {
                let view = RecentChooserWidget(inner);
                let result = view.install_store(&store, std::mem::take(&mut rows));
                view.finish_load(result);
            }
        });
        self.0.load_task.replace(Some((context, task)));
        Ok(())
    }

    // GTK cleanup_after_load: the load source is gone and the busy cursor is cleared.
    fn finish_load(&self, result: Result<(), RecentControlError>) {
        self.0.load_task.replace(None);
        self.set_busy_cursor(false);
        self.record_tree_result(result);
    }

    fn cancel_load(&self) {
        if let Some((context, task)) = self.0.load_task.take() {
            context.cancel(task);
            self.set_busy_cursor(false);
        }
    }

    // GTK set_busy_cursor: the realized toplevel shows the progress cursor, or its own again.
    fn set_busy_cursor(&self, busy: bool) {
        use crate::gdk_desktop::{GdkCursor, GdkCursorTheme};
        let Some(window) = self
            .widget()
            .get_toplevel()
            .ok()
            .filter(|toplevel| toplevel.get_realized())
            .and_then(|toplevel| toplevel.get_window())
        else {
            return;
        };
        let cursor = busy
            .then(|| {
                let theme = GdkCursorTheme::default();
                GdkCursor::new_from_name(&window.get_display(), RECENT_BUSY_CURSOR, &theme).ok()
            })
            .flatten();
        let worker = window.native_display().worker();
        let target = window.clone();
        let result = worker.wait_native(async move { target.set_cursor(cursor.as_ref()).await });
        if !matches!(result, Ok(Ok(()))) {
            self.record_tree_result(Err(RecentControlError::InvalidValue));
        }
    }

    fn append_row(
        &self,
        store: &ColumnListStore,
        info: RecentInfo,
        rows: &mut Vec<RecentChooserRow>,
    ) -> Result<(), RecentControlError> {
        let mime = self.0.chooser.0.mime.borrow().clone();
        let uri = info.get_uri().to_owned();
        let icon = info.get_gicon(&mime).map(Arc::new);
        let iter = store
            .insert_with_values(
                RECENT_APPEND_POSITION,
                &[
                    (
                        RECENT_NAME_COLUMN,
                        ColumnValue::String(Some(info.get_display_name())),
                    ),
                    (RECENT_URI_COLUMN, ColumnValue::String(Some(uri.clone()))),
                    (
                        RECENT_TIP_COLUMN,
                        ColumnValue::String(info.get_uri_display()),
                    ),
                    (
                        RECENT_ICON_COLUMN,
                        ColumnValue::Object {
                            type_: Some(std::any::TypeId::of::<Arc<ImageGicon>>()),
                            value: icon.map(crate::column_store::ColumnObject::new),
                        },
                    ),
                ],
            )
            .map_err(recent_widget_error)?;
        let path = Rc::new(store.model().get_path(&iter).map_err(recent_widget_error)?);
        rows.push(RecentChooserRow { uri, info, path });
        Ok(())
    }

    // Attaches a filled model, then restores the chooser's cursor and selection.
    fn install_store(
        &self,
        store: &ColumnListStore,
        rows: Vec<RecentChooserRow>,
    ) -> Result<(), RecentControlError> {
        let settings = self.0.chooser.settings();
        let filter_revision = self
            .0
            .chooser
            .get_filter()
            .as_ref()
            .map(RecentFilter::revision);
        let tree = &self.0.tree;
        self.0.icon_column.set_visible(settings.show_icons);
        tree.set_model(Some(store.model()))
            .map_err(recent_widget_error)?;
        let selection = tree.get_selection();
        selection
            .set_mode(selection_mode(settings.select_multiple))
            .map_err(recent_widget_error)?;
        let cursor = self.0.chooser.0.state.borrow().cursor.clone();
        if let Some(row) = rows.iter().find(|row| cursor.as_ref() == Some(&row.uri)) {
            tree.set_cursor(&row.path, Some(&self.0.meta_column), false)
                .map_err(recent_widget_error)?;
        }
        let selected = self.0.chooser.selected_uris();
        selection.unselect_all().map_err(recent_widget_error)?;
        for row in rows.iter().filter(|row| selected.contains(&row.uri)) {
            selection
                .select_path(&row.path)
                .map_err(recent_widget_error)?;
        }
        self.0.rows.replace(rows);
        self.0.shown_filter_revision.set(filter_revision);
        self.0.dirty.set(false);
        Ok(())
    }

    // Callbacks act only while the shown model is up to date.
    fn connect_tree(&self) -> Result<(), RecentControlError> {
        let tree = &self.0.tree;
        let weak = Rc::downgrade(&self.0);
        tree.connect_row_activated(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let view = RecentChooserWidget(inner);
            if view.is_dirty() {
                return;
            }
            let result = model_uri(&event.model, &event.iter, RECENT_URI_COLUMN).and_then(|uri| {
                let uri = uri.ok_or(RecentControlError::InvalidValue)?;
                view.0.chooser.emit_activated(&uri);
                Ok(())
            });
            view.record_tree_result(result);
        });
        let weak = Rc::downgrade(&self.0);
        tree.get_selection().connect_changed(move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let view = RecentChooserWidget(inner);
            if view.is_dirty() || view.0.syncing.get() {
                return;
            }
            let result = view.adopt_tree_selection(event);
            view.record_tree_result(result);
        });
        let weak = Rc::downgrade(&self.0);
        tree.widget()
            .connect_query_tooltip(move |query| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                let view = RecentChooserWidget(inner);
                if view.is_dirty() || !view.0.chooser.get_show_tips() {
                    return false;
                }
                match view.query_tooltip(query) {
                    Ok(shown) => shown,
                    Err(error) => {
                        view.0.tree_error.replace(Some(error));
                        false
                    }
                }
            })
            .map_err(recent_widget_error)?;
        let weak = Rc::downgrade(&self.0);
        tree.widget()
            .connect_specific_event(crate::widget::WidgetEventKind::ButtonPress, move |event| {
                let Some(inner) = weak.upgrade() else {
                    return false;
                };
                let view = RecentChooserWidget(inner);
                if !event.event.triggers_context_menu() || view.is_dirty() {
                    return false;
                }
                match view.context_press(&event.event) {
                    Ok(handled) => handled,
                    Err(error) => {
                        view.0.tree_error.replace(Some(error));
                        false
                    }
                }
            })
            .map_err(recent_widget_error)?;
        let popup = self.weak_action(|view| view.popup_context_menu(None));
        tree.widget()
            .connect_popup_menu(move |_| {
                popup();
                true
            })
            .map_err(recent_widget_error)?;
        self.connect_drag_source()
    }

    fn adopt_tree_selection(
        &self,
        event: &crate::tree_view::TreeSelectionChange,
    ) -> Result<(), RecentControlError> {
        let model = event
            .model
            .as_ref()
            .ok_or(RecentControlError::StaleOperation)?;
        let mut uris = Vec::new();
        for path in &event.selected {
            let mut iter = crate::column_store::ColumnIter::invalid();
            if !model
                .get_iter(&mut iter, path)
                .map_err(recent_widget_error)?
            {
                return Err(RecentControlError::StaleOperation);
            }
            uris.push(
                model_uri(model, &iter, RECENT_URI_COLUMN)?
                    .ok_or(RecentControlError::InvalidValue)?,
            );
        }
        self.0.syncing.set(true);
        self.0.chooser.replace_selection(uris);
        self.0.syncing.set(false);
        Ok(())
    }

    fn query_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, RecentControlError> {
        let tree = &self.0.tree;
        let Some(event) = tree
            .get_tooltip_context(i64::from(query.x), i64::from(query.y), query.keyboard)
            .map_err(recent_widget_error)?
        else {
            return Ok(false);
        };
        let text = model_uri(&event.model, &event.iter, RECENT_TIP_COLUMN)?;
        query
            .tooltip
            .set_text(text.as_deref())
            .map_err(recent_widget_error)?;
        tree.set_tooltip_row(&query.tooltip, &event.path)
            .map_err(recent_widget_error)?;
        Ok(true)
    }

    // recent_view_button_press_cb: a context press on a row selects it, then pops the menu up.
    fn context_press(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, RecentControlError> {
        let Some(point) = event.get_coords() else {
            return Ok(false);
        };
        let tree = &self.0.tree;
        let (x, y) = tree
            .convert_widget_to_bin_window_coords(point.x as i64, point.y as i64)
            .map_err(recent_widget_error)?;
        let Some((path, ..)) = tree.get_path_at_pos(x, y).map_err(recent_widget_error)? else {
            return Ok(false);
        };
        tree.get_selection()
            .select_path(&path)
            .map_err(recent_widget_error)?;
        self.popup_context_menu(Some(event))?;
        Ok(true)
    }

    /// recent_view_menu_popup: syncs the show-private toggle, then opens at the pointer for a
    /// context press or centered on the list with the first item selected otherwise.
    pub fn popup_context_menu(
        &self,
        trigger: Option<&crate::gdk_event::GdkEvent>,
    ) -> Result<(), RecentControlError> {
        let popup = &self.0.popup;
        let previous = self.0.syncing.replace(true);
        let result = popup
            .show_private
            .set_active(self.0.chooser.get_show_private());
        self.0.syncing.set(previous);
        result.map_err(recent_widget_error)?;
        match trigger.filter(|event| event.triggers_context_menu()) {
            Some(event) => popup.menu.popup_at_pointer(Some(event)),
            None => popup
                .menu
                .popup_at_widget(
                    &self.0.tree.widget(),
                    crate::gdk_window::GdkGravity::Center,
                    crate::gdk_window::GdkGravity::Center,
                )
                .and_then(|()| popup.menu.shell().select_first(false)),
        }
        .map_err(recent_widget_error)
    }

    fn connect_popup(&self, [copy, remove, clear]: [crate::menu::MenuItem; 3]) {
        let action = self.weak_action(Self::copy_location);
        copy.connect_activate(move |_| action());
        let action = self.weak_action(Self::remove_current_item);
        remove.connect_activate(move |_| action());
        let action =
            self.weak_action(|view| view.0.chooser.get_recent_manager().purge_items().map(drop));
        clear.connect_activate(move |_| action());
        let weak = Rc::downgrade(&self.0);
        self.0.popup.show_private.connect_toggled(move |item| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.syncing.get() {
                return;
            }
            let view = RecentChooserWidget(inner);
            let result = view.0.chooser.set_show_private(item.get_active());
            view.record_tree_result(result);
        });
    }

    /// copy_activated_cb: the current URI goes to the widget display's CLIPBOARD selection.
    pub fn copy_location(&self) -> Result<(), RecentControlError> {
        let Some(uri) = self.0.chooser.get_current_uri() else {
            return Ok(());
        };
        let widget = self.widget();
        let runtime = widget
            .current_event_runtime()
            .map_err(recent_widget_error)?
            .ok_or_else(|| recent_widget_error("no event runtime for the clipboard"))?;
        let clipboards = runtime
            .clipboard_runtime()
            .ok_or_else(|| recent_widget_error("no clipboard runtime"))?;
        let display = widget.get_display().map_err(recent_widget_error)?;
        let clipboard = clipboards
            .get_default(&display)
            .map_err(recent_widget_error)?;
        let future = clipboard.set_text(&uri);
        let weak = Rc::downgrade(&self.0);
        runtime.context().spawn_local(async move {
            let result = future.await;
            if let (Err(error), Some(inner)) = (result, weak.upgrade()) {
                inner.tree_error.replace(Some(recent_widget_error(error)));
            }
        });
        Ok(())
    }

    /// remove_selected_from_list: single-selection choosers drop the current URI from the manager.
    pub fn remove_current_item(&self) -> Result<(), RecentControlError> {
        if self.0.chooser.get_select_multiple() {
            return Ok(());
        }
        match self.0.chooser.get_current_uri() {
            Some(uri) => self.0.chooser.get_recent_manager().remove_item(&uri),
            None => Ok(()),
        }
    }

    // Button-1 copy drags offer the selected URIs as text/uri-list.
    fn connect_drag_source(&self) -> Result<(), RecentControlError> {
        let widget = self.0.tree.widget();
        widget
            .drag_source_set(
                crate::gdk_event::GDK_BUTTON1_MASK,
                &[],
                crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Copy]),
            )
            .map_err(recent_widget_error)?;
        widget
            .drag_source_add_uri_targets()
            .map_err(recent_widget_error)?;
        let weak = Rc::downgrade(&self.0);
        widget
            .connect_drag_data_get(move |request| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let uris = inner.chooser.selected_uris();
                if uris.is_empty() {
                    return;
                }
                let result = request.data().and_then(|mut data| {
                    let uris = uris.iter().map(String::as_str).collect::<Vec<_>>();
                    data.set_uris(&uris)?;
                    request.set_data(data)
                });
                if let Err(error) = result {
                    inner.tree_error.replace(Some(recent_widget_error(error)));
                }
            })
            .map_err(recent_widget_error)?;
        Ok(())
    }

    // gtk_recent_chooser_default_map reloads the items and sizes the list for 40 characters
    // by 9 lines of the widget's CSS font size, at most 3/4 of the monitor workarea.
    fn connect_presentation(&self) -> Result<(), RecentControlError> {
        let weak = Rc::downgrade(&self.0);
        self.widget()
            .connect_mapping_changed(move |change| {
                let (true, Some(inner)) = (change.current, weak.upgrade()) else {
                    return;
                };
                let view = RecentChooserWidget(inner);
                view.adopt_settings_limit();
                let result = view.reload().and_then(|()| view.set_default_size());
                view.record_tree_result(result);
            })
            .map_err(recent_widget_error)?;
        let weak = Rc::downgrade(&self.0.chooser.0);
        self.widget()
            .connect_changed(move |change| {
                let destroyed = matches!(change, crate::widget::WidgetChange::Destroyed);
                if let (true, Some(inner)) = (destroyed, weak.upgrade()) {
                    RecentChooser(inner).retire();
                }
            })
            .map_err(recent_widget_error)?;
        Ok(())
    }

    fn set_default_size(&self) -> Result<(), RecentControlError> {
        use crate::style_context::StylePropertyValue;
        let widget = self.widget();
        let context = widget.get_style_context().map_err(recent_widget_error)?;
        let font_size = match context.get_property("font-size", context.get_state()) {
            Ok(StylePropertyValue::Length(size)) => size,
            _ => 0.0,
        };
        let icon_size = f64::from(RECENT_FALLBACK_ICON_SIZE);
        let chars = f64::from(RECENT_DEFAULT_SIZE_CHARS);
        let lines = f64::from(RECENT_DEFAULT_SIZE_LINES);
        let (minimum, _) = widget.get_preferred_size().map_err(recent_widget_error)?;
        let mut width =
            ((icon_size + font_size * chars + RECENT_ROUNDING) as i32).max(minimum.width);
        let mut height =
            (((icon_size + font_size) * lines + RECENT_ROUNDING) as i32).max(minimum.height);
        if let Some(workarea) = self.monitor_workarea() {
            let limit = |extent: f64| {
                extent as i32 * RECENT_WORKAREA_NUMERATOR / RECENT_WORKAREA_DENOMINATOR
            };
            width = width.min(limit(workarea.width));
            height = height.min(limit(workarea.height));
        }
        self.0
            .scrolled
            .set_min_content_width(width)
            .map_err(recent_widget_error)?;
        self.0
            .scrolled
            .set_min_content_height(height)
            .map_err(recent_widget_error)
    }

    // gdk_display_get_monitor_at_window for the realized toplevel, queried on its worker.
    fn monitor_workarea(&self) -> Option<crate::gdk_desktop::GdkMonitorGeometry> {
        let window = self.widget().get_toplevel().ok()?.get_window()?;
        let display = window.get_display().native_display()?;
        let worker = window.native_display().worker();
        let monitor = worker
            .wait_native(display.get_monitor_at_window(&window))
            .ok()?
            .ok()??;
        Some(monitor.get_workarea())
    }
}

/// One main-loop turn: the first poll wakes itself and yields, like an idle source.
struct RecentLoadTurn(bool);

impl std::future::Future for RecentLoadTurn {
    type Output = ();

    fn poll(
        mut self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<()> {
        if self.0 {
            return std::task::Poll::Ready(());
        }
        self.0 = true;
        context.waker().wake_by_ref();
        std::task::Poll::Pending
    }
}

fn recent_store() -> Result<ColumnListStore, RecentControlError> {
    ColumnListStore::new(&[
        ColumnType::String,
        ColumnType::String,
        ColumnType::String,
        ColumnType::Object(Some(std::any::TypeId::of::<Arc<ImageGicon>>())),
    ])
    .map_err(recent_widget_error)
}

const RECENT_MENU_MNEMONIC_LIMIT: usize = 10;
const RECENT_MENU_LABEL_WIDTH: i32 = 30;
const RECENT_MENU_PLACEHOLDER: &str = "No items found";

#[derive(Clone)]
pub struct RecentMenuRow {
    pub info: RecentInfo,
    pub item: crate::menu::MenuItem,
}

struct RecentMenuInner {
    icon_provider: Option<Rc<dyn crate::image::ImageIconProvider>>,
    chooser: RecentChooser,
    menu: crate::menu::Menu,
    placeholder: crate::menu::MenuItem,
    rows: RefCell<Vec<RecentMenuRow>>,
    show_numbers: Cell<bool>,
    dirty: Cell<bool>,
    shown_filter_revision: Cell<Option<u64>>,
    numbers_changed: Signal<bool>,
    chooser_handlers: RefCell<Vec<HandlerId>>,
    manager_handler: Cell<Option<HandlerId>>,
    presentation_error: RefCell<Option<RecentControlError>>,
}

impl Drop for RecentMenuInner {
    fn drop(&mut self) {
        for handler in self.chooser_handlers.get_mut().drain(..) {
            self.chooser.disconnect(handler);
        }
        if let Some(handler) = self.manager_handler.take() {
            self.chooser.0.manager.disconnect_changed(handler);
        }
        self.menu.widget().destroy();
    }
}

/// Generated menu items for the chooser's items, placed where the insensitive "No items found"
/// placeholder sits; custom siblings survive refresh.
#[derive(Clone)]
pub struct RecentChooserMenu(Rc<RecentMenuInner>);

impl WidgetObject for RecentChooserMenu {
    fn widget_state(&self) -> WidgetState {
        self.0.menu.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, crate::widget::WidgetError> {
        self.0.menu.show_all_children()
    }
}

impl RecentChooserMenu {
    pub async fn new(
        menus: &crate::menu::MenuEnvironment,
        environment: &RecentEnvironment,
        mime: FilterMimeDatabase,
    ) -> Result<Self, RecentControlError> {
        let manager = environment.get_default().await?;
        let menu = Self::new_for_manager(menus, &manager, mime)?;
        menu.0
            .menu
            .widget()
            .set_settings(environment.0.settings.clone())
            .map_err(recent_widget_error)?;
        Ok(menu)
    }

    pub fn new_for_manager(
        environment: &crate::menu::MenuEnvironment,
        manager: &RecentManager,
        mime: FilterMimeDatabase,
    ) -> Result<Self, RecentControlError> {
        Self::from_chooser(environment, RecentChooser::new(manager, mime))
    }

    pub fn from_chooser(
        environment: &crate::menu::MenuEnvironment,
        chooser: RecentChooser,
    ) -> Result<Self, RecentControlError> {
        if chooser.get_select_multiple() {
            return Err(RecentControlError::UnsupportedSelectionMode);
        }
        let menu = crate::menu::Menu::new(environment).map_err(recent_widget_error)?;
        menu.widget()
            .set_constructed_type("GtkRecentChooserMenu", "menu");
        let placeholder = crate::menu::MenuItem::new_with_label(RECENT_MENU_PLACEHOLDER)
            .map_err(recent_widget_error)?;
        let widget = placeholder.widget();
        widget.set_sensitive(false).map_err(recent_widget_error)?;
        menu.shell()
            .insert(&placeholder, 0)
            .map_err(recent_widget_error)?;
        widget.set_no_show_all(true).map_err(recent_widget_error)?;
        widget.set_visible(true).map_err(recent_widget_error)?;
        let result = Self(Rc::new(RecentMenuInner {
            icon_provider: environment.image_provider(),
            chooser,
            menu,
            placeholder,
            rows: RefCell::new(Vec::new()),
            show_numbers: Cell::new(false),
            dirty: Cell::new(true),
            shown_filter_revision: Cell::new(None),
            numbers_changed: Signal::new(),
            chooser_handlers: RefCell::new(Vec::new()),
            manager_handler: Cell::new(None),
            presentation_error: RefCell::new(None),
        }));
        let chooser = &result.0.chooser;
        {
            let mut menus = chooser.0.menus.borrow_mut();
            menus.retain(|menu| menu.strong_count() != 0);
            menus.push(Rc::downgrade(&result.0));
        }
        let reload = result.weak_refresh();
        let mime = chooser.connect_mime_changed(move |()| reload());
        let weak = Rc::downgrade(&result.0);
        let presentation = chooser.0.view_changed.connect(move |change| {
            if let Some(inner) = weak.upgrade() {
                let menu = RecentChooserMenu(inner);
                let result = menu.apply_change(change);
                menu.record_error(result);
            }
        });
        result.0.chooser_handlers.replace(vec![mime, presentation]);
        let reload = result.weak_refresh();
        let manager = chooser.0.manager.connect_changed(move |_| reload());
        result.0.manager_handler.set(Some(manager));
        result.0.chooser.apply_default_limit(RECENT_MENU_LIMIT);
        let weak = Rc::downgrade(&result.0.chooser.0);
        result
            .menu()
            .widget()
            .connect_changed(move |change| {
                let destroyed = matches!(change, crate::widget::WidgetChange::Destroyed);
                if let (true, Some(inner)) = (destroyed, weak.upgrade()) {
                    RecentChooser(inner).retire();
                }
            })
            .map_err(recent_widget_error)?;
        result.refresh()?;
        Ok(result)
    }

    // manager_changed_cb and the item-policy setters repopulate the menu.
    fn weak_refresh(&self) -> impl Fn() + 'static {
        let weak = Rc::downgrade(&self.0);
        move || {
            if let Some(inner) = weak.upgrade() {
                let menu = RecentChooserMenu(inner);
                let result = menu.refresh();
                menu.record_error(result);
            }
        }
    }

    pub fn chooser(&self) -> RecentChooser {
        self.0.chooser.clone()
    }

    pub fn menu(&self) -> crate::menu::Menu {
        self.0.menu.clone()
    }

    /// The insensitive item shown in place of the recent items while there are none.
    pub fn placeholder(&self) -> crate::menu::MenuItem {
        self.0.placeholder.clone()
    }

    /// Takes the last error raised while applying chooser changes to the shown items.
    pub fn take_presentation_error(&self) -> Option<RecentControlError> {
        self.0.presentation_error.borrow_mut().take()
    }

    fn record_error(&self, result: Result<(), RecentControlError>) {
        if let Err(error) = result {
            self.0.presentation_error.replace(Some(error));
        }
    }

    // Tips update the shown items in place; every other policy repopulates.
    fn apply_change(&self, change: &RecentChooserChange) -> Result<(), RecentControlError> {
        match change.property {
            RecentChooserProperty::ShowTips => {
                let rows = self.0.rows.borrow().clone();
                for row in rows {
                    row.item
                        .widget()
                        .set_has_tooltip(change.settings.show_tips)
                        .map_err(recent_widget_error)?;
                }
                self.0.menu.widget().notify_property("show-tips");
            }
            RecentChooserProperty::ShowIcons => {
                self.refresh()?;
                self.0.menu.widget().notify_property("show-icons");
            }
            _ => self.refresh()?,
        }
        Ok(())
    }

    pub fn get_show_numbers(&self) -> bool {
        self.0.show_numbers.get()
    }

    fn shows_item(&self, item: &crate::menu::MenuItem) -> bool {
        self.0
            .menu
            .shell()
            .items()
            .iter()
            .any(|shown| shown.id() == item.id())
    }

    /// True until refresh shows the current items and filter, or a generated item was removed.
    pub fn is_dirty(&self) -> bool {
        self.0.dirty.get()
            || self.0.menu.widget().is_destroyed()
            || self.0.shown_filter_revision.get()
                != self
                    .0
                    .chooser
                    .get_filter()
                    .as_ref()
                    .map(RecentFilter::revision)
            || self
                .0
                .rows
                .borrow()
                .iter()
                .any(|row| !self.shows_item(&row.item))
    }

    pub fn set_show_numbers(&self, show: bool) -> Result<(), RecentControlError> {
        if self.0.show_numbers.replace(show) == show {
            return Ok(());
        }
        self.0.dirty.set(true);
        self.0.numbers_changed.emit(&show);
        self.refresh()
    }

    pub fn connect_show_numbers_changed(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.0.numbers_changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.numbers_changed.disconnect(handler)
    }

    pub fn rows(&self) -> Result<Vec<RecentMenuRow>, RecentControlError> {
        if self.is_dirty() {
            return Err(RecentControlError::StaleOperation);
        }
        Ok(self.0.rows.borrow().clone())
    }

    fn menu_item(
        &self,
        info: &RecentInfo,
        index: usize,
        settings: &RecentChooserSettings,
        mime: &FilterMimeDatabase,
    ) -> Result<crate::menu::MenuItem, RecentControlError> {
        let numbers = self.get_show_numbers();
        let text = recent_menu_label(info, index, numbers);
        let item = if numbers {
            crate::menu::MenuItem::new_with_mnemonic(&text)
        } else {
            crate::menu::MenuItem::new_with_label(&text)
        }
        .map_err(recent_widget_error)?;
        if let Some(label) = item.button().caption_label() {
            label
                .set_ellipsize(crate::text_layout::TextEllipsizeMode::End)
                .map_err(recent_widget_error)?;
            label
                .set_max_width_chars(RECENT_MENU_LABEL_WIDTH)
                .map_err(recent_widget_error)?;
        }
        item.button()
            .set_always_show_image(true)
            .map_err(recent_widget_error)?;
        if settings.show_icons {
            let image = crate::image::Image::new_from_gicon(
                info.get_gicon(mime).map(Arc::new),
                crate::icon_set::IconSize::MENU,
                self.0.icon_provider.clone(),
            )
            .map_err(recent_widget_error)?;
            item.button()
                .set_image(Some(&image))
                .map_err(recent_widget_error)?;
        }
        item.widget()
            .set_visible(true)
            .map_err(recent_widget_error)?;
        if let Some(path) = info.get_uri_display() {
            item.widget()
                .set_tooltip_text(Some(&format!("Open \u{201c}{path}\u{201d}")))
                .map_err(recent_widget_error)?;
            item.widget()
                .set_has_tooltip(settings.show_tips)
                .map_err(recent_widget_error)?;
        }
        let weak = Rc::downgrade(&self.0);
        let uri = info.get_uri().to_owned();
        item.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                let menu = RecentChooserMenu(inner);
                if !menu.is_dirty() {
                    let result = menu.0.chooser.set_current_uri(&uri);
                    menu.record_error(result);
                }
            }
        });
        Ok(item)
    }

    /// Replaces only the generated items, inserted before the placeholder, which stays visible
    /// only while there are no items; custom siblings survive.
    pub fn refresh(&self) -> Result<(), RecentControlError> {
        self.0
            .menu
            .widget()
            .ensure_live()
            .map_err(recent_widget_error)?;
        self.0.dirty.set(true);
        let settings = self.0.chooser.settings();
        let filter_revision = self
            .0
            .chooser
            .get_filter()
            .as_ref()
            .map(RecentFilter::revision);
        let mime = self.0.chooser.0.mime.borrow().clone();
        let rows = self
            .0
            .chooser
            .get_items()?
            .into_iter()
            .enumerate()
            .map(|(index, info)| {
                let item = self.menu_item(&info, index, &settings, &mime)?;
                Ok(RecentMenuRow { info, item })
            })
            .collect::<Result<Vec<_>, RecentControlError>>()?;
        let shell = self.0.menu.shell();
        let old = self.0.rows.borrow().clone();
        for row in old.iter().filter(|row| self.shows_item(&row.item)) {
            shell.remove(&row.item).map_err(recent_widget_error)?;
        }
        // Rows are tracked before admission so an interrupted insert is retired next time.
        self.0.rows.replace(rows.clone());
        let anchor = shell
            .items()
            .iter()
            .position(|item| item.id() == self.0.placeholder.id());
        for (offset, row) in rows.iter().enumerate() {
            match anchor {
                Some(anchor) => {
                    let position = i32::try_from(anchor + offset)
                        .map_err(|_| RecentControlError::InvalidValue)?;
                    shell.insert(&row.item, position)
                }
                None => shell.append(&row.item),
            }
            .map_err(recent_widget_error)?;
        }
        self.0
            .placeholder
            .widget()
            .set_visible(rows.is_empty())
            .map_err(recent_widget_error)?;
        self.0.shown_filter_revision.set(filter_revision);
        self.0.dirty.set(false);
        Ok(())
    }
}

fn recent_menu_label(info: &RecentInfo, index: usize, numbers: bool) -> String {
    let name = info.get_display_name();
    if !numbers {
        return name;
    }
    let escaped = name.replace('_', "__");
    let number = index + 1;
    if number <= RECENT_MENU_MNEMONIC_LIMIT {
        format!("_{number}. {escaped}")
    } else {
        format!("{number}. {escaped}")
    }
}

const RECENT_DIALOG_BORDER: i16 = 5;
const RECENT_DIALOG_ACTION_BORDER: i16 = 5;
const RECENT_DIALOG_CHOOSER_BORDER: i16 = 5;

// Container border widths as uniform margins: a border surrounds the single child of its box.
fn recent_border(widget: &WidgetState, border: i16) -> Result<(), RecentControlError> {
    widget
        .set_margin_start(border)
        .and_then(|()| widget.set_margin_end(border))
        .and_then(|()| widget.set_margin_top(border))
        .and_then(|()| widget.set_margin_bottom(border))
        .map_err(recent_widget_error)
}

struct RecentChooserDialogInner {
    dialog: crate::dialog::DialogWindow,
    view: RecentChooserWidget,
    activation_handler: Cell<Option<HandlerId>>,
    activation_error: RefCell<Option<RecentControlError>>,
}

impl Drop for RecentChooserDialogInner {
    fn drop(&mut self) {
        if let Some(handler) = self.activation_handler.take() {
            self.view.chooser().disconnect(handler);
        }
        self.dialog.window().widget().destroy();
    }
}

// The dialog owns its chooser body and delegates RecentChooser policy to it. Activation tries the
// Window default/focus path first, then an affirmative action-area response in child order.
#[derive(Clone)]
pub struct RecentChooserDialog(Rc<RecentChooserDialogInner>);

impl WidgetObject for RecentChooserDialog {
    fn widget_state(&self) -> WidgetState {
        self.0.dialog.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, crate::widget::WidgetError> {
        self.0.dialog.window().show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, crate::widget::WidgetError> {
        self.0.dialog.window().forall_children()
    }
}

impl std::ops::Deref for RecentChooserDialog {
    type Target = RecentChooser;

    fn deref(&self) -> &Self::Target {
        &self.0.view.0.chooser
    }
}

impl RecentChooserDialog {
    pub async fn new(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        environment: &RecentEnvironment,
        mime: FilterMimeDatabase,
        buttons: &[(&str, crate::dialog::ResponseId)],
    ) -> Result<Self, RecentControlError> {
        let manager = environment.get_default().await?;
        let view = RecentChooserWidget::new_for_manager(&manager, mime)?;
        Self::from_widget(
            title,
            parent,
            view,
            buttons,
            environment.0.settings.as_ref(),
        )
    }

    pub fn new_for_manager(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        manager: &RecentManager,
        mime: FilterMimeDatabase,
        buttons: &[(&str, crate::dialog::ResponseId)],
    ) -> Result<Self, RecentControlError> {
        let view = RecentChooserWidget::new_for_manager(manager, mime)?;
        Self::from_widget(title, parent, view, buttons, None)
    }

    fn from_widget(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        view: RecentChooserWidget,
        buttons: &[(&str, crate::dialog::ResponseId)],
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, RecentControlError> {
        let parent_settings = parent
            .map(|parent| parent.widget().bound_settings())
            .transpose()
            .map_err(recent_widget_error)?
            .flatten();
        let dialog = crate::dialog::DialogWindow::with_preferences(
            title,
            None,
            None,
            parent_settings.as_ref().or(settings),
        )
        .map_err(recent_widget_error)?;
        let result = Self(Rc::new(RecentChooserDialogInner {
            dialog,
            view,
            activation_handler: Cell::new(None),
            activation_error: RefCell::new(None),
        }));
        result
            .window()
            .widget()
            .set_constructed_type("GtkRecentChooserDialog", "window");
        result
            .window()
            .set_transient_for(parent)
            .map_err(recent_widget_error)?;
        // gtk_recent_chooser_dialog_init: 5px dialog and action-area borders, 2px content spacing.
        if let Some(body) = result.window().child() {
            recent_border(&body.widget_state(), RECENT_DIALOG_BORDER)?;
        }
        recent_border(
            &result.0.dialog.get_action_area().widget(),
            RECENT_DIALOG_ACTION_BORDER,
        )?;
        let content = result.0.dialog.get_content_area();
        content
            .set_spacing(RECENT_DIALOG_CONTENT_SPACING)
            .map_err(recent_widget_error)?;
        recent_border(&result.0.view.widget(), RECENT_DIALOG_CHOOSER_BORDER)?;
        content
            .pack_start(OwnedWidget::new(result.0.view.clone()), true, true, 0)
            .map_err(recent_widget_error)?;
        result.0.view.widget().show().map_err(recent_widget_error)?;
        result
            .0
            .dialog
            .add_buttons(buttons)
            .map_err(recent_widget_error)?;
        let weak = Rc::downgrade(&result.0);
        let handler = result.0.view.chooser().connect_item_activated(move |_| {
            if let Some(inner) = weak.upgrade() {
                let dialog = RecentChooserDialog(inner);
                if let Err(error) = dialog.activate_item() {
                    dialog.0.activation_error.replace(Some(error));
                }
            }
        });
        result.0.activation_handler.set(Some(handler));
        Ok(result)
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.0.dialog.clone()
    }

    pub fn window(&self) -> crate::window::Window {
        self.0.dialog.window()
    }

    pub fn chooser_widget(&self) -> RecentChooserWidget {
        self.0.view.clone()
    }

    pub fn take_activation_error(&self) -> Option<RecentControlError> {
        self.0.activation_error.borrow_mut().take()
    }

    fn activate_item(&self) -> Result<(), RecentControlError> {
        use crate::dialog::ResponseId;
        if self.window().activate_default() {
            return Ok(());
        }
        let children = self
            .0
            .dialog
            .get_action_area()
            .show_all_children()
            .map_err(recent_widget_error)?;
        let affirmative = [
            ResponseId::ACCEPT,
            ResponseId::OK,
            ResponseId::YES,
            ResponseId::APPLY,
        ];
        let response = children
            .iter()
            .filter_map(|child| self.0.dialog.get_response_for_widget(&child.widget_state()))
            .find(|response| affirmative.contains(response));
        if let Some(response) = response {
            self.0
                .dialog
                .response(response)
                .map_err(recent_widget_error)?;
        }
        Ok(())
    }
}

struct RecentActionState {
    chooser: RecentChooser,
    menu_environment: crate::menu::MenuEnvironment,
    tool_environment: crate::tool_item::ToolEnvironment,
    mime: FilterMimeDatabase,
    show_numbers: Cell<bool>,
    menus: RefCell<Vec<RecentChooserMenu>>,
    current: RefCell<Option<WeakRecentChooser>>,
    numbers_changed: Signal<bool>,
    selection_changed: Signal<RecentSelectionChange>,
    activated: Signal<String>,
}

struct RecentActionClass(Rc<RecentActionState>);

// GtkRecentAction's RecentChooser interface: selection delegates to the generated menus (newest
// first), the filter list is the one current filter, and select-all is unsupported.
struct RecentActionChooserClass(Weak<RecentActionState>);

impl RecentActionChooserClass {
    fn menu_choosers(&self) -> Vec<RecentChooser> {
        let Some(state) = self.0.upgrade() else {
            return Vec::new();
        };
        let menus = state.menus.borrow().clone();
        menus
            .iter()
            .rev()
            .filter(|menu| !menu.widget_state().is_destroyed())
            .map(RecentChooserMenu::chooser)
            .collect()
    }
}

impl RecentChooserClass for RecentActionChooserClass {
    fn get_current_uri(&self, _chooser: &RecentChooser) -> Option<String> {
        let state = self.0.upgrade()?;
        let current = state.current.borrow().clone();
        current?.upgrade()?.get_current_uri()
    }

    fn add_filter(
        &self,
        chooser: &RecentChooser,
        filter: &RecentFilter,
    ) -> Result<(), RecentControlError> {
        chooser.set_filter(Some(filter))
    }

    fn remove_filter(
        &self,
        chooser: &RecentChooser,
        filter: &RecentFilter,
    ) -> Result<(), RecentControlError> {
        if chooser
            .get_filter()
            .is_some_and(|current| current.same_filter(filter))
        {
            chooser.set_filter(None)?;
        }
        Ok(())
    }

    fn list_filters(&self, chooser: &RecentChooser) -> Vec<RecentFilter> {
        chooser.get_filter().into_iter().collect()
    }

    fn set_sort_func(
        &self,
        chooser: &RecentChooser,
        sort: Option<RecentSortFunc>,
    ) -> Result<(), RecentControlError> {
        chooser.set_sort_func_default(sort.clone())?;
        for menu in self.menu_choosers() {
            menu.set_sort_func(sort.clone())?;
        }
        Ok(())
    }

    fn select_uri(&self, _chooser: &RecentChooser, uri: &str) -> Result<(), RecentControlError> {
        for menu in self.menu_choosers() {
            menu.select_uri(uri)?;
        }
        Ok(())
    }

    fn set_current_uri(
        &self,
        _chooser: &RecentChooser,
        uri: &str,
    ) -> Result<(), RecentControlError> {
        for menu in self.menu_choosers() {
            menu.set_current_uri(uri)?;
        }
        Ok(())
    }

    fn unselect_uri(&self, _chooser: &RecentChooser, uri: &str) -> Result<(), RecentControlError> {
        for menu in self.menu_choosers() {
            menu.unselect_uri(uri)?;
        }
        Ok(())
    }

    fn select_all(&self, _chooser: &RecentChooser) -> Result<(), RecentControlError> {
        Err(RecentControlError::UnsupportedSelectionMode)
    }

    fn unselect_all(&self, _chooser: &RecentChooser) -> Result<(), RecentControlError> {
        Err(RecentControlError::UnsupportedSelectionMode)
    }
}

/// The action and its proxies share one recent policy; generated menus own their rows. Selection
/// forwarding is weak; activation clears the last selected chooser; numbering is a snapshot.
#[derive(Clone)]
pub struct RecentAction {
    action: crate::action::Action,
    state: Rc<RecentActionState>,
}

impl RecentAction {
    pub fn new_for_manager(
        environment: &crate::action::ActionEnvironment,
        menus: &crate::menu::MenuEnvironment,
        manager: &RecentManager,
        mime: FilterMimeDatabase,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
    ) -> Result<Self, RecentControlError> {
        let state = Rc::new_cyclic(|weak| RecentActionState {
            chooser: RecentChooser::with_class(
                manager,
                mime.clone(),
                Rc::new(RecentActionChooserClass(weak.clone())),
            ),
            menu_environment: menus.clone(),
            tool_environment: crate::tool_item::ToolEnvironment::with_stock_registry(
                &environment.stock_registry(),
            ),
            mime,
            show_numbers: Cell::new(false),
            menus: RefCell::new(Vec::new()),
            current: RefCell::new(None),
            numbers_changed: Signal::new(),
            selection_changed: Signal::new(),
            activated: Signal::new(),
        });
        let action = crate::action::Action::with_class(
            environment,
            name,
            label,
            tooltip,
            stock_id,
            Rc::new(RecentActionClass(state.clone())),
        )
        .map_err(recent_widget_error)?;
        Ok(Self { action, state })
    }

    pub async fn new(
        environment: &crate::action::ActionEnvironment,
        menus: &crate::menu::MenuEnvironment,
        recent: &RecentEnvironment,
        mime: FilterMimeDatabase,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
    ) -> Result<Self, RecentControlError> {
        let manager = recent.get_default().await?;
        Self::new_for_manager(
            environment,
            menus,
            &manager,
            mime,
            name,
            label,
            tooltip,
            stock_id,
        )
    }

    pub fn action(&self) -> crate::action::Action {
        self.action.clone()
    }

    pub fn chooser(&self) -> RecentChooser {
        self.state.chooser.clone()
    }

    pub fn get_show_numbers(&self) -> bool {
        self.state.show_numbers.get()
    }

    /// Applies to menus created afterwards.
    pub fn set_show_numbers(&self, show: bool) {
        if self.state.show_numbers.replace(show) != show {
            self.state.numbers_changed.emit(&show);
        }
    }

    pub fn get_property(&self, name: &str) -> Result<bool, RecentControlError> {
        match name {
            "show-numbers" => Ok(self.get_show_numbers()),
            _ => Err(RecentControlError::InvalidValue),
        }
    }

    pub fn set_property(&self, name: &str, value: bool) -> Result<(), RecentControlError> {
        match name {
            "show-numbers" => {
                self.set_show_numbers(value);
                Ok(())
            }
            _ => Err(RecentControlError::InvalidValue),
        }
    }

    pub fn get_current_uri(&self) -> Option<String> {
        let current = self.state.current.borrow().clone();
        current
            .and_then(|chooser| chooser.upgrade())
            .and_then(|chooser| chooser.get_current_uri())
    }

    pub fn set_current_uri(&self, uri: &str) -> Result<(), RecentControlError> {
        self.state.chooser.set_current_uri(uri)
    }

    pub fn create_menu(&self) -> Result<RecentChooserMenu, RecentControlError> {
        create_recent_action_menu(&self.state)
    }

    pub fn connect_show_numbers_changed(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.state.numbers_changed.connect(callback)
    }

    pub fn connect_selection_changed(
        &self,
        callback: impl Fn(&RecentSelectionChange) + 'static,
    ) -> HandlerId {
        self.state.selection_changed.connect(callback)
    }

    pub fn connect_item_activated(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.state.activated.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.state.numbers_changed.disconnect(handler)
            || self.state.selection_changed.disconnect(handler)
            || self.state.activated.disconnect(handler)
    }
}

// Each proxy gets its own menu chooser configured from the action's chooser policy.
fn create_recent_action_menu(
    state: &Rc<RecentActionState>,
) -> Result<RecentChooserMenu, RecentControlError> {
    let settings = state.chooser.settings();
    let menu = RecentChooserMenu::new_for_manager(
        &state.menu_environment,
        &state.chooser.get_recent_manager(),
        state.mime.clone(),
    )?;
    let chooser = menu.chooser();
    chooser.set_limit(settings.limit)?;
    chooser.set_local_only(settings.local_only)?;
    chooser.set_show_private(settings.show_private)?;
    chooser.set_show_not_found(settings.show_not_found)?;
    chooser.set_show_icons(settings.show_icons)?;
    chooser.set_show_tips(settings.show_tips)?;
    chooser.set_sort_type(settings.sort_type)?;
    chooser.set_filter(state.chooser.get_filter().as_ref())?;
    chooser.set_sort_func(state.chooser.0.state.borrow().sort.clone())?;
    menu.set_show_numbers(state.show_numbers.get())?;
    if menu.is_dirty() {
        menu.refresh()?;
    }
    let weak = Rc::downgrade(state);
    let current = chooser.downgrade();
    chooser.connect_selection_changed(move |change| {
        if let Some(state) = weak.upgrade() {
            state.current.replace(Some(current.clone()));
            state.selection_changed.emit(change);
        }
    });
    let weak = Rc::downgrade(state);
    let current = chooser.downgrade();
    chooser.connect_item_activated(move |uri| {
        if let Some(state) = weak.upgrade() {
            state.current.replace(Some(current.clone()));
            state.activated.emit(uri);
        }
    });
    let mut menus = state.menus.borrow_mut();
    menus.retain(|menu| !menu.widget_state().is_destroyed());
    menus.push(menu.clone());
    Ok(menu)
}

impl crate::action::ActionClass for RecentActionClass {
    fn activate(&self, _action: &crate::action::Action) -> Result<(), crate::action::ActionError> {
        self.0.current.replace(None);
        Ok(())
    }

    fn create_menu(
        &self,
        _action: &crate::action::Action,
    ) -> Result<Option<OwnedWidget>, crate::action::ActionError> {
        create_recent_action_menu(&self.0)
            .map(|menu| Some(OwnedWidget::new(menu)))
            .map_err(recent_action_proxy_error)
    }

    fn create_menu_item(
        &self,
        action: &crate::action::Action,
    ) -> Result<OwnedWidget, crate::action::ActionError> {
        let menu = create_recent_action_menu(&self.0).map_err(recent_action_proxy_error)?;
        let body = action.create_menu_item_default()?;
        let item = body
            .downcast_ref::<crate::menu::ImageMenuItem>()
            .ok_or(crate::action::ActionError::ProxyConstructionFailed)?;
        item.item()
            .set_submenu(Some(&menu.menu()))
            .map_err(recent_action_proxy_error)?;
        menu.widget_state()
            .set_visible(true)
            .map_err(recent_action_proxy_error)?;
        Ok(body)
    }

    fn create_tool_item(
        &self,
        _action: &crate::action::Action,
    ) -> Result<OwnedWidget, crate::action::ActionError> {
        let menu = create_recent_action_menu(&self.0).map_err(recent_action_proxy_error)?;
        let button = crate::tool_item::MenuToolButton::new(&self.0.tool_environment, None, None)
            .map_err(recent_action_proxy_error)?;
        button
            .set_menu(Some(&menu.menu()))
            .map_err(recent_action_proxy_error)?;
        menu.widget_state()
            .set_visible(true)
            .map_err(recent_action_proxy_error)?;
        Ok(OwnedWidget::new(button))
    }
}

fn recent_action_proxy_error<T>(_error: T) -> crate::action::ActionError {
    crate::action::ActionError::ProxyConstructionFailed
}

const RECENT_BOOKMARK_NAMESPACE: &str = "http://www.freedesktop.org/standards/desktop-bookmarks";
const RECENT_MIME_NAMESPACE: &str = "http://www.freedesktop.org/standards/shared-mime-info";
const RECENT_METADATA_OWNER: &str = "http://freedesktop.org";
const MAX_RECENT_FILE_BYTES: usize = crate::xml::MAX_XML_BYTES;
const RECENT_SECONDS_PER_MINUTE: i64 = 60;
const RECENT_SECONDS_PER_HOUR: i64 = 3_600;
const RECENT_SECONDS_PER_DAY: i64 = 86_400;
const RECENT_CIVIL_EPOCH_DAYS: i64 = 719_468;
const RECENT_GREGORIAN_ERA_DAYS: i64 = 146_097;

impl RecentManager {
    /// XBEL import is atomic and existing item snapshots keep their data; only desktop-bookmark
    /// namespaces mutate. The XML reader refuses DTD/external entities; malformed dates never wrap.
    pub fn import_xbel(&self, xml: &str) -> Result<(), RecentControlError> {
        let items = parse_recent_xbel(xml)?;
        self.import_items(&items)
    }

    pub fn export_xbel(&self) -> Result<String, RecentControlError> {
        encode_recent_xbel(&self.get_items())
    }
}

fn bookmark_error(reason: &'static str) -> RecentControlError {
    RecentControlError::Storage(RecentStorageError::InvalidBookmark(reason))
}

type BookmarkNamespaces = std::collections::BTreeMap<String, String>;

fn bookmark_namespaces(node: &crate::xml::Node, parent: &BookmarkNamespaces) -> BookmarkNamespaces {
    let mut namespaces = parent.clone();
    for (name, value) in &node.attributes {
        if name == "xmlns" {
            namespaces.insert(String::new(), value.clone());
        } else if let Some(prefix) = name.strip_prefix("xmlns:") {
            namespaces.insert(prefix.to_owned(), value.clone());
        }
    }
    namespaces
}

fn bookmark_name<'a>(
    node: &'a crate::xml::Node,
    namespaces: &'a BookmarkNamespaces,
) -> Result<(&'a str, &'a str), RecentControlError> {
    if let Some((prefix, local)) = node.name.split_once(':') {
        let namespace = namespaces
            .get(prefix)
            .ok_or_else(|| bookmark_error("unbound namespace prefix"))?;
        Ok((namespace, local))
    } else {
        Ok((
            namespaces.get("").map_or("", String::as_str),
            node.name.as_str(),
        ))
    }
}

fn bookmark_attribute<'a>(
    node: &'a crate::xml::Node,
    name: &str,
) -> Result<&'a str, RecentControlError> {
    node.attributes
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| bookmark_error("missing bookmark attribute"))
}

fn parse_recent_xbel(xml: &str) -> Result<Vec<RecentInfo>, RecentControlError> {
    let document = crate::xml::Xml::parse_namespaced(xml).map_err(|error| {
        RecentControlError::Storage(RecentStorageError::Xml(format!("{error:?}")))
    })?;
    let root = &document.nodes[document.root];
    let namespaces = bookmark_namespaces(root, &BookmarkNamespaces::new());
    if bookmark_name(root, &namespaces)? != ("", "xbel")
        || root
            .attributes
            .get("version")
            .is_some_and(|version| version != "1.0")
    {
        return Err(bookmark_error("expected XBEL1.0 root"));
    }
    let mut items = Vec::new();
    let mut uris = std::collections::BTreeSet::new();
    let parsed_at = unix_now();
    for child in &root.children {
        let node = &document.nodes[*child];
        let child_namespaces = bookmark_namespaces(node, &namespaces);
        if bookmark_name(node, &child_namespaces)? != ("", "bookmark") {
            continue;
        }
        let uri = bookmark_attribute(node, "href")?.to_owned();
        if !uris.insert(uri.clone()) {
            return Err(RecentControlError::Duplicate);
        }
        // GBookmarkFile dates a bookmark missing a time with the parse time.
        let timestamp = |name| {
            node.attributes
                .get(name)
                .map(|value| parse_bookmark_time(value))
                .transpose()
                .map(|value| value.unwrap_or(parsed_at))
        };
        let mut metadata = RecentMetadata {
            uri,
            display_name: None,
            description: None,
            mime_type: None,
            added: timestamp("added")?,
            modified: timestamp("modified")?,
            visited: timestamp("visited")?,
            applications: Vec::new(),
            groups: Vec::new(),
            is_private: false,
        };
        read_bookmark_children(&document, *child, &child_namespaces, &mut metadata, false)?;
        let mut info = RecentInfo::new(&metadata)?;
        let mut templates = std::collections::BTreeMap::new();
        let mut unavailable = std::collections::BTreeSet::new();
        let metadata = Arc::make_mut(&mut info.metadata);
        for application in &mut metadata.applications {
            let template = bookmark_unquote(&application.command)?;
            let expansion = expand_recent_registration(
                &application.name,
                &template,
                &metadata.uri,
                application.count,
                application.stamp,
            )?;
            if !expansion.available {
                unavailable.insert(application.name.clone());
            }
            application.command = expansion.value.command;
            templates.insert(application.name.clone(), template);
        }
        info.application_templates = Arc::new(templates);
        info.unavailable_applications = Arc::new(unavailable);
        items.push(info);
    }
    Ok(items)
}

fn read_bookmark_children(
    document: &crate::xml::Xml,
    parent: usize,
    namespaces: &BookmarkNamespaces,
    metadata: &mut RecentMetadata,
    desktop: bool,
) -> Result<(), RecentControlError> {
    for index in &document.nodes[parent].children {
        let node = &document.nodes[*index];
        let namespaces = bookmark_namespaces(node, namespaces);
        match bookmark_name(node, &namespaces)? {
            ("", "title") if !desktop => metadata.display_name = Some(node.text.clone()),
            ("", "desc") if !desktop => metadata.description = Some(node.text.clone()),
            ("", "info") if !desktop => {
                read_bookmark_children(document, *index, &namespaces, metadata, false)?
            }
            ("", "metadata")
                if node
                    .attributes
                    .get("owner")
                    .is_some_and(|owner| owner == RECENT_METADATA_OWNER) =>
            {
                read_bookmark_children(document, *index, &namespaces, metadata, true)?
            }
            (RECENT_MIME_NAMESPACE, "mime-type") if desktop => {
                metadata.mime_type = Some(bookmark_attribute(node, "type")?.to_owned())
            }
            (RECENT_BOOKMARK_NAMESPACE, "private") if desktop => metadata.is_private = true,
            (RECENT_BOOKMARK_NAMESPACE, "applications" | "groups") if desktop => {
                read_bookmark_children(document, *index, &namespaces, metadata, true)?
            }
            (RECENT_BOOKMARK_NAMESPACE, "group") if desktop => {
                if !metadata.groups.contains(&node.text) {
                    metadata.groups.push(node.text.clone());
                }
            }
            (RECENT_BOOKMARK_NAMESPACE, "application") if desktop => {
                let name = bookmark_attribute(node, "name")?.to_owned();
                if metadata
                    .applications
                    .iter()
                    .any(|application| application.name == name)
                {
                    return Err(RecentControlError::Duplicate);
                }
                let command = bookmark_attribute(node, "exec")?.to_owned();
                let count = node
                    .attributes
                    .get("count")
                    .map(|value| {
                        value
                            .parse::<u32>()
                            .map_err(|_| bookmark_error("invalid application count"))
                    })
                    .transpose()?
                    .unwrap_or(1);
                let stamp = if let Some(value) = node.attributes.get("modified") {
                    parse_bookmark_time(value)?
                } else {
                    node.attributes
                        .get("timestamp")
                        .map(|value| {
                            value
                                .parse::<i64>()
                                .map_err(|_| bookmark_error("invalid application timestamp"))
                        })
                        .transpose()?
                        .unwrap_or(-1)
                };
                metadata.applications.push(RecentApplication {
                    name,
                    command,
                    count,
                    stamp,
                });
            }
            _ => {}
        }
    }
    Ok(())
}

fn encode_recent_xbel(items: &[RecentInfo]) -> Result<String, RecentControlError> {
    let mut output = String::from(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<xbel version=\"1.0\" xmlns:bookmark=\"http://www.freedesktop.org/standards/desktop-bookmarks\" xmlns:mime=\"http://www.freedesktop.org/standards/shared-mime-info\">\n",
    );
    for info in items {
        let metadata = info.metadata();
        validate_metadata(metadata)?;
        output.push_str("  <bookmark href=\"");
        bookmark_escape(&mut output, &metadata.uri)?;
        for (name, stamp) in [
            ("added", metadata.added),
            ("modified", metadata.modified),
            ("visited", metadata.visited),
        ] {
            if stamp == -1 {
                continue;
            }
            output.push_str(&format!("\" {name}=\"{}", format_bookmark_time(stamp)?));
        }
        output.push_str("\">\n");
        for (tag, text) in [
            ("title", metadata.display_name.as_deref()),
            ("desc", metadata.description.as_deref()),
        ] {
            if let Some(text) = text {
                output.push_str(&format!("    <{tag}>"));
                bookmark_escape(&mut output, text)?;
                output.push_str(&format!("</{tag}>\n"));
            }
        }
        output.push_str("    <info><metadata owner=\"http://freedesktop.org\">\n");
        if let Some(mime) = &metadata.mime_type {
            output.push_str("      <mime:mime-type type=\"");
            bookmark_escape(&mut output, mime)?;
            output.push_str("\"/>\n");
        }
        if metadata.is_private {
            output.push_str("      <bookmark:private/>\n");
        }
        if !metadata.groups.is_empty() {
            output.push_str("      <bookmark:groups>\n");
            for group in &metadata.groups {
                output.push_str("        <bookmark:group>");
                bookmark_escape(&mut output, group)?;
                output.push_str("</bookmark:group>\n");
            }
            output.push_str("      </bookmark:groups>\n");
        }
        if !metadata.applications.is_empty() {
            output.push_str("      <bookmark:applications>\n");
            for application in &metadata.applications {
                output.push_str("        <bookmark:application name=\"");
                bookmark_escape(&mut output, &application.name)?;
                output.push_str("\" exec=\"");
                let template = info
                    .application_templates
                    .get(&application.name)
                    .cloned()
                    .unwrap_or_else(|| application.command.replace('%', "%%"));
                bookmark_escape(&mut output, &bookmark_quote(&template))?;
                output.push_str(&format!("\" count=\"{}\"", application.count));
                if application.stamp != -1 {
                    output.push_str(&format!(
                        " modified=\"{}\"",
                        format_bookmark_time(application.stamp)?
                    ));
                }
                output.push_str("/>\n");
            }
            output.push_str("      </bookmark:applications>\n");
        }
        output.push_str("    </metadata></info>\n  </bookmark>\n");
    }
    output.push_str("</xbel>\n");
    Ok(output)
}

fn bookmark_escape(output: &mut String, text: &str) -> Result<(), RecentControlError> {
    for character in text.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&apos;"),
            '\n' => output.push_str("&#10;"),
            '\r' => output.push_str("&#13;"),
            '\t' => output.push_str("&#9;"),
            character if character < ' ' || matches!(character, '\u{fffe}' | '\u{ffff}') => {
                return Err(bookmark_error("invalid XML character"));
            }
            character => output.push(character),
        }
    }
    Ok(())
}

// Proleptic Gregorian civil-day arithmetic; bounded years1..9999 and whole-second
// UTC metadata are explicit. Fractional ISO8601 seconds are truncated, never rounded.
fn bookmark_days(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let month = month + if month > 2 { -3 } else { 9 };
    let doy = (153 * month + 2) / 5 + day - 1;
    era * RECENT_GREGORIAN_ERA_DAYS + yoe * 365 + yoe / 4 - yoe / 100 + doy
        - RECENT_CIVIL_EPOCH_DAYS
}

fn parse_bookmark_time(text: &str) -> Result<i64, RecentControlError> {
    let bytes = text.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return Err(bookmark_error("invalid ISO8601 timestamp"));
    }
    let number = |start: usize, end: usize| -> Result<i64, RecentControlError> {
        let digits = bytes
            .get(start..end)
            .ok_or_else(|| bookmark_error("short timestamp"))?;
        if !digits.iter().all(u8::is_ascii_digit) {
            return Err(bookmark_error("invalid timestamp digits"));
        }
        Ok(digits
            .iter()
            .fold(0i64, |value, digit| value * 10 + i64::from(digit - b'0')))
    };
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let (hour, minute, second) = (number(11, 13)?, number(14, 16)?, number(17, 19)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if leap {
                29
            } else {
                28
            }
        }
        _ => 0,
    };
    if !(1..=9999).contains(&year)
        || day < 1
        || day > days
        || hour > 23
        || minute > 59
        || second > 59
    {
        return Err(bookmark_error("timestamp outside Gregorian domain"));
    }
    let mut offset = 19;
    if bytes.get(offset) == Some(&b'.') {
        offset += 1;
        let start = offset;
        while bytes.get(offset).is_some_and(u8::is_ascii_digit) {
            offset += 1;
        }
        if start == offset {
            return Err(bookmark_error("empty timestamp fraction"));
        }
    }
    let zone = match bytes.get(offset) {
        Some(b'Z') if bytes.len() == offset + 1 => 0,
        Some(sign @ (b'+' | b'-')) if bytes.len() == offset + 6 && bytes[offset + 3] == b':' => {
            let (hours, minutes) = (
                number(offset + 1, offset + 3)?,
                number(offset + 4, offset + 6)?,
            );
            if hours > 23 || minutes > 59 {
                return Err(bookmark_error("invalid timestamp zone"));
            }
            (hours * RECENT_SECONDS_PER_HOUR + minutes * RECENT_SECONDS_PER_MINUTE)
                * if *sign == b'-' { -1 } else { 1 }
        }
        _ => return Err(bookmark_error("timestamp requires explicit UTC offset")),
    };
    Ok(bookmark_days(year, month, day) * RECENT_SECONDS_PER_DAY
        + hour * RECENT_SECONDS_PER_HOUR
        + minute * RECENT_SECONDS_PER_MINUTE
        + second
        - zone)
}

fn format_bookmark_time(stamp: i64) -> Result<String, RecentControlError> {
    let days = stamp.div_euclid(RECENT_SECONDS_PER_DAY);
    let civil = days
        .checked_add(RECENT_CIVIL_EPOCH_DAYS)
        .ok_or_else(|| bookmark_error("timestamp overflow"))?;
    let era = civil.div_euclid(RECENT_GREGORIAN_ERA_DAYS);
    let doe = civil - era * RECENT_GREGORIAN_ERA_DAYS;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    year += i64::from(month <= 2);
    if !(1..=9999).contains(&year) {
        return Err(bookmark_error("timestamp outside supported years"));
    }
    let seconds = stamp.rem_euclid(RECENT_SECONDS_PER_DAY);
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        seconds / RECENT_SECONDS_PER_HOUR,
        seconds / RECENT_SECONDS_PER_MINUTE % RECENT_SECONDS_PER_MINUTE,
        seconds % RECENT_SECONDS_PER_MINUTE
    ))
}

#[derive(Clone, Debug)]
pub enum RecentStorageError {
    InvalidBookmark(&'static str),
    Xml(String),
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
    Busy,
    Closed,
    ThreadSpawn,
    WorkerPanicked,
    Context(crate::context::ContextError),
}

const RECENT_CHANGE_DELAY_MILLISECONDS: u64 = 250;
// GTK writes after this many coalesced changes even while the timeout keeps being deferred.
const MAX_RECENT_COALESCED_CHANGES: usize = 250;
const DEFAULT_RECENT_MAX_AGE_DAYS: i64 = 30;
const MAX_PERSISTED_RECENT_ITEMS: usize = 1_000;
const RECENT_STORAGE_FILE_MODE: u32 = 0o600;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecentStorageOperation {
    Read,
    Write,
}

#[derive(Clone, Debug)]
pub struct RecentStorageOutcome {
    pub operation: RecentStorageOperation,
    pub contents: Option<Arc<str>>,
}

struct RecentStorageCompletion {
    result: Option<Result<RecentStorageOutcome, RecentStorageError>>,
    waker: Option<std::task::Waker>,
}

struct RecentStorageInner {
    filename: PathBuf,
    busy: Arc<std::sync::atomic::AtomicBool>,
    latest: RefCell<Option<Arc<Mutex<RecentStorageCompletion>>>>,
}

/// One file authority admits at most one native I/O operation; dropping its future does not cancel
/// a write. The worker owns its buffers until rename or cleanup completes.
#[derive(Clone)]
pub struct RecentStorage(Rc<RecentStorageInner>);

pub struct RecentStorageFuture {
    completion: Arc<Mutex<RecentStorageCompletion>>,
}

impl std::future::Future for RecentStorageFuture {
    type Output = Result<RecentStorageOutcome, RecentStorageError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut completion = self
            .completion
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        match completion.result.clone() {
            Some(result) => std::task::Poll::Ready(result),
            None => {
                completion.waker = Some(context.waker().clone());
                std::task::Poll::Pending
            }
        }
    }
}

struct RecentStorageBusy(Arc<std::sync::atomic::AtomicBool>);

impl Drop for RecentStorageBusy {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

impl RecentStorage {
    pub fn new(filename: PathBuf) -> Result<Self, RecentStorageError> {
        if filename.as_os_str().is_empty() {
            return Err(RecentStorageError::InvalidBookmark("empty filename"));
        }
        Ok(Self(Rc::new(RecentStorageInner {
            filename,
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            latest: RefCell::new(None),
        })))
    }

    pub fn filename(&self) -> &std::path::Path {
        &self.0.filename
    }

    pub fn is_busy(&self) -> bool {
        self.0.busy.load(std::sync::atomic::Ordering::Acquire)
    }

    pub fn latest_outcome(&self) -> Option<Result<RecentStorageOutcome, RecentStorageError>> {
        let completion = self.0.latest.borrow().clone()?;
        let result = completion
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .result
            .clone();
        result
    }

    pub fn read(&self) -> Result<RecentStorageFuture, RecentStorageError> {
        self.submit(None)
    }

    pub fn write(&self, contents: Arc<str>) -> Result<RecentStorageFuture, RecentStorageError> {
        if contents.len() > MAX_RECENT_FILE_BYTES {
            return Err(RecentStorageError::InvalidBookmark("file byte capacity"));
        }
        self.submit(Some(contents))
    }

    fn submit(
        &self,
        contents: Option<Arc<str>>,
    ) -> Result<RecentStorageFuture, RecentStorageError> {
        use std::sync::atomic::Ordering;
        if self
            .0
            .busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(RecentStorageError::Busy);
        }
        let busy = RecentStorageBusy(self.0.busy.clone());
        let completion = Arc::new(std::sync::Mutex::new(RecentStorageCompletion {
            result: None,
            waker: None,
        }));
        let output = completion.clone();
        let filename = self.0.filename.clone();
        let worker = std::thread::Builder::new()
            .name("hex-recent-storage".to_owned())
            .spawn(move || {
                // A panicking worker must still release the busy permit and resolve its future.
                let result =
                    std::panic::catch_unwind(|| recent_file_operation(&filename, contents))
                        .unwrap_or(Err(RecentStorageError::WorkerPanicked));
                let waker = {
                    let mut completion = output.lock().unwrap_or_else(|poison| poison.into_inner());
                    completion.result = Some(result);
                    completion.waker.take()
                };
                drop(busy);
                if let Some(waker) = waker {
                    waker.wake();
                }
            });
        if worker.is_err() {
            return Err(RecentStorageError::ThreadSpawn);
        }
        self.0.latest.replace(Some(completion.clone()));
        Ok(RecentStorageFuture { completion })
    }
}

fn recent_io_error(error: std::io::Error) -> RecentStorageError {
    RecentStorageError::Io {
        kind: error.kind(),
        message: error.to_string(),
    }
}

fn recent_file_operation(
    filename: &std::path::Path,
    contents: Option<Arc<str>>,
) -> Result<RecentStorageOutcome, RecentStorageError> {
    use std::io::{Read, Write};
    if let Some(contents) = contents {
        let parent = filename
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| std::path::Path::new("."));
        std::fs::create_dir_all(parent).map_err(recent_io_error)?;
        let name = filename
            .file_name()
            .ok_or(RecentStorageError::InvalidBookmark("filename has no leaf"))?;
        let mut temporary_name = name.to_os_string();
        temporary_name.push(format!(
            ".hex-{}-{:?}.tmp",
            std::process::id(),
            std::thread::current().id()
        ));
        let temporary = parent.join(temporary_name);
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(RECENT_STORAGE_FILE_MODE);
        }
        let mut file = options.open(&temporary).map_err(recent_io_error)?;
        struct TemporaryFile(Option<PathBuf>);
        impl Drop for TemporaryFile {
            fn drop(&mut self) {
                if let Some(path) = &self.0 {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
        let mut cleanup = TemporaryFile(Some(temporary.clone()));
        file.write_all(contents.as_bytes())
            .map_err(recent_io_error)?;
        file.sync_all().map_err(recent_io_error)?;
        drop(file);
        std::fs::rename(&temporary, filename).map_err(recent_io_error)?;
        cleanup.0.take();
        drop(cleanup);
        Ok(RecentStorageOutcome {
            operation: RecentStorageOperation::Write,
            contents: Some(contents),
        })
    } else {
        let file = match std::fs::File::open(filename) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(RecentStorageOutcome {
                    operation: RecentStorageOperation::Read,
                    contents: None,
                });
            }
            Err(error) => return Err(recent_io_error(error)),
        };
        if !file.metadata().map_err(recent_io_error)?.is_file() {
            return Err(RecentStorageError::InvalidBookmark("not a regular file"));
        }
        let mut bytes = Vec::new();
        file.take((MAX_RECENT_FILE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(recent_io_error)?;
        if bytes.len() > MAX_RECENT_FILE_BYTES {
            return Err(RecentStorageError::InvalidBookmark("file byte capacity"));
        }
        let text = String::from_utf8(bytes)
            .map_err(|_| RecentStorageError::InvalidBookmark("bookmark file is not UTF8"))?;
        Ok(RecentStorageOutcome {
            operation: RecentStorageOperation::Read,
            contents: Some(Arc::from(text)),
        })
    }
}

pub type RecentManagerClassFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), RecentControlError>> + 'a>>;

pub trait RecentManagerClass {
    fn changed<'a>(&'a self, manager: &'a RecentManager) -> RecentManagerClassFuture<'a> {
        Box::pin(manager.changed_default())
    }
}

struct DefaultRecentManagerClass;

impl RecentManagerClass for DefaultRecentManagerClass {}

struct RecentManagerServices {
    storage: RecentStorage,
    main_loop: crate::context::WeakMainLoop,
    settings: Option<crate::settings::Settings>,
    monitor: Cell<Option<crate::context::MainSourceId>>,
    timeout: Cell<Option<crate::context::MainSourceId>>,
    change_age: Cell<usize>,
    dirty: Cell<bool>,
    running: Cell<bool>,
    again: Cell<bool>,
    observed: RefCell<Option<Arc<str>>>,
    pending_external: RefCell<Option<Option<Arc<str>>>>,
    error: RefCell<Option<RecentControlError>>,
}

impl Drop for RecentManagerServices {
    fn drop(&mut self) {
        if let Some(main_loop) = self.main_loop.upgrade() {
            for source in [self.monitor.take(), self.timeout.take()]
                .into_iter()
                .flatten()
            {
                main_loop.source_remove(source);
            }
        }
    }
}

// Clears the running flag when a changed or observation task ends and reschedules pending work.
struct RecentChangedRun {
    services: Rc<RecentManagerServices>,
    manager: WeakRecentManager,
}

// Only work that arrived during the run is rescheduled (an edit queues its own timeout): a
// class handler that never saves leaves the file dirty without re-emitting changed, as GTK's.
impl Drop for RecentChangedRun {
    fn drop(&mut self) {
        self.services.running.set(false);
        if self.services.again.replace(false) {
            if let Some(manager) = self.manager.upgrade() {
                if let Err(error) = manager.queue_changed() {
                    manager.retain_storage_error(error);
                }
            }
        }
    }
}

impl RecentManager {
    /// Opens only the explicit path and installs caller-loop file observation.
    /// Later writes are coalesced; malformed external contents leave live items intact.
    pub async fn open(
        filename: PathBuf,
        main_loop: &crate::context::MainLoop,
        settings: Option<crate::settings::Settings>,
        class: Option<Rc<dyn RecentManagerClass>>,
    ) -> Result<Self, RecentControlError> {
        let storage = RecentStorage::new(filename).map_err(RecentControlError::Storage)?;
        let outcome = storage
            .read()
            .map_err(RecentControlError::Storage)?
            .await
            .map_err(RecentControlError::Storage)?;
        // GTK's build_recent_items_list starts empty when the file does not parse (an empty
        // file included); the first change rewrites it.
        let items = outcome
            .contents
            .as_deref()
            .and_then(|text| parse_recent_xbel(text).ok())
            .unwrap_or_default();
        let services = Rc::new(RecentManagerServices {
            storage,
            main_loop: main_loop.downgrade(),
            settings,
            monitor: Cell::new(None),
            timeout: Cell::new(None),
            change_age: Cell::new(0),
            dirty: Cell::new(false),
            running: Cell::new(false),
            again: Cell::new(false),
            observed: RefCell::new(outcome.contents),
            pending_external: RefCell::new(None),
            error: RefCell::new(None),
        });
        let manager = Self::with_parts(
            Vec::new(),
            RuntimeCharset::default(),
            Some(services.clone()),
            class,
        );
        manager.store_items(items.into_iter().rev(), false);
        manager.0.published_size.set(manager.size());
        let weak = manager.downgrade();
        let source = main_loop
            .timeout_add(RECENT_CHANGE_DELAY_MILLISECONDS, move || {
                let manager = weak.upgrade();
                if let Some(manager) = &manager {
                    manager.begin_external_observation();
                }
                manager.is_some()
            })
            .map_err(|error| RecentControlError::Storage(RecentStorageError::Context(error)))?;
        services.monitor.set(Some(source));
        Ok(manager)
    }

    /// gtk_recent_manager_new: opens the default user-data recently-used.xbel with file
    /// observation on the given loop and the gtk-recent-files settings.
    pub async fn new_default(
        main_loop: &crate::context::MainLoop,
        settings: Option<crate::settings::Settings>,
    ) -> Result<Self, RecentControlError> {
        Self::open(
            RecentEnvironment::default_filename()?,
            main_loop,
            settings,
            None,
        )
        .await
    }

    fn services(&self) -> Option<Rc<RecentManagerServices>> {
        self.0.services.borrow().clone()
    }

    pub fn filename(&self) -> Option<PathBuf> {
        self.services()
            .map(|services| services.storage.filename().to_owned())
    }

    pub fn storage(&self) -> Option<RecentStorage> {
        self.services().map(|services| services.storage.clone())
    }

    /// Takes the last error raised by background persistence or observation.
    pub fn take_storage_error(&self) -> Option<RecentControlError> {
        self.services()
            .and_then(|services| services.error.borrow_mut().take())
    }

    fn retain_storage_error(&self, error: RecentControlError) {
        if let Some(services) = self.services() {
            services.error.replace(Some(error));
        }
    }

    // Without persistence the signal is delivered immediately; opened managers coalesce changes
    // behind a timeout like GTK's recent manager.
    fn queue_changed(&self) -> Result<(), RecentControlError> {
        let Some(services) = self.services() else {
            let normal = self.0.changed.snapshot_ids();
            let after = self.0.changed_after.snapshot_ids();
            self.publish_size();
            self.deliver_changed(&normal, &after, &Rc::new(Cell::new(false)));
            return Ok(());
        };
        let main_loop = services
            .main_loop
            .upgrade()
            .ok_or(RecentControlError::Storage(RecentStorageError::Closed))?;
        if services.timeout.get().is_none() {
            let weak = self.downgrade();
            let source = main_loop
                .timeout_add(RECENT_CHANGE_DELAY_MILLISECONDS, move || {
                    if let Some(manager) = weak.upgrade() {
                        if let Some(services) = manager.services() {
                            services.timeout.set(None);
                            services.change_age.set(0);
                        }
                        manager.begin_changed();
                    }
                    false
                })
                .map_err(|error| RecentControlError::Storage(RecentStorageError::Context(error)))?;
            services.timeout.set(Some(source));
            return Ok(());
        }
        let age = services.change_age.get() + 1;
        services.change_age.set(age);
        if age > MAX_RECENT_COALESCED_CHANGES {
            if let Some(source) = services.timeout.take() {
                main_loop.source_remove(source);
            }
            services.change_age.set(0);
            self.begin_changed();
        }
        Ok(())
    }

    fn begin_changed(&self) {
        let Some(services) = self.services() else {
            return;
        };
        let Some(main_loop) = services.main_loop.upgrade() else {
            self.retain_storage_error(RecentControlError::Storage(RecentStorageError::Closed));
            return;
        };
        if services.running.replace(true) {
            services.again.set(true);
            return;
        }
        let manager = self.clone();
        let run = RecentChangedRun {
            services,
            manager: self.downgrade(),
        };
        main_loop.context().spawn_local(async move {
            if let Err(error) = manager.emit_changed().await {
                manager.retain_storage_error(error);
            }
            drop(run);
        });
    }

    /// Writes dirty items (dropping ones older than gtk-recent-files-max-age) or loads a newer
    /// external file. Edits made while the write is pending keep the file dirty.
    pub async fn changed_default(&self) -> Result<(), RecentControlError> {
        let Some(services) = self.services() else {
            return Ok(());
        };
        let revision = self.revision();
        if !services.dirty.get() {
            let pending = services.pending_external.borrow_mut().take();
            let contents = match pending {
                Some(contents) => contents,
                None => {
                    let read = services
                        .storage
                        .read()
                        .map_err(RecentControlError::Storage)?;
                    read.await.map_err(RecentControlError::Storage)?.contents
                }
            };
            if self.revision() != revision || services.dirty.get() {
                return Err(RecentControlError::StaleOperation);
            }
            let admitted = self.admit_external(&services, contents);
            self.publish_size();
            return admitted;
        }
        let mut items = self.get_items();
        let enabled =
            recent_setting_bool(services.settings.as_ref(), "gtk-recent-files-enabled", true);
        let age = recent_setting_integer(
            services.settings.as_ref(),
            "gtk-recent-files-max-age",
            DEFAULT_RECENT_MAX_AGE_DAYS,
        );
        if !enabled || age == 0 {
            items.clear();
        } else if age > 0 {
            let now = unix_now();
            items.retain(|item| {
                now.saturating_sub(item.get_modified()) / RECENT_SECONDS_PER_DAY <= age
            });
        }
        items.truncate(MAX_PERSISTED_RECENT_ITEMS);
        let contents: Arc<str> = Arc::from(encode_recent_xbel(&items)?);
        let write = services
            .storage
            .write(contents)
            .map_err(RecentControlError::Storage)?;
        let outcome = write.await.map_err(RecentControlError::Storage)?;
        services.observed.replace(outcome.contents);
        services.pending_external.borrow_mut().take();
        if self.revision() == revision {
            self.store_items(items.into_iter().rev(), false);
            services.dirty.set(false);
            self.publish_size();
        }
        Ok(())
    }

    fn admit_external(
        &self,
        services: &RecentManagerServices,
        contents: Option<Arc<str>>,
    ) -> Result<(), RecentControlError> {
        if *services.observed.borrow() == contents {
            return Ok(());
        }
        let items = contents
            .as_deref()
            .map(parse_recent_xbel)
            .transpose()?
            .unwrap_or_default();
        self.store_items(items.into_iter().rev(), true);
        services.observed.replace(contents);
        Ok(())
    }

    // Periodic poll of the file; a changed external file is queued for the next changed run.
    fn begin_external_observation(&self) {
        let Some(services) = self.services() else {
            return;
        };
        let Some(main_loop) = services.main_loop.upgrade() else {
            return;
        };
        if services.running.get() || services.dirty.get() || services.storage.is_busy() {
            return;
        }
        let read = match services.storage.read() {
            Ok(read) => read,
            Err(error) => {
                self.retain_storage_error(RecentControlError::Storage(error));
                return;
            }
        };
        services.running.set(true);
        let manager = self.clone();
        let revision = self.revision();
        let run = RecentChangedRun {
            services,
            manager: self.downgrade(),
        };
        main_loop.context().spawn_local(async move {
            let result = read
                .await
                .map_err(RecentControlError::Storage)
                .and_then(|outcome| {
                    if manager.revision() != revision || run.services.dirty.get() {
                        return Err(RecentControlError::StaleOperation);
                    }
                    let changed = *run.services.observed.borrow() != outcome.contents
                        && run.services.pending_external.borrow().as_ref()
                            != Some(&outcome.contents);
                    if changed {
                        run.services
                            .pending_external
                            .replace(Some(outcome.contents));
                    }
                    Ok(changed)
                });
            let result = match result {
                Ok(true) => manager.queue_changed(),
                Ok(false) => Ok(()),
                Err(error) => Err(error),
            };
            if let Err(error) = result {
                manager.retain_storage_error(error);
            }
            drop(run);
        });
    }
}

fn recent_setting_bool(
    settings: Option<&crate::settings::Settings>,
    name: &str,
    fallback: bool,
) -> bool {
    match settings.and_then(|settings| settings.get(name).ok()) {
        Some(crate::settings::SettingValue::Boolean(value)) => value,
        _ => fallback,
    }
}

fn recent_setting_integer(
    settings: Option<&crate::settings::Settings>,
    name: &str,
    fallback: i64,
) -> i64 {
    match settings.and_then(|settings| settings.get(name).ok()) {
        Some(crate::settings::SettingValue::Integer(value)) => value,
        _ => fallback,
    }
}

fn bookmark_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

fn bookmark_unquote(text: &str) -> Result<String, RecentControlError> {
    let mut output = String::new();
    let mut quote = None;
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match (quote, character) {
            (Some('\''), '\'') => quote = None,
            (Some('\''), character) => output.push(character),
            (Some('"'), '"') => quote = None,
            (Some('"'), '\\') => {
                let next = chars
                    .next()
                    .ok_or_else(|| bookmark_error("unterminated command escape"))?;
                if matches!(next, '$' | '`' | '"' | '\\') {
                    output.push(next);
                } else if next != '\n' {
                    output.push('\\');
                    output.push(next);
                }
            }
            (None, '\'' | '"') => quote = Some(character),
            (None, '\\') => {
                let next = chars
                    .next()
                    .ok_or_else(|| bookmark_error("unterminated command escape"))?;
                if next != '\n' {
                    output.push(next);
                }
            }
            (_, character) => output.push(character),
        }
    }
    if quote.is_some() {
        return Err(bookmark_error("unterminated command quote"));
    }
    Ok(output)
}

struct RecentEnvironmentInner {
    main_loop: crate::context::MainLoop,
    settings: Option<crate::settings::Settings>,
    filename: PathBuf,
    manager: RefCell<Option<RecentManager>>,
    application_defaults: RefCell<Option<RecentApplicationDefaults>>,
    opening: Cell<bool>,
}

/// A caller-owned environment retains one default manager. Resolving a default
/// path reads environment values only; file I/O begins at explicit get_default.
#[derive(Clone)]
pub struct RecentEnvironment(Rc<RecentEnvironmentInner>);

impl RecentEnvironment {
    pub fn new(
        main_loop: crate::context::MainLoop,
        settings: Option<crate::settings::Settings>,
        filename: Option<PathBuf>,
    ) -> Result<Self, RecentControlError> {
        let filename = filename.map(Ok).unwrap_or_else(Self::default_filename)?;
        if filename.as_os_str().is_empty() {
            return Err(bookmark_error("empty default filename"));
        }
        Ok(Self(Rc::new(RecentEnvironmentInner {
            main_loop,
            settings,
            filename,
            manager: RefCell::new(None),
            application_defaults: RefCell::new(None),
            opening: Cell::new(false),
        })))
    }

    /// An environment timing its sources on the context's default loop (gtk_main's, as GTK's
    /// default-context sources); Closed when the context has no default loop.
    pub fn for_default_loop(
        context: &crate::context::MainContext,
        settings: Option<crate::settings::Settings>,
        filename: Option<PathBuf>,
    ) -> Result<Self, RecentControlError> {
        let main_loop = context
            .default_main_loop()
            .ok_or(RecentControlError::Storage(RecentStorageError::Closed))?;
        Self::new(main_loop, settings, filename)
    }

    pub fn set_application_defaults(&self, defaults: Option<RecentApplicationDefaults>) {
        *self.0.application_defaults.borrow_mut() = defaults.clone();
        let manager = self.0.manager.borrow().clone();
        if let Some(manager) = manager {
            manager.set_application_defaults(defaults);
        }
    }

    pub fn default_filename() -> Result<PathBuf, RecentControlError> {
        let directory = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME")
                    .map(PathBuf::from)
                    .filter(|path| path.is_absolute())
                    .map(|path| path.join(".local/share"))
            })
            .ok_or_else(|| bookmark_error("no absolute user data directory"))?;
        Ok(directory.join("recently-used.xbel"))
    }

    pub async fn get_default(&self) -> Result<RecentManager, RecentControlError> {
        if let Some(manager) = self.0.manager.borrow().clone() {
            return Ok(manager);
        }
        if self.0.opening.replace(true) {
            return Err(RecentControlError::Storage(RecentStorageError::Busy));
        }
        struct Opening<'a>(&'a Cell<bool>);
        impl Drop for Opening<'_> {
            fn drop(&mut self) {
                self.0.set(false);
            }
        }
        let _opening = Opening(&self.0.opening);
        let manager = RecentManager::open(
            self.0.filename.clone(),
            &self.0.main_loop,
            self.0.settings.clone(),
            None,
        )
        .await?;
        manager.set_application_defaults(self.0.application_defaults.borrow().clone());
        self.0.manager.replace(Some(manager.clone()));
        Ok(manager)
    }
}
