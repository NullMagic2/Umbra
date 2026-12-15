//! Module: hex_toolkit.file_chooser
//! Purpose: Own local file selection, async folder observations and concrete chooser controls.
//! Created: 2026-10-25
//! Architecture: Filesystem workers return listings, search crawls and folder results;
//! MainContext applies the latest request to the GTK template: PlacesSidebar, path bar,
//! TreeView columns, search entry, new-folder popover and filter combo. Metadata is an
//! observation, never an open-file grant. Remote transports stay external.
//! Provenance: GTK 3.24.52 FileChooser/FileChooserWidget contracts, GTK Team, LGPL-2.0-or-later.

use crate::box_layout::BoxOrientation;
use crate::context::{MainContext, TaskId};
use crate::dialog::ResponseId;
use crate::entry::{Entry, EntryError};
use crate::file_filter::{
    FileFilter, FileFilterFlags, FileFilterInfo, FilterMimeDatabase, FilterMimeSnapshot,
};
use crate::identity::OwnerId;
use crate::places_sidebar::{DesktopBookmark, DesktopPlaces, PlaceLocation, UserDirectory};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, Label, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
#[cfg(unix)]
use std::ffi::OsString;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::rc::{Rc, Weak};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::SystemTime;

const URI_HEX: &[u8; 16] = b"0123456789ABCDEF";
const URI_ESCAPE_BYTES: usize = 3;
const URI_HEX_NIBBLE_BITS: u32 = 4;
const URI_HEX_NIBBLE_MASK: u8 = 0x0f;
pub(crate) const FILE_URI_PREFIX: &str = "file://";
const FILE_CHOOSER_SPACING: i16 = 6;
const NAVIGATION_STYLE: &str = "
    button#fileNavigation { font-size: 20px; font-weight: bold; min-width: 22px; padding: 1px 6px; background-color: transparent; border: 0; }
    button#fileNavigation:disabled { color: #696d75; }
    button#fileNavigation:hover, button#fileSearch:hover { background-color: rgba(128,128,128,0.22); }
    entry#fileSearch:focus { border-color: #0078d4; caret-color: #0078d4; }
    button#fileSearch { border: 0; background-color: transparent; }
    button#fileLocation, entry#fileLocation { border: 1px solid rgba(128,128,128,0.28); background-color: rgba(128,128,128,0.12); padding: 6px 10px; border-radius: 9px; }
    entry#fileLocation:focus { border: 2px solid #db7042; padding: 5px 9px; }
";
const NAME_COLUMN: usize = 0;
const ICON_COLUMN: usize = 1;
const LOCATION_COLUMN: usize = 2;
const SIZE_COLUMN: usize = 3;
const TYPE_COLUMN: usize = 4;
const MODIFIED_COLUMN: usize = 5;
const SENSITIVE_COLUMN: usize = 6;
const APPEND_ROW: i32 = -1;
const CONTEXT_MENU_BUTTON: u32 = 3;
const ELLIPSIZE_END: i32 = 3;
const RIGHT_ALIGNED: f32 = 1.0;
const FOLDER_ICON: &str = "folder";
const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";
const RECENT_PLACE_URI: &str = "recent:///";
const NO_SELECTION_LABEL: &str = "(None)";
const OTHER_FOLDER_LABEL: &str = "Other…";
const SECONDS_PER_DAY: i64 = 86_400;
const SECONDS_PER_HOUR: i64 = 3_600;
const SECONDS_PER_MINUTE: i64 = 60;
const HOURS_PER_HALF_DAY: i64 = 12;
const DAYS_PER_WEEK: i64 = 7;
const SIZE_UNIT: f64 = 1000.0;
const SIZE_UNITS: [&str; 6] = ["kB", "MB", "GB", "TB", "PB", "EB"];
const WEEKDAYS: [&str; 7] = ["Thu", "Fri", "Sat", "Sun", "Mon", "Tue", "Wed"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const ZONEINFO_DIRECTORY: &str = "/usr/share/zoneinfo";
const LOCALTIME_FILE: &str = "/etc/localtime";
const TZIF_MAGIC: &[u8; 4] = b"TZif";
const TZIF_HEADER_BYTES: usize = 44;
const TZIF_COUNTS_OFFSET: usize = 20;
const TZIF_TTINFO_BYTES: usize = 6;
const TZIF_V1_LEAP_BYTES: usize = 8;
const TZIF_V1_TIME_BYTES: usize = 4;
const TZIF_V2_TIME_BYTES: usize = 8;
const TZIF_VERSION_OFFSET: usize = 4;
const TZIF_MAX_BYTES: u64 = 1 << 20;
const CIVIL_ERA_DAYS: i64 = 146_097;
const CIVIL_EPOCH_SHIFT: i64 = 719_468;
const CIVIL_ERA_YEARS: i64 = 400;
const CIVIL_MARCH_BASED_MONTHS: i64 = 153;
const CIVIL_YEAR_DAYS: i64 = 365;
const CIVIL_FOUR_YEAR_DAYS: i64 = 1_460;
const CIVIL_CENTURY_DAYS: i64 = 36_524;
const NEW_FOLDER_DOT: &str = "A folder cannot be called “.”";
const NEW_FOLDER_DOT_DOT: &str = "A folder cannot be called “..”";
const NEW_FOLDER_SLASH: &str = "Folder names cannot contain “/”";
const NEW_FOLDER_EXISTS: &str = "A folder with that name already exists";
const NEW_FILE_EXISTS: &str = "A file with that name already exists";
const FOLDER_DISPLAY_ERROR: &str = "The folder contents could not be displayed";
const FOLDER_CREATE_ERROR: &str = "The folder could not be created";
const FOLDER_OVER_FILE_ERROR: &str = "The folder could not be created, as a file with the same \
name already exists.  Try using a different name for the folder, or rename the file first.";
const SEARCH_EMPTY_TITLE: &str = "No Results Found";
const SEARCH_EMPTY_DETAIL: &str = "Try a different search";
const ACCEPT_RESPONSES: [ResponseId; 4] = [
    ResponseId::ACCEPT,
    ResponseId::OK,
    ResponseId::YES,
    ResponseId::APPLY,
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserAction {
    Open,
    Save,
    SelectFolder,
    CreateFolder,
}

fn is_saving(action: FileChooserAction) -> bool {
    matches!(
        action,
        FileChooserAction::Save | FileChooserAction::CreateFolder
    )
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[repr(i32)]
pub enum FileChooserConfirmation {
    #[default]
    Confirm = 0,
    AcceptFilename = 1,
    SelectAgain = 2,
}

#[derive(Clone, Debug)]
pub struct FileChooserOverwriteRequest {
    pub file: FileLocation,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserOperationMode {
    Browse,
    Search,
    Recent,
    OtherLocations,
}

/// A column of the file list; clicking its header sorts by it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum FileChooserSortColumn {
    #[default]
    Name,
    Location,
    Size,
    Type,
    Modified,
}

/// The org.gtk.Settings.FileChooser view keys: column visibility, sort, clock and date format.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FileChooserViewSettings {
    pub show_size_column: bool,
    pub show_type_column: bool,
    pub sort_column: FileChooserSortColumn,
    pub sort_ascending: bool,
    pub sort_directories_first: bool,
    pub clock_24h: bool,
    pub date_with_time: bool,
}

impl Default for FileChooserViewSettings {
    fn default() -> Self {
        Self {
            show_size_column: true,
            show_type_column: true,
            sort_column: FileChooserSortColumn::Name,
            sort_ascending: true,
            sort_directories_first: false,
            clock_24h: true,
            date_with_time: false,
        }
    }
}

/// A chooser's desktop services: places (home, XDG dirs, bookmarks, mounts), search title,
/// folder metadata and clipboard. Default discovers places, as GTK does at construction.
#[derive(Clone)]
pub struct FileChooserDesktopSettings {
    pub places: DesktopPlaces,
    pub location_title: Option<String>,
    pub folder_display_name: Option<FileChooserFile>,
    pub clipboard: Option<crate::clipboard::Clipboard>,
}

impl Default for FileChooserDesktopSettings {
    fn default() -> Self {
        Self::with_places(DesktopPlaces::discover())
    }
}

impl FileChooserDesktopSettings {
    pub fn with_places(places: DesktopPlaces) -> Self {
        Self {
            places,
            location_title: None,
            folder_display_name: None,
            clipboard: None,
        }
    }

    pub fn home(&self) -> Option<FileLocation> {
        let home = self.places.home.as_deref()?;
        FileLocation::from_path(home).ok()
    }

    /// g_get_user_special_dir for the desktop, which may equal home ("disabled").
    pub fn desktop(&self) -> Option<FileLocation> {
        let desktop = self.places.user_directory(UserDirectory::Desktop)?;
        FileLocation::from_path(desktop).ok()
    }

    /// Local bookmarks in file order with their stored labels.
    pub fn bookmarks(&self) -> Vec<(FileLocation, Option<String>)> {
        self.places
            .bookmarks
            .iter()
            .filter_map(|bookmark| {
                let file = FileLocation::from_uri(bookmark.location.uri()).ok()?;
                Some((file, bookmark.label.clone()))
            })
            .collect()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserWidgetActionKind {
    DesktopFolder,
    DownFolder,
    HomeFolder,
    LocationPopup,
    LocationPopupOnPaste,
    LocationTogglePopup,
    PlacesShortcut,
    QuickBookmark,
    RecentShortcut,
    SearchShortcut,
    ShowHidden,
    UpFolder,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChooserWidgetAction {
    DesktopFolder,
    DownFolder,
    HomeFolder,
    LocationPopup(Option<String>),
    LocationPopupOnPaste,
    LocationTogglePopup,
    PlacesShortcut,
    QuickBookmark(i32),
    RecentShortcut,
    SearchShortcut,
    ShowHidden,
    UpFolder,
}

impl FileChooserWidgetAction {
    pub fn kind(&self) -> FileChooserWidgetActionKind {
        use FileChooserWidgetActionKind as K;
        match self {
            Self::DesktopFolder => K::DesktopFolder,
            Self::DownFolder => K::DownFolder,
            Self::HomeFolder => K::HomeFolder,
            Self::LocationPopup(_) => K::LocationPopup,
            Self::LocationPopupOnPaste => K::LocationPopupOnPaste,
            Self::LocationTogglePopup => K::LocationTogglePopup,
            Self::PlacesShortcut => K::PlacesShortcut,
            Self::QuickBookmark(_) => K::QuickBookmark,
            Self::RecentShortcut => K::RecentShortcut,
            Self::SearchShortcut => K::SearchShortcut,
            Self::ShowHidden => K::ShowHidden,
            Self::UpFolder => K::UpFolder,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserWidgetProperty {
    SearchMode,
    Subtitle,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FileChooserWidgetPropertyValue {
    SearchMode(bool),
    Subtitle(Option<String>),
}

#[derive(Clone, Debug)]
pub struct FileChooserWidgetNotification {
    pub property: FileChooserWidgetProperty,
    pub value: FileChooserWidgetPropertyValue,
}

pub trait FileChooserWidgetClass {
    fn action(
        &self,
        chooser: &FileChooser,
        action: &FileChooserWidgetAction,
    ) -> Result<Option<TaskId>, FileChooserError> {
        chooser.widget_action_default(action)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FileLocation {
    path: PathBuf,
    uri: String,
}

impl FileLocation {
    pub fn from_path(path: &Path) -> Result<Self, FileChooserError> {
        if !path.is_absolute() {
            return Err(FileChooserError::RelativePath);
        }
        let normalized = normalize_path(path)?;
        let encoded = encode_uri_path(&path_bytes(&normalized)?)?;
        Ok(Self {
            path: normalized,
            uri: format!("{FILE_URI_PREFIX}{encoded}"),
        })
    }

    pub fn from_uri(uri: &str) -> Result<Self, FileChooserError> {
        let suffix = uri
            .strip_prefix(FILE_URI_PREFIX)
            .ok_or(FileChooserError::RemoteUnsupported)?;
        let encoded = if suffix.starts_with('/') {
            suffix
        } else {
            suffix
                .strip_prefix("localhost/")
                .map(|suffix| &uri[uri.len() - suffix.len() - 1..])
                .ok_or(FileChooserError::RemoteUnsupported)?
        };
        if encoded.contains(['?', '#']) {
            return Err(FileChooserError::InvalidUri);
        }
        let bytes = decode_uri_path(encoded)?;
        Self::from_path(&path_from_bytes(bytes)?)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn uri(&self) -> &str {
        &self.uri
    }
}

#[derive(Clone, Debug)]
pub struct FileChooserFile {
    location: FileLocation,
    display_name: String,
    directory: bool,
    hidden: bool,
    mime_type: Option<String>,
    size: Option<u64>,
    modified: Option<SystemTime>,
}

impl FileChooserFile {
    pub fn from_observation(
        location: FileLocation,
        display_name: &str,
        directory: bool,
        hidden: bool,
        mime_type: Option<&str>,
    ) -> Self {
        Self {
            location,
            display_name: display_name.to_owned(),
            directory,
            hidden,
            mime_type: mime_type.map(str::to_owned),
            size: None,
            modified: None,
        }
    }

    /// Adds the size and modification time shown by the Size and Modified columns.
    pub fn with_details(mut self, size: Option<u64>, modified: Option<SystemTime>) -> Self {
        self.size = size;
        self.modified = modified;
        self
    }

    pub fn size(&self) -> Option<u64> {
        self.size
    }

    pub fn modified(&self) -> Option<SystemTime> {
        self.modified
    }

    pub fn location(&self) -> &FileLocation {
        &self.location
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    pub fn is_directory(&self) -> bool {
        self.directory
    }

    pub fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn mime_type(&self) -> Option<&str> {
        self.mime_type.as_deref()
    }
}

pub trait FileChooserMetadataProvider: Send + Sync {
    fn mime_type(
        &self,
        path: &Path,
        metadata: &std::fs::Metadata,
    ) -> Result<Option<String>, String>;
}

#[derive(Debug)]
pub enum FileChooserError {
    Dialog(crate::dialog::DialogWindowError),
    Window(String),
    InvalidValue,
    ConstructOnly,
    Widget(WidgetError),
    Box(WidgetBoxError),
    Entry(EntryError),
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Metadata {
        path: PathBuf,
        message: String,
    },
    ThreadSpawn(io::Error),
    Busy,
    Cancelled,
    FolderCreationDisabled,
    /// A newer request or state change superseded this one.
    Stale,
    InteriorNul,
    RelativePath,
    InvalidUri,
    UnsupportedEncoding,
    RemoteUnsupported,
    WrongAction,
    UnknownFile,
    UnknownChoice,
    UnknownOption,
    UnknownFilter,
    Duplicate,
    ReentrantRefresh,
    /// A composed template widget refused an update.
    Component(String),
}

fn component(error: impl fmt::Debug) -> FileChooserError {
    FileChooserError::Component(format!("{error:?}"))
}

impl fmt::Display for FileChooserError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "file chooser: {self:?}")
    }
}

impl std::error::Error for FileChooserError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::ThreadSpawn(source) => Some(source),
            Self::Dialog(e) => Some(e),
            Self::Widget(e) => Some(e),
            Self::Box(e) => Some(e),
            Self::Entry(e) => Some(e),
            _ => None,
        }
    }
}

impl From<crate::dialog::DialogWindowError> for FileChooserError {
    fn from(error: crate::dialog::DialogWindowError) -> Self {
        Self::Dialog(error)
    }
}

impl From<WidgetError> for FileChooserError {
    fn from(e: WidgetError) -> Self {
        Self::Widget(e)
    }
}

impl From<WidgetBoxError> for FileChooserError {
    fn from(e: WidgetBoxError) -> Self {
        Self::Box(e)
    }
}

impl From<EntryError> for FileChooserError {
    fn from(e: EntryError) -> Self {
        Self::Entry(e)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserProperty {
    Action,
    CreateFolders,
    DoOverwriteConfirmation,
    ExtraWidget,
    Filter,
    LocalOnly,
    PreviewWidget,
    PreviewWidgetActive,
    SelectMultiple,
    ShowHidden,
    UsePreviewLabel,
}

#[derive(Clone)]
pub enum FileChooserPropertyValue {
    Action(FileChooserAction),
    CreateFolders(bool),
    DoOverwriteConfirmation(bool),
    ExtraWidget(Option<OwnedWidget>),
    Filter(Option<FileFilter>),
    LocalOnly(bool),
    PreviewWidget(Option<OwnedWidget>),
    PreviewWidgetActive(bool),
    SelectMultiple(bool),
    ShowHidden(bool),
    UsePreviewLabel(bool),
}

#[derive(Clone)]
pub struct FileChooserNotification {
    pub property: FileChooserProperty,
}

#[derive(Clone, Debug)]
pub struct FileChooserSelection {
    pub files: Vec<FileLocation>,
    pub preview: Option<FileLocation>,
}

pub trait FileChooserClass {
    fn confirm_overwrite(
        &self,
        _chooser: &FileChooser,
        _request: &FileChooserOverwriteRequest,
    ) -> FileChooserConfirmation {
        FileChooserConfirmation::Confirm
    }

    fn current_folder_changed(&self, _chooser: &FileChooser, _folder: &FileLocation) {}

    fn selection_changed(&self, _chooser: &FileChooser, _selection: &FileChooserSelection) {}

    fn update_preview(&self, _chooser: &FileChooser, _file: Option<&FileLocation>) {}

    fn file_activated(&self, _chooser: &FileChooser, _file: &FileLocation) {}
}

struct DefaultChooserClass;

impl FileChooserClass for DefaultChooserClass {}

struct WorkerState<T> {
    result: Option<T>,
    waker: Option<Waker>,
}

// Result of a filesystem call made on its own thread; polling never touches the filesystem.
struct WorkerFuture<T>(Arc<Mutex<WorkerState<T>>>);

impl<T> Future for WorkerFuture<T> {
    type Output = T;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<T> {
        let mut state = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match state.result.take() {
            Some(result) => Poll::Ready(result),
            None => {
                state.waker = Some(cx.waker().clone());
                Poll::Pending
            }
        }
    }
}

fn spawn_worker<T: Send + 'static>(
    name: &str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<WorkerFuture<T>, FileChooserError> {
    let shared = Arc::new(Mutex::new(WorkerState {
        result: None,
        waker: None,
    }));
    let output = shared.clone();
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let result = work();
            let waker = {
                let mut state = output.lock().unwrap_or_else(PoisonError::into_inner);
                state.result = Some(result);
                state.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        })
        .map_err(FileChooserError::ThreadSpawn)?;
    Ok(WorkerFuture(shared))
}

/// A folder read on a worker thread for one folder-change request.
pub struct FileChooserDirectoryListing {
    owner: OwnerId,
    request: u64,
    folder: FileLocation,
    files: Vec<FileChooserFile>,
    missing: Option<FileLocation>,
    activate: Option<FileLocation>,
}

impl FileChooserDirectoryListing {
    pub fn folder(&self) -> &FileLocation {
        &self.folder
    }

    pub fn files(&self) -> &[FileChooserFile] {
        &self.files
    }
}

pub struct FileChooserDirectoryFuture(
    WorkerFuture<Result<FileChooserDirectoryListing, FileChooserError>>,
);

impl Future for FileChooserDirectoryFuture {
    type Output = Result<FileChooserDirectoryListing, FileChooserError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.0).poll(cx)
    }
}

// A packed button whose click handler is disconnected when the entry is dropped.
struct ChooserButton {
    button: Button,
    child: WidgetBoxChildId,
    handler: HandlerId,
}

impl Drop for ChooserButton {
    fn drop(&mut self) {
        self.button.disconnect_clicked(self.handler);
    }
}

fn remove_buttons(
    container: &WidgetBox,
    buttons: impl IntoIterator<Item = ChooserButton>,
) -> Result<(), FileChooserError> {
    for entry in buttons {
        let present = container
            .snapshot()
            .children
            .iter()
            .any(|child| child.id == entry.child);
        if present {
            container.remove(entry.child)?;
        }
    }
    Ok(())
}

// toggle marks a choice added without options (a false/true check box in GTK).
struct Choice {
    id: String,
    label: String,
    options: Vec<(String, String)>,
    toggle: bool,
    // GTK selects nothing in an option list until set_choice; a toggle starts at "false".
    selected: Option<usize>,
    entry: ChooserButton,
}

// A choice button's caption: the label, then the selected option's label when there is one.
fn choice_caption(label: &str, options: &[(String, String)], selected: Option<usize>) -> String {
    match selected {
        Some(index) => format!("{label}: {}", options[index].1),
        None => label.to_owned(),
    }
}

#[derive(Default)]
struct FolderHistory {
    folders: Vec<FileLocation>,
    current: usize,
    requested: Option<usize>,
}

impl FolderHistory {
    // Only applied, non-stale listings enter history. A reload preserves Forward.
    fn visit(&mut self, folder: &FileLocation) {
        if let Some(i) = self
            .requested
            .take()
            .filter(|&i| self.folders.get(i) == Some(folder))
        {
            self.current = i;
        } else if self.folders.get(self.current) != Some(folder) {
            self.folders.truncate(self.current + 1);
            if self.folders.len() >= 100 {
                self.folders.remove(0);
            }
            self.folders.push(folder.clone());
            self.current = self.folders.len() - 1;
        }
    }
}

struct ChooserState {
    history: FolderHistory,
    next_request: u64,
    pending: Option<u64>,
    pending_select: Option<(FileLocation, bool)>,
    folder: Option<FileLocation>,
    files: Vec<FileChooserFile>,
    selection: Vec<FileLocation>,
    cursor: Option<FileLocation>,
    action: FileChooserAction,
    multiple: bool,
    hidden: bool,
    local_only: bool,
    create_folders: bool,
    overwrite: bool,
    // preview-widget-active and use-preview-label, kept here so a destroyed chooser still
    // answers its last values after its template widgets are gone.
    preview_active: bool,
    preview_label: bool,
    filters: Vec<FileFilter>,
    filter: Option<FileFilter>,
    operation_mode: FileChooserOperationMode,
    search_return: FileChooserOperationMode,
    location_visible: bool,
    path_tip: Option<FileLocation>,
    recent_files: Vec<FileChooserFile>,
    places_files: Vec<FileChooserFile>,
    desktop: FileChooserDesktopSettings,
    view: FileChooserViewSettings,
    shortcuts: Vec<FileLocation>,
    search_results: Vec<FileChooserFile>,
    search_running: bool,
}

// GTK 3.24 new-folder popover: "Folder Name" label, name entry, Create button and a message
// label; Create stays insensitive until the name is valid and absent from the folder.
struct FolderControls {
    body: WidgetBox,
    open: Button,
    popover: crate::popover::Popover,
    name: Entry,
    create: Button,
    error: Label,
    handlers: RefCell<Vec<(Button, HandlerId)>>,
    name_handler: Cell<Option<HandlerId>>,
    change_handler: Cell<Option<HandlerId>>,
    check: Cell<u64>,
    check_task: Cell<Option<TaskId>>,
}

impl FolderControls {
    fn new() -> Result<Self, FileChooserError> {
        let body = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let editor = WidgetBox::new(BoxOrientation::Vertical, FILE_CHOOSER_SPACING);
        let row = WidgetBox::new(BoxOrientation::Horizontal, FILE_CHOOSER_SPACING);
        let open = Button::new("New Folder");
        let title = Label::new("Folder Name");
        let name = Entry::new("")?;
        let create = Button::new("Create");
        let error = Label::new("");
        row.pack_start(OwnedWidget::new(name.clone()), true, true, 0)?;
        row.pack_start(OwnedWidget::new(create.clone()), false, true, 0)?;
        for object in [
            OwnedWidget::new(title.clone()),
            OwnedWidget::new(row.clone()),
            OwnedWidget::new(error.clone()),
        ] {
            editor.pack_start(object, false, true, 0)?;
        }
        body.pack_start(OwnedWidget::new(open.clone()), false, true, 0)?;
        for widget in [
            title.widget().clone(),
            row.widget(),
            name.widget().clone(),
            create.widget().clone(),
            error.widget().clone(),
            editor.widget(),
            open.widget().clone(),
        ] {
            widget.set_visible(true)?;
        }
        create.widget().set_sensitive(false)?;
        // The template marks the Create button can-default, as the popover default requires.
        create.widget().set_can_default(true)?;
        let popover = crate::popover::Popover::new(Some(&open.widget())).map_err(component)?;
        popover
            .set_child(Some(&OwnedWidget::new(editor.clone())))
            .map_err(component)?;
        popover
            .set_default_widget(Some(&OwnedWidget::new(create.clone())))
            .map_err(component)?;
        body.widget().set_no_show_all(true)?;
        body.widget().set_visible(false)?;
        Ok(Self {
            body,
            open,
            popover,
            name,
            create,
            error,
            handlers: RefCell::new(Vec::new()),
            name_handler: Cell::new(None),
            change_handler: Cell::new(None),
            check: Cell::new(0),
            check_task: Cell::new(None),
        })
    }
}

impl Drop for FolderControls {
    fn drop(&mut self) {
        for (button, handler) in self.handlers.get_mut().drain(..) {
            button.disconnect_clicked(handler);
        }
        if let Some(handler) = self.name_handler.take() {
            self.name.disconnect_activate(handler);
        }
        if let Some(handler) = self.change_handler.take() {
            self.name.editable().disconnect_change(handler);
        }
    }
}

// The file list: a TreeView over a fresh ListStore per refresh, its five GTK columns and the
// locations shown by each row index.
struct FileListView {
    scrolled: crate::scrolled_window::ScrolledWindow,
    tree: crate::tree_view::TreeView,
    columns: Vec<(
        FileChooserSortColumn,
        crate::tree_view_column::TreeViewColumn,
    )>,
    icons: crate::cell_renderer::CellRendererPixbuf,
    placeholder: Label,
    rows: RefCell<Vec<FileLocation>>,
    syncing: Cell<bool>,
}

struct ChooserInner {
    id: OwnerId,
    state: RefCell<ChooserState>,
    root: WidgetBox,
    paned: crate::paned::Paned,
    sidebar: crate::places_sidebar::PlacesSidebar,
    rows: WidgetBox,
    view: FileListView,
    menu: FileContextMenu,
    back: Button,
    forward: Button,
    up: Button,
    path: Button,
    cancel_location: Button,
    search: Button,
    choices_box: WidgetBox,
    preview_box: WidgetBox,
    preview_body: WidgetBox,
    preview_label: Label,
    extra_box: WidgetBox,
    filter_box: WidgetBox,
    filter_combo: crate::combo_box::ComboBoxText,
    syncing_filter: Cell<bool>,
    location_entry: Entry,
    name_entry: Entry,
    save_box: WidgetBox,
    syncing_name: Cell<bool>,
    new_folder: FolderControls,
    search_entry: Entry,
    subtitle_label: Label,
    context: MainContext,
    mime: RefCell<FilterMimeDatabase>,
    provider: Option<Arc<dyn FileChooserMetadataProvider>>,
    folder_creation: RefCell<Option<(Arc<AtomicBool>, TaskId)>>,
    search_task: RefCell<Option<(Arc<AtomicBool>, TaskId)>>,
    error_dialog: RefCell<Option<crate::dialog::MessageDialog>>,
    class: RefCell<Rc<dyn FileChooserClass>>,
    widget_class: RefCell<Option<Rc<dyn FileChooserWidgetClass>>>,
    refreshing: Cell<bool>,
    filter_handler: Cell<Option<HandlerId>>,
    choices: RefCell<Vec<Choice>>,
    changed: Signal<FileChooserNotification>,
    selection: Signal<FileChooserSelection>,
    folder: Signal<FileLocation>,
    preview: Signal<Option<FileLocation>>,
    activated: Signal<FileLocation>,
    overwrite: Signal<FileChooserOverwriteRequest, Option<FileChooserConfirmation>>,
    folder_created: Signal<FileLocation>,
    actions: Signal<FileChooserWidgetAction>,
    widget_notifications: Signal<FileChooserWidgetNotification>,
    latest: RefCell<Option<Result<(), FileChooserError>>>,
    name_handler: Cell<Option<HandlerId>>,
    location_handler: Cell<Option<HandlerId>>,
    search_handler: Cell<Option<HandlerId>>,
    destroy_handler: Cell<Option<HandlerId>>,
    sidebar_handler: Cell<Option<HandlerId>>,
    input: RefCell<Option<crate::event_controller::EventController>>,
    paste_task: Cell<Option<TaskId>>,
    // The task awaiting DesktopPlacesMonitor changes; it owns the monitor.
    places_task: Cell<Option<TaskId>>,
    places_changed: Signal<()>,
}

impl Drop for ChooserInner {
    fn drop(&mut self) {
        if let Some(task) = self.places_task.take() {
            self.context.cancel(task);
        }
        if let Some((cancelled, task)) = self.folder_creation.get_mut().take() {
            cancelled.store(true, Ordering::Release);
            self.context.cancel(task);
        }
        if let Some((cancelled, task)) = self.search_task.get_mut().take() {
            cancelled.store(true, Ordering::Release);
            self.context.cancel(task);
        }
        if let Some(task) = self.new_folder.check_task.take() {
            self.context.cancel(task);
        }
        if let Some(task) = self.paste_task.take() {
            self.context.cancel(task);
        }
        if let Some(id) = self.destroy_handler.take() {
            self.root.widget().disconnect_changed(id);
        }
        if let Some(id) = self.name_handler.take() {
            self.name_entry.editable().disconnect_change(id);
        }
        if let Some(id) = self.location_handler.take() {
            self.location_entry.disconnect_activate(id);
        }
        if let Some(id) = self.search_handler.take() {
            self.search_entry.editable().disconnect_change(id);
        }
        if let Some(id) = self.sidebar_handler.take() {
            self.sidebar.disconnect(id);
        }
        if let Some(id) = self.filter_handler.take() {
            self.filter_combo.disconnect_changed(id);
        }
        if let Some(controller) = self.input.get_mut().take() {
            let _ = controller.detach();
        }
    }
}

#[derive(Clone)]
pub struct FileChooser(Rc<ChooserInner>);

#[derive(Clone)]
pub struct WeakFileChooser(Weak<ChooserInner>);

impl WeakFileChooser {
    pub fn upgrade(&self) -> Option<FileChooser> {
        self.0.upgrade().map(FileChooser)
    }
}

#[derive(Clone)]
pub struct FileChooserWidget(FileChooser);

impl std::ops::Deref for FileChooserWidget {
    type Target = FileChooser;
    fn deref(&self) -> &FileChooser {
        &self.0
    }
}

impl WidgetObject for FileChooserWidget {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.0.root.show_all_children()
    }
}

impl FileChooserWidget {
    pub fn new(
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
    ) -> Result<Self, FileChooserError> {
        FileChooser::new(action, context, mime, None).map(Self)
    }

    /// As new, with explicit desktop services (FileChooser::with_desktop).
    pub fn with_desktop(
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        desktop: FileChooserDesktopSettings,
    ) -> Result<Self, FileChooserError> {
        FileChooser::with_desktop(action, context, mime, None, desktop).map(Self)
    }

    pub fn chooser(&self) -> FileChooser {
        self.0.clone()
    }
}

// Packs each (child, expand) pair and shows the child.
fn pack_visible(
    container: &WidgetBox,
    children: &[(OwnedWidget, bool)],
) -> Result<(), FileChooserError> {
    for (child, expand) in children {
        container.pack_start(child.clone(), *expand, true, 0)?;
        child.widget_state().set_visible(true)?;
    }
    Ok(())
}

impl FileListView {
    fn new() -> Result<Self, FileChooserError> {
        use crate::cell_renderer::{CellRendererPixbuf, CellRendererText, CellValue};
        use crate::tree_view_column::TreeViewColumn;
        let tree = crate::tree_view::TreeView::new().map_err(component)?;
        let icons = CellRendererPixbuf::new();
        let mut columns = Vec::new();
        let specs = [
            (FileChooserSortColumn::Name, "Name", NAME_COLUMN),
            (FileChooserSortColumn::Location, "Location", LOCATION_COLUMN),
            (FileChooserSortColumn::Size, "Size", SIZE_COLUMN),
            (FileChooserSortColumn::Type, "Type", TYPE_COLUMN),
            (FileChooserSortColumn::Modified, "Modified", MODIFIED_COLUMN),
        ];
        for (kind, title, model_column) in specs {
            let column = TreeViewColumn::new().map_err(component)?;
            column.set_title(title).map_err(component)?;
            column.set_clickable(true);
            column.set_resizable(true);
            if kind == FileChooserSortColumn::Name {
                let icon = icons.renderer();
                column.pack_start(&icon, false).map_err(component)?;
                column
                    .add_attribute(&icon, "icon-name", ICON_COLUMN)
                    .map_err(component)?;
                column
                    .add_attribute(&icon, "sensitive", SENSITIVE_COLUMN)
                    .map_err(component)?;
                column.set_expand(true);
            }
            let text = CellRendererText::new().renderer();
            if matches!(
                kind,
                FileChooserSortColumn::Name | FileChooserSortColumn::Location
            ) {
                text.set_property("ellipsize", CellValue::I32(ELLIPSIZE_END))
                    .map_err(component)?;
            }
            if kind == FileChooserSortColumn::Size {
                text.set_property("xalign", CellValue::F32(RIGHT_ALIGNED))
                    .map_err(component)?;
            }
            column
                .pack_start(&text, kind == FileChooserSortColumn::Name)
                .map_err(component)?;
            column
                .add_attribute(&text, "text", model_column)
                .map_err(component)?;
            column
                .add_attribute(&text, "sensitive", SENSITIVE_COLUMN)
                .map_err(component)?;
            tree.append_column(&column).map_err(component)?;
            columns.push((kind, column));
        }
        tree.set_headers_visible(true).map_err(component)?;
        tree.set_enable_search(false);
        tree.widget().set_visible(true)?;
        let scrolled = crate::scrolled_window::ScrolledWindow::new().map_err(component)?;
        scrolled.set_min_content_width(360).map_err(component)?;
        scrolled.set_min_content_height(220).map_err(component)?;
        scrolled
            .set_child(Some(OwnedWidget::new(tree.clone())))
            .map_err(component)?;
        let placeholder = Label::new(format!("{SEARCH_EMPTY_TITLE}\n{SEARCH_EMPTY_DETAIL}"));
        placeholder.widget().set_no_show_all(true)?;
        Ok(Self {
            scrolled,
            tree,
            columns,
            icons,
            placeholder,
            rows: RefCell::new(Vec::new()),
            syncing: Cell::new(false),
        })
    }
}

impl FileChooser {
    pub fn new(
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        provider: Option<Arc<dyn FileChooserMetadataProvider>>,
    ) -> Result<Self, FileChooserError> {
        let desktop = FileChooserDesktopSettings::default();
        Self::with_desktop(action, context, mime, provider, desktop)
    }

    /// As new, with the desktop services passed in instead of discovered from HOME and the
    /// process mount table; explicit places are not re-discovered (set_desktop_settings rules).
    pub fn with_desktop(
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        provider: Option<Arc<dyn FileChooserMetadataProvider>>,
        desktop: FileChooserDesktopSettings,
    ) -> Result<Self, FileChooserError> {
        if desktop
            .folder_display_name
            .as_ref()
            .is_some_and(|metadata| !metadata.directory)
        {
            return Err(FileChooserError::InvalidValue);
        }
        let root = WidgetBox::new(BoxOrientation::Vertical, FILE_CHOOSER_SPACING);
        root.widget()
            .set_constructed_type("GtkFileChooserWidget", "filechooser");
        let vertical = || WidgetBox::new(BoxOrientation::Vertical, FILE_CHOOSER_SPACING);
        let horizontal = || WidgetBox::new(BoxOrientation::Horizontal, FILE_CHOOSER_SPACING);
        let (rows, choices_box, browse) = (vertical(), vertical(), vertical());
        let (preview_box, preview_body, extra_box) = (vertical(), vertical(), vertical());
        let (filter_box, header) = (horizontal(), horizontal());
        let (save_box, files_box, extra_and_filters) = (horizontal(), horizontal(), horizontal());
        let preview_label = Label::new("");
        let location_entry = Entry::new("")?;
        let name_entry = Entry::new("")?;
        name_entry.set_activates_default(true);
        let name_label = Label::new("Name:");
        let new_folder = FolderControls::new()?;
        let search_entry = Entry::new("")?;
        search_entry.widget().set_name(Some("fileSearch"))?;
        // Type-to-search focuses the entry from the chooser's capture handler,
        // before an event has passed through the entry's timing controller.
        if let Some(main_loop) = context.default_main_loop() {
            search_entry.set_cursor_blink_main_loop(Some(main_loop))?;
        }
        let subtitle_label = Label::new("");
        let view = FileListView::new()?;
        let menu = FileContextMenu::new(&view.tree.widget())?;
        let filter_combo = crate::combo_box::ComboBoxText::new().map_err(component)?;
        let sidebar =
            crate::places_sidebar::PlacesSidebar::new(Default::default()).map_err(component)?;
        let nav = |label: &str, tooltip: &str| -> Result<Button, FileChooserError> {
            let button = Button::new(label);
            button.widget().set_name(Some("fileNavigation"))?;
            button.widget().set_tooltip_text(Some(tooltip))?;
            button.set_focus_on_click(false)?;
            Ok(button)
        };
        let back = nav("‹", "Back (Alt+Left)")?;
        let forward = nav("›", "Forward (Alt+Right)")?;
        let up = nav("↑", "Parent folder (Alt+Up)")?;
        let path = nav("/", "Edit or copy location (Ctrl+L)")?;
        path.widget().set_name(Some("fileLocation"))?;
        path.set_alignment(0.0, 0.5).map_err(component)?;
        let cancel_location = nav("×", "Cancel editing (Esc)")?;
        let search = nav("Search", "Search (Ctrl+F)")?;
        search.widget().set_name(Some("fileSearch"))?;
        location_entry.widget().set_name(Some("fileLocation"))?;
        let paned = crate::paned::Paned::new(crate::widget_layout::WidgetLayoutAxis::Horizontal);
        pack_visible(
            &header,
            &[
                (OwnedWidget::new(back.clone()), false),
                (OwnedWidget::new(forward.clone()), false),
                (OwnedWidget::new(up.clone()), false),
                (OwnedWidget::new(path.clone()), true),
                (OwnedWidget::new(location_entry.clone()), true),
                (OwnedWidget::new(cancel_location.clone()), false),
                (OwnedWidget::new(search_entry.clone()), true),
                (OwnedWidget::new(search.clone()), false),
                (OwnedWidget::new(new_folder.body.clone()), false),
            ],
        )?;
        pack_visible(
            &save_box,
            &[
                (OwnedWidget::new(name_label), false),
                (OwnedWidget::new(name_entry.clone()), true),
            ],
        )?;
        pack_visible(
            &rows,
            &[
                (OwnedWidget::new(view.scrolled.clone()), true),
                (OwnedWidget::new(view.placeholder.clone()), false),
            ],
        )?;
        pack_visible(
            &files_box,
            &[
                (OwnedWidget::new(rows.clone()), true),
                (OwnedWidget::new(preview_box.clone()), false),
            ],
        )?;
        pack_visible(
            &filter_box,
            &[(OwnedWidget::new(filter_combo.clone()), false)],
        )?;
        pack_visible(
            &extra_and_filters,
            &[
                (OwnedWidget::new(extra_box.clone()), true),
                (OwnedWidget::new(filter_box.clone()), false),
            ],
        )?;
        pack_visible(
            &browse,
            &[
                (OwnedWidget::new(save_box.clone()), false),
                (OwnedWidget::new(header), false),
                (OwnedWidget::new(subtitle_label.clone()), false),
                (OwnedWidget::new(files_box), true),
                (OwnedWidget::new(choices_box.clone()), false),
                (OwnedWidget::new(extra_and_filters), false),
            ],
        )?;
        paned
            .add_first(OwnedWidget::new(sidebar.clone()))
            .map_err(component)?;
        browse.widget().set_visible(true)?;
        paned
            .add_second(OwnedWidget::new(browse))
            .map_err(component)?;
        sidebar.widget().set_visible(true)?;
        pack_visible(&root, &[(OwnedWidget::new(paned.clone()), true)])?;
        new_folder.body.widget().set_visible(false)?;
        filter_box.widget().set_visible(false)?;
        preview_box.pack_start(OwnedWidget::new(preview_label.clone()), false, true, 0)?;
        preview_box.pack_start(OwnedWidget::new(preview_body.clone()), false, true, 0)?;
        preview_box.widget().set_visible(false)?;
        preview_label.widget().set_visible(true)?;
        preview_body.widget().set_visible(true)?;
        save_box.widget().set_visible(is_saving(action))?;
        search_entry.widget().set_visible(false)?;
        subtitle_label.widget().set_visible(false)?;
        location_entry.widget().set_visible(false)?;
        let chooser = Self(Rc::new(ChooserInner {
            id: OwnerId::new(),
            state: RefCell::new(ChooserState {
                history: FolderHistory::default(),
                next_request: 0,
                pending: None,
                pending_select: None,
                folder: None,
                files: Vec::new(),
                selection: Vec::new(),
                cursor: None,
                action,
                multiple: false,
                hidden: false,
                local_only: true,
                create_folders: true,
                overwrite: false,
                preview_active: true,
                preview_label: true,
                filters: Vec::new(),
                filter: None,
                operation_mode: FileChooserOperationMode::Browse,
                search_return: FileChooserOperationMode::Browse,
                location_visible: false,
                path_tip: None,
                recent_files: Vec::new(),
                places_files: Vec::new(),
                desktop,
                view: FileChooserViewSettings::default(),
                shortcuts: Vec::new(),
                search_results: Vec::new(),
                search_running: false,
            }),
            root,
            paned,
            sidebar,
            rows,
            view,
            menu,
            back,
            forward,
            up,
            path,
            cancel_location,
            search,
            choices_box,
            preview_box,
            preview_body,
            preview_label,
            extra_box,
            filter_box,
            filter_combo,
            syncing_filter: Cell::new(false),
            location_entry,
            name_entry,
            save_box,
            syncing_name: Cell::new(false),
            new_folder,
            search_entry,
            subtitle_label,
            context,
            mime: RefCell::new(mime),
            provider,
            folder_creation: RefCell::new(None),
            search_task: RefCell::new(None),
            error_dialog: RefCell::new(None),
            class: RefCell::new(Rc::new(DefaultChooserClass)),
            widget_class: RefCell::new(None),
            refreshing: Cell::new(false),
            filter_handler: Cell::new(None),
            choices: RefCell::new(Vec::new()),
            changed: Signal::new(),
            selection: Signal::new(),
            folder: Signal::new(),
            preview: Signal::new(),
            activated: Signal::new(),
            overwrite: Signal::new(),
            folder_created: Signal::new(),
            actions: Signal::new(),
            widget_notifications: Signal::new(),
            latest: RefCell::new(None),
            name_handler: Cell::new(None),
            location_handler: Cell::new(None),
            search_handler: Cell::new(None),
            destroy_handler: Cell::new(None),
            sidebar_handler: Cell::new(None),
            input: RefCell::new(None),
            paste_task: Cell::new(None),
            places_task: Cell::new(None),
            places_changed: Signal::new(),
        }));
        let weak = chooser.downgrade();
        let handler = chooser.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(chooser)) = (change, weak.upgrade()) {
                chooser.cancel_paste_requests();
                chooser.cancel_folder_creation();
                chooser.cancel_search();
                chooser.retire_handlers();
            }
        })?;
        chooser.0.destroy_handler.set(Some(handler));
        chooser.sync_entry_clipboards()?;
        chooser.install_folder_controls()?;
        chooser.install_view()?;
        chooser.install_context_menu()?;
        chooser.install_sidebar()?;
        chooser.watch_places()?;
        chooser.install_navigation()?;
        let weak = chooser.downgrade();
        let id = chooser.0.filter_combo.connect_changed(move |_| {
            let Some(chooser) = weak.upgrade().filter(|c| !c.0.syncing_filter.get()) else {
                return;
            };
            let filter = chooser
                .0
                .filter_combo
                .active()
                .and_then(|index| chooser.list_filters().get(index).cloned());
            let result = chooser.set_filter(filter.as_ref());
            chooser.store_result(result);
        });
        chooser.0.filter_handler.set(Some(id));
        let weak = chooser.downgrade();
        let id = chooser
            .0
            .name_entry
            .editable()
            .connect_change(move |event| {
                if event.before.text != event.after.text {
                    let chooser = weak
                        .upgrade()
                        .filter(|chooser| !chooser.0.syncing_name.get());
                    if let Some(chooser) = chooser {
                        {
                            let mut state = chooser.0.state.borrow_mut();
                            state.selection.clear();
                            state.cursor = None;
                        }
                        let result = chooser.publish_selection();
                        chooser.store_result(result);
                    }
                }
            });
        chooser.0.name_handler.set(Some(id));
        let weak = chooser.downgrade();
        let id = chooser.0.location_entry.connect_activate(move |_| {
            if let Some(chooser) = weak.upgrade() {
                let result = chooser
                    .0
                    .location_entry
                    .get_text()
                    .map_err(FileChooserError::from)
                    .and_then(|value| chooser.resolve_location_text(&value))
                    .and_then(|location| {
                        let open = chooser.get_action() == FileChooserAction::Open;
                        chooser.launch_listing(location, None, open).map(drop)
                    });
                chooser.store_result(result);
            }
        });
        chooser.0.location_handler.set(Some(id));
        let weak = chooser.downgrade();
        let id = chooser
            .0
            .search_entry
            .editable()
            .connect_change(move |event| {
                if event.before.text == event.after.text {
                    return;
                }
                if let Some(chooser) = weak.upgrade() {
                    if chooser.get_search_mode() {
                        let result = chooser.start_search().and_then(|()| chooser.refresh_rows());
                        chooser.store_result(result);
                    }
                }
            });
        chooser.0.search_handler.set(Some(id));
        let controller = crate::event_controller::EventController::with_class(
            &chooser.widget(),
            Rc::new(FileChooserWidgetInput(chooser.downgrade())),
        )
        .map_err(|error| FileChooserError::Window(error.to_string()))?;
        // Its keys stand in for GtkFileChooserWidget class bindings.
        controller
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::KeysAfterChainUp);
        *chooser.0.input.borrow_mut() = Some(controller);
        chooser.rebuild_sidebar()?;
        chooser.refresh_rows()?;
        Ok(chooser)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn body(&self) -> WidgetBox {
        self.0.root.clone()
    }

    pub fn name_entry(&self) -> Entry {
        self.0.name_entry.clone()
    }

    pub fn location_entry(&self) -> Entry {
        self.0.location_entry.clone()
    }

    pub fn downgrade(&self) -> WeakFileChooser {
        WeakFileChooser(Rc::downgrade(&self.0))
    }

    fn live(&self) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        Ok(())
    }

    // GObject dispose drops every handler, pending ones of a running emission included.
    fn retire_handlers(&self) {
        let inner = &self.0;
        inner.changed.disconnect_all();
        inner.selection.disconnect_all();
        inner.folder.disconnect_all();
        inner.preview.disconnect_all();
        inner.activated.disconnect_all();
        inner.overwrite.disconnect_all();
        inner.folder_created.disconnect_all();
        inner.actions.disconnect_all();
        inner.widget_notifications.disconnect_all();
        inner.places_changed.disconnect_all();
    }

    // Keeps the outcome of the latest callback-driven operation for take_latest_result.
    fn store_result(&self, result: Result<(), FileChooserError>) {
        self.0.latest.replace(Some(result));
    }

    pub fn take_latest_result(&self) -> Option<Result<(), FileChooserError>> {
        self.0.latest.borrow_mut().take()
    }

    /// Install the snapshot's MIME database, then refilter the rows.
    pub fn apply_mime_snapshot(
        &self,
        snapshot: &FilterMimeSnapshot,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        *self.0.mime.borrow_mut() = snapshot.database.clone();
        self.refresh_rows()
    }

    pub fn set_class(&self, class: Option<Rc<dyn FileChooserClass>>) {
        *self.0.class.borrow_mut() = class.unwrap_or_else(|| Rc::new(DefaultChooserClass));
    }

    fn class(&self) -> Rc<dyn FileChooserClass> {
        self.0.class.borrow().clone()
    }

    fn notify(&self, property: FileChooserProperty) {
        self.0.changed.emit(&FileChooserNotification { property });
    }

    // A button packed into container whose clicks run on_click and keep its result.
    fn add_button(
        &self,
        container: &WidgetBox,
        label: String,
        on_click: impl Fn(&FileChooser) -> Result<(), FileChooserError> + 'static,
    ) -> Result<ChooserButton, FileChooserError> {
        let button = Button::new(label);
        button.widget().set_visible(true)?;
        let weak = self.downgrade();
        let handler = button.connect_clicked(move |_| {
            if let Some(chooser) = weak.upgrade() {
                let result = on_click(&chooser);
                chooser.store_result(result);
            }
        })?;
        let child = container.pack_start(OwnedWidget::new(button.clone()), false, true, 0)?;
        Ok(ChooserButton {
            button,
            child,
            handler,
        })
    }

    pub fn get_action(&self) -> FileChooserAction {
        self.0.state.borrow().action
    }

    pub fn get_select_multiple(&self) -> bool {
        self.0.state.borrow().multiple
    }

    pub fn get_show_hidden(&self) -> bool {
        self.0.state.borrow().hidden
    }

    pub fn get_local_only(&self) -> bool {
        self.0.state.borrow().local_only
    }

    pub fn get_create_folders(&self) -> bool {
        self.0.state.borrow().create_folders
    }

    pub fn get_do_overwrite_confirmation(&self) -> bool {
        self.0.state.borrow().overwrite
    }

    /// GTK answers no current folder while the chooser shows recent files.
    pub fn get_current_folder_file(&self) -> Option<FileLocation> {
        let state = self.0.state.borrow();
        if state.operation_mode == FileChooserOperationMode::Recent {
            return None;
        }
        state.folder.clone()
    }

    pub fn get_current_folder(&self) -> Option<PathBuf> {
        self.get_current_folder_file().map(|file| file.path)
    }

    pub fn get_current_folder_uri(&self) -> Option<String> {
        self.get_current_folder_file().map(|file| file.uri)
    }

    pub fn get_current_name(&self) -> Result<String, FileChooserError> {
        if !is_saving(self.get_action()) {
            return Err(FileChooserError::WrongAction);
        }
        Ok(self.0.name_entry.get_text()?)
    }

    /// Puts any text in the name entry, as GTK does; the entry change drops the selection.
    pub fn set_current_name(&self, name: &str) -> Result<(), FileChooserError> {
        self.live()?;
        if !is_saving(self.get_action()) {
            return Err(FileChooserError::WrongAction);
        }
        self.0.state.borrow_mut().pending_select = None;
        self.0.name_entry.set_text(name)?;
        Ok(())
    }

    pub fn get_files(&self) -> Result<Vec<FileLocation>, FileChooserError> {
        let (action, selection, folder) = {
            let state = self.0.state.borrow();
            (state.action, state.selection.clone(), state.folder.clone())
        };
        if !selection.is_empty() {
            return Ok(selection);
        }
        if is_saving(action) {
            let name = self.get_current_name()?;
            if !name.is_empty() {
                // The typed text resolves against the current folder, like the GTK entry.
                let last = Path::new(&name).components().next_back();
                if !matches!(last, Some(Component::Normal(_))) {
                    return Err(FileChooserError::RelativePath);
                }
                let Some(folder) = folder else {
                    return Ok(Vec::new());
                };
                return Ok(vec![FileLocation::from_path(&folder.path.join(name))?]);
            }
        }
        if action == FileChooserAction::SelectFolder {
            return Ok(folder.into_iter().collect());
        }
        Ok(selection)
    }

    pub fn get_file(&self) -> Result<Option<FileLocation>, FileChooserError> {
        Ok(self.get_files()?.into_iter().next())
    }

    pub fn get_filename(&self) -> Result<Option<PathBuf>, FileChooserError> {
        Ok(self.get_file()?.map(|file| file.path))
    }

    pub fn get_filenames(&self) -> Result<Vec<PathBuf>, FileChooserError> {
        let files = self.get_files()?;
        Ok(files.into_iter().map(|file| file.path).collect())
    }

    pub fn get_uri(&self) -> Result<Option<String>, FileChooserError> {
        Ok(self.get_file()?.map(|file| file.uri))
    }

    pub fn get_uris(&self) -> Result<Vec<String>, FileChooserError> {
        Ok(self.get_files()?.into_iter().map(|file| file.uri).collect())
    }

    pub fn get_preview_file(&self) -> Option<FileLocation> {
        self.0.state.borrow().cursor.clone()
    }

    pub fn get_preview_filename(&self) -> Option<PathBuf> {
        self.get_preview_file().map(|file| file.path)
    }

    pub fn get_preview_uri(&self) -> Option<String> {
        self.get_preview_file().map(|file| file.uri)
    }

    pub fn get_filter(&self) -> Option<FileFilter> {
        self.0.state.borrow().filter.clone()
    }

    pub fn list_filters(&self) -> Vec<FileFilter> {
        self.0.state.borrow().filters.clone()
    }

    pub fn get_preview_widget(&self) -> Option<OwnedWidget> {
        self.0.preview_body.center_widget()
    }

    pub fn get_extra_widget(&self) -> Option<OwnedWidget> {
        self.0.extra_box.center_widget()
    }

    pub fn get_preview_widget_active(&self) -> bool {
        self.0.state.borrow().preview_active
    }

    pub fn get_use_preview_label(&self) -> bool {
        self.0.state.borrow().preview_label
    }

    // The interface setters are GTK's g_object_set: every write notifies, an equal one too.
    pub fn set_action(&self, action: FileChooserAction) -> Result<(), FileChooserError> {
        self.live()?;
        if self.get_action() == action {
            self.notify(FileChooserProperty::Action);
            return Ok(());
        }
        let multiple_changed = {
            let mut state = self.0.state.borrow_mut();
            state.action = action;
            let changed = state.multiple && is_saving(action);
            if changed {
                state.multiple = false;
            }
            state.selection.clear();
            state.cursor = None;
            changed
        };
        self.0.save_box.widget().set_visible(is_saving(action))?;
        // GObject thaws the queued notifies newest first: action, then the select-multiple reset.
        self.notify(FileChooserProperty::Action);
        if multiple_changed {
            self.notify(FileChooserProperty::SelectMultiple);
        }
        self.refresh_widget_chrome()?;
        self.publish_selection()?;
        self.refresh_rows()
    }

    pub fn set_select_multiple(&self, value: bool) -> Result<(), FileChooserError> {
        self.live()?;
        if value && is_saving(self.get_action()) {
            return Err(FileChooserError::WrongAction);
        }
        if self.get_select_multiple() == value {
            self.notify(FileChooserProperty::SelectMultiple);
            return Ok(());
        }
        let selection_changed = {
            let mut state = self.0.state.borrow_mut();
            state.multiple = value;
            let changed = !value && state.selection.len() > 1;
            state.selection.truncate(1);
            changed
        };
        self.notify(FileChooserProperty::SelectMultiple);
        self.0
            .view
            .tree
            .get_selection()
            .set_mode(selection_mode(value))
            .map_err(component)?;
        if selection_changed {
            self.publish_selection()?;
        }
        Ok(())
    }

    pub fn set_show_hidden(&self, value: bool) -> Result<(), FileChooserError> {
        self.live()?;
        if self.get_show_hidden() == value {
            self.notify(FileChooserProperty::ShowHidden);
            return Ok(());
        }
        self.0.state.borrow_mut().hidden = value;
        self.notify(FileChooserProperty::ShowHidden);
        if self.get_search_mode() {
            self.start_search()?;
        }
        self.refresh_rows()
    }

    pub fn set_local_only(&self, value: bool) -> Result<(), FileChooserError> {
        self.live()?;
        if self.get_local_only() == value {
            self.notify(FileChooserProperty::LocalOnly);
            return Ok(());
        }
        self.0.state.borrow_mut().local_only = value;
        self.notify(FileChooserProperty::LocalOnly);
        self.0
            .sidebar
            .set_boolean(crate::places_sidebar::PlacesBoolean::LocalOnly, value)
            .map_err(component)?;
        self.refresh_widget_chrome()
    }

    fn folder_controls_allowed(&self) -> bool {
        self.get_create_folders()
            && self.get_action() != FileChooserAction::Open
            && self.operation_mode() == FileChooserOperationMode::Browse
            && self.0.state.borrow().folder.is_some()
    }

    fn refresh_folder_controls(&self) -> Result<(), FileChooserError> {
        let allowed = self.folder_controls_allowed();
        self.0.new_folder.body.widget().set_visible(allowed)?;
        if !allowed {
            self.0.new_folder.popover.popdown().map_err(component)?;
        }
        Ok(())
    }

    pub fn new_folder_button(&self) -> Button {
        self.0.new_folder.open.clone()
    }

    pub fn new_folder_name_entry(&self) -> Entry {
        self.0.new_folder.name.clone()
    }

    pub fn new_folder_popover(&self) -> crate::popover::Popover {
        self.0.new_folder.popover.clone()
    }

    /// GTK new_folder_button_clicked: clear the name, then pop up the folder-name popover.
    pub fn show_folder_creator(&self) -> Result<(), FileChooserError> {
        self.live()?;
        if !self.folder_controls_allowed() {
            return Err(FileChooserError::FolderCreationDisabled);
        }
        self.0.new_folder.name.set_text("")?;
        self.check_folder_name()?;
        self.0.new_folder.popover.popup().map_err(component)?;
        self.0.new_folder.name.widget().grab_focus()?;
        Ok(())
    }

    // Create runs only while the validated button is sensitive, as the entry activation does.
    fn create_entered_folder(&self) -> Result<(), FileChooserError> {
        if !self.0.new_folder.create.widget().is_sensitive() {
            return Ok(());
        }
        let name = self.0.new_folder.name.get_text()?;
        self.prepare_folder_creation(&name)?;
        self.0.new_folder.popover.popdown().map_err(component)?;
        self.create_folder(&name).map(drop)
    }

    fn set_folder_message(&self, message: &str) -> Result<(), FileChooserError> {
        self.0.new_folder.error.set_text(message)?;
        Ok(())
    }

    /// GTK check_valid_child_name: ".", ".." and "/" are refused at once; any other name is
    /// looked up in the current folder on a worker and Create turns sensitive when it is absent.
    fn check_folder_name(&self) -> Result<(), FileChooserError> {
        let controls = &self.0.new_folder;
        let revision = controls.check.get().wrapping_add(1);
        controls.check.set(revision);
        if let Some(task) = controls.check_task.take() {
            self.0.context.cancel(task);
        }
        controls.create.widget().set_sensitive(false)?;
        let name = controls.name.get_text()?;
        let refusal = match name.as_str() {
            "" => Some(""),
            "." => Some(NEW_FOLDER_DOT),
            ".." => Some(NEW_FOLDER_DOT_DOT),
            name if name.contains('/') => Some(NEW_FOLDER_SLASH),
            _ => None,
        };
        self.set_folder_message(refusal.unwrap_or(""))?;
        let Some(folder) = self.get_current_folder_file().filter(|_| refusal.is_none()) else {
            return Ok(());
        };
        let path = folder.path.join(&name);
        let lookup = spawn_worker("hex-folder-name", move || {
            std::fs::symlink_metadata(&path).map(|metadata| metadata.is_dir())
        })?;
        let weak = self.downgrade();
        let task = self.0.context.spawn_local(async move {
            let found = lookup.await;
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            let controls = &chooser.0.new_folder;
            if controls.check.get() != revision {
                return;
            }
            controls.check_task.set(None);
            let (message, sensitive) = match found {
                Ok(true) => (NEW_FOLDER_EXISTS.to_owned(), false),
                Ok(false) => (NEW_FILE_EXISTS.to_owned(), false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (String::new(), true),
                Err(error) => (error.to_string(), false),
            };
            let result = chooser
                .set_folder_message(&message)
                .and_then(|()| Ok(controls.create.widget().set_sensitive(sensitive)?));
            chooser.store_result(result);
        });
        controls.check_task.set(Some(task));
        Ok(())
    }

    fn install_folder_controls(&self) -> Result<(), FileChooserError> {
        let controls = &self.0.new_folder;
        let actions: [(&Button, fn(&FileChooser) -> Result<(), FileChooserError>); 2] = [
            (&controls.open, FileChooser::show_folder_creator),
            (&controls.create, FileChooser::create_entered_folder),
        ];
        for (button, action) in actions {
            let weak = self.downgrade();
            let handler = button.connect_clicked(move |_| {
                if let Some(chooser) = weak.upgrade() {
                    let result = action(&chooser);
                    chooser.store_result(result);
                }
            })?;
            controls
                .handlers
                .borrow_mut()
                .push((button.clone(), handler));
        }
        let weak = self.downgrade();
        let handler = controls.name.connect_activate(move |_| {
            if let Some(chooser) = weak.upgrade() {
                let result = chooser.create_entered_folder();
                chooser.store_result(result);
            }
        });
        controls.name_handler.set(Some(handler));
        let weak = self.downgrade();
        let handler = controls.name.editable().connect_change(move |event| {
            if event.before.text == event.after.text {
                return;
            }
            if let Some(chooser) = weak.upgrade() {
                let result = chooser.check_folder_name();
                chooser.store_result(result);
            }
        });
        controls.change_handler.set(Some(handler));
        Ok(())
    }

    // Returns the current folder and the new child it names.
    fn prepare_folder_creation(
        &self,
        name: &str,
    ) -> Result<(FileLocation, FileLocation), FileChooserError> {
        self.live()?;
        if !self.get_create_folders() {
            return Err(FileChooserError::FolderCreationDisabled);
        }
        let mut parts = Path::new(name).components();
        if !matches!(parts.next(), Some(Component::Normal(_)))
            || parts.next().is_some()
            || name.contains(['\0', std::path::MAIN_SEPARATOR])
            || matches!(name, "." | "..")
        {
            return Err(FileChooserError::InvalidValue);
        }
        let parent = self
            .get_current_folder_file()
            .ok_or(FileChooserError::UnknownFile)?;
        let target = FileLocation::from_path(&parent.path().join(name))?;
        Ok((parent, target))
    }

    /// Create a subfolder of the current folder on a worker thread, then show it. Cancellation is
    /// checked before the single create-directory call and cannot retract it.
    pub fn create_folder(&self, name: &str) -> Result<TaskId, FileChooserError> {
        if self.0.folder_creation.borrow().is_some() {
            return Err(FileChooserError::Busy);
        }
        let (parent, target) = self.prepare_folder_creation(name)?;
        let cancelled = Arc::new(AtomicBool::new(false));
        let worker_cancelled = cancelled.clone();
        let path = target.path.clone();
        let creation = spawn_worker("hex-folder-create", move || {
            if worker_cancelled.load(Ordering::Acquire) {
                return Err(FileChooserError::Cancelled);
            }
            std::fs::create_dir(&path).map_err(|source| FileChooserError::Io { path, source })
        })?;
        let weak = self.downgrade();
        let task_cancelled = cancelled.clone();
        let task = self.0.context.spawn_local(async move {
            let result = creation.await;
            if let Some(chooser) = weak.upgrade() {
                chooser.0.folder_creation.replace(None);
                let result = if task_cancelled.load(Ordering::Acquire) {
                    result
                } else {
                    chooser.finish_folder_creation(&parent, &target, result)
                };
                chooser.store_result(result);
            }
        });
        self.0.folder_creation.replace(Some((cancelled, task)));
        Ok(task)
    }

    // Feedback and navigation only apply while the chooser still shows the parent folder.
    fn finish_folder_creation(
        &self,
        parent: &FileLocation,
        target: &FileLocation,
        result: Result<(), FileChooserError>,
    ) -> Result<(), FileChooserError> {
        if self.0.state.borrow().folder.as_ref() != Some(parent) {
            return result;
        }
        if let Err(error) = result {
            self.error_message(FOLDER_CREATE_ERROR, &error_detail(&error))?;
            return Err(error);
        }
        self.set_folder_message("")?;
        self.0.folder_created.emit(target);
        self.launch_listing(target.clone(), None, false)?;
        Ok(())
    }

    pub fn cancel_folder_creation(&self) -> bool {
        let pending = self.0.folder_creation.borrow();
        if let Some((cancelled, _)) = pending.as_ref() {
            cancelled.store(true, Ordering::Release);
        }
        pending.is_some()
    }

    pub fn connect_folder_created(&self, callback: impl Fn(&FileLocation) + 'static) -> HandlerId {
        self.0.folder_created.connect(callback)
    }

    pub fn disconnect_folder_created(&self, handler: HandlerId) -> bool {
        self.0.folder_created.disconnect(handler)
    }

    pub fn set_create_folders(&self, value: bool) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.state.borrow_mut().create_folders = value;
        self.refresh_folder_controls()?;
        self.notify(FileChooserProperty::CreateFolders);
        Ok(())
    }

    pub fn set_do_overwrite_confirmation(&self, value: bool) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.state.borrow_mut().overwrite = value;
        self.notify(FileChooserProperty::DoOverwriteConfirmation);
        Ok(())
    }

    pub fn set_preview_widget_active(&self, active: bool) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.preview_box.widget().set_visible(active && self.get_preview_widget().is_some())?;
        self.0.state.borrow_mut().preview_active = active;
        self.notify(FileChooserProperty::PreviewWidgetActive);
        Ok(())
    }

    pub fn set_use_preview_label(&self, visible: bool) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.preview_label.widget().set_visible(visible)?;
        self.0.state.borrow_mut().preview_label = visible;
        self.notify(FileChooserProperty::UsePreviewLabel);
        Ok(())
    }

    pub fn set_preview_widget(&self, widget: Option<&OwnedWidget>) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.preview_body.set_center_widget(widget)?;
        self.0.preview_box.widget().set_visible(widget.is_some() && self.get_preview_widget_active())?;
        self.notify(FileChooserProperty::PreviewWidget);
        Ok(())
    }

    pub fn set_extra_widget(&self, widget: Option<&OwnedWidget>) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.extra_box.set_center_widget(widget)?;
        self.notify(FileChooserProperty::ExtraWidget);
        Ok(())
    }

    pub fn add_filter(&self, filter: &FileFilter) -> Result<(), FileChooserError> {
        self.live()?;
        if self
            .list_filters()
            .iter()
            .any(|item| item.same_filter(filter))
        {
            return Err(FileChooserError::Duplicate);
        }
        self.0.state.borrow_mut().filters.push(filter.clone());
        if self.get_filter().is_none() {
            self.set_filter(Some(filter))?;
        }
        self.rebuild_filter_selector()
    }

    pub fn remove_filter(&self, filter: &FileFilter) -> Result<(), FileChooserError> {
        let index = self
            .list_filters()
            .iter()
            .position(|item| item.same_filter(filter))
            .ok_or(FileChooserError::UnknownFilter)?;
        self.0.state.borrow_mut().filters.remove(index);
        if self
            .get_filter()
            .is_some_and(|item| item.same_filter(filter))
        {
            let next = self.list_filters().into_iter().next();
            self.set_filter(next.as_ref())?;
        }
        self.rebuild_filter_selector()
    }

    /// None clears the filter; while filters are listed, an unlisted filter is ignored (as GTK).
    pub fn set_filter(&self, filter: Option<&FileFilter>) -> Result<(), FileChooserError> {
        self.live()?;
        let same = match (self.get_filter(), filter) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_filter(b),
            _ => false,
        };
        let filters = self.list_filters();
        let unlisted = filter.is_some_and(|filter| {
            !filters.is_empty() && !filters.iter().any(|item| item.same_filter(filter))
        });
        if same || unlisted {
            self.notify(FileChooserProperty::Filter);
            return Ok(());
        }
        self.0.state.borrow_mut().filter = filter.cloned();
        self.notify(FileChooserProperty::Filter);
        self.rebuild_filter_selector()?;
        self.refresh_rows()
    }

    // GTK filter_combo: one text row per listed filter with the current one active; the combo
    // box is hidden while no filter is listed. Rebuilding never feeds back into set_filter.
    fn rebuild_filter_selector(&self) -> Result<(), FileChooserError> {
        let (filters, current) = (self.list_filters(), self.get_filter());
        let combo = &self.0.filter_combo;
        self.0.syncing_filter.set(true);
        let result = (|| {
            combo.remove_all();
            for filter in &filters {
                combo
                    .append_text(&filter.get_name().unwrap_or_default())
                    .map_err(component)?;
            }
            let active = current
                .as_ref()
                .and_then(|current| filters.iter().position(|item| item.same_filter(current)));
            combo.set_active(active).map_err(component)
        })();
        self.0.syncing_filter.set(false);
        result?;
        self.0
            .filter_box
            .widget()
            .set_visible(!filters.is_empty())?;
        Ok(())
    }

    /// Mode files (search adds its crawl) after hidden, query and filter rules; folders bypass
    /// filters, which see the display name plus only the other fields they need, as in GTK.
    pub fn visible_files(&self) -> Result<Vec<FileChooserFile>, FileChooserError> {
        self.live()?;
        let (hidden, files, filter, search) = {
            let state = self.0.state.borrow();
            let search = state.operation_mode == FileChooserOperationMode::Search;
            let mut files = match state.operation_mode {
                FileChooserOperationMode::Recent => state.recent_files.clone(),
                FileChooserOperationMode::OtherLocations => state.places_files.clone(),
                FileChooserOperationMode::Search
                    if state.search_return == FileChooserOperationMode::OtherLocations =>
                {
                    state.places_files.clone()
                }
                _ => state.files.clone(),
            };
            if search {
                for found in &state.search_results {
                    if !files.iter().any(|file| file.location == found.location) {
                        files.push(found.clone());
                    }
                }
            }
            (state.hidden, files, state.filter.clone(), search)
        };
        let mime = self.0.mime.borrow().clone();
        let words = if search {
            search_words(&self.0.search_entry.get_text()?)
        } else {
            Vec::new()
        };
        let mut accepted = Vec::new();
        for file in files {
            if !hidden && file.hidden {
                continue;
            }
            if search && !search_matches(&words, &file.display_name) {
                continue;
            }
            if let (false, Some(filter)) = (file.directory, &filter) {
                let needed = filter.get_needed();
                let info = FileFilterInfo {
                    filename: file
                        .location
                        .path
                        .to_str()
                        .filter(|_| needed.contains(FileFilterFlags::FILENAME)),
                    uri: Some(file.location.uri.as_str())
                        .filter(|_| needed.contains(FileFilterFlags::URI)),
                    display_name: Some(&file.display_name),
                    mime_type: file
                        .mime_type
                        .as_deref()
                        .filter(|_| needed.contains(FileFilterFlags::MIME_TYPE)),
                };
                if !filter.filter(&info, &mime) {
                    continue;
                }
            }
            accepted.push(file);
        }
        Ok(accepted)
    }

    fn selectable(&self, file: &FileChooserFile) -> bool {
        match self.get_action() {
            FileChooserAction::Open | FileChooserAction::Save => true,
            FileChooserAction::SelectFolder | FileChooserAction::CreateFolder => file.directory,
        }
    }

    fn select_observed(
        &self,
        location: &FileLocation,
        exclusive: bool,
    ) -> Result<(), FileChooserError> {
        let visible = self.visible_files()?;
        let file = visible
            .iter()
            .find(|file| file.location == *location)
            .ok_or(FileChooserError::UnknownFile)?;
        if !self.selectable(file) {
            return Err(FileChooserError::WrongAction);
        }
        {
            let mut state = self.0.state.borrow_mut();
            if exclusive || !state.multiple {
                state.selection.clear();
            }
            if !state.selection.contains(location) {
                state.selection.push(location.clone());
            }
            state.cursor = Some(location.clone());
        }
        self.publish_selection()
    }

    pub fn unselect_file(&self, file: &FileLocation) -> Result<(), FileChooserError> {
        self.live()?;
        {
            let mut state = self.0.state.borrow_mut();
            if !state.selection.contains(file) {
                return Ok(());
            }
            state.selection.retain(|selected| selected != file);
            if state.cursor.as_ref() == Some(file) {
                state.cursor = state.selection.first().cloned();
            }
        }
        self.publish_selection()
    }

    pub fn unselect_filename(&self, filename: &Path) -> Result<(), FileChooserError> {
        self.unselect_file(&FileLocation::from_path(filename)?)
    }

    pub fn unselect_uri(&self, uri: &str) -> Result<(), FileChooserError> {
        self.unselect_file(&FileLocation::from_uri(uri)?)
    }

    pub fn unselect_all(&self) -> Result<(), FileChooserError> {
        self.live()?;
        {
            let mut state = self.0.state.borrow_mut();
            state.pending_select = None;
            if state.selection.is_empty() {
                return Ok(());
            }
            state.selection.clear();
            state.cursor = None;
        }
        self.publish_selection()
    }

    pub fn select_all(&self) -> Result<(), FileChooserError> {
        self.live()?;
        if !self.get_select_multiple() {
            return Ok(());
        }
        // GTK maybe_select: browsing selects only files when opening and only folders when
        // selecting a folder; search and recent results are all selected.
        let browse = self.operation_mode() == FileChooserOperationMode::Browse;
        let action = self.get_action();
        let selected: Vec<_> = self
            .visible_files()?
            .iter()
            .filter(|file| match (browse, action) {
                (false, _) => self.selectable(file),
                (true, FileChooserAction::Open) => !file.directory,
                (true, FileChooserAction::SelectFolder) => file.directory,
                (true, _) => false,
            })
            .map(|file| file.location.clone())
            .collect();
        {
            let mut state = self.0.state.borrow_mut();
            state.cursor = selected.first().cloned();
            state.selection = selected;
        }
        self.publish_selection()
    }

    // Selects the matching TreeView rows, updates the preview label, then emits
    // selection-changed and update-preview, each followed by the class handler.
    fn publish_selection(&self) -> Result<(), FileChooserError> {
        self.sync_view_selection()?;
        self.emit_selection()
    }

    fn emit_selection(&self) -> Result<(), FileChooserError> {
        let event = FileChooserSelection {
            files: self.get_files()?,
            preview: self.get_preview_file(),
        };
        let label = event
            .preview
            .as_ref()
            .and_then(|file| file.path.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        self.0.preview_label.set_text(label)?;
        let class = self.class();
        self.0.selection.emit(&event);
        class.selection_changed(self, &event);
        self.0.preview.emit(&event.preview);
        class.update_preview(self, event.preview.as_ref());
        Ok(())
    }

    pub fn activate_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        self.widget().ensure_interactive()?;
        let files = self.visible_files()?;
        let actual = files
            .iter()
            .find(|entry| entry.location == *file)
            .ok_or(FileChooserError::UnknownFile)?;
        if actual.directory {
            return self.set_current_folder_file(file).map(Some);
        }
        self.select_observed(file, false)?;
        self.0.activated.emit(file);
        self.class().file_activated(self, file);
        Ok(None)
    }

    /// Rebuild the TreeView rows from visible_files, then publish the selection.
    pub fn refresh_rows(&self) -> Result<(), FileChooserError> {
        self.live()?;
        if self.0.refreshing.replace(true) {
            return Err(FileChooserError::ReentrantRefresh);
        }
        let result = self.rebuild_rows();
        self.0.refreshing.set(false);
        result?;
        self.publish_selection()
    }

    /// Read a folder on a worker thread; apply the result with apply_listing.
    pub fn observe_folder(
        &self,
        folder: &FileLocation,
    ) -> Result<FileChooserDirectoryFuture, FileChooserError> {
        self.begin_listing(folder.clone(), None, false)
    }

    // A folder listing supersedes any earlier one; a target joins the pending selection,
    // which survives later folder changes until it is applied or cleared, as in GTK.
    fn begin_listing(
        &self,
        folder: FileLocation,
        target: Option<(FileLocation, bool)>,
        open_file: bool,
    ) -> Result<FileChooserDirectoryFuture, FileChooserError> {
        self.live()?;
        let request = {
            let mut state = self.0.state.borrow_mut();
            state.next_request += 1;
            state.pending = Some(state.next_request);
            state.history.requested = None;
            if target.is_some() {
                state.pending_select = target;
            }
            state.next_request
        };
        let owner = self.0.id;
        let provider = self.0.provider.clone();
        let mime = self.0.mime.borrow().clone();
        let worker = spawn_worker("hex-file-chooser", move || {
            read_listing(owner, request, folder, provider.as_deref(), &mime, open_file)
        })?;
        Ok(FileChooserDirectoryFuture(worker))
    }

    fn launch_listing(
        &self,
        folder: FileLocation,
        target: Option<(FileLocation, bool)>,
        open_file: bool,
    ) -> Result<TaskId, FileChooserError> {
        let future = self.begin_listing(folder, target, open_file)?;
        let weak = self.downgrade();
        Ok(self.0.context.spawn_local(async move {
            let observed = future.await;
            if let Some(chooser) = weak.upgrade() {
                let result = observed.and_then(|listing| chooser.apply_listing(listing));
                // GTK error_changing_folder_dialog: a folder that cannot be listed is reported.
                let result = match result {
                    Err(error @ (FileChooserError::Io { .. } | FileChooserError::WrongAction)) => {
                        let shown =
                            chooser.error_message(FOLDER_DISPLAY_ERROR, &error_detail(&error));
                        shown.and(Err(error))
                    }
                    other => other,
                };
                chooser.store_result(result);
            }
        }))
    }

    /// Lists the folder on a worker; a missing folder falls back to its nearest existing
    /// ancestor and then selects the original location there, as GTK does.
    pub fn set_current_folder_file(
        &self,
        folder: &FileLocation,
    ) -> Result<TaskId, FileChooserError> {
        self.launch_listing(folder.clone(), None, false)
    }

    pub fn set_current_folder(&self, folder: &Path) -> Result<TaskId, FileChooserError> {
        self.set_current_folder_file(&FileLocation::from_path(folder)?)
    }

    pub fn set_current_folder_uri(&self, uri: &str) -> Result<TaskId, FileChooserError> {
        self.set_current_folder_file(&FileLocation::from_uri(uri)?)
    }

    /// Select a file of the loaded browse folder now, or list its folder first; a root
    /// location becomes the current folder. Unlisted files select nothing.
    pub fn select_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        self.live()?;
        let Some(folder) = file.path.parent() else {
            return self.set_current_folder_file(file).map(Some);
        };
        let loaded = {
            let state = self.0.state.borrow();
            state.operation_mode == FileChooserOperationMode::Browse
                && state.pending.is_none()
                && state
                    .folder
                    .as_ref()
                    .is_some_and(|current| current.path == folder)
        };
        if loaded {
            // GTK show_and_select_files answers FALSE for a file the loaded folder lacks.
            let listed = self
                .0
                .state
                .borrow()
                .files
                .iter()
                .any(|entry| entry.location == *file);
            if !listed {
                return Err(FileChooserError::UnknownFile);
            }
            self.show_and_select(file, false)?;
            return Ok(None);
        }
        let folder = FileLocation::from_path(folder)?;
        let task = self.launch_listing(folder, Some((file.clone(), false)), false)?;
        Ok(Some(task))
    }

    // GTK show_and_select_files: reveal a hidden file, drop a filter that hides it, then select
    // it when the action allows. Saving mirrors a selected file name into the name entry.
    fn show_and_select(
        &self,
        location: &FileLocation,
        exclusive: bool,
    ) -> Result<(), FileChooserError> {
        let file = {
            let state = self.0.state.borrow();
            state
                .files
                .iter()
                .find(|file| file.location == *location)
                .cloned()
        };
        let Some(file) = file else {
            return Ok(());
        };
        if file.hidden && !self.get_show_hidden() {
            self.set_show_hidden(true)?;
        }
        let shown = |chooser: &Self| -> Result<bool, FileChooserError> {
            let visible = chooser.visible_files()?;
            Ok(visible.iter().any(|item| item.location == *location))
        };
        if !shown(self)? && self.get_filter().is_some() {
            self.set_filter(None)?;
        }
        if !shown(self)? || !self.selectable(&file) {
            return Ok(());
        }
        self.select_observed(location, exclusive)?;
        if is_saving(self.get_action()) && !file.directory {
            self.0.syncing_name.set(true);
            let synced = self.0.name_entry.set_text(&file.display_name);
            self.0.syncing_name.set(false);
            synced?;
        }
        Ok(())
    }

    pub fn select_filename(&self, filename: &Path) -> Result<Option<TaskId>, FileChooserError> {
        self.select_file(&FileLocation::from_path(filename)?)
    }

    pub fn select_uri(&self, uri: &str) -> Result<Option<TaskId>, FileChooserError> {
        self.select_file(&FileLocation::from_uri(uri)?)
    }

    pub fn set_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        self.unselect_all()?;
        self.select_file(file)
    }

    pub fn set_filename(&self, filename: &Path) -> Result<Option<TaskId>, FileChooserError> {
        self.set_file(&FileLocation::from_path(filename)?)
    }

    pub fn set_uri(&self, uri: &str) -> Result<Option<TaskId>, FileChooserError> {
        self.set_file(&FileLocation::from_uri(uri)?)
    }

    /// Show the latest requested folder; superseded or foreign listings are Stale.
    pub fn apply_listing(
        &self,
        listing: FileChooserDirectoryListing,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        if listing.owner != self.0.id {
            return Err(FileChooserError::Stale);
        }
        if self.0.state.borrow().pending != Some(listing.request) {
            return Err(FileChooserError::Stale);
        }
        let old_mode = self.operation_mode();
        let editing_location = self.0.location_entry.widget().has_focus();
        {
            let mut state = self.0.state.borrow_mut();
            state.pending = None;
            if !state
                .path_tip
                .as_ref()
                .is_some_and(|tip| tip.path.starts_with(&listing.folder.path))
            {
                state.path_tip = Some(listing.folder.clone());
            }
            state.operation_mode = FileChooserOperationMode::Browse;
            state.history.visit(&listing.folder);
            state.folder = Some(listing.folder.clone());
            state.files = listing.files;
            state.selection.clear();
            state.cursor = None;
            // GTK leaves the typed-location mode for the path bar on every folder change.
            state.location_visible = false;
        }
        let text = listing.folder.path.to_str().unwrap_or(&listing.folder.uri);
        self.0.path.set_label(text)?;
        if let Some(label) = self.0.path.caption_label() {
            label.set_ellipsize(crate::text_layout::TextEllipsizeMode::Start)?;
        }
        self.0.location_entry.set_text(text)?;
        self.cancel_search();
        self.refresh_widget_chrome()?;
        self.sync_sidebar_location()?;
        if old_mode == FileChooserOperationMode::Search {
            self.notify_widget_property(FileChooserWidgetProperty::SearchMode);
        }
        self.0.folder.emit(&listing.folder);
        self.class().current_folder_changed(self, &listing.folder);
        self.refresh_rows()?;
        if editing_location {
            self.0.view.tree.widget().grab_focus()?;
        }
        let pending = self.0.state.borrow_mut().pending_select.take();
        if let Some((target, exclusive)) = pending {
            self.show_and_select(&target, exclusive)?;
        }
        if let Some(file) = listing.activate {
            self.show_and_select(&file, true)?;
            return self.activate_file(&file).map(drop);
        }
        match listing.missing {
            Some(missing) => self.show_and_select(&missing, false),
            None => Ok(()),
        }
    }

    pub fn add_shortcut_folder(&self, folder: &Path) -> Result<(), FileChooserError> {
        self.add_shortcut_folder_uri(FileLocation::from_path(folder)?.uri())
    }

    /// Appends a places-sidebar shortcut at once; like GTK 3.24 there is no existence or
    /// duplicate check, and removal drops the first matching entry.
    pub fn add_shortcut_folder_uri(&self, uri: &str) -> Result<(), FileChooserError> {
        self.live()?;
        let folder = FileLocation::from_uri(uri)?;
        let place =
            crate::places_sidebar::PlaceLocation::from_uri(folder.uri()).map_err(component)?;
        self.0.state.borrow_mut().shortcuts.push(folder);
        self.0.sidebar.add_shortcut(&place).map_err(component)
    }

    pub fn list_shortcut_folder_uris(&self) -> Vec<String> {
        let state = self.0.state.borrow();
        state
            .shortcuts
            .iter()
            .map(|item| item.uri.clone())
            .collect()
    }

    pub fn list_shortcut_folders(&self) -> Vec<PathBuf> {
        let state = self.0.state.borrow();
        state
            .shortcuts
            .iter()
            .map(|item| item.path.clone())
            .collect()
    }

    pub fn remove_shortcut_folder(&self, folder: &Path) -> Result<(), FileChooserError> {
        self.remove_shortcut_folder_uri(FileLocation::from_path(folder)?.uri())
    }

    /// GTK 3.24 removes the first matching shortcut and reports success, listed or not.
    pub fn remove_shortcut_folder_uri(&self, uri: &str) -> Result<(), FileChooserError> {
        self.live()?;
        let folder = FileLocation::from_uri(uri)?;
        {
            let mut state = self.0.state.borrow_mut();
            let Some(index) = state.shortcuts.iter().position(|entry| *entry == folder) else {
                return Ok(());
            };
            state.shortcuts.remove(index);
        }
        let place =
            crate::places_sidebar::PlaceLocation::from_uri(folder.uri()).map_err(component)?;
        self.0.sidebar.remove_shortcut(&place).map_err(component)
    }

    /// Add a choice button cycling through options; None gives a false/true toggle.
    pub fn add_choice(
        &self,
        id: &str,
        label: &str,
        options: Option<&[(String, String)]>,
    ) -> Result<(), FileChooserError> {
        if id.is_empty() {
            return Err(FileChooserError::UnknownChoice);
        }
        if self.0.choices.borrow().iter().any(|choice| choice.id == id) {
            return Err(FileChooserError::Duplicate);
        }
        let toggle = options.is_none();
        let options = match options {
            Some(options) => options.to_vec(),
            None => vec![
                ("false".to_owned(), "false".to_owned()),
                ("true".to_owned(), "true".to_owned()),
            ],
        };
        if options.is_empty() {
            return Err(FileChooserError::InvalidValue);
        }
        for (index, (option, _)) in options.iter().enumerate() {
            if option.is_empty() || options[..index].iter().any(|(prior, _)| prior == option) {
                return Err(FileChooserError::Duplicate);
            }
        }
        let choice_id = id.to_owned();
        let selected = toggle.then_some(0);
        let caption = choice_caption(label, &options, selected);
        let entry = self.add_button(&self.0.choices_box, caption, move |chooser| {
            let next = chooser
                .0
                .choices
                .borrow()
                .iter()
                .find(|choice| choice.id == choice_id)
                .map(|choice| {
                    let next = choice.selected.map_or(0, |index| index + 1);
                    choice.options[next % choice.options.len()].0.clone()
                });
            match next {
                Some(next) => chooser.set_choice(&choice_id, &next),
                None => Ok(()),
            }
        })?;
        self.0.choices.borrow_mut().push(Choice {
            id: id.to_owned(),
            label: label.to_owned(),
            options,
            toggle,
            selected,
            entry,
        });
        Ok(())
    }

    pub fn get_choice(&self, id: &str) -> Option<String> {
        let choices = self.0.choices.borrow();
        let choice = choices.iter().find(|choice| choice.id == id)?;
        Some(choice.options[choice.selected?].0.clone())
    }

    pub fn set_choice(&self, id: &str, option: &str) -> Result<(), FileChooserError> {
        self.live()?;
        let (button, caption) = {
            let mut choices = self.0.choices.borrow_mut();
            let choice = choices
                .iter_mut()
                .find(|choice| choice.id == id)
                .ok_or(FileChooserError::UnknownChoice)?;
            let index = choice
                .options
                .iter()
                .position(|(value, _)| value == option)
                .ok_or(FileChooserError::UnknownOption)?;
            if choice.selected == Some(index) {
                return Ok(());
            }
            choice.selected = Some(index);
            let caption = choice_caption(&choice.label, &choice.options, choice.selected);
            (choice.entry.button.clone(), caption)
        };
        button.set_label(caption)?;
        Ok(())
    }

    pub fn remove_choice(&self, id: &str) -> Result<(), FileChooserError> {
        let removed = {
            let mut choices = self.0.choices.borrow_mut();
            let index = choices
                .iter()
                .position(|entry| entry.id == id)
                .ok_or(FileChooserError::UnknownChoice)?;
            choices.remove(index)
        };
        remove_buttons(&self.0.choices_box, [removed.entry])
    }

    pub fn property(&self, property: FileChooserProperty) -> FileChooserPropertyValue {
        use FileChooserProperty as P;
        use FileChooserPropertyValue as V;
        match property {
            P::Action => V::Action(self.get_action()),
            P::CreateFolders => V::CreateFolders(self.get_create_folders()),
            P::DoOverwriteConfirmation => {
                V::DoOverwriteConfirmation(self.get_do_overwrite_confirmation())
            }
            P::ExtraWidget => V::ExtraWidget(self.get_extra_widget()),
            P::Filter => V::Filter(self.get_filter()),
            P::LocalOnly => V::LocalOnly(self.get_local_only()),
            P::PreviewWidget => V::PreviewWidget(self.get_preview_widget()),
            P::PreviewWidgetActive => V::PreviewWidgetActive(self.get_preview_widget_active()),
            P::SelectMultiple => V::SelectMultiple(self.get_select_multiple()),
            P::ShowHidden => V::ShowHidden(self.get_show_hidden()),
            P::UsePreviewLabel => V::UsePreviewLabel(self.get_use_preview_label()),
        }
    }

    pub fn set_property(&self, value: FileChooserPropertyValue) -> Result<(), FileChooserError> {
        use FileChooserPropertyValue as V;
        match value {
            V::Action(value) => self.set_action(value),
            V::CreateFolders(value) => self.set_create_folders(value),
            V::DoOverwriteConfirmation(value) => self.set_do_overwrite_confirmation(value),
            V::ExtraWidget(value) => self.set_extra_widget(value.as_ref()),
            V::Filter(value) => self.set_filter(value.as_ref()),
            V::LocalOnly(value) => self.set_local_only(value),
            V::PreviewWidget(value) => self.set_preview_widget(value.as_ref()),
            V::PreviewWidgetActive(value) => self.set_preview_widget_active(value),
            V::SelectMultiple(value) => self.set_select_multiple(value),
            V::ShowHidden(value) => self.set_show_hidden(value),
            V::UsePreviewLabel(value) => self.set_use_preview_label(value),
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&FileChooserNotification) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_selection_changed(
        &self,
        callback: impl Fn(&FileChooserSelection) + 'static,
    ) -> HandlerId {
        self.0.selection.connect(callback)
    }

    pub fn connect_current_folder_changed(
        &self,
        callback: impl Fn(&FileLocation) + 'static,
    ) -> HandlerId {
        self.0.folder.connect(callback)
    }

    pub fn connect_update_preview(
        &self,
        callback: impl Fn(&Option<FileLocation>) + 'static,
    ) -> HandlerId {
        self.0.preview.connect(callback)
    }

    pub fn connect_file_activated(&self, callback: impl Fn(&FileLocation) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_confirm_overwrite(
        &self,
        callback: impl Fn(&FileChooserOverwriteRequest) -> FileChooserConfirmation + 'static,
    ) -> HandlerId {
        self.0.overwrite.connect(move |request| {
            let decision = callback(request);
            (decision != FileChooserConfirmation::Confirm).then_some(decision)
        })
    }

    /// Confirm continues to the next observer, then the owning class; any other decision stops.
    pub fn emit_confirm_overwrite(&self, file: &FileLocation) -> FileChooserConfirmation {
        let request = FileChooserOverwriteRequest { file: file.clone() };
        match self.0.overwrite.emit_first_some(&request) {
            Some(decision) => decision,
            None => self.class().confirm_overwrite(self, &request),
        }
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
            || self.0.selection.disconnect(id)
            || self.0.folder.disconnect(id)
            || self.0.preview.disconnect(id)
            || self.0.activated.disconnect(id)
            || self.0.overwrite.disconnect(id)
    }
}

impl FileChooser {
    pub fn search_entry(&self) -> Entry {
        self.0.search_entry.clone()
    }

    pub fn operation_mode(&self) -> FileChooserOperationMode {
        self.0.state.borrow().operation_mode
    }

    pub fn get_search_mode(&self) -> bool {
        self.operation_mode() == FileChooserOperationMode::Search
    }

    pub fn subtitle(&self) -> Option<String> {
        let state = self.0.state.borrow();
        match state.operation_mode {
            FileChooserOperationMode::Search => {
                let desktop = &state.desktop;
                let title = desktop
                    .location_title
                    .clone()
                    .or_else(|| {
                        desktop
                            .folder_display_name
                            .as_ref()
                            .filter(|metadata| state.folder.as_ref() == Some(&metadata.location))
                            .map(|metadata| metadata.display_name.clone())
                    })
                    .or_else(|| {
                        state.folder.as_ref().map(|folder| {
                            folder.path.file_name().map_or_else(
                                || folder.path.to_string_lossy().into_owned(),
                                |name| name.to_string_lossy().into_owned(),
                            )
                        })
                    });
                Some(title.map_or_else(
                    || "Searching".to_owned(),
                    |title| format!("Searching in {title}"),
                ))
            }
            FileChooserOperationMode::Browse if state.location_visible => Some(
                if state.local_only {
                    "Enter location"
                } else {
                    "Enter location or URL"
                }
                .to_owned(),
            ),
            _ => None,
        }
    }

    pub fn widget_property(
        &self,
        property: FileChooserWidgetProperty,
    ) -> FileChooserWidgetPropertyValue {
        match property {
            FileChooserWidgetProperty::SearchMode => {
                FileChooserWidgetPropertyValue::SearchMode(self.get_search_mode())
            }
            FileChooserWidgetProperty::Subtitle => {
                FileChooserWidgetPropertyValue::Subtitle(self.subtitle())
            }
        }
    }

    pub fn set_widget_property(
        &self,
        value: FileChooserWidgetPropertyValue,
    ) -> Result<(), FileChooserError> {
        match value {
            FileChooserWidgetPropertyValue::SearchMode(value) => {
                let before = self.get_search_mode();
                self.set_search_mode(value)?;
                if self.get_search_mode() == before {
                    self.notify_widget_property(FileChooserWidgetProperty::SearchMode);
                }
                Ok(())
            }
            FileChooserWidgetPropertyValue::Subtitle(_) => Err(FileChooserError::InvalidValue),
        }
    }

    pub fn set_widget_class(&self, class: Option<Rc<dyn FileChooserWidgetClass>>) {
        self.0.widget_class.replace(class);
    }

    fn sync_entry_clipboards(&self) -> Result<(), FileChooserError> {
        let services = self.0.state.borrow().desktop.clipboard.clone().map(|clipboard| {
            crate::entry::EntryClipboardServices {
                clipboard,
                context: self.0.context.clone(),
            }
        });
        for entry in [
            &self.0.location_entry, &self.0.name_entry, &self.0.search_entry,
            &self.0.new_folder.name, &self.0.menu.rename_entry,
        ] {
            entry.set_clipboard_services(services.clone())?;
        }
        Ok(())
    }

    pub fn set_desktop_settings(
        &self,
        settings: FileChooserDesktopSettings,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        if settings
            .folder_display_name
            .as_ref()
            .is_some_and(|metadata| !metadata.directory)
        {
            return Err(FileChooserError::InvalidValue);
        }
        self.0.state.borrow_mut().desktop = settings;
        self.sync_entry_clipboards()?;
        self.cancel_paste_requests();
        self.watch_places()?;
        self.rebuild_sidebar()?;
        self.0.places_changed.emit(&());
        self.refresh_widget_chrome()
    }

    // GtkBookmarksManager and the volume monitor watch their files: discovered places get a
    // DesktopPlacesMonitor whose changes re-discover them; explicit places stay as given.
    fn watch_places(&self) -> Result<(), FileChooserError> {
        if let Some(task) = self.0.places_task.take() {
            self.0.context.cancel(task);
        }
        let places = self.0.state.borrow().desktop.places.clone();
        if !places.discovered {
            return Ok(());
        }
        let monitor = crate::places_sidebar::DesktopPlacesMonitor::new(&places)
            .map_err(FileChooserError::ThreadSpawn)?;
        let weak = self.downgrade();
        let task = self.0.context.spawn_local(async move {
            loop {
                monitor.changed().await;
                let Some(chooser) = weak.upgrade() else {
                    return;
                };
                let result = chooser.reload_places();
                chooser.store_result(result);
            }
        });
        self.0.places_task.set(Some(task));
        Ok(())
    }

    // Re-discovers the places (bookmarks, mounts and volumes) and rebuilds what shows them.
    fn reload_places(&self) -> Result<(), FileChooserError> {
        self.live()?;
        let places = DesktopPlaces::discover();
        self.0.state.borrow_mut().desktop.places = places;
        self.rebuild_sidebar()?;
        self.0.places_changed.emit(&());
        Ok(())
    }

    /// g_volume_mount on a worker for a sidebar or combo volume; the mounted root reloads the
    /// places and goes to opened, a failure shows GTK's "Unable to access" error.
    fn mount_volume(
        &self,
        volume: crate::places_sidebar::DesktopVolume,
        opened: impl FnOnce(&FileChooser, FileLocation) -> Result<(), FileChooserError> + 'static,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        let name = volume.name.clone();
        let mounted = spawn_worker("hex-file-chooser-mount", move || volume.mount())?;
        let weak = self.downgrade();
        self.0.context.spawn_local(async move {
            let result = mounted.await;
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            let outcome = match result {
                Ok(root) => chooser.reload_places().and_then(|()| {
                    let root = FileLocation::from_path(&root)?;
                    opened(&chooser, root)
                }),
                Err(error) => {
                    let primary = format!("Unable to access “{name}”");
                    chooser.error_message(&primary, &error.to_string())
                }
            };
            chooser.store_result(outcome);
        });
        Ok(())
    }

    pub fn view_settings(&self) -> FileChooserViewSettings {
        self.0.state.borrow().view
    }

    /// Applies the FileChooser settings keys to the columns, sort order and date text.
    pub fn set_view_settings(
        &self,
        settings: FileChooserViewSettings,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        self.0.state.borrow_mut().view = settings;
        self.refresh_rows()
    }

    pub fn set_recent_files(&self, files: &[FileChooserFile]) -> Result<(), FileChooserError> {
        self.set_mode_files(FileChooserOperationMode::Recent, files)
    }

    pub fn set_other_locations(&self, files: &[FileChooserFile]) -> Result<(), FileChooserError> {
        self.set_mode_files(FileChooserOperationMode::OtherLocations, files)
    }

    fn set_mode_files(
        &self,
        mode: FileChooserOperationMode,
        files: &[FileChooserFile],
    ) -> Result<(), FileChooserError> {
        self.live()?;
        for (index, file) in files.iter().enumerate() {
            if files[..index]
                .iter()
                .any(|old| old.location == file.location)
            {
                return Err(FileChooserError::Duplicate);
            }
        }
        {
            let mut state = self.0.state.borrow_mut();
            match mode {
                FileChooserOperationMode::Recent => state.recent_files = files.to_vec(),
                _ => state.places_files = files.to_vec(),
            }
        }
        if self.operation_mode() == mode {
            self.refresh_rows()?;
        }
        Ok(())
    }

    pub fn set_search_mode(&self, enabled: bool) -> Result<(), FileChooserError> {
        if enabled {
            return self.set_operation_mode(FileChooserOperationMode::Search);
        }
        let (mode, saved) = {
            let state = self.0.state.borrow();
            (state.operation_mode, state.search_return)
        };
        let other = FileChooserOperationMode::OtherLocations;
        let next = if mode == other || (mode == FileChooserOperationMode::Search && saved == other)
        {
            other
        } else {
            FileChooserOperationMode::Browse
        };
        self.set_operation_mode(next)?;
        if next == FileChooserOperationMode::Browse {
            self.reload_browse_folder()?;
        }
        Ok(())
    }

    pub fn set_operation_mode(
        &self,
        mode: FileChooserOperationMode,
    ) -> Result<(), FileChooserError> {
        self.live()?;
        let old = self.operation_mode();
        {
            let mut state = self.0.state.borrow_mut();
            if mode == FileChooserOperationMode::Search && old != FileChooserOperationMode::Search {
                state.search_return = old;
            }
            if mode == FileChooserOperationMode::Browse {
                state.location_visible = false;
            }
            state.operation_mode = mode;
            state.selection.clear();
            state.cursor = None;
            state.pending = None;
        }
        if mode != FileChooserOperationMode::Search {
            self.cancel_search();
        }
        self.refresh_widget_chrome()?;
        self.sync_sidebar_location()?;
        if mode == FileChooserOperationMode::Search {
            self.start_search()?;
        }
        self.refresh_rows()?;
        if (old == FileChooserOperationMode::Search) != (mode == FileChooserOperationMode::Search) {
            self.notify_widget_property(FileChooserWidgetProperty::SearchMode);
        }
        if mode == FileChooserOperationMode::Search {
            self.0.search_entry.widget().grab_focus()?;
        }
        Ok(())
    }

    fn refresh_widget_chrome(&self) -> Result<(), FileChooserError> {
        let mode = self.operation_mode();
        let browse = mode == FileChooserOperationMode::Browse;
        let location_visible = self.0.state.borrow().location_visible;
        let search = mode == FileChooserOperationMode::Search;
        let (back, forward, up) = {
            let state = self.0.state.borrow();
            let h = &state.history;
            (
                h.current > 0,
                h.current + 1 < h.folders.len(),
                state
                    .folder
                    .as_ref()
                    .is_some_and(|f| f.path.parent().is_some()),
            )
        };
        for (button, enabled) in [
            (&self.0.back, back),
            (&self.0.forward, forward),
            (&self.0.up, up),
        ] {
            button.widget().set_sensitive(enabled)?;
            button.widget().set_visible(browse)?;
        }
        self.0.search_entry.widget().set_visible(search)?;
        self.0
            .search
            .set_label(if search { "Close search" } else { "Search" })?;
        self.0
            .path
            .widget()
            .set_visible(browse && !location_visible)?;
        self.0
            .location_entry
            .widget()
            .set_visible(browse && location_visible)?;
        self.0
            .cancel_location
            .widget()
            .set_visible(browse && location_visible)?;
        let subtitle = self.subtitle().filter(|_| !browse);
        self.0
            .subtitle_label
            .set_text(subtitle.as_deref().unwrap_or(""))?;
        self.0
            .subtitle_label
            .widget()
            .set_visible(subtitle.is_some())?;
        self.refresh_folder_controls()?;
        self.notify_widget_property(FileChooserWidgetProperty::Subtitle);
        Ok(())
    }

    fn notify_widget_property(&self, property: FileChooserWidgetProperty) {
        self.0
            .widget_notifications
            .emit(&FileChooserWidgetNotification {
                property,
                value: self.widget_property(property),
            });
    }

    pub fn connect_widget_property_notify(
        &self,
        callback: impl Fn(&FileChooserWidgetNotification) + 'static,
    ) -> HandlerId {
        self.0.widget_notifications.connect(callback)
    }

    pub fn connect_widget_action(
        &self,
        kind: FileChooserWidgetActionKind,
        callback: impl Fn(&FileChooserWidgetAction) + 'static,
    ) -> HandlerId {
        self.0.actions.connect(move |event| {
            if event.kind() == kind {
                callback(event);
            }
        })
    }

    pub fn disconnect_widget_signal(&self, handler: HandlerId) -> bool {
        self.0.actions.disconnect(handler) || self.0.widget_notifications.disconnect(handler)
    }

    /// Run the widget class handler (or the default), then notify action observers.
    pub fn emit_widget_action(
        &self,
        action: FileChooserWidgetAction,
    ) -> Result<Option<TaskId>, FileChooserError> {
        self.live()?;
        let class = self.0.widget_class.borrow().clone();
        let result = match class {
            Some(class) => class.action(self, &action),
            None => self.widget_action_default(&action),
        };
        self.0.actions.emit(&action);
        result
    }

    fn show_folder(
        &self,
        folder: Option<FileLocation>,
    ) -> Result<Option<TaskId>, FileChooserError> {
        folder
            .as_ref()
            .map(|folder| self.set_current_folder_file(folder))
            .transpose()
    }

    pub fn widget_action_default(
        &self,
        action: &FileChooserWidgetAction,
    ) -> Result<Option<TaskId>, FileChooserError> {
        self.live()?;
        use FileChooserWidgetAction as A;
        let desktop = self.0.state.borrow().desktop.clone();
        match action {
            A::ShowHidden => {
                self.set_show_hidden(!self.get_show_hidden())?;
                Ok(None)
            }
            A::HomeFolder => self.show_folder(desktop.home()),
            A::DesktopFolder if desktop.desktop() == desktop.home() => Ok(None),
            A::DesktopFolder => self.show_folder(desktop.desktop()),
            A::QuickBookmark(index) => {
                // GTK gtk_places_sidebar_get_nth_bookmark: the nth bookmark row shown.
                let folder = usize::try_from(*index)
                    .ok()
                    .and_then(|index| self.0.sidebar.get_nth_bookmark(index))
                    .and_then(|location| FileLocation::from_uri(location.uri()).ok());
                self.show_folder(folder)
            }
            A::UpFolder => {
                let parent = self
                    .get_current_folder()
                    .and_then(|folder| folder.parent().map(Path::to_path_buf));
                match parent {
                    Some(parent) => {
                        let parent = FileLocation::from_path(&parent)?;
                        self.navigate_path_bar(&parent).map(Some)
                    }
                    None => Ok(None),
                }
            }
            A::DownFolder => {
                let (folder, tip) = {
                    let state = self.0.state.borrow();
                    (state.folder.clone(), state.path_tip.clone())
                };
                let child = folder.zip(tip).and_then(|(folder, tip)| {
                    let suffix = tip.path.strip_prefix(&folder.path).ok()?;
                    let component = suffix.components().next()?;
                    Some(folder.path.join(component.as_os_str()))
                });
                match child {
                    Some(child) => {
                        let child = FileLocation::from_path(&child)?;
                        self.navigate_path_bar(&child).map(Some)
                    }
                    None => Ok(None),
                }
            }
            A::RecentShortcut => {
                self.set_operation_mode(FileChooserOperationMode::Recent)?;
                Ok(None)
            }
            A::SearchShortcut if self.get_search_mode() => {
                self.set_operation_mode(FileChooserOperationMode::Browse)?;
                self.reload_browse_folder()
            }
            A::SearchShortcut => {
                self.set_operation_mode(FileChooserOperationMode::Search)?;
                Ok(None)
            }
            A::PlacesShortcut => {
                self.0
                    .sidebar
                    .widget()
                    .child_focus(crate::widget::WidgetFocusDirection::TabForward)?;
                Ok(None)
            }
            A::LocationPopup(path) => self.location_popup(path.as_deref()),
            A::LocationTogglePopup => {
                self.location_toggle_popup()?;
                Ok(None)
            }
            A::LocationPopupOnPaste => self.location_popup_on_paste().map(Some),
        }
    }

    fn location_popup(&self, path: Option<&str>) -> Result<Option<TaskId>, FileChooserError> {
        if self.operation_mode() != FileChooserOperationMode::Browse {
            self.set_operation_mode(FileChooserOperationMode::Browse)?;
        }
        let entry = &self.0.location_entry;
        if let Some(path) = path {
            entry.set_text(path)?;
        } else if let Some(folder) = self.get_current_folder_file() {
            entry.set_text(folder.path.to_str().unwrap_or(&folder.uri))?;
        }
        self.0.state.borrow_mut().location_visible = true;
        self.refresh_widget_chrome()?;
        entry.widget().grab_focus()?;
        if path.is_some() {
            entry.editable().set_position(None);
        } else {
            entry.editable().select_region(0, None);
        }
        Ok(None)
    }

    fn cancel_location(&self) -> Result<(), FileChooserError> {
        self.0.state.borrow_mut().location_visible = false;
        self.refresh_widget_chrome()?;
        self.0.view.tree.widget().grab_focus()?;
        Ok(())
    }

    fn location_toggle_popup(&self) -> Result<(), FileChooserError> {
        if self.0.state.borrow().location_visible && self.0.location_entry.widget().has_focus() {
            self.cancel_location()
        } else {
            self.location_popup(None).map(drop)
        }
    }

    // Pasted file URIs select the file; any other text opens the location entry with it.
    // A newer paste cancels the previous request.
    fn location_popup_on_paste(&self) -> Result<TaskId, FileChooserError> {
        let clipboard = self
            .0
            .state
            .borrow()
            .desktop
            .clipboard
            .clone()
            .ok_or(FileChooserError::InvalidValue)?;
        self.cancel_paste_requests();
        let request = clipboard.request_text();
        let weak = self.downgrade();
        let task = self.0.context.spawn_local(async move {
            let result = request.await;
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            chooser.0.paste_task.set(None);
            let result = match result {
                Err(error) => Err(FileChooserError::Window(error.to_string())),
                Ok(None) => Ok(()),
                Ok(Some(value)) => {
                    let selected = FileLocation::from_uri(&value)
                        .is_ok_and(|file| chooser.select_file(&file).is_ok());
                    if selected {
                        Ok(())
                    } else {
                        chooser.location_popup(Some(&value)).map(drop)
                    }
                }
            };
            chooser.store_result(result);
        });
        self.0.paste_task.set(Some(task));
        Ok(task)
    }

    fn cancel_paste_requests(&self) {
        if let Some(task) = self.0.paste_task.take() {
            self.0.context.cancel(task);
        }
    }

    fn resolve_location_text(&self, value: &str) -> Result<FileLocation, FileChooserError> {
        if value.starts_with(FILE_URI_PREFIX) {
            return FileLocation::from_uri(value);
        }
        let (home, folder) = {
            let state = self.0.state.borrow();
            (state.desktop.home(), state.folder.clone())
        };
        let home_path = || home.as_ref().map(|home| home.path.clone());
        let path = if value == "~" {
            home_path().ok_or(FileChooserError::RelativePath)?
        } else if let Some(suffix) = value.strip_prefix("~/") {
            home_path()
                .ok_or(FileChooserError::RelativePath)?
                .join(suffix)
        } else if Path::new(value).is_absolute() {
            PathBuf::from(value)
        } else {
            let base = folder.or(home).ok_or(FileChooserError::RelativePath)?;
            base.path.join(value)
        };
        FileLocation::from_path(&path)
    }

    // GTK update_places for the chooser: Recent, Home, Desktop, XDG folders, mounts, bookmarks
    // and Other Locations; shortcut folders are added separately and the location stays selected.
    fn rebuild_sidebar(&self) -> Result<(), FileChooserError> {
        let places = self.0.state.borrow().desktop.places.catalog();
        let sidebar = &self.0.sidebar;
        sidebar.set_catalog(places).map_err(component)?;
        sidebar
            .set_boolean(
                crate::places_sidebar::PlacesBoolean::ShowOtherLocations,
                true,
            )
            .map_err(component)?;
        sidebar
            .set_boolean(
                crate::places_sidebar::PlacesBoolean::LocalOnly,
                self.get_local_only(),
            )
            .map_err(component)?;
        self.sync_sidebar_location()
    }

    // Recent mode selects recent:///, other modes the current folder.
    fn sync_sidebar_location(&self) -> Result<(), FileChooserError> {
        use crate::places_sidebar::PlaceLocation;
        let (mode, folder) = {
            let state = self.0.state.borrow();
            (state.operation_mode, state.folder.clone())
        };
        let location = match mode {
            FileChooserOperationMode::Recent => Some(RECENT_PLACE_URI.to_owned()),
            FileChooserOperationMode::OtherLocations => None,
            _ => folder.map(|folder| folder.uri),
        };
        let location = location
            .map(|uri| PlaceLocation::from_uri(&uri))
            .transpose()
            .map_err(component)?;
        let current = self.0.sidebar.get_location();
        if current != location {
            self.0
                .sidebar
                .set_location(location.as_ref())
                .map_err(component)?;
        }
        Ok(())
    }

    // GTK places_sidebar_open_location_cb and friends: recent:/// enters Recent mode, a file
    // location is browsed, Other Locations and Enter Location switch modes, errors are shown.
    fn install_sidebar(&self) -> Result<(), FileChooserError> {
        use crate::places_sidebar::PlacesAction;
        let weak = self.downgrade();
        let handler = self.0.sidebar.connect_action(move |action| {
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            let result = match action {
                PlacesAction::OpenLocation { location, .. }
                    if location.uri() == RECENT_PLACE_URI =>
                {
                    chooser.set_operation_mode(FileChooserOperationMode::Recent)
                }
                PlacesAction::OpenLocation { location, .. } => {
                    FileLocation::from_uri(location.uri()).and_then(|folder| {
                        if chooser.operation_mode() != FileChooserOperationMode::Browse {
                            chooser.set_operation_mode(FileChooserOperationMode::Browse)?;
                        }
                        chooser.set_current_folder_file(&folder).map(drop)
                    })
                }
                PlacesAction::ShowOtherLocationsWithFlags(_) => {
                    chooser.set_operation_mode(FileChooserOperationMode::OtherLocations)
                }
                PlacesAction::ShowEnterLocation => chooser
                    .emit_widget_action(FileChooserWidgetAction::LocationPopup(None))
                    .map(drop),
                PlacesAction::ShowErrorMessage { primary, secondary } => {
                    chooser.error_message(primary, secondary)
                }
                PlacesAction::MountVolume { volume, .. } => {
                    chooser.mount_volume(volume.clone(), |chooser, root| {
                        if chooser.operation_mode() != FileChooserOperationMode::Browse {
                            chooser.set_operation_mode(FileChooserOperationMode::Browse)?;
                        }
                        chooser.set_current_folder_file(&root).map(drop)
                    })
                }
                _ => Ok(()),
            };
            chooser.store_result(result);
        });
        self.0.sidebar_handler.set(Some(handler));
        Ok(())
    }

    pub fn places_sidebar(&self) -> crate::places_sidebar::PlacesSidebar {
        self.0.sidebar.clone()
    }

    pub fn paned(&self) -> crate::paned::Paned {
        self.0.paned.clone()
    }

    pub fn tree_view(&self) -> crate::tree_view::TreeView {
        self.0.view.tree.clone()
    }

    pub fn filter_combo(&self) -> crate::combo_box::ComboBoxText {
        self.0.filter_combo.clone()
    }

    pub fn error_dialog(&self) -> Option<crate::dialog::MessageDialog> {
        self.0.error_dialog.borrow().clone()
    }

    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        self.0.view.icons.set_icon_provider(provider);
    }

    fn reload_browse_folder(&self) -> Result<Option<TaskId>, FileChooserError> {
        let folder = {
            let state = self.0.state.borrow();
            state.folder.clone().or_else(|| state.desktop.home())
        };
        self.show_folder(folder)
    }

    // Lists folder and reselects the path-bar child leading toward the remembered tip.
    fn navigate_path_bar(&self, folder: &FileLocation) -> Result<TaskId, FileChooserError> {
        let tip = self.0.state.borrow().path_tip.clone();
        let child = tip
            .and_then(|tip| {
                let component = tip
                    .path
                    .strip_prefix(&folder.path)
                    .ok()?
                    .components()
                    .next()?;
                Some(folder.path.join(component.as_os_str()))
            })
            .map(|path| FileLocation::from_path(&path))
            .transpose()?;
        let hidden = child.as_ref().is_some_and(|child| {
            child
                .path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'))
        });
        if hidden {
            self.set_show_hidden(true)?;
        }
        self.launch_listing(folder.clone(), child.map(|child| (child, true)), false)
    }

    fn install_navigation(&self) -> Result<(), FileChooserError> {
        let priority = crate::style_context::STYLE_PROVIDER_PRIORITY_APPLICATION;
        let style = crate::css::CssProvider::new();
        style
            .load_from_data(NAVIGATION_STYLE, priority)
            .map_err(component)?;
        for widget in [
            self.0.back.widget(),
            self.0.forward.widget(),
            self.0.up.widget(),
            self.0.path.widget(),
            self.0.cancel_location.widget(),
            self.0.search.widget(),
            &self.0.search_entry.widget(),
            &self.0.location_entry.widget(),
        ] {
            widget
                .get_style_context()
                .map_err(component)?
                .add_css_provider(&style, priority);
        }
        let bind = |button: &Button,
                    action: fn(&Self) -> Result<(), FileChooserError>|
         -> Result<(), FileChooserError> {
            let weak = self.downgrade();
            button.connect_clicked(move |_| {
                if let Some(chooser) = weak.upgrade() {
                    chooser.store_result(action(&chooser));
                }
            })?;
            Ok(())
        };
        bind(&self.0.back, |c| c.navigate_history(-1))?;
        bind(&self.0.forward, |c| c.navigate_history(1))?;
        bind(&self.0.up, |c| {
            c.emit_widget_action(FileChooserWidgetAction::UpFolder)
                .map(drop)
        })?;
        bind(&self.0.path, |c| c.location_popup(None).map(drop))?;
        bind(&self.0.cancel_location, Self::cancel_location)?;
        bind(&self.0.search, |c| c.set_search_mode(!c.get_search_mode()))?;
        self.refresh_widget_chrome()
    }

    fn navigate_history(&self, offset: isize) -> Result<(), FileChooserError> {
        let (index, folder) = {
            let state = self.0.state.borrow();
            let history = &state.history;
            let Some(index) = history.current.checked_add_signed(offset) else {
                return Ok(());
            };
            let Some(folder) = history.folders.get(index) else {
                return Ok(());
            };
            (index, folder.clone())
        };
        self.set_current_folder_file(&folder)?;
        self.0.state.borrow_mut().history.requested = Some(index);
        Ok(())
    }
}

impl FileChooser {
    // Row activation browses or activates the row's file; user selection is copied back into
    // the chooser; header clicks pick the sort column or reverse the order.
    fn install_view(&self) -> Result<(), FileChooserError> {
        let view = &self.0.view;
        let weak = self.downgrade();
        view.tree.connect_row_activated(move |event| {
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            let location = chooser.row_location(&event.path);
            let result = match location {
                Some(location) => chooser.activate_file(&location).map(drop),
                None => Err(FileChooserError::Stale),
            };
            chooser.store_result(result);
        });
        let weak = self.downgrade();
        view.tree.get_selection().connect_changed(move |event| {
            let Some(chooser) = weak.upgrade().filter(|c| !c.0.view.syncing.get()) else {
                return;
            };
            let result = chooser.view_selection_changed(&event.selected);
            chooser.store_result(result);
        });
        for (kind, column) in &view.columns {
            let kind = *kind;
            let weak = self.downgrade();
            column.connect_clicked(move |_| {
                if let Some(chooser) = weak.upgrade() {
                    let result = chooser.sort_by(kind);
                    chooser.store_result(result);
                }
            });
        }
        view.tree
            .get_selection()
            .set_mode(selection_mode(false))
            .map_err(component)
    }

    fn row_location(&self, path: &crate::tree_path::TreePath) -> Option<FileLocation> {
        let index = usize::try_from(*path.indices().first()?).ok()?;
        self.0.view.rows.borrow().get(index).cloned()
    }

    fn sort_by(&self, column: FileChooserSortColumn) -> Result<(), FileChooserError> {
        {
            let mut state = self.0.state.borrow_mut();
            if state.view.sort_column == column {
                state.view.sort_ascending = !state.view.sort_ascending;
            } else {
                state.view.sort_column = column;
                state.view.sort_ascending = true;
            }
        }
        self.refresh_rows()
    }

    // GTK list_selection_changed: selectable rows become the selection and the first one the
    // preview; saving copies a selected file's name into the name entry.
    fn view_selection_changed(
        &self,
        selected: &[crate::tree_path::TreePath],
    ) -> Result<(), FileChooserError> {
        let visible = self.visible_files()?;
        let files: Vec<FileChooserFile> = selected
            .iter()
            .filter_map(|path| self.row_location(path))
            .filter_map(|location| visible.iter().find(|file| file.location == location))
            .filter(|file| self.selectable(file))
            .cloned()
            .collect();
        {
            let mut state = self.0.state.borrow_mut();
            state.selection = files.iter().map(|file| file.location.clone()).collect();
            state.cursor = state.selection.first().cloned();
        }
        if let ([file], true) = (&files[..], is_saving(self.get_action())) {
            if !file.directory {
                self.0.syncing_name.set(true);
                let synced = self.0.name_entry.set_text(&file.display_name);
                self.0.syncing_name.set(false);
                synced?;
            }
        }
        self.emit_selection()
    }

    // Programmatic selection is mirrored into the TreeView without re-entering the chooser.
    fn sync_view_selection(&self) -> Result<(), FileChooserError> {
        let (selection, cursor) = {
            let state = self.0.state.borrow();
            (state.selection.clone(), state.cursor.clone())
        };
        let view = &self.0.view;
        let rows = view.rows.borrow().clone();
        let index_of = |location: &FileLocation| rows.iter().position(|row| row == location);
        view.syncing.set(true);
        let row_path = |index: usize| {
            crate::tree_path::TreePath::from_indices(&[index as i32]).map_err(component)
        };
        let result = (|| {
            if let Some(index) = cursor.as_ref().and_then(index_of) {
                let column = view.columns.first().map(|(_, column)| column);
                view.tree
                    .set_cursor(&row_path(index)?, column, false)
                    .map_err(component)?;
            }
            let tree_selection = view.tree.get_selection();
            tree_selection.unselect_all().map_err(component)?;
            for index in selection.iter().filter_map(index_of) {
                tree_selection
                    .select_path(&row_path(index)?)
                    .map_err(component)?;
            }
            Ok(())
        })();
        view.syncing.set(false);
        result
    }

    // A fresh ListStore of the visible files in view order, with GTK's column visibility:
    // Location in search and recent modes, Size and Type by the view settings.
    fn rebuild_rows(&self) -> Result<(), FileChooserError> {
        use crate::column_store::{ColumnListStore, ColumnType, ColumnValue};
        let mut files = self.visible_files()?;
        let (view_settings, mode, home, query, running) = {
            let state = self.0.state.borrow();
            (
                state.view,
                state.operation_mode,
                state.desktop.home(),
                state.operation_mode == FileChooserOperationMode::Search,
                state.search_running,
            )
        };
        sort_files(&mut files, view_settings, home.as_ref());
        let mime = self.0.mime.borrow().clone();
        let zone = local_zone();
        let now = unix_seconds(SystemTime::now());
        let store = ColumnListStore::new(&[
            ColumnType::String,
            ColumnType::String,
            ColumnType::String,
            ColumnType::String,
            ColumnType::String,
            ColumnType::String,
            ColumnType::Bool,
        ])
        .map_err(component)?;
        for file in &files {
            let text = |value: String| ColumnValue::String(Some(value));
            let modified = file.modified.map_or_else(String::new, |time| {
                format_modified(unix_seconds(time), now, &zone, view_settings)
            });
            store
                .insert_with_values(
                    APPEND_ROW,
                    &[
                        (NAME_COLUMN, text(file.display_name.clone())),
                        (ICON_COLUMN, text(file_icon_name(file, &mime))),
                        (LOCATION_COLUMN, text(location_text(file, home.as_ref()))),
                        (
                            SIZE_COLUMN,
                            text(
                                file.size
                                    .filter(|_| !file.directory)
                                    .map_or_else(String::new, format_size),
                            ),
                        ),
                        (TYPE_COLUMN, text(type_text(file, &mime))),
                        (MODIFIED_COLUMN, text(modified)),
                        (SENSITIVE_COLUMN, ColumnValue::Bool(self.selectable(file))),
                    ],
                )
                .map_err(component)?;
        }
        let view = &self.0.view;
        for (kind, column) in &view.columns {
            column.set_visible(match kind {
                FileChooserSortColumn::Location => matches!(
                    mode,
                    FileChooserOperationMode::Search | FileChooserOperationMode::Recent
                ),
                FileChooserSortColumn::Size => view_settings.show_size_column,
                FileChooserSortColumn::Type => view_settings.show_type_column,
                _ => true,
            });
            let sorted = *kind == view_settings.sort_column;
            column.set_sort_indicator(sorted);
            column.set_sort_order(if view_settings.sort_ascending {
                crate::tree_model_sort::TreeSortOrder::Ascending
            } else {
                crate::tree_model_sort::TreeSortOrder::Descending
            });
        }
        view.syncing.set(true);
        let installed = view.tree.set_model(Some(store.model()));
        view.syncing.set(false);
        installed.map_err(component)?;
        view.rows
            .replace(files.iter().map(|file| file.location.clone()).collect());
        let words = search_words(&self.0.search_entry.get_text()?);
        let empty = query && files.is_empty() && !running && !words.is_empty();
        view.placeholder.widget().set_visible(empty)?;
        view.scrolled.widget().set_visible(!empty)?;
        Ok(())
    }

    /// GTK simple search engine: crawl the current folder (or home) on a worker, matching every
    /// query word against display names; a newer query or a mode change cancels the crawl.
    fn start_search(&self) -> Result<(), FileChooserError> {
        self.cancel_search();
        let words = search_words(&self.0.search_entry.get_text()?);
        let (root, hidden) = {
            let mut state = self.0.state.borrow_mut();
            state.search_results.clear();
            let root = state.folder.clone().or_else(|| state.desktop.home());
            (root, state.hidden)
        };
        let Some(root) = root.filter(|_| !words.is_empty() && self.get_search_mode()) else {
            return Ok(());
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let provider = self.0.provider.clone();
        let mime = self.0.mime.borrow().clone();
        let crawl = spawn_worker("hex-file-search", move || {
            crawl_search(&root, &words, hidden, &flag, provider.as_deref(), &mime)
        })?;
        self.0.state.borrow_mut().search_running = true;
        let weak = self.downgrade();
        let task_flag = cancelled.clone();
        let task = self.0.context.spawn_local(async move {
            let found = crawl.await;
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            if task_flag.load(Ordering::Acquire) {
                return;
            }
            chooser.0.search_task.replace(None);
            {
                let mut state = chooser.0.state.borrow_mut();
                state.search_running = false;
                state.search_results = found;
            }
            let result = if chooser.get_search_mode() {
                chooser.refresh_rows()
            } else {
                Ok(())
            };
            chooser.store_result(result);
        });
        self.0.search_task.replace(Some((cancelled, task)));
        Ok(())
    }

    fn cancel_search(&self) {
        if let Some((cancelled, task)) = self.0.search_task.borrow_mut().take() {
            cancelled.store(true, Ordering::Release);
            self.0.context.cancel(task);
        }
        self.0.state.borrow_mut().search_running = false;
    }

    /// GTK error_message: a modal error MessageDialog with an OK button, transient for the
    /// chooser's toplevel and destroyed when answered.
    fn error_message(&self, primary: &str, secondary: &str) -> Result<(), FileChooserError> {
        let parent = self.widget().containing_window()?;
        let prompt = crate::dialog::MessageDialog::new(
            parent.as_ref(),
            crate::dialog::MessageType::Error,
            crate::dialog::MessageButtons::Ok,
            primary,
        )?;
        prompt.format_secondary_text(Some(secondary))?;
        let dialog = prompt.dialog();
        dialog.window().set_destroy_with_parent(true);
        let future = dialog.response_async(true)?;
        dialog.window().widget().set_visible(true)?;
        self.0.error_dialog.replace(Some(prompt.clone()));
        let weak = self.downgrade();
        self.0.context.spawn_local(async move {
            let _ = future.await;
            let dialog = prompt.dialog();
            dialog.window().widget().destroy();
            if let Some(chooser) = weak.upgrade() {
                let mut current = chooser.0.error_dialog.borrow_mut();
                let same = current
                    .as_ref()
                    .is_some_and(|shown| shown.dialog().window().widget().is_destroyed());
                if same {
                    current.take();
                }
            }
        });
        Ok(())
    }
}

fn selection_mode(multiple: bool) -> crate::list_selection::ListSelectionMode {
    if multiple {
        crate::list_selection::ListSelectionMode::Multiple
    } else {
        crate::list_selection::ListSelectionMode::Single
    }
}

fn error_detail(error: &FileChooserError) -> String {
    match error {
        FileChooserError::Io { source, .. } => source.to_string(),
        other => other.to_string(),
    }
}

fn file_label(location: &FileLocation) -> String {
    location.path.file_name().map_or_else(
        || location.path.to_string_lossy().into_owned(),
        |name| name.to_string_lossy().into_owned(),
    )
}

// gtk_query prepare_string_for_compare: NFD, combining marks removed, then case folded.
fn search_key(text: &str) -> String {
    let decomposed = crate::unicode_normalization::normalize(
        text,
        crate::unicode_normalization::NormalizationForm::Nfd,
    );
    let stripped: String = decomposed
        .chars()
        .filter(|character| !crate::unicode_normalization::is_unicode_mark(*character))
        .collect();
    crate::unicode_normalization::full_casefold(&stripped)
}

fn search_words(query: &str) -> Vec<String> {
    search_key(query)
        .split(' ')
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn search_matches(words: &[String], name: &str) -> bool {
    let key = search_key(name);
    words.iter().all(|word| key.contains(word.as_str()))
}

// Breadth-first crawl that never follows symbolic links; unreadable folders are skipped.
fn crawl_search(
    root: &FileLocation,
    words: &[String],
    hidden: bool,
    cancelled: &AtomicBool,
    provider: Option<&dyn FileChooserMetadataProvider>,
    mime: &FilterMimeDatabase,
) -> Vec<FileChooserFile> {
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([root.path.clone()]);
    while let Some(folder) = queue.pop_front() {
        if cancelled.load(Ordering::Acquire) {
            return Vec::new();
        }
        let Ok(entries) = std::fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !hidden && name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let Ok(link) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if link.is_dir() {
                queue.push_back(path.clone());
            }
            if search_matches(words, &name) {
                if let Ok(file) = observe_entry(&path, name, provider, mime) {
                    found.push(file);
                }
            }
        }
    }
    found
}

// One listing row: followed metadata (or the link's own when broken), type and details.
fn observe_entry(
    path: &Path,
    display_name: String,
    provider: Option<&dyn FileChooserMetadataProvider>,
    mime: &FilterMimeDatabase,
) -> Result<FileChooserFile, FileChooserError> {
    let metadata = std::fs::metadata(path)
        .or_else(|_| std::fs::symlink_metadata(path))
        .map_err(|source| FileChooserError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let mime_type =
        match provider {
            Some(provider) => provider.mime_type(path, &metadata).map_err(|message| {
                FileChooserError::Metadata {
                    path: path.to_path_buf(),
                    message,
                }
            })?,
            None => mime.query_file_content_type(path).ok(),
        };
    Ok(FileChooserFile {
        location: FileLocation::from_path(path)?,
        directory: metadata.is_dir(),
        hidden: display_name.starts_with('.'),
        display_name,
        mime_type,
        size: Some(metadata.len()),
        modified: metadata.modified().ok(),
    })
}

// GTK name/size/type/time sort functions: optional folders-first, then the column, then name.
fn sort_files(
    files: &mut [FileChooserFile],
    settings: FileChooserViewSettings,
    home: Option<&FileLocation>,
) {
    files.sort_by(|a, b| {
        if settings.sort_directories_first && a.directory != b.directory {
            return b.directory.cmp(&a.directory);
        }
        let by_name = || compare_file_names(&a.display_name, &b.display_name);
        let order = match settings.sort_column {
            FileChooserSortColumn::Name => by_name(),
            FileChooserSortColumn::Location => location_text(a, home)
                .cmp(&location_text(b, home))
                .then_with(by_name),
            FileChooserSortColumn::Size => a.size.cmp(&b.size).then_with(by_name),
            FileChooserSortColumn::Type => a.mime_type.cmp(&b.mime_type).then_with(by_name),
            FileChooserSortColumn::Modified => a.modified.cmp(&b.modified).then_with(by_name),
        };
        if settings.sort_ascending {
            order
        } else {
            order.reverse()
        }
    });
}

// g_utf8_collate_key_for_filename: case-insensitive, digit runs compared by numeric value.
fn compare_file_names(a: &str, b: &str) -> std::cmp::Ordering {
    let (a, b) = (search_key(a), search_key(b));
    let (mut left, mut right) = (a.chars().peekable(), b.chars().peekable());
    loop {
        match (left.peek().copied(), right.peek().copied()) {
            (None, None) => return a.cmp(&b),
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let take = |chars: &mut std::iter::Peekable<std::str::Chars<'_>>| {
                    let mut run = String::new();
                    while let Some(digit) = chars.next_if(char::is_ascii_digit) {
                        run.push(digit);
                    }
                    run.trim_start_matches('0').to_owned()
                };
                let (x, y) = (take(&mut left), take(&mut right));
                let order = x.len().cmp(&y.len()).then_with(|| x.cmp(&y));
                if order != std::cmp::Ordering::Equal {
                    return order;
                }
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(&y);
                }
                left.next();
                right.next();
            }
        }
    }
}

fn file_icon_name(file: &FileChooserFile, mime: &FilterMimeDatabase) -> String {
    if file.directory {
        return FOLDER_ICON.to_owned();
    }
    let content_type = file.mime_type.as_deref().unwrap_or(UNKNOWN_CONTENT_TYPE);
    mime.icon_names(content_type)
        .into_iter()
        .next()
        .unwrap_or_default()
}

// GTK type-format "category": the generic icon of the content type names its category.
fn type_text(file: &FileChooserFile, mime: &FilterMimeDatabase) -> String {
    if file.directory {
        return "Folder".to_owned();
    }
    let Some(content_type) = file.mime_type.as_deref() else {
        return "Unknown".to_owned();
    };
    let category = match mime.generic_icon_name(content_type).as_str() {
        "application-x-executable" | "text-x-script" => "Program",
        "audio-x-generic" => "Audio",
        "font-x-generic" => "Font",
        "image-x-generic" => "Image",
        "package-x-generic" => "Archive",
        "text-html" => "Markup",
        "text-x-generic" | "text-x-generic-template" => "Text",
        "video-x-generic" => "Video",
        "x-office-address-book" => "Contacts",
        "x-office-calendar" => "Calendar",
        "x-office-document" => "Document",
        "x-office-presentation" => "Presentation",
        "x-office-spreadsheet" => "Spreadsheet",
        _ => "Unknown",
    };
    category.to_owned()
}

// GTK MODEL_COL_LOCATION_TEXT: "Home" for the home folder, a home-relative path below it,
// otherwise the parent's full path.
fn location_text(file: &FileChooserFile, home: Option<&FileLocation>) -> String {
    let Some(parent) = file.location.path.parent() else {
        return String::new();
    };
    match home.map(|home| parent.strip_prefix(&home.path)) {
        Some(Ok(relative)) if relative.as_os_str().is_empty() => "Home".to_owned(),
        Some(Ok(relative)) => relative.to_string_lossy().into_owned(),
        _ => parent.to_string_lossy().into_owned(),
    }
}

// g_format_size: "N bytes" below 1000, then one decimal in decimal kB, MB, GB, TB, PB, EB.
pub(crate) fn format_size(size: u64) -> String {
    if (size as f64) < SIZE_UNIT {
        return if size == 1 {
            "1 byte".to_owned()
        } else {
            format!("{size} bytes")
        };
    }
    let mut value = size as f64 / SIZE_UNIT;
    let mut unit = 0;
    while value >= SIZE_UNIT && unit + 1 < SIZE_UNITS.len() {
        value /= SIZE_UNIT;
        unit += 1;
    }
    format!("{value:.1} {}", SIZE_UNITS[unit])
}

fn unix_seconds(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(after) => i64::try_from(after.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

// GTK my_g_format_date_for_display: today shows the time, then "Yesterday", the weekday
// within a week, "D Mon" this year and "D Mon YYYY" before; with-time appends the time.
fn format_modified(
    seconds: i64,
    now: i64,
    zone: &LocalZone,
    settings: FileChooserViewSettings,
) -> String {
    let local = seconds + i64::from(zone.offset_at(seconds));
    let local_now = now + i64::from(zone.offset_at(now));
    let (day, today) = (
        local.div_euclid(SECONDS_PER_DAY),
        local_now.div_euclid(SECONDS_PER_DAY),
    );
    let days_ago = today - day;
    let (year, month, date) = civil_from_days(day);
    let time = format_clock(local.rem_euclid(SECONDS_PER_DAY), settings.clock_24h);
    let date_text = if days_ago < 1 {
        return time;
    } else if days_ago < 2 {
        "Yesterday".to_owned()
    } else if days_ago < DAYS_PER_WEEK {
        WEEKDAYS[day.rem_euclid(DAYS_PER_WEEK) as usize].to_owned()
    } else if civil_from_days(today).0 == year {
        format!("{date} {}", MONTHS[month - 1])
    } else {
        format!("{date} {} {year}", MONTHS[month - 1])
    };
    if settings.date_with_time {
        format!("{date_text} {time}")
    } else {
        date_text
    }
}

// "%H:%M" or "%l:%M %p".
fn format_clock(seconds_of_day: i64, clock_24h: bool) -> String {
    let hour = seconds_of_day / SECONDS_PER_HOUR;
    let minute = seconds_of_day % SECONDS_PER_HOUR / SECONDS_PER_MINUTE;
    if clock_24h {
        return format!("{hour:02}:{minute:02}");
    }
    let suffix = if hour < HOURS_PER_HALF_DAY {
        "AM"
    } else {
        "PM"
    };
    let twelve = match hour % HOURS_PER_HALF_DAY {
        0 => HOURS_PER_HALF_DAY,
        other => other,
    };
    format!("{twelve:>2}:{minute:02} {suffix}")
}

// Proleptic Gregorian (year, month, day) for days since 1970-01-01.
fn civil_from_days(days: i64) -> (i64, usize, i64) {
    let shifted = days + CIVIL_EPOCH_SHIFT;
    let era = shifted.div_euclid(CIVIL_ERA_DAYS);
    let day_of_era = shifted.rem_euclid(CIVIL_ERA_DAYS);
    let year_of_era = (day_of_era - day_of_era / CIVIL_FOUR_YEAR_DAYS
        + day_of_era / CIVIL_CENTURY_DAYS
        - day_of_era / (CIVIL_ERA_DAYS - 1))
        / CIVIL_YEAR_DAYS;
    let day_of_year =
        day_of_era - (CIVIL_YEAR_DAYS * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / CIVIL_MARCH_BASED_MONTHS;
    let date = day_of_year - (CIVIL_MARCH_BASED_MONTHS * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * CIVIL_ERA_YEARS + i64::from(month <= 2);
    (year, month as usize, date)
}

/// The local zone GLib uses: TZ names a zoneinfo file, otherwise /etc/localtime; UTC when
/// neither can be read. Offsets come from the TZif transition table.
struct LocalZone {
    transitions: Vec<(i64, i32)>,
    initial: i32,
}

impl LocalZone {
    fn offset_at(&self, seconds: i64) -> i32 {
        let index = self.transitions.partition_point(|(at, _)| *at <= seconds);
        match index {
            0 => self.initial,
            index => self.transitions[index - 1].1,
        }
    }
}

thread_local! {
    static LOCAL_ZONE: RefCell<Option<Rc<LocalZone>>> = const { RefCell::new(None) };
}

fn local_zone() -> Rc<LocalZone> {
    LOCAL_ZONE.with(|cell| {
        cell.borrow_mut()
            .get_or_insert_with(|| {
                let utc = LocalZone {
                    transitions: Vec::new(),
                    initial: 0,
                };
                let path = match std::env::var("TZ") {
                    Ok(name) if name.is_empty() || name.starts_with("UTC") => return Rc::new(utc),
                    Ok(name) => {
                        let name = name.trim_start_matches(':');
                        if name.starts_with('/') {
                            PathBuf::from(name)
                        } else {
                            Path::new(ZONEINFO_DIRECTORY).join(name)
                        }
                    }
                    Err(_) => PathBuf::from(LOCALTIME_FILE),
                };
                let mut bytes = Vec::new();
                let read = std::fs::File::open(path).and_then(|file| {
                    use std::io::Read;
                    file.take(TZIF_MAX_BYTES).read_to_end(&mut bytes)
                });
                Rc::new(read.ok().and_then(|_| parse_tzif(&bytes)).unwrap_or(utc))
            })
            .clone()
    })
}

// TZif v1 block, or the 64-bit v2+ block that follows it; the footer rule is not consulted.
fn parse_tzif(bytes: &[u8]) -> Option<LocalZone> {
    let counts = |header: &[u8]| -> Option<[usize; 6]> {
        if header.get(..TZIF_MAGIC.len())? != TZIF_MAGIC {
            return None;
        }
        let mut counts = [0; 6];
        for (index, count) in counts.iter_mut().enumerate() {
            let at = TZIF_COUNTS_OFFSET + index * 4;
            let word = header.get(at..at + 4)?;
            *count = u32::from_be_bytes(word.try_into().ok()?) as usize;
        }
        Some(counts)
    };
    let v1 = counts(bytes)?;
    let block_len = |c: [usize; 6], time: usize, leap: usize| {
        c[3] * time + c[3] + c[4] * TZIF_TTINFO_BYTES + c[5] + c[2] * leap + c[1] + c[0]
    };
    let v1_len = block_len(v1, TZIF_V1_TIME_BYTES, TZIF_V1_LEAP_BYTES);
    let version = *bytes.get(TZIF_VERSION_OFFSET)?;
    let (start, c, time_bytes) = if version >= b'2' {
        let header = bytes.get(TZIF_HEADER_BYTES + v1_len..)?;
        (
            TZIF_HEADER_BYTES * 2 + v1_len,
            counts(header)?,
            TZIF_V2_TIME_BYTES,
        )
    } else {
        (TZIF_HEADER_BYTES, v1, TZIF_V1_TIME_BYTES)
    };
    let [_, _, _, time_count, type_count, _] = c;
    let data = bytes.get(start..start + block_len(c, time_bytes, 0))?;
    let types_at = time_count * time_bytes;
    let infos_at = types_at + time_count;
    let offset_of = |index: usize| -> Option<i32> {
        let at = infos_at + index * TZIF_TTINFO_BYTES;
        Some(i32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
    };
    let mut transitions = Vec::with_capacity(time_count);
    for index in 0..time_count {
        let raw = data.get(index * time_bytes..(index + 1) * time_bytes)?;
        let at = if time_bytes == TZIF_V2_TIME_BYTES {
            i64::from_be_bytes(raw.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(raw.try_into().ok()?))
        };
        let kind = usize::from(*data.get(types_at + index)?);
        if kind >= type_count {
            return None;
        }
        transitions.push((at, offset_of(kind)?));
    }
    Some(LocalZone {
        transitions,
        initial: if type_count > 0 { offset_of(0)? } else { 0 },
    })
}

// GTK browse_files_popover: file actions above the view toggles; the rename popover holds
// the new name entry, its Rename button and a message label.
struct FileContextMenu {
    popover: crate::popover::Popover,
    visit: Button,
    copy: Button,
    bookmark: Button,
    rename: Button,
    delete: Button,
    hidden: crate::check_button::CheckButton,
    size: crate::check_button::CheckButton,
    time: crate::check_button::CheckButton,
    folders_first: crate::check_button::CheckButton,
    rename_popover: crate::popover::Popover,
    rename_entry: Entry,
    rename_button: Button,
    rename_error: Label,
    syncing: Cell<bool>,
    targets: RefCell<Vec<FileChooserFile>>,
}

impl FileContextMenu {
    fn new(relative: &WidgetState) -> Result<Self, FileChooserError> {
        use crate::check_button::CheckButton;
        let body = WidgetBox::new(BoxOrientation::Vertical, 0);
        let visit = Button::new("Visit File");
        let copy = Button::new("Copy Location");
        let bookmark = Button::new("Add to Bookmarks");
        let rename = Button::new("Rename…");
        let delete = Button::new("Delete");
        let hidden = CheckButton::new("Show Hidden Files");
        let size = CheckButton::new("Show Size Column");
        let time = CheckButton::new("Show Time");
        let folders_first = CheckButton::new("Sort Folders before Files");
        pack_visible(
            &body,
            &[
                (OwnedWidget::new(visit.clone()), false),
                (OwnedWidget::new(copy.clone()), false),
                (OwnedWidget::new(bookmark.clone()), false),
                (OwnedWidget::new(rename.clone()), false),
                (OwnedWidget::new(delete.clone()), false),
                (
                    OwnedWidget::new(crate::separator::Separator::new(BoxOrientation::Horizontal)),
                    false,
                ),
                (OwnedWidget::new(hidden.clone()), false),
                (OwnedWidget::new(size.clone()), false),
                (OwnedWidget::new(time.clone()), false),
                (OwnedWidget::new(folders_first.clone()), false),
            ],
        )?;
        body.widget().set_visible(true)?;
        let popover = crate::popover::Popover::new(Some(relative)).map_err(component)?;
        popover
            .set_child(Some(&OwnedWidget::new(body)))
            .map_err(component)?;
        let editor = WidgetBox::new(BoxOrientation::Vertical, FILE_CHOOSER_SPACING);
        let row = WidgetBox::new(BoxOrientation::Horizontal, FILE_CHOOSER_SPACING);
        let rename_entry = Entry::new("")?;
        let rename_button = Button::new("Rename");
        let rename_error = Label::new("");
        pack_visible(
            &row,
            &[
                (OwnedWidget::new(rename_entry.clone()), true),
                (OwnedWidget::new(rename_button.clone()), false),
            ],
        )?;
        pack_visible(
            &editor,
            &[
                (OwnedWidget::new(Label::new("File Name")), false),
                (OwnedWidget::new(row), false),
                (OwnedWidget::new(rename_error.clone()), false),
            ],
        )?;
        editor.widget().set_visible(true)?;
        let rename_popover = crate::popover::Popover::new(Some(relative)).map_err(component)?;
        rename_popover
            .set_child(Some(&OwnedWidget::new(editor)))
            .map_err(component)?;
        Ok(Self {
            popover,
            visit,
            copy,
            bookmark,
            rename,
            delete,
            hidden,
            size,
            time,
            folders_first,
            rename_popover,
            rename_entry,
            rename_button,
            rename_error,
            syncing: Cell::new(false),
            targets: RefCell::new(Vec::new()),
        })
    }
}

const RENAME_ERROR: &str = "The file could not be renamed";
const DELETE_ERROR: &str = "The file could not be deleted";
const DELETE_DETAIL: &str = "If you delete an item, it will be permanently lost.";

impl FileChooser {
    // GTK key-press capture: in browse mode a printable key typed outside the entries starts
    // search with that text; saving keeps typing for the name entry.
    fn type_to_search(&self, typed: char) -> Result<bool, FileChooserError> {
        let entries = [
            &self.0.name_entry,
            &self.0.location_entry,
            &self.0.search_entry,
            &self.0.new_folder.name,
            &self.0.menu.rename_entry,
        ];
        if typed.is_control()
            || self.operation_mode() != FileChooserOperationMode::Browse
            || is_saving(self.get_action())
            || entries.iter().any(|entry| entry.widget().has_focus())
        {
            return Ok(false);
        }
        self.0.search_entry.set_text(&typed.to_string())?;
        self.set_operation_mode(FileChooserOperationMode::Search)?;
        self.0.search_entry.editable().set_position(None);
        Ok(true)
    }

    pub fn context_popover(&self) -> crate::popover::Popover {
        self.0.menu.popover.clone()
    }

    pub fn rename_popover(&self) -> crate::popover::Popover {
        self.0.menu.rename_popover.clone()
    }

    fn install_context_menu(&self) -> Result<(), FileChooserError> {
        let menu = &self.0.menu;
        type Action = fn(&FileChooser) -> Result<(), FileChooserError>;
        let actions: [(&Button, Action); 6] = [
            (&menu.visit, FileChooser::visit_context_file),
            (&menu.copy, FileChooser::copy_context_location),
            (&menu.bookmark, FileChooser::bookmark_context_folders),
            (&menu.rename, FileChooser::show_rename),
            (&menu.delete, FileChooser::confirm_delete),
            (&menu.rename_button, FileChooser::rename_context_file),
        ];
        for (button, action) in actions {
            let weak = self.downgrade();
            button.connect_clicked(move |_| {
                if let Some(chooser) = weak.upgrade() {
                    let result = chooser.0.menu.popover.popdown().map_err(component);
                    let result = result.and_then(|()| action(&chooser));
                    chooser.store_result(result);
                }
            })?;
        }
        type Toggle = fn(&FileChooser, bool) -> Result<(), FileChooserError>;
        let toggles: [(&crate::check_button::CheckButton, Toggle); 4] = [
            (&menu.hidden, FileChooser::set_show_hidden),
            (&menu.size, |chooser, value| {
                let mut view = chooser.view_settings();
                view.show_size_column = value;
                chooser.set_view_settings(view)
            }),
            (&menu.time, |chooser, value| {
                let mut view = chooser.view_settings();
                view.date_with_time = value;
                chooser.set_view_settings(view)
            }),
            (&menu.folders_first, |chooser, value| {
                let mut view = chooser.view_settings();
                view.sort_directories_first = value;
                chooser.set_view_settings(view)
            }),
        ];
        for (check, toggle) in toggles {
            let weak = self.downgrade();
            check.connect_toggled(move |change| {
                let Some(chooser) = weak.upgrade().filter(|c| !c.0.menu.syncing.get()) else {
                    return;
                };
                let result = toggle(&chooser, change.current);
                chooser.store_result(result);
            })?;
        }
        let weak = self.downgrade();
        menu.rename_entry.editable().connect_change(move |event| {
            if event.before.text == event.after.text {
                return;
            }
            if let Some(chooser) = weak.upgrade() {
                let result = chooser.check_rename_name();
                chooser.store_result(result);
            }
        });
        Ok(())
    }

    /// GTK popup_file_list_menu: acts on the selection (else the cursor row); Visit appears
    /// in search and recent modes, Rename and Delete for one browsed item.
    pub fn popup_file_context(&self) -> Result<(), FileChooserError> {
        self.widget().ensure_interactive()?;
        let visible = self.visible_files()?;
        let (mut chosen, cursor, mode, view, hidden, clipboard) = {
            let state = self.0.state.borrow();
            (
                state.selection.clone(),
                state.cursor.clone(),
                state.operation_mode,
                state.view,
                state.hidden,
                state.desktop.clipboard.is_some(),
            )
        };
        if chosen.is_empty() {
            chosen.extend(cursor);
        }
        let targets: Vec<FileChooserFile> = chosen
            .iter()
            .filter_map(|location| visible.iter().find(|file| file.location == *location))
            .cloned()
            .collect();
        let menu = &self.0.menu;
        let browse = mode == FileChooserOperationMode::Browse;
        menu.visit.widget().set_visible(!browse)?;
        menu.visit.widget().set_sensitive(targets.len() == 1)?;
        menu.copy
            .widget()
            .set_sensitive(clipboard && !targets.is_empty())?;
        menu.bookmark
            .widget()
            .set_sensitive(targets.iter().any(|file| file.directory))?;
        for button in [&menu.rename, &menu.delete] {
            button
                .widget()
                .set_sensitive(browse && targets.len() == 1)?;
        }
        menu.syncing.set(true);
        let synced = menu
            .hidden
            .set_active(hidden)
            .and_then(|()| menu.size.set_active(view.show_size_column))
            .and_then(|()| menu.time.set_active(view.date_with_time))
            .and_then(|()| menu.folders_first.set_active(view.sort_directories_first));
        menu.syncing.set(false);
        synced?;
        menu.targets.replace(targets);
        menu.popover.popup().map_err(component)
    }

    fn single_target(&self) -> Result<FileChooserFile, FileChooserError> {
        match &self.0.menu.targets.borrow()[..] {
            [file] => Ok(file.clone()),
            _ => Err(FileChooserError::UnknownFile),
        }
    }

    // GTK visit_file_cb: browse the file's folder and select it there.
    fn visit_context_file(&self) -> Result<(), FileChooserError> {
        let file = self.single_target()?;
        self.set_operation_mode(FileChooserOperationMode::Browse)?;
        self.select_file(&file.location).map(drop)
    }

    // GTK copy_file_location_cb: the chosen URIs, space separated, go to the clipboard.
    fn copy_context_location(&self) -> Result<(), FileChooserError> {
        let clipboard = self.0.state.borrow().desktop.clipboard.clone();
        let clipboard = clipboard.ok_or(FileChooserError::InvalidValue)?;
        let uris: Vec<String> = self
            .0
            .menu
            .targets
            .borrow()
            .iter()
            .map(|file| file.location.uri.clone())
            .collect();
        drop(clipboard.set_text(&uris.join(" ")));
        Ok(())
    }

    // GTK add_bookmark_foreach_cb: each chosen folder not yet bookmarked is inserted first and
    // the gtk-3.0 bookmarks file is rewritten; a failed write leaves the bookmarks unchanged.
    fn bookmark_context_folders(&self) -> Result<(), FileChooserError> {
        let folders: Vec<FileLocation> = self
            .0
            .menu
            .targets
            .borrow()
            .iter()
            .filter(|file| file.directory)
            .map(|file| file.location.clone())
            .collect();
        let mut desktop = self.0.state.borrow().desktop.clone();
        let mut bookmarks = desktop.places.bookmarks.clone();
        for folder in folders {
            let location = PlaceLocation::from_uri(folder.uri()).map_err(component)?;
            if !bookmarks
                .iter()
                .any(|bookmark| bookmark.location == location)
            {
                let label = None;
                bookmarks.insert(0, DesktopBookmark { location, label });
            }
        }
        let path = desktop.places.bookmarks_file.clone().unwrap_or_default();
        desktop
            .places
            .save_bookmarks(bookmarks)
            .map_err(|source| FileChooserError::Io { path, source })?;
        self.set_desktop_settings(desktop)
    }

    fn show_rename(&self) -> Result<(), FileChooserError> {
        let file = self.single_target()?;
        let menu = &self.0.menu;
        menu.rename_entry.set_text(&file.display_name)?;
        self.check_rename_name()?;
        menu.rename_popover.popup().map_err(component)?;
        menu.rename_entry.widget().grab_focus()?;
        Ok(())
    }

    // The file variant of check_valid_child_name; the original name keeps Rename sensitive.
    fn check_rename_name(&self) -> Result<(), FileChooserError> {
        let menu = &self.0.menu;
        let name = menu.rename_entry.get_text()?;
        let original = self.single_target().ok();
        let refusal = match name.as_str() {
            "" => Some(""),
            "." => Some("A file cannot be called “.”"),
            ".." => Some("A file cannot be called “..”"),
            name if name.contains('/') => Some("File names cannot contain “/”"),
            _ => None,
        };
        let taken = refusal.is_none()
            && original
                .as_ref()
                .is_some_and(|file| file.display_name != name)
            && self
                .0
                .state
                .borrow()
                .files
                .iter()
                .any(|file| file.display_name == name);
        let message = match (refusal, taken) {
            (Some(message), _) => message,
            (None, true) => NEW_FILE_EXISTS,
            (None, false) => "",
        };
        menu.rename_error.set_text(message)?;
        menu.rename_button
            .widget()
            .set_sensitive(refusal.is_none() && !taken)?;
        Ok(())
    }

    // GTK rename_file_rename_clicked: g_file_set_display_name on a worker, then reload.
    fn rename_context_file(&self) -> Result<(), FileChooserError> {
        let menu = &self.0.menu;
        let file = self.single_target()?;
        let name = menu.rename_entry.get_text()?;
        menu.rename_popover.popdown().map_err(component)?;
        if name == file.display_name {
            return Ok(());
        }
        let source = file.location.path.clone();
        let target = source.with_file_name(&name);
        let renamed = spawn_worker("hex-file-rename", move || {
            std::fs::rename(&source, &target).map_err(|error| FileChooserError::Io {
                path: source,
                source: error,
            })
        })?;
        self.finish_file_operation(renamed, RENAME_ERROR);
        Ok(())
    }

    // GTK delete_file_cb: a question dialog confirms, then the item is deleted on a worker.
    fn confirm_delete(&self) -> Result<(), FileChooserError> {
        let file = self.single_target()?;
        let parent = self.widget().containing_window()?;
        let prompt = crate::dialog::MessageDialog::new(
            parent.as_ref(),
            crate::dialog::MessageType::Question,
            crate::dialog::MessageButtons::None,
            &format!(
                "Are you sure you want to permanently delete “{}”?",
                file.display_name
            ),
        )?;
        prompt.format_secondary_text(Some(DELETE_DETAIL))?;
        let dialog = prompt.dialog();
        dialog.add_button("_Cancel", ResponseId::CANCEL)?;
        dialog.add_button("_Delete", ResponseId::ACCEPT)?;
        dialog.set_default_response(ResponseId::ACCEPT)?;
        let future = dialog.response_async(true)?;
        dialog.window().widget().set_visible(true)?;
        let weak = self.downgrade();
        self.0.context.spawn_local(async move {
            let outcome = future.await;
            prompt.dialog().window().widget().destroy();
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            if outcome != crate::dialog::DialogOutcome::Response(ResponseId::ACCEPT) {
                return;
            }
            let path = file.location.path.clone();
            let directory = file.directory;
            let deleted = spawn_worker("hex-file-delete", move || {
                let removed = if directory {
                    std::fs::remove_dir(&path)
                } else {
                    std::fs::remove_file(&path)
                };
                removed.map_err(|source| FileChooserError::Io { path, source })
            });
            match deleted {
                Ok(deleted) => chooser.finish_file_operation(deleted, DELETE_ERROR),
                Err(error) => chooser.store_result(Err(error)),
            }
        });
        Ok(())
    }

    // Success reloads the browsed folder; failure shows GTK's error dialog.
    fn finish_file_operation(
        &self,
        operation: WorkerFuture<Result<(), FileChooserError>>,
        failure: &'static str,
    ) {
        let weak = self.downgrade();
        self.0.context.spawn_local(async move {
            let result = operation.await;
            let Some(chooser) = weak.upgrade() else {
                return;
            };
            let result = match result {
                Ok(()) => chooser.reload_browse_folder().map(drop),
                Err(error) => {
                    let shown = chooser.error_message(failure, &error_detail(&error));
                    shown.and(Err(error))
                }
            };
            chooser.store_result(result);
        });
    }
}

struct FileChooserWidgetInput(WeakFileChooser);

impl crate::event_controller::EventControllerClass for FileChooserWidgetInput {
    fn handle_event(
        &self,
        _controller: &crate::event_controller::EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, crate::event_controller::ControllerError> {
        use crate::accelerator::{
            ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT, ACCEL_SUPER,
        };
        let Some(chooser) = self.0.upgrade() else {
            return Ok(false);
        };
        // GTK list_button_press_event_cb and the popup-menu keybindings open the context menu.
        if event.get_event_type() == crate::gdk_event::GdkEventType::ButtonPress
            && !chooser.0.location_entry.widget().has_focus()
            && event.get_button() == Some(CONTEXT_MENU_BUTTON)
        {
            let result = chooser.popup_file_context();
            let handled = result.is_ok();
            chooser.store_result(result);
            return Ok(handled);
        }
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let modifiers = event.get_state().unwrap_or(0)
            & (ACCEL_SHIFT
                | ACCEL_CONTROL
                | ACCEL_ALT
                | ACCEL_MOD4
                | ACCEL_SUPER
                | ACCEL_HYPER
                | ACCEL_META);
        let Some(name) = event.get_keyval().and_then(crate::keysym::keyval_name) else {
            return Ok(false);
        };
        let alt = modifiers == ACCEL_ALT;
        let editing = chooser.0.state.borrow().location_visible
            && chooser.operation_mode() == FileChooserOperationMode::Browse;
        let navigation = match (modifiers, name.as_str()) {
            (ACCEL_ALT, "Left" | "KP_Left") => Some(chooser.navigate_history(-1)),
            (ACCEL_ALT, "Right" | "KP_Right") => Some(chooser.navigate_history(1)),
            (0, "Escape") if editing => Some(chooser.cancel_location()),
            (0, "Escape") if chooser.get_search_mode() => Some(chooser.set_search_mode(false)),
            _ if editing
                && chooser.0.location_entry.widget().has_focus()
                && !alt
                && !(modifiers == ACCEL_CONTROL && name == "l") =>
            {
                return Ok(false);
            }
            _ => None,
        };
        if let Some(result) = navigation {
            chooser.store_result(result);
            return Ok(true);
        }
        use FileChooserWidgetAction as A;
        let name = name.as_str();
        if matches!((modifiers, name), (0, "Menu") | (ACCEL_SHIFT, "F10")) {
            let result = chooser.popup_file_context();
            let handled = result.is_ok();
            chooser.store_result(result);
            return Ok(handled);
        }
        let action = match (modifiers, name) {
            (ACCEL_CONTROL, "l") => A::LocationTogglePopup,
            (ACCEL_CONTROL, "v") => A::LocationPopupOnPaste,
            (ACCEL_CONTROL, "h") => A::ShowHidden,
            (ACCEL_CONTROL, "f") => A::SearchShortcut,
            (0, "slash") => A::LocationPopup(Some("/".to_owned())),
            (0, "asciitilde" | "dead_tilde") => A::LocationPopup(Some("~".to_owned())),
            (_, "Up" | "KP_Up") if alt || modifiers == ACCEL_ALT | ACCEL_SHIFT => A::UpFolder,
            (_, "Down" | "KP_Down") if alt || modifiers == ACCEL_ALT | ACCEL_SHIFT => A::DownFolder,
            (_, "Home" | "KP_Home") if alt => A::HomeFolder,
            (_, "d") if alt => A::DesktopFolder,
            (_, "s") if alt => A::SearchShortcut,
            (_, "r") if alt => A::RecentShortcut,
            (_, "p") if alt => A::PlacesShortcut,
            (_, digit) if alt && digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() => {
                A::QuickBookmark(if digit == "0" {
                    9
                } else {
                    i32::from(digit.as_bytes()[0] - b'1')
                })
            }
            (0 | ACCEL_SHIFT, _) => {
                let typed = event
                    .get_keyval()
                    .and_then(crate::keysym::keyval_to_unicode);
                let result = typed.map_or(Ok(false), |typed| chooser.type_to_search(typed));
                let handled = matches!(result, Ok(true));
                chooser.store_result(result.map(drop));
                return Ok(handled);
            }
            _ => return Ok(false),
        };
        chooser.widget().ensure_interactive()?;
        let result = chooser.emit_widget_action(action).map(drop);
        let handled = result.is_ok();
        chooser.store_result(result);
        Ok(handled)
    }
}

struct FileChooserDialogInner {
    dialog: crate::dialog::DialogWindow,
    chooser: FileChooserWidget,
    handlers: RefCell<Vec<HandlerId>>,
    response_guard: Cell<Option<HandlerId>>,
    destroyed: RefCell<Vec<(WidgetState, HandlerId)>>,
    pending_save: RefCell<Option<SaveRequest>>,
    bypass: Cell<Option<ResponseId>>,
}

// An accept response held back while the target's existence is checked and, when it exists,
// while the replace prompt is open. Dropping it destroys the prompt.
struct SaveRequest {
    token: OwnerId,
    file: FileLocation,
    response: ResponseId,
    response_revision: crate::dialog::DialogResponseRevision,
    task: Option<TaskId>,
    prompt: Option<crate::dialog::MessageDialog>,
}

impl Drop for SaveRequest {
    fn drop(&mut self) {
        if let Some(prompt) = self.prompt.take() {
            let window = prompt.dialog().window();
            window.get_group().remove_grab(&prompt.widget_state());
            window.widget().destroy();
        }
    }
}

impl Drop for FileChooserDialogInner {
    fn drop(&mut self) {
        if let Some(handler) = self.response_guard.take() {
            self.dialog.disconnect(handler);
        }
        for handler in self.handlers.get_mut().drain(..) {
            self.chooser.disconnect(handler);
        }
        for (widget, handler) in self.destroyed.get_mut().drain(..) {
            widget.disconnect_changed(handler);
        }
        if let Some(task) = self
            .pending_save
            .get_mut()
            .take()
            .and_then(|mut pending| pending.task.take())
        {
            self.chooser.0.0.context.cancel(task);
        }
    }
}

#[derive(Clone)]
pub struct FileChooserDialog(Rc<FileChooserDialogInner>);

impl FileChooserDialog {
    pub fn new(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        buttons: &[(&str, ResponseId)],
    ) -> Result<Self, FileChooserError> {
        Self::with_settings(title, parent, action, context, mime, buttons, None)
    }

    pub fn with_settings(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        buttons: &[(&str, ResponseId)],
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, FileChooserError> {
        let chooser = FileChooserWidget::new(action, context, mime)?;
        Self::with_chooser(title, parent, chooser, buttons, settings)
    }

    /// As new, with explicit desktop services for its chooser (FileChooser::with_desktop).
    pub fn with_desktop(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        buttons: &[(&str, ResponseId)],
        desktop: FileChooserDesktopSettings,
    ) -> Result<Self, FileChooserError> {
        let chooser = FileChooserWidget::with_desktop(action, context, mime, desktop)?;
        Self::with_chooser(title, parent, chooser, buttons, None)
    }

    fn with_chooser(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        chooser: FileChooserWidget,
        buttons: &[(&str, ResponseId)],
        settings: Option<&crate::settings::Settings>,
    ) -> Result<Self, FileChooserError> {
        let settings = match settings {
            Some(settings) => Some(settings.clone()),
            None => parent
                .map(|parent| parent.widget().bound_settings())
                .transpose()?
                .flatten(),
        };
        let environment = parent.map(crate::window::Window::environment);
        let dialog = crate::dialog::DialogWindow::with_preferences(
            title,
            None,
            environment.as_ref(),
            settings.as_ref(),
        )?;
        dialog
            .window()
            .widget()
            .set_constructed_type("GtkFileChooserDialog", "window");
        dialog
            .window()
            .set_default_size(1020, 640)
            .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        dialog.add_buttons(buttons)?;
        dialog
            .window()
            .set_transient_for(parent)
            .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        dialog
            .get_content_area()
            .pack_start(OwnedWidget::new(chooser.clone()), true, true, 0)?;
        chooser.widget().set_visible(true)?;
        let owner = Self(Rc::new(FileChooserDialogInner {
            dialog,
            chooser,
            handlers: RefCell::new(Vec::new()),
            response_guard: Cell::new(None),
            destroyed: RefCell::new(Vec::new()),
            pending_save: RefCell::new(None),
            bypass: Cell::new(None),
        }));
        let weak = Rc::downgrade(&owner.0);
        let handler = owner.0.dialog.connect_response_guard(move |(_, response)| {
            let Some(inner) = weak.upgrade() else {
                return false;
            };
            let owner = FileChooserDialog(inner);
            owner
                .defer_save_response(*response)
                .unwrap_or_else(|error| {
                    owner.0.chooser.store_result(Err(error));
                    true
                })
        });
        owner.0.response_guard.set(Some(handler));
        // Any property or selection change makes a pending overwrite check obsolete.
        let cancel = |weak: Weak<FileChooserDialogInner>| {
            move || {
                if let Some(inner) = weak.upgrade() {
                    FileChooserDialog(inner).cancel_save();
                }
            }
        };
        let on_property = cancel(Rc::downgrade(&owner.0));
        let on_selection = cancel(Rc::downgrade(&owner.0));
        let weak = Rc::downgrade(&owner.0);
        let handlers = [
            owner
                .0
                .chooser
                .connect_property_notify(move |_| on_property()),
            owner
                .0
                .chooser
                .connect_selection_changed(move |_| on_selection()),
            owner.0.chooser.connect_file_activated(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let result = FileChooserDialog(inner.clone()).activate_accept();
                    inner.chooser.store_result(result);
                }
            }),
        ];
        owner.0.handlers.borrow_mut().extend(handlers);
        let weak = Rc::downgrade(&owner.0);
        owner
            .window()
            .widget()
            .connect_mapping_changed(move |change| {
                if let (true, Some(inner)) = (change.current, weak.upgrade()) {
                    let result = FileChooserDialog(inner.clone()).ensure_default_response();
                    inner.chooser.store_result(result);
                }
            })?;
        owner.install_search_toggle()?;
        for widget in [owner.window().widget(), owner.0.chooser.widget()] {
            let on_destroy = cancel(Rc::downgrade(&owner.0));
            let handler = widget.connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    on_destroy();
                }
            })?;
            owner.0.destroyed.borrow_mut().push((widget, handler));
        }
        Ok(owner)
    }

    pub fn dialog(&self) -> crate::dialog::DialogWindow {
        self.0.dialog.clone()
    }

    pub fn chooser(&self) -> FileChooser {
        self.0.chooser.chooser()
    }

    pub fn window(&self) -> crate::window::Window {
        self.0.dialog.window()
    }

    // GTK file_chooser_widget_file_activated: activate the default widget, else the first
    // sensitive accept-response button of the action area.
    fn activate_accept(&self) -> Result<(), FileChooserError> {
        if self.window().activate_default() {
            return Ok(());
        }
        match self.accept_response(true)? {
            Some(response) => Ok(self.0.dialog.response(response)?),
            None => Ok(()),
        }
    }

    // GTK get_accept_action_widget: action-area children in order, then header-bar responses.
    fn accept_response(
        &self,
        sensitive_only: bool,
    ) -> Result<Option<ResponseId>, FileChooserError> {
        let dialog = &self.0.dialog;
        let children = dialog.get_action_area().show_all_children()?;
        let mut candidates: Vec<(ResponseId, WidgetState)> = children
            .iter()
            .filter_map(|child| {
                let widget = child.widget_state();
                dialog
                    .get_response_for_widget(&widget)
                    .map(|id| (id, widget))
            })
            .collect();
        for response in ACCEPT_RESPONSES {
            if let Some(object) = dialog.get_widget_for_response(response) {
                candidates.push((response, object.widget_state()));
            }
        }
        Ok(candidates
            .into_iter()
            .find(|(response, widget)| {
                ACCEPT_RESPONSES.contains(response) && (!sensitive_only || widget.is_sensitive())
            })
            .map(|(response, _)| response))
    }

    /// GTK ensure_default_response, run at map: the accept button becomes the default.
    fn ensure_default_response(&self) -> Result<(), FileChooserError> {
        if let Some(response) = self.accept_response(true)? {
            self.0.dialog.set_default_response(response)?;
        }
        Ok(())
    }

    fn install_search_toggle(&self) -> Result<(), FileChooserError> {
        Ok(())
    }

    pub fn overwrite_dialog(&self) -> Option<crate::dialog::MessageDialog> {
        let pending = self.0.pending_save.borrow();
        pending.as_ref().and_then(|pending| pending.prompt.clone())
    }

    fn cancel_save(&self) {
        let retired = self.0.pending_save.take();
        if let Some(task) = retired.as_ref().and_then(|pending| pending.task) {
            self.0.chooser.0.0.context.cancel(task);
        }
    }

    fn take_save(&self, token: OwnerId) -> Option<SaveRequest> {
        let mut pending = self.0.pending_save.borrow_mut();
        if pending
            .as_ref()
            .is_some_and(|pending| pending.token == token)
        {
            pending.take()
        } else {
            None
        }
    }

    fn pending_file(&self, token: OwnerId) -> Result<FileLocation, FileChooserError> {
        let pending = self.0.pending_save.borrow();
        pending
            .as_ref()
            .filter(|pending| pending.token == token)
            .map(|pending| pending.file.clone())
            .ok_or(FileChooserError::Stale)
    }

    // True holds the response back while a Save target is checked for overwrite confirmation.
    fn defer_save_response(&self, response: ResponseId) -> Result<bool, FileChooserError> {
        if self.0.bypass.take() == Some(response) {
            return Ok(false);
        }
        if !ACCEPT_RESPONSES.contains(&response) {
            self.cancel_save();
            return Ok(false);
        }
        let chooser = &self.0.chooser;
        // GTK should_respond: Open needs a file and enters a selected folder instead;
        // Select Folder needs a folder; Create Folder makes the folder first.
        match chooser.get_action() {
            FileChooserAction::Open => return self.hold_open_response(),
            FileChooserAction::SelectFolder => return Ok(chooser.get_file()?.is_none()),
            FileChooserAction::CreateFolder => return self.create_folder_response(response),
            FileChooserAction::Save if chooser.get_file()?.is_none() => return Ok(true),
            FileChooserAction::Save => {}
        }
        if !chooser.get_do_overwrite_confirmation() {
            return Ok(false);
        }
        if self.0.pending_save.borrow().is_some() {
            return Ok(true);
        }
        let file = chooser.get_file()?.ok_or(FileChooserError::UnknownFile)?;
        let path = file.path.clone();
        let observation = spawn_worker("hex-save-observation", move || {
            match std::fs::metadata(&path) {
                Ok(metadata) => Ok(Some(metadata.is_dir())),
                Err(source) if source.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(FileChooserError::Io { path, source }),
            }
        })?;
        let token = OwnerId::new();
        self.0.pending_save.replace(Some(SaveRequest {
            token,
            file,
            response,
            response_revision: self.0.dialog.model().response_revision(),
            task: None,
            prompt: None,
        }));
        let weak = Rc::downgrade(&self.0);
        let task = chooser.0.0.context.spawn_local(async move {
            let observed = observation.await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let prompt = FileChooserDialog(inner).prepare_save(token, observed);
            let result = match prompt {
                Ok(Some(future)) => {
                    let outcome = future.await;
                    let Some(inner) = weak.upgrade() else {
                        return;
                    };
                    let owner = FileChooserDialog(inner);
                    let accepted =
                        outcome == crate::dialog::DialogOutcome::Response(ResponseId::ACCEPT);
                    if accepted {
                        owner.complete_save(token)
                    } else {
                        owner.take_save(token);
                        Ok(())
                    }
                }
                other => other.map(drop),
            };
            if let Some(inner) = weak.upgrade() {
                if result.is_err() {
                    FileChooserDialog(inner.clone()).take_save(token);
                }
                inner.chooser.store_result(result);
            }
        });
        if let Some(pending) = self.0.pending_save.borrow_mut().as_mut() {
            pending.task = Some(task);
        }
        Ok(true)
    }

    fn hold_open_response(&self) -> Result<bool, FileChooserError> {
        let chooser = &self.0.chooser;
        let files = chooser.get_files()?;
        let [single] = &files[..] else {
            return Ok(files.is_empty());
        };
        let visible = chooser.visible_files()?;
        let folder = visible
            .iter()
            .any(|file| file.location == *single && file.directory);
        if folder {
            chooser.set_current_folder_file(single)?;
        }
        Ok(folder)
    }

    // An existing folder is entered, an existing file is reported, a missing name is created
    // on a worker and the held response is then replayed.
    fn create_folder_response(&self, response: ResponseId) -> Result<bool, FileChooserError> {
        if self.0.pending_save.borrow().is_some() {
            return Ok(true);
        }
        let chooser = &self.0.chooser;
        let Some(file) = chooser.get_file()? else {
            return Ok(true);
        };
        let path = file.path.clone();
        let creation =
            spawn_worker(
                "hex-create-folder-response",
                move || match std::fs::symlink_metadata(&path) {
                    Ok(metadata) => Ok(Some(metadata.is_dir())),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        std::fs::create_dir(&path)
                            .map(|()| None)
                            .map_err(|source| FileChooserError::Io { path, source })
                    }
                    Err(source) => Err(FileChooserError::Io { path, source }),
                },
            )?;
        let token = OwnerId::new();
        self.0.pending_save.replace(Some(SaveRequest {
            token,
            file: file.clone(),
            response,
            response_revision: self.0.dialog.model().response_revision(),
            task: None,
            prompt: None,
        }));
        let weak = Rc::downgrade(&self.0);
        let task = chooser.0.0.context.spawn_local(async move {
            let created = creation.await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let owner = FileChooserDialog(inner.clone());
            let result = match created {
                Ok(None) => owner.complete_save(token),
                Ok(Some(true)) => {
                    owner.take_save(token);
                    inner.chooser.set_current_folder_file(&file).map(drop)
                }
                Ok(Some(false)) => {
                    owner.take_save(token);
                    let detail = io::Error::from(io::ErrorKind::AlreadyExists).to_string();
                    inner.chooser.error_message(FOLDER_OVER_FILE_ERROR, &detail)
                }
                Err(error) => {
                    owner.take_save(token);
                    let shown = inner
                        .chooser
                        .error_message(FOLDER_CREATE_ERROR, &error_detail(&error));
                    shown.and(Err(error))
                }
            };
            inner.chooser.store_result(result);
        });
        if let Some(pending) = self.0.pending_save.borrow_mut().as_mut() {
            pending.task = Some(task);
        }
        Ok(true)
    }

    // Some(true) is an existing folder, Some(false) an existing file and None a missing target.
    // Returns the replace prompt's response future when confirmation is needed.
    fn prepare_save(
        &self,
        token: OwnerId,
        observed: Result<Option<bool>, FileChooserError>,
    ) -> Result<Option<crate::dialog::ResponseFuture>, FileChooserError> {
        let observed = observed?;
        let file = self.pending_file(token)?;
        let chooser = &self.0.chooser;
        match observed {
            Some(true) => {
                self.take_save(token);
                chooser.set_current_folder_file(&file)?;
                return Ok(None);
            }
            None => {
                self.complete_save(token)?;
                return Ok(None);
            }
            Some(false) => {}
        }
        match chooser.emit_confirm_overwrite(&file) {
            FileChooserConfirmation::AcceptFilename => {
                self.complete_save(token)?;
                Ok(None)
            }
            FileChooserConfirmation::SelectAgain => {
                self.take_save(token);
                chooser.0.0.name_entry.widget().grab_focus()?;
                Ok(None)
            }
            FileChooserConfirmation::Confirm => self.show_replace_prompt(token, &file).map(Some),
        }
    }

    fn show_replace_prompt(
        &self,
        token: OwnerId,
        file: &FileLocation,
    ) -> Result<crate::dialog::ResponseFuture, FileChooserError> {
        let name = file
            .path()
            .file_name()
            .ok_or(FileChooserError::InvalidValue)?
            .to_string_lossy();
        let prompt = crate::dialog::MessageDialog::new(
            Some(&self.window()),
            crate::dialog::MessageType::Question,
            crate::dialog::MessageButtons::None,
            &format!("A file named “{name}” already exists. Do you want to replace it?"),
        )?;
        let dialog = prompt.dialog();
        dialog.window().set_destroy_with_parent(true);
        prompt.format_secondary_text(Some(&format!(
            "Replacing the file in “{}” will overwrite its contents.",
            file.path().parent().unwrap_or(Path::new("/")).display()
        )))?;
        dialog.add_button("_Replace", ResponseId::ACCEPT)?;
        dialog.add_button("_Cancel", ResponseId::CANCEL)?;
        dialog.set_default_response(ResponseId::ACCEPT)?;
        let future = dialog.response_async(true)?;
        self.0
            .pending_save
            .borrow_mut()
            .as_mut()
            .filter(|pending| pending.token == token)
            .ok_or(FileChooserError::Stale)?
            .prompt = Some(prompt.clone());
        dialog.window().widget().set_visible(true)?;
        dialog
            .window()
            .get_group()
            .add_grab(&OwnedWidget::new(prompt))
            .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        Ok(future)
    }

    // Replays the held response unless the selection or the dialog's responses moved on.
    fn complete_save(&self, token: OwnerId) -> Result<(), FileChooserError> {
        let pending = self.take_save(token).ok_or(FileChooserError::Stale)?;
        self.window().widget().ensure_live()?;
        if self.0.chooser.get_file()?.as_ref() != Some(&pending.file) {
            return Err(FileChooserError::Stale);
        }
        self.0.bypass.set(Some(pending.response));
        let result = self
            .0
            .dialog
            .response_if_revision(pending.response, pending.response_revision);
        self.0.bypass.set(None);
        Ok(result?)
    }
}

impl WidgetObject for FileChooserDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.dialog.show_all_children()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserNativeProperty {
    AcceptLabel,
    CancelLabel,
}

#[derive(Clone, Debug)]
pub struct FileChooserNativeNotification {
    pub property: FileChooserNativeProperty,
}

/// Which presentation the last show used (GTK MODE_FALLBACK or MODE_PORTAL).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserNativeMode {
    Fallback,
    Portal,
}

// A running portal request: the worker's cancel flag (which closes the portal Request) and,
// for a modal dialog, GTK's invisible grab widget in the parent's window group.
struct NativePortal {
    cancelled: Arc<AtomicBool>,
    grab: Option<(crate::window_group::WindowGroup, crate::window::Window)>,
}

impl Drop for NativePortal {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some((group, window)) = self.grab.take() {
            group.remove_grab(&window.widget());
            window.widget().destroy();
        }
    }
}

const FILE_CHOOSER_PORTAL: &str = "org.freedesktop.portal.FileChooser";
// The portal interface version that understands the directory option.
const PORTAL_DIRECTORY_VERSION: u32 = 3;
const PORTAL_RESPONSE_SUCCESS: u32 = 0;
const PORTAL_RESPONSE_CANCELLED: u32 = 1;
const GTK_USE_PORTAL_ENVIRONMENT: &str = "GTK_USE_PORTAL";
const FLATPAK_INFO_FILE: &str = "/.flatpak-info";
const SNAP_ENVIRONMENT: &str = "SNAP";

// gtk_should_use_portal: a Flatpak sandbox, a Snap environment or GTK_USE_PORTAL=1.
fn should_use_portal() -> bool {
    Path::new(FLATPAK_INFO_FILE).exists()
        || std::env::var_os(SNAP_ENVIRONMENT).is_some()
        || std::env::var(GTK_USE_PORTAL_ENVIRONMENT).is_ok_and(|value| value.starts_with('1'))
}

// gtk_file_filter_to_gvariant as (sa(us)); unnamed filters have no portal form.
fn filter_variant(filter: &FileFilter) -> Option<crate::desktop_bus::BusValue> {
    use crate::desktop_bus::BusValue;
    let variant = filter.to_gvariant().ok()?;
    let rules = variant
        .rules
        .into_iter()
        .map(|rule| BusValue::Struct(vec![BusValue::U32(rule.kind), BusValue::String(rule.value)]))
        .collect();
    Some(BusValue::Struct(vec![
        BusValue::String(variant.name),
        BusValue::Array {
            element_signature: "(us)".to_owned(),
            values: rules,
        },
    ]))
}

// The (sa(us)) current_filter of a portal response.
fn variant_filter(value: &crate::desktop_bus::BusValue) -> Option<FileFilter> {
    use crate::desktop_bus::BusValue;
    let BusValue::Struct(fields) = value else {
        return None;
    };
    let [BusValue::String(name), BusValue::Array { values, .. }] = fields.as_slice() else {
        return None;
    };
    let rules = values
        .iter()
        .filter_map(|rule| match rule {
            BusValue::Struct(parts) => match parts.as_slice() {
                [BusValue::U32(kind), BusValue::String(value)] => {
                    Some(crate::file_filter::FileFilterVariantRule {
                        kind: *kind,
                        value: value.clone(),
                    })
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    Some(FileFilter::new_from_gvariant(
        &crate::file_filter::FileFilterVariant {
            name: name.clone(),
            rules,
        },
    ))
}

// g_variant_new_bytestring of a local path: its bytes and a terminating NUL.
fn path_bytestring(file: &FileLocation) -> Option<crate::desktop_bus::BusValue> {
    let mut bytes = path_bytes(file.path()).ok()?;
    bytes.push(0);
    Some(crate::desktop_bus::BusValue::ByteArray(bytes))
}

struct FileChooserNativeInner {
    native: crate::dialog::NativeDialog,
    fallback: FileChooserDialog,
    accept_label: RefCell<Option<String>>,
    cancel_label: RefCell<Option<String>>,
    mode: Cell<FileChooserNativeMode>,
    portal: RefCell<Option<NativePortal>>,
    portal_files: RefCell<Vec<FileLocation>>,
    current_folder: RefCell<Option<FileLocation>>,
    current_file: RefCell<Option<FileLocation>>,
    current_name: RefCell<Option<String>>,
    response_hook: Cell<Option<HandlerId>>,
    preview_hook: Cell<Option<HandlerId>>,
    notify: Signal<FileChooserNativeNotification>,
    preview: Signal<Option<FileLocation>>,
    error: RefCell<Option<FileChooserError>>,
}

impl Drop for FileChooserNativeInner {
    fn drop(&mut self) {
        drop(self.portal.get_mut().take());
        if let Some(handler) = self.response_hook.take() {
            self.fallback.dialog().disconnect(handler);
        }
        if let Some(handler) = self.preview_hook.take() {
            self.fallback.chooser().disconnect(handler);
        }
        let _ = self.native.destroy();
    }
}

struct FileChooserNativeClass(Weak<FileChooserNativeInner>);

impl crate::dialog::NativeDialogClass for FileChooserNativeClass {
    fn show(
        &self,
        _: &crate::dialog::NativeDialog,
    ) -> Result<(), crate::dialog::DialogWindowError> {
        let inner = self
            .0
            .upgrade()
            .ok_or(crate::dialog::DialogWindowError::Stale)?;
        let owner = FileChooserNative(inner);
        let shown = owner
            .portal_show()
            .and_then(|portal| if portal { Ok(()) } else { owner.prepare_show() });
        shown.map_err(|error| {
            let message = error.to_string();
            owner.0.error.replace(Some(error));
            crate::dialog::DialogWindowError::Source(message)
        })
    }

    // GTK portal hide closes the pending Request and leaves the fallback dialog alone.
    fn hide(
        &self,
        native: &crate::dialog::NativeDialog,
    ) -> Result<(), crate::dialog::DialogWindowError> {
        if let Some(inner) = self.0.upgrade() {
            let portal = inner.portal.borrow_mut().take();
            if portal.is_some() {
                drop(portal);
                return Ok(());
            }
        }
        native.window().widget().set_visible(false)?;
        Ok(())
    }
}

// The fallback dialog's buttons; their labels follow accept-label and cancel-label on show.
const NATIVE_BUTTONS: [(&str, ResponseId); 2] = [
    ("_Cancel", ResponseId::CANCEL),
    ("_Open", ResponseId::ACCEPT),
];

/// GtkFileChooserNative: with gtk_should_use_portal the FileChooser portal answers show and its
/// URIs feed the getters; else the dialog fallback shows with the labels copied to its buttons.
#[derive(Clone)]
pub struct FileChooserNative(Rc<FileChooserNativeInner>);

impl FileChooserNative {
    pub fn new(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        action: FileChooserAction,
        accept_label: Option<&str>,
        cancel_label: Option<&str>,
        context: MainContext,
        mime: FilterMimeDatabase,
    ) -> Result<Self, FileChooserError> {
        let fallback =
            FileChooserDialog::new(title, parent, action, context, mime, &NATIVE_BUTTONS)?;
        Self::with_fallback(fallback, accept_label, cancel_label)
    }

    /// As new with no labels, its fallback chooser using explicit desktop services
    /// (FileChooser::with_desktop).
    pub fn with_desktop(
        title: Option<&str>,
        parent: Option<&crate::window::Window>,
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
        desktop: FileChooserDesktopSettings,
    ) -> Result<Self, FileChooserError> {
        let fallback = FileChooserDialog::with_desktop(
            title,
            parent,
            action,
            context,
            mime,
            &NATIVE_BUTTONS,
            desktop,
        )?;
        Self::with_fallback(fallback, None, None)
    }

    fn with_fallback(
        fallback: FileChooserDialog,
        accept_label: Option<&str>,
        cancel_label: Option<&str>,
    ) -> Result<Self, FileChooserError> {
        fallback.dialog().set_default_response(ResponseId::ACCEPT)?;
        let owner = Self(Rc::new_cyclic(|weak| FileChooserNativeInner {
            native: crate::dialog::NativeDialog::with_class(
                fallback.window(),
                Rc::new(FileChooserNativeClass(weak.clone())),
            ),
            fallback,
            accept_label: RefCell::new(accept_label.map(str::to_owned)),
            cancel_label: RefCell::new(cancel_label.map(str::to_owned)),
            mode: Cell::new(FileChooserNativeMode::Fallback),
            portal: RefCell::new(None),
            portal_files: RefCell::new(Vec::new()),
            current_folder: RefCell::new(None),
            current_file: RefCell::new(None),
            current_name: RefCell::new(None),
            response_hook: Cell::new(None),
            preview_hook: Cell::new(None),
            notify: Signal::new(),
            preview: Signal::new(),
            error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&owner.0);
        let hook = owner
            .0
            .fallback
            .dialog()
            .connect_response(move |(_, response)| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.native.get_visible() {
                    if let Err(error) = inner.native.response(*response) {
                        inner.error.replace(Some(error.into()));
                    }
                }
            });
        owner.0.response_hook.set(Some(hook));
        let weak = Rc::downgrade(&owner.0);
        let hook = owner.chooser().connect_update_preview(move |preview| {
            if let Some(inner) = weak.upgrade() {
                if inner.native.get_visible() {
                    inner.preview.emit(preview);
                }
            }
        });
        owner.0.preview_hook.set(Some(hook));
        // GTK hides the fallback on delete-event; the DELETE_EVENT response still reaches callers.
        owner
            .0
            .fallback
            .window()
            .widget()
            .connect_specific_event(crate::widget::WidgetEventKind::Delete, |_| true)?;
        Ok(owner)
    }

    pub fn native_dialog(&self) -> crate::dialog::NativeDialog {
        self.0.native.clone()
    }

    pub fn fallback_dialog(&self) -> FileChooserDialog {
        self.0.fallback.clone()
    }

    pub fn chooser(&self) -> FileChooser {
        self.0.fallback.chooser()
    }

    pub fn get_accept_label(&self) -> Option<String> {
        self.0.accept_label.borrow().clone()
    }

    pub fn get_cancel_label(&self) -> Option<String> {
        self.0.cancel_label.borrow().clone()
    }

    // Labels are not explicit-notify (an equal write notifies); a destroyed native refuses.
    fn set_label(&self, property: FileChooserNativeProperty, value: Option<&str>) {
        if self.0.fallback.window().widget().is_destroyed() {
            return;
        }
        let slot = match property {
            FileChooserNativeProperty::AcceptLabel => &self.0.accept_label,
            FileChooserNativeProperty::CancelLabel => &self.0.cancel_label,
        };
        slot.replace(value.map(str::to_owned));
        self.0
            .notify
            .emit(&FileChooserNativeNotification { property });
    }

    pub fn set_accept_label(&self, value: Option<&str>) {
        self.set_label(FileChooserNativeProperty::AcceptLabel, value);
    }

    pub fn set_cancel_label(&self, value: Option<&str>) {
        self.set_label(FileChooserNativeProperty::CancelLabel, value);
    }

    pub fn property(&self, name: &str) -> Option<Option<String>> {
        match name {
            "accept-label" => Some(self.get_accept_label()),
            "cancel-label" => Some(self.get_cancel_label()),
            _ => None,
        }
    }

    pub fn set_property(&self, name: &str, value: Option<&str>) -> Result<(), FileChooserError> {
        match name {
            "accept-label" => self.set_accept_label(value),
            "cancel-label" => self.set_cancel_label(value),
            _ => return Err(FileChooserError::InvalidValue),
        }
        Ok(())
    }

    pub fn get_mode(&self) -> FileChooserNativeMode {
        self.0.mode.get()
    }

    /// gtk_file_chooser_native_get_files: the portal's files after a portal show, else the
    /// fallback chooser's selection.
    pub fn get_files(&self) -> Result<Vec<FileLocation>, FileChooserError> {
        match self.0.mode.get() {
            FileChooserNativeMode::Portal => Ok(self.0.portal_files.borrow().clone()),
            FileChooserNativeMode::Fallback => self.chooser().get_files(),
        }
    }

    pub fn get_file(&self) -> Result<Option<FileLocation>, FileChooserError> {
        Ok(self.get_files()?.into_iter().next())
    }

    pub fn get_filename(&self) -> Result<Option<PathBuf>, FileChooserError> {
        Ok(self.get_file()?.map(|file| file.path))
    }

    pub fn get_filenames(&self) -> Result<Vec<PathBuf>, FileChooserError> {
        Ok(self
            .get_files()?
            .into_iter()
            .map(|file| file.path)
            .collect())
    }

    pub fn get_uri(&self) -> Result<Option<String>, FileChooserError> {
        Ok(self.get_file()?.map(|file| file.uri))
    }

    pub fn get_uris(&self) -> Result<Vec<String>, FileChooserError> {
        Ok(self.get_files()?.into_iter().map(|file| file.uri).collect())
    }

    /// The native's set_current_folder: forwarded to the fallback chooser and, on success,
    /// remembered as the portal's current_folder (dropping a remembered file).
    pub fn set_current_folder_file(
        &self,
        folder: &FileLocation,
    ) -> Result<TaskId, FileChooserError> {
        let task = self.chooser().set_current_folder_file(folder)?;
        self.0.current_folder.replace(Some(folder.clone()));
        self.0.current_file.replace(None);
        Ok(task)
    }

    pub fn set_current_folder(&self, folder: &Path) -> Result<TaskId, FileChooserError> {
        self.set_current_folder_file(&FileLocation::from_path(folder)?)
    }

    /// The native's select_file: forwarded, then remembered as the portal's current_file.
    pub fn select_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        let task = self.chooser().select_file(file)?;
        self.0.current_file.replace(Some(file.clone()));
        self.0.current_folder.replace(None);
        self.0.current_name.replace(None);
        Ok(task)
    }

    pub fn set_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        self.chooser().unselect_all()?;
        self.select_file(file)
    }

    /// The native's set_current_name: forwarded, then remembered as the portal's current_name.
    pub fn set_current_name(&self, name: &str) -> Result<(), FileChooserError> {
        self.chooser().set_current_name(name)?;
        self.0.current_file.replace(None);
        self.0.current_name.replace(Some(name.to_owned()));
        Ok(())
    }

    /// gtk_file_chooser_native_portal_show: false keeps the fallback; else a worker calls
    /// OpenFile or SaveFile with GTK's options and a modal dialog holds an invisible grab.
    fn portal_show(&self) -> Result<bool, FileChooserError> {
        use crate::desktop_bus::BusValue;
        use crate::uri_launcher::{PortalCall, portal_option, portal_request};
        let chooser = self.chooser();
        let action = chooser.get_action();
        let (method, directory) = match action {
            FileChooserAction::Open => ("OpenFile", false),
            FileChooserAction::Save => ("SaveFile", false),
            FileChooserAction::SelectFolder => ("OpenFile", true),
            FileChooserAction::CreateFolder => return Ok(false),
        };
        if !should_use_portal() || chooser.get_extra_widget().is_some() {
            return Ok(false);
        }
        let native = &self.0.native;
        let parent = native
            .get_transient_for()
            .filter(|parent| parent.widget().is_visible())
            .and_then(|parent| parent.widget().get_window())
            .and_then(|window| crate::uri_launcher::UriParent::x11(&window).ok())
            .map(|parent| parent.as_str().to_owned())
            .unwrap_or_default();
        let title = native.get_title().map(|title| title.to_string());
        let mut options = vec![
            portal_option("multiple", BusValue::Bool(chooser.get_select_multiple())),
            portal_option("directory", BusValue::Bool(directory)),
            portal_option("modal", BusValue::Bool(native.get_modal())),
        ];
        if let Some(label) = self.get_accept_label() {
            options.push(portal_option("accept_label", BusValue::String(label)));
        }
        let filters: Vec<BusValue> = chooser
            .list_filters()
            .iter()
            .filter_map(filter_variant)
            .collect();
        if !filters.is_empty() {
            options.push(portal_option(
                "filters",
                BusValue::Array {
                    element_signature: "(sa(us))".to_owned(),
                    values: filters,
                },
            ));
        }
        if let Some(filter) = chooser.get_filter().as_ref().and_then(filter_variant) {
            options.push(portal_option("current_filter", filter));
        }
        if let Some(name) = self.0.current_name.borrow().clone() {
            options.push(portal_option("current_name", BusValue::String(name)));
        }
        for (key, file) in [
            ("current_folder", self.0.current_folder.borrow().clone()),
            ("current_file", self.0.current_file.borrow().clone()),
        ] {
            if let Some(bytes) = file.as_ref().and_then(path_bytestring) {
                options.push(portal_option(key, bytes));
            }
        }
        let choices: Vec<BusValue> = chooser
            .0
            .choices
            .borrow()
            .iter()
            .map(|choice| {
                let listed = if choice.toggle {
                    Vec::new()
                } else {
                    choice
                        .options
                        .iter()
                        .map(|(id, label)| {
                            BusValue::Struct(vec![
                                BusValue::String(id.clone()),
                                BusValue::String(label.clone()),
                            ])
                        })
                        .collect()
                };
                BusValue::Struct(vec![
                    BusValue::String(choice.id.clone()),
                    BusValue::String(choice.label.clone()),
                    BusValue::Array {
                        element_signature: "(ss)".to_owned(),
                        values: listed,
                    },
                    BusValue::String(
                        choice
                            .selected
                            .map(|index| choice.options[index].0.clone())
                            .unwrap_or_default(),
                    ),
                ])
            })
            .collect();
        if !choices.is_empty() {
            options.push(portal_option(
                "choices",
                BusValue::Array {
                    element_signature: "(ssa(ss)s)".to_owned(),
                    values: choices,
                },
            ));
        }
        let call = PortalCall {
            interface: FILE_CHOOSER_PORTAL,
            method,
            minimum_version: if directory {
                PORTAL_DIRECTORY_VERSION
            } else {
                1
            },
            arguments: vec![
                BusValue::String(parent),
                BusValue::String(title.unwrap_or_default()),
            ],
            options,
            timeout: None,
            await_response: true,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = cancelled.clone();
        let outcome = spawn_worker("hex-file-chooser-portal", move || {
            portal_request(call, &flag)
        })?;
        let grab = if native.get_modal() {
            Some(self.portal_grab()?)
        } else {
            None
        };
        self.0.mode.set(FileChooserNativeMode::Portal);
        self.0.portal.replace(Some(NativePortal {
            cancelled: cancelled.clone(),
            grab,
        }));
        let weak = Rc::downgrade(&self.0);
        chooser.0.context.spawn_local(async move {
            let outcome = outcome.await;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let current = inner
                .portal
                .borrow()
                .as_ref()
                .is_some_and(|portal| Arc::ptr_eq(&portal.cancelled, &cancelled));
            if !current {
                return;
            }
            let native = FileChooserNative(inner);
            if let Err(error) = native.portal_finished(outcome) {
                native.0.error.replace(Some(error));
            }
        });
        Ok(true)
    }

    // GTK's modal portal grab: an invisible widget holding the grab of the parent's group.
    fn portal_grab(
        &self,
    ) -> Result<(crate::window_group::WindowGroup, crate::window::Window), FileChooserError> {
        let owner = self
            .0
            .native
            .get_transient_for()
            .unwrap_or_else(|| self.0.fallback.window());
        let invisible = crate::window::Window::with_type_environment(
            crate::window::WindowType::Popup,
            &owner.environment(),
        )
        .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        let group = owner.get_group();
        group.add_window(&invisible).map_err(component)?;
        group
            .add_grab(&OwnedWidget::new(invisible.clone()))
            .map_err(component)?;
        Ok((group, invisible))
    }

    /// GTK response_cb: 0 accepts, 1 cancels, else DELETE_EVENT, after taking choices, filter
    /// and URIs. An unreachable portal shows the fallback; a failed call responds DELETE_EVENT.
    fn portal_finished(
        &self,
        outcome: crate::uri_launcher::PortalOutcome,
    ) -> Result<(), FileChooserError> {
        use crate::desktop_bus::BusValue;
        use crate::uri_launcher::PortalOutcome;
        let portal = self.0.portal.borrow_mut().take();
        drop(portal);
        let (code, results) = match outcome {
            PortalOutcome::Unavailable(_) => {
                self.0.mode.set(FileChooserNativeMode::Fallback);
                return self.prepare_show();
            }
            PortalOutcome::Failed(_) => {
                if self.0.native.get_visible() {
                    self.0.native.response(ResponseId::DELETE_EVENT)?;
                }
                return Ok(());
            }
            PortalOutcome::Response(code, results) => (code, results),
        };
        let response = match code {
            PORTAL_RESPONSE_SUCCESS => ResponseId::ACCEPT,
            PORTAL_RESPONSE_CANCELLED => ResponseId::CANCEL,
            _ => ResponseId::DELETE_EVENT,
        };
        let chooser = self.chooser();
        let mut files = Vec::new();
        for (key, value) in &results {
            match (key.as_str(), value) {
                ("uris", BusValue::Array { values, .. }) => {
                    files.extend(values.iter().filter_map(|uri| match uri {
                        BusValue::String(uri) => FileLocation::from_uri(uri).ok(),
                        _ => None,
                    }));
                }
                ("choices", BusValue::Array { values, .. }) => {
                    for choice in values {
                        if let BusValue::Struct(fields) = choice {
                            if let [BusValue::String(id), BusValue::String(selected)] =
                                fields.as_slice()
                            {
                                let _ = chooser.set_choice(id, selected);
                            }
                        }
                    }
                }
                ("current_filter", value) => {
                    if let Some(returned) = variant_filter(value) {
                        let name = returned.get_name();
                        let listed = chooser
                            .list_filters()
                            .into_iter()
                            .find(|filter| filter.get_name() == name);
                        let _ = chooser.set_filter(Some(listed.as_ref().unwrap_or(&returned)));
                    }
                }
                _ => {}
            }
        }
        self.0.portal_files.replace(files);
        Ok(self.0.native.response(response)?)
    }

    // Copies the labels onto the fallback's response buttons, then shows it.
    fn prepare_show(&self) -> Result<(), FileChooserError> {
        let window = self.0.fallback.window();
        window.widget().ensure_live()?;
        let accept = self.get_accept_label().unwrap_or_else(|| {
            match self.chooser().get_action() {
                FileChooserAction::Save => "_Save",
                _ => "_Open",
            }
            .to_owned()
        });
        let cancel = self
            .get_cancel_label()
            .unwrap_or_else(|| "_Cancel".to_owned());
        for (response, label) in [(ResponseId::ACCEPT, accept), (ResponseId::CANCEL, cancel)] {
            let object = self
                .0
                .fallback
                .dialog()
                .get_widget_for_response(response)
                .ok_or(FileChooserError::Stale)?;
            let button = object
                .downcast_ref::<Button>()
                .ok_or(FileChooserError::InvalidValue)?;
            button.set_label(label)?;
        }
        // GTK show_dialog copies the native dialog's modality to the fallback window.
        window
            .set_modal(self.0.native.get_modal())
            .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        window.widget().set_visible(true)?;
        Ok(())
    }

    pub fn show(&self) -> Result<(), FileChooserError> {
        Ok(self.0.native.show()?)
    }

    pub fn hide(&self) -> Result<(), FileChooserError> {
        Ok(self.0.native.hide()?)
    }

    pub fn response_async(&self) -> Result<crate::dialog::ResponseFuture, FileChooserError> {
        Ok(self.0.native.response_async()?)
    }

    pub fn destroy(&self) -> Result<(), FileChooserError> {
        Ok(self.0.native.destroy()?)
    }

    pub fn take_error(&self) -> Option<FileChooserError> {
        self.0.error.borrow_mut().take()
    }

    pub fn connect_notify(
        &self,
        callback: impl Fn(&FileChooserNativeNotification) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn connect_update_preview(
        &self,
        callback: impl Fn(&Option<FileLocation>) + 'static,
    ) -> HandlerId {
        self.0.preview.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler) || self.0.preview.disconnect(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FileChooserButtonProperty {
    Dialog,
    Title,
    WidthChars,
}

#[derive(Clone)]
pub enum FileChooserButtonValue {
    Dialog(FileChooserDialog),
    Title(Option<String>),
    WidthChars(i32),
}

#[derive(Clone)]
pub struct FileChooserButtonNotification {
    pub property: FileChooserButtonProperty,
    pub value: FileChooserButtonValue,
}

#[derive(Clone, Debug)]
pub struct FileChooserButtonSelection {
    pub file: Option<FileLocation>,
}

pub trait FileChooserButtonClass {
    fn file_set(&self, _button: &FileChooserButton, _event: &FileChooserButtonSelection) {}
}

struct DefaultFileChooserButtonClass;

impl FileChooserButtonClass for DefaultFileChooserButtonClass {}

struct FileChooserButtonInner {
    root: WidgetBox,
    button: Button,
    image: crate::image::Image,
    label: Label,
    combo: crate::combo_box::ComboBox,
    combo_store: RefCell<Option<crate::column_store::ColumnListStore>>,
    combo_targets: RefCell<Vec<FolderComboTarget>>,
    // GTK keeps the current-folder row for the last selected folder no other row lists.
    current_folder: RefCell<Option<FileLocation>>,
    syncing_combo: Cell<bool>,
    combo_handler: Cell<Option<HandlerId>>,
    popup_shown_handler: Cell<Option<HandlerId>>,
    action_handler: Cell<Option<HandlerId>>,
    dialog: FileChooserDialog,
    class: RefCell<Rc<dyn FileChooserButtonClass>>,
    open: Cell<bool>,
    selected: RefCell<Option<FileLocation>>,
    // A set_file target committed once the dialog's chooser selects it.
    pending: RefCell<Option<FileLocation>>,
    width_chars: Cell<i32>,
    file_set: Signal<FileChooserButtonSelection>,
    notify: Signal<FileChooserButtonNotification>,
    clicked: Cell<Option<HandlerId>>,
    response: Cell<Option<HandlerId>>,
    selection: Cell<Option<HandlerId>>,
    places_handler: Cell<Option<HandlerId>>,
    latest: RefCell<Option<Result<(), FileChooserError>>>,
}

impl Drop for FileChooserButtonInner {
    fn drop(&mut self) {
        if let Some(handler) = self.clicked.take() {
            self.button.disconnect_clicked(handler);
        }
        if let Some(handler) = self.response.take() {
            self.dialog.0.dialog.disconnect(handler);
        }
        if let Some(handler) = self.selection.take() {
            self.dialog.chooser().disconnect(handler);
        }
        if let Some(handler) = self.action_handler.take() {
            self.dialog.chooser().disconnect(handler);
        }
        if let Some(handler) = self.combo_handler.take() {
            self.combo.disconnect_changed(handler);
        }
        if let Some(handler) = self.popup_shown_handler.take() {
            self.combo.disconnect_property_changed(handler);
        }
        if let Some(handler) = self.places_handler.take() {
            self.dialog.chooser().0.places_changed.disconnect(handler);
        }
    }
}

/// A row of the Select Folder combo: a folder to choose, an unmounted volume mounted on
/// selection, a separator, the Other… dialog row or the "(None)" empty-selection row.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FolderComboTarget {
    Folder(FileLocation),
    Volume(crate::places_sidebar::DesktopVolume),
    Separator,
    Empty,
    Other,
}

const COMBO_ICON_COLUMN: usize = 0;
const COMBO_NAME_COLUMN: usize = 1;
const COMBO_SEPARATOR_COLUMN: usize = 2;
const BUTTON_CONTENT_SPACING: i16 = 4;
const OPEN_BUTTON_ICON: &str = "document-open-symbolic";
const HOME_FOLDER_ICON: &str = "user-home";
const DESKTOP_FOLDER_ICON: &str = "user-desktop";
const SYMBOLIC_ICON_SUFFIX: &str = "-symbolic";
const DESKTOP_DISPLAY_NAME: &str = "Desktop";
const DEFAULT_BUTTON_TITLE: &str = "Select a File";

#[derive(Clone)]
pub struct FileChooserButton(Rc<FileChooserButtonInner>);

#[derive(Clone)]
pub struct WeakFileChooserButton(Weak<FileChooserButtonInner>);

impl WeakFileChooserButton {
    pub fn upgrade(&self) -> Option<FileChooserButton> {
        self.0.upgrade().map(FileChooserButton)
    }
}

impl WidgetObject for FileChooserButton {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.show_all_children()
    }
}

impl FileChooserButton {
    /// gtk_file_chooser_button_new: a NULL title becomes "Select a File".
    pub fn new(
        title: Option<&str>,
        action: FileChooserAction,
        context: MainContext,
        mime: FilterMimeDatabase,
    ) -> Result<Self, FileChooserError> {
        if is_saving(action) {
            return Err(FileChooserError::WrongAction);
        }
        let dialog = FileChooserDialog::new(
            Some(title.unwrap_or(DEFAULT_BUTTON_TITLE)),
            None,
            action,
            context,
            mime,
            &[
                ("_Cancel", ResponseId::CANCEL),
                ("_Open", ResponseId::ACCEPT),
            ],
        )?;
        dialog.dialog().set_default_response(ResponseId::ACCEPT)?;
        Self::new_with_dialog(dialog)
    }

    /// gtk_file_chooser_button_new_with_dialog: the supplied dialog keeps its select-multiple
    /// value; one without a title gets the default "Select a File" title.
    pub fn new_with_dialog(dialog: FileChooserDialog) -> Result<Self, FileChooserError> {
        if is_saving(dialog.chooser().get_action()) {
            return Err(FileChooserError::WrongAction);
        }
        if dialog.window().title().is_none() {
            dialog
                .window()
                .set_title(Some(DEFAULT_BUTTON_TITLE))
                .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        }
        let root = WidgetBox::new(BoxOrientation::Horizontal, 0);
        root.widget()
            .set_constructed_type("GtkFileChooserButton", "filechooserbutton");
        // GTK template: the button holds the file icon, the "(None)" label and an open icon.
        let button = Button::new("");
        let content = WidgetBox::new(BoxOrientation::Horizontal, BUTTON_CONTENT_SPACING);
        let image = crate::image::Image::new();
        let label = Label::new(NO_SELECTION_LABEL);
        label.set_ellipsize(crate::text_layout::TextEllipsizeMode::Middle)?;
        label.set_xalign(0.0).map_err(component)?;
        let open_icon = crate::image::Image::new();
        open_icon
            .set_from_icon_name(Some(OPEN_BUTTON_ICON), crate::icon_set::IconSize::BUTTON)
            .map_err(component)?;
        content.pack_start(OwnedWidget::new(image.clone()), false, false, 0)?;
        content.pack_start(OwnedWidget::new(label.clone()), true, true, 0)?;
        content.pack_start(OwnedWidget::new(open_icon.clone()), false, false, 0)?;
        for widget in [
            image.widget(),
            label.widget().clone(),
            open_icon.widget(),
            content.widget(),
        ] {
            widget.set_visible(true)?;
        }
        button.set_child(Some(&OwnedWidget::new(content)))?;
        let combo = Self::folder_combo_box()?;
        root.pack_start(OwnedWidget::new(button.clone()), true, true, 0)?;
        root.pack_start(OwnedWidget::new(combo.clone()), true, true, 0)?;
        // GTK hides the retained dialog on delete-event; the response then hides it as well.
        dialog
            .window()
            .widget()
            .connect_specific_event(crate::widget::WidgetEventKind::Delete, |_| true)?;
        let owner = Self(Rc::new(FileChooserButtonInner {
            root,
            button,
            image,
            label,
            combo,
            combo_store: RefCell::new(None),
            combo_targets: RefCell::new(Vec::new()),
            current_folder: RefCell::new(None),
            syncing_combo: Cell::new(false),
            combo_handler: Cell::new(None),
            popup_shown_handler: Cell::new(None),
            action_handler: Cell::new(None),
            dialog,
            class: RefCell::new(Rc::new(DefaultFileChooserButtonClass)),
            open: Cell::new(false),
            selected: RefCell::new(None),
            pending: RefCell::new(None),
            width_chars: Cell::new(-1),
            file_set: Signal::new(),
            notify: Signal::new(),
            clicked: Cell::new(None),
            response: Cell::new(None),
            selection: Cell::new(None),
            places_handler: Cell::new(None),
            latest: RefCell::new(None),
        }));
        let weak = owner.downgrade();
        let clicked = owner.0.button.connect_clicked(move |_| {
            if let Some(owner) = weak.upgrade() {
                let result = owner.open();
                owner.0.latest.replace(Some(result));
            }
        })?;
        owner.0.clicked.set(Some(clicked));
        let weak = owner.downgrade();
        let response = owner
            .0
            .dialog
            .0
            .dialog
            .connect_response(move |(_, response)| {
                if let Some(owner) = weak.upgrade() {
                    let result = owner.respond(*response);
                    owner.0.latest.replace(Some(result));
                }
            });
        owner.0.response.set(Some(response));
        let weak = owner.downgrade();
        let selection = owner
            .0
            .dialog
            .chooser()
            .connect_selection_changed(move |_| {
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                let pending = owner.0.pending.borrow().clone();
                let Some(pending) = pending.filter(|_| !owner.0.open.get()) else {
                    return;
                };
                if owner.0.dialog.chooser().get_file().ok().flatten() == Some(pending.clone()) {
                    owner.0.pending.replace(None);
                    let result = owner.commit_file(Some(pending), false);
                    owner.0.latest.replace(Some(result));
                }
            });
        owner.0.selection.set(Some(selection));
        let weak = owner.downgrade();
        let combo = owner.0.combo.connect_changed(move |_| {
            let Some(owner) = weak.upgrade().filter(|o| !o.0.syncing_combo.get()) else {
                return;
            };
            let result = owner.combo_changed();
            owner.0.latest.replace(Some(result));
        });
        owner.0.combo_handler.set(Some(combo));
        let weak = owner.downgrade();
        let popup_shown = owner.0.combo.connect_property_changed(move |change| {
            if change.property != crate::combo_box::ComboProperty::PopupShown {
                return;
            }
            if let Some(owner) = weak.upgrade() {
                let result = owner.popup_shown_changed();
                owner.0.latest.replace(Some(result));
            }
        });
        owner.0.popup_shown_handler.set(Some(popup_shown));
        let weak = owner.downgrade();
        let action = owner
            .0
            .dialog
            .chooser()
            .connect_property_notify(move |event| {
                let Some(owner) = weak.upgrade() else {
                    return;
                };
                if event.property == FileChooserProperty::Action {
                    let result = owner.sync_action();
                    owner.0.latest.replace(Some(result));
                }
            });
        owner.0.action_handler.set(Some(action));
        // GTK's bookmarks-changed and volume-monitor handlers rebuild the combo model.
        let weak = owner.downgrade();
        let places = owner.0.dialog.chooser().0.places_changed.connect(move |_| {
            if let Some(owner) = weak.upgrade() {
                let result = owner.rebuild_folder_combo();
                owner.0.latest.replace(Some(result));
            }
        });
        owner.0.places_handler.set(Some(places));
        // GTK's dispose destroys the button's dialog and drops every handler, pending ones of a
        // running file-set emission included.
        let weak = owner.downgrade();
        owner.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                owner.0.file_set.disconnect_all();
                owner.0.notify.disconnect_all();
                owner.0.dialog.window().widget().destroy();
            }
        })?;
        owner.sync_action()?;
        if let Some(file) = owner.0.dialog.chooser().get_file()? {
            owner.commit_file(Some(file), false)?;
        }
        owner.rebuild_folder_combo()?;
        Ok(owner)
    }

    // GTK combo cells: a pixbuf renderer for the row icon and an end-ellipsized name, with
    // separator rows drawn by the row separator function.
    fn folder_combo_box() -> Result<crate::combo_box::ComboBox, FileChooserError> {
        use crate::cell_renderer::{CellRendererPixbuf, CellRendererText, CellValue};
        use crate::column_store::{ColumnModel, ColumnValue};
        let combo = crate::combo_box::ComboBox::new().map_err(component)?;
        let layout = combo.cell_layout();
        let icon = CellRendererPixbuf::new().renderer();
        layout.pack_start(&icon, false).map_err(component)?;
        layout
            .add_attribute(&icon, "icon-name", COMBO_ICON_COLUMN)
            .map_err(component)?;
        let name = CellRendererText::new().renderer();
        name.set_property("ellipsize", CellValue::I32(ELLIPSIZE_END))
            .map_err(component)?;
        layout.pack_start(&name, true).map_err(component)?;
        layout
            .add_attribute(&name, "text", COMBO_NAME_COLUMN)
            .map_err(component)?;
        let separator = |model: &ColumnModel, iter: &crate::column_store::ColumnIter| {
            matches!(
                model.get_value(iter, COMBO_SEPARATOR_COLUMN),
                Ok(ColumnValue::Bool(true))
            )
        };
        combo
            .set_row_separator_func(Some(Rc::new(separator)))
            .map_err(component)?;
        Ok(combo)
    }

    pub fn folder_combo(&self) -> crate::combo_box::ComboBox {
        self.0.combo.clone()
    }

    pub fn folder_combo_targets(&self) -> Vec<FolderComboTarget> {
        self.0.combo_targets.borrow().clone()
    }

    // GTK shows the button for Open and the folder combo box for Select Folder.
    fn sync_action(&self) -> Result<(), FileChooserError> {
        let folders = self.0.dialog.chooser().get_action() == FileChooserAction::SelectFolder;
        self.0.button.widget().set_visible(!folders)?;
        self.0.combo.widget().set_visible(folders)?;
        self.rebuild_folder_combo()
    }

    // GIO's icon for a local folder: the home and desktop icons, an XDG folder icon or folder.
    fn folder_icon(places: &DesktopPlaces, path: &Path) -> String {
        if places.home.as_deref() == Some(path) {
            return HOME_FOLDER_ICON.to_owned();
        }
        let special = places
            .user_directories
            .iter()
            .find(|(_, candidate)| candidate == path)
            .map(|(kind, _)| kind.icon_name());
        match special {
            Some(icon) => icon
                .strip_suffix(SYMBOLIC_ICON_SUFFIX)
                .unwrap_or(icon)
                .to_owned(),
            None => FOLDER_ICON.to_owned(),
        }
    }

    /// GTK combo order (filter_model_visible_func): Home, Desktop, volumes, shortcuts, bookmarks,
    /// current folder, "Other…", then "(None)" while unselected with the popup hidden.
    pub fn rebuild_folder_combo(&self) -> Result<(), FileChooserError> {
        use crate::column_store::{ColumnListStore, ColumnType, ColumnValue};
        let chooser = self.0.dialog.chooser();
        let (desktop, shortcuts) = {
            let state = chooser.0.state.borrow();
            (state.desktop.clone(), state.shortcuts.clone())
        };
        let places = &desktop.places;
        let is_folder = |folder: &FileLocation| {
            std::fs::metadata(folder.path()).is_ok_and(|metadata| metadata.is_dir())
        };
        let mut rows: Vec<(Option<String>, String, FolderComboTarget)> = Vec::new();
        let folder_row = |rows: &mut Vec<_>, icon: String, name: String, folder: FileLocation| {
            rows.push((Some(icon), name, FolderComboTarget::Folder(folder)));
        };
        let home = desktop.home();
        if let Some(home) = home.clone().filter(|home| is_folder(home)) {
            let icon = Self::folder_icon(places, home.path());
            folder_row(&mut rows, icon, file_label(&home), home);
        }
        if let Some(folder) = desktop
            .desktop()
            .filter(|folder| Some(folder) != home.as_ref() && is_folder(folder))
        {
            let name = DESKTOP_DISPLAY_NAME.to_owned();
            folder_row(&mut rows, DESKTOP_FOLDER_ICON.to_owned(), name, folder);
        }
        for mount in &places.mounts {
            if let Ok(folder) = FileLocation::from_path(&mount.path) {
                let icon = mount
                    .icon_name
                    .strip_suffix(SYMBOLIC_ICON_SUFFIX)
                    .unwrap_or(mount.icon_name);
                folder_row(&mut rows, icon.to_owned(), mount.name.clone(), folder);
            }
        }
        for volume in &places.volumes {
            let icon = volume
                .icon_name
                .strip_suffix(SYMBOLIC_ICON_SUFFIX)
                .unwrap_or(&volume.icon_name);
            let target = FolderComboTarget::Volume(volume.clone());
            rows.push((Some(icon.to_owned()), volume.name.clone(), target));
        }
        let label_for = |folder: &FileLocation| {
            PlaceLocation::from_uri(folder.uri())
                .ok()
                .and_then(|location| places.bookmark_label(&location).map(str::to_owned))
                .unwrap_or_else(|| file_label(folder))
        };
        for folder in shortcuts.iter().filter(|folder| is_folder(folder)) {
            let icon = Self::folder_icon(places, folder.path());
            folder_row(&mut rows, icon, label_for(folder), folder.clone());
        }
        let bookmarks = desktop.bookmarks();
        if !places.bookmarks.is_empty() {
            rows.push((None, String::new(), FolderComboTarget::Separator));
        }
        for (folder, label) in bookmarks
            .into_iter()
            .filter(|(folder, _)| is_folder(folder))
        {
            let icon = Self::folder_icon(places, folder.path());
            let name = label.unwrap_or_else(|| file_label(&folder));
            folder_row(&mut rows, icon, name, folder);
        }
        let selected = self.get_file();
        let listed = |rows: &[(Option<String>, String, FolderComboTarget)]| {
            selected.as_ref().and_then(|folder| {
                let target = FolderComboTarget::Folder(folder.clone());
                rows.iter().position(|(_, _, row)| *row == target)
            })
        };
        let mut active = listed(&rows);
        if active.is_none() {
            if let Some(folder) = &selected {
                self.0.current_folder.replace(Some(folder.clone()));
            }
        }
        let current = self.0.current_folder.borrow().clone();
        if let Some(folder) = current {
            rows.push((None, String::new(), FolderComboTarget::Separator));
            let icon = Self::folder_icon(places, folder.path());
            folder_row(&mut rows, icon, label_for(&folder), folder);
            if active.is_none() && selected.is_some() {
                active = Some(rows.len() - 1);
            }
        }
        rows.push((None, String::new(), FolderComboTarget::Separator));
        rows.push((
            None,
            OTHER_FOLDER_LABEL.to_owned(),
            FolderComboTarget::Other,
        ));
        if selected.is_none() && !self.0.combo.get_popup_shown() {
            rows.push((
                None,
                NO_SELECTION_LABEL.to_owned(),
                FolderComboTarget::Empty,
            ));
            active = Some(rows.len() - 1);
        }
        let store =
            ColumnListStore::new(&[ColumnType::String, ColumnType::String, ColumnType::Bool])
                .map_err(component)?;
        for (icon, name, target) in &rows {
            let values = [
                (COMBO_ICON_COLUMN, ColumnValue::String(icon.clone())),
                (COMBO_NAME_COLUMN, ColumnValue::String(Some(name.clone()))),
                (
                    COMBO_SEPARATOR_COLUMN,
                    ColumnValue::Bool(*target == FolderComboTarget::Separator),
                ),
            ];
            store
                .insert_with_values(APPEND_ROW, &values)
                .map_err(component)?;
        }
        let combo = &self.0.combo;
        self.0.syncing_combo.set(true);
        let result = combo
            .set_model(Some(store.model().clone()))
            .and_then(|()| combo.set_active(active));
        self.0.syncing_combo.set(false);
        self.0.combo_store.replace(Some(store));
        self.0
            .combo_targets
            .replace(rows.into_iter().map(|(_, _, target)| target).collect());
        result.map_err(component)
    }

    // GTK combo_box_notify_popup_shown_cb: the shown popup drops "(None)"; hiding restores it.
    fn popup_shown_changed(&self) -> Result<(), FileChooserError> {
        if !self.0.combo.get_popup_shown() {
            return self.rebuild_folder_combo();
        }
        let index = {
            let targets = self.0.combo_targets.borrow();
            match targets.last() {
                Some(FolderComboTarget::Empty) => targets.len() - 1,
                _ => return Ok(()),
            }
        };
        let Some(store) = self.0.combo_store.borrow().clone() else {
            return Ok(());
        };
        let mut iter = crate::column_store::ColumnIter::invalid();
        if !store
            .model()
            .iter_nth_child(&mut iter, None, index)
            .map_err(component)?
        {
            return Ok(());
        }
        self.0.syncing_combo.set(true);
        let removed = store.remove(&mut iter);
        self.0.syncing_combo.set(false);
        removed.map_err(component)?;
        self.0.combo_targets.borrow_mut().pop();
        Ok(())
    }

    // GTK combo_box_changed_cb: a folder row becomes the dialog's folder and the selection,
    // emitting file-set; Other… restores the active row and opens the dialog.
    fn combo_changed(&self) -> Result<(), FileChooserError> {
        let target = self
            .0
            .combo
            .get_active()
            .map_err(component)?
            .and_then(|index| self.0.combo_targets.borrow().get(index).cloned());
        match target {
            Some(FolderComboTarget::Folder(folder)) => {
                let chooser = self.0.dialog.chooser();
                chooser.unselect_all()?;
                chooser.set_current_folder_file(&folder)?;
                self.commit_file(Some(folder), true)?;
                self.rebuild_folder_combo()
            }
            // GTK mounts an unmounted volume, then selects its root like a folder row.
            Some(FolderComboTarget::Volume(volume)) => {
                self.rebuild_folder_combo()?;
                let weak = self.downgrade();
                self.0
                    .dialog
                    .chooser()
                    .mount_volume(volume, move |chooser, root| {
                        let Some(owner) = weak.upgrade() else {
                            return Ok(());
                        };
                        chooser.unselect_all()?;
                        chooser.set_current_folder_file(&root)?;
                        owner.commit_file(Some(root), true)?;
                        owner.rebuild_folder_combo()
                    })
            }
            Some(FolderComboTarget::Other) => {
                self.rebuild_folder_combo()?;
                self.open()
            }
            Some(FolderComboTarget::Empty | FolderComboTarget::Separator) | None => Ok(()),
        }
    }

    // GTK update_label_and_image: the selected file's display name and its GIO icon.
    fn file_icon(&self, file: &FileLocation) -> String {
        let chooser = self.0.dialog.chooser();
        let mime = chooser.0.mime.borrow().clone();
        let listed = chooser
            .0
            .state
            .borrow()
            .files
            .iter()
            .find(|candidate| candidate.location == *file)
            .map(|candidate| file_icon_name(candidate, &mime));
        listed.unwrap_or_else(|| {
            if std::fs::metadata(file.path()).is_ok_and(|metadata| metadata.is_dir()) {
                let places = chooser.0.state.borrow().desktop.places.clone();
                return Self::folder_icon(&places, file.path());
            }
            let name = file.path().file_name().map(|name| name.to_string_lossy());
            let content_type = name
                .and_then(|name| mime.types_for_file_name(&name).into_iter().next())
                .unwrap_or_else(|| UNKNOWN_CONTENT_TYPE.to_owned());
            mime.icon_names(&content_type)
                .into_iter()
                .next()
                .unwrap_or_default()
        })
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn dialog(&self) -> FileChooserDialog {
        self.0.dialog.clone()
    }

    pub fn downgrade(&self) -> WeakFileChooserButton {
        WeakFileChooserButton(Rc::downgrade(&self.0))
    }

    fn notify(&self, property: FileChooserButtonProperty, value: FileChooserButtonValue) {
        self.0
            .notify
            .emit(&FileChooserButtonNotification { property, value });
    }

    pub fn get_title(&self) -> Option<String> {
        self.0
            .dialog
            .window()
            .title()
            .map(|title| title.to_string())
    }

    pub fn set_title(&self, title: &str) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        self.0
            .dialog
            .window()
            .set_title(Some(title))
            .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
        let value = FileChooserButtonValue::Title(Some(title.to_owned()));
        self.notify(FileChooserButtonProperty::Title, value);
        Ok(())
    }

    pub fn get_width_chars(&self) -> i32 {
        self.0.width_chars.get()
    }

    /// GTK stores any width (a negative one sizes as unset) and notifies every write.
    pub fn set_width_chars(&self, width: i32) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        self.0.width_chars.set(width);
        self.0.label.set_width_chars(width.max(-1))?;
        self.widget().queue_resize()?;
        let value = FileChooserButtonValue::WidthChars(width);
        self.notify(FileChooserButtonProperty::WidthChars, value);
        Ok(())
    }

    pub fn get_focus_on_click(&self) -> bool {
        self.0.button.widget().focus_on_click()
    }

    pub fn set_focus_on_click(&self, focus: bool) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        if self.get_focus_on_click() == focus {
            return Ok(());
        }
        self.0.button.set_focus_on_click(focus)?;
        self.widget().notify_property("focus-on-click");
        Ok(())
    }

    pub fn get_file(&self) -> Option<FileLocation> {
        self.0.selected.borrow().clone()
    }

    /// Select file in the dialog; the button shows it once the chooser has selected it.
    pub fn set_file(&self, file: &FileLocation) -> Result<Option<TaskId>, FileChooserError> {
        self.widget().ensure_live()?;
        if self.0.open.get() {
            return Err(FileChooserError::Busy);
        }
        self.0.pending.replace(Some(file.clone()));
        let chooser = self.0.dialog.chooser();
        let result = chooser.set_file(file);
        let selected = result.is_ok() && chooser.get_file()?.as_ref() == Some(file);
        if result.is_err() || selected {
            self.0.pending.replace(None);
        }
        if selected {
            self.commit_file(Some(file.clone()), false)?;
        }
        result
    }

    pub fn open(&self) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        if self.0.pending.borrow().is_some() {
            return Err(FileChooserError::Busy);
        }
        if !self.0.open.replace(true) {
            let chooser = self.0.dialog.chooser();
            chooser.unselect_all()?;
            if let Some(file) = self.get_file() {
                chooser.select_file(&file)?;
            }
        }
        // GTK open_dialog: a Window toplevel becomes the parent and lends its modality.
        let window = self.0.dialog.window();
        if let Some(parent) = self.widget().containing_window()? {
            window
                .set_transient_for(Some(&parent))
                .map_err(|error| FileChooserError::Window(format!("{error:?}")))?;
            window
                .inherit_modality(&parent)
                .map_err(|error| FileChooserError::Window(error.to_string()))?;
        }
        window.widget().show()?;
        Ok(())
    }

    // Accepting commits the chooser's file and emits file-set; the dialog then hides unless a
    // file-set handler reopened it.
    fn respond(&self, response: ResponseId) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        if !self.0.open.get() {
            return Ok(());
        }
        let file = if ACCEPT_RESPONSES.contains(&response) {
            let file = self.0.dialog.chooser().get_file()?;
            Some(file.ok_or(FileChooserError::UnknownFile)?)
        } else {
            None
        };
        self.0.open.set(false);
        // GTK's dialog response handler emits file-set on every accept, the same file included.
        let committed = match file {
            Some(file) if self.0.selected.borrow().as_ref() == Some(&file) => {
                self.emit_file_set(Some(file));
                Ok(())
            }
            Some(file) => self.commit_file(Some(file), true),
            None => Ok(()),
        };
        if !self.0.open.get() {
            self.0.dialog.window().widget().hide()?;
        }
        committed
    }

    fn commit_file(&self, file: Option<FileLocation>, user: bool) -> Result<(), FileChooserError> {
        self.widget().ensure_live()?;
        if *self.0.selected.borrow() == file {
            return Ok(());
        }
        self.0.selected.replace(file.clone());
        let caption = file
            .as_ref()
            .map(|file| {
                file.path().file_name().map_or_else(
                    || file.path().display().to_string(),
                    |name| name.to_string_lossy().into_owned(),
                )
            })
            .unwrap_or_else(|| NO_SELECTION_LABEL.to_owned());
        self.0.label.set_label(caption)?;
        let icon = file.as_ref().map(|file| self.file_icon(file));
        self.0
            .image
            .set_from_icon_name(icon.as_deref(), crate::icon_set::IconSize::MENU)
            .map_err(component)?;
        self.rebuild_folder_combo()?;
        if user {
            self.emit_file_set(file);
        }
        Ok(())
    }

    fn emit_file_set(&self, file: Option<FileLocation>) {
        let event = FileChooserButtonSelection { file };
        let class = self.0.class.borrow().clone();
        class.file_set(self, &event);
        self.0.file_set.emit(&event);
    }

    pub fn set_class(&self, class: Rc<dyn FileChooserButtonClass>) {
        self.0.class.replace(class);
    }

    pub fn set_property(&self, value: FileChooserButtonValue) -> Result<(), FileChooserError> {
        match value {
            FileChooserButtonValue::Dialog(_) => Err(FileChooserError::ConstructOnly),
            FileChooserButtonValue::Title(Some(title)) => self.set_title(&title),
            FileChooserButtonValue::Title(None) => Err(FileChooserError::InvalidValue),
            FileChooserButtonValue::WidthChars(width) => self.set_width_chars(width),
        }
    }

    pub fn property(
        &self,
        property: FileChooserButtonProperty,
    ) -> Result<FileChooserButtonValue, FileChooserError> {
        self.widget().ensure_live()?;
        match property {
            FileChooserButtonProperty::Dialog => Err(FileChooserError::ConstructOnly),
            FileChooserButtonProperty::Title => Ok(FileChooserButtonValue::Title(self.get_title())),
            FileChooserButtonProperty::WidthChars => {
                Ok(FileChooserButtonValue::WidthChars(self.get_width_chars()))
            }
        }
    }

    pub fn connect_file_set(
        &self,
        callback: impl Fn(&FileChooserButtonSelection) + 'static,
    ) -> HandlerId {
        self.0.file_set.connect(callback)
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&FileChooserButtonNotification) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.file_set.disconnect(handler) || self.0.notify.disconnect(handler)
    }

    pub fn take_latest_result(&self) -> Option<Result<(), FileChooserError>> {
        self.0.latest.borrow_mut().take()
    }
}

// A missing folder retries its parents and targets the original (GTK update_current_folder);
// folders sort first by name and path, and broken links keep their own metadata.
fn read_listing(
    owner: OwnerId,
    request: u64,
    mut folder: FileLocation,
    provider: Option<&dyn FileChooserMetadataProvider>,
    mime: &FilterMimeDatabase,
    open_file: bool,
) -> Result<FileChooserDirectoryListing, FileChooserError> {
    let io_error = |path: &Path| {
        let path = path.to_path_buf();
        move |source| FileChooserError::Io { path, source }
    };
    let mut failure: Option<(PathBuf, io::Error)> = None;
    let mut missing = None;
    let info = loop {
        match std::fs::metadata(&folder.path) {
            Ok(info) => break info,
            Err(source) => {
                let failed = folder.clone();
                let Some(parent) = failed.path.parent() else {
                    let (path, source) = failure.unwrap_or((failed.path, source));
                    return Err(FileChooserError::Io { path, source });
                };
                folder = FileLocation::from_path(parent)?;
                missing.get_or_insert_with(|| failed.clone());
                failure.get_or_insert((failed.path, source));
            }
        }
    };
    // Ctrl+L accepts a file as well as a directory. Read its parent on
    // this worker so activation uses the same checks as a double-click.
    let activate = if info.is_dir() {
        None
    } else if open_file && info.is_file() && missing.is_none() {
        let parent = folder.path.parent().ok_or(FileChooserError::WrongAction)?;
        let parent = FileLocation::from_path(parent)?;
        Some(std::mem::replace(&mut folder, parent))
    } else {
        return Err(FileChooserError::WrongAction);
    };
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&folder.path).map_err(io_error(&folder.path))? {
        let entry = entry.map_err(io_error(&folder.path))?;
        let display_name = entry.file_name().to_string_lossy().into_owned();
        files.push(observe_entry(&entry.path(), display_name, provider, mime)?);
    }
    files.sort_by(|a, b| {
        b.directory
            .cmp(&a.directory)
            .then_with(|| a.display_name.cmp(&b.display_name))
            .then_with(|| a.location.path.cmp(&b.location.path))
    });
    Ok(FileChooserDirectoryListing {
        owner,
        request,
        folder,
        files,
        missing,
        activate,
    })
}

// URI paths are byte strings; file names keep native bytes while resources require UTF8 after
// unescaping. Plus stays literal, and NUL can never become a file/resource name.
pub(crate) fn encode_uri_path(bytes: &[u8]) -> Result<String, FileChooserError> {
    if bytes.contains(&0) {
        return Err(FileChooserError::InteriorNul);
    }
    let mut encoded = String::with_capacity(bytes.len() * URI_ESCAPE_BYTES);
    for &byte in bytes {
        if byte.is_ascii_alphanumeric() || b"/-._~:".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push(char::from(
                URI_HEX[usize::from(byte >> URI_HEX_NIBBLE_BITS)],
            ));
            encoded.push(char::from(URI_HEX[usize::from(byte & URI_HEX_NIBBLE_MASK)]));
        }
    }
    Ok(encoded)
}

pub(crate) fn decode_uri_path(encoded: &str) -> Result<Vec<u8>, FileChooserError> {
    let raw = encoded.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut index = 0;
    while index < raw.len() {
        let byte = if raw[index] == b'%' {
            let digit = |offset: usize| raw.get(index + offset).and_then(|byte| hex(*byte));
            let (Some(high), Some(low)) = (digit(1), digit(2)) else {
                return Err(FileChooserError::InvalidUri);
            };
            index += URI_ESCAPE_BYTES;
            (high << URI_HEX_NIBBLE_BITS) | low
        } else {
            index += 1;
            raw[index - 1]
        };
        if byte == 0 {
            return Err(FileChooserError::InteriorNul);
        }
        bytes.push(byte);
    }
    Ok(bytes)
}

fn hex(byte: u8) -> Option<u8> {
    char::from(byte).to_digit(16).map(|digit| digit as u8)
}

#[cfg(windows)]
fn normalize_path(_path: &Path) -> Result<PathBuf, FileChooserError> {
    Err(FileChooserError::UnsupportedEncoding)
}

// Drops "." components only; ".." stays so the kernel resolves it across symlinks.
#[cfg(not(windows))]
fn normalize_path(path: &Path) -> Result<PathBuf, FileChooserError> {
    Ok(path
        .components()
        .filter(|component| *component != Component::CurDir)
        .collect())
}

#[cfg(unix)]
fn path_bytes(path: &Path) -> Result<Vec<u8>, FileChooserError> {
    use std::os::unix::ffi::OsStrExt;
    Ok(path.as_os_str().as_bytes().to_vec())
}

#[cfg(not(unix))]
fn path_bytes(path: &Path) -> Result<Vec<u8>, FileChooserError> {
    Ok(path
        .to_str()
        .ok_or(FileChooserError::UnsupportedEncoding)?
        .as_bytes()
        .to_vec())
}

#[cfg(unix)]
fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf, FileChooserError> {
    use std::os::unix::ffi::OsStringExt;
    Ok(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(not(unix))]
fn path_from_bytes(bytes: Vec<u8>) -> Result<PathBuf, FileChooserError> {
    Ok(PathBuf::from(
        String::from_utf8(bytes).map_err(|_| FileChooserError::UnsupportedEncoding)?,
    ))
}

#[cfg(test)]
mod navigation_tests {
    use super::*;

    #[test]
    fn back_then_reload_preserves_forward_and_a_new_visit_branches() {
        let mut history = FolderHistory::default();
        let [root, a, b] =
            ["/", "/a", "/b"].map(|path| FileLocation::from_path(Path::new(path)).unwrap());
        history.visit(&root);
        history.visit(&a);
        history.requested = Some(0);
        history.visit(&root);
        history.visit(&root);
        assert_eq!(history.current, 0);
        assert_eq!(history.folders[1], a);
        history.visit(&b);
        assert_eq!(history.folders, [root, b]);
        assert_eq!(history.current, 1);
    }
}
