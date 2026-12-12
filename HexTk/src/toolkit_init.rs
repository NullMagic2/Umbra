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
const TEST_LOCALE: &[u8] = b"en_US.UTF-8";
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
    test_config: RefCell<Option<Rc<GTestConfig>>>,
    test_types: RefCell<Option<Rc<[GtkTestType]>>>,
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

impl GtkInitialization {
    pub fn new(runtime: &ApplicationRuntime) -> Self {
        let manager = runtime.display_manager();
        let style = runtime.window_environment().style_environment();
        // CSS url() images and resource icon paths read the runtime's registered resources.
        let resources = runtime.resource_registry().namespace();
        style.set_image_resources(Some(&resources));
        let _ = runtime
            .window_environment()
            .icon_theme()
            .set_resource_provider(Some(Rc::new(resources)));
        // Styles from gtk_style_new see the providers this initialization admits per screen.
        runtime
            .legacy_style_defaults()
            .set_style_environment(Some(&style));
        Self(Rc::new(InitInner {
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
            test_config: RefCell::new(None),
            test_types: RefCell::new(None),
        }))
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
            .or_else(|| std::env::var(DISPLAY_ENVIRONMENT).ok())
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
        let cookie = xauthority_cookie(&name);
        self.0
            .gdk
            .init_check(arguments, cookie, GTK_DISPLAY_OPEN_TIMEOUT)
            .await
            .map_err(|_| GtkInitError::CannotOpenDisplay(name))
    }

    /// gtk_test_init: g_test_init consumes its options and prints the seed, then the C setlocale
    /// is disabled for en_US.UTF-8, warnings turn fatal, multidevice is off and gtk_init runs.
    pub async fn test_init(&self, arguments: &mut Vec<String>) -> GdkNativeDisplay {
        let config = match GTestConfig::parse(arguments) {
            Ok(config) => config,
            Err(GTestArgsError::Help) => {
                let program = arguments.first().map(String::as_str).unwrap_or("");
                print!("{}", g_test_help(program));
                std::process::exit(0);
            }
            Err(GTestArgsError::MixedPaths(message)) => {
                println!("{message}");
                std::process::exit(1);
            }
            Err(GTestArgsError::UnknownMode(mode)) => {
                warn(&format!("ERROR: unknown test mode: -m {mode}"));
                std::process::abort();
            }
        };
        if config.tap {
            println!("# random seed: {}", config.seed);
        } else if config.verbose {
            println!("GTest: random seed: {}", config.seed);
        }
        self.0.test_config.replace(Some(Rc::new(config)));
        self.disable_setlocale();
        self.0.forced_locale.replace(Some(TEST_LOCALE.to_vec()));
        self.0.fatal_warnings.set(true);
        self.0.gdk.program().disable_multidevice();
        self.init(arguments).await
    }

    /// The g_test_init configuration recorded by test_init, if it ran.
    pub fn test_config(&self) -> Option<Rc<GTestConfig>> {
        self.0.test_config.borrow().clone()
    }

    /// gtk_test_register_all_types: registers every GTK and GDK class, interface, boxed, enum
    /// and flags type of gtktypefuncs, accessibles included, once; later calls keep it.
    pub fn test_register_all_types(&self) {
        let mut types = self.0.test_types.borrow_mut();
        if types.is_none() {
            let registered: Vec<GtkTestType> = GTK_TEST_TYPES
                .iter()
                .map(|&(name, kind)| GtkTestType { name, kind })
                .collect();
            *types = Some(Rc::from(registered));
        }
    }

    /// gtk_test_list_all_types: the registered types, empty before test_register_all_types.
    pub fn test_list_all_types(&self) -> Rc<[GtkTestType]> {
        self.0
            .test_types
            .borrow()
            .clone()
            .unwrap_or_else(|| Rc::from(Vec::new()))
    }

    /// g_type_from_name over the registered types; None until test_register_all_types ran.
    pub fn test_type_from_name(&self, name: &str) -> Option<GtkTestType> {
        self.0
            .test_types
            .borrow()
            .as_ref()?
            .iter()
            .copied()
            .find(|registered| registered.name == name)
    }
}

/// The fundamental kind of a registered toolkit type.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GtkTestTypeKind {
    Object,
    Interface,
    Boxed,
    Enum,
    Flags,
}

/// One registered type: GType's name and fundamental kind without a C type system.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GtkTestType {
    pub name: &'static str,
    pub kind: GtkTestTypeKind,
}

/// g_test_init options. Defaults follow GLib: quick, undefined-allowed, fatal assertions, TAP
/// output and a random R02S seed; paths and skips keep command-line order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GTestConfig {
    pub keep_going: bool,
    pub debug_log: bool,
    pub tap: bool,
    pub log_fd: Option<u64>,
    pub startup_skip_count: u64,
    pub subprocess: bool,
    pub paths: Vec<String>,
    pub paths_are_prefixes: bool,
    pub skip_paths: Vec<String>,
    pub skips_are_prefixes: bool,
    pub perf: bool,
    pub quick: bool,
    pub thorough: bool,
    pub undefined: bool,
    pub quiet: bool,
    pub verbose: bool,
    pub list: bool,
    pub seed: String,
    pub bug_base: &'static str,
}

/// Option outcomes that end g_test_init instead of returning a configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GTestArgsError {
    Help,
    MixedPaths(&'static str),
    UnknownMode(String),
}

const G_TEST_BUG_BASE: &str = "http://bugzilla.gnome.org/show_bug.cgi?id=%s";
const G_TEST_SEED_PREFIX: &str = "R02S";
const G_TEST_SEED_WORDS: usize = 4;
const G_TEST_RANDOM_SOURCE: &str = "/dev/urandom";
const G_TEST_MIX_RUN_PREFIX: &str = "do not mix [-r | --run-prefix] with '-p'";
const G_TEST_MIX_SKIP_PREFIX: &str = "do not mix [-x | --skip-prefix] with '-s'";
const C_HEX_PREFIXES: [&str; 2] = ["0x", "0X"];
const C_HEX_RADIX: u32 = 16;
const C_OCTAL_RADIX: u32 = 8;
const C_DECIMAL_RADIX: u32 = 10;

impl GTestConfig {
    /// Removes recognized options from arguments; argv[0] and unknown arguments stay in order.
    pub fn parse(arguments: &mut Vec<String>) -> Result<Self, GTestArgsError> {
        let mut config = Self {
            keep_going: false,
            debug_log: false,
            tap: true,
            log_fd: None,
            startup_skip_count: 0,
            subprocess: false,
            paths: Vec::new(),
            paths_are_prefixes: false,
            skip_paths: Vec::new(),
            skips_are_prefixes: false,
            perf: false,
            quick: true,
            thorough: false,
            undefined: true,
            quiet: false,
            verbose: false,
            list: false,
            seed: String::new(),
            bug_base: G_TEST_BUG_BASE,
        };
        let mut seed = None;
        let (mut exact_paths, mut prefix_paths) = (false, false);
        let (mut exact_skips, mut prefix_skips) = (false, false);
        let mut kept = Vec::with_capacity(arguments.len());
        let mut iter = std::mem::take(arguments).into_iter();
        if let Some(program) = iter.next() {
            kept.push(program);
        }
        while let Some(argument) = iter.next() {
            let mut value = |names: &[&str]| -> Option<Option<String>> {
                for name in names {
                    if argument == *name {
                        return Some(iter.next());
                    }
                    if let Some(inline) = argument
                        .strip_prefix(name)
                        .and_then(|rest| rest.strip_prefix('='))
                    {
                        return Some(Some(inline.to_owned()));
                    }
                }
                None
            };
            if let Some(fd) = value(&["--GTestLogFD"]) {
                config.log_fd = Some(fd.as_deref().map_or(0, c_unsigned));
                config.tap = false;
            } else if let Some(count) = value(&["--GTestSkipCount"]) {
                config.startup_skip_count = count.as_deref().map_or(0, c_unsigned);
            } else if let Some(path) = value(&["-p"]) {
                config.paths.extend(path);
                if prefix_paths {
                    return Err(GTestArgsError::MixedPaths(G_TEST_MIX_RUN_PREFIX));
                }
                exact_paths = true;
            } else if let Some(path) = value(&["-r", "--run-prefix"]) {
                config.paths.extend(path);
                if exact_paths {
                    return Err(GTestArgsError::MixedPaths(G_TEST_MIX_RUN_PREFIX));
                }
                prefix_paths = true;
            } else if let Some(path) = value(&["-s"]) {
                config.skip_paths.extend(path);
                if prefix_skips {
                    return Err(GTestArgsError::MixedPaths(G_TEST_MIX_SKIP_PREFIX));
                }
                exact_skips = true;
            } else if let Some(path) = value(&["-x", "--skip-prefix"]) {
                config.skip_paths.extend(path);
                if exact_skips {
                    return Err(GTestArgsError::MixedPaths(G_TEST_MIX_SKIP_PREFIX));
                }
                prefix_skips = true;
            } else if let Some(mode) = value(&["-m"]) {
                match mode.as_deref().unwrap_or("") {
                    "perf" => config.perf = true,
                    "slow" => config.quick = false,
                    "thorough" => config.thorough = true,
                    "quick" => {
                        config.quick = true;
                        config.perf = false;
                    }
                    "undefined" => config.undefined = true,
                    "no-undefined" => config.undefined = false,
                    other => return Err(GTestArgsError::UnknownMode(other.to_owned())),
                }
            } else if let Some(value) = value(&["--seed"]) {
                seed = value;
            } else {
                match argument.as_str() {
                    "--g-fatal-warnings" => {}
                    "--keep-going" | "-k" => config.keep_going = true,
                    "--debug-log" => config.debug_log = true,
                    "--tap" => config.tap = true,
                    "--GTestSubprocess" => config.subprocess = true,
                    "-q" | "--quiet" => {
                        config.quiet = true;
                        config.verbose = false;
                    }
                    "--verbose" => {
                        config.quiet = false;
                        config.verbose = true;
                    }
                    "-l" => config.list = true,
                    "-?" | "-h" | "--help" => return Err(GTestArgsError::Help),
                    _ => kept.push(argument),
                }
            }
        }
        *arguments = kept;
        config.paths_are_prefixes = prefix_paths;
        config.skips_are_prefixes = prefix_skips;
        config.seed = seed.unwrap_or_else(random_test_seed);
        Ok(config)
    }
}

fn g_test_help(program: &str) -> String {
    format!(
        "Usage:\n  {program} [OPTION...]\n\nHelp Options:\n  -h, --help                     \
Show help options\n\nTest Options:\n  --g-fatal-warnings             Make all warnings fatal\n  \
-l                             List test cases available in a test executable\n  \
-m {{perf|slow|thorough|quick}}  Execute tests according to mode\n  \
-m {{undefined|no-undefined}}    Execute tests according to mode\n  \
-p TESTPATH                    Only start test cases matching TESTPATH\n  \
-s TESTPATH                    Skip all tests matching TESTPATH\n  \
[-r | --run-prefix] PREFIX     Only start test cases (or suites) matching PREFIX \
(incompatible with -p).\n  \
[-x | --skip-prefix] PREFIX    Skip all tests matching PREFIX (incompatible with -s)\n  \
--seed=SEEDSTRING              Start tests with random seed SEEDSTRING\n  \
--debug-log                    debug test logging output\n  \
-q, --quiet                    Run tests quietly\n  \
--verbose                      Run tests verbosely\n"
    )
}

// g_ascii_strtoull with base 0: hex and octal prefixes, the longest valid prefix, else zero.
fn c_unsigned(text: &str) -> u64 {
    let text = text.trim_start();
    let (digits, radix) = match C_HEX_PREFIXES
        .iter()
        .find_map(|prefix| text.strip_prefix(prefix))
    {
        Some(rest) => (rest, C_HEX_RADIX),
        None if text.starts_with('0') => (text, C_OCTAL_RADIX),
        None => (text, C_DECIMAL_RADIX),
    };
    let end = digits
        .find(|character: char| !character.is_digit(radix))
        .unwrap_or(digits.len());
    u64::from_str_radix(&digits[..end], radix).unwrap_or(0)
}

// GLib's seed string: R02S followed by four random 32-bit words in hexadecimal.
fn random_test_seed() -> String {
    use std::io::Read;
    let mut bytes = [0; G_TEST_SEED_WORDS * std::mem::size_of::<u32>()];
    if let Ok(mut source) = std::fs::File::open(G_TEST_RANDOM_SOURCE) {
        let _ = source.read_exact(&mut bytes);
    }
    let mut seed = String::from(G_TEST_SEED_PREFIX);
    for word in bytes.chunks_exact(std::mem::size_of::<u32>()) {
        let value = u32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
        seed.push_str(&format!("{value:08x}"));
    }
    seed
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

/// gtk_test_spin_button_click: simulated press then release at (width - 1, 1) on the up or down
/// panel window, both always attempted; false without a realized panel or if either fails.
pub async fn test_spin_button_click(
    spinner: &crate::spin_button::SpinButton,
    button: u32,
    upwards: bool,
) -> bool {
    use crate::gdk_event::GdkEventType;
    use crate::spin_button::SpinButtonPanel;
    let panel = if upwards {
        SpinButtonPanel::Up
    } else {
        SpinButtonPanel::Down
    };
    let Some(window) = spinner.panel_window(panel) else {
        return false;
    };
    // gdk_test_simulate_button refuses an unmapped window (a hidden spin button's panel).
    if !window.is_visible().await.unwrap_or(false) {
        return false;
    }
    let Ok(width) = window.get_width().await else {
        return false;
    };
    let x = width as i32 - SPIN_CLICK_INSET;
    let mut simulated = true;
    for kind in [GdkEventType::ButtonPress, GdkEventType::ButtonRelease] {
        simulated &= window
            .simulate_button(x, SPIN_CLICK_INSET, button, 0, kind)
            .await
            .is_ok();
    }
    simulated
}

/// Distance from the panel's right and top edges where GTK clicks a spin panel.
const SPIN_CLICK_INSET: i32 = 1;

/// GTK and GDK class, interface, boxed, enum and flags type names, in byte order.
const GTK_TEST_TYPES: [(&str, GtkTestTypeKind); 499] = [
    ("GdkAnchorHints", GtkTestTypeKind::Flags),
    ("GdkAppLaunchContext", GtkTestTypeKind::Object),
    ("GdkAxisFlags", GtkTestTypeKind::Flags),
    ("GdkAxisUse", GtkTestTypeKind::Enum),
    ("GdkByteOrder", GtkTestTypeKind::Enum),
    ("GdkColor", GtkTestTypeKind::Boxed),
    ("GdkCrossingMode", GtkTestTypeKind::Enum),
    ("GdkCursor", GtkTestTypeKind::Object),
    ("GdkCursorType", GtkTestTypeKind::Enum),
    ("GdkDevice", GtkTestTypeKind::Object),
    ("GdkDeviceManager", GtkTestTypeKind::Object),
    ("GdkDevicePad", GtkTestTypeKind::Interface),
    ("GdkDevicePadFeature", GtkTestTypeKind::Enum),
    ("GdkDeviceTool", GtkTestTypeKind::Object),
    ("GdkDeviceToolType", GtkTestTypeKind::Enum),
    ("GdkDeviceType", GtkTestTypeKind::Enum),
    ("GdkDisplay", GtkTestTypeKind::Object),
    ("GdkDisplayManager", GtkTestTypeKind::Object),
    ("GdkDragAction", GtkTestTypeKind::Flags),
    ("GdkDragCancelReason", GtkTestTypeKind::Enum),
    ("GdkDragContext", GtkTestTypeKind::Object),
    ("GdkDragProtocol", GtkTestTypeKind::Enum),
    ("GdkDrawingContext", GtkTestTypeKind::Object),
    ("GdkEvent", GtkTestTypeKind::Boxed),
    ("GdkEventMask", GtkTestTypeKind::Flags),
    ("GdkEventSequence", GtkTestTypeKind::Boxed),
    ("GdkEventType", GtkTestTypeKind::Enum),
    ("GdkFilterReturn", GtkTestTypeKind::Enum),
    ("GdkFrameClock", GtkTestTypeKind::Object),
    ("GdkFrameClockPhase", GtkTestTypeKind::Flags),
    ("GdkFrameTimings", GtkTestTypeKind::Boxed),
    ("GdkFullscreenMode", GtkTestTypeKind::Enum),
    ("GdkGLContext", GtkTestTypeKind::Object),
    ("GdkGLError", GtkTestTypeKind::Enum),
    ("GdkGrabOwnership", GtkTestTypeKind::Enum),
    ("GdkGrabStatus", GtkTestTypeKind::Enum),
    ("GdkGravity", GtkTestTypeKind::Enum),
    ("GdkInputMode", GtkTestTypeKind::Enum),
    ("GdkInputSource", GtkTestTypeKind::Enum),
    ("GdkKeymap", GtkTestTypeKind::Object),
    ("GdkModifierIntent", GtkTestTypeKind::Enum),
    ("GdkModifierType", GtkTestTypeKind::Flags),
    ("GdkMonitor", GtkTestTypeKind::Object),
    ("GdkNotifyType", GtkTestTypeKind::Enum),
    ("GdkOwnerChange", GtkTestTypeKind::Enum),
    ("GdkPropMode", GtkTestTypeKind::Enum),
    ("GdkPropertyState", GtkTestTypeKind::Enum),
    ("GdkRGBA", GtkTestTypeKind::Boxed),
    ("GdkRectangle", GtkTestTypeKind::Boxed),
    ("GdkScreen", GtkTestTypeKind::Object),
    ("GdkScrollDirection", GtkTestTypeKind::Enum),
    ("GdkSeat", GtkTestTypeKind::Object),
    ("GdkSeatCapabilities", GtkTestTypeKind::Flags),
    ("GdkSettingAction", GtkTestTypeKind::Enum),
    ("GdkSubpixelLayout", GtkTestTypeKind::Enum),
    ("GdkTouchpadGesturePhase", GtkTestTypeKind::Enum),
    ("GdkVisibilityState", GtkTestTypeKind::Enum),
    ("GdkVisual", GtkTestTypeKind::Object),
    ("GdkVisualType", GtkTestTypeKind::Enum),
    ("GdkVulkanError", GtkTestTypeKind::Enum),
    ("GdkWMDecoration", GtkTestTypeKind::Flags),
    ("GdkWMFunction", GtkTestTypeKind::Flags),
    ("GdkWindow", GtkTestTypeKind::Object),
    ("GdkWindowAttributesType", GtkTestTypeKind::Flags),
    ("GdkWindowEdge", GtkTestTypeKind::Enum),
    ("GdkWindowHints", GtkTestTypeKind::Flags),
    ("GdkWindowState", GtkTestTypeKind::Flags),
    ("GdkWindowType", GtkTestTypeKind::Enum),
    ("GdkWindowTypeHint", GtkTestTypeKind::Enum),
    ("GdkWindowWindowClass", GtkTestTypeKind::Enum),
    ("GtkAboutDialog", GtkTestTypeKind::Object),
    ("GtkAccelFlags", GtkTestTypeKind::Flags),
    ("GtkAccelGroup", GtkTestTypeKind::Object),
    ("GtkAccelLabel", GtkTestTypeKind::Object),
    ("GtkAccelMap", GtkTestTypeKind::Object),
    ("GtkAccessible", GtkTestTypeKind::Object),
    ("GtkAction", GtkTestTypeKind::Object),
    ("GtkActionBar", GtkTestTypeKind::Object),
    ("GtkActionGroup", GtkTestTypeKind::Object),
    ("GtkActionable", GtkTestTypeKind::Interface),
    ("GtkActivatable", GtkTestTypeKind::Interface),
    ("GtkAdjustment", GtkTestTypeKind::Object),
    ("GtkAlign", GtkTestTypeKind::Enum),
    ("GtkAlignment", GtkTestTypeKind::Object),
    ("GtkAppChooser", GtkTestTypeKind::Interface),
    ("GtkAppChooserButton", GtkTestTypeKind::Object),
    ("GtkAppChooserDialog", GtkTestTypeKind::Object),
    ("GtkAppChooserWidget", GtkTestTypeKind::Object),
    ("GtkApplication", GtkTestTypeKind::Object),
    ("GtkApplicationInhibitFlags", GtkTestTypeKind::Flags),
    ("GtkApplicationWindow", GtkTestTypeKind::Object),
    ("GtkArrow", GtkTestTypeKind::Object),
    ("GtkArrowAccessible", GtkTestTypeKind::Object),
    ("GtkArrowPlacement", GtkTestTypeKind::Enum),
    ("GtkArrowType", GtkTestTypeKind::Enum),
    ("GtkAspectFrame", GtkTestTypeKind::Object),
    ("GtkAssistant", GtkTestTypeKind::Object),
    ("GtkAssistantPageType", GtkTestTypeKind::Enum),
    ("GtkAttachOptions", GtkTestTypeKind::Flags),
    ("GtkBaselinePosition", GtkTestTypeKind::Enum),
    ("GtkBin", GtkTestTypeKind::Object),
    ("GtkBooleanCellAccessible", GtkTestTypeKind::Object),
    ("GtkBorder", GtkTestTypeKind::Boxed),
    ("GtkBorderStyle", GtkTestTypeKind::Enum),
    ("GtkBox", GtkTestTypeKind::Object),
    ("GtkBuildable", GtkTestTypeKind::Interface),
    ("GtkBuilder", GtkTestTypeKind::Object),
    ("GtkBuilderError", GtkTestTypeKind::Enum),
    ("GtkButton", GtkTestTypeKind::Object),
    ("GtkButtonAccessible", GtkTestTypeKind::Object),
    ("GtkButtonBox", GtkTestTypeKind::Object),
    ("GtkButtonBoxStyle", GtkTestTypeKind::Enum),
    ("GtkButtonRole", GtkTestTypeKind::Enum),
    ("GtkButtonsType", GtkTestTypeKind::Enum),
    ("GtkCalendar", GtkTestTypeKind::Object),
    ("GtkCalendarDisplayOptions", GtkTestTypeKind::Flags),
    ("GtkCellAccessible", GtkTestTypeKind::Object),
    ("GtkCellAccessibleParent", GtkTestTypeKind::Interface),
    ("GtkCellArea", GtkTestTypeKind::Object),
    ("GtkCellAreaBox", GtkTestTypeKind::Object),
    ("GtkCellAreaContext", GtkTestTypeKind::Object),
    ("GtkCellEditable", GtkTestTypeKind::Interface),
    ("GtkCellLayout", GtkTestTypeKind::Interface),
    ("GtkCellRenderer", GtkTestTypeKind::Object),
    ("GtkCellRendererAccel", GtkTestTypeKind::Object),
    ("GtkCellRendererAccelMode", GtkTestTypeKind::Enum),
    ("GtkCellRendererCombo", GtkTestTypeKind::Object),
    ("GtkCellRendererMode", GtkTestTypeKind::Enum),
    ("GtkCellRendererPixbuf", GtkTestTypeKind::Object),
    ("GtkCellRendererProgress", GtkTestTypeKind::Object),
    ("GtkCellRendererSpin", GtkTestTypeKind::Object),
    ("GtkCellRendererSpinner", GtkTestTypeKind::Object),
    ("GtkCellRendererState", GtkTestTypeKind::Flags),
    ("GtkCellRendererText", GtkTestTypeKind::Object),
    ("GtkCellRendererToggle", GtkTestTypeKind::Object),
    ("GtkCellView", GtkTestTypeKind::Object),
    ("GtkCheckButton", GtkTestTypeKind::Object),
    ("GtkCheckMenuItem", GtkTestTypeKind::Object),
    ("GtkCheckMenuItemAccessible", GtkTestTypeKind::Object),
    ("GtkClipboard", GtkTestTypeKind::Object),
    ("GtkColorButton", GtkTestTypeKind::Object),
    ("GtkColorChooser", GtkTestTypeKind::Interface),
    ("GtkColorChooserDialog", GtkTestTypeKind::Object),
    ("GtkColorChooserWidget", GtkTestTypeKind::Object),
    ("GtkColorSelection", GtkTestTypeKind::Object),
    ("GtkColorSelectionDialog", GtkTestTypeKind::Object),
    ("GtkComboBox", GtkTestTypeKind::Object),
    ("GtkComboBoxAccessible", GtkTestTypeKind::Object),
    ("GtkComboBoxText", GtkTestTypeKind::Object),
    ("GtkContainer", GtkTestTypeKind::Object),
    ("GtkContainerAccessible", GtkTestTypeKind::Object),
    ("GtkContainerCellAccessible", GtkTestTypeKind::Object),
    ("GtkCornerType", GtkTestTypeKind::Enum),
    ("GtkCssProvider", GtkTestTypeKind::Object),
    ("GtkCssProviderError", GtkTestTypeKind::Enum),
    ("GtkCssSection", GtkTestTypeKind::Boxed),
    ("GtkCssSectionType", GtkTestTypeKind::Enum),
    ("GtkDebugFlag", GtkTestTypeKind::Flags),
    ("GtkDeleteType", GtkTestTypeKind::Enum),
    ("GtkDestDefaults", GtkTestTypeKind::Flags),
    ("GtkDialog", GtkTestTypeKind::Object),
    ("GtkDialogFlags", GtkTestTypeKind::Flags),
    ("GtkDirectionType", GtkTestTypeKind::Enum),
    ("GtkDragResult", GtkTestTypeKind::Enum),
    ("GtkDrawingArea", GtkTestTypeKind::Object),
    ("GtkEditable", GtkTestTypeKind::Interface),
    ("GtkEntry", GtkTestTypeKind::Object),
    ("GtkEntryAccessible", GtkTestTypeKind::Object),
    ("GtkEntryBuffer", GtkTestTypeKind::Object),
    ("GtkEntryCompletion", GtkTestTypeKind::Object),
    ("GtkEntryIconPosition", GtkTestTypeKind::Enum),
    ("GtkEventBox", GtkTestTypeKind::Object),
    ("GtkEventController", GtkTestTypeKind::Object),
    ("GtkEventControllerKey", GtkTestTypeKind::Object),
    ("GtkEventControllerMotion", GtkTestTypeKind::Object),
    ("GtkEventControllerScroll", GtkTestTypeKind::Object),
    ("GtkEventControllerScrollFlags", GtkTestTypeKind::Flags),
    ("GtkEventSequenceState", GtkTestTypeKind::Enum),
    ("GtkExpander", GtkTestTypeKind::Object),
    ("GtkExpanderAccessible", GtkTestTypeKind::Object),
    ("GtkExpanderStyle", GtkTestTypeKind::Enum),
    ("GtkFileChooser", GtkTestTypeKind::Interface),
    ("GtkFileChooserAction", GtkTestTypeKind::Enum),
    ("GtkFileChooserButton", GtkTestTypeKind::Object),
    ("GtkFileChooserConfirmation", GtkTestTypeKind::Enum),
    ("GtkFileChooserDialog", GtkTestTypeKind::Object),
    ("GtkFileChooserError", GtkTestTypeKind::Enum),
    ("GtkFileChooserNative", GtkTestTypeKind::Object),
    ("GtkFileChooserWidget", GtkTestTypeKind::Object),
    ("GtkFileFilter", GtkTestTypeKind::Object),
    ("GtkFileFilterFlags", GtkTestTypeKind::Flags),
    ("GtkFixed", GtkTestTypeKind::Object),
    ("GtkFlowBox", GtkTestTypeKind::Object),
    ("GtkFlowBoxAccessible", GtkTestTypeKind::Object),
    ("GtkFlowBoxChild", GtkTestTypeKind::Object),
    ("GtkFlowBoxChildAccessible", GtkTestTypeKind::Object),
    ("GtkFontButton", GtkTestTypeKind::Object),
    ("GtkFontChooser", GtkTestTypeKind::Interface),
    ("GtkFontChooserDialog", GtkTestTypeKind::Object),
    ("GtkFontChooserLevel", GtkTestTypeKind::Flags),
    ("GtkFontChooserWidget", GtkTestTypeKind::Object),
    ("GtkFontSelection", GtkTestTypeKind::Object),
    ("GtkFontSelectionDialog", GtkTestTypeKind::Object),
    ("GtkFrame", GtkTestTypeKind::Object),
    ("GtkFrameAccessible", GtkTestTypeKind::Object),
    ("GtkGLArea", GtkTestTypeKind::Object),
    ("GtkGesture", GtkTestTypeKind::Object),
    ("GtkGestureDrag", GtkTestTypeKind::Object),
    ("GtkGestureLongPress", GtkTestTypeKind::Object),
    ("GtkGestureMultiPress", GtkTestTypeKind::Object),
    ("GtkGesturePan", GtkTestTypeKind::Object),
    ("GtkGestureRotate", GtkTestTypeKind::Object),
    ("GtkGestureSingle", GtkTestTypeKind::Object),
    ("GtkGestureStylus", GtkTestTypeKind::Object),
    ("GtkGestureSwipe", GtkTestTypeKind::Object),
    ("GtkGestureZoom", GtkTestTypeKind::Object),
    ("GtkGradient", GtkTestTypeKind::Boxed),
    ("GtkGrid", GtkTestTypeKind::Object),
    ("GtkHBox", GtkTestTypeKind::Object),
    ("GtkHButtonBox", GtkTestTypeKind::Object),
    ("GtkHPaned", GtkTestTypeKind::Object),
    ("GtkHSV", GtkTestTypeKind::Object),
    ("GtkHScale", GtkTestTypeKind::Object),
    ("GtkHScrollbar", GtkTestTypeKind::Object),
    ("GtkHSeparator", GtkTestTypeKind::Object),
    ("GtkHandleBox", GtkTestTypeKind::Object),
    ("GtkHeaderBar", GtkTestTypeKind::Object),
    ("GtkIMContext", GtkTestTypeKind::Object),
    ("GtkIMContextSimple", GtkTestTypeKind::Object),
    ("GtkIMMulticontext", GtkTestTypeKind::Object),
    ("GtkIMPreeditStyle", GtkTestTypeKind::Enum),
    ("GtkIMStatusStyle", GtkTestTypeKind::Enum),
    ("GtkIconFactory", GtkTestTypeKind::Object),
    ("GtkIconInfo", GtkTestTypeKind::Object),
    ("GtkIconLookupFlags", GtkTestTypeKind::Flags),
    ("GtkIconSet", GtkTestTypeKind::Boxed),
    ("GtkIconSize", GtkTestTypeKind::Enum),
    ("GtkIconSource", GtkTestTypeKind::Boxed),
    ("GtkIconTheme", GtkTestTypeKind::Object),
    ("GtkIconThemeError", GtkTestTypeKind::Enum),
    ("GtkIconView", GtkTestTypeKind::Object),
    ("GtkIconViewAccessible", GtkTestTypeKind::Object),
    ("GtkIconViewDropPosition", GtkTestTypeKind::Enum),
    ("GtkImage", GtkTestTypeKind::Object),
    ("GtkImageAccessible", GtkTestTypeKind::Object),
    ("GtkImageCellAccessible", GtkTestTypeKind::Object),
    ("GtkImageMenuItem", GtkTestTypeKind::Object),
    ("GtkImageType", GtkTestTypeKind::Enum),
    ("GtkInfoBar", GtkTestTypeKind::Object),
    ("GtkInputHints", GtkTestTypeKind::Flags),
    ("GtkInputPurpose", GtkTestTypeKind::Enum),
    ("GtkInvisible", GtkTestTypeKind::Object),
    ("GtkJunctionSides", GtkTestTypeKind::Flags),
    ("GtkJustification", GtkTestTypeKind::Enum),
    ("GtkLabel", GtkTestTypeKind::Object),
    ("GtkLabelAccessible", GtkTestTypeKind::Object),
    ("GtkLayout", GtkTestTypeKind::Object),
    ("GtkLevelBar", GtkTestTypeKind::Object),
    ("GtkLevelBarAccessible", GtkTestTypeKind::Object),
    ("GtkLevelBarMode", GtkTestTypeKind::Enum),
    ("GtkLicense", GtkTestTypeKind::Enum),
    ("GtkLinkButton", GtkTestTypeKind::Object),
    ("GtkLinkButtonAccessible", GtkTestTypeKind::Object),
    ("GtkListBox", GtkTestTypeKind::Object),
    ("GtkListBoxAccessible", GtkTestTypeKind::Object),
    ("GtkListBoxRow", GtkTestTypeKind::Object),
    ("GtkListBoxRowAccessible", GtkTestTypeKind::Object),
    ("GtkListStore", GtkTestTypeKind::Object),
    ("GtkLockButton", GtkTestTypeKind::Object),
    ("GtkLockButtonAccessible", GtkTestTypeKind::Object),
    ("GtkMenu", GtkTestTypeKind::Object),
    ("GtkMenuAccessible", GtkTestTypeKind::Object),
    ("GtkMenuBar", GtkTestTypeKind::Object),
    ("GtkMenuButton", GtkTestTypeKind::Object),
    ("GtkMenuButtonAccessible", GtkTestTypeKind::Object),
    ("GtkMenuDirectionType", GtkTestTypeKind::Enum),
    ("GtkMenuItem", GtkTestTypeKind::Object),
    ("GtkMenuItemAccessible", GtkTestTypeKind::Object),
    ("GtkMenuShell", GtkTestTypeKind::Object),
    ("GtkMenuShellAccessible", GtkTestTypeKind::Object),
    ("GtkMenuToolButton", GtkTestTypeKind::Object),
    ("GtkMessageDialog", GtkTestTypeKind::Object),
    ("GtkMessageType", GtkTestTypeKind::Enum),
    ("GtkMisc", GtkTestTypeKind::Object),
    ("GtkModelButton", GtkTestTypeKind::Object),
    ("GtkMountOperation", GtkTestTypeKind::Object),
    ("GtkMovementStep", GtkTestTypeKind::Enum),
    ("GtkNativeDialog", GtkTestTypeKind::Object),
    ("GtkNotebook", GtkTestTypeKind::Object),
    ("GtkNotebookAccessible", GtkTestTypeKind::Object),
    ("GtkNotebookPageAccessible", GtkTestTypeKind::Object),
    ("GtkNotebookTab", GtkTestTypeKind::Enum),
    ("GtkNumberUpLayout", GtkTestTypeKind::Enum),
    ("GtkNumerableIcon", GtkTestTypeKind::Object),
    ("GtkOffscreenWindow", GtkTestTypeKind::Object),
    ("GtkOrientable", GtkTestTypeKind::Interface),
    ("GtkOrientation", GtkTestTypeKind::Enum),
    ("GtkOverlay", GtkTestTypeKind::Object),
    ("GtkPackDirection", GtkTestTypeKind::Enum),
    ("GtkPackType", GtkTestTypeKind::Enum),
    ("GtkPadActionType", GtkTestTypeKind::Enum),
    ("GtkPadController", GtkTestTypeKind::Object),
    ("GtkPageOrientation", GtkTestTypeKind::Enum),
    ("GtkPageSet", GtkTestTypeKind::Enum),
    ("GtkPageSetup", GtkTestTypeKind::Object),
    ("GtkPanDirection", GtkTestTypeKind::Enum),
    ("GtkPaned", GtkTestTypeKind::Object),
    ("GtkPanedAccessible", GtkTestTypeKind::Object),
    ("GtkPaperSize", GtkTestTypeKind::Boxed),
    ("GtkPathPriorityType", GtkTestTypeKind::Enum),
    ("GtkPathType", GtkTestTypeKind::Enum),
    ("GtkPlacesOpenFlags", GtkTestTypeKind::Flags),
    ("GtkPlacesSidebar", GtkTestTypeKind::Object),
    ("GtkPlug", GtkTestTypeKind::Object),
    ("GtkPlugAccessible", GtkTestTypeKind::Object),
    ("GtkPolicyType", GtkTestTypeKind::Enum),
    ("GtkPopover", GtkTestTypeKind::Object),
    ("GtkPopoverAccessible", GtkTestTypeKind::Object),
    ("GtkPopoverConstraint", GtkTestTypeKind::Enum),
    ("GtkPopoverMenu", GtkTestTypeKind::Object),
    ("GtkPositionType", GtkTestTypeKind::Enum),
    ("GtkPrintContext", GtkTestTypeKind::Object),
    ("GtkPrintDuplex", GtkTestTypeKind::Enum),
    ("GtkPrintError", GtkTestTypeKind::Enum),
    ("GtkPrintOperation", GtkTestTypeKind::Object),
    ("GtkPrintOperationAction", GtkTestTypeKind::Enum),
    ("GtkPrintOperationPreview", GtkTestTypeKind::Interface),
    ("GtkPrintOperationResult", GtkTestTypeKind::Enum),
    ("GtkPrintPages", GtkTestTypeKind::Enum),
    ("GtkPrintQuality", GtkTestTypeKind::Enum),
    ("GtkPrintSettings", GtkTestTypeKind::Object),
    ("GtkPrintStatus", GtkTestTypeKind::Enum),
    ("GtkProgressBar", GtkTestTypeKind::Object),
    ("GtkProgressBarAccessible", GtkTestTypeKind::Object),
    ("GtkPropagationPhase", GtkTestTypeKind::Enum),
    ("GtkRadioAction", GtkTestTypeKind::Object),
    ("GtkRadioButton", GtkTestTypeKind::Object),
    ("GtkRadioButtonAccessible", GtkTestTypeKind::Object),
    ("GtkRadioMenuItem", GtkTestTypeKind::Object),
    ("GtkRadioMenuItemAccessible", GtkTestTypeKind::Object),
    ("GtkRadioToolButton", GtkTestTypeKind::Object),
    ("GtkRange", GtkTestTypeKind::Object),
    ("GtkRangeAccessible", GtkTestTypeKind::Object),
    ("GtkRcFlags", GtkTestTypeKind::Flags),
    ("GtkRcStyle", GtkTestTypeKind::Object),
    ("GtkRcTokenType", GtkTestTypeKind::Enum),
    ("GtkRecentAction", GtkTestTypeKind::Object),
    ("GtkRecentChooser", GtkTestTypeKind::Interface),
    ("GtkRecentChooserDialog", GtkTestTypeKind::Object),
    ("GtkRecentChooserError", GtkTestTypeKind::Enum),
    ("GtkRecentChooserMenu", GtkTestTypeKind::Object),
    ("GtkRecentChooserWidget", GtkTestTypeKind::Object),
    ("GtkRecentFilter", GtkTestTypeKind::Object),
    ("GtkRecentFilterFlags", GtkTestTypeKind::Flags),
    ("GtkRecentInfo", GtkTestTypeKind::Boxed),
    ("GtkRecentManager", GtkTestTypeKind::Object),
    ("GtkRecentManagerError", GtkTestTypeKind::Enum),
    ("GtkRecentSortType", GtkTestTypeKind::Enum),
    ("GtkRegionFlags", GtkTestTypeKind::Flags),
    ("GtkReliefStyle", GtkTestTypeKind::Enum),
    ("GtkRendererCellAccessible", GtkTestTypeKind::Object),
    ("GtkRequisition", GtkTestTypeKind::Boxed),
    ("GtkResizeMode", GtkTestTypeKind::Enum),
    ("GtkResponseType", GtkTestTypeKind::Enum),
    ("GtkRevealer", GtkTestTypeKind::Object),
    ("GtkRevealerTransitionType", GtkTestTypeKind::Enum),
    ("GtkScale", GtkTestTypeKind::Object),
    ("GtkScaleAccessible", GtkTestTypeKind::Object),
    ("GtkScaleButton", GtkTestTypeKind::Object),
    ("GtkScaleButtonAccessible", GtkTestTypeKind::Object),
    ("GtkScrollStep", GtkTestTypeKind::Enum),
    ("GtkScrollType", GtkTestTypeKind::Enum),
    ("GtkScrollable", GtkTestTypeKind::Interface),
    ("GtkScrollablePolicy", GtkTestTypeKind::Enum),
    ("GtkScrollbar", GtkTestTypeKind::Object),
    ("GtkScrolledWindow", GtkTestTypeKind::Object),
    ("GtkScrolledWindowAccessible", GtkTestTypeKind::Object),
    ("GtkSearchBar", GtkTestTypeKind::Object),
    ("GtkSearchEntry", GtkTestTypeKind::Object),
    ("GtkSelectionData", GtkTestTypeKind::Boxed),
    ("GtkSelectionMode", GtkTestTypeKind::Enum),
    ("GtkSensitivityType", GtkTestTypeKind::Enum),
    ("GtkSeparator", GtkTestTypeKind::Object),
    ("GtkSeparatorMenuItem", GtkTestTypeKind::Object),
    ("GtkSeparatorToolItem", GtkTestTypeKind::Object),
    ("GtkSettings", GtkTestTypeKind::Object),
    ("GtkShadowType", GtkTestTypeKind::Enum),
    ("GtkShortcutLabel", GtkTestTypeKind::Object),
    ("GtkShortcutType", GtkTestTypeKind::Enum),
    ("GtkShortcutsGroup", GtkTestTypeKind::Object),
    ("GtkShortcutsSection", GtkTestTypeKind::Object),
    ("GtkShortcutsShortcut", GtkTestTypeKind::Object),
    ("GtkShortcutsWindow", GtkTestTypeKind::Object),
    ("GtkSizeGroup", GtkTestTypeKind::Object),
    ("GtkSizeGroupMode", GtkTestTypeKind::Enum),
    ("GtkSizeRequestMode", GtkTestTypeKind::Enum),
    ("GtkSocket", GtkTestTypeKind::Object),
    ("GtkSocketAccessible", GtkTestTypeKind::Object),
    ("GtkSortType", GtkTestTypeKind::Enum),
    ("GtkSpinButton", GtkTestTypeKind::Object),
    ("GtkSpinButtonAccessible", GtkTestTypeKind::Object),
    ("GtkSpinButtonUpdatePolicy", GtkTestTypeKind::Enum),
    ("GtkSpinType", GtkTestTypeKind::Enum),
    ("GtkSpinner", GtkTestTypeKind::Object),
    ("GtkSpinnerAccessible", GtkTestTypeKind::Object),
    ("GtkStack", GtkTestTypeKind::Object),
    ("GtkStackAccessible", GtkTestTypeKind::Object),
    ("GtkStackSidebar", GtkTestTypeKind::Object),
    ("GtkStackSwitcher", GtkTestTypeKind::Object),
    ("GtkStackTransitionType", GtkTestTypeKind::Enum),
    ("GtkStateFlags", GtkTestTypeKind::Flags),
    ("GtkStateType", GtkTestTypeKind::Enum),
    ("GtkStatusIcon", GtkTestTypeKind::Object),
    ("GtkStatusbar", GtkTestTypeKind::Object),
    ("GtkStatusbarAccessible", GtkTestTypeKind::Object),
    ("GtkStyle", GtkTestTypeKind::Object),
    ("GtkStyleContext", GtkTestTypeKind::Object),
    ("GtkStyleContextPrintFlags", GtkTestTypeKind::Flags),
    ("GtkStyleProperties", GtkTestTypeKind::Object),
    ("GtkStyleProvider", GtkTestTypeKind::Interface),
    ("GtkSwitch", GtkTestTypeKind::Object),
    ("GtkSwitchAccessible", GtkTestTypeKind::Object),
    ("GtkSymbolicColor", GtkTestTypeKind::Boxed),
    ("GtkTable", GtkTestTypeKind::Object),
    ("GtkTargetEntry", GtkTestTypeKind::Boxed),
    ("GtkTargetFlags", GtkTestTypeKind::Flags),
    ("GtkTargetList", GtkTestTypeKind::Boxed),
    ("GtkTearoffMenuItem", GtkTestTypeKind::Object),
    ("GtkTextAttributes", GtkTestTypeKind::Boxed),
    ("GtkTextBuffer", GtkTestTypeKind::Object),
    ("GtkTextBufferTargetInfo", GtkTestTypeKind::Enum),
    ("GtkTextCellAccessible", GtkTestTypeKind::Object),
    ("GtkTextChildAnchor", GtkTestTypeKind::Object),
    ("GtkTextDirection", GtkTestTypeKind::Enum),
    ("GtkTextExtendSelection", GtkTestTypeKind::Enum),
    ("GtkTextIter", GtkTestTypeKind::Boxed),
    ("GtkTextMark", GtkTestTypeKind::Object),
    ("GtkTextSearchFlags", GtkTestTypeKind::Flags),
    ("GtkTextTag", GtkTestTypeKind::Object),
    ("GtkTextTagTable", GtkTestTypeKind::Object),
    ("GtkTextView", GtkTestTypeKind::Object),
    ("GtkTextViewAccessible", GtkTestTypeKind::Object),
    ("GtkTextViewLayer", GtkTestTypeKind::Enum),
    ("GtkTextWindowType", GtkTestTypeKind::Enum),
    ("GtkThemingEngine", GtkTestTypeKind::Object),
    ("GtkToggleAction", GtkTestTypeKind::Object),
    ("GtkToggleButton", GtkTestTypeKind::Object),
    ("GtkToggleButtonAccessible", GtkTestTypeKind::Object),
    ("GtkToggleToolButton", GtkTestTypeKind::Object),
    ("GtkToolButton", GtkTestTypeKind::Object),
    ("GtkToolItem", GtkTestTypeKind::Object),
    ("GtkToolItemGroup", GtkTestTypeKind::Object),
    ("GtkToolPalette", GtkTestTypeKind::Object),
    ("GtkToolPaletteDragTargets", GtkTestTypeKind::Flags),
    ("GtkToolShell", GtkTestTypeKind::Interface),
    ("GtkToolbar", GtkTestTypeKind::Object),
    ("GtkToolbarSpaceStyle", GtkTestTypeKind::Enum),
    ("GtkToolbarStyle", GtkTestTypeKind::Enum),
    ("GtkTooltip", GtkTestTypeKind::Object),
    ("GtkToplevelAccessible", GtkTestTypeKind::Object),
    ("GtkTreeDragDest", GtkTestTypeKind::Interface),
    ("GtkTreeDragSource", GtkTestTypeKind::Interface),
    ("GtkTreeIter", GtkTestTypeKind::Boxed),
    ("GtkTreeModel", GtkTestTypeKind::Interface),
    ("GtkTreeModelFilter", GtkTestTypeKind::Object),
    ("GtkTreeModelFlags", GtkTestTypeKind::Flags),
    ("GtkTreeModelSort", GtkTestTypeKind::Object),
    ("GtkTreePath", GtkTestTypeKind::Boxed),
    ("GtkTreeRowReference", GtkTestTypeKind::Boxed),
    ("GtkTreeSelection", GtkTestTypeKind::Object),
    ("GtkTreeSortable", GtkTestTypeKind::Interface),
    ("GtkTreeStore", GtkTestTypeKind::Object),
    ("GtkTreeView", GtkTestTypeKind::Object),
    ("GtkTreeViewAccessible", GtkTestTypeKind::Object),
    ("GtkTreeViewColumn", GtkTestTypeKind::Object),
    ("GtkTreeViewColumnSizing", GtkTestTypeKind::Enum),
    ("GtkTreeViewDropPosition", GtkTestTypeKind::Enum),
    ("GtkTreeViewGridLines", GtkTestTypeKind::Enum),
    ("GtkUIManager", GtkTestTypeKind::Object),
    ("GtkUIManagerItemType", GtkTestTypeKind::Flags),
    ("GtkUnit", GtkTestTypeKind::Enum),
    ("GtkVBox", GtkTestTypeKind::Object),
    ("GtkVButtonBox", GtkTestTypeKind::Object),
    ("GtkVPaned", GtkTestTypeKind::Object),
    ("GtkVScale", GtkTestTypeKind::Object),
    ("GtkVScrollbar", GtkTestTypeKind::Object),
    ("GtkVSeparator", GtkTestTypeKind::Object),
    ("GtkViewport", GtkTestTypeKind::Object),
    ("GtkVolumeButton", GtkTestTypeKind::Object),
    ("GtkWidget", GtkTestTypeKind::Object),
    ("GtkWidgetAccessible", GtkTestTypeKind::Object),
    ("GtkWidgetHelpType", GtkTestTypeKind::Enum),
    ("GtkWidgetPath", GtkTestTypeKind::Boxed),
    ("GtkWindow", GtkTestTypeKind::Object),
    ("GtkWindowAccessible", GtkTestTypeKind::Object),
    ("GtkWindowGroup", GtkTestTypeKind::Object),
    ("GtkWindowPosition", GtkTestTypeKind::Enum),
    ("GtkWindowType", GtkTestTypeKind::Enum),
    ("GtkWrapMode", GtkTestTypeKind::Enum),
];
