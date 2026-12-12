/*
Module: hex_toolkit.about_dialog
Purpose: Own about metadata, concrete dialog pages and handled URI activation requests.
Created: 2026-10-25
Architecture: An owned Window/WidgetBox/Stack/StackSwitcher/Label/Image tree shares
Dialog responses. Each metadata change commits, rebuilds the content tree and notifies the
GTK property. Credits populate once on first selection into a retained scrolling Grid.
Unhandled links launch through the desktop portal; icon themes require services.
Property/license/credit semantics derive from GTK3 gtkaboutdialog.c; no C is retained.
*/

use crate::box_layout::BoxOrientation;
use crate::dialog::{Dialog, DialogError, ResponseId};
use crate::dialog_actions::{
    DEFAULT_DIALOG_BUTTON_HEIGHT, DEFAULT_DIALOG_BUTTON_WIDTH, DialogAction, DialogActionError,
    DialogActionRole, DialogActions,
};
use crate::gdk_program::{GdkProgram, GdkProgramError};
use crate::grid::{Grid, GridAttachment, GridError};
use crate::icon_set::IconSize;
use crate::icon_theme::{IconTheme, IconThemeError};
use crate::image::{Image, ImageError, ImagePixels};
use crate::link_button::{LinkButton, LinkButtonError};
use crate::localization::{GTK_COMPAT_TRANSLATION_DOMAIN, LocaleError, TranslationContext};
use crate::scrolled_window::{
    ScrolledWindow, ScrolledWindowError, ScrolledWindowPolicies, ScrolledWindowPolicy,
};
use crate::signal::{HandledSignal, HandlerId};
use crate::stack::{Stack, StackChildId, StackError, WeakStack};
use crate::stack_switcher::{StackSwitcher, StackSwitcherError};
use crate::widget::{
    Button, Label, LabelJustification, WidgetChange, WidgetError, WidgetState, WidgetStyleError,
};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_layout::{WidgetAlignment, WidgetLayoutAxis, WidgetLayoutError, WidgetMargins};
use crate::widget_object::{OwnedWidget, WidgetObject};
use crate::window::{Window, WindowError};
use crate::window_group::WindowEnvironment;
use std::cell::{Cell, Ref, RefCell};
use std::fmt::{self, Write as _};
use std::rc::{Rc, Weak};
use std::sync::Arc;

const ABOUT_CONTENT_SPACING: i16 = 12;
const ABOUT_CREDITS_ROW_SPACING: u32 = 2;
const ABOUT_CREDITS_COLUMN_SPACING: u32 = 8;
const ABOUT_CREDITS_PAGE_SPACING: i16 = 8;
const ABOUT_CREDITS_BORDER: i16 = 5;
const ABOUT_SMALL_MARKUP_OPEN: &str = "<span size=\"small\">";
const ABOUT_SMALL_MARKUP_CLOSE: &str = "</span>";
const ABOUT_LICENSE_MAX_WIDTH_CHARS: i32 = 60;
const ABOUT_TITLE_FORMAT: &str = "About %s";
const ABOUT_LINK_ERROR_TEXT: &str = "Could not show link";
const ABOUT_LICENSE_PREAMBLE: &str =
    "This program comes with absolutely no warranty.\nSee the <a href=\"%s\">%s</a> for details.";
const ABOUT_LOGO_SIZE_STEPS: [i32; 4] = [48, 64, 96, 128];
const ABOUT_SCALABLE_ICON_SIZE: i32 = -1;
// Width, precision and position numbers come from translation catalogs; this bounds padding.
const MAX_ABOUT_FORMAT_NUMBER: usize = 65_536;
const MAIN_PAGE: &str = "main";
const CREDITS_PAGE: &str = "credits";
const LICENSE_PAGE: &str = "license";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AboutLicense {
    #[default]
    Unknown,
    Custom,
    Gpl20OrLater,
    Gpl30OrLater,
    Lgpl21OrLater,
    Lgpl30OrLater,
    Bsd2Clause,
    Mit,
    Artistic20,
    Gpl20Only,
    Gpl30Only,
    Lgpl21Only,
    Lgpl30Only,
    Agpl30OrLater,
    Agpl30Only,
    Bsd3Clause,
    Apache20,
    Mpl20,
}

impl AboutLicense {
    pub fn name(self) -> &'static str {
        self.details().0
    }

    pub fn url(self) -> Option<&'static str> {
        self.details().1
    }

    fn details(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Unknown => ("License", None),
            Self::Custom => ("Custom License", None),
            Self::Gpl20OrLater => (
                "GNU General Public License, version 2 or later",
                Some("https://www.gnu.org/licenses/old-licenses/gpl-2.0.html"),
            ),
            Self::Gpl30OrLater => (
                "GNU General Public License, version 3 or later",
                Some("https://www.gnu.org/licenses/gpl-3.0.html"),
            ),
            Self::Lgpl21OrLater => (
                "GNU Lesser General Public License, version 2.1 or later",
                Some("https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html"),
            ),
            Self::Lgpl30OrLater => (
                "GNU Lesser General Public License, version 3 or later",
                Some("https://www.gnu.org/licenses/lgpl-3.0.html"),
            ),
            Self::Bsd2Clause => (
                "BSD 2-Clause License",
                Some("https://opensource.org/licenses/bsd-license.php"),
            ),
            Self::Mit => (
                "The MIT License (MIT)",
                Some("https://opensource.org/licenses/mit-license.php"),
            ),
            Self::Artistic20 => (
                "Artistic License 2.0",
                Some("https://opensource.org/licenses/artistic-license-2.0.php"),
            ),
            Self::Gpl20Only => (
                "GNU General Public License, version 2 only",
                Some("https://www.gnu.org/licenses/old-licenses/gpl-2.0.html"),
            ),
            Self::Gpl30Only => (
                "GNU General Public License, version 3 only",
                Some("https://www.gnu.org/licenses/gpl-3.0.html"),
            ),
            Self::Lgpl21Only => (
                "GNU Lesser General Public License, version 2.1 only",
                Some("https://www.gnu.org/licenses/old-licenses/lgpl-2.1.html"),
            ),
            Self::Lgpl30Only => (
                "GNU Lesser General Public License, version 3 only",
                Some("https://www.gnu.org/licenses/lgpl-3.0.html"),
            ),
            Self::Agpl30OrLater => (
                "GNU Affero General Public License, version 3 or later",
                Some("https://www.gnu.org/licenses/agpl-3.0.html"),
            ),
            Self::Agpl30Only => (
                "GNU Affero General Public License, version 3 only",
                Some("https://www.gnu.org/licenses/agpl-3.0.html"),
            ),
            Self::Bsd3Clause => (
                "BSD 3-Clause License",
                Some("https://opensource.org/licenses/BSD-3-Clause"),
            ),
            Self::Apache20 => (
                "Apache License, Version 2.0",
                Some("https://opensource.org/licenses/Apache-2.0"),
            ),
            Self::Mpl20 => (
                "Mozilla Public License 2.0",
                Some("https://opensource.org/licenses/MPL-2.0"),
            ),
        }
    }
}

/// Logo image storage. Empty is the template image-missing icon; DefaultIcons is the icon set
/// built from the default window icon list, which neither logo getter reports.
#[derive(Clone, Debug, Default)]
pub enum AboutLogo {
    #[default]
    Empty,
    /// gtk_about_dialog_set_logo_icon_name(NULL): the image is cleared.
    Cleared,
    Pixels(Arc<ImagePixels>),
    IconName(Arc<str>),
    DefaultIcons(Vec<Arc<ImagePixels>>),
}

// gtkaboutdialog.ui logo image icon name, shown until a logo or default icon list applies.
const ABOUT_TEMPLATE_LOGO_ICON: &str = "image-missing";

// Explicit metadata overrides shared program identity; an absent program uses
// the native process argument name at construction, without a global registry.
#[derive(Clone, Debug, Default)]
pub struct AboutDefaults {
    pub program_name: Option<Arc<str>>,
    pub logo: Option<Arc<ImagePixels>>,
    pub program: Option<GdkProgram>,
}

type People = Option<Arc<[Arc<str>]>>;

#[derive(Clone, Debug)]
struct CreditSection {
    name: Arc<str>,
    people: Arc<[Arc<str>]>,
}

#[derive(Clone, Debug, Default)]
struct Metadata {
    program_name: Option<Arc<str>>,
    version: Option<Arc<str>>,
    copyright: Option<Arc<str>>,
    comments: Option<Arc<str>>,
    license: Option<Arc<str>>,
    license_type: AboutLicense,
    wrap_license: bool,
    website: Option<Arc<str>>,
    website_label: Option<Arc<str>>,
    translator_credits: Option<Arc<str>>,
    authors: People,
    documenters: People,
    artists: People,
    credit_sections: Vec<CreditSection>,
    logo: AboutLogo,
}

impl Metadata {
    fn translators(&self) -> People {
        let credits = self.translator_credits.as_deref()?;
        if credits == "translator_credits" || credits == "translator-credits" {
            return None;
        }
        Some(credits.split('\n').map(Arc::from).collect())
    }

    fn has_credits(&self) -> bool {
        self.authors.is_some()
            || self.documenters.is_some()
            || self.artists.is_some()
            || !self.credit_sections.is_empty()
            || self.translators().is_some()
    }

    fn has_custom_license(&self) -> bool {
        self.license_type == AboutLicense::Custom
            && self
                .license
                .as_deref()
                .is_some_and(|value| !value.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AboutProperty {
    ProgramName,
    Version,
    Copyright,
    Comments,
    License,
    LicenseType,
    WrapLicense,
    Website,
    WebsiteLabel,
    TranslatorCredits,
    Authors,
    Documenters,
    Artists,
    Logo,
    LogoIconName,
}

impl AboutProperty {
    pub fn name(self) -> &'static str {
        match self {
            Self::ProgramName => "program-name",
            Self::Version => "version",
            Self::Copyright => "copyright",
            Self::Comments => "comments",
            Self::License => "license",
            Self::LicenseType => "license-type",
            Self::WrapLicense => "wrap-license",
            Self::Website => "website",
            Self::WebsiteLabel => "website-label",
            Self::TranslatorCredits => "translator-credits",
            Self::Authors => "authors",
            Self::Documenters => "documenters",
            Self::Artists => "artists",
            Self::Logo => "logo",
            Self::LogoIconName => "logo-icon-name",
        }
    }
}

#[derive(Clone, Debug)]
pub enum AboutValue {
    Text(Option<Arc<str>>),
    People(People),
    LicenseType(AboutLicense),
    Boolean(bool),
    Pixels(Option<Arc<ImagePixels>>),
}

#[derive(Debug)]
pub enum AboutError {
    WrongPropertyType,
    TranslationFormat,
    MissingIconTheme,
    IconData(crate::icon_set::IconDataError),
    Program(GdkProgramError),
    Image(ImageError),
    IconTheme(IconThemeError),
    Window(WindowError),
    Widget(WidgetError),
    Box(WidgetBoxError),
    Stack(StackError),
    Switcher(StackSwitcherError),
    Link(LinkButtonError),
    Dialog(DialogError),
    Actions(DialogActionError),
    Grid(GridError),
    Layout(WidgetLayoutError),
    Scrolled(ScrolledWindowError),
    Localization(LocaleError),
    Style(WidgetStyleError),
    /// The link error dialog could not be built or presented.
    LinkDialog(String),
}

/// Why the class handler could not show a link; its text is the error dialog's detail.
#[derive(Debug)]
pub enum AboutLinkError {
    Launch(crate::uri_launcher::UriLaunchError),
    /// The window has no work context to complete the asynchronous launch.
    MissingContext,
}

impl fmt::Display for AboutLinkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Launch(error) => write!(formatter, "{error}"),
            Self::MissingContext => formatter.write_str("no main context can complete the launch"),
        }
    }
}

macro_rules! about_error_from {
    ($($variant:ident($source:ty)),* $(,)?) => {
        $(impl From<$source> for AboutError {
            fn from(error: $source) -> Self {
                Self::$variant(error)
            }
        })*
    };
}

about_error_from!(
    Program(GdkProgramError),
    Image(ImageError),
    IconTheme(IconThemeError),
    Window(WindowError),
    Widget(WidgetError),
    Box(WidgetBoxError),
    Stack(StackError),
    Switcher(StackSwitcherError),
    Link(LinkButtonError),
    Dialog(DialogError),
    Actions(DialogActionError),
    Grid(GridError),
    Layout(WidgetLayoutError),
    Scrolled(ScrolledWindowError),
    Localization(LocaleError),
    Style(WidgetStyleError),
);

impl fmt::Display for AboutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "about dialog error: {self:?}")
    }
}

impl std::error::Error for AboutError {}

/// Widget tree built from the current metadata and installed as the window content.
/// Named logos resolve through the explicit icon theme; without one a rebuild fails.
#[derive(Clone)]
pub struct AboutContent {
    pub root: WidgetBox,
    pub stack: Stack,
    pub switcher: StackSwitcher,
    pub logo: Image,
    pub name_label: Label,
    pub version_label: Label,
    pub license_label: Label,
    pub license_page: Option<Label>,
    pub links: Vec<LinkButton>,
    pub credits_grid: Grid,
    pub close_button: Button,
}

// Moves between rebuilt stacks; its text stays at the first-open metadata, matching GTK's
// once-only credits population.
struct CreditsPage {
    root: WidgetBox,
    grid: Grid,
    initialized: Cell<bool>,
    attached: RefCell<Option<(WeakStack, StackChildId)>>,
}

struct Inner {
    window: Window,
    dialog: Dialog,
    defaults: AboutDefaults,
    metadata: RefCell<Metadata>,
    content: RefCell<Option<Rc<AboutContent>>>,
    credits_page: RefCell<Option<Rc<CreditsPage>>>,
    translations: TranslationContext,
    activate_link: HandledSignal<Arc<str>>,
    link_error: RefCell<Option<AboutError>>,
    base_handler: Cell<Option<HandlerId>>,
    icon_theme: RefCell<Option<(IconTheme, HandlerId)>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.window.widget().disconnect_changed(handler);
        }
        self.dialog.destroy();
        if let Some((theme, handler)) = self.icon_theme.get_mut().take() {
            theme.disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct AboutDialog {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakAboutDialog {
    inner: Weak<Inner>,
}

impl WeakAboutDialog {
    pub fn upgrade(&self) -> Option<AboutDialog> {
        self.inner.upgrade().map(|inner| AboutDialog { inner })
    }
}

impl WidgetObject for AboutDialog {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.inner.window.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.inner.window.forall_children()
    }
}

impl AboutDialog {
    pub fn new() -> Result<Self, AboutError> {
        Self::new_with_defaults(AboutDefaults::default())
    }

    pub fn new_with_defaults(defaults: AboutDefaults) -> Result<Self, AboutError> {
        Self::new_with_services(defaults, None)
    }

    pub fn new_with_services(
        defaults: AboutDefaults,
        theme: Option<&IconTheme>,
    ) -> Result<Self, AboutError> {
        Self::with_window(defaults, theme, Window::new())
    }

    pub fn new_with_environment(
        defaults: AboutDefaults,
        theme: Option<&IconTheme>,
        environment: &WindowEnvironment,
    ) -> Result<Self, AboutError> {
        Self::with_window(defaults, theme, Window::with_environment(environment)?)
    }

    fn with_window(
        mut defaults: AboutDefaults,
        theme: Option<&IconTheme>,
        window: Window,
    ) -> Result<Self, AboutError> {
        if defaults.program.is_none() && defaults.program_name.is_none() {
            defaults.program = Some(GdkProgram::from_process()?);
        }
        window
            .widget()
            .set_constructed_type("GtkAboutDialog", "window");
        let dialog = Dialog::new();
        let close = DialogAction::new(
            DialogActionRole::Close,
            ResponseId::DELETE_EVENT,
            "Close",
            DEFAULT_DIALOG_BUTTON_WIDTH,
            DEFAULT_DIALOG_BUTTON_HEIGHT,
        )?;
        let mut actions = DialogActions::new(vec![close])?;
        actions.set_default_response(Some(ResponseId::DELETE_EVENT))?;
        dialog.set_actions(actions)?;
        let metadata = Metadata {
            program_name: default_program_name(&defaults),
            logo: defaults
                .logo
                .clone()
                .map(AboutLogo::Pixels)
                .or_else(|| default_icon_logo(&window))
                .unwrap_or_default(),
            ..Metadata::default()
        };
        let about = Self {
            inner: Rc::new(Inner {
                window,
                dialog,
                defaults,
                metadata: RefCell::new(metadata),
                content: RefCell::new(None),
                credits_page: RefCell::new(None),
                translations: TranslationContext::new(),
                activate_link: HandledSignal::new(),
                link_error: RefCell::new(None),
                base_handler: Cell::new(None),
                icon_theme: RefCell::new(None),
            }),
        };
        let weak = about.downgrade();
        let handler = about.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(about)) = (change, weak.upgrade()) {
                about.inner.dialog.destroy();
                about.inner.content.take();
                // Terminal destroy releases the activate-link handlers, as GObject's dispose.
                about.inner.activate_link.disconnect_all();
            }
        })?;
        about.inner.base_handler.set(Some(handler));
        match theme {
            Some(theme) => about.set_icon_theme(Some(theme))?,
            None => about.synchronize_content()?,
        }
        Ok(about)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.window.widget()
    }

    pub fn window(&self) -> Window {
        self.inner.window.clone()
    }

    pub fn dialog(&self) -> Dialog {
        self.inner.dialog.clone()
    }

    pub fn downgrade(&self) -> WeakAboutDialog {
        WeakAboutDialog {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn content(&self) -> Option<Rc<AboutContent>> {
        self.inner.content.borrow().clone()
    }

    pub fn application_program(&self) -> Option<GdkProgram> {
        self.inner.defaults.program.clone()
    }

    pub fn credit_translations(&self) -> TranslationContext {
        self.inner.translations.clone()
    }

    pub fn credits_initialized(&self) -> bool {
        self.inner
            .credits_page
            .borrow()
            .as_ref()
            .is_some_and(|page| page.initialized.get())
    }

    /// Replaces the theme used for named logos; its change signal rebuilds the content.
    pub fn set_icon_theme(&self, theme: Option<&IconTheme>) -> Result<(), AboutError> {
        let next = match theme {
            Some(theme) => {
                let weak = self.downgrade();
                let handler = theme.connect_changed(move |_| {
                    if let Some(about) = weak.upgrade() {
                        let _ = about.synchronize_content();
                    }
                });
                Some((theme.clone(), handler))
            }
            None => None,
        };
        if let Some((retired, handler)) = self.inner.icon_theme.replace(next) {
            retired.disconnect_changed(handler);
        }
        self.synchronize_content()
    }

    pub fn connect_activate_link(
        &self,
        callback: impl Fn(&Arc<str>) -> bool + 'static,
    ) -> HandlerId {
        self.inner.activate_link.connect(callback)
    }

    pub fn disconnect_activate_link(&self, handler: HandlerId) -> bool {
        self.inner.activate_link.disconnect(handler)
    }

    /// Emits activate-link; when no handler returns true the class handler runs, so, as in GTK,
    /// the URI always counts as handled.
    pub fn activate_link(&self, uri: &str) -> bool {
        // Terminal destroy: a destroyed dialog emits nothing and never launches the URI.
        if self.widget().is_destroyed() {
            return false;
        }
        let uri = Arc::<str>::from(uri);
        if self.inner.activate_link.emit_handled(&uri).is_none() {
            self.activate_link_default(&uri);
        }
        true
    }

    /// GTK3.24.52 class handler: only a launch refused at the call presents the link error
    /// dialog; GTK's call starts asynchronously once exported, so later failures show nothing.
    pub fn activate_link_default(&self, uri: &str) {
        use crate::uri_launcher::show_uri_on_window;
        let current = crate::gdk_desktop::GDK_CURRENT_TIME;
        let launch = match show_uri_on_window(Some(&self.inner.window), uri, current) {
            Ok(launch) => launch,
            Err(error) => return self.show_link_error(&AboutLinkError::Launch(error)),
        };
        // An unrealized dialog has no work context yet: the environment's event context runs it.
        let window = &self.inner.window;
        let context = window.widget_work_context().or_else(|| {
            let services = window.environment().native_services();
            services.map(|services| services.events.context())
        });
        let Some(context) = context else {
            return self.show_link_error(&AboutLinkError::MissingContext);
        };
        context.spawn_local(async move {
            let _ = launch.await;
        });
    }

    // A modal, destroy-with-parent error dialog over this window; Close destroys it. Building
    // failures are kept for take_link_error.
    fn show_link_error(&self, cause: &AboutLinkError) {
        if let Err(error) = self.present_link_error(cause) {
            self.inner.link_error.replace(Some(error));
        }
    }

    fn present_link_error(&self, cause: &AboutLinkError) -> Result<(), AboutError> {
        use crate::dialog::{MessageButtons, MessageDialog, MessageType};
        let window = &self.inner.window;
        let text = self.translate(ABOUT_LINK_ERROR_TEXT)?;
        let message = MessageDialog::new(
            Some(window),
            MessageType::Error,
            MessageButtons::Close,
            &text,
        )
        .map_err(|error| AboutError::LinkDialog(error.to_string()))?;
        message
            .format_secondary_text(Some(&cause.to_string()))
            .map_err(|error| AboutError::LinkDialog(error.to_string()))?;
        let dialog = message.dialog();
        dialog.window().set_destroy_with_parent(true);
        dialog.connect_response(|(dialog, _)| {
            dialog.window().widget().destroy();
        });
        dialog.window().widget().set_visible(true)?;
        dialog
            .window()
            .get_group()
            .add_grab(&OwnedWidget::new(message))
            .map(drop)
            .map_err(|error| AboutError::LinkDialog(format!("{error:?}")))
    }

    /// The failure that kept the last link error dialog from being presented.
    pub fn take_link_error(&self) -> Option<AboutError> {
        self.inner.link_error.borrow_mut().take()
    }

    fn metadata(&self) -> Ref<'_, Metadata> {
        self.inner.metadata.borrow()
    }

    /// Commits a change, rebuilds the content and then notifies each property in order.
    /// A rebuild error is returned after notification; the metadata stays committed.
    fn edit(
        &self,
        properties: &[AboutProperty],
        change: impl FnOnce(&mut Metadata),
    ) -> Result<(), AboutError> {
        change(&mut self.inner.metadata.borrow_mut());
        let rebuilt = self.synchronize_content();
        for property in properties {
            self.widget().notify_property(property.name());
        }
        rebuilt
    }

    pub fn get_program_name(&self) -> Option<Arc<str>> {
        self.metadata().program_name.clone()
    }

    /// None restores the default program name.
    pub fn set_program_name(&self, value: Option<&str>) -> Result<(), AboutError> {
        let value = value
            .map(Arc::from)
            .or_else(|| default_program_name(&self.inner.defaults));
        self.edit(&[AboutProperty::ProgramName], |state| {
            state.program_name = value
        })
    }

    pub fn get_version(&self) -> Option<Arc<str>> {
        self.metadata().version.clone()
    }

    pub fn set_version(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::Version], |state| {
            state.version = value.map(Arc::from)
        })
    }

    pub fn get_copyright(&self) -> Option<Arc<str>> {
        self.metadata().copyright.clone()
    }

    pub fn set_copyright(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::Copyright], |state| {
            state.copyright = value.map(Arc::from)
        })
    }

    pub fn get_comments(&self) -> Option<Arc<str>> {
        self.metadata().comments.clone()
    }

    pub fn set_comments(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::Comments], |state| {
            state.comments = value.map(Arc::from)
        })
    }

    pub fn get_license(&self) -> Option<Arc<str>> {
        self.metadata().license.clone()
    }

    /// Some text makes the license Custom; None resets it to Unknown.
    pub fn set_license(&self, license: Option<&str>) -> Result<(), AboutError> {
        let properties = [AboutProperty::License, AboutProperty::LicenseType];
        self.edit(&properties, |state| {
            state.license_type = match license {
                Some(_) => AboutLicense::Custom,
                None => AboutLicense::Unknown,
            };
            state.license = license.map(Arc::from);
        })
    }

    pub fn get_website(&self) -> Option<Arc<str>> {
        self.metadata().website.clone()
    }

    pub fn set_website(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::Website], |state| {
            state.website = value.map(Arc::from)
        })
    }

    pub fn get_website_label(&self) -> Option<Arc<str>> {
        self.metadata().website_label.clone()
    }

    pub fn set_website_label(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::WebsiteLabel], |state| {
            state.website_label = value.map(Arc::from)
        })
    }

    pub fn get_translator_credits(&self) -> Option<Arc<str>> {
        self.metadata().translator_credits.clone()
    }

    pub fn set_translator_credits(&self, value: Option<&str>) -> Result<(), AboutError> {
        self.edit(&[AboutProperty::TranslatorCredits], |state| {
            state.translator_credits = value.map(Arc::from)
        })
    }

    pub fn get_authors(&self) -> People {
        self.metadata().authors.clone()
    }

    pub fn set_authors(&self, people: Option<&[&str]>) -> Result<(), AboutError> {
        self.set_people(AboutProperty::Authors, owned_people(people))
    }

    pub fn get_documenters(&self) -> People {
        self.metadata().documenters.clone()
    }

    pub fn set_documenters(&self, people: Option<&[&str]>) -> Result<(), AboutError> {
        self.set_people(AboutProperty::Documenters, owned_people(people))
    }

    pub fn get_artists(&self) -> People {
        self.metadata().artists.clone()
    }

    pub fn set_artists(&self, people: Option<&[&str]>) -> Result<(), AboutError> {
        self.set_people(AboutProperty::Artists, owned_people(people))
    }

    fn set_people(&self, property: AboutProperty, people: People) -> Result<(), AboutError> {
        self.edit(&[property], |state| match property {
            AboutProperty::Authors => state.authors = people,
            AboutProperty::Documenters => state.documenters = people,
            _ => state.artists = people,
        })
    }

    pub fn get_property(&self, property: AboutProperty) -> AboutValue {
        match property {
            AboutProperty::ProgramName => AboutValue::Text(self.get_program_name()),
            AboutProperty::Version => AboutValue::Text(self.get_version()),
            AboutProperty::Copyright => AboutValue::Text(self.get_copyright()),
            AboutProperty::Comments => AboutValue::Text(self.get_comments()),
            AboutProperty::License => AboutValue::Text(self.get_license()),
            AboutProperty::Website => AboutValue::Text(self.get_website()),
            AboutProperty::WebsiteLabel => AboutValue::Text(self.get_website_label()),
            AboutProperty::TranslatorCredits => AboutValue::Text(self.get_translator_credits()),
            AboutProperty::Authors => AboutValue::People(self.get_authors()),
            AboutProperty::Documenters => AboutValue::People(self.get_documenters()),
            AboutProperty::Artists => AboutValue::People(self.get_artists()),
            AboutProperty::LicenseType => AboutValue::LicenseType(self.get_license_type()),
            AboutProperty::WrapLicense => AboutValue::Boolean(self.get_wrap_license()),
            AboutProperty::Logo => AboutValue::Pixels(self.get_logo()),
            AboutProperty::LogoIconName => AboutValue::Text(self.get_logo_icon_name()),
        }
    }

    pub fn set_property(
        &self,
        property: AboutProperty,
        value: AboutValue,
    ) -> Result<(), AboutError> {
        use AboutProperty as P;
        match (property, value) {
            (P::ProgramName, AboutValue::Text(text)) => self.set_program_name(text.as_deref()),
            (P::Version, AboutValue::Text(text)) => self.set_version(text.as_deref()),
            (P::Copyright, AboutValue::Text(text)) => self.set_copyright(text.as_deref()),
            (P::Comments, AboutValue::Text(text)) => self.set_comments(text.as_deref()),
            (P::License, AboutValue::Text(text)) => self.set_license(text.as_deref()),
            (P::Website, AboutValue::Text(text)) => self.set_website(text.as_deref()),
            (P::WebsiteLabel, AboutValue::Text(text)) => self.set_website_label(text.as_deref()),
            (P::TranslatorCredits, AboutValue::Text(text)) => {
                self.set_translator_credits(text.as_deref())
            }
            (P::Authors | P::Documenters | P::Artists, AboutValue::People(people)) => {
                self.set_people(property, people)
            }
            (P::LicenseType, AboutValue::LicenseType(license)) => self.set_license_type(license),
            (P::WrapLicense, AboutValue::Boolean(wrap)) => self.set_wrap_license(wrap),
            (P::Logo, AboutValue::Pixels(pixels)) => self.set_logo(pixels),
            (P::LogoIconName, AboutValue::Text(name)) => self.set_logo_icon_name(name.as_deref()),
            _ => Err(AboutError::WrongPropertyType),
        }
    }

    /// The logo image's pixbuf; a destroyed dialog's image is gone, as in GTK.
    pub fn get_logo(&self) -> Option<Arc<ImagePixels>> {
        if self.widget().is_destroyed() {
            return None;
        }
        match &self.metadata().logo {
            AboutLogo::Pixels(pixels) => Some(pixels.clone()),
            _ => None,
        }
    }

    pub fn get_logo_icon_name(&self) -> Option<Arc<str>> {
        if self.widget().is_destroyed() {
            return None;
        }
        match &self.metadata().logo {
            AboutLogo::IconName(name) => Some(name.clone()),
            AboutLogo::Empty => Some(Arc::from(ABOUT_TEMPLATE_LOGO_ICON)),
            _ => None,
        }
    }

    // GTK set_logo(NULL): the default window icon list as an icon set, else explicit defaults.
    fn default_logo(&self) -> Option<AboutLogo> {
        default_icon_logo(&self.inner.window)
            .or_else(|| self.inner.defaults.logo.clone().map(AboutLogo::Pixels))
    }

    /// None falls back to the default window icon; with no fallback the logo is unchanged.
    pub fn set_logo(&self, pixels: Option<Arc<ImagePixels>>) -> Result<(), AboutError> {
        let logo = pixels
            .map(AboutLogo::Pixels)
            .or_else(|| self.default_logo());
        let mut properties = vec![AboutProperty::Logo];
        // GTK notifies logo-icon-name while the image still shows an icon name (the template's
        // image-missing included); a destroyed image shows none.
        if self.get_logo_icon_name().is_some() {
            properties.push(AboutProperty::LogoIconName);
        }
        self.edit(&properties, |state| {
            if let Some(logo) = logo {
                state.logo = logo;
            }
        })
    }

    /// None clears the logo image, as gtk_image_clear in GTK.
    pub fn set_logo_icon_name(&self, name: Option<&str>) -> Result<(), AboutError> {
        let logo = name.map_or(AboutLogo::Cleared, |name| {
            AboutLogo::IconName(Arc::from(name))
        });
        let mut properties = vec![AboutProperty::LogoIconName];
        if self.get_logo().is_some() {
            properties.push(AboutProperty::Logo);
        }
        self.edit(&properties, |state| state.logo = logo)
    }

    pub fn get_license_type(&self) -> AboutLicense {
        self.metadata().license_type
    }

    pub fn get_wrap_license(&self) -> bool {
        self.metadata().wrap_license
    }

    pub fn set_wrap_license(&self, wrap: bool) -> Result<(), AboutError> {
        if self.get_wrap_license() == wrap {
            return Ok(());
        }
        self.edit(&[AboutProperty::WrapLicense], |state| {
            state.wrap_license = wrap
        })
    }

    /// Known licenses replace the text with a translated, wrapped preamble linking the
    /// license URL or the website. Notifications follow GTK's frozen queue, newest first.
    pub fn set_license_type(&self, license: AboutLicense) -> Result<(), AboutError> {
        if self.get_license_type() == license {
            return Ok(());
        }
        if license == AboutLicense::Custom {
            return self.edit(&[AboutProperty::LicenseType], |state| {
                state.license_type = license
            });
        }
        let name = self.translate(license.name())?;
        let format = self.translate(ABOUT_LICENSE_PREAMBLE)?;
        let url = license
            .url()
            .map(Arc::from)
            .or_else(|| self.get_website())
            .unwrap_or_else(|| Arc::from("(null)"));
        let preamble = format_about_translation(&format, &[url.as_ref(), name.as_str()])?;
        let properties = [
            AboutProperty::LicenseType,
            AboutProperty::License,
            AboutProperty::WrapLicense,
        ];
        self.edit(&properties, |state| {
            state.license_type = license;
            state.license = Some(Arc::from(preamble));
            state.wrap_license = true;
        })
    }

    pub fn add_credit_section(&self, name: &str, people: &[&str]) -> Result<(), AboutError> {
        let section = CreditSection {
            name: Arc::from(name),
            people: people.iter().copied().map(Arc::from).collect(),
        };
        self.edit(&[], |state| state.credit_sections.push(section))
    }

    fn translate(&self, message: &str) -> Result<String, AboutError> {
        Ok(self
            .inner
            .translations
            .translate(Some(GTK_COMPAT_TRANSLATION_DOMAIN), message)?)
    }

    /// Rebuilds the title and content tree from the current metadata, keeping the selected
    /// page and the retained credits page; a visible credits page is populated.
    pub fn synchronize_content(&self) -> Result<(), AboutError> {
        let metadata = self.metadata().clone();
        let program = metadata.program_name.as_deref().unwrap_or("(null)");
        let title = format_about_translation(&self.translate(ABOUT_TITLE_FORMAT)?, &[program])?;
        self.inner.window.set_title(Some(&title))?;
        let content = Rc::new(self.build_content(&metadata)?);
        self.inner
            .window
            .set_child(Some(&OwnedWidget::new(content.root.clone())))?;
        self.inner.content.replace(Some(content.clone()));
        if content.stack.visible_child_name().as_deref() == Some(CREDITS_PAGE) {
            self.populate_credits_once()?;
        }
        Ok(())
    }

    fn build_content(&self, metadata: &Metadata) -> Result<AboutContent, AboutError> {
        let root = WidgetBox::new(BoxOrientation::Vertical, ABOUT_CONTENT_SPACING);
        let main = WidgetBox::new(BoxOrientation::Vertical, ABOUT_CONTENT_SPACING);
        let stack = Stack::new();
        let switcher = StackSwitcher::new()?;
        let logo = self.build_logo(&metadata.logo)?;
        pack(&main, OwnedWidget::new(logo.clone()))?;

        let name_label = Label::new("");
        let program = metadata.program_name.as_deref().unwrap_or("(null)");
        name_label.set_markup(format!(
            "<span weight=\"bold\">{}</span>",
            crate::text_markup::escape_text(program)
        ))?;
        name_label.set_selectable(true)?;
        pack(&main, OwnedWidget::new(name_label.clone()))?;
        let version_label = Label::new("");
        if let Some(version) = metadata.version.as_deref() {
            allow_invalid_markup(version_label.set_markup(version))?;
        }
        version_label.set_selectable(true)?;
        pack(&main, OwnedWidget::new(version_label.clone()))?;
        version_label
            .widget()
            .set_visible(metadata.version.is_some())?;
        for text in [&metadata.comments, &metadata.copyright]
            .into_iter()
            .flatten()
        {
            pack_label(&main, text)?;
        }
        let mut links = Vec::new();
        if let Some(uri) = metadata.website.as_deref() {
            let caption = metadata.website_label.as_deref().unwrap_or("Website");
            links.push(self.pack_link(&main, uri, caption)?);
        } else if let Some(label) = metadata.website_label.as_deref() {
            pack_label(&main, label)?;
        }

        let license_label = Label::new("license");
        license_label.set_use_markup(true)?;
        license_label.set_justify(LabelJustification::Center)?;
        license_label.set_line_wrap(true)?;
        license_label.set_selectable(true)?;
        license_label.widget().set_no_show_all(true)?;
        license_label.set_max_width_chars(ABOUT_LICENSE_MAX_WIDTH_CHARS)?;
        let license_visible =
            metadata.license_type != AboutLicense::Custom && metadata.license.is_some();
        if license_visible {
            let license = metadata.license.as_deref().unwrap_or("");
            allow_invalid_markup(license_label.set_markup(format!(
                "{ABOUT_SMALL_MARKUP_OPEN}{license}{ABOUT_SMALL_MARKUP_CLOSE}"
            )))?;
        }
        license_label.connect_activate_link(self.link_forwarder());
        main.pack_start(OwnedWidget::new(license_label.clone()), false, false, 0)?;
        license_label.widget().set_visible(license_visible)?;
        main.widget().set_visible(true)?;
        stack.add_titled(
            OwnedWidget::new(main),
            MAIN_PAGE.to_owned(),
            "About".to_owned(),
        )?;

        let selected = self
            .content()
            .and_then(|content| content.stack.visible_child_name());
        let credits = self.credits_page()?;
        if let Some((owner, id)) = credits.attached.take() {
            if let Some(owner) = owner.upgrade() {
                owner.remove(id)?;
            }
        }
        credits.root.widget().set_visible(metadata.has_credits())?;
        let id = stack.add_titled(
            OwnedWidget::new(credits.root.clone()),
            CREDITS_PAGE.to_owned(),
            self.translate("Credits")?,
        )?;
        credits.attached.replace(Some((stack.downgrade(), id)));
        let license_page = if metadata.has_custom_license() {
            let label = Label::new(metadata.license.as_deref().unwrap_or("").to_owned());
            label.set_line_wrap(metadata.wrap_license)?;
            label.set_selectable(true)?;
            label.widget().set_visible(true)?;
            let page = OwnedWidget::new(label.clone());
            stack.add_titled(page, LICENSE_PAGE.to_owned(), "License".to_owned())?;
            Some(label)
        } else {
            None
        };
        if let Some(selected) = selected.filter(|name| stack.child_by_name(name).is_some()) {
            stack.set_visible_child_name(&selected)?;
        }
        let weak = self.downgrade();
        let observed = stack.downgrade();
        stack.connect_changed(move |_| {
            if let (Some(about), Some(stack)) = (weak.upgrade(), observed.upgrade()) {
                if stack.visible_child_name().as_deref() == Some(CREDITS_PAGE) {
                    let _ = about.populate_credits_once();
                }
            }
        });
        switcher.set_stack(Some(&stack))?;
        switcher
            .widget()
            .set_visible(metadata.has_credits() || metadata.has_custom_license())?;
        root.pack_start(OwnedWidget::new(switcher.clone()), false, true, 0)?;
        pack(&root, OwnedWidget::new(stack.clone()))?;

        let close_button = Button::new("Close");
        let weak = self.downgrade();
        close_button.connect_clicked(move |_| {
            if let Some(about) = weak.upgrade() {
                about.close();
            }
        })?;
        close_button.widget().set_visible(true)?;
        let action_row = WidgetBox::new(BoxOrientation::Horizontal, 0);
        action_row.pack_end(OwnedWidget::new(close_button.clone()), false, false, 0)?;
        action_row.widget().set_visible(true)?;
        root.pack_end(OwnedWidget::new(action_row), false, true, 0)?;
        root.widget().set_visible(true)?;
        Ok(AboutContent {
            root,
            stack,
            switcher,
            logo,
            name_label,
            version_label,
            license_label,
            license_page,
            links,
            credits_grid: credits.grid.clone(),
            close_button,
        })
    }

    // GTK's close button: answer delete-event, return to the main page and hide.
    fn close(&self) {
        let _ = self.inner.dialog.respond(ResponseId::DELETE_EVENT);
        if let Some(content) = self.content() {
            let _ = content.stack.set_visible_child_name(MAIN_PAGE);
        }
        let _ = self.widget().set_visible(false);
    }

    fn build_logo(&self, logo: &AboutLogo) -> Result<Image, AboutError> {
        let theme = self
            .inner
            .icon_theme
            .borrow()
            .as_ref()
            .map(|(theme, _)| theme.clone());
        let provider = || {
            theme
                .clone()
                .map(|theme| Rc::new(theme) as Rc<dyn crate::image::ImageIconProvider>)
        };
        let name = match logo {
            AboutLogo::Empty => {
                return Ok(match provider() {
                    Some(provider) => Image::new_from_icon_name(
                        Some(ABOUT_TEMPLATE_LOGO_ICON),
                        IconSize::DIALOG,
                        provider,
                    )?,
                    None => Image::new_from_named_resource(
                        ABOUT_TEMPLATE_LOGO_ICON,
                        IconSize::DIALOG,
                        None,
                    )?,
                });
            }
            AboutLogo::Cleared => return Ok(Image::new()),
            AboutLogo::Pixels(pixels) => return Ok(Image::new_from_pixels(pixels.clone())),
            AboutLogo::DefaultIcons(list) => {
                let set = crate::icon_set::IconSet::new();
                for pixels in list {
                    let mut source = crate::icon_set::IconSource::new();
                    source.set_pixbuf(Some(pixels.clone()));
                    set.add_source(&source).map_err(AboutError::IconData)?;
                }
                return Ok(Image::new_from_icon_set(
                    Some(set),
                    IconSize::DIALOG,
                    provider(),
                )?);
            }
            AboutLogo::IconName(name) => name,
        };
        let theme = theme.ok_or(AboutError::MissingIconTheme)?;
        let size = logo_pixel_size(&theme.get_icon_sizes(name));
        let image = Image::new();
        image.set_icon_provider(Some(Rc::new(theme)))?;
        image.set_pixel_size(size)?;
        image.set_from_icon_name(Some(name), IconSize::DIALOG)?;
        Ok(image)
    }

    // Link labels always report the URI handled so they never reach a default opener.
    fn link_forwarder(&self) -> impl Fn(&String) -> bool + 'static {
        let weak = self.downgrade();
        move |uri: &String| {
            if let Some(about) = weak.upgrade() {
                about.activate_link(uri);
            }
            true
        }
    }

    fn pack_link(
        &self,
        parent: &WidgetBox,
        uri: &str,
        caption: &str,
    ) -> Result<LinkButton, AboutError> {
        let link = LinkButton::new_with_label(uri, Some(caption))?;
        let weak = self.downgrade();
        let target = uri.to_owned();
        link.connect_activate_link(move |_| {
            if let Some(about) = weak.upgrade() {
                about.activate_link(&target);
            }
            true
        });
        pack(parent, OwnedWidget::new(link.clone()))?;
        Ok(link)
    }

    fn credits_page(&self) -> Result<Rc<CreditsPage>, AboutError> {
        if let Some(page) = self.inner.credits_page.borrow().clone() {
            return Ok(page);
        }
        let grid = Grid::new();
        grid.set_row_spacing(ABOUT_CREDITS_ROW_SPACING)?;
        grid.set_column_spacing(ABOUT_CREDITS_COLUMN_SPACING)?;
        set_alignment(
            &grid.widget(),
            WidgetAlignment::Center,
            WidgetAlignment::Start,
        )?;
        grid.widget().set_margins(WidgetMargins {
            left: ABOUT_CREDITS_BORDER,
            right: ABOUT_CREDITS_BORDER,
            top: ABOUT_CREDITS_BORDER,
            bottom: ABOUT_CREDITS_BORDER,
        })?;
        grid.widget().set_visible(true)?;
        let scrolled = ScrolledWindow::new()?;
        scrolled.set_policies(ScrolledWindowPolicies {
            horizontal: ScrolledWindowPolicy::Never,
            vertical: ScrolledWindowPolicy::Automatic,
        })?;
        scrolled.set_shadow_type(crate::frame::FrameShadowType::In)?;
        scrolled.set_child(Some(OwnedWidget::new(grid.clone())))?;
        if let Some(viewport) = scrolled.viewport() {
            viewport
                .widget()
                .get_style_context()?
                .add_class("view")
                .map_err(|error| AboutError::Style(WidgetStyleError::Context(error)))?;
        }
        scrolled.widget().set_visible(true)?;
        let root = WidgetBox::new(BoxOrientation::Vertical, ABOUT_CREDITS_PAGE_SPACING);
        root.widget().set_no_show_all(true)?;
        root.pack_start(OwnedWidget::new(scrolled), true, true, 0)?;
        let page = Rc::new(CreditsPage {
            root,
            grid,
            initialized: Cell::new(false),
            attached: RefCell::new(None),
        });
        self.inner.credits_page.replace(Some(page.clone()));
        Ok(page)
    }

    // Sections follow GTK: authors, documenters, translators, artists, then custom sections.
    fn populate_credits_once(&self) -> Result<(), AboutError> {
        let Some(page) = self.inner.credits_page.borrow().clone() else {
            return Ok(());
        };
        if page.initialized.replace(true) {
            return Ok(());
        }
        let metadata = self.metadata().clone();
        let translators = metadata.translators();
        let mut sections = Vec::new();
        for (heading, people) in [
            ("Created by", &metadata.authors),
            ("Documented by", &metadata.documenters),
            ("Translated by", &translators),
            ("Artwork by", &metadata.artists),
        ] {
            if let Some(people) = people {
                sections.push((self.translate(heading)?, people.clone()));
            }
        }
        for section in &metadata.credit_sections {
            sections.push((section.name.to_string(), section.people.clone()));
        }
        let mut row = 0;
        for (heading, people) in &sections {
            self.pack_credit_section(&page.grid, &mut row, heading, people)?;
        }
        Ok(())
    }

    fn pack_credit_section(
        &self,
        grid: &Grid,
        row: &mut i32,
        heading: &str,
        people: &[Arc<str>],
    ) -> Result<(), AboutError> {
        let title = markup_label(format!(
            "{ABOUT_SMALL_MARKUP_OPEN}{heading}{ABOUT_SMALL_MARKUP_CLOSE}"
        ))?;
        set_alignment(
            &title.widget(),
            WidgetAlignment::End,
            WidgetAlignment::Center,
        )?;
        attach(grid, &title, 0, *row)?;
        title.widget().set_visible(true)?;
        for person in people {
            let label = markup_label(format_about_credit_markup(person))?;
            label.set_selectable(true)?;
            set_alignment(
                &label.widget(),
                WidgetAlignment::Start,
                WidgetAlignment::Center,
            )?;
            label.connect_activate_link(self.link_forwarder());
            attach(grid, &label, 1, *row)?;
            label.widget().set_visible(true)?;
            *row += 1;
        }
        attach(grid, &Label::new(""), 1, *row)?;
        *row += 1;
        Ok(())
    }
}

fn default_program_name(defaults: &AboutDefaults) -> Option<Arc<str>> {
    defaults.program_name.clone().or_else(|| {
        let program = defaults.program.as_ref()?;
        program.get_application_name().map(Arc::from)
    })
}

fn owned_people(people: Option<&[&str]>) -> People {
    people.map(|people| people.iter().copied().map(Arc::from).collect())
}

fn logo_pixel_size(sizes: &[i32]) -> i32 {
    let largest = ABOUT_LOGO_SIZE_STEPS[ABOUT_LOGO_SIZE_STEPS.len() - 1];
    let mut best = 0;
    for &size in sizes {
        if size >= largest || size == ABOUT_SCALABLE_ICON_SIZE {
            return largest;
        }
        let step = ABOUT_LOGO_SIZE_STEPS
            .iter()
            .rev()
            .copied()
            .find(|step| size >= *step)
            .unwrap_or(ABOUT_LOGO_SIZE_STEPS[0]);
        best = best.max(step);
    }
    best
}

// Invalid markup is skipped as GTK only warns about it; other label failures propagate.
fn allow_invalid_markup<T>(result: Result<T, WidgetError>) -> Result<(), AboutError> {
    match result {
        Ok(_) | Err(WidgetError::InvalidMarkup) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn markup_label(markup: String) -> Result<Label, AboutError> {
    let label = Label::new(markup);
    allow_invalid_markup(label.set_use_markup(true))?;
    Ok(label)
}

fn set_alignment(
    widget: &WidgetState,
    horizontal: WidgetAlignment,
    vertical: WidgetAlignment,
) -> Result<(), AboutError> {
    widget.set_alignment(WidgetLayoutAxis::Horizontal, horizontal)?;
    widget.set_alignment(WidgetLayoutAxis::Vertical, vertical)?;
    Ok(())
}

fn attach(grid: &Grid, label: &Label, column: i32, row: i32) -> Result<(), AboutError> {
    let attachment = GridAttachment::new(column, row, 1, 1)?;
    grid.attach_object(OwnedWidget::new(label.clone()), attachment)?;
    Ok(())
}

fn pack(parent: &WidgetBox, object: OwnedWidget) -> Result<(), AboutError> {
    object.widget_state().set_visible(true)?;
    parent.pack_start(object, false, true, 0)?;
    Ok(())
}

fn pack_label(parent: &WidgetBox, text: &str) -> Result<(), AboutError> {
    let label = Label::new(text.to_owned());
    label.set_selectable(true)?;
    pack(parent, OwnedWidget::new(label))
}

// Catalog substitutions follow printf %s with optional n$ position, - flag, width and
// precision, keeping raw markup; precision may not split UTF8, other conversions fail.
fn format_about_translation(format: &str, values: &[&str]) -> Result<String, AboutError> {
    let bytes = format.as_bytes();
    let mut output = String::new();
    let mut cursor = 0;
    let mut next_argument = 0;
    while let Some(relative) = format[cursor..].find('%') {
        let start = cursor + relative;
        output.push_str(&format[cursor..start]);
        cursor = start + 1;
        if bytes.get(cursor) == Some(&b'%') {
            output.push('%');
            cursor += 1;
            continue;
        }
        let number_start = cursor;
        let number = format_number(bytes, &mut cursor)?;
        let argument = if bytes.get(cursor) == Some(&b'$') {
            cursor += 1;
            number
                .and_then(|number| number.checked_sub(1))
                .ok_or(AboutError::TranslationFormat)?
        } else {
            cursor = number_start;
            next_argument += 1;
            next_argument - 1
        };
        let left_aligned = bytes.get(cursor) == Some(&b'-');
        cursor += usize::from(left_aligned);
        let width = format_number(bytes, &mut cursor)?.unwrap_or(0);
        let precision = if bytes.get(cursor) == Some(&b'.') {
            cursor += 1;
            Some(format_number(bytes, &mut cursor)?.unwrap_or(0))
        } else {
            None
        };
        if bytes.get(cursor) != Some(&b's') {
            return Err(AboutError::TranslationFormat);
        }
        cursor += 1;
        let value = values.get(argument).ok_or(AboutError::TranslationFormat)?;
        let length = precision.map_or(value.len(), |precision| precision.min(value.len()));
        let text = value.get(..length).ok_or(AboutError::TranslationFormat)?;
        let padding = " ".repeat(width.saturating_sub(length));
        if left_aligned {
            output.push_str(text);
            output.push_str(&padding);
        } else {
            output.push_str(&padding);
            output.push_str(text);
        }
    }
    output.push_str(&format[cursor..]);
    Ok(output)
}

fn format_number(bytes: &[u8], cursor: &mut usize) -> Result<Option<usize>, AboutError> {
    let mut number = None;
    while let Some(digit) = bytes.get(*cursor).filter(|byte| byte.is_ascii_digit()) {
        let value = number.unwrap_or(0) * 10 + usize::from(digit - b'0');
        if value > MAX_ABOUT_FORMAT_NUMBER {
            return Err(AboutError::TranslationFormat);
        }
        number = Some(value);
        *cursor += 1;
    }
    Ok(number)
}

fn is_explicit_anchor(text: &str, start: usize) -> bool {
    matches!(text.as_bytes().get(start..start + 3), Some(b"<a " | b"<A "))
}

/// Formats one credit as small Label markup: bare http(s) URIs and bracketed emails (as mailto)
/// become anchors captioned by the escaped preceding name or the link; other text stays raw.
pub fn format_about_credit_markup(person: &str) -> String {
    let mut markup = String::from(ABOUT_SMALL_MARKUP_OPEN);
    let mut remaining = person;
    while !remaining.is_empty() {
        let bracket = remaining
            .find('<')
            .and_then(|start| Some((start, start + remaining[start..].find('>')?)));
        let uri = [remaining.find("http://"), remaining.find("https://")]
            .into_iter()
            .flatten()
            .min();
        let selected = match (uri, bracket) {
            (Some(start), bracket) if bracket.is_none_or(|(angle, _)| start < angle) => {
                let end = remaining[start..]
                    .find([' ', '\n', '\t'])
                    .map_or(remaining.len(), |end| start + end);
                Some((start, end, false))
            }
            (_, Some((start, _))) if is_explicit_anchor(remaining, start) => None,
            (_, Some((start, end))) => Some((start, end, true)),
            _ => None,
        };
        let Some((start, end, email)) = selected else {
            markup.push_str(remaining);
            break;
        };
        let name =
            remaining[..start].trim_matches(|character: char| character.is_ascii_whitespace());
        let name = crate::text_markup::escape_text(name);
        let link = &remaining[start + usize::from(email)..end];
        markup.push_str("<a href=\"");
        if email {
            markup.push_str("mailto:");
            for byte in link.bytes() {
                if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
                    markup.push(char::from(byte));
                } else {
                    let _ = write!(markup, "%{byte:02X}");
                }
            }
        } else {
            markup.push_str(link);
        }
        let caption: &str = if name.is_empty() { link } else { &name };
        let _ = write!(markup, "\">{caption}</a>");
        remaining = &remaining[end + usize::from(email)..];
    }
    markup.push_str(ABOUT_SMALL_MARKUP_CLOSE);
    markup
}

fn default_icon_logo(window: &Window) -> Option<AboutLogo> {
    let list = window.environment().get_default_icon_list();
    (!list.is_empty()).then_some(AboutLogo::DefaultIcons(list))
}
