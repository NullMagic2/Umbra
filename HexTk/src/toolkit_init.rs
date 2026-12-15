//! Module: hex_toolkit.toolkit_init
//! Purpose: Own GTK program initialization, GTK option parsing, modules and gtk_test helpers.
//! Created: 2026-11-11
//! Architecture: GtkInitialization wraps one ApplicationRuntime and its display manager's GDK
//! authority. Parsing applies GTK_DEBUG, GTK_MODULES and the gtk option group; every opened
//! display then receives settings files, XSettings, theme, icon theme and module bindings.
//! Locale is message-language state (no libc setlocale); modules are Rust callbacks. Test helpers
//! parse g_test_init options, keep a type registry and build or click real widgets.
//! Provenance: GTK3.24.52 gtkmain.c, gtkmodules.c and gtktestutils.c, GTK contributors,
//! LGPL-2.0-or-later; independently written Rust behavior.

use crate::application::ApplicationRuntime;
use crate::gdk_desktop::GdkNativeDisplay;
use crate::settings::{Settings, SettingsDirectories};
use crate::signal::HandlerId;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io::Write;
use std::rc::{Rc, Weak};

/// Xlib waits without a deadline; the Rust worker needs a finite one for the initial connect.
pub const GTK_DISPLAY_OPEN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);
const GTK_OPTION_GROUP_NAME: &str = "gtk";
const GTK_OPTION_GROUP_DESCRIPTION: &str = "GTK+ Options";
const GTK_OPTION_GROUP_HELP: &str = "Show GTK+ Options";
const GTK_DEBUG_ENVIRONMENT: &str = "GTK_DEBUG";
const GTK_MODULES_ENVIRONMENT: &str = "GTK_MODULES";
const DISPLAY_ENVIRONMENT: &str = "DISPLAY";
const XAUTHORITY_ENVIRONMENT: &str = "XAUTHORITY";
const XAUTHORITY_FILE_NAME: &str = ".Xauthority";
const MIT_COOKIE_NAME: &[u8] = b"MIT-MAGIC-COOKIE-1";
const XAUTH_FAMILY_LOCAL: u16 = 256;
const XAUTH_FAMILY_WILD: u16 = 65535;
const XAUTH_COOKIE_BYTES: usize = 16;
const HOSTNAME_FILE: &str = "/proc/sys/kernel/hostname";
const PROCESS_STATUS_FILE: &str = "/proc/self/status";
const MODULE_SEPARATOR: char = ':';
const DEBUG_SEPARATORS: [char; 5] = [':', ';', ',', ' ', '\t'];
const IGNORED_MODULES: [&str; 2] = ["gail", "atk-bridge"];
const C_LOCALE: &str = "C";
const HELP_OPTION_WIDTH: usize = 28;
const SETUID_MESSAGE: &str = "This process is currently running setuid or setgid.\nThis is not a \
supported use of GTK+. You must create a helper\nprogram instead. For further details, see:\n\n    \
http://www.gtk.org/setuid.html\n\nRefusing to initialize GTK+.";

/// GTK3 debug keys and their GtkDebugFlag bits, in gtkmain.c order.
pub const GTK_DEBUG_KEYS: [(&str, u32); 22] = [
    ("misc", 1 << 0),
    ("plugsocket", 1 << 1),
    ("text", 1 << 2),
    ("tree", 1 << 3),
    ("updates", 1 << 4),
    ("keybindings", 1 << 5),
    ("multihead", 1 << 6),
    ("modules", 1 << 7),
    ("geometry", 1 << 8),
    ("icontheme", 1 << 9),
    ("printing", 1 << 10),
    ("builder", 1 << 11),
    ("size-request", 1 << 12),
    ("no-css-cache", 1 << 13),
    ("baselines", 1 << 14),
    ("pixel-cache", 1 << 15),
    ("no-pixel-cache", 1 << 16),
    ("interactive", 1 << 17),
    ("touchscreen", 1 << 18),
    ("actions", 1 << 19),
    ("resize", 1 << 20),
    ("layout", 1 << 21),
];

#[derive(Debug)]
pub enum GtkInitError {
    /// The process runs setuid or setgid, which GTK refuses.
    Setuid,
    UnknownOption(String),
    MissingValue(String),
    InvalidValue {
        option: String,
        value: String,
    },
    Callback {
        option: String,
        message: String,
    },
    Gdk(crate::gdk_program::GdkProgramError),
    /// The default display could not be opened; the name is the one GTK reports.
    CannotOpenDisplay(String),
}

impl std::fmt::Display for GtkInitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::CannotOpenDisplay(name) => write!(f, "Cannot open display: {name}"),
            Self::UnknownOption(option) => write!(f, "Unknown option {option}"),
            Self::MissingValue(option) => write!(f, "Missing argument for {option}"),
            other => write!(f, "GTK initialization: {other:?}"),
        }
    }
}

impl std::error::Error for GtkInitError {}

/// GOption argument kinds supported for application entries passed to init_with_args.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GtkOptionArg {
    None,
    String,
    Int,
    Double,
}

#[derive(Clone, Debug, PartialEq)]
pub enum GtkOptionValue {
    Flag,
    Text(String),
    Int(i32),
    Double(f64),
}

pub type GtkOptionCallback = dyn Fn(&GtkOptionValue) -> Result<(), String>;

/// One application option; the callback receives each parsed occurrence immediately, like a
/// G_OPTION_ARG_CALLBACK entry, and its error message aborts parsing.
#[derive(Clone)]
pub struct GtkOptionEntry {
    pub long_name: String,
    pub short_name: Option<char>,
    pub arg: GtkOptionArg,
    pub description: String,
    pub arg_description: Option<String>,
    pub callback: Rc<GtkOptionCallback>,
}

/// GTK's own entries: name, argument description and help text.
const GTK_OPTION_SPECS: [(&str, Option<&str>, &str); 4] = [
    (
        "gtk-module",
        Some("MODULES"),
        "Load additional GTK+ modules",
    ),
    ("g-fatal-warnings", None, "Make all warnings fatal"),
    ("gtk-debug", Some("FLAGS"), "GTK+ debugging flags to set"),
    (
        "gtk-no-debug",
        Some("FLAGS"),
        "GTK+ debugging flags to unset",
    ),
];

/// GLib debug-string parsing: "help" lists keys, "all" selects every key and inverts any
/// listed with it; otherwise listed keys are combined case-insensitively.
pub fn parse_debug_string(value: &str, keys: &[(&str, u32)]) -> u32 {
    let tokens: Vec<&str> = value
        .split(DEBUG_SEPARATORS)
        .filter(|token| !token.is_empty())
        .collect();
    if value.trim() == "help" {
        let mut stderr = std::io::stderr().lock();
        let _ = writeln!(stderr, "Supported debug values:");
        for (name, _) in keys {
            let _ = write!(stderr, " {name}");
        }
        let _ = writeln!(stderr, " all help");
        return 0;
    }
    let selected = tokens.iter().fold(0, |flags, token| {
        keys.iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(token))
            .map_or(flags, |(_, bit)| flags | bit)
    });
    if tokens.iter().any(|token| token.eq_ignore_ascii_case("all")) {
        let all = keys.iter().fold(0, |flags, (_, bit)| flags | bit);
        return all & !selected;
    }
    selected
}

fn warn(message: &str) {
    let _ = writeln!(std::io::stderr().lock(), "Hex Toolkit: {message}");
}

/// Real and effective user or group ids differ in /proc/self/status; other platforms report
/// no setuid state.
fn running_setuid() -> bool {
    let Ok(status) = std::fs::read_to_string(PROCESS_STATUS_FILE) else {
        return false;
    };
    status.lines().any(|line| {
        let ids = line
            .strip_prefix("Uid:")
            .or_else(|| line.strip_prefix("Gid:"));
        ids.is_some_and(|ids| {
            let mut fields = ids.split_whitespace();
            fields.next() != fields.next()
        })
    })
}

fn read_xauth_field<'a>(data: &mut &'a [u8]) -> Option<&'a [u8]> {
    let (length, rest) = data.split_first_chunk::<2>()?;
    let length = usize::from(u16::from_be_bytes(*length));
    let (field, rest) = (rest.get(..length)?, rest.get(length..)?);
    *data = rest;
    Some(field)
}

/// Xlib's authority lookup for a local display: the first MIT cookie whose family is local
/// (matching this host) or wild and whose display number matches; malformed files yield None.
pub fn xauthority_cookie(display_name: &str) -> Option<crate::x11::X11Cookie> {
    let display = crate::x11::X11Display::parse(display_name).ok()?;
    let path = std::env::var_os(XAUTHORITY_ENVIRONMENT)
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|home| std::path::Path::new(&home).join(XAUTHORITY_FILE_NAME))
        })?;
    let file = std::fs::read(path).ok()?;
    let hostname = std::fs::read_to_string(HOSTNAME_FILE).unwrap_or_default();
    let number = display.display.to_string();
    let mut data = file.as_slice();
    while !data.is_empty() {
        let (family, rest) = data.split_first_chunk::<2>()?;
        data = rest;
        let family = u16::from_be_bytes(*family);
        let address = read_xauth_field(&mut data)?;
        let entry_number = read_xauth_field(&mut data)?;
        let name = read_xauth_field(&mut data)?;
        let cookie = read_xauth_field(&mut data)?;
        let host_matches = family == XAUTH_FAMILY_WILD
            || family == XAUTH_FAMILY_LOCAL && address == hostname.trim().as_bytes();
        let number_matches = entry_number.is_empty() || entry_number == number.as_bytes();
        if host_matches && number_matches && name == MIT_COOKIE_NAME {
            let bytes: [u8; XAUTH_COOKIE_BYTES] = cookie.try_into().ok()?;
            return Some(crate::x11::X11Cookie::from_bytes(bytes));
        }
    }
    None
}

/// A registered Rust module: init receives the saved program arguments; display_init marks the
/// module multihead-aware and runs for every open and later-opened display.
#[derive(Clone)]
pub struct GtkModule {
    pub init: Rc<dyn Fn(&mut Vec<String>)>,
    pub display_init: Option<Rc<dyn Fn(&GdkNativeDisplay)>>,
}

struct LoadedModule {
    name: String,
    module: GtkModule,
    references: usize,
}

struct ModuleRegistryInner {
    available: RefCell<BTreeMap<String, GtkModule>>,
    loaded: RefCell<Vec<LoadedModule>>,
    arguments: RefCell<Vec<String>>,
    default_display_opened: Cell<bool>,
    manager: crate::gdk_desktop::GdkNativeDisplayManager,
}

/// GTK's module list: names resolve against registered Rust modules instead of shared objects.
/// Loading references a module; the last unreference unloads it.
#[derive(Clone)]
pub struct GtkModuleRegistry(Rc<ModuleRegistryInner>);

impl GtkModuleRegistry {
    pub fn new(manager: &crate::gdk_desktop::GdkNativeDisplayManager) -> Self {
        Self(Rc::new(ModuleRegistryInner {
            available: RefCell::new(BTreeMap::new()),
            loaded: RefCell::new(Vec::new()),
            arguments: RefCell::new(Vec::new()),
            default_display_opened: Cell::new(false),
            manager: manager.clone(),
        }))
    }

    pub fn register(&self, name: &str, module: GtkModule) {
        let replaced = self
            .0
            .available
            .borrow_mut()
            .insert(name.to_owned(), module);
        drop(replaced);
    }

    pub fn loaded_names(&self) -> Vec<String> {
        let loaded = self.0.loaded.borrow();
        loaded.iter().map(|module| module.name.clone()).collect()
    }

    /// Loads a colon-separated list and returns the referenced names; unknown names produce
    /// GTK's "Failed to load module" message and gail/atk-bridge are ignored.
    pub fn load_modules(&self, list: &str) -> Vec<String> {
        let mut referenced: Vec<String> = Vec::new();
        for name in list.split(MODULE_SEPARATOR).filter(|name| !name.is_empty()) {
            if IGNORED_MODULES.contains(&name) {
                continue;
            }
            if self.load_module(name) {
                if !referenced.iter().any(|old| old == name) {
                    referenced.push(name.to_owned());
                }
            } else {
                warn(&format!("Failed to load module \"{name}\""));
            }
        }
        referenced
    }

    fn load_module(&self, name: &str) -> bool {
        if let Some(loaded) = self
            .0
            .loaded
            .borrow_mut()
            .iter_mut()
            .find(|module| module.name == name)
        {
            loaded.references += 1;
            return true;
        }
        let Some(module) = self.0.available.borrow().get(name).cloned() else {
            return false;
        };
        self.0.loaded.borrow_mut().push(LoadedModule {
            name: name.to_owned(),
            module: module.clone(),
            references: 1,
        });
        if self.0.default_display_opened.get() || module.display_init.is_some() {
            self.run_init(&module);
        }
        if let Some(display_init) = &module.display_init {
            for display in self.0.manager.list_displays() {
                display_init(&display);
            }
        }
        true
    }

    fn run_init(&self, module: &GtkModule) {
        let mut arguments = self.0.arguments.take();
        (module.init)(&mut arguments);
        self.0.arguments.replace(arguments);
    }

    pub fn unref_modules(&self, names: &[String]) {
        let mut loaded = self.0.loaded.borrow_mut();
        for name in names {
            if let Some(index) = loaded.iter().position(|module| &module.name == name) {
                loaded[index].references -= 1;
                if loaded[index].references == 0 {
                    drop(loaded.remove(index));
                }
            }
        }
    }

    fn snapshot(&self) -> Vec<GtkModule> {
        let loaded = self.0.loaded.borrow();
        loaded.iter().map(|module| module.module.clone()).collect()
    }

    fn display_opened(&self, display: &GdkNativeDisplay) {
        for module in self.snapshot() {
            if let Some(display_init) = &module.display_init {
                display_init(display);
            }
        }
    }

    // Modules without a display hook initialize once, when a default display first exists.
    fn default_display_changed(&self, display: Option<&GdkNativeDisplay>) {
        if display.is_none() || self.0.default_display_opened.replace(true) {
            return;
        }
        for module in self.snapshot() {
            if module.display_init.is_none() {
                self.run_init(&module);
            }
        }
    }

    /// Follows gtk-modules: each change references the new list before releasing the old one.
    pub fn bind_settings(&self, settings: &Settings) -> GtkModuleSettingsBinding {
        let inner = Rc::new(ModuleBindingInner {
            registry: self.clone(),
            settings: settings.clone(),
            referenced: RefCell::new(Vec::new()),
            handler: Cell::new(None),
        });
        inner.refresh();
        let weak = Rc::downgrade(&inner);
        let handler = settings.connect_changed(move |change| {
            if change.name == crate::settings::MODULES_SETTING {
                if let Some(inner) = weak.upgrade() {
                    inner.refresh();
                }
            }
        });
        inner.handler.set(Some(handler));
        GtkModuleSettingsBinding(inner)
    }
}

struct ModuleBindingInner {
    registry: GtkModuleRegistry,
    settings: Settings,
    referenced: RefCell<Vec<String>>,
    handler: Cell<Option<HandlerId>>,
}

impl ModuleBindingInner {
    fn refresh(&self) {
        let list = match self.settings.get(crate::settings::MODULES_SETTING) {
            Ok(crate::settings::SettingValue::Text(Some(list))) => list,
            _ => String::new(),
        };
        let next = self.registry.load_modules(&list);
        let previous = self.referenced.replace(next);
        self.registry.unref_modules(&previous);
    }
}

impl Drop for ModuleBindingInner {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.settings.disconnect(handler);
        }
        self.registry.unref_modules(self.referenced.get_mut());
    }
}

/// Holds the modules referenced by one display's gtk-modules setting.
pub struct GtkModuleSettingsBinding(Rc<ModuleBindingInner>);

impl GtkModuleSettingsBinding {
    pub fn referenced(&self) -> Vec<String> {
        self.0.referenced.borrow().clone()
    }
}

/// Per-display services installed when a display opens after GTK initialization.
pub struct GtkDisplayServices {
    display: GdkNativeDisplay,
    settings: Settings,
    _style: crate::settings::SettingsStyleBinding,
    _icon_theme: Option<crate::settings::SettingsIconThemeBinding>,
    _modules: GtkModuleSettingsBinding,
    _im_modules: crate::settings::SettingsImModuleBinding,
}

impl GtkDisplayServices {
    pub fn display(&self) -> GdkNativeDisplay {
        self.display.clone()
    }

    pub fn settings(&self) -> Settings {
        self.settings.clone()
    }
}

struct InitInner {
    runtime: ApplicationRuntime,
    gdk: crate::gdk_program::GdkInitialization,
    directories: SettingsDirectories,
    style: crate::style_context::StyleEnvironment,
    css: crate::css::CssProviders,
    translations: crate::localization::TranslationContext,
    directions: crate::widget::WidgetDirectionDefaults,
    modules: GtkModuleRegistry,
    setlocale: Cell<bool>,
    forced_locale: RefCell<Option<Vec<u8>>>,
    pre_initialized: Cell<bool>,
    initialized: Cell<bool>,
    fatal_warnings: Cell<bool>,
    modules_argument: RefCell<Option<String>>,
    services: RefCell<Vec<GtkDisplayServices>>,
    handlers: RefCell<Vec<HandlerId>>,
}

impl Drop for InitInner {
    fn drop(&mut self) {
        let manager = self.runtime.display_manager();
        for handler in self.handlers.get_mut().drain(..) {
            manager.disconnect(handler);
        }
    }
}

/// The explicit GTK initialization authority of one ApplicationRuntime: GTK's process-wide
/// pre-initialized/initialized state, locale switch, module list and display services.
#[derive(Clone)]
pub struct GtkInitialization(Rc<InitInner>);

#[derive(Clone)]
pub struct WeakGtkInitialization(Weak<InitInner>);

impl WeakGtkInitialization {
    pub fn upgrade(&self) -> Option<GtkInitialization> {
        self.0.upgrade().map(GtkInitialization)
    }
}

impl GtkInitialization {
    pub fn new(runtime: &ApplicationRuntime) -> Self {
        if let Some(existing) = runtime.gtk_initialization() {
            return existing;
        }
        let manager = runtime.display_manager();
        let style = runtime.window_environment().style_environment();
        // CSS url() images and resource icon paths read the runtime's registered resources.
        let resources = runtime.resource_registry().namespace();
        style.set_image_resources(Some(&resources));
        let _ = runtime
            .window_environment()
            .icon_theme()
            .set_resource_provider(Some(Rc::new(resources)));
        let initialization = Self(Rc::new(InitInner {
            runtime: runtime.clone(),
            gdk: crate::gdk_program::GdkInitialization::new(&manager),
            directories: SettingsDirectories::from_environment(),
            style,
            css: crate::css::CssProviders::new(),
            translations: crate::localization::TranslationContext::new(),
            directions: crate::widget::WidgetDirectionDefaults::default(),
            modules: GtkModuleRegistry::new(&manager),
            setlocale: Cell::new(true),
            forced_locale: RefCell::new(None),
            pre_initialized: Cell::new(false),
            initialized: Cell::new(false),
            fatal_warnings: Cell::new(false),
            modules_argument: RefCell::new(None),
            services: RefCell::new(Vec::new()),
            handlers: RefCell::new(Vec::new()),
        }));
        runtime.register_gtk_initialization(initialization.downgrade());
        initialization
    }

    pub fn downgrade(&self) -> WeakGtkInitialization {
        WeakGtkInitialization(Rc::downgrade(&self.0))
    }

    pub fn runtime(&self) -> ApplicationRuntime {
        self.0.runtime.clone()
    }

    pub fn style_environment(&self) -> crate::style_context::StyleEnvironment {
        self.0.style.clone()
    }

    pub fn css_providers(&self) -> crate::css::CssProviders {
        self.0.css.clone()
    }

    pub fn translations(&self) -> crate::localization::TranslationContext {
        self.0.translations.clone()
    }

    pub fn direction_defaults(&self) -> crate::widget::WidgetDirectionDefaults {
        self.0.directions.clone()
    }

    pub fn modules(&self) -> GtkModuleRegistry {
        self.0.modules.clone()
    }

    pub fn is_initialized(&self) -> bool {
        self.0.initialized.get()
    }

    pub fn fatal_warnings(&self) -> bool {
        self.0.fatal_warnings.get()
    }

    /// Settings of a display whose GTK services are installed, if it is still open.
    pub fn display_services(&self, display: &GdkNativeDisplay) -> Option<Settings> {
        let services = self.0.services.borrow();
        services
            .iter()
            .find(|entry| entry.display.identity() == display.identity() && !display.is_closed())
            .map(GtkDisplayServices::settings)
    }

    /// gtk_settings_get_for_screen: the screen's display settings with GTK's default services
    /// installed on first use; None for a closed or non-native screen.
    pub fn settings_get_for_screen(
        &self,
        screen: &crate::gdk_desktop::GdkNativeScreen,
    ) -> Option<Settings> {
        let display = screen.get_display().native_display()?;
        if display.is_closed() {
            return None;
        }
        self.install_display(&display);
        self.display_services(&display)
    }

    /// gtk_settings_get_default: settings of the default screen, or None without a display.
    pub fn settings_get_default(&self) -> Option<Settings> {
        let screen = self.0.runtime.display_manager().get_default_screen()?;
        self.settings_get_for_screen(&screen)
    }

    /// GTK's gtk_disable_setlocale: later initialization keeps the C message locale; a call after
    /// pre-initialization warns, as GTK does, and cannot undo the locale already selected.
    pub fn disable_setlocale(&self) {
        if self.0.pre_initialized.get() {
            warn("gtk_disable_setlocale() must be called before gtk_init()");
        }
        self.0.setlocale.set(false);
    }

    // Locale, GTK_DEBUG and GTK_MODULES are read once, before any option is parsed.
    fn pre_parse(&self) {
        if self.0.pre_initialized.replace(true) {
            return;
        }
        let forced = self.0.forced_locale.borrow().clone();
        let languages = match (forced, self.0.setlocale.get()) {
            (Some(locale), _) => crate::localization::RuntimeLanguages::default().resolve(&locale),
            (None, true) => crate::localization::MessageLanguages::from_environment(),
            (None, false) => crate::localization::MessageLanguages::from_resolved(&[C_LOCALE]),
        };
        match languages {
            Ok(languages) => {
                let locale = languages.names().first().cloned();
                let locale = locale.unwrap_or_else(|| C_LOCALE.to_owned());
                self.0.translations.set_languages(languages, &locale);
            }
            Err(_) => warn("Locale not supported by C library.\n\tUsing the fallback 'C' locale."),
        }
        if let Ok(value) = std::env::var(GTK_DEBUG_ENVIRONMENT) {
            let flags = parse_debug_string(&value, &GTK_DEBUG_KEYS);
            self.0.runtime.set_display_debug_flags(None, flags);
        }
        if let Ok(value) = std::env::var(GTK_MODULES_ENVIRONMENT) {
            self.0.modules_argument.replace(Some(value));
        }
    }

    fn append_module_argument(&self, value: &str) {
        if value.is_empty() {
            return;
        }
        let mut argument = self.0.modules_argument.borrow_mut();
        match argument.as_mut() {
            Some(list) => {
                list.push(MODULE_SEPARATOR);
                list.push_str(value);
            }
            None => *argument = Some(value.to_owned()),
        }
    }

    // Applies one GTK group option; returns false for names outside the group.
    fn apply_gtk_option(&self, name: &str, value: Option<&str>) -> bool {
        let debug = |value: Option<&str>| parse_debug_string(value.unwrap_or(""), &GTK_DEBUG_KEYS);
        let flags = self.0.runtime.get_display_debug_flags(None);
        match name {
            "gtk-module" => self.append_module_argument(value.unwrap_or("")),
            "g-fatal-warnings" => self.0.fatal_warnings.set(true),
            "gtk-debug" => self
                .0
                .runtime
                .set_display_debug_flags(None, flags | debug(value)),
            "gtk-no-debug" => self
                .0
                .runtime
                .set_display_debug_flags(None, flags & !debug(value)),
            _ => return false,
        }
        true
    }

    /// Post-parse initialization: saved module arguments, default direction from the message
    /// locale, command-line/environment modules, and services for open and later displays.
    fn post_parse(&self, arguments: &[String]) {
        if self.0.initialized.replace(true) {
            return;
        }
        self.0.modules.0.arguments.replace(arguments.to_vec());
        let direction = crate::localization::get_locale_direction(&self.0.translations);
        let direction = match direction {
            Ok(crate::text_attributes::TextDirection::RightToLeft) => {
                crate::widget_layout::WidgetLayoutDirection::RightToLeft
            }
            _ => crate::widget_layout::WidgetLayoutDirection::LeftToRight,
        };
        let _ = self.0.directions.set_default_direction(direction);
        if let Some(list) = self.0.modules_argument.take() {
            drop(self.0.modules.load_modules(&list));
        }
        let manager = self.0.runtime.display_manager();
        // gdk_event_handler_set(gtk_main_do_event): the displays' event sources on the runtime
        // context now deliver every GDK event to the runtime's widgets. As in GTK, it stays set.
        if let Some(events) = self.0.runtime.event_runtime() {
            // gtk_main_do_event feeds each display's current tooltip.
            events.install_display_tooltips();
            let events = events.downgrade();
            manager.event_queues().handler_set(Some(Rc::new(
                move |event: &crate::gdk_event::GdkEvent| {
                    if let Some(events) = events.upgrade() {
                        let _ = events.main_do_event(event);
                    }
                },
            )));
        }
        let weak = Rc::downgrade(&self.0);
        let opened = manager.connect_display_opened(move |display| {
            if let Some(inner) = weak.upgrade() {
                GtkInitialization(inner).install_display(display);
            }
        });
        let weak: Weak<InitInner> = Rc::downgrade(&self.0);
        let changed = manager.connect_default_changed(move |display| {
            if let Some(inner) = weak.upgrade() {
                inner.modules.default_display_changed(display.as_ref());
            }
        });
        self.0.handlers.borrow_mut().extend([opened, changed]);
        for display in manager.list_displays() {
            self.install_display(&display);
        }
        self.0
            .modules
            .default_display_changed(manager.get_default_display().as_ref());
    }

    /// Installs a display's defaults once: settings.ini, the XSETTINGS watch, theme and user CSS,
    /// the window icon theme, gtk-modules and gtk-im-module.
    fn install_display(&self, display: &GdkNativeDisplay) {
        self.0
            .services
            .borrow_mut()
            .retain(|entry| !entry.display.is_closed());
        if self.display_services(display).is_some() {
            return;
        }
        let Ok(settings) = display.get_settings() else {
            return;
        };
        self.0.modules.display_opened(display);
        settings.load_default_files(&self.0.directories);
        display.watch_native_settings(&self.0.runtime.context());
        let style = settings.bind_style(&self.0.style, &self.0.css, &self.0.directories);
        let icon_theme = self.0.runtime.window_environment().icon_theme();
        // CSS images and ordinary icon widgets share this environment's theme.
        let icon_theme = settings
            .bind_icon_theme(&icon_theme, &self.0.directories)
            .ok();
        let modules = self.0.modules.bind_settings(&settings);
        let im_modules =
            settings.bind_im_modules(&crate::im_context::ImModuleRegistry::get_default());
        self.0.services.borrow_mut().push(GtkDisplayServices {
            display: display.clone(),
            settings,
            _style: style,
            _icon_theme: icon_theme,
            _modules: modules,
            _im_modules: im_modules,
        });
    }

    /// GTK's option group; parsing it runs the pre- and post-parse hooks and, when requested,
    /// opens the default display.
    pub fn get_option_group(&self, open_default_display: bool) -> GtkOptionGroup {
        let program = self.0.gdk.program();
        let mut gdk_entries = Vec::new();
        crate::gdk_program::add_option_entries_libgtk_only(&program, &mut gdk_entries);
        GtkOptionGroup {
            init: self.clone(),
            open_default_display,
            gdk_entries,
        }
    }

    /// gtk_parse_args: GTK options are parsed and unknown ones kept; option errors only warn.
    /// False means setuid, or an initialized runtime whose default display cannot open.
    pub async fn parse_args(&self, arguments: &mut Vec<String>) -> bool {
        if self.is_initialized() {
            return self.open_default_display(arguments).await.is_ok();
        }
        if running_setuid() {
            warn(SETUID_MESSAGE);
            return false;
        }
        let group = self.get_option_group(false);
        if let Err(error) = group.parse_with(arguments, &[], true).await {
            warn(&error.to_string());
            group.init.post_parse(arguments);
        }
        true
    }

    /// gtk_init_check: parse_args, then open the default display; false when it cannot open.
    pub async fn init_check(&self, arguments: &mut Vec<String>) -> bool {
        if !self.parse_args(arguments).await {
            return false;
        }
        self.open_default_display(arguments).await.is_ok()
    }

    /// gtk_init: as init_check, but a display failure warns "cannot open display" and exits the
    /// process with status 1, as GTK does.
    pub async fn init(&self, arguments: &mut Vec<String>) -> GdkNativeDisplay {
        if self.init_check(arguments).await {
            if let Some(display) = self.0.runtime.display_manager().get_default_display() {
                return display;
            }
        }
        warn(&format!("cannot open display: {}", self.display_name()));
        std::process::exit(1);
    }

    /// gtk_init_with_args: GTK and application options with help, unknown options as errors;
    /// success also requires the default display to open. Help output exits with status 0.
    pub async fn init_with_args(
        &self,
        arguments: &mut Vec<String>,
        parameter_string: Option<&str>,
        entries: &[GtkOptionEntry],
    ) -> Result<GdkNativeDisplay, GtkInitError> {
        if !self.is_initialized() {
            if running_setuid() {
                return Err(GtkInitError::Setuid);
            }
            let group = self.get_option_group(false);
            if arguments
                .iter()
                .skip(1)
                .take_while(|argument| *argument != "--")
                .any(|argument| {
                    matches!(
                        argument.as_str(),
                        "-h" | "--help" | "--help-all" | "--help-gtk" | "-?"
                    )
                })
            {
                let program = arguments.first().map(String::as_str).unwrap_or("");
                print!("{}", group.help(program, parameter_string, entries));
                std::process::exit(0);
            }
            group.parse_with(arguments, entries, false).await?;
        }
        self.open_default_display(arguments).await
    }

    fn display_name(&self) -> String {
        self.0
            .gdk
            .program()
            .get_display_arg_name()
            .or_else(|| self.0.gdk.program().preferred_env_display_name())
            .unwrap_or_default()
    }

    /// gdk_display_open_default with the Xauthority cookie of the selected display name.
    async fn open_default_display(
        &self,
        arguments: &mut Vec<String>,
    ) -> Result<GdkNativeDisplay, GtkInitError> {
        if let Some(display) = self.0.runtime.display_manager().get_default_display() {
            return Ok(display);
        }
        let name = self.display_name();
        let cookie = xauthority_cookie(&name).or_else(|| {
            std::env::var(DISPLAY_ENVIRONMENT)
                .ok()
                .as_deref()
                .and_then(xauthority_cookie)
        });
        self.0
            .gdk
            .init_check(arguments, cookie, GTK_DISPLAY_OPEN_TIMEOUT)
            .await
            .map_err(|_| GtkInitError::CannotOpenDisplay(name))
    }

}

/// GTK's "gtk" option group with the GDK entries it embeds.
pub struct GtkOptionGroup {
    init: GtkInitialization,
    open_default_display: bool,
    gdk_entries: Vec<crate::gdk_program::GdkOptionEntry>,
}

enum OptionTarget<'a> {
    Gtk(&'static str, bool),
    Entry(&'a GtkOptionEntry),
}

impl GtkOptionGroup {
    pub fn name(&self) -> &'static str {
        GTK_OPTION_GROUP_NAME
    }

    pub fn description(&self) -> &'static str {
        GTK_OPTION_GROUP_DESCRIPTION
    }

    pub fn help_description(&self) -> &'static str {
        GTK_OPTION_GROUP_HELP
    }

    pub fn opens_default_display(&self) -> bool {
        self.open_default_display
    }

    /// Long names of every entry in the group, GDK entries included.
    pub fn entry_names(&self) -> Vec<&'static str> {
        let gtk = GTK_OPTION_SPECS.iter().map(|(name, _, _)| *name);
        gtk.chain(self.gdk_entries.iter().map(|entry| entry.long_name))
            .collect()
    }

    /// Parses the group alone, ignoring unknown options, as an application context would.
    pub async fn parse(&self, arguments: &mut Vec<String>) -> Result<(), GtkInitError> {
        self.parse_with(arguments, &[], true).await
    }

    fn help(
        &self,
        program: &str,
        parameter_string: Option<&str>,
        entries: &[GtkOptionEntry],
    ) -> String {
        let program = std::path::Path::new(program)
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let mut text = format!("Usage:\n  {program} [OPTION…]");
        if let Some(parameters) = parameter_string {
            text.push(' ');
            text.push_str(parameters);
        }
        text.push_str("\n\nHelp Options:\n");
        let line = |text: &mut String, option: String, description: &str| {
            text.push_str(&format!("  {option:<HELP_OPTION_WIDTH$} {description}\n"));
        };
        line(&mut text, "-h, --help".into(), "Show help options");
        line(&mut text, "--help-all".into(), "Show all help options");
        line(&mut text, "--help-gtk".into(), GTK_OPTION_GROUP_HELP);
        text.push_str(&format!("\n{GTK_OPTION_GROUP_DESCRIPTION}\n"));
        for (name, argument, description) in GTK_OPTION_SPECS {
            let option = argument.map_or_else(|| format!("--{name}"), |a| format!("--{name}={a}"));
            line(&mut text, option, description);
        }
        for entry in &self.gdk_entries {
            let option = format!("--{}={}", entry.long_name, entry.argument_name);
            line(&mut text, option, entry.description);
        }
        if !entries.is_empty() {
            text.push_str("\nApplication Options:\n");
            for entry in entries {
                let mut option = entry
                    .short_name
                    .map_or_else(String::new, |short| format!("-{short}, "));
                option.push_str(&format!("--{}", entry.long_name));
                if let Some(argument) = &entry.arg_description {
                    option.push_str(&format!("={argument}"));
                }
                line(&mut text, option, &entry.description);
            }
        }
        text.push('\n');
        text
    }

    fn target<'a>(&self, name: &str, entries: &'a [GtkOptionEntry]) -> Option<OptionTarget<'a>> {
        if let Some((name, argument, _)) = GTK_OPTION_SPECS.iter().find(|spec| spec.0 == name) {
            return Some(OptionTarget::Gtk(name, argument.is_some()));
        }
        entries
            .iter()
            .find(|entry| entry.long_name == name)
            .map(OptionTarget::Entry)
    }

    fn apply_entry(
        entry: &GtkOptionEntry,
        option: &str,
        value: Option<&str>,
    ) -> Result<(), GtkInitError> {
        let invalid = |value: &str| GtkInitError::InvalidValue {
            option: option.to_owned(),
            value: value.to_owned(),
        };
        let parsed = match (entry.arg, value) {
            (GtkOptionArg::None, _) => GtkOptionValue::Flag,
            (_, None) => return Err(GtkInitError::MissingValue(option.to_owned())),
            (GtkOptionArg::String, Some(value)) => GtkOptionValue::Text(value.to_owned()),
            (GtkOptionArg::Int, Some(value)) => {
                GtkOptionValue::Int(value.trim().parse().map_err(|_| invalid(value))?)
            }
            (GtkOptionArg::Double, Some(value)) => {
                GtkOptionValue::Double(value.trim().parse().map_err(|_| invalid(value))?)
            }
        };
        (entry.callback)(&parsed).map_err(|message| GtkInitError::Callback {
            option: option.to_owned(),
            message,
        })
    }

    /// One GOption pass: GTK/application entries (--name[=value], -x[value]) are consumed, GDK
    /// entries go to the GDK program; unknown options fail unless ignored.
    async fn parse_with(
        &self,
        arguments: &mut Vec<String>,
        entries: &[GtkOptionEntry],
        ignore_unknown: bool,
    ) -> Result<(), GtkInitError> {
        let init = &self.init;
        init.pre_parse();
        let mut kept = Vec::with_capacity(arguments.len());
        let mut index = 0;
        let mut separator = None;
        while index < arguments.len() {
            let argument = arguments[index].clone();
            index += 1;
            if index == 1 {
                kept.push(argument);
                continue;
            }
            if argument == "--" {
                separator = Some(kept.len());
                kept.extend(arguments[index - 1..].iter().cloned());
                break;
            }
            let (target, inline, option) = if let Some(long) = argument.strip_prefix("--") {
                let (name, inline) = long
                    .split_once('=')
                    .map_or((long, None), |(name, value)| (name, Some(value.to_owned())));
                (self.target(name, entries), inline, format!("--{name}"))
            } else if let Some(short) = argument.strip_prefix('-').filter(|short| !short.is_empty())
            {
                let mut characters = short.chars();
                let letter = characters.next();
                let rest: String = characters.collect();
                let entry = entries
                    .iter()
                    .find(|entry| entry.short_name.is_some() && entry.short_name == letter);
                let inline = (!rest.is_empty()).then_some(rest);
                (
                    entry.map(OptionTarget::Entry),
                    inline,
                    format!("-{}", letter.unwrap_or('-')),
                )
            } else {
                kept.push(argument);
                continue;
            };
            let Some(target) = target else {
                kept.push(argument);
                continue;
            };
            let takes_value = match &target {
                OptionTarget::Gtk(_, takes_value) => *takes_value,
                OptionTarget::Entry(entry) => entry.arg != GtkOptionArg::None,
            };
            let value = match (takes_value, inline) {
                (false, _) => None,
                (true, Some(value)) => Some(value),
                (true, None) => {
                    let value = arguments
                        .get(index)
                        .cloned()
                        .ok_or_else(|| GtkInitError::MissingValue(option.clone()))?;
                    index += 1;
                    Some(value)
                }
            };
            match target {
                OptionTarget::Gtk(name, _) => {
                    init.apply_gtk_option(name, value.as_deref());
                }
                OptionTarget::Entry(entry) => Self::apply_entry(entry, &option, value.as_deref())?,
            }
        }
        *arguments = kept;
        init.0
            .gdk
            .program()
            .parse_args(arguments)
            .map_err(GtkInitError::Gdk)?;
        if !ignore_unknown {
            let unknown = arguments
                .iter()
                .skip(1)
                .take_while(|argument| *argument != "--")
                .find(|argument| argument.starts_with('-') && argument.len() > 1);
            if let Some(unknown) = unknown {
                return Err(GtkInitError::UnknownOption(unknown.clone()));
            }
        }
        remove_separator(arguments, separator.is_some());
        init.post_parse(arguments);
        if self.open_default_display {
            let mut empty = Vec::new();
            init.open_default_display(&mut empty).await?;
        }
        Ok(())
    }
}

// GLib strips "--" unless unparsed arguments precede it and some follow it, or an argument
// after it starts with a dash.
fn remove_separator(arguments: &mut Vec<String>, present: bool) {
    let Some(position) = present
        .then(|| {
            arguments
                .iter()
                .skip(1)
                .position(|argument| argument == "--")
        })
        .flatten()
        .map(|position| position + 1)
    else {
        return;
    };
    let before = position > 1;
    let after = &arguments[position + 1..];
    let keep =
        (before && !after.is_empty()) || after.iter().any(|argument| argument.starts_with('-'));
    if !keep {
        arguments.remove(position);
    }
}

#[derive(Debug)]
pub enum GtkTestError {
    Widget(crate::widget::WidgetError),
    Window(crate::window::WindowError),
    Container(crate::widget_box::WidgetBoxError),
    MissingContent,
}

impl std::fmt::Display for GtkTestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "GTK test helper: {self:?}")
    }
}

impl std::error::Error for GtkTestError {}

impl From<crate::widget::WidgetError> for GtkTestError {
    fn from(error: crate::widget::WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::window::WindowError> for GtkTestError {
    fn from(error: crate::window::WindowError) -> Self {
        Self::Window(error)
    }
}

impl From<crate::widget_box::WidgetBoxError> for GtkTestError {
    fn from(error: crate::widget_box::WidgetBoxError) -> Self {
        Self::Container(error)
    }
}

/// gtk_test_create_widget for an already constructed body: non-window widgets are shown. Only
/// the windows of the test_create_simple_window family quit the main loop when destroyed.
pub fn test_create_widget<T: crate::widget_object::WidgetObject>(
    _main_loop: &crate::context::MainLoop,
    widget: T,
) -> Result<T, crate::widget::WidgetError> {
    let state = widget.widget_state();
    let is_window = state
        .containing_window()?
        .is_some_and(|window| window.widget().shares_state_with(&state));
    if !is_window {
        state.show()?;
    }
    Ok(widget)
}

// GTK's try_main_quit: destruction quits the innermost running main loop.
fn quit_on_destroy(
    main_loop: &crate::context::MainLoop,
    state: &crate::widget::WidgetState,
) -> Result<(), crate::widget::WidgetError> {
    let weak = main_loop.downgrade();
    state.connect_changed(move |change| {
        if matches!(change, crate::widget::WidgetChange::Destroyed) {
            if let Some(main_loop) = weak
                .upgrade()
                .filter(|main_loop| main_loop.main_level() > 0)
            {
                main_loop.main_quit();
            }
        }
    })?;
    Ok(())
}

/// gtk_test_create_simple_window: a titled Window holding a shown vertical Box with a Label;
/// the window itself stays hidden and quits the running main loop when destroyed.
pub fn test_create_simple_window(
    main_loop: &crate::context::MainLoop,
    window_title: &str,
    dialog_text: &str,
) -> Result<crate::window::Window, GtkTestError> {
    let window = test_create_widget(main_loop, crate::window::Window::new())?;
    quit_on_destroy(main_loop, &window.widget())?;
    window.set_title(Some(window_title))?;
    let content = crate::widget_box::WidgetBox::new(crate::box_layout::BoxOrientation::Vertical, 0);
    let content = test_create_widget(main_loop, content)?;
    let label = test_create_widget(main_loop, crate::widget::Label::new(dialog_text))?;
    content.add(crate::widget_object::OwnedWidget::new(label))?;
    let content = crate::widget_object::OwnedWidget::new(content);
    window.set_child(Some(&content))?;
    content.show_all()?;
    Ok(window)
}

/// gtk_test_display_button_window: the simple window plus one Button per label whose clicks
/// increment its counter; the whole window is shown.
pub fn test_display_button_window(
    main_loop: &crate::context::MainLoop,
    window_title: &str,
    dialog_text: &str,
    buttons: &[(&str, Option<Rc<Cell<i32>>>)],
) -> Result<crate::window::Window, GtkTestError> {
    let window = test_create_simple_window(main_loop, window_title, dialog_text)?;
    let content = window
        .child()
        .and_then(|child| {
            child
                .downcast_ref::<crate::widget_box::WidgetBox>()
                .cloned()
        })
        .ok_or(GtkTestError::MissingContent)?;
    for (label, counter) in buttons {
        let button = test_create_widget(main_loop, crate::widget::Button::new_with_label(*label))?;
        let counter = counter.clone();
        button.connect_clicked(move |_| {
            if let Some(counter) = &counter {
                counter.set(counter.get().wrapping_add(1));
            }
        })?;
        content.add(crate::widget_object::OwnedWidget::new(button))?;
    }
    crate::widget_object::OwnedWidget::new(window.clone()).show_all()?;
    Ok(window)
}
