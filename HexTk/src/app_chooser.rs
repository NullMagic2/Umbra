//! Module: hex_toolkit.app_chooser
//! Purpose: Own application records, categorized chooser controls and selection dialogs.
//! Created: 2026-10-27
//! Architecture: AppCatalog (GIO's desktop-file registry by default, or explicit) feeds actual
//! Box, Button, Label and Dialog bodies.
//! Rows show each application's GIcon and localized name. The dialog resolves a file's content
//! type from shared-mime-info globs and magic before building; launching is external.
//! Provenance: GTK3.24.52 gtkappchooserwidget.c, gtkappchooserbutton.c and gtkappchooserdialog.c,
//! GTK contributors, LGPL-2.0-or-later; independently written Rust behavior.

use crate::alignment::{Alignment, AlignmentError};
use crate::box_layout::BoxOrientation;
use crate::dialog::{DialogWindow, ResponseId};
use crate::entry::Entry;
use crate::file_chooser::FileLocation;
use crate::file_filter::{FilterMimeSearchPath, FilterMimeSnapshot};
use crate::icon_set::IconSize;
use crate::icon_theme::IconTheme;
use crate::image::{Image, ImageError, ImageGicon, ImageIconProvider, ImagePixels};
use crate::menu::Menu;
use crate::separator::Separator;
use crate::signal::{HandlerId, Signal};
use crate::uri_launcher::{DesktopAppRegistry, DesktopDirectories, query_file_content_type};
use crate::widget::{Button, Label, WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{Window, WindowError};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;
use std::sync::Arc;

const CHOOSER_SPACING: i16 = 6;
const OTHER_APPLICATION_LABEL: &str = "Other application…";
// GLib prints a missing content type description as this text.
const MISSING_DESCRIPTION: &str = "(null)";
const APP_DIALOG_TITLE: &str = "Select Application";
const APP_DIALOG_CANCEL_LABEL: &str = "_Cancel";
const APP_DIALOG_SELECT_LABEL: &str = "_Select";
const SHOW_MORE_LABEL: &str = "View All Applications";
const UNKNOWN_CONTENT_TYPE: &str = "application/octet-stream";
const MIME_DIRECTORY: &str = "mime";
// GTK rows use these icon sizes; an application without an icon shows the executable icon.
const CHOOSER_ROW_ICON_SIZE: IconSize = IconSize::DIALOG;
const BUTTON_ROW_ICON_SIZE: IconSize = IconSize::MENU;
const DEFAULT_APPLICATION_ICON: &str = "application-x-executable";
// GDesktopAppInfo drops these suffixes from a themed Icon value.
const ICON_FILE_SUFFIXES: [&str; 3] = [".png", ".xpm", ".svg"];

#[derive(Debug)]
pub enum AppChooserError {
    Widget(WidgetError),
    Box(WidgetBoxError),
    Alignment(AlignmentError),
    Window(WindowError),
    InvalidText,
    InvalidProperty,
    DuplicateApplication,
    UnknownApplication,
    UnknownCustomItem,
    DuplicateCustomItem,
    Image(ImageError),
    ConstructOnly,
    /// The dialog, its content-type query or a composed widget refused an operation.
    Dialog(String),
}

impl std::fmt::Display for AppChooserError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "application chooser: {self:?}")
    }
}

impl std::error::Error for AppChooserError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Image(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for AppChooserError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<WidgetBoxError> for AppChooserError {
    fn from(value: WidgetBoxError) -> Self {
        Self::Box(value)
    }
}

impl From<AlignmentError> for AppChooserError {
    fn from(value: AlignmentError) -> Self {
        Self::Alignment(value)
    }
}

impl From<WindowError> for AppChooserError {
    fn from(value: WindowError) -> Self {
        Self::Window(value)
    }
}

/// Application ids, names, executables and content types must be nonempty.
fn required(value: &str) -> Result<(), AppChooserError> {
    if value.is_empty() {
        Err(AppChooserError::InvalidText)
    } else {
        Ok(())
    }
}

fn validate_app(app: &AppInfo) -> Result<(), AppChooserError> {
    required(&app.id)?;
    required(&app.display_name)?;
    app.executable.as_deref().map_or(Ok(()), required)
}

/// icon is the desktop entry's Icon value: an absolute file or a themed icon name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppInfo {
    pub id: String,
    pub display_name: String,
    pub executable: Option<String>,
    pub icon: Option<String>,
    pub should_show: bool,
}

impl AppInfo {
    pub fn new(
        id: &str,
        display_name: &str,
        executable: Option<&str>,
    ) -> Result<Self, AppChooserError> {
        let app = Self {
            id: id.into(),
            display_name: display_name.into(),
            executable: executable.map(str::to_owned),
            icon: None,
            should_show: true,
        };
        validate_app(&app)?;
        Ok(app)
    }

    pub fn with_icon(mut self, icon: Option<&str>) -> Self {
        self.icon = icon.map(str::to_owned);
        self
    }

    /// g_app_info_get_icon as GTK rows use it: an absolute Icon is a file icon, another value a
    /// themed icon without an image suffix, and no Icon the application-x-executable icon.
    pub fn gicon(&self) -> Arc<ImageGicon> {
        let themed = |name: &str| ImageGicon::Themed(Arc::from(vec![Arc::<str>::from(name)]));
        let icon = match self.icon.as_deref().filter(|icon| !icon.is_empty()) {
            Some(path) if std::path::Path::new(path).is_absolute() => {
                ImageGicon::File(std::path::PathBuf::from(path))
            }
            Some(name) => themed(
                ICON_FILE_SUFFIXES
                    .iter()
                    .find_map(|suffix| name.strip_suffix(suffix))
                    .unwrap_or(name),
            ),
            None => themed(DEFAULT_APPLICATION_ICON),
        };
        Arc::new(icon)
    }
}

/// A row Button showing the application's icon at size and its name; an icon that cannot be
/// set falls back to the executable icon.
fn application_button(
    app: &AppInfo,
    size: IconSize,
    provider: Option<Rc<dyn ImageIconProvider>>,
) -> Result<Button, AppChooserError> {
    let button = Button::new(&app.display_name);
    let fallback = AppInfo {
        icon: None,
        ..app.clone()
    };
    let image = Image::new_from_gicon(Some(app.gicon()), size, provider.clone())
        .or_else(|_| Image::new_from_gicon(Some(fallback.gicon()), size, provider))
        .ok();
    if let Some(image) = image {
        image.widget().set_visible(true)?;
        button.set_always_show_image(true)?;
        button.set_image(Some(&image))?;
    }
    Ok(button)
}

#[derive(Clone, Debug)]
pub struct AppLaunchRequest {
    pub application: AppInfo,
    pub files: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AppLaunchReceipt {
    pub request_id: String,
}

type LaunchCallback = dyn Fn(&AppLaunchRequest) -> Result<AppLaunchReceipt, String>;

#[derive(Clone)]
pub struct AppLauncher(Rc<LaunchCallback>);

impl AppLauncher {
    pub fn new(
        callback: impl Fn(&AppLaunchRequest) -> Result<AppLaunchReceipt, String> + 'static,
    ) -> Self {
        Self(Rc::new(callback))
    }

    pub fn launch(
        &self,
        application: &AppInfo,
        files: &[String],
    ) -> Result<AppLaunchReceipt, String> {
        (self.0)(&AppLaunchRequest {
            application: application.clone(),
            files: files.to_vec(),
        })
    }
}

/// Applications linked to one content type plus its human-readable description.
#[derive(Clone, Debug, Default)]
pub struct AppAssociations {
    pub description: Option<String>,
    pub default: Option<String>,
    pub recommended: Vec<String>,
    pub fallback: Vec<String>,
}

/// Applications and MIME associations. Default is GIO's registry (XDG desktop files and
/// mimeapps.list, read lazily per content type); replace makes an explicit catalog.
#[derive(Clone)]
pub struct AppCatalog(Rc<RefCell<CatalogState>>);

// opens_nothing: discovered ids whose Exec takes no file or URI; GTK skips them for a type.
struct CatalogState {
    apps: BTreeMap<String, AppInfo>,
    associations: BTreeMap<String, AppAssociations>,
    opens_nothing: BTreeSet<String>,
    source: CatalogSource,
}

enum CatalogSource {
    Explicit,
    DesktopFiles {
        directories: DesktopDirectories,
        registry: Option<Rc<DesktopAppRegistry>>,
        mime: Option<Option<FilterMimeSnapshot>>,
    },
}

impl Default for AppCatalog {
    fn default() -> Self {
        Self::from_desktop_files(DesktopDirectories::from_environment())
    }
}

impl AppCatalog {
    pub fn from_desktop_files(directories: DesktopDirectories) -> Self {
        Self(Rc::new(RefCell::new(CatalogState {
            apps: BTreeMap::new(),
            associations: BTreeMap::new(),
            opens_nothing: BTreeSet::new(),
            source: CatalogSource::DesktopFiles {
                directories,
                registry: None,
                mime: None,
            },
        })))
    }

    pub fn empty() -> Self {
        Self(Rc::new(RefCell::new(CatalogState {
            apps: BTreeMap::new(),
            associations: BTreeMap::new(),
            opens_nothing: BTreeSet::new(),
            source: CatalogSource::Explicit,
        })))
    }

    pub fn replace(
        &self,
        applications: Vec<AppInfo>,
        associations: BTreeMap<String, AppAssociations>,
    ) -> Result<(), AppChooserError> {
        let mut apps = BTreeMap::new();
        for app in applications {
            validate_app(&app)?;
            if apps.insert(app.id.clone(), app).is_some() {
                return Err(AppChooserError::DuplicateApplication);
            }
        }
        for (mime, links) in &associations {
            required(mime)?;
            for id in links
                .default
                .iter()
                .chain(&links.recommended)
                .chain(&links.fallback)
            {
                if !apps.contains_key(id) {
                    return Err(AppChooserError::UnknownApplication);
                }
            }
        }
        self.0.replace(CatalogState {
            apps,
            associations,
            opens_nothing: BTreeSet::new(),
            source: CatalogSource::Explicit,
        });
        Ok(())
    }

    pub fn applications(&self) -> Vec<AppInfo> {
        self.load(None);
        self.0.borrow().apps.values().cloned().collect()
    }

    // The XDG directories a dialog sniffs file types with; an explicit catalog uses the process
    // environment, as GIO does.
    fn directories(&self) -> DesktopDirectories {
        match &self.0.borrow().source {
            CatalogSource::DesktopFiles { directories, .. } => directories.clone(),
            CatalogSource::Explicit => DesktopDirectories::from_environment(),
        }
    }

    /// The associations of one content type; a desktop-file catalog computes them on demand.
    pub fn associations(&self, content_type: &str) -> Option<AppAssociations> {
        self.load(Some(content_type));
        self.0.borrow().associations.get(content_type).cloned()
    }

    // A desktop-file catalog builds its registry and application list once, then GTK's
    // per-type queries: default, recommended, fallback and the shared-mime-info description.
    fn load(&self, content_type: Option<&str>) {
        let mut state = self.0.borrow_mut();
        let state = &mut *state;
        let CatalogSource::DesktopFiles {
            directories,
            registry,
            mime,
        } = &mut state.source
        else {
            return;
        };
        let registry = match registry {
            Some(registry) => registry.clone(),
            None => {
                let built = Rc::new(DesktopAppRegistry::new(directories));
                let applications = built.applications();
                state.opens_nothing = applications
                    .iter()
                    .filter(|app| !app.opens_files)
                    .map(|app| app.id.clone())
                    .collect();
                state.apps = applications
                    .into_iter()
                    .filter_map(|app| {
                        let info = AppInfo {
                            id: app.id,
                            display_name: app.name,
                            executable: app.executable.filter(|binary| !binary.is_empty()),
                            icon: app.icon,
                            should_show: app.should_show,
                        };
                        validate_app(&info).ok()?;
                        Some((info.id.clone(), info))
                    })
                    .collect();
                state.associations.clear();
                registry.replace(built.clone());
                built
            }
        };
        let Some(content_type) = content_type.filter(|mime| !mime.is_empty()) else {
            return;
        };
        if state.associations.contains_key(content_type) {
            return;
        }
        let snapshot = mime.get_or_insert_with(|| {
            let mime_directories: Vec<_> = directories
                .data
                .iter()
                .map(|base| base.join(MIME_DIRECTORY))
                .collect();
            FilterMimeSearchPath::from_mime_directories(&mime_directories)
                .and_then(|search_path| search_path.load())
                .ok()
        });
        let description = snapshot.as_ref().map(|snapshot| {
            snapshot
                .search_path
                .content_type_description(&snapshot.database, content_type)
        });
        let known = |ids: Vec<String>| -> Vec<String> {
            ids.into_iter()
                .filter(|id| state.apps.contains_key(id))
                .collect()
        };
        let links = AppAssociations {
            description,
            default: registry
                .default_for_type(content_type)
                .filter(|id| state.apps.contains_key(id)),
            recommended: known(registry.recommended_for_type(content_type)),
            fallback: known(registry.fallback_for_type(content_type)),
        };
        state.associations.insert(content_type.to_owned(), links);
    }

    /// g_app_info_set_as_last_used_for_type: first in the type's recommended list; the registry
    /// also writes the user mimeapps.list (errors ignored, as GTK) and reloads on next query.
    pub fn set_as_last_used_for_type(&self, id: &str, content_type: &str) {
        self.load(Some(content_type));
        let mut state = self.0.borrow_mut();
        if !state.apps.contains_key(id) || content_type.is_empty() {
            return;
        }
        if let CatalogSource::DesktopFiles { registry, .. } = &mut state.source {
            if let Some(current) = registry.take() {
                if current.set_as_last_used_for_type(id, content_type).is_err() {
                    registry.replace(current);
                }
            }
        }
        let links = state
            .associations
            .entry(content_type.to_owned())
            .or_default();
        links.recommended.retain(|existing| existing != id);
        links.recommended.insert(0, id.to_owned());
    }
}

pub trait AppChooser {
    fn get_app_info(&self) -> Option<AppInfo>;
    fn get_content_type(&self) -> Option<String>;
    fn refresh(&self) -> Result<(), AppChooserError>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppChooserProperty {
    DefaultText,
    ShowAll,
    ShowDefault,
    ShowFallback,
    ShowOther,
    ShowRecommended,
}

impl AppChooserProperty {
    /// The GObject property name its notify carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::DefaultText => "default-text",
            Self::ShowAll => "show-all",
            Self::ShowDefault => "show-default",
            Self::ShowFallback => "show-fallback",
            Self::ShowOther => "show-other",
            Self::ShowRecommended => "show-recommended",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AppChooserValue {
    Text(Option<String>),
    Bool(bool),
}

#[derive(Clone, Debug)]
pub struct AppChooserChange {
    pub property: AppChooserProperty,
    pub value: AppChooserValue,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppSection {
    Default,
    Recommended,
    Fallback,
    Other,
}

#[derive(Clone)]
pub struct AppChooserRow {
    pub app: AppInfo,
    pub section: AppSection,
    pub button: Button,
}

pub trait AppChooserWidgetClass {
    fn application_selected(&self, _chooser: &AppChooserWidget, _app: &AppInfo) {}

    fn application_activated(&self, _chooser: &AppChooserWidget, _app: &AppInfo) {}

    fn populate_popup(&self, _chooser: &AppChooserWidget, _app: &AppInfo, _menu: &Menu) {}
}

struct DefaultChooserClass;

impl AppChooserWidgetClass for DefaultChooserClass {}

struct ChooserState {
    default_text: Option<String>,
    show_all: bool,
    show_default: bool,
    show_fallback: bool,
    show_other: bool,
    show_recommended: bool,
    selected: Option<AppInfo>,
    rows: Vec<AppChooserRow>,
}

struct ChooserInner {
    root: WidgetBox,
    holder: Alignment,
    catalog: AppCatalog,
    content_type: Option<String>,
    state: RefCell<ChooserState>,
    class: Rc<dyn AppChooserWidgetClass>,
    selected: Signal<AppInfo>,
    activated: Signal<AppInfo>,
    popup: Signal<(AppInfo, Menu)>,
    changed: Signal<AppChooserChange>,
}

#[derive(Clone)]
pub struct AppChooserWidget(Rc<ChooserInner>);

impl WidgetObject for AppChooserWidget {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.forall_children()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.show_all_children()
    }
}

impl AppChooserWidget {
    pub fn new(content_type: Option<&str>, catalog: &AppCatalog) -> Result<Self, AppChooserError> {
        Self::with_class(content_type, catalog, Rc::new(DefaultChooserClass))
    }

    pub fn with_class(
        content_type: Option<&str>,
        catalog: &AppCatalog,
        class: Rc<dyn AppChooserWidgetClass>,
    ) -> Result<Self, AppChooserError> {
        if let Some(mime) = content_type {
            required(mime)?;
        }
        let root = WidgetBox::new(BoxOrientation::Vertical, CHOOSER_SPACING);
        root.widget()
            .set_constructed_type("GtkAppChooserWidget", "appchooser");
        let holder = Alignment::new(0.0, 0.0, 1.0, 1.0)?;
        root.add(OwnedWidget::new(holder.clone()))?;
        let chooser = Self(Rc::new(ChooserInner {
            root,
            holder,
            catalog: catalog.clone(),
            content_type: content_type.map(str::to_owned),
            state: RefCell::new(ChooserState {
                default_text: None,
                show_all: false,
                show_default: false,
                show_fallback: false,
                show_other: false,
                show_recommended: true,
                selected: None,
                rows: Vec::new(),
            }),
            class,
            selected: Signal::new(),
            activated: Signal::new(),
            popup: Signal::new(),
            changed: Signal::new(),
        }));
        // Dispose destroys the handlers: none runs after a destroy, pending ones included.
        let weak = Rc::downgrade(&chooser.0);
        let _ = chooser.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                inner.selected.disconnect_all();
                inner.activated.disconnect_all();
                inner.popup.disconnect_all();
                inner.changed.disconnect_all();
            }
        });
        chooser.refresh()?;
        Ok(chooser)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn rows(&self) -> Vec<AppChooserRow> {
        self.0.state.borrow().rows.clone()
    }

    pub fn select_application(&self, id: &str) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        let selected = self
            .0
            .state
            .borrow()
            .rows
            .iter()
            .find(|row| row.app.id == id)
            .map(|row| row.app.clone())
            .ok_or(AppChooserError::UnknownApplication)?;
        if self.get_app_info().is_some_and(|app| app.id == selected.id) {
            return Ok(());
        }
        self.0.state.borrow_mut().selected = Some(selected.clone());
        self.emit_selected(&selected);
        Ok(())
    }

    /// Runs the class handler, then connected handlers, as a run-first GTK signal.
    fn emit_selected(&self, app: &AppInfo) {
        self.0.class.application_selected(self, app);
        self.0.selected.emit(app);
    }

    /// Selects then activates the row; a selection callback that moves selection elsewhere
    /// leaves activation to the new row and makes this an unknown application.
    pub fn activate_application(&self, id: &str) -> Result<(), AppChooserError> {
        self.widget().ensure_interactive()?;
        self.select_application(id)?;
        let selected = self
            .get_app_info()
            .filter(|app| app.id == id)
            .ok_or(AppChooserError::UnknownApplication)?;
        self.0.class.application_activated(self, &selected);
        self.0.activated.emit(&selected);
        Ok(())
    }

    pub fn populate_popup(&self, id: &str, menu: &Menu) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        let app = self
            .rows()
            .into_iter()
            .find(|row| row.app.id == id)
            .map(|row| row.app)
            .ok_or(AppChooserError::UnknownApplication)?;
        self.0.class.populate_popup(self, &app, menu);
        self.0.popup.emit(&(app, menu.clone()));
        Ok(())
    }

    pub fn property(&self, property: AppChooserProperty) -> AppChooserValue {
        let state = self.0.state.borrow();
        match property {
            AppChooserProperty::DefaultText => AppChooserValue::Text(state.default_text.clone()),
            AppChooserProperty::ShowAll => AppChooserValue::Bool(state.show_all),
            AppChooserProperty::ShowDefault => AppChooserValue::Bool(state.show_default),
            AppChooserProperty::ShowFallback => AppChooserValue::Bool(state.show_fallback),
            AppChooserProperty::ShowOther => AppChooserValue::Bool(state.show_other),
            AppChooserProperty::ShowRecommended => AppChooserValue::Bool(state.show_recommended),
        }
    }

    pub fn set_property(
        &self,
        property: AppChooserProperty,
        value: AppChooserValue,
    ) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        if self.property(property) == value {
            return Ok(());
        }
        {
            let mut state = self.0.state.borrow_mut();
            match (property, &value) {
                (AppChooserProperty::DefaultText, AppChooserValue::Text(value)) => {
                    state.default_text = value.clone()
                }
                (AppChooserProperty::ShowAll, AppChooserValue::Bool(value)) => {
                    state.show_all = *value
                }
                (AppChooserProperty::ShowDefault, AppChooserValue::Bool(value)) => {
                    state.show_default = *value
                }
                (AppChooserProperty::ShowFallback, AppChooserValue::Bool(value)) => {
                    state.show_fallback = *value
                }
                (AppChooserProperty::ShowOther, AppChooserValue::Bool(value)) => {
                    state.show_other = *value
                }
                (AppChooserProperty::ShowRecommended, AppChooserValue::Bool(value)) => {
                    state.show_recommended = *value
                }
                _ => return Err(AppChooserError::InvalidProperty),
            }
        }
        self.widget().notify_property(property.name());
        self.0.changed.emit(&AppChooserChange { property, value });
        self.refresh()
    }

    pub fn get_default_text(&self) -> Option<String> {
        self.0.state.borrow().default_text.clone()
    }

    pub fn set_default_text(&self, value: Option<&str>) -> Result<(), AppChooserError> {
        self.set_property(
            AppChooserProperty::DefaultText,
            AppChooserValue::Text(value.map(str::to_owned)),
        )
    }

    pub fn get_show_all(&self) -> bool {
        self.0.state.borrow().show_all
    }

    pub fn set_show_all(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_property(AppChooserProperty::ShowAll, AppChooserValue::Bool(value))
    }

    pub fn get_show_default(&self) -> bool {
        self.0.state.borrow().show_default
    }

    pub fn set_show_default(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_property(
            AppChooserProperty::ShowDefault,
            AppChooserValue::Bool(value),
        )
    }

    pub fn get_show_fallback(&self) -> bool {
        self.0.state.borrow().show_fallback
    }

    pub fn set_show_fallback(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_property(
            AppChooserProperty::ShowFallback,
            AppChooserValue::Bool(value),
        )
    }

    pub fn get_show_other(&self) -> bool {
        self.0.state.borrow().show_other
    }

    pub fn set_show_other(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_property(AppChooserProperty::ShowOther, AppChooserValue::Bool(value))
    }

    pub fn get_show_recommended(&self) -> bool {
        self.0.state.borrow().show_recommended
    }

    pub fn set_show_recommended(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_property(
            AppChooserProperty::ShowRecommended,
            AppChooserValue::Bool(value),
        )
    }

    pub fn connect_application_selected(&self, callback: impl Fn(&AppInfo) + 'static) -> HandlerId {
        self.0.selected.connect(callback)
    }

    pub fn connect_application_activated(
        &self,
        callback: impl Fn(&AppInfo) + 'static,
    ) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_populate_popup(
        &self,
        callback: impl Fn(&(AppInfo, Menu)) + 'static,
    ) -> HandlerId {
        self.0.popup.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&AppChooserChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.selected.disconnect(id)
            || self.0.activated.disconnect(id)
            || self.0.popup.disconnect(id)
            || self.0.changed.disconnect(id)
    }
}

impl AppChooser for AppChooserWidget {
    fn get_app_info(&self) -> Option<AppInfo> {
        self.0.state.borrow().selected.clone()
    }

    fn get_content_type(&self) -> Option<String> {
        self.0.content_type.clone()
    }

    fn refresh(&self) -> Result<(), AppChooserError> {
        // A destroyed chooser keeps its last rows.
        if self.widget().is_destroyed() {
            return Ok(());
        }
        let (all, default, recommended, fallback, other, mut empty_text) = {
            let state = self.0.state.borrow();
            (
                state.show_all,
                state.show_default,
                state.show_recommended,
                state.show_fallback,
                state.show_other,
                state.default_text.clone(),
            )
        };
        let mut apps = Vec::new();
        let mut excluded = BTreeSet::new();
        self.0.catalog.load(self.0.content_type.as_deref());
        {
            let catalog = self.0.catalog.0.borrow();
            let links = self
                .0
                .content_type
                .as_ref()
                .and_then(|mime| catalog.associations.get(mime));
            if empty_text.is_none() {
                let description = links
                    .and_then(|links| links.description.clone())
                    .or_else(|| self.0.content_type.clone());
                empty_text = Some(format!(
                    "No applications found for “{}”.",
                    description.as_deref().unwrap_or(MISSING_DESCRIPTION)
                ));
            }
            // GTK add_section skips applications that open no files or URIs for a type.
            let typeless = self.0.content_type.is_none();
            let mut section = |ids: Vec<String>, category| {
                let mut rows: Vec<_> = ids
                    .into_iter()
                    .filter(|id| !excluded.contains(id))
                    .filter(|id| typeless || !catalog.opens_nothing.contains(id))
                    .filter_map(|id| catalog.apps.get(&id).filter(|app| app.should_show).cloned())
                    .collect();
                rows.sort_by(|a, b| {
                    a.display_name
                        .to_lowercase()
                        .cmp(&b.display_name.to_lowercase())
                        .then_with(|| a.id.cmp(&b.id))
                });
                for app in rows {
                    if excluded.insert(app.id.clone()) {
                        apps.push((app, category));
                    }
                }
            };
            if default {
                section(
                    links
                        .and_then(|links| links.default.clone())
                        .into_iter()
                        .collect(),
                    AppSection::Default,
                );
            }
            if recommended || all {
                section(
                    links
                        .map(|links| links.recommended.clone())
                        .unwrap_or_default(),
                    AppSection::Recommended,
                );
            }
            if fallback || all {
                section(
                    links
                        .map(|links| links.fallback.clone())
                        .unwrap_or_default(),
                    AppSection::Fallback,
                );
            }
            if other || all {
                section(catalog.apps.keys().cloned().collect(), AppSection::Other);
            }
        }
        let body = WidgetBox::new(BoxOrientation::Vertical, CHOOSER_SPACING);
        let mut rows = Vec::new();
        let mut last_section = None;
        for (app, section) in apps {
            if !all && last_section != Some(section) {
                let title = match section {
                    AppSection::Default => "Default Application",
                    AppSection::Recommended => "Recommended Applications",
                    AppSection::Fallback => "Related Applications",
                    AppSection::Other => "Other Applications",
                };
                body.add(OwnedWidget::new(Label::new(title)))?;
                last_section = Some(section);
            }
            let button = application_button(&app, CHOOSER_ROW_ICON_SIZE, None)?;
            let weak = Rc::downgrade(&self.0);
            let id = app.id.clone();
            button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = AppChooserWidget(inner).select_application(&id);
                }
            })?;
            body.add(OwnedWidget::new(button.clone()))?;
            rows.push(AppChooserRow {
                app,
                section,
                button,
            });
        }
        if rows.is_empty() {
            body.add(OwnedWidget::new(Label::new(empty_text.unwrap_or_default())))?;
        }
        let selected = rows.first().map(|row| row.app.clone());
        let (previous, old) = {
            let mut state = self.0.state.borrow_mut();
            let previous = std::mem::replace(&mut state.selected, selected.clone());
            (previous, std::mem::replace(&mut state.rows, rows))
        };
        self.0.holder.set_child(Some(OwnedWidget::new(body)))?;
        drop(old);
        if let Some(selected) =
            selected.filter(|selected| previous.as_ref().is_none_or(|old| old.id != selected.id))
        {
            self.emit_selected(&selected);
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct AppChooserDialogResponse {
    pub response: ResponseId,
    pub accepted: bool,
    pub application: Option<AppInfo>,
}

/// GtkDialogFlags accepted by the application chooser dialog constructors.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AppChooserDialogFlags(u8);

impl AppChooserDialogFlags {
    pub const NONE: Self = Self(0);
    pub const MODAL: Self = Self(1);
    pub const DESTROY_WITH_PARENT: Self = Self(2);
    pub const USE_HEADER_BAR: Self = Self(4);

    pub fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl std::ops::BitOr for AppChooserDialogFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

// The resolved type of a gfile: its content type and that type's description.
struct ChooserDialogInner {
    dialog: DialogWindow,
    inner_box: WidgetBox,
    chooser: RefCell<Option<AppChooserWidget>>,
    heading: Label,
    heading_text: RefCell<Option<String>>,
    file: Option<FileLocation>,
    content_type: RefCell<Option<String>>,
    description: RefCell<Option<String>>,
    catalog: AppCatalog,
    search_entry: Entry,
    show_more: Button,
    show_more_clicked: Cell<bool>,
    response: Signal<AppChooserDialogResponse>,
    error: RefCell<Option<AppChooserError>>,
}

#[derive(Clone)]
pub struct AppChooserDialog(Rc<ChooserDialogInner>);

impl WidgetObject for AppChooserDialog {
    fn widget_state(&self) -> WidgetState {
        self.window().widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.window().forall_children()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.window().show_all_children()
    }
}

// Terminal destroy: a destroyed chooser refuses every write and keeps its last state.
fn writable(widget: &WidgetState) -> Result<(), AppChooserError> {
    if widget.is_destroyed() {
        return Err(AppChooserError::Widget(WidgetError::Destroyed));
    }
    Ok(())
}

fn dialog_error(error: impl std::fmt::Debug) -> AppChooserError {
    AppChooserError::Dialog(format!("{error:?}"))
}

impl AppChooserDialog {
    /// gtk_app_chooser_dialog_new_for_content_type: a required type (GTK refuses NULL), the
    /// chooser built at once, the description from the MIME snapshot else the catalog.
    pub fn new_for_content_type(
        parent: Option<&Window>,
        flags: AppChooserDialogFlags,
        content_type: &str,
        catalog: &AppCatalog,
        mime: Option<&FilterMimeSnapshot>,
    ) -> Result<Self, AppChooserError> {
        required(content_type)?;
        let dialog = Self::create(parent, flags, None, catalog)?;
        let description = match mime {
            Some(snapshot) => snapshot
                .search_path
                .content_type_description(&snapshot.database, content_type),
            None => catalog
                .associations(content_type)
                .and_then(|links| links.description)
                .unwrap_or_else(|| content_type.to_owned()),
        };
        dialog.0.content_type.replace(Some(content_type.to_owned()));
        dialog.0.description.replace(Some(description));
        dialog.construct_chooser()?;
        Ok(dialog)
    }

    /// gtk_app_chooser_dialog_new: the gfile's type (globs plus magic) is queried before the
    /// chooser is built; a failed query records its error and leaves no type (GTK: NULL).
    pub fn new(
        parent: Option<&Window>,
        flags: AppChooserDialogFlags,
        file: &FileLocation,
        catalog: &AppCatalog,
        mime: &FilterMimeSnapshot,
    ) -> Result<Self, AppChooserError> {
        let dialog = Self::create(parent, flags, Some(file.clone()), catalog)?;
        let queried = query_file_content_type(&catalog.directories(), file.path());
        let (content_type, description) = match queried {
            Ok(content_type) => {
                let description = mime
                    .search_path
                    .content_type_description(&mime.database, &content_type);
                (Some(content_type), Some(description))
            }
            Err(error) => {
                dialog.0.error.replace(Some(dialog_error(error)));
                (None, None)
            }
        };
        dialog.0.content_type.replace(content_type);
        dialog.0.description.replace(description);
        dialog.construct_chooser()?;
        Ok(dialog)
    }

    // GTK template: heading, search entry, chooser and "View All Applications"; _Cancel and
    // _Select (OK, default, insensitive until an application is selected) responses.
    fn create(
        parent: Option<&Window>,
        flags: AppChooserDialogFlags,
        file: Option<FileLocation>,
        catalog: &AppCatalog,
    ) -> Result<Self, AppChooserError> {
        let use_header = flags.contains(AppChooserDialogFlags::USE_HEADER_BAR);
        // gtk_window_set_transient_for moves the dialog to its parent's screen: it is made on
        // the parent's display services so it can be shown there.
        let dialog = match parent {
            Some(parent) => DialogWindow::with_environment(
                Some(APP_DIALOG_TITLE),
                use_header,
                &parent.environment(),
            ),
            None => DialogWindow::new(Some(APP_DIALOG_TITLE), use_header),
        }
        .map_err(dialog_error)?;
        let window = dialog.window();
        window
            .widget()
            .set_constructed_type("GtkAppChooserDialog", "window");
        window
            .set_transient_for(parent)
            .map_err(|_| AppChooserError::InvalidText)?;
        window.set_destroy_with_parent(flags.contains(AppChooserDialogFlags::DESTROY_WITH_PARENT));
        if flags.contains(AppChooserDialogFlags::MODAL) {
            window
                .request_owned_modal(parent, true)
                .map_err(dialog_error)?;
        }
        let heading = Label::new("");
        heading.set_line_wrap(true)?;
        heading.widget().set_visible(false)?;
        let search_entry = Entry::new("").map_err(dialog_error)?;
        search_entry.widget().set_no_show_all(true)?;
        let inner_box = WidgetBox::new(BoxOrientation::Vertical, CHOOSER_SPACING);
        inner_box.widget().set_visible(true)?;
        let show_more = Button::new(SHOW_MORE_LABEL);
        show_more.widget().set_visible(true)?;
        let content = dialog.get_content_area();
        for (object, expand) in [
            (OwnedWidget::new(heading.clone()), false),
            (OwnedWidget::new(search_entry.clone()), false),
            (OwnedWidget::new(inner_box.clone()), true),
        ] {
            content.pack_start(object, expand, true, 0)?;
        }
        dialog
            .add_button(APP_DIALOG_CANCEL_LABEL, ResponseId::CANCEL)
            .map_err(dialog_error)?;
        dialog
            .add_button(APP_DIALOG_SELECT_LABEL, ResponseId::OK)
            .map_err(dialog_error)?;
        dialog
            .set_default_response(ResponseId::OK)
            .map_err(dialog_error)?;
        dialog
            .set_response_sensitive(ResponseId::OK, false)
            .map_err(dialog_error)?;
        let owner = Self(Rc::new(ChooserDialogInner {
            dialog,
            inner_box,
            chooser: RefCell::new(None),
            heading,
            heading_text: RefCell::new(None),
            file,
            content_type: RefCell::new(None),
            description: RefCell::new(None),
            catalog: catalog.clone(),
            search_entry,
            show_more,
            show_more_clicked: Cell::new(false),
            response: Signal::new(),
            error: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&owner.0);
        owner.0.dialog.connect_response(move |(_, response)| {
            if let Some(inner) = weak.upgrade() {
                AppChooserDialog(inner).handle_response(*response);
            }
        });
        let weak = Rc::downgrade(&owner.0);
        owner.0.show_more.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let dialog = AppChooserDialog(inner);
                if let Err(error) = dialog.show_more() {
                    dialog.0.error.replace(Some(error));
                }
            }
        })?;
        let weak = Rc::downgrade(&owner.0);
        owner
            .0
            .search_entry
            .editable()
            .connect_change(move |event| {
                if event.before.text == event.after.text {
                    return;
                }
                if let Some(inner) = weak.upgrade() {
                    let dialog = AppChooserDialog(inner);
                    if let Err(error) = dialog.search(&event.after.text) {
                        dialog.0.error.replace(Some(error));
                    }
                }
            });
        owner.set_dialog_properties()?;
        Ok(owner)
    }

    // GTK construct_appchooser_widget: a vertically expanding chooser for the content type,
    // wired for selection sensitivity, activation and the show-more button.
    fn construct_chooser(&self) -> Result<(), AppChooserError> {
        let content_type = self.0.content_type.borrow().clone();
        let chooser = AppChooserWidget::new(content_type.as_deref(), &self.0.catalog)?;
        chooser.set_show_fallback(true)?;
        chooser
            .widget()
            .set_expand(crate::widget_layout::WidgetLayoutAxis::Vertical, true)
            .map_err(dialog_error)?;
        chooser.widget().set_visible(true)?;
        let inner_box = &self.0.inner_box;
        inner_box.pack_start(OwnedWidget::new(chooser.clone()), true, true, 0)?;
        inner_box.pack_start(OwnedWidget::new(self.0.show_more.clone()), false, false, 0)?;
        let weak = Rc::downgrade(&self.0);
        chooser.connect_application_selected(move |_| {
            if let Some(inner) = weak.upgrade() {
                let dialog = AppChooserDialog(inner);
                if let Err(error) = dialog.sync_select_sensitivity() {
                    dialog.0.error.replace(Some(error));
                }
            }
        });
        let weak = Rc::downgrade(&self.0);
        chooser.connect_application_activated(move |_| {
            if let Some(inner) = weak.upgrade() {
                let dialog = AppChooserDialog(inner);
                if let Err(error) = dialog.0.dialog.response(ResponseId::OK) {
                    dialog.0.error.replace(Some(dialog_error(error)));
                }
            }
        });
        let weak = Rc::downgrade(&self.0);
        chooser.connect_changed(move |change| {
            if change.property != AppChooserProperty::ShowOther {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                let hide =
                    change.value == AppChooserValue::Bool(true) || inner.show_more_clicked.get();
                if hide {
                    if let Err(error) = inner.show_more.widget().set_visible(false) {
                        inner.error.replace(Some(error.into()));
                    }
                }
            }
        });
        self.0.chooser.replace(Some(chooser));
        self.sync_select_sensitivity()?;
        self.set_dialog_properties()
    }

    fn sync_select_sensitivity(&self) -> Result<(), AppChooserError> {
        self.0
            .dialog
            .set_response_sensitive(ResponseId::OK, self.get_app_info().is_some())
            .map_err(dialog_error)
    }

    // GTK set_dialog_properties: title "Select Application"; the subtitle and the empty-list
    // text name the file, else the type description (the raw type when it is unknown).
    fn set_dialog_properties(&self) -> Result<(), AppChooserError> {
        let name = self.0.file.as_ref().and_then(|file| {
            file.path()
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
        });
        let content_type = self.0.content_type.borrow().clone();
        let (subtitle, empty) = match (name, content_type) {
            (Some(name), _) => (
                Some(format!("Opening “{name}”.")),
                Some(format!("No applications found for “{name}”")),
            ),
            (None, Some(content_type)) => {
                let label = if content_type == UNKNOWN_CONTENT_TYPE {
                    content_type
                } else {
                    self.0.description.borrow().clone().unwrap_or(content_type)
                };
                (
                    Some(format!("Opening “{label}” files.")),
                    Some(format!("No applications found for “{label}” files")),
                )
            }
            (None, None) => (None, None),
        };
        match self.0.dialog.get_header_bar() {
            Some(header) => {
                header
                    .set_title(Some(APP_DIALOG_TITLE))
                    .map_err(dialog_error)?;
                header
                    .set_subtitle(subtitle.as_deref())
                    .map_err(dialog_error)?;
            }
            None => self.window().set_title(Some(APP_DIALOG_TITLE))?,
        }
        if let Some(chooser) = self.get_widget() {
            chooser.set_default_text(empty.as_deref())?;
        }
        Ok(())
    }

    // GTK show_more_button_clicked_cb: show every section and retire the button.
    fn show_more(&self) -> Result<(), AppChooserError> {
        self.0.show_more_clicked.set(true);
        if let Some(chooser) = self.get_widget() {
            chooser.set_show_recommended(true)?;
            chooser.set_show_fallback(true)?;
            chooser.set_show_other(true)?;
        }
        self.0.show_more.widget().set_visible(false)?;
        Ok(())
    }

    // GTK gtk_app_chooser_search_equal_func: the first row whose name contains the key,
    // ignoring case, or whose executable starts with it becomes selected.
    fn search(&self, key: &str) -> Result<(), AppChooserError> {
        self.0.search_entry.widget().set_visible(!key.is_empty())?;
        let Some(chooser) = self.get_widget().filter(|_| !key.is_empty()) else {
            return Ok(());
        };
        let folded = key.to_lowercase();
        let found = chooser.rows().into_iter().find(|row| {
            row.app.display_name.to_lowercase().contains(&folded)
                || row
                    .app
                    .executable
                    .as_deref()
                    .is_some_and(|exec| exec.starts_with(key))
        });
        match found {
            Some(row) => chooser.select_application(&row.app.id),
            None => Ok(()),
        }
    }

    // GTK gtk_app_chooser_dialog_response: OK records the application as last used for the
    // content type.
    fn handle_response(&self, response: ResponseId) {
        let application = self.get_app_info();
        if response == ResponseId::OK {
            if let (Some(app), Some(content_type)) =
                (&application, self.0.content_type.borrow().as_deref())
            {
                self.0
                    .catalog
                    .set_as_last_used_for_type(&app.id, content_type);
            }
        }
        self.0.response.emit(&AppChooserDialogResponse {
            response,
            accepted: response == ResponseId::OK,
            application,
        });
    }

    pub fn dialog(&self) -> DialogWindow {
        self.0.dialog.clone()
    }

    pub fn window(&self) -> Window {
        self.0.dialog.window()
    }

    pub fn get_widget(&self) -> Option<AppChooserWidget> {
        self.0.chooser.borrow().clone()
    }

    pub fn get_gfile(&self) -> Option<FileLocation> {
        self.0.file.clone()
    }

    pub fn search_entry(&self) -> Entry {
        self.0.search_entry.clone()
    }

    pub fn show_more_button(&self) -> Button {
        self.0.show_more.clone()
    }

    pub fn take_error(&self) -> Option<AppChooserError> {
        self.0.error.borrow_mut().take()
    }

    pub fn get_heading(&self) -> Option<String> {
        self.0.heading_text.borrow().clone()
    }

    /// Heading stores markup (empty allowed); clearing hides the label; every assignment notifies.
    /// Markup refusal keeps the raw heading and still completes before returning the error.
    pub fn set_heading(&self, heading: Option<&str>) -> Result<(), AppChooserError> {
        writable(&self.window().widget())?;
        self.0.heading_text.replace(heading.map(str::to_owned));
        let markup = match heading.map(|heading| self.0.heading.set_markup(heading)) {
            Some(Err(error @ WidgetError::InvalidMarkup)) => Err(error),
            Some(Err(error)) => return Err(error.into()),
            _ => Ok(()),
        };
        self.0.heading.widget().set_visible(heading.is_some())?;
        self.window().widget().notify_property("heading");
        Ok(markup?)
    }

    pub fn heading_label(&self) -> Label {
        self.0.heading.clone()
    }

    pub fn property(&self, name: &str) -> Result<Option<String>, AppChooserError> {
        match name {
            "heading" => Ok(self.get_heading()),
            "gfile" => Ok(self.0.file.as_ref().map(|file| file.uri().to_owned())),
            "content-type" => Ok(self.get_content_type()),
            _ => Err(AppChooserError::InvalidProperty),
        }
    }

    pub fn set_property(&self, name: &str, value: Option<&str>) -> Result<(), AppChooserError> {
        match name {
            "heading" => self.set_heading(value),
            "gfile" | "content-type" => Err(AppChooserError::ConstructOnly),
            _ => Err(AppChooserError::InvalidProperty),
        }
    }

    /// Emits OK (accepted) or CANCEL through the dialog's response signal.
    pub fn respond(&self, accepted: bool) -> Result<(), AppChooserError> {
        if accepted && self.get_app_info().is_none() {
            return Err(AppChooserError::UnknownApplication);
        }
        let response = if accepted {
            ResponseId::OK
        } else {
            ResponseId::CANCEL
        };
        self.0.dialog.response(response).map_err(dialog_error)
    }

    pub fn connect_response(
        &self,
        callback: impl Fn(&AppChooserDialogResponse) + 'static,
    ) -> HandlerId {
        self.0.response.connect(callback)
    }

    pub fn disconnect_response(&self, id: HandlerId) -> bool {
        self.0.response.disconnect(id)
    }
}

impl AppChooser for AppChooserDialog {
    fn get_app_info(&self) -> Option<AppInfo> {
        self.get_widget().and_then(|chooser| chooser.get_app_info())
    }

    fn get_content_type(&self) -> Option<String> {
        self.0.content_type.borrow().clone()
    }

    fn refresh(&self) -> Result<(), AppChooserError> {
        if let Some(chooser) = self.get_widget() {
            chooser.refresh()?;
        }
        self.sync_select_sensitivity()
    }
}

pub trait AppChooserButtonClass {
    fn custom_item_activated(&self, _button: &AppChooserButton, _name: &str) {}
}

struct DefaultButtonClass;

impl AppChooserButtonClass for DefaultButtonClass {}

#[derive(Clone)]
pub struct AppChooserCustomItem {
    pub name: String,
    pub label: String,
    pub icon: Option<std::sync::Arc<crate::image::ImagePixels>>,
}

#[derive(Clone)]
pub enum AppChooserCustomIcon {
    Pixels(Arc<ImagePixels>),
    Gicon(Arc<ImageGicon>),
}

#[derive(Clone)]
pub struct AppChooserCustomEntry {
    pub name: String,
    pub label: Option<String>,
    pub icon: Option<AppChooserCustomIcon>,
}

impl From<AppChooserCustomItem> for AppChooserCustomEntry {
    fn from(item: AppChooserCustomItem) -> Self {
        Self {
            name: item.name,
            label: Some(item.label),
            icon: item.icon.map(AppChooserCustomIcon::Pixels),
        }
    }
}

#[derive(Clone)]
enum CustomRow {
    Item(AppChooserCustomEntry),
    Separator,
}

struct ChooserIconThemeBinding {
    theme: IconTheme,
    handler: HandlerId,
}

impl Drop for ChooserIconThemeBinding {
    fn drop(&mut self) {
        self.theme.disconnect_changed(self.handler);
    }
}

struct ChooserButtonInner {
    root: WidgetBox,
    button: Button,
    holder: Alignment,
    catalog: AppCatalog,
    content_type: Option<String>,
    heading: RefCell<Option<String>>,
    show_default: Cell<bool>,
    show_dialog: Cell<bool>,
    custom: RefCell<Vec<CustomRow>>,
    selected: RefCell<Option<AppInfo>>,
    active_custom: RefCell<Option<String>>,
    dialog: RefCell<Option<AppChooserDialog>>,
    icon_provider: RefCell<Option<Rc<dyn ImageIconProvider>>>,
    icon_theme: RefCell<Option<ChooserIconThemeBinding>>,
    icon_error: RefCell<Option<AppChooserError>>,
    class: Rc<dyn AppChooserButtonClass>,
    activated: Signal<String>,
    changed: Signal<&'static str>,
}

#[derive(Clone)]
pub struct AppChooserButton(Rc<ChooserButtonInner>);

impl WidgetObject for AppChooserButton {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.forall_children()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.root.show_all_children()
    }
}

impl AppChooserButton {
    pub fn new(content_type: Option<&str>, catalog: &AppCatalog) -> Result<Self, AppChooserError> {
        Self::with_class(content_type, catalog, Rc::new(DefaultButtonClass))
    }

    pub fn with_class(
        content_type: Option<&str>,
        catalog: &AppCatalog,
        class: Rc<dyn AppChooserButtonClass>,
    ) -> Result<Self, AppChooserError> {
        if let Some(content_type) = content_type {
            required(content_type)?;
        }
        let root = WidgetBox::new(BoxOrientation::Vertical, CHOOSER_SPACING);
        root.widget()
            .set_constructed_type("GtkAppChooserButton", "combobox");
        let button = Button::new("Choose Application");
        let holder = Alignment::new(0.0, 0.0, 1.0, 1.0)?;
        holder.widget().set_visible(false)?;
        root.add(OwnedWidget::new(button.clone()))?;
        root.add(OwnedWidget::new(holder.clone()))?;
        let chooser = Self(Rc::new(ChooserButtonInner {
            root,
            button,
            holder,
            catalog: catalog.clone(),
            content_type: content_type.map(str::to_owned),
            heading: RefCell::new(None),
            show_default: Cell::new(false),
            show_dialog: Cell::new(false),
            custom: RefCell::new(Vec::new()),
            selected: RefCell::new(None),
            active_custom: RefCell::new(None),
            dialog: RefCell::new(None),
            icon_provider: RefCell::new(None),
            icon_theme: RefCell::new(None),
            icon_error: RefCell::new(None),
            class,
            activated: Signal::new(),
            changed: Signal::new(),
        }));
        let weak = Rc::downgrade(&chooser.0);
        let retired = Rc::downgrade(&chooser.0);
        let _ = chooser.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, retired.upgrade()) {
                inner.activated.disconnect_all();
                inner.changed.disconnect_all();
            }
        });
        chooser.0.button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let _ = inner
                    .holder
                    .widget()
                    .set_visible(!inner.holder.widget().is_visible());
            }
        })?;
        chooser.refresh()?;
        Ok(chooser)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.root.widget()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn get_heading(&self) -> Option<String> {
        self.0.heading.borrow().clone()
    }

    /// GTK's setter notifies heading on every write, an equal one included.
    pub fn set_heading(&self, value: Option<&str>) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        let value = value.map(str::to_owned);
        self.widget().notify_property("heading");
        if *self.0.heading.borrow() == value {
            return Ok(());
        }
        self.0.heading.replace(value.clone());
        let dialog = self.0.dialog.borrow().clone();
        if let Some(dialog) = dialog {
            dialog.set_heading(value.as_deref())?;
        }
        self.0.changed.emit(&"heading");
        Ok(())
    }

    pub fn get_show_default_item(&self) -> bool {
        self.0.show_default.get()
    }

    pub fn get_show_dialog_item(&self) -> bool {
        self.0.show_dialog.get()
    }

    pub fn set_show_default_item(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_flag(&self.0.show_default, value, "show-default-item")
    }

    pub fn set_show_dialog_item(&self, value: bool) -> Result<(), AppChooserError> {
        self.set_flag(&self.0.show_dialog, value, "show-dialog-item")
    }

    fn set_flag(
        &self,
        flag: &Cell<bool>,
        value: bool,
        name: &'static str,
    ) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        if flag.replace(value) == value {
            return Ok(());
        }
        self.widget().notify_property(name);
        self.0.changed.emit(&name);
        self.refresh()
    }

    fn install_icon_source(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
        theme: Option<ChooserIconThemeBinding>,
    ) -> Result<(), AppChooserError> {
        let retired_provider = self.0.icon_provider.replace(provider);
        let retired_theme = self.0.icon_theme.replace(theme);
        let retired_error = self.0.icon_error.take();
        drop((retired_provider, retired_theme, retired_error));
        self.rebuild(false)
    }

    pub fn set_icon_provider(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<(), AppChooserError> {
        self.install_icon_source(provider, None)
    }

    // Theme changes rebuild only generated rows; replacing the theme disconnects its observer.
    pub fn set_icon_theme(&self, theme: Option<&IconTheme>) -> Result<(), AppChooserError> {
        let Some(theme) = theme else {
            return self.set_icon_provider(None);
        };
        let weak = Rc::downgrade(&self.0);
        let handler = theme.connect_changed(move |_| {
            let Some(inner) = weak.upgrade() else { return };
            let chooser = AppChooserButton(inner);
            if let Err(error) = chooser.rebuild(false) {
                chooser.0.icon_error.replace(Some(error));
            }
        });
        self.install_icon_source(
            Some(Rc::new(theme.clone())),
            Some(ChooserIconThemeBinding {
                theme: theme.clone(),
                handler,
            }),
        )
    }

    pub fn take_icon_error(&self) -> Option<AppChooserError> {
        self.0.icon_error.take()
    }

    pub fn append_custom_item(
        &self,
        item: impl Into<AppChooserCustomEntry>,
    ) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        let item = item.into();
        if self
            .0
            .custom
            .borrow()
            .iter()
            .any(|row| matches!(row, CustomRow::Item(old) if old.name == item.name))
        {
            return Err(AppChooserError::DuplicateCustomItem);
        }
        self.0.custom.borrow_mut().push(CustomRow::Item(item));
        self.rebuild(false)
    }

    pub fn append_separator(&self) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        self.0.custom.borrow_mut().push(CustomRow::Separator);
        self.rebuild(false)
    }

    pub fn set_active_custom_item(&self, name: &str) -> Result<(), AppChooserError> {
        writable(&self.widget())?;
        let item = self
            .0
            .custom
            .borrow()
            .iter()
            .find_map(|row| match row {
                CustomRow::Item(item) if item.name == name => Some(item.clone()),
                _ => None,
            })
            .ok_or(AppChooserError::UnknownCustomItem)?;
        if self.0.active_custom.borrow().as_deref() == Some(name) {
            return Ok(());
        }
        self.0.selected.replace(None);
        self.0.active_custom.replace(Some(name.to_owned()));
        self.0
            .button
            .set_label(item.label.as_deref().unwrap_or_default())?;
        self.0.holder.widget().set_visible(false)?;
        self.0.class.custom_item_activated(self, name);
        self.0.activated.emit(&name.to_owned());
        Ok(())
    }

    pub fn open_dialog(&self) -> Result<AppChooserDialog, AppChooserError> {
        let parent = self.widget().containing_window()?;
        let content_type = self.0.content_type.as_deref();
        let dialog = AppChooserDialog::new_for_content_type(
            parent.as_ref(),
            AppChooserDialogFlags::DESTROY_WITH_PARENT,
            content_type.ok_or(AppChooserError::InvalidText)?,
            &self.0.catalog,
            None,
        )?;
        if let Some(parent) = &parent {
            dialog
                .window()
                .inherit_modality(parent)
                .map_err(dialog_error)?;
        }
        dialog.set_heading(self.get_heading().as_deref())?;
        let weak = Rc::downgrade(&self.0);
        let dialog_id = dialog.window().owner_id();
        let weak_dialog = dialog.dialog().downgrade();
        // GTK other_application_dialog_response_cb destroys the dialog after any response.
        dialog.connect_response(move |response| {
            if let Some(dialog) = weak_dialog.upgrade() {
                dialog.window().widget().destroy();
            }
            if response.accepted {
                if let (Some(inner), Some(app)) = (weak.upgrade(), response.application.as_ref()) {
                    let current = inner
                        .dialog
                        .borrow()
                        .as_ref()
                        .is_some_and(|dialog| dialog.window().owner_id() == dialog_id);
                    if current {
                        let _ = AppChooserButton(inner).select_app(app.clone());
                    }
                }
            }
        });
        self.0.dialog.replace(Some(dialog.clone()));
        dialog.window().widget().set_visible(true)?;
        Ok(dialog)
    }

    fn select_app(&self, app: AppInfo) -> Result<(), AppChooserError> {
        self.0.selected.replace(Some(app.clone()));
        self.0.active_custom.replace(None);
        self.0.button.set_label(&app.display_name)?;
        self.0.holder.widget().set_visible(false)?;
        Ok(())
    }

    fn rebuild(&self, select_first: bool) -> Result<(), AppChooserError> {
        self.0.catalog.load(self.0.content_type.as_deref());
        let apps = {
            let catalog = self.0.catalog.0.borrow();
            let links = self
                .0
                .content_type
                .as_ref()
                .and_then(|mime| catalog.associations.get(mime));
            let mut ids = Vec::new();
            if self.get_show_default_item() {
                ids.extend(links.and_then(|links| links.default.clone()));
            }
            ids.extend(
                links
                    .map(|links| links.recommended.clone())
                    .unwrap_or_default(),
            );
            let mut seen = BTreeSet::new();
            ids.into_iter()
                .filter(|id| seen.insert(id.clone()))
                .filter_map(|id| catalog.apps.get(&id).filter(|app| app.should_show).cloned())
                .collect::<Vec<_>>()
        };
        let body = WidgetBox::new(BoxOrientation::Vertical, CHOOSER_SPACING);
        body.widget().set_visible(true)?;
        let mut icon_failure = None;
        let provider = self.0.icon_provider.borrow().clone();
        for app in &apps {
            let button = application_button(app, BUTTON_ROW_ICON_SIZE, provider.clone())?;
            let weak = Rc::downgrade(&self.0);
            let app = app.clone();
            button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = AppChooserButton(inner).select_app(app.clone());
                }
            })?;
            body.add(OwnedWidget::new(button))?;
        }
        // GTK ensure_dialog_item: a separator then the dialog item, only with a content type.
        if self.get_show_dialog_item() && self.0.content_type.is_some() {
            body.add(OwnedWidget::new(Separator::new(BoxOrientation::Horizontal)))?;
            let dialog_button = Button::new(OTHER_APPLICATION_LABEL);
            let weak = Rc::downgrade(&self.0);
            dialog_button.connect_clicked(move |_| {
                if let Some(inner) = weak.upgrade() {
                    let _ = AppChooserButton(inner).open_dialog();
                }
            })?;
            body.add(OwnedWidget::new(dialog_button))?;
        }
        let custom = self.0.custom.borrow().clone();
        for row in custom {
            match row {
                CustomRow::Separator => {
                    let separator = Label::new("────────");
                    separator.widget().set_sensitive(false)?;
                    body.add(OwnedWidget::new(separator))?;
                }
                CustomRow::Item(item) => {
                    let button = Button::new(item.label.as_deref().unwrap_or_default());
                    button.widget().set_visible(true)?;
                    let copy = match item.icon.as_ref() {
                        Some(AppChooserCustomIcon::Pixels(pixels)) => {
                            Some(Image::new_from_pixels(pixels.clone()))
                        }
                        Some(AppChooserCustomIcon::Gicon(icon)) => {
                            let provider = self.0.icon_provider.borrow().clone();
                            let image =
                                Image::new_from_gicon(Some(icon.clone()), IconSize::MENU, provider);
                            match image {
                                Ok(image) => Some(image),
                                Err(error) => {
                                    icon_failure.get_or_insert(AppChooserError::Image(error));
                                    None
                                }
                            }
                        }
                        None => None,
                    };
                    if let Some(copy) = copy {
                        copy.widget().set_visible(true)?;
                        button.set_always_show_image(true)?;
                        button.set_image(Some(&copy))?;
                    }
                    let weak = Rc::downgrade(&self.0);
                    let name = item.name;
                    button.connect_clicked(move |_| {
                        if let Some(inner) = weak.upgrade() {
                            let _ = AppChooserButton(inner).set_active_custom_item(&name);
                        }
                    })?;
                    body.add(OwnedWidget::new(button))?;
                }
            }
        }
        self.0.icon_error.replace(icon_failure);
        self.0.holder.set_child(Some(OwnedWidget::new(body)))?;
        if select_first {
            if let Some(app) = apps.first() {
                self.select_app(app.clone())?;
            } else {
                self.0.selected.replace(None);
                self.0.active_custom.replace(None);
                self.0.button.set_label("Choose Application")?;
            }
        }
        Ok(())
    }

    pub fn connect_custom_item_activated(
        &self,
        name: Option<&str>,
        callback: impl Fn(&String) + 'static,
    ) -> HandlerId {
        let name = name.map(str::to_owned);
        self.0.activated.connect(move |detail| {
            if name.as_ref().is_none_or(|name| name == detail) {
                callback(detail);
            }
        })
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.activated.disconnect(id) || self.0.changed.disconnect(id)
    }
}

impl AppChooser for AppChooserButton {
    fn get_app_info(&self) -> Option<AppInfo> {
        self.0.selected.borrow().clone()
    }

    fn get_content_type(&self) -> Option<String> {
        self.0.content_type.clone()
    }

    fn refresh(&self) -> Result<(), AppChooserError> {
        if self.widget().is_destroyed() {
            return Ok(());
        }
        self.rebuild(true)
    }
}
