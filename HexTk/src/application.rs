//! Module: hex_toolkit.application
//! Purpose: Own application windows, action accelerators and menu composition.
//! Created: 2026-10-27
//! Architecture: Explicit startup/runtime authority replaces implicit process globals.
//! Actual Window, typed app/win action groups, accelerators and menu bodies consume
//! owned records. Session inhibition uses a dedicated Rust desktop-bus worker; GApplication
//! registration, org.gtk.Actions and org.gtk.Menus export use a second worker connection.
//! Provenance: GTK3.24.52 gtkapplication.c, gtkapplication-dbus.c and gtkapplicationwindow.c,
//! GTK contributors, LGPL-2.0-or-later; independently written Rust behavior.

use crate::accelerator::{
    AcceleratorClosure, AcceleratorError, AcceleratorFlags, AcceleratorGroup, AcceleratorKey,
    AcceleratorPolicy,
};
use crate::action::{Action, ActionError, DetailedActionName};
use crate::alignment::{Alignment, AlignmentError};
use crate::box_layout::BoxOrientation;
use crate::desktop_bus::{BusMessage, BusMessageKind, BusValue as V, DesktopBusConnection};
use crate::identity::OwnerId;
use crate::image::ImageGicon;
use crate::menu::{Menu, MenuEnvironment, MenuError};
use crate::signal::{HandlerId, Signal};
use crate::variant::VariantValue;
use crate::widget::{WidgetChange, WidgetError, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{Window, WindowError};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::rc::{Rc, Weak};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::task::{Poll, Waker};

const APPLICATION_MENU_SPACING: i16 = 6;
const SHELL_SHOWS_APP_MENU: &str = "gtk-shell-shows-app-menu";
const SHELL_SHOWS_MENUBAR: &str = "gtk-shell-shows-menubar";
/// GTK's app-menu title when neither an application name nor a desktop file name exists.
const DEFAULT_APP_MENU_TITLE: &str = "Application";
const DESKTOP_ENTRY_GROUP: &str = "[Desktop Entry]";
const DESKTOP_ENTRY_NAME_KEY: &str = "Name";
const DESKTOP_FILE_SUFFIX: &str = ".desktop";
const DEFAULT_XDG_DATA_DIRS: &str = "/usr/local/share/:/usr/share/";

/// Declared GTK source API revision, shared with Builder requirement handling; not Cargo's version.
/// Libtool ages are metadata only, no foreign C or ABI support.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GtkApiVersion {
    pub major: u32,
    pub minor: u32,
    pub micro: u32,
}

impl GtkApiVersion {
    pub const SOURCE: Self = Self {
        major: 3,
        minor: 24,
        micro: 52,
    };

    pub const fn accepts_builder_requirement(self, major: u32, minor: u32) -> bool {
        major < self.major || major == self.major && minor <= self.minor
    }
}

const GTK_VERSION_AGE_RADIX: u32 = 100;
const GTK_SOURCE_BINARY_AGE: u32 =
    GTK_VERSION_AGE_RADIX * GtkApiVersion::SOURCE.minor + GtkApiVersion::SOURCE.micro;
const GTK_SOURCE_INTERFACE_AGE: u32 = 32;

pub const fn get_major_version() -> u32 {
    GtkApiVersion::SOURCE.major
}

pub const fn get_minor_version() -> u32 {
    GtkApiVersion::SOURCE.minor
}

pub const fn get_micro_version() -> u32 {
    GtkApiVersion::SOURCE.micro
}

pub const fn get_binary_age() -> u32 {
    GTK_SOURCE_BINARY_AGE
}

pub const fn get_interface_age() -> u32 {
    GTK_SOURCE_INTERFACE_AGE
}

/// Compares the declared version with pinned guint32 arithmetic and signed effective-micro classes.
/// Success grants version metadata only; check capabilities before use.
pub const fn check_version(major: u32, minor: u32, micro: u32) -> Option<&'static str> {
    let actual = GTK_SOURCE_BINARY_AGE as i32;
    let required = minor
        .wrapping_mul(GTK_VERSION_AGE_RADIX)
        .wrapping_add(micro) as i32;
    if major > get_major_version() {
        Some("GTK+ version too old (major mismatch)")
    } else if major < get_major_version() {
        Some("GTK+ version too new (major mismatch)")
    } else if required < actual - get_binary_age() as i32 {
        Some("GTK+ version too new (micro mismatch)")
    } else if required > actual {
        Some("GTK+ version too old (micro mismatch)")
    } else {
        None
    }
}

#[derive(Debug)]
pub enum ApplicationError {
    Widget(WidgetError),
    Window(WindowError),
    Box(WidgetBoxError),
    Alignment(AlignmentError),
    Style(crate::widget::WidgetStyleError),
    Action(ActionError),
    Menu(MenuError),
    Accelerator(AcceleratorError),
    InvalidName,
    NotStarted,
    /// The request conflicts with current ownership: a menu cycle, a window kept by another
    /// application, or a session policy change after the session started.
    StaleOperation,
    UnsupportedDetailedTarget,
    DetailedAction(crate::action::DetailedActionNameError),
    Session(ApplicationSessionError),
    Settings(crate::settings::SettingsError),
    ShortcutOverlay(Box<crate::shortcuts_window::ShortcutsWindowError>),
    NativeWindow(Box<crate::window::WindowNativeError>),
    TransientWindow(Box<crate::window::WindowTransientError>),
    Context(crate::context::ContextError),
    /// Session-bus registration or export transport failure.
    Bus(crate::desktop_bus::DesktopBusError),
    /// The operation needs an application flag that is not set, such as HANDLES_OPEN.
    FlagRequired,
    /// An automatic resource (gtk/menus.ui, gtk/help-overlay.ui) failed to build.
    Resource(crate::builder::BuilderError),
}

impl std::fmt::Display for ApplicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "application: {self:?}")
    }
}

impl std::error::Error for ApplicationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Session(error) => Some(error),
            Self::Context(error) => Some(error),
            Self::Bus(error) => Some(error),
            Self::NativeWindow(error) => Some(error.as_ref()),
            Self::TransientWindow(error) => Some(error.as_ref()),
            Self::ShortcutOverlay(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

macro_rules! application_from {
    ($type:ty, $variant:ident) => {
        impl From<$type> for ApplicationError {
            fn from(value: $type) -> Self {
                Self::$variant(value)
            }
        }
    };
}

application_from!(WidgetError, Widget);
application_from!(WindowError, Window);
application_from!(WidgetBoxError, Box);
application_from!(AlignmentError, Alignment);
application_from!(ActionError, Action);
application_from!(MenuError, Menu);
application_from!(AcceleratorError, Accelerator);

fn validate_text(text: &str) -> Result<(), ApplicationError> {
    if text.is_empty() || text.contains('\0') {
        Err(ApplicationError::InvalidName)
    } else {
        Ok(())
    }
}

/// Accept "app." or "win." followed by a nonempty name of ASCII alphanumerics, '-' and '.'.
fn action_name(name: &str) -> Result<(), ApplicationError> {
    if !name.starts_with("app.") && !name.starts_with("win.") {
        return Err(ApplicationError::InvalidName);
    }
    if name.contains(['(', ')', ':']) {
        return Err(ApplicationError::UnsupportedDetailedTarget);
    }
    let rest = &name[4..];
    if rest.is_empty()
        || !rest
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'.')
    {
        return Err(ApplicationError::InvalidName);
    }
    Ok(())
}

#[derive(Clone, Default)]
pub struct ApplicationRuntime(Rc<RuntimeInner>);

struct RuntimeInner {
    owners: RefCell<BTreeMap<OwnerId, Weak<ApplicationInner>>>,
    bodies: RefCell<BTreeMap<OwnerId, Weak<ApplicationWindowInner>>>,
    debug: RuntimeDebug,
    legacy_styles: crate::legacy_style::LegacyStyleDefaults,
    app_menu_preference: Cell<Option<bool>>,
    context: crate::context::MainContext,
    // gtk_main's loop: the context's default loop, which also times the runtime's events.
    main_loop: crate::context::MainLoop,
    window_environment: crate::window_group::WindowEnvironment,
    // Registered resource bundles, most recent first (g_resources_register order).
    resources: RefCell<Vec<crate::builder::BuilderResources>>,
}

impl RuntimeInner {
    fn new(
        manager: crate::gdk_desktop::GdkNativeDisplayManager,
        context: crate::context::MainContext,
    ) -> Self {
        // GTK's default display and event dispatch become this runtime's window services, and
        // the displays' GDK event sources run on its context, as on GLib's default context.
        manager.attach_event_context(&context);
        // Widget timeouts (gestures, tooltips, delays) are default-context sources in GTK, so
        // the event runtime times them on the context's default loop, created here once.
        let main_loop = context.default_main_loop().unwrap_or_else(|| {
            let main_loop = crate::context::MainLoop::new(context.clone());
            context
                .set_default_main_loop(&main_loop)
                .expect("the loop iterates this context");
            main_loop
        });
        let window_environment = crate::window_group::WindowEnvironment::new();
        window_environment.set_native_services(Some(crate::window_group::WindowNativeServices {
            displays: manager.clone(),
            events: crate::context::EventRuntime::with_main_loop(main_loop.clone()),
        }));
        Self {
            owners: RefCell::default(),
            bodies: RefCell::default(),
            legacy_styles: crate::legacy_style::LegacyStyleDefaults::with_display_manager(&manager),
            debug: RuntimeDebug {
                manager,
                slots: RefCell::default(),
            },
            app_menu_preference: Cell::new(None),
            context,
            main_loop,
            window_environment,
            resources: RefCell::default(),
        }
    }
}

impl Default for RuntimeInner {
    fn default() -> Self {
        Self::new(
            crate::gdk_desktop::GdkNativeDisplayManager::new(),
            crate::context::MainContext::new(),
        )
    }
}

#[derive(Clone)]
pub struct ApplicationMenuItem {
    pub label: String,
    pub action: Option<Action>,
    pub submenu: Option<ApplicationMenu>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ApplicationMenuHideWhen {
    #[default]
    Never,
    ActionMissing,
    ActionDisabled,
}

#[derive(Clone)]
pub enum ApplicationMenuEntry {
    Item(ApplicationMenuItem),
    NamedAction {
        label: String,
        action: String,
        target: Option<crate::action::WidgetActionTarget>,
        submenu: Option<ApplicationMenu>,
        hidden_when: ApplicationMenuHideWhen,
    },
    Section {
        label: Option<String>,
        model: ApplicationMenu,
    },
    WithIcon {
        entry: Box<ApplicationMenuEntry>,
        icon: Arc<ImageGicon>,
    },
    WithAccelerator {
        entry: Box<ApplicationMenuEntry>,
        accelerator: String,
    },
    WithAttribute {
        entry: Box<ApplicationMenuEntry>,
        attribute: ApplicationMenuAttribute,
    },
}

/// GMenuModel attributes read by the menu trackers: display-hint, text-direction, verb-icon,
/// submenu-action, and action-namespace prefixing the actions of a section or submenu.
#[derive(Clone)]
pub enum ApplicationMenuAttribute {
    ActionNamespace(String),
    DisplayHint(String),
    TextDirection(Option<crate::widget_layout::WidgetLayoutDirection>),
    VerbIcon(Arc<ImageGicon>),
    SubmenuAction(String),
}

impl ApplicationMenuEntry {
    pub fn with_icon(self, icon: Arc<ImageGicon>) -> Self {
        Self::WithIcon {
            entry: Box::new(self),
            icon,
        }
    }

    pub fn with_accelerator(self, accelerator: String) -> Self {
        Self::WithAccelerator {
            entry: Box::new(self),
            accelerator,
        }
    }

    pub fn with_attribute(self, attribute: ApplicationMenuAttribute) -> Self {
        Self::WithAttribute {
            entry: Box::new(self),
            attribute,
        }
    }

    pub(crate) fn accelerator_attribute(&self) -> Option<&str> {
        match self {
            Self::WithAccelerator { accelerator, .. } => Some(accelerator),
            Self::WithIcon { entry, .. } | Self::WithAttribute { entry, .. } => {
                entry.accelerator_attribute()
            }
            _ => None,
        }
    }

    /// The outermost decoration attribute that the selector accepts.
    pub(crate) fn attribute<T>(
        &self,
        select: impl Fn(&ApplicationMenuAttribute) -> Option<T> + Copy,
    ) -> Option<T> {
        match self {
            Self::WithAttribute { entry, attribute } => {
                select(attribute).or_else(|| entry.attribute(select))
            }
            Self::WithIcon { entry, .. } | Self::WithAccelerator { entry, .. } => {
                entry.attribute(select)
            }
            _ => None,
        }
    }

    /// Unwrap icon/accelerator decorations, returning the innermost entry and outermost icon.
    pub(crate) fn presented_entry(&self) -> (&Self, Option<&Arc<ImageGicon>>) {
        match self {
            Self::WithIcon { entry, icon } => (entry.presented_entry().0, Some(icon)),
            Self::WithAccelerator { entry, .. } | Self::WithAttribute { entry, .. } => {
                entry.presented_entry()
            }
            _ => (self, None),
        }
    }

    /// The submenu or section model of an undecorated entry.
    fn child_model(&self) -> Option<&ApplicationMenu> {
        match self.presented_entry().0 {
            Self::Item(item) => item.submenu.as_ref(),
            Self::NamedAction { submenu, .. } => submenu.as_ref(),
            Self::Section { model, .. } => Some(model),
            Self::WithIcon { .. } | Self::WithAccelerator { .. } | Self::WithAttribute { .. } => {
                None
            }
        }
    }
}

fn validate_menu_icon(icon: &ImageGicon) -> Result<(), ApplicationError> {
    match icon {
        ImageGicon::Custom(_) | ImageGicon::File(_) => Ok(()),
        ImageGicon::Themed(names) if names.is_empty() => Err(ApplicationError::InvalidName),
        ImageGicon::Themed(names) => names.iter().try_for_each(|name| validate_text(name)),
        ImageGicon::Bytes { mime_type, .. } => validate_text(mime_type),
    }
}

#[derive(Clone)]
pub struct ApplicationMenu(Rc<MenuModel>);

struct MenuModel {
    id: Option<String>,
    entries: RefCell<Vec<ApplicationMenuEntry>>,
    revision: Cell<u64>,
    changed: Signal<ApplicationMenuChange>,
}

/// GMenuModel items-changed: removed entries at position were replaced by added ones.
#[derive(Clone)]
pub struct ApplicationMenuChange {
    pub model: ApplicationMenu,
    pub revision: u64,
    pub position: usize,
    pub removed: usize,
    pub added: usize,
}

impl ApplicationMenu {
    pub fn new(
        id: Option<&str>,
        items: Vec<ApplicationMenuItem>,
    ) -> Result<Self, ApplicationError> {
        Self::from_entries(
            id,
            items.into_iter().map(ApplicationMenuEntry::Item).collect(),
        )
    }

    pub fn from_entries(
        id: Option<&str>,
        entries: Vec<ApplicationMenuEntry>,
    ) -> Result<Self, ApplicationError> {
        if let Some(id) = id {
            validate_text(id)?;
        }
        Self::validate_entries(&entries, None)?;
        Ok(Self(Rc::new(MenuModel {
            id: id.map(str::to_owned),
            entries: RefCell::new(entries),
            revision: Cell::new(0),
            changed: Signal::new(),
        })))
    }

    /// Validate labels, actions, accelerators and icons recursively; a nested model that is
    /// root itself would form a cycle and is rejected.
    fn validate_entries(
        entries: &[ApplicationMenuEntry],
        root: Option<&ApplicationMenu>,
    ) -> Result<(), ApplicationError> {
        for entry in entries {
            match entry {
                ApplicationMenuEntry::WithAccelerator { entry, accelerator } => {
                    validate_text(accelerator)?;
                    if AcceleratorPolicy::default().parse(accelerator)?.keyval == 0 {
                        return Err(ApplicationError::InvalidName);
                    }
                    Self::validate_entries(std::slice::from_ref(entry.as_ref()), root)?;
                    continue;
                }
                ApplicationMenuEntry::WithIcon { entry, icon } => {
                    validate_menu_icon(icon)?;
                    Self::validate_entries(std::slice::from_ref(entry.as_ref()), root)?;
                    continue;
                }
                ApplicationMenuEntry::WithAttribute { entry, attribute } => {
                    match attribute {
                        ApplicationMenuAttribute::ActionNamespace(text)
                        | ApplicationMenuAttribute::DisplayHint(text)
                        | ApplicationMenuAttribute::SubmenuAction(text) => validate_text(text)?,
                        ApplicationMenuAttribute::VerbIcon(icon) => validate_menu_icon(icon)?,
                        ApplicationMenuAttribute::TextDirection(_) => {}
                    }
                    Self::validate_entries(std::slice::from_ref(entry.as_ref()), root)?;
                    continue;
                }
                ApplicationMenuEntry::Item(item) => validate_text(&item.label)?,
                ApplicationMenuEntry::NamedAction { label, action, .. } => {
                    validate_text(label)?;
                    validate_text(action)?;
                }
                ApplicationMenuEntry::Section { label, .. } => {
                    label.as_deref().map(validate_text).transpose()?;
                }
            }
            if let Some(child) = entry.child_model() {
                if root.is_some_and(|root| root.shares_model_with(child)) {
                    return Err(ApplicationError::StaleOperation);
                }
                Self::validate_entries(&child.entries(), root)?;
            }
        }
        Ok(())
    }

    pub fn id(&self) -> Option<&str> {
        self.0.id.as_deref()
    }

    pub fn shares_model_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn revision(&self) -> u64 {
        self.0.revision.get()
    }

    pub fn entries(&self) -> Vec<ApplicationMenuEntry> {
        self.0.entries.borrow().clone()
    }

    pub fn items(&self) -> Vec<ApplicationMenuItem> {
        let entries = self.0.entries.borrow();
        let items = entries
            .iter()
            .filter_map(|entry| match entry.presented_entry().0 {
                ApplicationMenuEntry::Item(item) => Some(item.clone()),
                _ => None,
            });
        items.collect()
    }

    /// Replace all entries, advance the revision and notify observers.
    pub fn set_entries(&self, entries: Vec<ApplicationMenuEntry>) -> Result<(), ApplicationError> {
        let removed = self.n_items();
        self.splice(0, removed, entries)
    }

    pub fn n_items(&self) -> usize {
        self.0.entries.borrow().len()
    }

    pub fn entry(&self, position: usize) -> Option<ApplicationMenuEntry> {
        self.0.entries.borrow().get(position).cloned()
    }

    /// GMenu-style edit: replaces removed entries at position by entries, advances the revision
    /// and emits one items-changed with the counts.
    pub fn splice(
        &self,
        position: usize,
        removed: usize,
        entries: Vec<ApplicationMenuEntry>,
    ) -> Result<(), ApplicationError> {
        let length = self.n_items();
        if position > length || removed > length - position {
            return Err(ApplicationError::InvalidName);
        }
        Self::validate_entries(&entries, Some(self))?;
        let added = entries.len();
        let revision = self.revision() + 1;
        self.0.revision.set(revision);
        let retired: Vec<_> = self
            .0
            .entries
            .borrow_mut()
            .splice(position..position + removed, entries)
            .collect();
        drop(retired);
        self.0.changed.emit(&ApplicationMenuChange {
            model: self.clone(),
            revision,
            position,
            removed,
            added,
        });
        Ok(())
    }

    pub fn insert_entry(
        &self,
        position: usize,
        entry: ApplicationMenuEntry,
    ) -> Result<(), ApplicationError> {
        self.splice(position, 0, vec![entry])
    }

    pub fn append_entry(&self, entry: ApplicationMenuEntry) -> Result<(), ApplicationError> {
        self.splice(self.n_items(), 0, vec![entry])
    }

    pub fn remove_entry(&self, position: usize) -> Result<(), ApplicationError> {
        self.splice(position, 1, Vec::new())
    }

    pub fn connect_changed(
        &self,
        callback: impl Fn(&ApplicationMenuChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    fn find(&self, id: &str) -> Option<Self> {
        if self.id() == Some(id) {
            return Some(self.clone());
        }
        let entries = self.entries();
        entries
            .iter()
            .filter_map(ApplicationMenuEntry::child_model)
            .find_map(|model| model.find(id))
    }

    pub(crate) fn create_menu(
        &self,
        environment: &MenuEnvironment,
    ) -> Result<Menu, ApplicationError> {
        Menu::new_from_model(environment, self).map_err(ApplicationError::from)
    }
}

/// Overridable startup, command_line, window_added, window_removed and query_end handlers.
pub trait ApplicationClass {
    /// GtkApplication startup: runs before the startup signal handlers (RUN_FIRST).
    fn startup(&self, application: &Application) {
        application.startup_default();
    }

    /// g_application_real_command_line: reached only without command-line handlers; it
    /// reports the missing implementation and returns exit status 1.
    fn command_line(
        &self,
        _application: &Application,
        _command_line: &ApplicationCommandLine,
    ) -> i32 {
        eprintln!("{COMMAND_LINE_UNHANDLED_WARNING}");
        COMMAND_LINE_FAILURE_STATUS
    }

    fn window_added(
        &self,
        application: &Application,
        window: &Window,
    ) -> Result<(), ApplicationError> {
        application.window_added_default(window)
    }

    fn window_removed(
        &self,
        application: &Application,
        window: &Window,
    ) -> Result<(), ApplicationError> {
        application.window_removed_default(window)
    }

    fn query_end(&self, _application: &Application) {}
}

struct DefaultApplicationClass;

impl ApplicationClass for DefaultApplicationClass {}

struct WindowEntry {
    id: u32,
    window: Window,
    destroyed: HandlerId,
    body: Option<Rc<ApplicationWindowInner>>,
    realize: Option<HandlerId>,
}

/// Accelerators bound to one detailed action; order is the binding's insertion sequence.
struct AcceleratorBinding {
    action: DetailedActionName,
    order: u64,
    texts: Vec<String>,
    keys: Vec<AcceleratorKey>,
    closures: Vec<AcceleratorClosure>,
}

pub(crate) struct ApplicationInner {
    id: Option<String>,
    runtime: ApplicationRuntime,
    started: Cell<bool>,
    next_window: Cell<u32>,
    next_accelerator: Cell<u64>,
    windows: RefCell<Vec<WindowEntry>>,
    actions: RefCell<BTreeMap<String, Action>>,
    parameter_actions: crate::action::WidgetActionGroup,
    accelerators: RefCell<BTreeMap<String, AcceleratorBinding>>,
    group: AcceleratorGroup,
    policy: AcceleratorPolicy,
    menus: MenuEnvironment,
    app_menu: RefCell<Option<ApplicationMenu>>,
    menubar: RefCell<Option<ApplicationMenu>>,
    resources: RefCell<BTreeMap<String, ApplicationMenu>>,
    class: Rc<dyn ApplicationClass>,
    added: Signal<Window>,
    removed: Signal<Window>,
    query_end: Signal<()>,
    changed: Signal<&'static str>,
    primary_changed: Signal<DetailedActionName>,
    session: RefCell<Option<ApplicationSessionClient>>,
    session_policy: Cell<ApplicationSessionPolicy>,
    register_session: Cell<bool>,
    screensaver_active: Cell<bool>,
    session_source: Cell<Option<crate::context::MainSourceId>>,
    main_loop: crate::context::MainLoop,
    quit_requested: Cell<bool>,
    error: RefCell<Option<ApplicationError>>,
    flags: Cell<ApplicationFlags>,
    registered: Cell<bool>,
    bus: RefCell<Option<Rc<ApplicationBus>>>,
    activate: Signal<()>,
    open: Signal<ApplicationOpenRequest>,
    name_lost: Signal<(), bool>,
    startup: Signal<()>,
    command_line: Signal<ApplicationCommandLine, i32>,
    resource_base_path: RefCell<Option<String>>,
    menus_builder: RefCell<Option<crate::builder::Builder>>,
    help_overlay_path: RefCell<Option<String>>,
}

impl Drop for ApplicationInner {
    fn drop(&mut self) {
        if let Some(source) = self.session_source.take() {
            self.main_loop.source_remove(source);
        }
        if let Some(source) = self
            .bus
            .get_mut()
            .as_ref()
            .and_then(|bus| bus.source.take())
        {
            self.main_loop.source_remove(source);
        }
        for entry in std::mem::take(self.windows.get_mut()) {
            entry.window.widget().disconnect_changed(entry.destroyed);
            if let Some(handler) = entry.realize {
                entry.window.widget().disconnect_native_lifecycle(
                    crate::widget::WidgetNativeLifecycleKind::Realize,
                    handler,
                );
            }
            let mut owners = self.runtime.0.owners.borrow_mut();
            let owner = owners.get(&entry.window.owner_id());
            if owner.is_some_and(|owner| std::ptr::eq(owner.as_ptr(), self)) {
                owners.remove(&entry.window.owner_id());
            }
            drop(owners);
            let _ = entry.window.remove_accel_group(&self.group);
            entry.window.clear_application_inner(self);
        }
    }
}

#[derive(Clone)]
pub struct Application(Rc<ApplicationInner>);

impl Application {
    pub fn new(id: Option<&str>, runtime: &ApplicationRuntime) -> Result<Self, ApplicationError> {
        Self::with_class(id, runtime, Rc::new(DefaultApplicationClass))
    }

    pub fn with_class(
        id: Option<&str>,
        runtime: &ApplicationRuntime,
        class: Rc<dyn ApplicationClass>,
    ) -> Result<Self, ApplicationError> {
        // gtk_application_new requires NULL or a valid application id.
        if id.is_some_and(|id| !application_id_is_valid(id)) {
            return Err(ApplicationError::InvalidName);
        }
        let policy = AcceleratorPolicy::default();
        let application = Self(Rc::new(ApplicationInner {
            id: id.map(str::to_owned),
            runtime: runtime.clone(),
            started: Cell::new(false),
            next_window: Cell::new(0),
            next_accelerator: Cell::new(0),
            windows: RefCell::default(),
            actions: RefCell::default(),
            parameter_actions: crate::action::WidgetActionGroup::new(),
            accelerators: RefCell::default(),
            group: AcceleratorGroup::new(&policy),
            policy,
            menus: MenuEnvironment::default(),
            app_menu: RefCell::new(None),
            menubar: RefCell::new(None),
            resources: RefCell::default(),
            class,
            added: Signal::new(),
            removed: Signal::new(),
            query_end: Signal::new(),
            changed: Signal::new(),
            primary_changed: Signal::new(),
            session: RefCell::new(None),
            session_policy: Cell::new(ApplicationSessionPolicy::Automatic),
            register_session: Cell::new(false),
            screensaver_active: Cell::new(false),
            session_source: Cell::new(None),
            main_loop: crate::context::MainLoop::new(runtime.0.context.clone()),
            quit_requested: Cell::new(false),
            error: RefCell::new(None),
            flags: Cell::new(ApplicationFlags::NONE),
            registered: Cell::new(false),
            bus: RefCell::new(None),
            activate: Signal::new(),
            open: Signal::new(),
            name_lost: Signal::new(),
            startup: Signal::new(),
            command_line: Signal::new(),
            resource_base_path: RefCell::new(id.map(default_resource_base_path)),
            menus_builder: RefCell::new(None),
            help_overlay_path: RefCell::new(None),
        }));
        Ok(application)
    }

    pub fn application_id(&self) -> Option<&str> {
        self.0.id.as_deref()
    }

    /// Registers (which runs startup for a primary instance); a failure is kept for take_error.
    pub fn startup(&self) {
        if let Err(error) = self.register() {
            self.store_error(error);
        }
    }

    pub fn is_started(&self) -> bool {
        self.0.started.get()
    }

    fn position_of(&self, window: &Window) -> Option<usize> {
        let windows = self.0.windows.borrow();
        windows
            .iter()
            .position(|entry| entry.window.owner_id() == window.owner_id())
    }

    pub fn add_window(&self, window: &Window) -> Result<(), ApplicationError> {
        if !self.is_started() {
            return Err(ApplicationError::NotStarted);
        }
        if self.position_of(window).is_some() {
            return Ok(());
        }
        self.0.class.window_added(self, window)?;
        self.0.added.emit(window);
        Ok(())
    }

    /// Move the window from any previous application, bind it here as the active window and
    /// install the application accelerators and menubar.
    pub fn window_added_default(&self, window: &Window) -> Result<(), ApplicationError> {
        if !self.is_started() {
            return Err(ApplicationError::NotStarted);
        }
        if self.position_of(window).is_some() {
            return Ok(());
        }
        if let Some(previous) = window.get_application() {
            if !previous.same_application(self) {
                previous.remove_window(window)?;
            }
        }
        if window
            .get_application()
            .is_some_and(|owner| !owner.same_application(self))
        {
            return Err(ApplicationError::StaleOperation);
        }
        let styles = &self.0.runtime.0.legacy_styles;
        window
            .widget()
            .bind_legacy_style_defaults(Some(styles))
            .map_err(ApplicationError::Style)?;
        let id = self.0.next_window.get() + 1;
        self.0.next_window.set(id);
        let weak = Rc::downgrade(&self.0);
        let target = window.downgrade();
        let destroyed = window.widget().connect_changed(move |change| {
            if !matches!(change, WidgetChange::Destroyed) {
                return;
            }
            if let (Some(inner), Some(window)) = (weak.upgrade(), target.upgrade()) {
                let application = Application(inner);
                if let Err(error) = application.remove_window(&window) {
                    application.store_error(error);
                }
            }
        })?;
        let owner_id = window.owner_id();
        let body = self
            .0
            .runtime
            .0
            .bodies
            .borrow()
            .get(&owner_id)
            .and_then(Weak::upgrade);
        let entry = WindowEntry {
            id,
            window: window.clone(),
            destroyed,
            body: body.clone(),
            realize: None,
        };
        self.0.windows.borrow_mut().insert(0, entry);
        let realize = self.bus_window_added(window);
        if let Some(entry) = self.0.windows.borrow_mut().first_mut() {
            entry.realize = realize;
        }
        self.0
            .runtime
            .0
            .owners
            .borrow_mut()
            .insert(owner_id, Rc::downgrade(&self.0));
        window.bind_application(self);
        if let Err(error) = window.add_accel_group(&self.0.group) {
            let _ = self.window_removed_default(window);
            return Err(error.into());
        }
        if let Some(body) = body {
            let window = ApplicationWindow(body);
            window.update_menubar()?;
            self.install_help_overlay(&window)?;
        }
        self.0.changed.emit(&"active-window");
        Ok(())
    }

    /// The resource bundle registered with this application's runtime that holds path.
    pub(crate) fn resource_bundle(&self, path: &str) -> Option<crate::builder::BuilderResources> {
        self.0.runtime.resource_bundle(path)
    }

    /// gtk_application_window_added: an ApplicationWindow gets the help_overlay object of the
    /// automatic gtk/help-overlay.ui resource when startup found one.
    fn install_help_overlay(&self, window: &ApplicationWindow) -> Result<(), ApplicationError> {
        let Some(path) = self.0.help_overlay_path.borrow().clone() else {
            return Ok(());
        };
        let Some(resources) = self.0.runtime.resource_bundle(&path) else {
            return Ok(());
        };
        let builder = crate::builder::Builder::from_resource(&path, resources)
            .map_err(ApplicationError::Resource)?;
        let overlay = builder.get_object(HELP_OVERLAY_OBJECT).and_then(|object| {
            object
                .widget_ref::<crate::shortcuts_window::ShortcutsWindow>()
                .cloned()
        });
        match overlay {
            Some(overlay) => window.set_help_overlay(Some(&overlay.window())),
            None => Ok(()),
        }
    }

    pub fn remove_window(&self, window: &Window) -> Result<(), ApplicationError> {
        if self.position_of(window).is_none() {
            return Ok(());
        }
        self.0.class.window_removed(self, window)?;
        self.0.removed.emit(window);
        Ok(())
    }

    pub fn window_removed_default(&self, window: &Window) -> Result<(), ApplicationError> {
        let Some(position) = self.position_of(window) else {
            return Ok(());
        };
        let entry = self.0.windows.borrow_mut().remove(position);
        if let Some(handler) = entry.realize {
            window.widget().disconnect_native_lifecycle(
                crate::widget::WidgetNativeLifecycleKind::Realize,
                handler,
            );
        }
        self.bus_window_removed(entry.id);
        let owner_id = window.owner_id();
        let mut owners = self.0.runtime.0.owners.borrow_mut();
        if owners
            .get(&owner_id)
            .is_some_and(|owner| owner.as_ptr() == Rc::as_ptr(&self.0))
        {
            owners.remove(&owner_id);
        }
        drop(owners);
        window.widget().disconnect_changed(entry.destroyed);
        if !window.widget().is_destroyed() {
            window.remove_accel_group(&self.0.group)?;
        }
        if self.position_of(window).is_none() {
            window.clear_application_if(&self.downgrade());
        }
        if position == 0 {
            self.0.changed.emit(&"active-window");
        }
        Ok(())
    }

    /// Native adapters report activation explicitly; list order reflects this observation. As
    /// GTK's focus-in handler, every activation of a listed window notifies active-window.
    pub fn window_activated(&self, window: &Window) -> Result<(), ApplicationError> {
        let Some(position) = self.position_of(window) else {
            return Ok(());
        };
        if position != 0 {
            let mut windows = self.0.windows.borrow_mut();
            let entry = windows.remove(position);
            windows.insert(0, entry);
        }
        self.0.changed.emit(&"active-window");
        Ok(())
    }

    pub fn get_windows(&self) -> Vec<Window> {
        self.0
            .windows
            .borrow()
            .iter()
            .map(|entry| entry.window.clone())
            .collect()
    }

    pub fn get_active_window(&self) -> Option<Window> {
        self.0
            .windows
            .borrow()
            .first()
            .map(|entry| entry.window.clone())
    }

    pub fn get_window_by_id(&self, id: u32) -> Option<Window> {
        let windows = self.0.windows.borrow();
        windows
            .iter()
            .find(|entry| entry.id == id)
            .map(|entry| entry.window.clone())
    }

    fn window_id(&self, window: &Window) -> u32 {
        self.position_of(window)
            .map_or(0, |position| self.0.windows.borrow()[position].id)
    }

    pub fn action_group(&self) -> crate::action::WidgetActionGroup {
        self.0.parameter_actions.clone()
    }

    pub fn add_action(&self, action: &Action) -> Result<(), ApplicationError> {
        let name = format!("app.{}", action.get_name());
        action_name(&name)?;
        let retired = self.0.actions.borrow_mut().insert(name, action.clone());
        drop(retired);
        self.note_exported_action(None, &action.get_name());
        Ok(())
    }

    /// Activate an accelerator's action for the window whose accelerator target fired: typed
    /// app/win groups first, then legacy actions. Returns whether the event was handled.
    fn activate_action(
        &self,
        action: &DetailedActionName,
        target: crate::accelerator::AcceleratorTargetId,
    ) -> bool {
        let owner = self
            .0
            .windows
            .borrow()
            .iter()
            .find(|entry| entry.window.accelerator_target().id() == target)
            .map(|entry| (entry.window.clone(), entry.body.clone()));
        let Some((window, body)) = owner else {
            return false;
        };
        let Some((prefix, name)) = action.name.split_once('.') else {
            return false;
        };
        let group = match window.widget().get_action_group(prefix) {
            Ok(group) => group,
            Err(error) => {
                self.store_error(ApplicationError::Widget(error));
                return false;
            }
        };
        if let Some(group) = group {
            if let Some(info) = group.action_info(name) {
                if !info.enabled {
                    return false;
                }
                let target = action
                    .target
                    .as_deref()
                    .map(|target| target as &dyn std::any::Any);
                let result = if info.parameter.accepts(target) {
                    group.activate(name, target)
                } else {
                    Err(ActionError::InvalidTarget)
                };
                if let Err(error) = result {
                    self.store_error(ApplicationError::Action(error));
                }
                return true;
            }
            let owned = prefix == "app" && group.same_group(&self.0.parameter_actions)
                || prefix == "win"
                    && body
                        .as_ref()
                        .is_some_and(|body| group.same_group(&body.parameter_actions));
            if !owned {
                return false;
            }
        }
        let legacy = match prefix {
            "app" => self.0.actions.borrow().get(&action.name).cloned(),
            "win" => body.and_then(|body| body.actions.borrow().get(&action.name).cloned()),
            _ => None,
        };
        let Some(legacy) = legacy.filter(Action::is_sensitive) else {
            return false;
        };
        if action.target.is_some() {
            self.store_error(ApplicationError::Action(ActionError::InvalidTarget));
        } else if let Err(error) = legacy.activate() {
            self.store_error(error.into());
        }
        true
    }

    fn store_error(&self, error: ApplicationError) {
        let retired = self.0.error.replace(Some(error));
        drop(retired);
    }

    fn accelerator_action(name: &str) -> Result<DetailedActionName, ApplicationError> {
        let action = crate::action::parse_detailed_action_name(name)
            .map_err(ApplicationError::DetailedAction)?;
        validate_text(&action.name)?;
        if let Some(target) = &action.target {
            target.checked_type().map_err(|error| {
                ApplicationError::DetailedAction(crate::action::DetailedActionNameError::Target(
                    error,
                ))
            })?;
        }
        Ok(action)
    }

    fn accelerator_action_key(action: &DetailedActionName) -> Result<String, ApplicationError> {
        action
            .normalized_key()
            .map_err(ApplicationError::DetailedAction)
    }

    fn parse_accelerator(&self, accelerator: &str) -> Result<AcceleratorKey, ApplicationError> {
        let mut key = self.0.policy.parse(accelerator)?;
        key.keyval = crate::keysym::lower_keyval(key.keyval);
        if key.keyval == 0 {
            return Err(ApplicationError::InvalidName);
        }
        Ok(key)
    }

    fn retire_accelerators(&self, binding: AcceleratorBinding) {
        for closure in binding.closures {
            self.0.group.disconnect(Some(&closure));
        }
    }

    /// Notify primary-accelerator observers and windows, then emit changed("accelerators").
    fn accelerators_changed(&self, action: &DetailedActionName) -> Result<(), ApplicationError> {
        self.0.primary_changed.emit(action);
        for window in self.get_windows() {
            let owned = window
                .get_application()
                .is_some_and(|owner| owner.same_application(self));
            if owned && !window.widget().is_destroyed() {
                window.invalidate_application_accels()?;
            }
        }
        self.0.changed.emit(&"accelerators");
        Ok(())
    }

    pub fn set_accels_for_action(
        &self,
        name: &str,
        accelerators: &[String],
    ) -> Result<(), ApplicationError> {
        let action = Self::accelerator_action(name)?;
        let name = Self::accelerator_action_key(&action)?;
        if accelerators.is_empty() {
            return self.remove_accelerator_action(&action);
        }
        let keys = accelerators
            .iter()
            .map(|accelerator| self.parse_accelerator(accelerator))
            .collect::<Result<Vec<_>, _>>()?;
        let order = self.0.next_accelerator.get() + 1;
        self.0.next_accelerator.set(order);
        let retired = self.0.accelerators.borrow_mut().remove(&name);
        if let Some(retired) = retired {
            self.retire_accelerators(retired);
        }
        let mut closures = Vec::new();
        for key in &keys {
            let weak = Rc::downgrade(&self.0);
            let action = action.clone();
            let closure = AcceleratorClosure::new(move |event| {
                weak.upgrade().is_some_and(|inner| {
                    Application(inner).activate_action(&action, event.target.id())
                })
            });
            if let Err(error) = self
                .0
                .group
                .connect(*key, AcceleratorFlags::VISIBLE, &closure)
            {
                for closure in &closures {
                    self.0.group.disconnect(Some(closure));
                }
                return Err(error.into());
            }
            closures.push(closure);
        }
        let texts = keys.iter().map(|key| self.0.policy.name(*key)).collect();
        let binding = AcceleratorBinding {
            action: action.clone(),
            order,
            texts,
            keys,
            closures,
        };
        self.0.accelerators.borrow_mut().insert(name, binding);
        self.accelerators_changed(&action)
    }

    pub fn get_accels_for_action(&self, name: &str) -> Vec<String> {
        let Ok(action) = Self::accelerator_action(name) else {
            return Vec::new();
        };
        let Ok(name) = Self::accelerator_action_key(&action) else {
            return Vec::new();
        };
        let accelerators = self.0.accelerators.borrow();
        accelerators
            .get(&name)
            .map(|binding| binding.texts.clone())
            .unwrap_or_default()
    }

    pub fn primary_accel_for_action(&self, name: &str) -> Option<String> {
        self.get_accels_for_action(name).into_iter().next()
    }

    pub(crate) fn connect_primary_accel_changed(
        &self,
        callback: impl Fn(&DetailedActionName) + 'static,
    ) -> HandlerId {
        self.0.primary_changed.connect(callback)
    }

    pub(crate) fn disconnect_primary_accel_changed(&self, handler: HandlerId) -> bool {
        self.0.primary_changed.disconnect(handler)
    }

    /// First accelerator of the binding whose action name and textual target match.
    pub(crate) fn primary_accel_key(
        &self,
        name: &str,
        target: Option<&dyn std::any::Any>,
    ) -> Option<AcceleratorKey> {
        let value = target.and_then(|target| target.downcast_ref::<VariantValue>());
        if target.is_some() && value.is_none() {
            return None;
        }
        self.0.accelerators.borrow().values().find_map(|binding| {
            if binding.action.name != name {
                return None;
            }
            let matches = match (binding.action.target.as_deref(), value) {
                (None, None) => true,
                (Some(left), Some(right)) => left.text_equivalent(right),
                _ => false,
            };
            matches.then(|| binding.keys.first().copied()).flatten()
        })
    }

    /// Detailed actions bound to accelerator, oldest binding first, repeated per duplicate key.
    pub fn get_actions_for_accel(
        &self,
        accelerator: &str,
    ) -> Result<Vec<String>, ApplicationError> {
        let key = self.parse_accelerator(accelerator)?;
        let accelerators = self.0.accelerators.borrow();
        let mut matches: Vec<_> = accelerators
            .values()
            .map(|binding| {
                (
                    binding,
                    binding
                        .keys
                        .iter()
                        .filter(|candidate| **candidate == key)
                        .count(),
                )
            })
            .filter(|(_, copies)| *copies != 0)
            .collect();
        matches.sort_by_key(|(binding, _)| binding.order);
        let mut results = Vec::new();
        for (binding, copies) in matches {
            let name = binding
                .action
                .to_text()
                .map_err(ApplicationError::DetailedAction)?;
            results.extend(std::iter::repeat_n(name, copies));
        }
        Ok(results)
    }

    pub fn list_action_descriptions(&self) -> Vec<String> {
        let accelerators = self.0.accelerators.borrow();
        accelerators
            .values()
            .filter_map(|binding| binding.action.to_text().ok())
            .collect()
    }

    pub fn add_accelerator(&self, accelerator: &str, action: &str) -> Result<(), ApplicationError> {
        self.set_accels_for_action(action, &[accelerator.to_owned()])
    }

    pub fn add_accelerator_with_target(
        &self,
        accelerator: &str,
        action: &str,
        target: Option<&VariantValue>,
    ) -> Result<(), ApplicationError> {
        let detailed = DetailedActionName::with_target(action, target)
            .and_then(|action| action.to_text())
            .map_err(ApplicationError::DetailedAction)?;
        self.add_accelerator(accelerator, &detailed)
    }

    pub fn remove_accelerator(&self, action: &str) -> Result<(), ApplicationError> {
        let action = Self::accelerator_action(action)?;
        self.remove_accelerator_action(&action)
    }

    fn remove_accelerator_action(
        &self,
        action: &DetailedActionName,
    ) -> Result<(), ApplicationError> {
        let name = Self::accelerator_action_key(action)?;
        let retired = self.0.accelerators.borrow_mut().remove(&name);
        if let Some(retired) = retired {
            self.retire_accelerators(retired);
        }
        self.accelerators_changed(action)
    }

    pub fn remove_accelerator_with_target(
        &self,
        action: &str,
        target: Option<&VariantValue>,
    ) -> Result<(), ApplicationError> {
        let action = DetailedActionName::with_target(action, target)
            .map_err(ApplicationError::DetailedAction)?;
        validate_text(&action.name)?;
        self.remove_accelerator_action(&action)
    }

    pub fn get_app_menu(&self) -> Option<ApplicationMenu> {
        self.0.app_menu.borrow().clone()
    }

    pub fn get_menubar(&self) -> Option<ApplicationMenu> {
        self.0.menubar.borrow().clone()
    }

    // Matches GTK's one-shot accelerator extraction on model assignment. Replacing a model
    // keeps earlier accelerators.
    fn extract_menu_accelerators(&self, menu: &ApplicationMenu) -> Result<(), ApplicationError> {
        for entry in menu.entries() {
            if let (Some(accelerator), ApplicationMenuEntry::NamedAction { action, target, .. }) =
                (entry.accelerator_attribute(), entry.presented_entry().0)
            {
                let value = target
                    .as_deref()
                    .and_then(|target| target.downcast_ref::<VariantValue>());
                if target.is_some() && value.is_none() {
                    return Err(ApplicationError::UnsupportedDetailedTarget);
                }
                self.add_accelerator_with_target(accelerator, action, value)?;
            }
            if let Some(child) = entry.child_model() {
                self.extract_menu_accelerators(child)?;
            }
        }
        Ok(())
    }

    /// gtk_application_set_app_menu/set_menubar on a registered primary: store, extract accels,
    /// re-export at the menus path, rebuild window menubars, then emit changed(property).
    fn set_menu_model(
        &self,
        slot: &RefCell<Option<ApplicationMenu>>,
        menu: Option<ApplicationMenu>,
        property: &'static str,
    ) -> Result<(), ApplicationError> {
        if !self.is_registered() {
            return Err(ApplicationError::NotStarted);
        }
        if self.is_remote() {
            return Err(ApplicationError::StaleOperation);
        }
        let same = match (&menu, &*slot.borrow()) {
            (None, None) => true,
            (Some(next), Some(current)) => next.shares_model_with(current),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let retired = slot.replace(menu.clone());
        drop(retired);
        if let Some(menu) = &menu {
            self.extract_menu_accelerators(menu)?;
        }
        let name = if property == "app-menu" {
            APPLICATION_APP_MENU_NAME
        } else {
            APPLICATION_MENUBAR_NAME
        };
        self.publish_menu(name, menu.as_ref());
        let bodies: Vec<_> = self
            .0
            .windows
            .borrow()
            .iter()
            .filter_map(|entry| entry.body.clone())
            .collect();
        for body in bodies {
            ApplicationWindow(body).update_menubar()?;
        }
        self.0.changed.emit(&property);
        Ok(())
    }

    pub fn set_app_menu(&self, menu: Option<ApplicationMenu>) -> Result<(), ApplicationError> {
        self.set_menu_model(&self.0.app_menu, menu, "app-menu")
    }

    pub fn set_menubar(&self, menu: Option<ApplicationMenu>) -> Result<(), ApplicationError> {
        self.set_menu_model(&self.0.menubar, menu, "menubar")
    }

    /// The app-menu title: an explicitly set application name, else the Name of the
    /// application id's desktop file, else "Application".
    fn app_menu_title(&self) -> String {
        let program = self.0.runtime.display_manager().program().snapshot();
        program
            .application_name
            .or_else(|| self.0.id.as_deref().and_then(desktop_application_name))
            .unwrap_or_else(|| DEFAULT_APP_MENU_TITLE.to_owned())
    }

    pub fn register_menu_resource(&self, menu: ApplicationMenu) -> Result<(), ApplicationError> {
        let id = menu.id().ok_or(ApplicationError::InvalidName)?.to_owned();
        self.0.resources.borrow_mut().insert(id, menu);
        Ok(())
    }

    /// gtk_application_get_menu_by_id: a menu of the automatic gtk/menus.ui, then registered menus.
    pub fn get_menu_by_id(&self, id: &str) -> Option<ApplicationMenu> {
        let automatic = self.0.menus_builder.borrow().as_ref().and_then(|builder| {
            let object = builder.get_object(id)?;
            object.object_ref::<ApplicationMenu>().cloned()
        });
        automatic.or_else(|| {
            self.0
                .resources
                .borrow()
                .values()
                .find_map(|menu| menu.find(id))
        })
    }

    // The first valid query fixes the preference for this shared runtime, as
    // GTK's desktop backend has no change notification for this decision.
    pub fn prefers_app_menu(&self) -> bool {
        if !self.is_started() {
            return false;
        }
        match self.0.runtime.app_menu_preference() {
            Ok(preference) => preference.unwrap_or(false),
            Err(error) => {
                self.store_error(ApplicationError::Settings(error));
                false
            }
        }
    }

    // The dedicated connection survives individual operations. Requests execute
    // in admission order on its worker; polling and callbacks stay on the caller.
    pub fn set_session_policy(
        &self,
        policy: ApplicationSessionPolicy,
    ) -> Result<(), ApplicationError> {
        if self.0.session.borrow().is_some() {
            return Err(ApplicationError::StaleOperation);
        }
        self.0.session_policy.set(policy);
        Ok(())
    }

    fn submit_session(&self, command: SessionCommand) -> Result<(), ApplicationError> {
        if !self.is_started() {
            return Err(ApplicationError::NotStarted);
        }
        let mut session = self.0.session.borrow_mut();
        if session.is_none() {
            let application_id = self.application_id().unwrap_or("").to_owned();
            let client = ApplicationSessionClient::new(application_id, self.0.session_policy.get())
                .map_err(ApplicationError::Session)?;
            *session = Some(client);
        }
        let client = session.as_ref().expect("session client was just created");
        client.submit(command).map_err(ApplicationError::Session)
    }

    fn session_request<T>(
        &self,
        command: impl FnOnce(Arc<SessionCompletion<T>>) -> SessionCommand,
    ) -> Result<ApplicationSessionFuture<T>, ApplicationError> {
        let completion = Arc::new(SessionCompletion::default());
        self.submit_session(command(completion.clone()))?;
        Ok(ApplicationSessionFuture { completion })
    }

    pub fn inhibit(
        &self,
        window: Option<&Window>,
        flags: ApplicationInhibitFlags,
        reason: Option<&str>,
    ) -> Result<ApplicationSessionFuture<u32>, ApplicationError> {
        let reason = reason.unwrap_or("").to_owned();
        if reason.contains('\0') {
            return Err(ApplicationError::InvalidName);
        }
        let native = window.and_then(|window| window.widget().get_window());
        let window = native
            .filter(|native| !native.is_destroyed())
            .map_or(0, |native| native.native_window().id());
        self.session_request(|completion| SessionCommand::Inhibit {
            window,
            flags,
            reason,
            completion,
        })
    }

    pub fn uninhibit(&self, cookie: u32) -> Result<ApplicationSessionFuture<()>, ApplicationError> {
        if cookie == 0 {
            return Err(ApplicationError::InvalidName);
        }
        self.session_request(|completion| SessionCommand::Release { cookie, completion })
    }

    pub fn is_inhibited(
        &self,
        flags: ApplicationInhibitFlags,
    ) -> Result<ApplicationSessionFuture<bool>, ApplicationError> {
        self.session_request(|completion| SessionCommand::Query { flags, completion })
    }

    /// Cookies whose successful inhibit result was dropped unread. They may already have been
    /// released; draining does not alter session state.
    pub fn take_session_orphans(&self) -> Vec<u32> {
        let session = self.0.session.borrow();
        session
            .as_ref()
            .map(|client| lock(&client.orphans).drain(..).collect())
            .unwrap_or_default()
    }

    pub fn get_register_session(&self) -> bool {
        self.0.register_session.get()
    }

    // Like GTK's property, changing this after startup updates the declaration;
    // it does not retroactively register/unregister a running desktop client.
    pub fn set_register_session(&self, register: bool) {
        self.0.register_session.set(register);
        self.0.changed.emit(&"register-session");
    }

    pub fn get_screensaver_active(&self) -> bool {
        self.0.screensaver_active.get()
    }

    pub fn main_loop(&self) -> crate::context::MainLoop {
        self.0.main_loop.clone()
    }

    pub fn quit_requested(&self) -> bool {
        self.0.quit_requested.get()
    }

    pub fn quit(&self) {
        self.0.quit_requested.set(true);
        self.0.main_loop.main_quit();
    }

    /// g_application_run without arguments: registers, then a remote instance forwards
    /// activate and returns once it is written; a primary emits activate and runs its loop.
    pub fn run_main_loop(&self) -> Result<(), ApplicationError> {
        self.register()?;
        self.activate()?;
        if self.is_remote() {
            self.flush();
            return Ok(());
        }
        if !self.quit_requested() {
            self.0.main_loop.main().map_err(ApplicationError::Context)?;
        }
        Ok(())
    }

    /// g_application_run (program name first): command-line locally or via remote CommandLine
    /// with HANDLES_COMMAND_LINE, else activate or open file URIs; a primary then runs its loop.
    pub fn run(&self, arguments: &[String]) -> Result<i32, ApplicationError> {
        if arguments.iter().any(|argument| argument.contains('\0')) {
            return Err(ApplicationError::InvalidName);
        }
        self.register()?;
        let flags = self.get_flags();
        let status = if flags.contains(ApplicationFlags::HANDLES_COMMAND_LINE) {
            if let Some(bus) = self.bus().filter(|bus| bus.remote) {
                return self.remote_command_line(&bus, arguments);
            }
            let command_line = ApplicationCommandLine::local(arguments);
            self.emit_command_line(&command_line)
        } else if arguments.len() <= 1 {
            self.activate()?;
            0
        } else if flags.contains(ApplicationFlags::HANDLES_OPEN) {
            let cwd = std::env::current_dir().unwrap_or_default();
            let uris: Vec<String> = arguments[1..]
                .iter()
                .map(|argument| command_line_uri(argument, &cwd))
                .collect();
            self.open(&uris, "")?;
            0
        } else {
            let program = arguments.first().map_or("", String::as_str);
            eprintln!("{program}: {CANNOT_OPEN_FILES_MESSAGE}");
            COMMAND_LINE_FAILURE_STATUS
        };
        if self.is_remote() {
            self.flush();
            return Ok(status);
        }
        if !self.quit_requested() {
            self.0.main_loop.main().map_err(ApplicationError::Context)?;
        }
        Ok(status)
    }

    /// g_application_command_line: the first command-line handler's status, else the class
    /// handler's; the status becomes the command line's exit status.
    fn emit_command_line(&self, command_line: &ApplicationCommandLine) -> i32 {
        let status = match self.0.command_line.emit_first(command_line) {
            Some(status) => status,
            None => {
                let class = self.0.class.clone();
                class.command_line(self, command_line)
            }
        };
        command_line.set_exit_status(status);
        status
    }

    /// Remote CommandLine: bytestring arguments plus cwd (and environ) platform data; the loop
    /// serves the primary's Print/PrintError calls until the (i) exit status reply arrives.
    fn remote_command_line(
        &self,
        bus: &Rc<ApplicationBus>,
        arguments: &[String],
    ) -> Result<i32, ApplicationError> {
        let send_environment = self
            .get_flags()
            .contains(ApplicationFlags::SEND_ENVIRONMENT);
        let body = vec![
            V::ObjectPath(APPLICATION_COMMAND_LINE_PATH.to_owned()),
            V::Array {
                element_signature: BYTESTRING_SIGNATURE.to_owned(),
                values: arguments
                    .iter()
                    .map(|argument| bytestring(argument))
                    .collect(),
            },
            command_line_platform_data(send_environment),
        ];
        let message = bus.primary_call(BUS_APPLICATION_INTERFACE, "CommandLine", body);
        let (serial, assigned) = mpsc::sync_channel(1);
        bus.command_line_status.set(None);
        bus.worker.submit(BusCommand::Call(message, serial));
        let serial = assigned
            .recv_timeout(crate::desktop_bus::DESKTOP_BUS_TIMEOUT)
            .map_err(|_| ApplicationError::Bus(crate::desktop_bus::DesktopBusError::Closed))?;
        bus.command_line_call.set(Some(serial));
        while bus.command_line_status.get().is_none() {
            self.0.main_loop.main().map_err(ApplicationError::Context)?;
        }
        Ok(bus
            .command_line_status
            .take()
            .unwrap_or(COMMAND_LINE_FAILURE_STATUS))
    }

    fn start_session_monitor(&self) -> Result<(), ApplicationError> {
        let startup_id = std::env::var("DESKTOP_AUTOSTART_ID").unwrap_or_default();
        let weak = self.downgrade();
        let poll = move || {
            let Some(application) = weak.upgrade() else {
                return false;
            };
            let running = application.dispatch_session_events();
            if !running {
                application.0.session_source.set(None);
            }
            running
        };
        let source = self
            .0
            .main_loop
            .timeout_add(APPLICATION_SESSION_UI_POLL_MS, poll)
            .map_err(ApplicationError::Context)?;
        self.0.session_source.set(Some(source));
        if let Err(error) = self.submit_session(SessionCommand::Register { startup_id }) {
            self.0.session_source.set(None);
            self.0.main_loop.source_remove(source);
            return Err(error);
        }
        Ok(())
    }

    /// Apply queued session events on the UI thread; false stops polling.
    fn dispatch_session_events(&self) -> bool {
        let events = self
            .0
            .session
            .borrow()
            .as_ref()
            .map(|session| session.events.clone());
        let Some(events) = events else {
            return false;
        };
        let (pending, closed) = events.drain();
        for event in pending {
            let command = match event {
                SessionEvent::Screensaver(active) => {
                    if self.0.screensaver_active.replace(active) != active {
                        self.0.changed.emit(&"screensaver-active");
                    }
                    None
                }
                SessionEvent::QueryEnd(id) => {
                    self.query_end();
                    Some(SessionCommand::AnswerQuery { id })
                }
                SessionEvent::EndSession(respond) => {
                    Some(SessionCommand::FinishSession { respond })
                }
                SessionEvent::CancelQueries => Some(SessionCommand::CancelQueries),
                SessionEvent::Quit => {
                    self.quit();
                    None
                }
                SessionEvent::Failure(error) => {
                    self.store_error(ApplicationError::Session(error));
                    None
                }
            };
            let finishing = matches!(command, Some(SessionCommand::FinishSession { .. }));
            if let Some(Err(error)) = command.map(|command| self.submit_session(command)) {
                self.store_error(error);
                if finishing {
                    self.quit();
                }
            }
            if self.quit_requested() {
                return false;
            }
        }
        !closed
    }

    pub fn query_end(&self) {
        self.0.class.query_end(self);
        self.0.query_end.emit(&());
    }

    pub fn take_error(&self) -> Option<ApplicationError> {
        self.0.error.borrow_mut().take()
    }

    pub fn connect_window_added(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.0.added.connect(callback)
    }

    pub fn connect_window_removed(&self, callback: impl Fn(&Window) + 'static) -> HandlerId {
        self.0.removed.connect(callback)
    }

    pub fn connect_query_end(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.query_end.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.added.disconnect(id)
            || self.0.removed.disconnect(id)
            || self.0.query_end.disconnect(id)
            || self.0.changed.disconnect(id)
    }

    pub fn downgrade(&self) -> WeakApplication {
        WeakApplication(Rc::downgrade(&self.0))
    }

    pub fn same_application(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

#[derive(Clone)]
pub struct WeakApplication(Weak<ApplicationInner>);

impl WeakApplication {
    pub fn upgrade(&self) -> Option<Application> {
        self.0.upgrade().map(Application)
    }

    pub(crate) fn same_weak(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.0, &other.0)
    }

    pub(crate) fn points_to(&self, inner: &ApplicationInner) -> bool {
        std::ptr::eq(self.0.as_ptr(), inner)
    }
}

const APPLICATION_SESSION_OBSERVATION_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(250);
const APPLICATION_SESSION_UI_POLL_MS: u64 = 100;
const SESSION_DAEMON: &str = "org.freedesktop.DBus";
const SESSION_DAEMON_PATH: &str = "/org/freedesktop/DBus";
const SESSION_START_SUCCESS: u32 = 1;
const SESSION_START_ALREADY_RUNNING: u32 = 2;
const SESSION_GNOME_NAME: &str = "org.gnome.SessionManager";
const SESSION_GNOME_PATH: &str = "/org/gnome/SessionManager";
const SESSION_XFCE_NAME: &str = "org.xfce.SessionManager";
const SESSION_XFCE_PATH: &str = "/org/xfce/SessionManager";
const SESSION_XFCE_INTERFACE: &str = "org.xfce.Session.Manager";
const SESSION_PORTAL_NAME: &str = "org.freedesktop.portal.Desktop";
const SESSION_PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SESSION_PORTAL_INTERFACE: &str = "org.freedesktop.portal.Inhibit";
const SESSION_REQUEST_INTERFACE: &str = "org.freedesktop.portal.Request";
const SESSION_FLATPAK_INFO: &str = "flatpak-info";
const SESSION_GNOME_CLIENT_INTERFACE: &str = "org.gnome.SessionManager.ClientPrivate";
const SESSION_XFCE_CLIENT_INTERFACE: &str = "org.xfce.Session.Client";
const SESSION_SCREENSAVER_NAME: &str = "org.gnome.ScreenSaver";
const SESSION_SCREENSAVER_PATH: &str = "/org/gnome/ScreenSaver";
const SESSION_SCREENSAVER_INTERFACE: &str = "org.gnome.ScreenSaver";
const SESSION_MONITOR_TOKEN: &str = "hex_monitor";
const SESSION_PORTAL_QUERY_END: u32 = 2;
const SESSION_PORTAL_ENDING: u32 = 3;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ApplicationInhibitFlags(u32);

impl ApplicationInhibitFlags {
    pub const LOGOUT: Self = Self(1 << 0);
    pub const SWITCH: Self = Self(1 << 1);
    pub const SUSPEND: Self = Self(1 << 2);
    pub const IDLE: Self = Self(1 << 3);
    pub const ALL: Self = Self(Self::LOGOUT.0 | Self::SWITCH.0 | Self::SUSPEND.0 | Self::IDLE.0);

    pub const fn from_bits(bits: u32) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum ApplicationSessionPolicy {
    #[default]
    Automatic,
    Desktop,
    Portal,
}

#[derive(Debug)]
pub enum ApplicationSessionError {
    Bus(crate::desktop_bus::DesktopBusError),
    NoBackend,
    Closed,
    ThreadSpawn(std::io::Error),
    /// The future was dropped before the worker reached the request.
    CancelledBeforeExecution,
    InvalidReply(&'static str),
    UnknownCookie,
    OwnerChanged {
        expected: String,
        observed: String,
    },
}

impl std::fmt::Display for ApplicationSessionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "application session: {self:?}")
    }
}

impl std::error::Error for ApplicationSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Bus(error) => Some(error),
            Self::ThreadSpawn(error) => Some(error),
            _ => None,
        }
    }
}

impl From<crate::desktop_bus::DesktopBusError> for ApplicationSessionError {
    fn from(error: crate::desktop_bus::DesktopBusError) -> Self {
        Self::Bus(error)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

/// Shared result slot between the session worker and one future. done marks the first
/// finish; abandoned marks a future dropped before taking its result.
struct SessionCompletionState<T> {
    result: Option<Result<T, ApplicationSessionError>>,
    waker: Option<Waker>,
    done: bool,
    abandoned: bool,
}

struct SessionCompletion<T>(Mutex<SessionCompletionState<T>>);

impl<T> Default for SessionCompletion<T> {
    fn default() -> Self {
        Self(Mutex::new(SessionCompletionState {
            result: None,
            waker: None,
            done: false,
            abandoned: false,
        }))
    }
}

impl<T> SessionCompletion<T> {
    fn abandoned(&self) -> bool {
        lock(&self.0).abandoned
    }

    /// Store the first result only, waking the future outside the lock.
    fn finish(&self, result: Result<T, ApplicationSessionError>) {
        let waker = {
            let mut state = lock(&self.0);
            if std::mem::replace(&mut state.done, true) {
                return;
            }
            state.result = Some(result);
            state.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }
}

/// Polling does no I/O; dropped queued requests are skipped, releases continue. Unread inhibitors
/// stay owned (take_session_orphans). Owner change refuses; shutdown releases leases.
pub struct ApplicationSessionFuture<T> {
    completion: Arc<SessionCompletion<T>>,
}

impl<T> std::future::Future for ApplicationSessionFuture<T> {
    type Output = Result<T, ApplicationSessionError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> Poll<Self::Output> {
        let mut state = lock(&self.completion.0);
        if let Some(result) = state.result.take() {
            return Poll::Ready(result);
        }
        state.waker = Some(context.waker().clone());
        Poll::Pending
    }
}

impl<T> Drop for ApplicationSessionFuture<T> {
    fn drop(&mut self) {
        let mut state = lock(&self.completion.0);
        state.abandoned = true;
        state.waker = None;
    }
}

enum SessionCommand {
    Register {
        startup_id: String,
    },
    AnswerQuery {
        id: u64,
    },
    FinishSession {
        respond: bool,
    },
    CancelQueries,
    Inhibit {
        window: u32,
        flags: ApplicationInhibitFlags,
        reason: String,
        completion: Arc<SessionCompletion<u32>>,
    },
    Release {
        cookie: u32,
        completion: Arc<SessionCompletion<()>>,
    },
    Query {
        flags: ApplicationInhibitFlags,
        completion: Arc<SessionCompletion<bool>>,
    },
}

/// A command dropped without execution (worker exit or unwinding) completes as Closed;
/// executed commands already finished, so this is ignored for them.
impl Drop for SessionCommand {
    fn drop(&mut self) {
        let error = ApplicationSessionError::Closed;
        match self {
            Self::Inhibit { completion, .. } => completion.finish(Err(error)),
            Self::Release { completion, .. } => completion.finish(Err(error)),
            Self::Query { completion, .. } => completion.finish(Err(error)),
            _ => {}
        }
    }
}

struct ApplicationSessionClient {
    shutdown: Arc<std::sync::atomic::AtomicBool>,
    events: Arc<SessionEvents>,
    sender: mpsc::Sender<SessionCommand>,
    orphans: Arc<Mutex<VecDeque<u32>>>,
}

impl ApplicationSessionClient {
    fn new(
        application_id: String,
        policy: ApplicationSessionPolicy,
    ) -> Result<Self, ApplicationSessionError> {
        use std::sync::atomic::Ordering;
        let (sender, receiver) = mpsc::channel::<SessionCommand>();
        let orphans = Arc::new(Mutex::new(VecDeque::new()));
        let events = Arc::new(SessionEvents::default());
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut worker = SessionWorker {
            application_id,
            policy,
            endpoint: None,
            cookies: BTreeMap::new(),
            next_cookie: 1,
            orphans: orphans.clone(),
            events: events.clone(),
            monitor: None,
            queries: BTreeMap::new(),
            next_query: 1,
        };
        let stopped = shutdown.clone();
        // Closing the unique connection on exit releases its service-owned inhibitors.
        let run = move || {
            let _exit = SessionEventsExit(worker.events.clone());
            while !stopped.load(Ordering::Acquire) {
                worker.observe_orphans();
                if let Err(error) = worker.poll_monitor() {
                    worker.events.push(SessionEvent::Failure(error));
                    break;
                }
                match receiver.recv_timeout(APPLICATION_SESSION_OBSERVATION_INTERVAL) {
                    Ok(_) if stopped.load(Ordering::Acquire) => break,
                    Ok(command) => worker.execute(&command),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        };
        std::thread::Builder::new()
            .name("hex-application-session".to_owned())
            .spawn(run)
            .map_err(ApplicationSessionError::ThreadSpawn)?;
        Ok(Self {
            sender,
            orphans,
            shutdown,
            events,
        })
    }

    fn submit(&self, command: SessionCommand) -> Result<(), ApplicationSessionError> {
        self.sender
            .send(command)
            .map_err(|_| ApplicationSessionError::Closed)
    }
}

impl Drop for ApplicationSessionClient {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

struct SessionEndpoint {
    connection: DesktopBusConnection,
    owner: String,
    service: &'static str,
    path: &'static str,
    interface: &'static str,
    portal: bool,
}

impl SessionEndpoint {
    /// Fail when the well-known service changed its unique owner since connection.
    fn check_owner(&mut self) -> Result<(), ApplicationSessionError> {
        let observed = self.connection.get_name_owner(self.service)?;
        if observed != self.owner {
            let expected = self.owner.clone();
            return Err(ApplicationSessionError::OwnerChanged { expected, observed });
        }
        Ok(())
    }

    fn call_at(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<V>,
    ) -> Result<BusMessage, ApplicationSessionError> {
        self.check_owner()?;
        session_return(
            self.connection
                .call(&self.owner, path, interface, member, body)?,
        )
    }

    fn call(&mut self, member: &str, body: Vec<V>) -> Result<BusMessage, ApplicationSessionError> {
        self.call_at(self.path, self.interface, member, body)
    }

    /// Call a method whose reply must have an empty body.
    fn call_empty(
        &mut self,
        path: &str,
        interface: &str,
        member: &str,
        body: Vec<V>,
        what: &'static str,
    ) -> Result<(), ApplicationSessionError> {
        let reply = self.call_at(path, interface, member, body)?;
        if reply.body.is_empty() {
            Ok(())
        } else {
            Err(ApplicationSessionError::InvalidReply(what))
        }
    }
}

enum SessionInhibitor {
    Native(u32),
    Portal(String),
}

/// A live inhibitor; completion is kept until its result is taken or abandoned unread.
struct SessionCookie {
    inhibitor: SessionInhibitor,
    completion: Option<Arc<SessionCompletion<u32>>>,
}

struct SessionWorker {
    application_id: String,
    policy: ApplicationSessionPolicy,
    endpoint: Option<SessionEndpoint>,
    cookies: BTreeMap<u32, SessionCookie>,
    next_cookie: u32,
    events: Arc<SessionEvents>,
    monitor: Option<SessionMonitor>,
    queries: BTreeMap<u64, SessionQuery>,
    next_query: u64,
    orphans: Arc<Mutex<VecDeque<u32>>>,
}

fn session_return(message: BusMessage) -> Result<BusMessage, ApplicationSessionError> {
    match message.kind {
        BusMessageKind::MethodReturn => Ok(message),
        BusMessageKind::Error => Err(ApplicationSessionError::Bus(
            crate::desktop_bus::DesktopBusError::RemoteError(Box::new(message)),
        )),
        _ => Err(ApplicationSessionError::InvalidReply(
            "method return required",
        )),
    }
}

/// A one-entry string-keyed variant dictionary ("a{sv}") for portal options.
fn portal_options(key: &str, value: &str) -> V {
    let entry = V::DictEntry(
        Box::new(V::String(key.to_owned())),
        Box::new(V::Variant(Box::new(V::String(value.to_owned())))),
    );
    V::Array {
        element_signature: "{sv}".to_owned(),
        values: vec![entry],
    }
}

/// Resolve the unique owner of name, optionally activating it. Activation is not an ownership
/// lease, so the name is resolved again; later operations keep their owner checks.
fn session_service_owner(
    connection: &mut DesktopBusConnection,
    name: &str,
    activate: bool,
) -> Result<Option<String>, ApplicationSessionError> {
    use crate::desktop_bus::DesktopBusError;
    fn absent(error: &DesktopBusError) -> bool {
        const MISSING: [&str; 2] = [
            "org.freedesktop.DBus.Error.NameHasNoOwner",
            "org.freedesktop.DBus.Error.ServiceUnknown",
        ];
        matches!(error, DesktopBusError::RemoteError(message)
            if message.sender.as_deref() == Some(SESSION_DAEMON)
                && message.error_name.as_deref().is_some_and(|name| MISSING.contains(&name)))
    }
    match connection.get_name_owner(name) {
        Ok(owner) => return Ok(Some(owner)),
        Err(error) if absent(&error) && !activate => return Ok(None),
        Err(error) if absent(&error) => {}
        Err(error) => return Err(error.into()),
    }
    let body = vec![V::String(name.to_owned()), V::U32(0)];
    let reply = connection
        .call(
            SESSION_DAEMON,
            SESSION_DAEMON_PATH,
            SESSION_DAEMON,
            "StartServiceByName",
            body,
        )
        .map_err(ApplicationSessionError::Bus)
        .and_then(session_return);
    let reply = match reply {
        Ok(reply) => reply,
        Err(ApplicationSessionError::Bus(error)) if absent(&error) => return Ok(None),
        Err(error) => return Err(error),
    };
    if !matches!(
        reply.body.as_slice(),
        [V::U32(
            SESSION_START_SUCCESS | SESSION_START_ALREADY_RUNNING
        )]
    ) {
        return Err(ApplicationSessionError::InvalidReply(
            "service activation result",
        ));
    }
    Ok(Some(connection.get_name_owner(name)?))
}

impl SessionWorker {
    fn endpoint(&mut self) -> Result<&mut SessionEndpoint, ApplicationSessionError> {
        self.connect()?;
        Ok(self.endpoint.as_mut().expect("connected session endpoint"))
    }

    /// Connect to the first available GNOME, Xfce or portal service; Portal policy, GTK_USE_PORTAL
    /// or a Flatpak sandbox restrict the choice to the portal, which may be activated.
    fn connect(&mut self) -> Result<(), ApplicationSessionError> {
        if self.endpoint.is_some() {
            return Ok(());
        }
        let mut connection = DesktopBusConnection::connect_session()?;
        let use_portal = std::env::var_os("GTK_USE_PORTAL")
            .is_some_and(|value| value.to_string_lossy().starts_with('1'));
        let flatpak = std::env::var_os("XDG_RUNTIME_DIR").is_some_and(|directory| {
            std::path::PathBuf::from(directory)
                .join(SESSION_FLATPAK_INFO)
                .exists()
        });
        let forced_portal = self.policy == ApplicationSessionPolicy::Portal
            || self.policy == ApplicationSessionPolicy::Automatic && (use_portal || flatpak);
        let candidates = [
            (
                SESSION_GNOME_NAME,
                SESSION_GNOME_PATH,
                SESSION_GNOME_NAME,
                false,
            ),
            (
                SESSION_XFCE_NAME,
                SESSION_XFCE_PATH,
                SESSION_XFCE_INTERFACE,
                false,
            ),
            (
                SESSION_PORTAL_NAME,
                SESSION_PORTAL_PATH,
                SESSION_PORTAL_INTERFACE,
                true,
            ),
        ];
        for (service, path, interface, portal) in candidates {
            if forced_portal && !portal {
                continue;
            }
            if let Some(owner) = session_service_owner(&mut connection, service, portal)? {
                let endpoint = SessionEndpoint {
                    connection,
                    owner,
                    service,
                    path,
                    interface,
                    portal,
                };
                self.endpoint = Some(endpoint);
                return Ok(());
            }
        }
        Err(ApplicationSessionError::NoBackend)
    }

    fn execute(&mut self, command: &SessionCommand) {
        let failure = match command {
            SessionCommand::Register { startup_id } => {
                let result = self.register_monitor(startup_id);
                if result.is_err() {
                    self.monitor = None;
                    self.endpoint = None;
                    self.queries.clear();
                    self.cookies.clear();
                }
                result.err()
            }
            SessionCommand::AnswerQuery { id } => self.answer_query(*id).err(),
            SessionCommand::FinishSession { respond } => {
                self.finish_native_session(*respond);
                None
            }
            SessionCommand::CancelQueries => {
                self.queries.clear();
                None
            }
            SessionCommand::Inhibit {
                window,
                flags,
                reason,
                completion,
            } => {
                let result = if completion.abandoned() {
                    Err(ApplicationSessionError::CancelledBeforeExecution)
                } else {
                    self.inhibit(*window, *flags, reason, completion)
                };
                completion.finish(result);
                None
            }
            SessionCommand::Release { cookie, completion } => {
                completion.finish(self.release(*cookie));
                None
            }
            SessionCommand::Query { flags, completion } => {
                let result = if completion.abandoned() {
                    Err(ApplicationSessionError::CancelledBeforeExecution)
                } else {
                    self.query(*flags)
                };
                completion.finish(result);
                None
            }
        };
        if let Some(error) = failure {
            self.events.push(SessionEvent::Failure(error));
        }
    }

    fn inhibit(
        &mut self,
        window: u32,
        flags: ApplicationInhibitFlags,
        reason: &str,
        completion: &Arc<SessionCompletion<u32>>,
    ) -> Result<u32, ApplicationSessionError> {
        let application_id = self.application_id.clone();
        let endpoint = self.endpoint()?;
        let inhibitor = if endpoint.portal {
            let options = portal_options("reason", reason);
            let body = vec![V::String(String::new()), V::U32(flags.bits()), options];
            let reply = endpoint.call("Inhibit", body)?;
            match reply.body.as_slice() {
                [V::ObjectPath(handle)] if handle != "/" => {
                    SessionInhibitor::Portal(handle.clone())
                }
                _ => {
                    return Err(ApplicationSessionError::InvalidReply(
                        "portal inhibitor handle",
                    ));
                }
            }
        } else {
            let body = vec![
                V::String(application_id),
                V::U32(window),
                V::String(reason.to_owned()),
                V::U32(flags.bits()),
            ];
            let reply = endpoint.call("Inhibit", body)?;
            let [V::U32(remote)] = reply.body.as_slice() else {
                return Err(ApplicationSessionError::InvalidReply(
                    "session inhibitor cookie",
                ));
            };
            let reused = self.cookies.values().any(|record| {
                matches!(&record.inhibitor, SessionInhibitor::Native(known) if known == remote)
            });
            if *remote == 0 || reused {
                return Err(ApplicationSessionError::InvalidReply(
                    "zero or reused live inhibitor cookie",
                ));
            }
            SessionInhibitor::Native(*remote)
        };
        // GTK returns the session manager's own cookie; portal handles get local cookies.
        let cookie = match &inhibitor {
            SessionInhibitor::Native(remote) => *remote,
            SessionInhibitor::Portal(_) => {
                let cookie = self.next_cookie;
                self.next_cookie = cookie.wrapping_add(1).max(1);
                cookie
            }
        };
        let record = SessionCookie {
            inhibitor,
            completion: Some(completion.clone()),
        };
        self.cookies.insert(cookie, record);
        Ok(cookie)
    }

    fn query(&mut self, flags: ApplicationInhibitFlags) -> Result<bool, ApplicationSessionError> {
        let endpoint = self.endpoint()?;
        if endpoint.portal {
            return Ok(false);
        }
        match endpoint
            .call("IsInhibited", vec![V::U32(flags.bits())])?
            .body
            .as_slice()
        {
            [V::Bool(value)] => Ok(*value),
            _ => Err(ApplicationSessionError::InvalidReply(
                "session inhibition query",
            )),
        }
    }

    fn release(&mut self, cookie: u32) -> Result<(), ApplicationSessionError> {
        self.connect()?;
        let endpoint = self.endpoint.as_mut().expect("connected session endpoint");
        let what = "inhibitor release result";
        // GTK hands any nonzero cookie to the session manager, which refuses unknown ones.
        let Some(record) = self.cookies.get(&cookie) else {
            if endpoint.portal {
                return Err(ApplicationSessionError::UnknownCookie);
            }
            let (path, interface) = (endpoint.path, endpoint.interface);
            return endpoint.call_empty(path, interface, "Uninhibit", vec![V::U32(cookie)], what);
        };
        match &record.inhibitor {
            SessionInhibitor::Portal(handle) => {
                endpoint.call_empty(handle, SESSION_REQUEST_INTERFACE, "Close", Vec::new(), what)?
            }
            SessionInhibitor::Native(remote) => {
                let (path, interface) = (endpoint.path, endpoint.interface);
                endpoint.call_empty(path, interface, "Uninhibit", vec![V::U32(*remote)], what)?
            }
        }
        self.cookies.remove(&cookie);
        Ok(())
    }

    /// Stop tracking cookies whose result was taken; report those abandoned unread as orphans.
    fn observe_orphans(&mut self) {
        for (&cookie, record) in &mut self.cookies {
            let Some(completion) = &record.completion else {
                continue;
            };
            let state = lock(&completion.0);
            let (taken, orphan) = (state.result.is_none(), state.abandoned);
            drop(state);
            if orphan && !taken {
                lock(&self.orphans).push_back(cookie);
            }
            if orphan || taken {
                record.completion = None;
            }
        }
    }
}

#[derive(Debug)]
enum SessionEvent {
    Screensaver(bool),
    QueryEnd(u64),
    EndSession(bool),
    CancelQueries,
    Quit,
    Failure(ApplicationSessionError),
}

#[derive(Default)]
struct SessionEventsState {
    pending: VecDeque<SessionEvent>,
    closed: bool,
}

/// Events from the worker to the UI thread; closed once the worker has exited.
#[derive(Default)]
struct SessionEvents(Mutex<SessionEventsState>);

impl SessionEvents {
    fn push(&self, event: SessionEvent) {
        let mut state = lock(&self.0);
        if !state.closed {
            state.pending.push_back(event);
        }
    }

    fn drain(&self) -> (Vec<SessionEvent>, bool) {
        let mut state = lock(&self.0);
        (state.pending.drain(..).collect(), state.closed)
    }
}

struct SessionEventsExit(Arc<SessionEvents>);

impl Drop for SessionEventsExit {
    fn drop(&mut self) {
        lock(&self.0.0).closed = true;
    }
}

#[derive(Clone)]
enum SessionMonitor {
    Native {
        client: Option<String>,
        interface: &'static str,
        screensaver_owner: Option<String>,
    },
    Portal {
        session: String,
        state: u32,
    },
}

enum SessionQuery {
    Native {
        client: String,
        interface: &'static str,
    },
    Portal(String),
}

impl SessionWorker {
    fn register_monitor(&mut self, startup_id: &str) -> Result<(), ApplicationSessionError> {
        if self.monitor.is_some() {
            return Ok(());
        }
        if self.endpoint()?.portal {
            self.register_portal_monitor()?;
        } else {
            self.register_native_client(startup_id)?;
        }
        self.process_pending_session_messages()
    }

    fn register_portal_monitor(&mut self) -> Result<(), ApplicationSessionError> {
        let endpoint = self.endpoint.as_mut().expect("connected session endpoint");
        let sender = endpoint
            .connection
            .unique_name()
            .trim_start_matches(':')
            .replace('.', "_");
        let session =
            format!("/org/freedesktop/portal/desktop/session/{sender}/{SESSION_MONITOR_TOKEN}");
        endpoint.connection.add_match(&format!(
            "type='signal',sender='{}',path='{SESSION_PORTAL_PATH}',\
             interface='{SESSION_PORTAL_INTERFACE}',member='StateChanged'",
            endpoint.owner
        ))?;
        self.monitor = Some(SessionMonitor::Portal { session, state: 0 });
        let options = portal_options("session_handle_token", SESSION_MONITOR_TOKEN);
        let reply = endpoint.call("CreateMonitor", vec![V::String(String::new()), options])?;
        if !matches!(reply.body.as_slice(), [V::ObjectPath(path)] if path != "/") {
            return Err(ApplicationSessionError::InvalidReply(
                "portal monitor request",
            ));
        }
        Ok(())
    }

    /// Track the screensaver when available, then register a native session client.
    fn register_native_client(&mut self, startup_id: &str) -> Result<(), ApplicationSessionError> {
        let endpoint = self.endpoint.as_mut().expect("connected session endpoint");
        let interface = if endpoint.service == SESSION_GNOME_NAME {
            SESSION_GNOME_CLIENT_INTERFACE
        } else {
            SESSION_XFCE_CLIENT_INTERFACE
        };
        let screensaver_owner =
            session_service_owner(&mut endpoint.connection, SESSION_SCREENSAVER_NAME, false)
                .unwrap_or_else(|error| {
                    self.events.push(SessionEvent::Failure(error));
                    None
                });
        let monitor = SessionMonitor::Native {
            client: None,
            interface,
            screensaver_owner: screensaver_owner.clone(),
        };
        self.monitor = Some(monitor);
        if let Some(owner) = screensaver_owner {
            self.observe_screensaver(&owner)?;
        }
        let application_id = self.application_id.clone();
        let endpoint = self.endpoint.as_mut().expect("connected session endpoint");
        let rule = format!(
            "type='signal',sender='{}',interface='{interface}'",
            endpoint.owner
        );
        endpoint.connection.add_match(&rule)?;
        let body = vec![V::String(application_id), V::String(startup_id.to_owned())];
        let reply = endpoint.call("RegisterClient", body)?;
        let client = match reply.body.as_slice() {
            [V::ObjectPath(client)] if client != "/" => client.clone(),
            _ => {
                return Err(ApplicationSessionError::InvalidReply(
                    "registered session client",
                ));
            }
        };
        if let Some(SessionMonitor::Native {
            client: current, ..
        }) = &mut self.monitor
        {
            *current = Some(client);
        }
        Ok(())
    }

    /// Subscribe to ActiveChanged and report the initial screensaver state after any earlier
    /// signals, preserving wire order.
    fn observe_screensaver(&mut self, owner: &str) -> Result<(), ApplicationSessionError> {
        let connection = &mut self
            .endpoint
            .as_mut()
            .expect("connected session endpoint")
            .connection;
        connection.add_match(&format!(
            "type='signal',sender='{owner}',path='{SESSION_SCREENSAVER_PATH}',\
             interface='{SESSION_SCREENSAVER_INTERFACE}',member='ActiveChanged'"
        ))?;
        let reply = connection
            .call(
                owner,
                SESSION_SCREENSAVER_PATH,
                SESSION_SCREENSAVER_INTERFACE,
                "GetActive",
                Vec::new(),
            )
            .map_err(ApplicationSessionError::Bus)
            .and_then(session_return);
        let active = match reply {
            Ok(reply) => match reply.body.as_slice() {
                [V::Bool(active)] => Some(*active),
                _ => {
                    let error = ApplicationSessionError::InvalidReply("initial screensaver state");
                    self.events.push(SessionEvent::Failure(error));
                    None
                }
            },
            Err(error) => {
                self.events.push(SessionEvent::Failure(error));
                return Ok(());
            }
        };
        self.process_pending_session_messages()?;
        if let Some(active) = active {
            self.events.push(SessionEvent::Screensaver(active));
        }
        Ok(())
    }

    fn process_pending_session_messages(&mut self) -> Result<(), ApplicationSessionError> {
        let messages = self
            .endpoint
            .as_mut()
            .map(|endpoint| endpoint.connection.take_pending());
        for message in messages.unwrap_or_default() {
            self.session_message(message)?;
        }
        Ok(())
    }

    fn poll_monitor(&mut self) -> Result<(), ApplicationSessionError> {
        if self.monitor.is_none() {
            return Ok(());
        }
        self.process_pending_session_messages()?;
        loop {
            let connection = &mut self
                .endpoint
                .as_mut()
                .expect("connected monitor")
                .connection;
            let Some(message) = connection.receive(std::time::Duration::ZERO)? else {
                return Ok(());
            };
            self.session_message(message)?;
        }
    }

    fn post_query_end(&mut self, query: SessionQuery) {
        let id = self.next_query;
        self.next_query += 1;
        self.queries.insert(id, query);
        self.events.push(SessionEvent::QueryEnd(id));
    }

    fn answer_query(&mut self, id: u64) -> Result<(), ApplicationSessionError> {
        let Some(query) = self.queries.remove(&id) else {
            return Ok(());
        };
        let endpoint = self
            .endpoint
            .as_mut()
            .ok_or(ApplicationSessionError::Closed)?;
        let what = "query-end response";
        match query {
            SessionQuery::Native { client, interface } => {
                let body = vec![V::Bool(true), V::String(String::new())];
                endpoint.call_empty(&client, interface, "EndSessionResponse", body, what)
            }
            SessionQuery::Portal(session) => {
                let (path, interface) = (endpoint.path, endpoint.interface);
                endpoint.call_empty(
                    path,
                    interface,
                    "QueryEndResponse",
                    vec![V::ObjectPath(session)],
                    what,
                )
            }
        }
    }

    /// Optionally confirm the end of session, unregister the native client and request quit.
    fn finish_native_session(&mut self, respond: bool) {
        let Some(SessionMonitor::Native {
            client: Some(client),
            interface,
            ..
        }) = self.monitor.clone()
        else {
            return;
        };
        self.queries.clear();
        if let Some(endpoint) = &mut self.endpoint {
            let mut results = Vec::new();
            if respond {
                let body = vec![V::Bool(true), V::String(String::new())];
                let what = "end-session response";
                results.push(endpoint.call_empty(
                    &client,
                    interface,
                    "EndSessionResponse",
                    body,
                    what,
                ));
            }
            let (path, manager) = (endpoint.path, endpoint.interface);
            let body = vec![V::ObjectPath(client)];
            let what = "unregister client response";
            results.push(endpoint.call_empty(path, manager, "UnregisterClient", body, what));
            for error in results.into_iter().filter_map(Result::err) {
                self.events.push(SessionEvent::Failure(error));
            }
        }
        if let Some(SessionMonitor::Native { client, .. }) = &mut self.monitor {
            *client = None;
        }
        self.events.push(SessionEvent::Quit);
    }

    fn session_message(&mut self, message: BusMessage) -> Result<(), ApplicationSessionError> {
        if message.kind != BusMessageKind::Signal {
            return Ok(());
        }
        let (Some(endpoint), Some(monitor)) = (&self.endpoint, self.monitor.clone()) else {
            return Ok(());
        };
        let manager_signal = message.sender.as_deref() == Some(endpoint.owner.as_str());
        match monitor {
            SessionMonitor::Native {
                client,
                interface,
                screensaver_owner,
            } => {
                if screensaver_owner.is_some()
                    && message.sender == screensaver_owner
                    && message.path.as_deref() == Some(SESSION_SCREENSAVER_PATH)
                    && message.interface.as_deref() == Some(SESSION_SCREENSAVER_INTERFACE)
                    && message.member.as_deref() == Some("ActiveChanged")
                {
                    return self
                        .screensaver_changed(&message, screensaver_owner.unwrap_or_default());
                }
                let Some(client) = client else {
                    return Ok(());
                };
                if !manager_signal
                    || message.path.as_deref() != Some(client.as_str())
                    || message.interface.as_deref() != Some(interface)
                {
                    return Ok(());
                }
                self.endpoint
                    .as_mut()
                    .expect("connected session endpoint")
                    .check_owner()?;
                let one_u32 = matches!(message.body.as_slice(), [V::U32(_)]);
                let empty = message.body.is_empty();
                match message.member.as_deref() {
                    Some("QueryEndSession") if one_u32 => {
                        self.post_query_end(SessionQuery::Native { client, interface })
                    }
                    Some("CancelEndSession") if empty => {
                        self.events.push(SessionEvent::CancelQueries)
                    }
                    Some("EndSession") if one_u32 => {
                        self.events.push(SessionEvent::EndSession(true))
                    }
                    Some("Stop") if empty => self.events.push(SessionEvent::EndSession(false)),
                    _ => {}
                }
                Ok(())
            }
            SessionMonitor::Portal { session, state } => {
                if !manager_signal
                    || message.path.as_deref() != Some(SESSION_PORTAL_PATH)
                    || message.interface.as_deref() != Some(SESSION_PORTAL_INTERFACE)
                    || message.member.as_deref() != Some("StateChanged")
                {
                    return Ok(());
                }
                self.portal_state_changed(&message, session, state)
            }
        }
    }

    fn screensaver_changed(
        &mut self,
        message: &BusMessage,
        expected: String,
    ) -> Result<(), ApplicationSessionError> {
        let [V::Bool(active)] = message.body.as_slice() else {
            return Err(ApplicationSessionError::InvalidReply("screensaver signal"));
        };
        let connection = &mut self
            .endpoint
            .as_mut()
            .expect("connected screensaver")
            .connection;
        let observed = connection.get_name_owner(SESSION_SCREENSAVER_NAME)?;
        if observed != expected {
            return Err(ApplicationSessionError::OwnerChanged { expected, observed });
        }
        self.events.push(SessionEvent::Screensaver(*active));
        Ok(())
    }

    /// Apply a portal StateChanged signal for this monitor session: screensaver changes and
    /// session-state transitions to query-end or ending.
    fn portal_state_changed(
        &mut self,
        message: &BusMessage,
        session: String,
        state: u32,
    ) -> Result<(), ApplicationSessionError> {
        let [
            V::ObjectPath(observed),
            V::Array {
                element_signature,
                values,
            },
        ] = message.body.as_slice()
        else {
            return Err(ApplicationSessionError::InvalidReply(
                "portal session state",
            ));
        };
        if observed != &session {
            return Ok(());
        }
        self.endpoint
            .as_mut()
            .expect("connected portal monitor")
            .check_owner()?;
        if element_signature != "{sv}" {
            return Err(ApplicationSessionError::InvalidReply(
                "portal state dictionary",
            ));
        }
        let field = |name: &str| {
            values.iter().find_map(|value| match value {
                V::DictEntry(key, value) if matches!(key.as_ref(), V::String(key) if key == name) => {
                    match value.as_ref() {
                        V::Variant(value) => Some(value.as_ref()),
                        _ => None,
                    }
                }
                _ => None,
            })
        };
        if let Some(V::Bool(active)) = field("screensaver-active") {
            self.events.push(SessionEvent::Screensaver(*active));
        }
        let next_state = match field("session-state") {
            Some(V::U32(value)) => *value,
            _ => 0,
        };
        if state == next_state {
            return Ok(());
        }
        if let Some(SessionMonitor::Portal { state, .. }) = &mut self.monitor {
            *state = next_state;
        }
        match next_state {
            SESSION_PORTAL_QUERY_END => self.post_query_end(SessionQuery::Portal(session)),
            SESSION_PORTAL_ENDING => self.events.push(SessionEvent::Quit),
            _ => {}
        }
        Ok(())
    }
}

/// The installed shortcuts overlay; dropping it disconnects its delete handler and destroys it.
struct ApplicationHelpOverlay {
    shortcuts: crate::shortcuts_window::ShortcutsWindow,
    delete_handler: Cell<Option<HandlerId>>,
}

impl Drop for ApplicationHelpOverlay {
    fn drop(&mut self) {
        let widget = self.shortcuts.widget();
        if let Some(handler) = self.delete_handler.take() {
            widget.disconnect_event(handler);
        }
        widget.destroy();
    }
}

struct ApplicationWindowInner {
    runtime: ApplicationRuntime,
    window: Window,
    root: WidgetBox,
    content: Alignment,
    menu: Alignment,
    show_menubar: Cell<bool>,
    help: RefCell<Option<Rc<ApplicationHelpOverlay>>>,
    owner_destroyed: Cell<Option<HandlerId>>,
    overlay_error: RefCell<Option<ApplicationError>>,
    actions: RefCell<BTreeMap<String, Action>>,
    parameter_actions: crate::action::WidgetActionGroup,
    changed: Signal<&'static str>,
    settings_watch: RefCell<Option<(crate::settings::Settings, HandlerId)>>,
}

impl Drop for ApplicationWindowInner {
    fn drop(&mut self) {
        if let Some(handler) = self.owner_destroyed.take() {
            self.window.widget().disconnect_changed(handler);
        }
        if let Some((settings, handler)) = self.settings_watch.get_mut().take() {
            settings.disconnect(handler);
        }
    }
}

#[derive(Clone)]
pub struct ApplicationWindow(Rc<ApplicationWindowInner>);

impl WidgetObject for ApplicationWindow {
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

impl ApplicationWindow {
    /// Build the window with a vertical box holding the menubar slot above the content
    /// alignment, and add it to the started application.
    pub fn new(application: &Application) -> Result<Self, ApplicationError> {
        if !application.is_started() {
            return Err(ApplicationError::NotStarted);
        }
        let runtime = &application.0.runtime;
        let window = Window::with_environment(&runtime.window_environment())?;
        window
            .widget()
            .set_constructed_type("GtkApplicationWindow", "window");
        let root = WidgetBox::new(BoxOrientation::Vertical, APPLICATION_MENU_SPACING);
        let content = Alignment::new(0.0, 0.0, 1.0, 1.0)?;
        let menu = Alignment::new(0.0, 0.0, 1.0, 0.0)?;
        root.add(OwnedWidget::new(menu.clone()))?;
        root.pack_start(OwnedWidget::new(content.clone()), true, true, 0)?;
        window.set_child(Some(&OwnedWidget::new(root.clone())))?;
        let body = Self(Rc::new(ApplicationWindowInner {
            runtime: runtime.clone(),
            window,
            root,
            content,
            menu,
            show_menubar: Cell::new(true),
            help: RefCell::new(None),
            owner_destroyed: Cell::new(None),
            overlay_error: RefCell::new(None),
            actions: RefCell::default(),
            parameter_actions: crate::action::WidgetActionGroup::new(),
            changed: Signal::new(),
            settings_watch: RefCell::new(None),
        }));
        // GTK follows the shell-shows settings to rebuild the combined menubar.
        if let Some(settings) = body.menu_settings()? {
            let weak = Rc::downgrade(&body.0);
            let handler = settings.connect_changed(move |change| {
                if change.name != SHELL_SHOWS_APP_MENU && change.name != SHELL_SHOWS_MENUBAR {
                    return;
                }
                if let Some(owner) = weak.upgrade().map(ApplicationWindow) {
                    if let Err(error) = owner.update_menubar() {
                        owner.store_overlay_error(error);
                    }
                }
            });
            body.0.settings_watch.replace(Some((settings, handler)));
        }
        let weak = Rc::downgrade(&body.0);
        let handler = body.window().widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(inner) = weak.upgrade() {
                    let retired = inner.help.borrow_mut().take();
                    drop(retired);
                }
            }
        })?;
        body.0.owner_destroyed.set(Some(handler));
        {
            let mut bodies = runtime.0.bodies.borrow_mut();
            bodies.retain(|_, body| body.strong_count() != 0);
            bodies.insert(body.window().owner_id(), Rc::downgrade(&body.0));
        }
        let actions = Some(body.0.parameter_actions.clone());
        body.window().widget().insert_action_group("win", actions)?;
        application.add_window(&body.window())?;
        body.update_menubar()?;
        Ok(body)
    }

    pub fn application(&self) -> Option<Application> {
        let owners = self.0.runtime.0.owners.borrow();
        owners
            .get(&self.window().owner_id())
            .and_then(Weak::upgrade)
            .map(Application)
    }

    pub fn window(&self) -> Window {
        self.0.window.clone()
    }

    pub fn content(&self) -> Alignment {
        self.0.content.clone()
    }

    pub fn root(&self) -> WidgetBox {
        self.0.root.clone()
    }

    pub fn get_id(&self) -> u32 {
        self.application()
            .map_or(0, |application| application.window_id(&self.window()))
    }

    pub fn get_show_menubar(&self) -> bool {
        self.0.show_menubar.get()
    }

    pub fn set_show_menubar(&self, show: bool) -> Result<(), ApplicationError> {
        // Terminal destroy: a destroyed window keeps its last value and notifies nothing.
        self.window().widget().ensure_live()?;
        if self.0.show_menubar.replace(show) == show {
            return Ok(());
        }
        self.update_menubar()?;
        self.0.changed.emit(&"show-menubar");
        Ok(())
    }

    /// The window's bound settings, else the default display's.
    fn menu_settings(&self) -> Result<Option<crate::settings::Settings>, ApplicationError> {
        if let Some(settings) = self.window().widget().bound_settings()? {
            return Ok(Some(settings));
        }
        Ok(self
            .0
            .runtime
            .display_manager()
            .get_default_settings()
            .ok()
            .flatten())
    }

    fn shell_setting(&self, name: &str) -> Result<bool, ApplicationError> {
        let Some(settings) = self.menu_settings()? else {
            return Ok(false);
        };
        Ok(matches!(
            settings.get(name),
            Ok(crate::settings::SettingValue::Boolean(true))
        ))
    }

    /// GTK's combined menubar: the app menu as a named submenu unless shell or titlebar show it,
    /// then the menubar unless the shell does; shown with show-menubar and a section.
    fn update_menubar(&self) -> Result<(), ApplicationError> {
        let Some(application) = self.application() else {
            return Ok(());
        };
        let mut sections = Vec::new();
        let app_menu_elsewhere =
            self.shell_setting(SHELL_SHOWS_APP_MENU)? || self.window().titlebar_shows_app_menu();
        if let (false, Some(app_menu)) = (app_menu_elsewhere, application.get_app_menu()) {
            let title = ApplicationMenuItem {
                label: application.app_menu_title(),
                action: None,
                submenu: Some(app_menu),
            };
            sections.push(ApplicationMenuEntry::Section {
                label: None,
                model: ApplicationMenu::new(None, vec![title])?,
            });
        }
        if let (false, Some(menubar)) = (
            self.shell_setting(SHELL_SHOWS_MENUBAR)?,
            application.get_menubar(),
        ) {
            sections.push(ApplicationMenuEntry::Section {
                label: None,
                model: menubar,
            });
        }
        if !self.get_show_menubar() || sections.is_empty() {
            self.0.menu.set_child(None)?;
            self.0.menu.widget().set_visible(false)?;
            return Ok(());
        }
        let combined = ApplicationMenu::from_entries(None, sections)?;
        let menubar = crate::menu::MenuBar::new_from_model(&application.0.menus, &combined)?;
        menubar.widget().show_all()?;
        self.0
            .menu
            .set_child(Some(OwnedWidget::new(menubar.clone())))?;
        self.0.menu.widget().set_visible(true)?;
        menubar.shell().refresh_model_actions()?;
        Ok(())
    }

    pub fn action_group(&self) -> crate::action::WidgetActionGroup {
        self.0.parameter_actions.clone()
    }

    pub fn add_action(&self, action: &Action) -> Result<(), ApplicationError> {
        let name = format!("win.{}", action.get_name());
        action_name(&name)?;
        let retired = self.0.actions.borrow_mut().insert(name, action.clone());
        drop(retired);
        if let Some(application) = self.application() {
            let id = application.window_id(&self.window());
            application.note_exported_action(Some(id), &action.get_name());
        }
        Ok(())
    }

    pub fn get_help_overlay(&self) -> Option<Window> {
        self.0
            .help
            .borrow()
            .as_ref()
            .map(|overlay| overlay.shortcuts.window())
    }

    pub fn get_shortcuts_overlay(&self) -> Option<crate::shortcuts_window::ShortcutsWindow> {
        self.0
            .help
            .borrow()
            .as_ref()
            .map(|overlay| overlay.shortcuts.clone())
    }

    fn store_overlay_error(&self, error: ApplicationError) {
        let retired = self.0.overlay_error.replace(Some(error));
        drop(retired);
    }

    pub fn take_overlay_error(&self) -> Option<ApplicationError> {
        self.0.overlay_error.borrow_mut().take()
    }

    pub fn show_help_overlay(&self) -> Result<(), ApplicationError> {
        let overlay = self.0.help.borrow().clone();
        if let Some(overlay) = overlay {
            overlay.shortcuts.widget().show()?;
        }
        Ok(())
    }

    /// Install a shortcuts overlay (the previous one is destroyed, as in GTK): transient, grouped,
    /// hidden on delete and shown by win.show-help-overlay. Applied steps stay on failure.
    pub fn set_help_overlay(&self, overlay: Option<&Window>) -> Result<(), ApplicationError> {
        self.window().widget().ensure_live()?;
        let shortcuts = match overlay {
            Some(window) => {
                if window.owner_id() == self.window().owner_id() {
                    return Err(ApplicationError::InvalidName);
                }
                let body = window
                    .widget()
                    .capture_typed_owned_body::<crate::shortcuts_window::ShortcutsWindow>()?;
                let shortcuts = body
                    .as_ref()
                    .and_then(|body| {
                        body.downcast_ref::<crate::shortcuts_window::ShortcutsWindow>()
                    })
                    .filter(|shortcuts| shortcuts.window().owner_id() == window.owner_id())
                    .cloned()
                    .ok_or(ApplicationError::InvalidName)?;
                Some(shortcuts)
            }
            None => None,
        };
        let previous = self.0.help.borrow_mut().take();
        drop(previous);
        let Some(shortcuts) = shortcuts else {
            return Ok(());
        };
        let incoming = Rc::new(ApplicationHelpOverlay {
            shortcuts,
            delete_handler: Cell::new(None),
        });
        *self.0.help.borrow_mut() = Some(incoming.clone());
        let native_error = |error| ApplicationError::NativeWindow(Box::new(error));
        let window = incoming.shortcuts.window();
        window
            .configure_owned_presentation(&self.0.runtime.context(), true)
            .map_err(native_error)?;
        window
            .set_transient_for(Some(&self.window()))
            .map_err(|error| ApplicationError::TransientWindow(Box::new(error)))?;
        // Independent Rust window scopes have no implicit process-global group.
        // Associating an ungrouped overlay joins the application's actual scope.
        let parent_group = self.window().get_group();
        if !window.has_group() && !window.get_group().same_group(&parent_group) {
            parent_group
                .add_window(&window)
                .map_err(|error| native_error(crate::window::WindowNativeError::Group(error)))?;
            window.retry_owned_presentation().map_err(native_error)?;
        }
        incoming
            .shortcuts
            .set_window(Some(&self.window()))
            .map_err(|error| ApplicationError::ShortcutOverlay(Box::new(error)))?;
        let weak = Rc::downgrade(&self.0);
        let handler = window.widget().connect_specific_event(
            crate::widget::WidgetEventKind::Delete,
            move |event| {
                event.widget.hide_on_delete().unwrap_or_else(|error| {
                    if let Some(inner) = weak.upgrade() {
                        ApplicationWindow(inner)
                            .store_overlay_error(ApplicationError::Widget(error));
                    }
                    false
                })
            },
        )?;
        incoming.delete_handler.set(Some(handler));
        let existing = self
            .0
            .parameter_actions
            .action_info("show-help-overlay")
            .is_some()
            || self
                .0
                .actions
                .borrow()
                .contains_key("win.show-help-overlay");
        if !existing {
            let weak = Rc::downgrade(&self.0);
            self.0.parameter_actions.add_action_with_state(
                "show-help-overlay",
                true,
                crate::action::WidgetActionParameter::None,
                None,
                Rc::new(move |_| {
                    let Some(owner) = weak.upgrade().map(ApplicationWindow) else {
                        return Ok(());
                    };
                    owner.show_help_overlay().map_err(|error| {
                        owner.store_overlay_error(error);
                        ActionError::ProxyConstructionFailed
                    })
                }),
            )?;
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }
}

/// Number of per-display debug flag slots, as in GTK.
pub const MAX_GTK_DEBUG_DISPLAYS: usize = 4;

#[derive(Default)]
struct RuntimeDebugSlot {
    display: Option<crate::gdk_desktop::GdkDisplay>,
    flags: u32,
}

struct RuntimeDebug {
    manager: crate::gdk_desktop::GdkNativeDisplayManager,
    slots: RefCell<[RuntimeDebugSlot; MAX_GTK_DEBUG_DISPLAYS]>,
}

impl ApplicationRuntime {
    /// g_resources_register for this runtime's applications; later bundles are searched first.
    pub fn register_resources(&self, resources: crate::builder::BuilderResources) {
        self.resource_registry().register(resources.clone());
        self.0.resources.borrow_mut().insert(0, resources);
    }

    /// The resource registry this runtime registers into: the thread's, which CSS url(),
    /// resource @import, load_from_resource and resource icon paths read.
    pub fn resource_registry(&self) -> crate::resource_registry::ResourceRegistry {
        crate::resource_registry::ResourceRegistry::get_default()
    }

    /// g_resources_get_info for a UI resource: the most recent bundle that holds path.
    pub(crate) fn resource_bundle(&self, path: &str) -> Option<crate::builder::BuilderResources> {
        self.0
            .resources
            .borrow()
            .iter()
            .find(|resources| resources.get(path).is_some())
            .cloned()
    }

    pub fn with_context(
        manager: &crate::gdk_desktop::GdkNativeDisplayManager,
        context: crate::context::MainContext,
    ) -> Self {
        Self(Rc::new(RuntimeInner::new(manager.clone(), context)))
    }

    pub fn with_display_manager(manager: &crate::gdk_desktop::GdkNativeDisplayManager) -> Self {
        Self::with_context(manager, crate::context::MainContext::new())
    }

    pub fn window_environment(&self) -> crate::window_group::WindowEnvironment {
        self.0.window_environment.clone()
    }

    pub fn context(&self) -> crate::context::MainContext {
        self.0.context.clone()
    }

    /// The default loop gtk_main runs; its sources also run in plain context iterations.
    pub fn main_loop(&self) -> crate::context::MainLoop {
        self.0.main_loop.clone()
    }

    /// The event runtime that receives this runtime's automatically created native windows.
    pub fn event_runtime(&self) -> Option<crate::context::EventRuntime> {
        self.0
            .window_environment
            .native_services()
            .map(|services| services.events)
    }

    fn app_menu_preference(&self) -> Result<Option<bool>, crate::settings::SettingsError> {
        use crate::settings::{SettingValue, SettingsError};
        if let Some(value) = self.0.app_menu_preference.get() {
            return Ok(Some(value));
        }
        let Some(settings) = self.0.debug.manager.get_default_settings()? else {
            return Ok(None);
        };
        let boolean = |name| match settings.get(name)? {
            SettingValue::Boolean(value) => Ok(value),
            _ => Err(SettingsError::InvalidValue),
        };
        let preference =
            boolean("gtk-shell-shows-app-menu")? && !boolean("gtk-shell-shows-menubar")?;
        self.0.app_menu_preference.set(Some(preference));
        Ok(Some(preference))
    }

    pub fn legacy_style_defaults(&self) -> crate::legacy_style::LegacyStyleDefaults {
        self.0.legacy_styles.clone()
    }

    pub fn display_manager(&self) -> crate::gdk_desktop::GdkNativeDisplayManager {
        self.0.debug.manager.clone()
    }

    fn default_display(&self) -> Option<crate::gdk_desktop::GdkDisplay> {
        self.0
            .debug
            .manager
            .get_default_display()
            .map(|display| display.identity())
    }

    pub fn get_debug_flags(&self) -> u32 {
        self.get_display_debug_flags(self.default_display().as_ref())
    }

    pub fn get_display_debug_flags(&self, display: Option<&crate::gdk_desktop::GdkDisplay>) -> u32 {
        let slots = self.0.debug.slots.borrow();
        slots
            .iter()
            .find(|slot| slot.display.as_ref() == display)
            .map_or(0, |slot| slot.flags)
    }

    // Raw diagnostic bits are opaque. As in GTK, four display slots keep flags; a fifth unknown
    // display stays zero. None is the pre-display slot, not all displays.
    pub fn set_debug_flags(&self, flags: u32) {
        self.set_display_debug_flags(self.default_display().as_ref(), flags);
    }

    pub fn set_display_debug_flags(
        &self,
        display: Option<&crate::gdk_desktop::GdkDisplay>,
        flags: u32,
    ) {
        let mut slots = self.0.debug.slots.borrow_mut();
        for slot in slots.iter_mut() {
            if slot.display.is_none() {
                slot.display = display.cloned();
            }
            if slot.display.as_ref() == display {
                slot.flags = flags;
                return;
            }
        }
    }
}

pub fn get_debug_flags(runtime: &ApplicationRuntime) -> u32 {
    runtime.get_debug_flags()
}

pub fn set_debug_flags(runtime: &ApplicationRuntime, flags: u32) {
    runtime.set_debug_flags(flags);
}

/// GDesktopAppInfo's name for an application id: the first id.desktop under the XDG data home
/// and data directories, its Desktop Entry Name localized by the message locale variants.
fn desktop_application_name(id: &str) -> Option<String> {
    let home = std::env::var_os("XDG_DATA_HOME")
        .filter(|value| !value.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::Path::new(&home).join(".local/share"))
        });
    let system = std::env::var("XDG_DATA_DIRS")
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_XDG_DATA_DIRS.to_owned());
    let file = format!("{id}{DESKTOP_FILE_SUFFIX}");
    let text = home
        .into_iter()
        .chain(
            system
                .split(':')
                .filter(|dir| !dir.is_empty())
                .map(Into::into),
        )
        .find_map(|dir| std::fs::read_to_string(dir.join("applications").join(&file)).ok())?;
    let mut in_group = false;
    let mut names = BTreeMap::new();
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_group = line == DESKTOP_ENTRY_GROUP;
            continue;
        }
        let Some((key, value)) = line.split_once('=').filter(|_| in_group) else {
            continue;
        };
        let key = key.trim();
        if let Some(locale) = key
            .strip_prefix(DESKTOP_ENTRY_NAME_KEY)
            .and_then(|rest| rest.strip_prefix('['))
            .and_then(|rest| rest.strip_suffix(']'))
        {
            names.insert(Some(locale.to_owned()), value.trim().to_owned());
        } else if key == DESKTOP_ENTRY_NAME_KEY {
            names.insert(None, value.trim().to_owned());
        }
    }
    message_locale_variants()
        .into_iter()
        .map(Some)
        .chain(std::iter::once(None))
        .find_map(|locale| names.get(&locale).cloned())
}

/// GLib's lookup order for the message locale: lang_COUNTRY@modifier, lang_COUNTRY,
/// lang@modifier, then lang, with any .encoding removed.
fn message_locale_variants() -> Vec<String> {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let (base, modifier) = match locale.split_once('@') {
        Some((base, modifier)) => (base, Some(modifier)),
        None => (locale.as_str(), None),
    };
    let base = base.split('.').next().unwrap_or_default();
    let language = base.split('_').next().unwrap_or_default();
    let mut variants = Vec::new();
    if language.is_empty() {
        return variants;
    }
    let mut push = |value: String| {
        if !variants.contains(&value) {
            variants.push(value);
        }
    };
    if let Some(modifier) = modifier {
        push(format!("{base}@{modifier}"));
    }
    push(base.to_owned());
    if let Some(modifier) = modifier {
        push(format!("{language}@{modifier}"));
    }
    push(language.to_owned());
    variants
}

const BUS_APPLICATION_INTERFACE: &str = "org.gtk.Application";
const BUS_FREEDESKTOP_APPLICATION_INTERFACE: &str = "org.freedesktop.Application";
const BUS_ACTIONS_INTERFACE: &str = "org.gtk.Actions";
const BUS_MENUS_INTERFACE: &str = "org.gtk.Menus";
const BUS_PEER_INTERFACE: &str = "org.freedesktop.DBus.Peer";
const BUS_ERROR_UNKNOWN_METHOD: &str = "org.freedesktop.DBus.Error.UnknownMethod";
const BUS_ERROR_UNKNOWN_OBJECT: &str = "org.freedesktop.DBus.Error.UnknownObject";
const BUS_ERROR_INVALID_ARGS: &str = "org.freedesktop.DBus.Error.InvalidArgs";
const BUS_ERROR_NOT_SUPPORTED: &str = "org.freedesktop.DBus.Error.NotSupported";
const BUS_ERROR_FAILED: &str = "org.freedesktop.DBus.Error.Failed";
const BUS_NAME_FLAG_ALLOW_REPLACEMENT: u32 = 0x1;
const BUS_NAME_FLAG_REPLACE_EXISTING: u32 = 0x2;
const BUS_NAME_FLAG_DO_NOT_QUEUE: u32 = 0x4;
const BUS_NAME_REPLY_EXISTS: u32 = 3;
const BUS_MACHINE_ID_PATHS: [&str; 2] = ["/etc/machine-id", "/var/lib/dbus/machine-id"];
const APPLICATION_ANONYMOUS_PATH: &str = "/org/gtk/Application/anonymous";
const APPLICATION_MENUS_PATH: &str = "/menus/";
const APPLICATION_WINDOW_PATH: &str = "/window/";
/// The object a remote instance exports for the primary's Print and PrintError calls.
const APPLICATION_COMMAND_LINE_PATH: &str = "/org/gtk/Application/CommandLine";
const BUS_COMMAND_LINE_INTERFACE: &str = "org.gtk.private.CommandLine";
const BYTESTRING_SIGNATURE: &str = "ay";
const PLATFORM_CWD_KEY: &str = "cwd";
const PLATFORM_ENVIRON_KEY: &str = "environ";
const COMMAND_LINE_FAILURE_STATUS: i32 = 1;
const COMMAND_LINE_UNHANDLED_WARNING: &str = "Your application claims to support custom command \
line handling but does not implement g_application_command_line() and has no handlers \
connected to the 'command-line' signal.";
const CANNOT_OPEN_FILES_MESSAGE: &str = "This application can not open files.";
const RESOURCE_ICONS_SUFFIX: &str = "/icons/";
const RESOURCE_MENUS_SUFFIX: &str = "/gtk/menus.ui";
const RESOURCE_HELP_OVERLAY_SUFFIX: &str = "/gtk/help-overlay.ui";
const HELP_OVERLAY_OBJECT: &str = "help_overlay";
const HELP_OVERLAY_ACTION: &str = "win.show-help-overlay";
const HELP_OVERLAY_ACCELERATORS: [&str; 2] = ["<Primary>F1", "<Primary>question"];
const APPLICATION_APP_MENU_NAME: &str = "appmenu";
const APPLICATION_MENUBAR_NAME: &str = "menubar";
const MAX_APPLICATION_ID_BYTES: usize = 255;
const APPLICATION_BUS_UI_POLL_MS: u64 = 20;
const APPLICATION_BUS_RECEIVE_INTERVAL: std::time::Duration = std::time::Duration::from_millis(20);
const PLATFORM_STARTUP_ID_KEY: &str = "desktop-startup-id";
const STARTUP_ID_ENVIRONMENT: &str = "DESKTOP_STARTUP_ID";
const MENU_LINK_SECTION: &str = ":section";
const MENU_LINK_SUBMENU: &str = ":submenu";
const ACTION_EVENT_ADDED: u8 = 1 << 0;
const ACTION_EVENT_REMOVED: u8 = 1 << 1;
const ACTION_EVENT_ENABLED: u8 = 1 << 2;
const ACTION_EVENT_STATE: u8 = 1 << 3;
const X11_APPLICATION_ID_PROPERTY: &[u8] = b"_GTK_APPLICATION_ID";
const X11_UNIQUE_BUS_NAME_PROPERTY: &[u8] = b"_GTK_UNIQUE_BUS_NAME";
const X11_APPLICATION_PATH_PROPERTY: &[u8] = b"_GTK_APPLICATION_OBJECT_PATH";
const X11_WINDOW_PATH_PROPERTY: &[u8] = b"_GTK_WINDOW_OBJECT_PATH";
const X11_APP_MENU_PATH_PROPERTY: &[u8] = b"_GTK_APP_MENU_OBJECT_PATH";
const X11_MENUBAR_PATH_PROPERTY: &[u8] = b"_GTK_MENUBAR_OBJECT_PATH";

/// GApplicationFlags with the gioenums.h bit values.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ApplicationFlags(u32);

impl ApplicationFlags {
    pub const NONE: Self = Self(0);
    pub const IS_SERVICE: Self = Self(1 << 0);
    pub const IS_LAUNCHER: Self = Self(1 << 1);
    pub const HANDLES_OPEN: Self = Self(1 << 2);
    pub const HANDLES_COMMAND_LINE: Self = Self(1 << 3);
    pub const SEND_ENVIRONMENT: Self = Self(1 << 4);
    pub const NON_UNIQUE: Self = Self(1 << 5);
    pub const CAN_OVERRIDE_APP_ID: Self = Self(1 << 6);
    pub const ALLOW_REPLACEMENT: Self = Self(1 << 7);
    pub const REPLACE: Self = Self(1 << 8);

    pub const fn from_bits(bits: u32) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

/// g_application_id_is_valid: a well-known D-Bus name of at most 255 bytes with two or more
/// nonempty elements of ASCII letters, digits, '_' and '-', no element starting with a digit.
pub fn application_id_is_valid(id: &str) -> bool {
    if id.is_empty() || id.len() > MAX_APPLICATION_ID_BYTES {
        return false;
    }
    let elements: Vec<&str> = id.split('.').collect();
    elements.len() >= 2
        && elements.iter().all(|element| {
            element
                .bytes()
                .next()
                .is_some_and(|first| !first.is_ascii_digit())
                && element
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
        })
}

/// GLib's object path for an application id: "/" + id with '.' as '/' and '-' as '_'.
pub fn application_object_path(id: Option<&str>) -> String {
    match id {
        None => APPLICATION_ANONYMOUS_PATH.to_owned(),
        Some(id) => format!("/{}", id.replace('.', "/").replace('-', "_")),
    }
}

/// Files of an open request as URIs, with the request hint ("" when none).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApplicationOpenRequest {
    pub uris: Vec<String>,
    pub hint: String,
}

fn variant_to_bus(value: &VariantValue) -> Option<V> {
    use crate::variant::{VariantBasicType, VariantType};
    let all = |values: &[VariantValue]| values.iter().map(variant_to_bus).collect::<Option<_>>();
    Some(match value {
        VariantValue::Boolean(value) => V::Bool(*value),
        VariantValue::Byte(value) => V::Byte(*value),
        VariantValue::Int16(value) => V::I16(*value),
        VariantValue::Uint16(value) => V::U16(*value),
        VariantValue::Int32(value) => V::I32(*value),
        VariantValue::Uint32(value) => V::U32(*value),
        VariantValue::Int64(value) => V::I64(*value),
        VariantValue::Uint64(value) => V::U64(*value),
        VariantValue::Double(value) => V::Double(*value),
        VariantValue::String(value) => V::String(value.clone()),
        VariantValue::ObjectPath(value) => V::ObjectPath(value.clone()),
        VariantValue::Signature(value) => V::Signature(value.clone()),
        VariantValue::Array {
            element_type: VariantType::Basic(VariantBasicType::Byte),
            values,
        } => V::ByteArray(
            values
                .iter()
                .map(|value| match value {
                    VariantValue::Byte(byte) => Some(*byte),
                    _ => None,
                })
                .collect::<Option<_>>()?,
        ),
        VariantValue::Array {
            element_type,
            values,
        } => V::Array {
            element_signature: element_type.signature(),
            values: all(values)?,
        },
        VariantValue::Tuple(fields) if !fields.is_empty() => V::Struct(all(fields)?),
        VariantValue::DictEntry(key, value) => V::DictEntry(
            Box::new(variant_to_bus(key)?),
            Box::new(variant_to_bus(value)?),
        ),
        VariantValue::Variant(value) => V::Variant(Box::new(variant_to_bus(value)?)),
        VariantValue::Tuple(_) | VariantValue::Handle(_) | VariantValue::Maybe { .. } => {
            return None;
        }
    })
    .filter(|value| value.signature().is_ok())
}

fn bus_to_variant(value: &V) -> Option<VariantValue> {
    use crate::variant::{VariantBasicType, VariantType};
    let all = |values: &[V]| values.iter().map(bus_to_variant).collect::<Option<_>>();
    Some(match value {
        V::Bool(value) => VariantValue::Boolean(*value),
        V::Byte(value) => VariantValue::Byte(*value),
        V::I16(value) => VariantValue::Int16(*value),
        V::U16(value) => VariantValue::Uint16(*value),
        V::I32(value) => VariantValue::Int32(*value),
        V::U32(value) => VariantValue::Uint32(*value),
        V::I64(value) => VariantValue::Int64(*value),
        V::U64(value) => VariantValue::Uint64(*value),
        V::Double(value) => VariantValue::Double(*value),
        V::String(value) => VariantValue::String(value.clone()),
        V::ObjectPath(value) => VariantValue::ObjectPath(value.clone()),
        V::Signature(value) => VariantValue::Signature(value.clone()),
        V::ByteArray(bytes) => VariantValue::Array {
            element_type: VariantType::Basic(VariantBasicType::Byte),
            values: bytes.iter().copied().map(VariantValue::Byte).collect(),
        },
        V::Array {
            element_signature,
            values,
        } => VariantValue::Array {
            element_type: VariantType::parse(element_signature).ok()?,
            values: all(values)?,
        },
        V::Struct(fields) => VariantValue::Tuple(all(fields)?),
        V::DictEntry(key, value) => VariantValue::DictEntry(
            Box::new(bus_to_variant(key)?),
            Box::new(bus_to_variant(value)?),
        ),
        V::Variant(value) => VariantValue::Variant(Box::new(bus_to_variant(value)?)),
    })
}

fn bus_strings(values: &[V]) -> Vec<String> {
    values
        .iter()
        .filter_map(|value| match value {
            V::String(text) => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn string_array(values: Vec<String>) -> V {
    V::Array {
        element_signature: "s".to_owned(),
        values: values.into_iter().map(V::String).collect(),
    }
}

fn vardict(entries: Vec<(String, V)>) -> V {
    V::Array {
        element_signature: "{sv}".to_owned(),
        values: entries
            .into_iter()
            .map(|(key, value)| {
                V::DictEntry(
                    Box::new(V::String(key)),
                    Box::new(V::Variant(Box::new(value))),
                )
            })
            .collect(),
    }
}

fn vardict_lookup<'a>(dictionary: &'a V, key: &str) -> Option<&'a V> {
    let V::Array { values, .. } = dictionary else {
        return None;
    };
    values.iter().find_map(|entry| match entry {
        V::DictEntry(name, value) if matches!(name.as_ref(), V::String(name) if name == key) => {
            match value.as_ref() {
                V::Variant(value) => Some(value.as_ref()),
                _ => None,
            }
        }
        _ => None,
    })
}

/// GtkApplication's add_platform_data: the launcher's DESKTOP_STARTUP_ID, if valid UTF-8.
/// g_application_constructed: "/" then the application id with every dot made a slash.
fn default_resource_base_path(id: &str) -> String {
    format!("/{}", id.replace('.', "/"))
}

/// A GVariant bytestring: the text's bytes with the terminating NUL.
fn bytestring(text: &str) -> V {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    V::ByteArray(bytes)
}

fn bytestring_text(value: &V) -> Option<String> {
    let V::ByteArray(bytes) = value else {
        return None;
    };
    let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
    Some(String::from_utf8_lossy(bytes).into_owned())
}

fn process_environment() -> Vec<String> {
    std::env::vars()
        .map(|(key, value)| format!("{key}={value}"))
        .collect()
}

/// The CommandLine platform data: the startup id, the cwd and, with SEND_ENVIRONMENT, environ.
fn command_line_platform_data(send_environment: bool) -> V {
    let mut entries = application_platform_entries();
    if let Ok(cwd) = std::env::current_dir() {
        entries.push((
            PLATFORM_CWD_KEY.to_owned(),
            bytestring(&cwd.to_string_lossy()),
        ));
    }
    if send_environment {
        let environ = V::Array {
            element_signature: BYTESTRING_SIGNATURE.to_owned(),
            values: process_environment()
                .iter()
                .map(|text| bytestring(text))
                .collect(),
        };
        entries.push((PLATFORM_ENVIRON_KEY.to_owned(), environ));
    }
    vardict(entries)
}

/// g_file_new_for_commandline_arg as a URI: text with a URI scheme is kept, a path is made
/// absolute against cwd and becomes a file URI.
fn command_line_uri(argument: &str, cwd: &std::path::Path) -> String {
    let mut characters = argument.chars();
    let scheme = characters
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && argument.split_once(':').is_some_and(|(scheme, _)| {
            scheme
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
        });
    if scheme {
        return argument.to_owned();
    }
    let path = cwd.join(argument);
    crate::file_chooser::FileLocation::from_path(&path)
        .map(|location| location.uri().to_owned())
        .unwrap_or_else(|_| argument.to_owned())
}

/// Where a remote command line's output goes: the invoking instance's command-line object.
struct CommandLineRemote {
    bus: Weak<ApplicationBus>,
    sender: String,
    path: String,
}

struct CommandLineInner {
    arguments: Vec<String>,
    cwd: Option<String>,
    environ: Vec<String>,
    remote: Option<CommandLineRemote>,
    exit_status: Cell<i32>,
}

/// GApplicationCommandLine: one invocation's arguments, working directory and environment. A
/// remote one, received through CommandLine, prints through the invoking instance.
#[derive(Clone)]
pub struct ApplicationCommandLine(Rc<CommandLineInner>);

impl ApplicationCommandLine {
    fn local(arguments: &[String]) -> Self {
        Self(Rc::new(CommandLineInner {
            arguments: arguments.to_vec(),
            cwd: std::env::current_dir()
                .ok()
                .map(|cwd| cwd.to_string_lossy().into_owned()),
            environ: process_environment(),
            remote: None,
            exit_status: Cell::new(0),
        }))
    }

    fn from_bus(arguments: &[V], platform: &V, remote: CommandLineRemote) -> Self {
        let environ = match vardict_lookup(platform, PLATFORM_ENVIRON_KEY) {
            Some(V::Array { values, .. }) => values.iter().filter_map(bytestring_text).collect(),
            _ => Vec::new(),
        };
        Self(Rc::new(CommandLineInner {
            arguments: arguments.iter().filter_map(bytestring_text).collect(),
            cwd: vardict_lookup(platform, PLATFORM_CWD_KEY).and_then(bytestring_text),
            environ,
            remote: Some(remote),
            exit_status: Cell::new(0),
        }))
    }

    pub fn get_arguments(&self) -> Vec<String> {
        self.0.arguments.clone()
    }

    pub fn get_cwd(&self) -> Option<String> {
        self.0.cwd.clone()
    }

    /// The invoking environment; a remote one is empty unless it sent SEND_ENVIRONMENT data.
    pub fn get_environ(&self) -> Vec<String> {
        self.0.environ.clone()
    }

    pub fn getenv(&self, name: &str) -> Option<String> {
        self.0.environ.iter().find_map(|variable| {
            let (key, value) = variable.split_once('=')?;
            (key == name).then(|| value.to_owned())
        })
    }

    pub fn get_is_remote(&self) -> bool {
        self.0.remote.is_some()
    }

    pub fn get_exit_status(&self) -> i32 {
        self.0.exit_status.get()
    }

    pub fn set_exit_status(&self, status: i32) {
        self.0.exit_status.set(status);
    }

    /// g_application_command_line_print: local standard output, or Print on the invoker.
    pub fn print(&self, text: &str) {
        self.output("Print", text, false);
    }

    /// g_application_command_line_printerr: local standard error, or PrintError on the invoker.
    pub fn printerr(&self, text: &str) {
        self.output("PrintError", text, true);
    }

    fn output(&self, member: &str, text: &str, error: bool) {
        let Some(remote) = &self.0.remote else {
            if error {
                eprint!("{text}");
            } else {
                print!("{text}");
            }
            return;
        };
        let Some(bus) = remote.bus.upgrade() else {
            return;
        };
        let mut message =
            BusMessage::new(BusMessageKind::MethodCall, vec![V::String(text.to_owned())]);
        message.flags = crate::desktop_bus::BUS_NO_REPLY_EXPECTED;
        message.destination = Some(remote.sender.clone());
        message.path = Some(remote.path.clone());
        message.interface = Some(BUS_COMMAND_LINE_INTERFACE.to_owned());
        message.member = Some(member.to_owned());
        bus.worker.submit(BusCommand::Send(message));
    }
}

fn application_platform_data() -> V {
    vardict(application_platform_entries())
}

fn application_platform_entries() -> Vec<(String, V)> {
    let mut entries = Vec::new();
    if let Ok(startup_id) = std::env::var(STARTUP_ID_ENVIRONMENT) {
        if !startup_id.contains('\0') {
            entries.push((PLATFORM_STARTUP_ID_KEY.to_owned(), V::String(startup_id)));
        }
    }
    entries
}

/// g_icon_serialize forms: ('themed', <as>), ('file', <uri>) and ('bytes', <ay>).
fn serialize_menu_icon(icon: &ImageGicon) -> Option<V> {
    let (kind, value) = match icon {
        ImageGicon::Themed(names) => (
            "themed",
            string_array(names.iter().map(|name| name.to_string()).collect()),
        ),
        ImageGicon::File(path) => {
            let location = crate::file_chooser::FileLocation::from_path(path).ok()?;
            ("file", V::String(location.uri().to_owned()))
        }
        ImageGicon::Bytes { bytes, .. } => ("bytes", V::ByteArray(bytes.to_vec())),
        ImageGicon::Custom(_) => return None,
    };
    Some(V::Struct(vec![
        V::String(kind.to_owned()),
        V::Variant(Box::new(value)),
    ]))
}

/// The GMenuModel attributes of one entry, as GMenu stores them for gmenuexporter.
fn menu_entry_attributes(
    entry: &ApplicationMenuEntry,
    legacy: &BTreeMap<String, Action>,
) -> Vec<(String, V)> {
    let mut attributes = Vec::new();
    let (inner, icon) = entry.presented_entry();
    let mut push = |name: &str, value: V| attributes.push((name.to_owned(), value));
    match inner {
        ApplicationMenuEntry::Item(item) => {
            push("label", V::String(item.label.clone()));
            if let Some(action) = &item.action {
                let name = format!("app.{}", action.get_name());
                if legacy.contains_key(&name) {
                    push("action", V::String(name));
                }
            }
        }
        ApplicationMenuEntry::NamedAction {
            label,
            action,
            target,
            hidden_when,
            ..
        } => {
            push("label", V::String(label.clone()));
            push("action", V::String(action.clone()));
            let target = target
                .as_deref()
                .and_then(|target| target.downcast_ref::<VariantValue>())
                .and_then(variant_to_bus);
            if let Some(target) = target {
                push("target", target);
            }
            match hidden_when {
                ApplicationMenuHideWhen::Never => {}
                ApplicationMenuHideWhen::ActionMissing => {
                    push("hidden-when", V::String("action-missing".to_owned()));
                }
                ApplicationMenuHideWhen::ActionDisabled => {
                    push("hidden-when", V::String("action-disabled".to_owned()));
                }
            }
        }
        ApplicationMenuEntry::Section { label, .. } => {
            if let Some(label) = label {
                push("label", V::String(label.clone()));
            }
        }
        _ => {}
    }
    if let Some(icon) = icon.and_then(|icon| serialize_menu_icon(icon)) {
        push("icon", icon);
    }
    if let Some(accelerator) = entry.accelerator_attribute() {
        push("accel", V::String(accelerator.to_owned()));
    }
    let text = |value: &str| V::String(value.to_owned());
    if let Some(namespace) = entry.attribute(|attribute| match attribute {
        ApplicationMenuAttribute::ActionNamespace(namespace) => Some(namespace.clone()),
        _ => None,
    }) {
        push("action-namespace", text(&namespace));
    }
    if let Some(hint) = entry.attribute(|attribute| match attribute {
        ApplicationMenuAttribute::DisplayHint(hint) => Some(hint.clone()),
        _ => None,
    }) {
        push("display-hint", text(&hint));
    }
    if let Some(direction) = entry.attribute(|attribute| match attribute {
        ApplicationMenuAttribute::TextDirection(direction) => Some(*direction),
        _ => None,
    }) {
        let direction = match direction {
            None => "none",
            Some(crate::widget_layout::WidgetLayoutDirection::LeftToRight) => "ltr",
            Some(crate::widget_layout::WidgetLayoutDirection::RightToLeft) => "rtl",
        };
        push("text-direction", text(direction));
    }
    if let Some(icon) = entry
        .attribute(|attribute| match attribute {
            ApplicationMenuAttribute::VerbIcon(icon) => Some(icon.clone()),
            _ => None,
        })
        .and_then(|icon| serialize_menu_icon(&icon))
    {
        push("verb-icon", icon);
    }
    if let Some(action) = entry.attribute(|attribute| match attribute {
        ApplicationMenuAttribute::SubmenuAction(action) => Some(action.clone()),
        _ => None,
    }) {
        push("submenu-action", text(&action));
    }
    attributes
}

/// The section and submenu links of one entry, in GMenu link order.
fn menu_entry_links(entry: &ApplicationMenuEntry) -> Vec<(&'static str, ApplicationMenu)> {
    match entry.presented_entry().0 {
        ApplicationMenuEntry::Section { model, .. } => vec![(MENU_LINK_SECTION, model.clone())],
        ApplicationMenuEntry::Item(ApplicationMenuItem {
            submenu: Some(submenu),
            ..
        })
        | ApplicationMenuEntry::NamedAction {
            submenu: Some(submenu),
            ..
        } => vec![(MENU_LINK_SUBMENU, submenu.clone())],
        _ => Vec::new(),
    }
}

enum BusCommand {
    Send(BusMessage),
    Reply {
        request: BusMessage,
        body: Vec<V>,
    },
    ReplyError {
        request: BusMessage,
        name: &'static str,
        text: String,
    },
    AddMatch(String),
    Flush(mpsc::SyncSender<()>),
    /// A method call whose assigned serial is reported back, to match its reply.
    Call(BusMessage, mpsc::SyncSender<u32>),
}

#[derive(Default)]
struct BusInboxState {
    messages: VecDeque<BusMessage>,
    failures: Vec<crate::desktop_bus::DesktopBusError>,
    closed: bool,
}

/// The worker that owns the registered session connection: it writes queued commands in order,
/// then waits briefly for one incoming message, which the UI-thread poll source dispatches.
struct BusWorker {
    commands: mpsc::Sender<BusCommand>,
    inbox: Arc<Mutex<BusInboxState>>,
    shutdown: Arc<std::sync::atomic::AtomicBool>,
}

fn bus_failure_is_fatal(error: &crate::desktop_bus::DesktopBusError) -> bool {
    use crate::desktop_bus::DesktopBusError as E;
    matches!(
        error,
        E::Io { .. } | E::Closed | E::Timeout { .. } | E::ReplyUncertain { .. }
    )
}

fn run_bus_worker(
    connection: &mut DesktopBusConnection,
    commands: &mpsc::Receiver<BusCommand>,
    inbox: &Mutex<BusInboxState>,
    stopped: &std::sync::atomic::AtomicBool,
) -> Result<(), crate::desktop_bus::DesktopBusError> {
    use std::sync::atomic::Ordering;
    while !stopped.load(Ordering::Acquire) {
        loop {
            let command = match commands.try_recv() {
                Ok(command) => command,
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return Ok(()),
            };
            let result = match command {
                BusCommand::Send(message) => connection.send(message).map(drop),
                BusCommand::Reply { request, body } => connection.reply(&request, body).map(drop),
                BusCommand::ReplyError {
                    request,
                    name,
                    text,
                } => connection
                    .reply_error(&request, name, vec![V::String(text)])
                    .map(drop),
                BusCommand::AddMatch(rule) => connection.add_match(&rule),
                BusCommand::Flush(done) => {
                    let _ = done.send(());
                    Ok(())
                }
                BusCommand::Call(message, serial) => connection.send(message).map(|assigned| {
                    let _ = serial.send(assigned);
                }),
            };
            match result {
                Err(error) if bus_failure_is_fatal(&error) => return Err(error),
                Err(error) => lock(inbox).failures.push(error),
                Ok(()) => {}
            }
        }
        if let Some(message) = connection.receive(APPLICATION_BUS_RECEIVE_INTERVAL)? {
            lock(inbox).messages.push_back(message);
        }
    }
    Ok(())
}

impl BusWorker {
    fn spawn(mut connection: DesktopBusConnection) -> Result<Self, ApplicationError> {
        let (commands, receiver) = mpsc::channel();
        let inbox = Arc::new(Mutex::new(BusInboxState::default()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (worker_inbox, stopped) = (inbox.clone(), shutdown.clone());
        // Closing the connection on exit releases the bus name and every export.
        let run = move || {
            let result = run_bus_worker(&mut connection, &receiver, &worker_inbox, &stopped);
            let mut state = lock(&worker_inbox);
            if let Err(error) = result {
                state.failures.push(error);
            }
            state.closed = true;
        };
        std::thread::Builder::new()
            .name("hex-application-bus".to_owned())
            .spawn(run)
            .map_err(|error| {
                ApplicationError::Session(ApplicationSessionError::ThreadSpawn(error))
            })?;
        Ok(Self {
            commands,
            inbox,
            shutdown,
        })
    }

    fn submit(&self, command: BusCommand) {
        // A stopped worker already reported its failure through the inbox.
        drop(self.commands.send(command));
    }

    fn drain(
        &self,
    ) -> (
        Vec<BusMessage>,
        Vec<crate::desktop_bus::DesktopBusError>,
        bool,
    ) {
        let mut state = lock(&self.inbox);
        let messages = state.messages.drain(..).collect();
        (messages, std::mem::take(&mut state.failures), state.closed)
    }

    /// Waits until every command queued before this call was written, within the bus timeout.
    fn flush(&self) -> bool {
        let (done, wait) = mpsc::sync_channel(1);
        self.submit(BusCommand::Flush(done));
        wait.recv_timeout(crate::desktop_bus::DESKTOP_BUS_TIMEOUT)
            .is_ok()
    }
}

impl Drop for BusWorker {
    fn drop(&mut self) {
        self.shutdown
            .store(true, std::sync::atomic::Ordering::Release);
    }
}

fn bus_signal(path: &str, interface: &str, member: &str, body: Vec<V>) -> BusMessage {
    let mut message = BusMessage::new(BusMessageKind::Signal, body);
    message.path = Some(path.to_owned());
    message.interface = Some(interface.to_owned());
    message.member = Some(member.to_owned());
    message
}

/// The owner whose actions an org.gtk.Actions export publishes.
enum ActionOwner {
    Application(Weak<ApplicationInner>),
    Window(Weak<ApplicationWindowInner>),
}

/// GActionGroupExporter over a typed action group plus legacy actions (typed names win);
/// changes are merged per action and flushed as one Changed signal per dispatch pass.
struct ActionExport {
    path: String,
    owner: ActionOwner,
    group: crate::action::WidgetActionGroup,
    handler: HandlerId,
    pending: Rc<RefCell<BTreeMap<String, u8>>>,
}

impl Drop for ActionExport {
    fn drop(&mut self) {
        self.group.disconnect_updates(self.handler);
    }
}

// gactiongroupexporter.c event merging: a removal cancels a queued addition (or drops queued
// enabled/state changes), and enabled/state changes after a queued addition are implied by it.
fn record_action_event(pending: &RefCell<BTreeMap<String, u8>>, name: &str, event: u8) {
    let mut pending = pending.borrow_mut();
    let flags = pending.entry(name.to_owned()).or_insert(0);
    match event {
        ACTION_EVENT_REMOVED if *flags & ACTION_EVENT_ADDED != 0 => *flags &= !ACTION_EVENT_ADDED,
        ACTION_EVENT_REMOVED => {
            *flags = (*flags | ACTION_EVENT_REMOVED) & !(ACTION_EVENT_ENABLED | ACTION_EVENT_STATE);
        }
        ACTION_EVENT_ADDED => *flags |= ACTION_EVENT_ADDED,
        _ if *flags & ACTION_EVENT_ADDED == 0 => *flags |= event,
        _ => {}
    }
    if *flags == 0 {
        pending.remove(name);
    }
}

/// Typed actions first (a disabled one ignores activation), then legacy actions, which take no
/// parameter.
fn activate_group_action(
    group: &crate::action::WidgetActionGroup,
    mut legacy: BTreeMap<String, Action>,
    name: &str,
    parameter: Option<VariantValue>,
) -> Result<(), ApplicationError> {
    if group.action_info(name).is_some() {
        let target = parameter
            .as_ref()
            .map(|target| target as &dyn std::any::Any);
        group.activate(name, target)?;
        return Ok(());
    }
    let Some(action) = legacy.remove(name) else {
        return Err(ApplicationError::InvalidName);
    };
    if parameter.is_some() {
        return Err(ApplicationError::Action(ActionError::InvalidTarget));
    }
    if action.is_sensitive() {
        action.activate()?;
    }
    Ok(())
}

fn action_description(enabled: bool, parameter: String, state: Option<V>) -> V {
    V::Struct(vec![
        V::Bool(enabled),
        V::Signature(parameter),
        V::Array {
            element_signature: "v".to_owned(),
            values: state
                .map(|state| V::Variant(Box::new(state)))
                .into_iter()
                .collect(),
        },
    ])
}

impl ActionExport {
    fn new(path: String, owner: ActionOwner, group: crate::action::WidgetActionGroup) -> Self {
        use crate::action::WidgetActionUpdateKind as K;
        let pending = Rc::new(RefCell::new(BTreeMap::new()));
        let queue = Rc::downgrade(&pending);
        let handler = group.connect_updates(move |update| {
            let event = match update.kind {
                K::Added => ACTION_EVENT_ADDED,
                K::Removed => ACTION_EVENT_REMOVED,
                K::Enabled => ACTION_EVENT_ENABLED,
                K::State => ACTION_EVENT_STATE,
            };
            if let Some(queue) = queue.upgrade() {
                record_action_event(&queue, &update.name, event);
            }
        });
        Self {
            path,
            owner,
            group,
            handler,
            pending,
        }
    }

    /// Legacy actions by unprefixed name.
    fn legacy(&self) -> BTreeMap<String, Action> {
        let actions = match &self.owner {
            ActionOwner::Application(owner) => {
                owner.upgrade().map(|owner| owner.actions.borrow().clone())
            }
            ActionOwner::Window(owner) => {
                owner.upgrade().map(|owner| owner.actions.borrow().clone())
            }
        };
        actions
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(name, action)| Some((name.split_once('.')?.1.to_owned(), action)))
            .collect()
    }

    fn names(&self) -> Vec<String> {
        let mut names = self.group.list_actions();
        names.extend(self.legacy().into_keys());
        names.sort();
        names.dedup();
        names
    }

    fn note_added(&self, name: &str) {
        record_action_event(&self.pending, name, ACTION_EVENT_ADDED);
    }

    /// The (bgav) description: Rust-typed parameters and states have no GVariant form and
    /// are described as absent.
    fn describe(&self, name: &str) -> Option<V> {
        if let Some(info) = self.group.action_info(name) {
            let parameter = match info.parameter {
                crate::action::WidgetActionParameter::Variant(kind) => kind.signature().to_owned(),
                _ => String::new(),
            };
            let state = info
                .state
                .as_ref()
                .and_then(|state| state.value().downcast_ref::<VariantValue>())
                .and_then(variant_to_bus);
            return Some(action_description(info.enabled, parameter, state));
        }
        let action = self.legacy().remove(name)?;
        Some(action_description(
            action.is_sensitive(),
            String::new(),
            None,
        ))
    }

    fn activate(
        &self,
        name: &str,
        parameter: Option<VariantValue>,
    ) -> Result<(), ApplicationError> {
        activate_group_action(&self.group, self.legacy(), name, parameter)
    }

    fn set_state(&self, name: &str, state: VariantValue) -> Result<(), ApplicationError> {
        let state = crate::action::WidgetActionState::new(state);
        Ok(self.group.set_state(name, state)?)
    }

    /// The pending Changed body (removals, enabled changes, state changes, additions).
    fn take_changes(&self) -> Option<Vec<V>> {
        let pending = std::mem::take(&mut *self.pending.borrow_mut());
        if pending.is_empty() {
            return None;
        }
        let (mut removals, mut enabled, mut states, mut additions) =
            (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        for (name, flags) in pending {
            if flags & ACTION_EVENT_REMOVED != 0 {
                removals.push(V::String(name.clone()));
            }
            if flags & ACTION_EVENT_ENABLED != 0 {
                let value = self.group.enabled(&name);
                enabled.push(V::DictEntry(
                    Box::new(V::String(name.clone())),
                    Box::new(V::Bool(value)),
                ));
            }
            if flags & ACTION_EVENT_STATE != 0 {
                let state = self
                    .group
                    .action_info(&name)
                    .and_then(|info| info.state)
                    .and_then(|state| {
                        state
                            .value()
                            .downcast_ref::<VariantValue>()
                            .and_then(variant_to_bus)
                    });
                if let Some(state) = state {
                    states.push(V::DictEntry(
                        Box::new(V::String(name.clone())),
                        Box::new(V::Variant(Box::new(state))),
                    ));
                }
            }
            if flags & ACTION_EVENT_ADDED != 0 {
                if let Some(description) = self.describe(&name) {
                    additions.push(V::DictEntry(
                        Box::new(V::String(name)),
                        Box::new(description),
                    ));
                }
            }
        }
        let array = |signature: &str, values| V::Array {
            element_signature: signature.to_owned(),
            values,
        };
        Some(vec![
            array("s", removals),
            array("{sb}", enabled),
            array("{sv}", states),
            array("{s(bgav)}", additions),
        ])
    }

    /// org.gtk.Actions methods: List, Describe, DescribeAll, Activate and SetState.
    fn call(&self, application: &Application, message: &BusMessage) -> BusCallResult {
        let member = message.member.as_deref().unwrap_or("");
        match (member, message.body.as_slice()) {
            ("List", []) => BusCallResult::Reply(vec![string_array(self.names())]),
            ("Describe", [V::String(name)]) => match self.describe(name) {
                Some(description) => BusCallResult::Reply(vec![description]),
                None => {
                    BusCallResult::invalid(format!("The named action ('{name}') does not exist."))
                }
            },
            ("DescribeAll", []) => {
                let values = self
                    .names()
                    .into_iter()
                    .filter_map(|name| {
                        let description = self.describe(&name)?;
                        Some(V::DictEntry(
                            Box::new(V::String(name)),
                            Box::new(description),
                        ))
                    })
                    .collect();
                BusCallResult::Reply(vec![V::Array {
                    element_signature: "{s(bgav)}".to_owned(),
                    values,
                }])
            }
            ("Activate", [V::String(name), V::Array { values, .. }, platform]) => {
                let parameter = match values.as_slice() {
                    [] => None,
                    [V::Variant(value)] => match bus_to_variant(value) {
                        Some(value) => Some(value),
                        None => return BusCallResult::invalid("parameter".to_owned()),
                    },
                    _ => return BusCallResult::invalid("parameter".to_owned()),
                };
                application.before_emit(platform);
                if let Err(error) = self.activate(name, parameter) {
                    application.store_error(error);
                }
                BusCallResult::Reply(Vec::new())
            }
            ("SetState", [V::String(name), V::Variant(value), platform]) => {
                let Some(value) = bus_to_variant(value) else {
                    return BusCallResult::invalid("state".to_owned());
                };
                application.before_emit(platform);
                if let Err(error) = self.set_state(name, value) {
                    application.store_error(error);
                }
                BusCallResult::Reply(Vec::new())
            }
            _ => BusCallResult::unknown_method(message),
        }
    }
}

enum BusCallResult {
    Reply(Vec<V>),
    Error(&'static str, String),
}

impl BusCallResult {
    fn invalid(text: String) -> Self {
        Self::Error(BUS_ERROR_INVALID_ARGS, text)
    }

    fn unknown_method(message: &BusMessage) -> Self {
        Self::Error(
            BUS_ERROR_UNKNOWN_METHOD,
            format!(
                "No such interface '{}' or method '{}'",
                message.interface.as_deref().unwrap_or(""),
                message.member.as_deref().unwrap_or("")
            ),
        )
    }
}

/// An exported menu: its model, the items-changed handler while prepared, and per item the
/// (link name, group, menu) records created when it was described.
struct ExportedMenu {
    model: ApplicationMenu,
    handler: Option<HandlerId>,
    links: Vec<Vec<(&'static str, u32, u32)>>,
}

#[derive(Default)]
struct ExportedGroup {
    menus: BTreeMap<u32, ExportedMenu>,
    next_menu: u32,
    subscribed: u32,
}

#[derive(Default)]
struct MenuExportState {
    groups: BTreeMap<u32, ExportedGroup>,
    next_group: u32,
    remotes: BTreeMap<String, BTreeMap<u32, u32>>,
}

/// gmenuexporter.c: group 0 menu 0 is the root; sections share the parent's group, submenus get
/// new groups. Menus are described and watched only while their group has subscribers.
struct MenuExportInner {
    path: String,
    application: Weak<ApplicationInner>,
    commands: mpsc::Sender<BusCommand>,
    state: RefCell<MenuExportState>,
}

impl Drop for MenuExportInner {
    fn drop(&mut self) {
        for group in self.state.get_mut().groups.values_mut() {
            for menu in group.menus.values_mut() {
                if let Some(handler) = menu.handler.take() {
                    menu.model.disconnect_changed(handler);
                }
            }
        }
    }
}

#[derive(Clone)]
struct MenuExport(Rc<MenuExportInner>);

impl MenuExport {
    fn new(
        path: String,
        application: &Application,
        commands: mpsc::Sender<BusCommand>,
        model: &ApplicationMenu,
    ) -> Self {
        let export = Self(Rc::new(MenuExportInner {
            path,
            application: Rc::downgrade(&application.0),
            commands,
            state: RefCell::default(),
        }));
        {
            let mut state = export.0.state.borrow_mut();
            let root = export.new_group(&mut state);
            export.add_menu(&mut state, root, model);
        }
        export
    }

    fn path(&self) -> &str {
        &self.0.path
    }

    fn legacy_actions(&self) -> BTreeMap<String, Action> {
        self.0
            .application
            .upgrade()
            .map(|application| application.actions.borrow().clone())
            .unwrap_or_default()
    }

    fn new_group(&self, state: &mut MenuExportState) -> u32 {
        let id = state.next_group;
        state.next_group += 1;
        state.groups.insert(id, ExportedGroup::default());
        id
    }

    fn add_menu(&self, state: &mut MenuExportState, group: u32, model: &ApplicationMenu) -> u32 {
        let Some(entry) = state.groups.get_mut(&group) else {
            return 0;
        };
        let id = entry.next_menu;
        entry.next_menu += 1;
        let subscribed = entry.subscribed > 0;
        entry.menus.insert(
            id,
            ExportedMenu {
                model: model.clone(),
                handler: None,
                links: Vec::new(),
            },
        );
        if subscribed {
            self.prepare_menu(state, group, id);
        }
        id
    }

    fn prepare_menu(&self, state: &mut MenuExportState, group: u32, menu: u32) {
        let Some(model) = state
            .groups
            .get(&group)
            .and_then(|entry| entry.menus.get(&menu))
            .filter(|entry| entry.handler.is_none())
            .map(|entry| entry.model.clone())
        else {
            return;
        };
        let weak = Rc::downgrade(&self.0);
        let handler = model.connect_changed(move |change| {
            if let Some(inner) = weak.upgrade() {
                MenuExport(inner).items_changed(group, menu, change);
            }
        });
        let links = model
            .entries()
            .iter()
            .map(|entry| self.create_links(state, group, entry))
            .collect();
        if let Some(entry) = state
            .groups
            .get_mut(&group)
            .and_then(|entry| entry.menus.get_mut(&menu))
        {
            entry.handler = Some(handler);
            entry.links = links;
        }
    }

    fn create_links(
        &self,
        state: &mut MenuExportState,
        group: u32,
        entry: &ApplicationMenuEntry,
    ) -> Vec<(&'static str, u32, u32)> {
        menu_entry_links(entry)
            .into_iter()
            .map(|(name, model)| {
                let target = if name == MENU_LINK_SECTION {
                    group
                } else {
                    self.new_group(state)
                };
                (name, target, self.add_menu(state, target, &model))
            })
            .collect()
    }

    fn unprepare_menu(&self, state: &mut MenuExportState, group: u32, menu: u32) {
        let Some(entry) = state
            .groups
            .get_mut(&group)
            .and_then(|entry| entry.menus.get_mut(&menu))
        else {
            return;
        };
        if let Some(handler) = entry.handler.take() {
            entry.model.disconnect_changed(handler);
        }
        let links = std::mem::take(&mut entry.links);
        self.free_links(state, links.into_iter().flatten());
    }

    fn free_links(
        &self,
        state: &mut MenuExportState,
        links: impl IntoIterator<Item = (&'static str, u32, u32)>,
    ) {
        for (_, group, menu) in links {
            self.unprepare_menu(state, group, menu);
            if let Some(entry) = state.groups.get_mut(&group) {
                entry.menus.remove(&menu);
            }
            self.drop_if_useless(state, group);
        }
    }

    fn drop_if_useless(&self, state: &mut MenuExportState, group: u32) {
        if state
            .groups
            .get(&group)
            .is_some_and(|entry| entry.menus.is_empty() && entry.subscribed == 0)
        {
            state.groups.remove(&group);
        }
    }

    fn describe_items(&self, menu: &ExportedMenu) -> Vec<V> {
        let legacy = self.legacy_actions();
        let entries = menu.model.entries();
        entries
            .iter()
            .zip(&menu.links)
            .map(|(entry, links)| {
                let mut attributes = menu_entry_attributes(entry, &legacy);
                attributes.extend(links.iter().map(|(name, group, menu)| {
                    let link = V::Struct(vec![V::U32(*group), V::U32(*menu)]);
                    ((*name).to_owned(), link)
                }));
                vardict(attributes)
            })
            .collect()
    }

    /// Start: subscribes the sender to each group (creating an empty group as GLib does) and
    /// lists every menu of it as (group, menu, items).
    fn subscribe(&self, sender: &str, groups: &[V]) -> V {
        let mut listed = Vec::new();
        let mut state = self.0.state.borrow_mut();
        for group in groups {
            let V::U32(group) = *group else {
                continue;
            };
            *state
                .remotes
                .entry(sender.to_owned())
                .or_default()
                .entry(group)
                .or_insert(0) += 1;
            let first = {
                let entry = state.groups.entry(group).or_default();
                entry.subscribed += 1;
                entry.subscribed == 1
            };
            if first {
                let menus: Vec<u32> = state.groups[&group].menus.keys().copied().collect();
                for menu in menus {
                    self.prepare_menu(&mut state, group, menu);
                }
            }
            for (id, menu) in &state.groups[&group].menus {
                listed.push(V::Struct(vec![
                    V::U32(group),
                    V::U32(*id),
                    V::Array {
                        element_signature: "a{sv}".to_owned(),
                        values: self.describe_items(menu),
                    },
                ]));
            }
        }
        V::Array {
            element_signature: "(uuaa{sv})".to_owned(),
            values: listed,
        }
    }

    fn unsubscribe_group(&self, state: &mut MenuExportState, group: u32, count: u32) {
        let Some(entry) = state.groups.get_mut(&group) else {
            return;
        };
        entry.subscribed = entry.subscribed.saturating_sub(count);
        if entry.subscribed == 0 {
            let menus: Vec<u32> = entry.menus.keys().copied().collect();
            for menu in menus {
                self.unprepare_menu(state, group, menu);
            }
        }
        self.drop_if_useless(state, group);
    }

    /// End: drops one subscription per listed group that this sender holds.
    fn unsubscribe(&self, sender: &str, groups: &[V]) {
        let mut state = self.0.state.borrow_mut();
        for group in groups {
            let V::U32(group) = *group else {
                continue;
            };
            let held = state
                .remotes
                .get_mut(sender)
                .and_then(|watches| watches.get_mut(&group))
                .filter(|count| **count > 0);
            let Some(count) = held else {
                continue;
            };
            *count -= 1;
            self.unsubscribe_group(&mut state, group, 1);
        }
    }

    /// A vanished sender loses all of its subscriptions.
    fn remote_vanished(&self, sender: &str) {
        let mut state = self.0.state.borrow_mut();
        let watches = state.remotes.remove(sender).unwrap_or_default();
        for (group, count) in watches {
            self.unsubscribe_group(&mut state, group, count);
        }
    }

    fn items_changed(&self, group: u32, menu: u32, change: &ApplicationMenuChange) {
        let mut state = self.0.state.borrow_mut();
        let Some(entry) = state
            .groups
            .get_mut(&group)
            .and_then(|entry| entry.menus.get_mut(&menu))
            .filter(|entry| entry.handler.is_some())
        else {
            return;
        };
        let end = (change.position + change.removed).min(entry.links.len());
        let start = change.position.min(end);
        let removed: Vec<_> = entry.links.drain(start..end).collect();
        let model = entry.model.clone();
        self.free_links(&mut state, removed.into_iter().flatten());
        let entries = model.entries();
        let added: Vec<_> = entries
            .iter()
            .skip(change.position)
            .take(change.added)
            .map(|item| self.create_links(&mut state, group, item))
            .collect();
        let Some(entry) = state
            .groups
            .get_mut(&group)
            .and_then(|entry| entry.menus.get_mut(&menu))
        else {
            return;
        };
        let position = change.position.min(entry.links.len());
        entry.links.splice(position..position, added);
        let subscribed = state.groups[&group].subscribed > 0;
        if !subscribed {
            return;
        }
        let exported = &state.groups[&group].menus[&menu];
        let items: Vec<V> = self
            .describe_items(exported)
            .into_iter()
            .skip(change.position)
            .take(change.added)
            .collect();
        let report = V::Struct(vec![
            V::U32(group),
            V::U32(menu),
            V::U32(change.position as u32),
            V::U32(change.removed as u32),
            V::Array {
                element_signature: "a{sv}".to_owned(),
                values: items,
            },
        ]);
        let body = vec![V::Array {
            element_signature: "(uuuuaa{sv})".to_owned(),
            values: vec![report],
        }];
        let signal = bus_signal(&self.0.path, BUS_MENUS_INTERFACE, "Changed", body);
        drop(self.0.commands.send(BusCommand::Send(signal)));
    }

    fn call(&self, message: &BusMessage) -> BusCallResult {
        let sender = message.sender.as_deref().unwrap_or("");
        match (
            message.member.as_deref().unwrap_or(""),
            message.body.as_slice(),
        ) {
            ("Start", [V::Array { values, .. }]) => {
                BusCallResult::Reply(vec![self.subscribe(sender, values)])
            }
            ("End", [V::Array { values, .. }]) => {
                self.unsubscribe(sender, values);
                BusCallResult::Reply(Vec::new())
            }
            _ => BusCallResult::unknown_method(message),
        }
    }
}

/// The registered session-bus side of one application: the worker connection, its paths,
/// and the action and menu exports of a primary instance.
struct ApplicationBus {
    worker: BusWorker,
    unique_name: String,
    object_path: String,
    bus_name: Option<String>,
    remote: bool,
    remote_actions: Vec<String>,
    source: Cell<Option<crate::context::MainSourceId>>,
    app_actions: Option<ActionExport>,
    windows: RefCell<BTreeMap<u32, ActionExport>>,
    app_menu: RefCell<Option<MenuExport>>,
    menubar: RefCell<Option<MenuExport>>,
    watched: RefCell<std::collections::BTreeSet<String>>,
    // A remote instance's CommandLine call serial while it waits, then the primary's status.
    command_line_call: Cell<Option<u32>>,
    command_line_status: Cell<Option<i32>>,
}

impl ApplicationBus {
    fn menu_path(&self, name: &str) -> String {
        format!("{}{APPLICATION_MENUS_PATH}{name}", self.object_path)
    }

    fn window_path(&self, id: u32) -> String {
        format!("{}{APPLICATION_WINDOW_PATH}{id}", self.object_path)
    }

    fn exported_menu_path(&self, slot: &RefCell<Option<MenuExport>>) -> Option<String> {
        slot.borrow()
            .as_ref()
            .map(|export| export.path().to_owned())
    }

    /// Method calls to the primary instance are fire-and-forget, as GApplication's remote
    /// calls pass no reply callback; flush waits for them to be written.
    fn primary_call(&self, interface: &str, member: &str, body: Vec<V>) -> BusMessage {
        let mut message = BusMessage::new(BusMessageKind::MethodCall, body);
        message.destination = self.bus_name.clone();
        message.path = Some(self.object_path.clone());
        message.interface = Some(interface.to_owned());
        message.member = Some(member.to_owned());
        message
    }

    fn call_primary(&self, interface: &str, member: &str, body: Vec<V>) {
        let message = self.primary_call(interface, member, body);
        self.worker.submit(BusCommand::Send(message));
    }

    fn flush_action_changes(&self) {
        let exports = self
            .app_actions
            .iter()
            .map(|export| (export.path.clone(), export));
        let windows = self.windows.borrow();
        let windows = windows.values().map(|export| (export.path.clone(), export));
        for (path, export) in exports.chain(windows) {
            if let Some(body) = export.take_changes() {
                let signal = bus_signal(&path, BUS_ACTIONS_INTERFACE, "Changed", body);
                self.worker.submit(BusCommand::Send(signal));
            }
        }
    }
}

fn machine_id() -> Option<String> {
    BUS_MACHINE_ID_PATHS.iter().find_map(|path| {
        let text = std::fs::read_to_string(path).ok()?;
        let id = text.trim();
        (!id.is_empty()).then(|| id.to_owned())
    })
}

impl Application {
    pub fn with_flags(
        id: Option<&str>,
        flags: ApplicationFlags,
        runtime: &ApplicationRuntime,
    ) -> Result<Self, ApplicationError> {
        let application = Self::new(id, runtime)?;
        application.0.flags.set(flags);
        Ok(application)
    }

    pub fn get_flags(&self) -> ApplicationFlags {
        self.0.flags.get()
    }

    /// g_application_set_flags refuses changes once the application is registered.
    pub fn set_flags(&self, flags: ApplicationFlags) -> Result<(), ApplicationError> {
        if self.is_registered() {
            return Err(ApplicationError::StaleOperation);
        }
        if self.0.flags.replace(flags) != flags {
            self.0.changed.emit(&"flags");
        }
        Ok(())
    }

    pub fn is_registered(&self) -> bool {
        self.0.registered.get()
    }

    pub fn is_remote(&self) -> bool {
        self.0.bus.borrow().as_ref().is_some_and(|bus| bus.remote)
    }

    /// g_application_get_dbus_object_path: set while registered on the session bus.
    pub fn get_dbus_object_path(&self) -> Option<String> {
        let bus = self.0.bus.borrow();
        bus.as_ref().map(|bus| bus.object_path.clone())
    }

    pub fn get_dbus_unique_name(&self) -> Option<String> {
        let bus = self.0.bus.borrow();
        bus.as_ref().map(|bus| bus.unique_name.clone())
    }

    /// g_application_register: no session bus means a local primary; on the bus a primary
    /// exports and owns the id unless non-unique, a remote checks DescribeAll; primaries start.
    pub fn register(&self) -> Result<(), ApplicationError> {
        if self.is_registered() {
            return Ok(());
        }
        match DesktopBusConnection::connect_session() {
            Ok(connection) => self.register_on_bus(connection)?,
            Err(_) => {}
        }
        self.0.registered.set(true);
        if !self.is_remote() {
            self.run_startup();
        }
        Ok(())
    }

    fn register_on_bus(
        &self,
        mut connection: DesktopBusConnection,
    ) -> Result<(), ApplicationError> {
        let flags = self.get_flags();
        let id = self.0.id.clone();
        let object_path = application_object_path(id.as_deref());
        let unique = id.is_some() && !flags.contains(ApplicationFlags::NON_UNIQUE);
        let mut remote = flags.contains(ApplicationFlags::IS_LAUNCHER);
        if unique && !remote {
            let mut request = BUS_NAME_FLAG_DO_NOT_QUEUE;
            if flags.contains(ApplicationFlags::ALLOW_REPLACEMENT) {
                request |= BUS_NAME_FLAG_ALLOW_REPLACEMENT;
            }
            if flags.contains(ApplicationFlags::REPLACE) {
                request |= BUS_NAME_FLAG_REPLACE_EXISTING;
            }
            let name = id.as_deref().expect("unique application has an id");
            remote = connection
                .request_name(name, request)
                .map_err(ApplicationError::Bus)?
                == BUS_NAME_REPLY_EXISTS;
            if remote && flags.contains(ApplicationFlags::IS_SERVICE) {
                return Err(ApplicationError::StaleOperation);
            }
        }
        let mut remote_actions = Vec::new();
        if remote {
            let name = id.as_deref().ok_or(ApplicationError::InvalidName)?;
            let reply = connection
                .call(
                    name,
                    &object_path,
                    BUS_ACTIONS_INTERFACE,
                    "DescribeAll",
                    Vec::new(),
                )
                .map_err(ApplicationError::Bus)?;
            if reply.kind != BusMessageKind::MethodReturn {
                let error = crate::desktop_bus::DesktopBusError::RemoteError(Box::new(reply));
                return Err(ApplicationError::Bus(error));
            }
            if let [V::Array { values, .. }] = reply.body.as_slice() {
                remote_actions = values
                    .iter()
                    .filter_map(|entry| match entry {
                        V::DictEntry(name, _) => bus_strings(std::slice::from_ref(name)).pop(),
                        _ => None,
                    })
                    .collect();
            }
        }
        let unique_name = connection.unique_name().to_owned();
        let worker = BusWorker::spawn(connection)?;
        let app_actions = (!remote).then(|| {
            ActionExport::new(
                object_path.clone(),
                ActionOwner::Application(Rc::downgrade(&self.0)),
                self.0.parameter_actions.clone(),
            )
        });
        let bus = Rc::new(ApplicationBus {
            worker,
            unique_name,
            object_path,
            bus_name: id,
            remote,
            remote_actions,
            source: Cell::new(None),
            app_actions,
            windows: RefCell::default(),
            app_menu: RefCell::new(None),
            menubar: RefCell::new(None),
            watched: RefCell::default(),
            command_line_call: Cell::new(None),
            command_line_status: Cell::new(None),
        });
        let weak = self.downgrade();
        let poll = move || {
            let Some(application) = weak.upgrade() else {
                return false;
            };
            let running = application.dispatch_bus();
            if !running {
                if let Some(bus) = application.0.bus.borrow().as_ref() {
                    bus.source.set(None);
                }
            }
            running
        };
        let source = self
            .0
            .main_loop
            .timeout_add(APPLICATION_BUS_UI_POLL_MS, poll)
            .map_err(ApplicationError::Context)?;
        bus.source.set(Some(source));
        self.0.bus.replace(Some(bus));
        Ok(())
    }

    fn bus(&self) -> Option<Rc<ApplicationBus>> {
        self.0.bus.borrow().clone()
    }

    /// The startup signal, once for a registered primary: the class handler, then handlers.
    fn run_startup(&self) {
        if self.0.started.replace(true) {
            return;
        }
        let class = self.0.class.clone();
        class.startup(self);
        self.0.startup.emit(&());
    }

    /// gtk_application_startup: GTK's display tooltips (gtk_init), the session registration,
    /// then the automatic resources.
    pub fn startup_default(&self) {
        if let Some(events) = self.0.runtime.event_runtime() {
            events.install_display_tooltips();
        }
        if self.get_register_session() {
            if let Err(error) = self.start_session_monitor() {
                self.store_error(error);
            }
        }
        if let Err(error) = self.load_resources() {
            self.store_error(error);
        }
    }

    pub fn connect_startup(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.startup.connect(callback)
    }

    /// command-line (RUN_LAST, first handler wins): the first handler's status, else the class.
    pub fn connect_command_line(
        &self,
        callback: impl Fn(&ApplicationCommandLine) -> i32 + 'static,
    ) -> HandlerId {
        self.0.command_line.connect(callback)
    }

    /// g_application_get_resource_base_path: by default "/" and the id with dots as slashes.
    pub fn get_resource_base_path(&self) -> Option<String> {
        self.0.resource_base_path.borrow().clone()
    }

    /// g_application_set_resource_base_path: an absolute path or none; read at startup.
    pub fn set_resource_base_path(&self, path: Option<&str>) -> Result<(), ApplicationError> {
        if path.is_some_and(|path| !path.starts_with('/') || path.contains('\0')) {
            return Err(ApplicationError::InvalidName);
        }
        let path = path.map(str::to_owned);
        if self.0.resource_base_path.replace(path.clone()) != path {
            self.0.changed.emit(&"resource-base-path");
        }
        Ok(())
    }

    /// gtk_application_load_resources: icons/ joins the icon theme, gtk/menus.ui sets app-menu and
    /// menubar, gtk/help-overlay.ui is recorded with accels for win.show-help-overlay.
    fn load_resources(&self) -> Result<(), ApplicationError> {
        let Some(base) = self.get_resource_base_path() else {
            return Ok(());
        };
        let icons = format!("{base}{RESOURCE_ICONS_SUFFIX}");
        // A base path that is not a valid resource directory adds no icon search path.
        drop(
            self.0
                .runtime
                .0
                .window_environment
                .icon_theme()
                .add_resource_path(&icons),
        );
        let menus = format!("{base}{RESOURCE_MENUS_SUFFIX}");
        if let Some(resources) = self.0.runtime.resource_bundle(&menus) {
            let builder = crate::builder::Builder::from_resource(&menus, resources)
                .map_err(ApplicationError::Resource)?;
            let menu = |name: &str| {
                builder
                    .get_object(name)
                    .and_then(|object| object.object_ref::<ApplicationMenu>().cloned())
            };
            let (app_menu, menubar) = (menu("app-menu"), menu("menubar"));
            self.0.menus_builder.replace(Some(builder));
            if let Some(menu) = app_menu {
                self.set_app_menu(Some(menu))?;
            }
            if let Some(menu) = menubar {
                self.set_menubar(Some(menu))?;
            }
        }
        let help = format!("{base}{RESOURCE_HELP_OVERLAY_SUFFIX}");
        if self.0.runtime.resource_bundle(&help).is_some() {
            self.0.help_overlay_path.replace(Some(help));
            let accels = HELP_OVERLAY_ACCELERATORS.map(str::to_owned);
            self.set_accels_for_action(HELP_OVERLAY_ACTION, &accels)?;
        }
        Ok(())
    }

    /// GtkApplication's before_emit: a platform desktop-startup-id becomes the default display's
    /// startup notification id.
    fn before_emit(&self, platform: &V) {
        let Some(V::String(startup_id)) = vardict_lookup(platform, PLATFORM_STARTUP_ID_KEY) else {
            return;
        };
        if let Some(display) = self.0.runtime.display_manager().get_default_display() {
            if let Err(error) = display.set_initial_startup_id(Some(startup_id)) {
                let error = crate::window::WindowNativeError::Desktop(error);
                self.store_error(ApplicationError::NativeWindow(Box::new(error)));
            }
        }
    }

    /// g_application_activate: a remote instance forwards Activate with its platform data to
    /// the primary; a registered primary emits activate.
    pub fn activate(&self) -> Result<(), ApplicationError> {
        if !self.is_registered() {
            return Err(ApplicationError::NotStarted);
        }
        if let Some(bus) = self.bus().filter(|bus| bus.remote) {
            bus.call_primary(
                BUS_APPLICATION_INTERFACE,
                "Activate",
                vec![application_platform_data()],
            );
            return Ok(());
        }
        self.0.activate.emit(&());
        Ok(())
    }

    /// g_application_open: requires HANDLES_OPEN and at least one URI; remote instances forward
    /// Open to the primary, a primary emits open.
    pub fn open(&self, uris: &[String], hint: &str) -> Result<(), ApplicationError> {
        if !self.get_flags().contains(ApplicationFlags::HANDLES_OPEN) {
            return Err(ApplicationError::FlagRequired);
        }
        if uris.is_empty() || uris.iter().any(|uri| uri.contains('\0')) || hint.contains('\0') {
            return Err(ApplicationError::InvalidName);
        }
        if !self.is_registered() {
            return Err(ApplicationError::NotStarted);
        }
        if let Some(bus) = self.bus().filter(|bus| bus.remote) {
            let body = vec![
                string_array(uris.to_vec()),
                V::String(hint.to_owned()),
                application_platform_data(),
            ];
            bus.call_primary(BUS_APPLICATION_INTERFACE, "Open", body);
            return Ok(());
        }
        self.0.open.emit(&ApplicationOpenRequest {
            uris: uris.to_vec(),
            hint: hint.to_owned(),
        });
        Ok(())
    }

    /// g_action_group_activate_action on the application: remote instances send
    /// org.gtk.Actions.Activate to the primary; local ones activate the app action.
    pub fn activate_named_action(
        &self,
        name: &str,
        parameter: Option<&VariantValue>,
    ) -> Result<(), ApplicationError> {
        if let Some(bus) = self.bus().filter(|bus| bus.remote) {
            let parameter = match parameter {
                Some(value) => vec![V::Variant(Box::new(
                    variant_to_bus(value).ok_or(ApplicationError::UnsupportedDetailedTarget)?,
                ))],
                None => Vec::new(),
            };
            let body = vec![
                V::String(name.to_owned()),
                V::Array {
                    element_signature: "v".to_owned(),
                    values: parameter,
                },
                application_platform_data(),
            ];
            bus.call_primary(BUS_ACTIONS_INTERFACE, "Activate", body);
            return Ok(());
        }
        let legacy = self
            .0
            .actions
            .borrow()
            .iter()
            .filter_map(|(key, action)| Some((key.split_once('.')?.1.to_owned(), action.clone())))
            .collect();
        activate_group_action(&self.0.parameter_actions, legacy, name, parameter.cloned())
    }

    /// g_action_group_list_actions: the primary's names as described for a remote instance.
    pub fn list_actions(&self) -> Vec<String> {
        if let Some(bus) = self.bus().filter(|bus| bus.remote) {
            return bus.remote_actions.clone();
        }
        let mut names = self.0.parameter_actions.list_actions();
        names.extend(
            self.0
                .actions
                .borrow()
                .keys()
                .filter_map(|name| name.split_once('.').map(|(_, name)| name.to_owned())),
        );
        names.sort();
        names.dedup();
        names
    }

    /// Waits until queued bus messages (remote forwards, replies, signals) are written.
    pub fn flush(&self) -> bool {
        self.bus().is_none_or(|bus| bus.worker.flush())
    }

    pub fn connect_activate(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.activate.connect(callback)
    }

    pub fn connect_open(&self, callback: impl Fn(&ApplicationOpenRequest) + 'static) -> HandlerId {
        self.0.open.connect(callback)
    }

    /// name-lost: a handler returning true keeps running; otherwise the application quits.
    pub fn connect_name_lost(&self, callback: impl Fn(&()) -> bool + 'static) -> HandlerId {
        self.0.name_lost.connect(callback)
    }

    /// GtkApplication's dbus publish_menu: unexport the previous model, then export the new one
    /// at "<object path>/menus/<name>".
    fn publish_menu(&self, name: &str, menu: Option<&ApplicationMenu>) {
        let Some(bus) = self.bus().filter(|bus| !bus.remote) else {
            return;
        };
        let slot = if name == APPLICATION_APP_MENU_NAME {
            &bus.app_menu
        } else {
            &bus.menubar
        };
        let retired = slot.replace(None);
        drop(retired);
        if let Some(menu) = menu {
            let commands = bus.worker.commands.clone();
            let export = MenuExport::new(bus.menu_path(name), self, commands, menu);
            slot.replace(Some(export));
        }
    }

    /// gtk_application_impl_dbus_window_added: an ApplicationWindow's actions are exported at
    /// "<object path>/window/<id>"; realized windows get the X11 application properties.
    fn bus_window_added(&self, window: &Window) -> Option<HandlerId> {
        let bus = self.bus().filter(|bus| !bus.remote)?;
        let entry = {
            let windows = self.0.windows.borrow();
            windows
                .iter()
                .find(|entry| entry.window.owner_id() == window.owner_id())
                .map(|entry| (entry.id, entry.body.clone()))
        };
        let (id, body) = entry?;
        if let Some(body) = &body {
            let export = ActionExport::new(
                bus.window_path(id),
                ActionOwner::Window(Rc::downgrade(body)),
                body.parameter_actions.clone(),
            );
            bus.windows.borrow_mut().insert(id, export);
        }
        if window.widget().get_realized() {
            self.publish_window_properties(window);
        }
        let weak = self.downgrade();
        let target = window.downgrade();
        let handler = window.widget().connect_native_lifecycle(
            crate::widget::WidgetNativeLifecycleKind::Realize,
            true,
            move |_| {
                if let (Some(application), Some(window)) = (weak.upgrade(), target.upgrade()) {
                    application.publish_window_properties(&window);
                }
            },
        );
        match handler {
            Ok(handler) => Some(handler),
            Err(error) => {
                self.store_error(error.into());
                None
            }
        }
    }

    fn bus_window_removed(&self, id: u32) {
        if let Some(bus) = self.bus() {
            let retired = bus.windows.borrow_mut().remove(&id);
            drop(retired);
        }
    }

    /// GtkApplicationImplX11 handle_window_realize: the application id, unique bus name, object
    /// paths and window path as UTF8_STRING properties of the window's X11 window.
    fn publish_window_properties(&self, window: &Window) {
        let Some(bus) = self.bus().filter(|bus| !bus.remote) else {
            return;
        };
        let Some(native) = window.widget().get_window() else {
            return;
        };
        let window_path = {
            let windows = self.0.windows.borrow();
            windows
                .iter()
                .find(|entry| entry.window.owner_id() == window.owner_id())
                .filter(|entry| entry.body.is_some())
                .map(|entry| bus.window_path(entry.id))
        };
        let properties = [
            (X11_APPLICATION_ID_PROPERTY, self.0.id.clone()),
            (X11_UNIQUE_BUS_NAME_PROPERTY, Some(bus.unique_name.clone())),
            (X11_APPLICATION_PATH_PROPERTY, Some(bus.object_path.clone())),
            (X11_WINDOW_PATH_PROPERTY, window_path),
            (
                X11_APP_MENU_PATH_PROPERTY,
                bus.exported_menu_path(&bus.app_menu),
            ),
            (
                X11_MENUBAR_PATH_PROPERTY,
                bus.exported_menu_path(&bus.menubar),
            ),
        ];
        let weak = self.downgrade();
        self.0.runtime.context().spawn_local(async move {
            for (name, value) in properties {
                if let Err(error) = native.set_utf8_property(name, value.as_deref()).await {
                    if let Some(application) = weak.upgrade() {
                        let error = crate::window::WindowNativeError::Native(error);
                        application.store_error(ApplicationError::NativeWindow(Box::new(error)));
                    }
                    return;
                }
            }
        });
    }

    /// Records an action addition for the org.gtk.Actions export that owns the name.
    fn note_exported_action(&self, window: Option<u32>, name: &str) {
        let Some(bus) = self.bus() else {
            return;
        };
        match window {
            None => {
                if let Some(export) = &bus.app_actions {
                    export.note_added(name);
                }
            }
            Some(id) => {
                if let Some(export) = bus.windows.borrow().get(&id) {
                    export.note_added(name);
                }
            }
        }
    }

    /// One poll pass: dispatch received messages, then flush merged action changes; false once
    /// the worker stopped.
    fn dispatch_bus(&self) -> bool {
        let Some(bus) = self.bus() else {
            return false;
        };
        let (messages, failures, closed) = bus.worker.drain();
        for message in messages {
            match message.kind {
                BusMessageKind::MethodCall => {
                    let result = self.handle_bus_call(&bus, &message);
                    if message.flags & crate::desktop_bus::BUS_NO_REPLY_EXPECTED != 0 {
                        continue;
                    }
                    let command = match result {
                        BusCallResult::Reply(body) => BusCommand::Reply {
                            request: message,
                            body,
                        },
                        BusCallResult::Error(name, text) => BusCommand::ReplyError {
                            request: message,
                            name,
                            text,
                        },
                    };
                    bus.worker.submit(command);
                }
                BusMessageKind::Signal => self.handle_bus_signal(&bus, &message),
                BusMessageKind::MethodReturn | BusMessageKind::Error
                    if message.reply_serial.is_some()
                        && message.reply_serial == bus.command_line_call.get() =>
                {
                    let status = match (message.kind, message.body.as_slice()) {
                        (BusMessageKind::MethodReturn, [V::I32(status)]) => *status,
                        _ => COMMAND_LINE_FAILURE_STATUS,
                    };
                    bus.command_line_call.set(None);
                    bus.command_line_status.set(Some(status));
                    self.0.main_loop.main_quit();
                }
                _ => {}
            }
        }
        bus.flush_action_changes();
        for failure in failures {
            self.store_error(ApplicationError::Bus(failure));
        }
        if closed && bus.command_line_call.take().is_some() {
            bus.command_line_status
                .set(Some(COMMAND_LINE_FAILURE_STATUS));
            self.0.main_loop.main_quit();
        }
        !closed
    }

    fn handle_bus_signal(&self, bus: &ApplicationBus, message: &BusMessage) {
        if message.sender.as_deref() != Some(SESSION_DAEMON) {
            return;
        }
        match (message.member.as_deref(), message.body.as_slice()) {
            (Some("NameLost"), [V::String(name)]) if bus.bus_name.as_deref() == Some(name) => {
                if self.0.name_lost.emit_handled(&()).is_none() {
                    self.quit();
                }
            }
            (Some("NameOwnerChanged"), [V::String(name), V::String(_), V::String(owner)])
                if owner.is_empty() && bus.watched.borrow_mut().remove(name) =>
            {
                for slot in [&bus.app_menu, &bus.menubar] {
                    let export = slot.borrow().clone();
                    if let Some(export) = export {
                        export.remote_vanished(name);
                    }
                }
            }
            _ => {}
        }
    }

    // Menu subscribers are watched like g_bus_watch_name_on_connection so a vanished client
    // loses its subscriptions.
    fn watch_bus_sender(&self, bus: &ApplicationBus, sender: &str) {
        if sender.is_empty() || !bus.watched.borrow_mut().insert(sender.to_owned()) {
            return;
        }
        let rule = format!(
            "type='signal',sender='{SESSION_DAEMON}',interface='{SESSION_DAEMON}',\
member='NameOwnerChanged',arg0='{sender}'"
        );
        bus.worker.submit(BusCommand::AddMatch(rule));
    }

    fn handle_bus_call(&self, bus: &ApplicationBus, message: &BusMessage) -> BusCallResult {
        let path = message.path.as_deref().unwrap_or("");
        let interface = message.interface.as_deref().unwrap_or("");
        let member = message.member.as_deref().unwrap_or("");
        if interface == BUS_PEER_INTERFACE {
            return match member {
                "Ping" => BusCallResult::Reply(Vec::new()),
                "GetMachineId" => match machine_id() {
                    Some(id) => BusCallResult::Reply(vec![V::String(id)]),
                    None => BusCallResult::Error(BUS_ERROR_FAILED, "machine id".to_owned()),
                },
                _ => BusCallResult::unknown_method(message),
            };
        }
        if path == APPLICATION_COMMAND_LINE_PATH && interface == BUS_COMMAND_LINE_INTERFACE {
            return match (member, message.body.as_slice()) {
                ("Print", [V::String(text)]) => {
                    print!("{text}");
                    BusCallResult::Reply(Vec::new())
                }
                ("PrintError", [V::String(text)]) => {
                    eprint!("{text}");
                    BusCallResult::Reply(Vec::new())
                }
                _ => BusCallResult::unknown_method(message),
            };
        }
        if bus.remote {
            return BusCallResult::Error(BUS_ERROR_UNKNOWN_OBJECT, path.to_owned());
        }
        for slot in [&bus.app_menu, &bus.menubar] {
            let export = slot.borrow().clone();
            if let Some(export) = export.filter(|export| export.path() == path) {
                if interface != BUS_MENUS_INTERFACE {
                    return BusCallResult::unknown_method(message);
                }
                if member == "Start" {
                    self.watch_bus_sender(bus, message.sender.as_deref().unwrap_or(""));
                }
                return export.call(message);
            }
        }
        let window = path
            .strip_prefix(bus.object_path.as_str())
            .and_then(|rest| rest.strip_prefix(APPLICATION_WINDOW_PATH))
            .and_then(|id| id.parse::<u32>().ok());
        if let Some(id) = window {
            let windows = bus.windows.borrow();
            return match windows.get(&id) {
                Some(export) if interface == BUS_ACTIONS_INTERFACE => export.call(self, message),
                Some(_) => BusCallResult::unknown_method(message),
                None => BusCallResult::Error(BUS_ERROR_UNKNOWN_OBJECT, path.to_owned()),
            };
        }
        if path != bus.object_path {
            return BusCallResult::Error(BUS_ERROR_UNKNOWN_OBJECT, path.to_owned());
        }
        let freedesktop = interface == BUS_FREEDESKTOP_APPLICATION_INTERFACE && self.0.id.is_some();
        match (interface, member, message.body.as_slice()) {
            (BUS_ACTIONS_INTERFACE, ..) => match &bus.app_actions {
                Some(export) => export.call(self, message),
                None => BusCallResult::unknown_method(message),
            },
            (_, "Activate", [platform])
                if interface == BUS_APPLICATION_INTERFACE || freedesktop =>
            {
                self.before_emit(platform);
                self.0.activate.emit(&());
                BusCallResult::Reply(Vec::new())
            }
            (
                BUS_APPLICATION_INTERFACE,
                "Open",
                [V::Array { values, .. }, V::String(hint), platform],
            ) => self.bus_open(bus_strings(values), hint.clone(), platform),
            (_, "Open", [V::Array { values, .. }, platform]) if freedesktop => {
                self.bus_open(bus_strings(values), String::new(), platform)
            }
            (_, "ActivateAction", [V::String(name), V::Array { values, .. }, platform])
                if freedesktop =>
            {
                let parameter = match values.as_slice() {
                    [] => None,
                    [V::Variant(value)] => bus_to_variant(value),
                    _ => return BusCallResult::invalid("parameter".to_owned()),
                };
                self.before_emit(platform);
                let result = match &bus.app_actions {
                    Some(export) => export.activate(name, parameter),
                    None => Err(ApplicationError::InvalidName),
                };
                if let Err(error) = result {
                    self.store_error(error);
                }
                BusCallResult::Reply(Vec::new())
            }
            (
                BUS_APPLICATION_INTERFACE,
                "CommandLine",
                [V::ObjectPath(object), V::Array { values, .. }, platform],
            ) => {
                if !self
                    .get_flags()
                    .contains(ApplicationFlags::HANDLES_COMMAND_LINE)
                {
                    return BusCallResult::Error(
                        BUS_ERROR_NOT_SUPPORTED,
                        "the application does not handle command lines".to_owned(),
                    );
                }
                self.before_emit(platform);
                let remote = CommandLineRemote {
                    bus: Rc::downgrade(&self.bus().expect("dispatching bus")),
                    sender: message.sender.clone().unwrap_or_default(),
                    path: object.clone(),
                };
                let command_line = ApplicationCommandLine::from_bus(values, platform, remote);
                let status = self.emit_command_line(&command_line);
                BusCallResult::Reply(vec![V::I32(status)])
            }
            _ => BusCallResult::unknown_method(message),
        }
    }

    fn bus_open(&self, uris: Vec<String>, hint: String, platform: &V) -> BusCallResult {
        self.before_emit(platform);
        self.0.open.emit(&ApplicationOpenRequest { uris, hint });
        BusCallResult::Reply(Vec::new())
    }
}
