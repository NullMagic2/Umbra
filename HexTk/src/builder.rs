//! Module: hex_toolkit::builder
//! Purpose: Parse UI descriptions and own the concrete Rust objects they create.
//! Created: 2026-10-06
//! Architecture: A private XML arena feeds staged construction through class chains (built-in
//! classes in builder_classes, registered application classes); custom tags, delayed object
//! properties and bindings run at finish, then publication is atomic. Named Rust callbacks connect
//! only through explicit caller operations. Templates share the arena and Buildable hooks. XML
//! names are ASCII; DTDs, external entities, namespaces and non-UTF-8 input are rejected.
//! Provenance: GTK 3.24.52 gtkbuilder.c, gtkbuilderparser.c, gtkbuilder.rnc, gtkcalendar.c
//! (GTK authors, LGPL-2.0-or-later); independent Rust UI definition interpretation.

use crate::box_layout::BoxOrientation;
use crate::builder_classes::BuiltinClass;
use crate::calendar::{
    Calendar, CalendarChange, CalendarDate, CalendarEvent, CalendarEventKind,
    CalendarPropertyNotification, CalendarPropertyValue,
};
use crate::check_button::CheckButton;
use crate::color::RgbProfile;
use crate::drawing_area::DrawingArea;
use crate::editable::{EditableChange, EditableSnapshot, MAX_EDITABLE_CHARACTERS};
use crate::entry::{
    Entry, EntryActivation, EntryDeleteRequest, EntryDisplayChange, EntryDisplayChangeKind,
    EntryInputHints, EntryInputPolicyChange, EntryInputPolicyChangeKind, EntryInputPurpose,
    EntryInvisibleCharacterChange, EntryInvisibleCharacterChangeKind, EntryMoveRequest,
    EntryOverwriteRequest, EntryProgressChange, EntryProgressProperty,
};
use crate::event_box::{EventBox, EventBoxChange, EventBoxChangeKind};
use crate::expander::{Expander, ExpanderChange, ExpanderChangeKind, ExpanderSlot};
use crate::fixed::Fixed;
use crate::header_bar::{HeaderBar, HeaderBarChange, HeaderBarChangeKind, HeaderBarPack};
use crate::image::Image;
use crate::level_bar::{LevelBar, LevelBarChange, LevelBarMode, LevelBarOffsetChange};
use crate::link_button::{
    LinkButton, LinkButtonProperty, LinkButtonPropertyNotification, LinkButtonPropertyValue,
};
use crate::notebook::{Notebook, NotebookChange, NotebookChangeKind, NotebookTabPosition};
use crate::overlay::Overlay;
use crate::png::PngDecodeOptions;
use crate::progress_bar::{
    ProgressBar, ProgressBarEllipsize, ProgressBarProperty, ProgressBarPropertyNotification,
    ProgressBarValue,
};
use crate::radio_button::{RadioButton, RadioGroupChange};
use crate::revealer::{
    Revealer, RevealerProperties, RevealerProperty, RevealerPropertyNotification,
    RevealerTransitionType,
};
use crate::search_bar::{SearchBar, SearchBarProperty, SearchBarPropertyNotification};
use crate::separator::{Separator, SeparatorChange};
use crate::signal::{HandlerId, Signal};
use crate::spinner::{Spinner, SpinnerChangeKind};
use crate::stack::{
    STACK_TRANSITION_TYPES, Stack, StackChildProperty, StackChildPropertyValue, StackProperty,
    StackPropertyNotification, StackPropertyValue, StackTransitionType,
};
use crate::stack_switcher::{
    StackSwitcher, StackSwitcherProperty, StackSwitcherPropertyNotification,
};
use crate::switch::{Switch, SwitchChange, SwitchChangeKind, SwitchSnapshot};
use crate::widget::{
    Button, ButtonAlignmentAxis, ButtonAlignmentChange, ButtonImagePosition, ButtonRelief,
    ButtonReliefChange, Label, LabelChange, LabelJustification, LabelWrapMode, PropertyChange,
    ToggleButton, WidgetChange, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxPack, WidgetBoxPacking};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use crate::window::{Window, WindowChange, WindowSlot};
use crate::xml::{Node, Xml, XmlContent};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

/// Maximum bytes read from one UI file, matching the XML parser input limit.
pub const MAX_BUILDER_BYTES: usize = crate::xml::MAX_XML_BYTES;
const LAST_NOTEBOOK_PAGE_INDEX: i32 = -1;
const MAX_CALENDAR_PROPERTY_DETAIL_SIZE: i32 = 127;
const NOTIFY_PREFIX: &str = "notify::";
const CALENDAR_PROPERTIES: [&str; 10] = [
    "year",
    "month",
    "day",
    "show-heading",
    "show-day-names",
    "no-month-change",
    "show-week-numbers",
    "show-details",
    "detail-width-chars",
    "detail-height-rows",
];
const LABEL_PROPERTIES: [&str; 16] = [
    "label",
    "use-underline",
    "mnemonic-keyval",
    "xalign",
    "yalign",
    "single-line-mode",
    "selectable",
    "cursor-position",
    "selection-bound",
    "wrap",
    "wrap-mode",
    "ellipsize",
    "lines",
    "width-chars",
    "max-width-chars",
    "justify",
];
const NOTEBOOK_PROPERTIES: [&str; 6] = [
    "show-tabs",
    "show-border",
    "tab-pos",
    "page",
    "scrollable",
    "border-width",
];
const WINDOW_PROPERTIES: [&str; 6] = [
    "title",
    "default-width",
    "default-height",
    "resizable",
    "deletable",
    "accept-focus",
];
const HEADER_BAR_PROPERTIES: [&str; 8] = [
    "title",
    "subtitle",
    "has-subtitle",
    "spacing",
    "show-close-button",
    "decoration-layout",
    "decoration-layout-set",
    "custom-title",
];
const LEVEL_BAR_PROPERTIES: [&str; 6] = [
    "value",
    "min-value",
    "max-value",
    "mode",
    "orientation",
    "inverted",
];
const BASE_PROPERTIES: [&str; 6] = [
    "visible",
    "sensitive",
    "no-show-all",
    "focus-on-click",
    "can-default",
    "receives-default",
];

/// Caller-owned construction inputs validated when a selected Calendar is built; every Calendar
/// starts from this image before ordered XML setters. No clock or locale lookup.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuilderCalendarContext {
    pub date: CalendarDate,
    pub week_start: u32,
}

/// The classes whose construction keeps a dedicated typed setter path; every other property,
/// child and signal of these classes goes through the general class hooks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Concrete {
    Label,
    Image,
    Button,
    Calendar,
    LinkButton,
    SearchBar,
    Revealer,
    Stack,
    StackSwitcher,
    ToggleButton,
    Box,
    Entry,
    CheckButton,
    Switch,
    ProgressBar,
    Separator,
    Expander,
    Spinner,
    RadioButton,
    LevelBar,
    Fixed,
    Overlay,
    EventBox,
    DrawingArea,
    Notebook,
    Window,
    HeaderBar,
}

/// A constructed UI object: a widget body or any other Rust object handle (the GObject role).
/// Non-widget objects are shared through one Rc; identity is that allocation.
#[derive(Clone)]
pub enum BuilderObject {
    Widget(OwnedWidget),
    Object(Rc<dyn Any>),
}

impl BuilderObject {
    pub fn new<T: 'static>(object: T) -> Self {
        Self::Object(Rc::new(object))
    }

    pub fn widget(&self) -> Option<&OwnedWidget> {
        match self {
            Self::Widget(widget) => Some(widget),
            Self::Object(_) => None,
        }
    }

    pub fn widget_ref<T: WidgetObject>(&self) -> Option<&T> {
        self.widget()?.downcast_ref::<T>()
    }

    pub fn object_ref<T: 'static>(&self) -> Option<&T> {
        match self {
            Self::Object(object) => object.downcast_ref::<T>(),
            Self::Widget(_) => None,
        }
    }

    pub fn shares_object_with(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Widget(left), Self::Widget(right)) => left.shares_object_with(right),
            (Self::Object(left), Self::Object(right)) => {
                std::ptr::addr_eq(Rc::as_ptr(left), Rc::as_ptr(right))
            }
            _ => false,
        }
    }

    pub fn downgrade(&self) -> WeakBuilderObject {
        match self {
            Self::Widget(widget) => WeakBuilderObject::Widget(widget.downgrade()),
            Self::Object(object) => WeakBuilderObject::Object(Rc::downgrade(object)),
        }
    }
}

impl From<OwnedWidget> for BuilderObject {
    fn from(widget: OwnedWidget) -> Self {
        Self::Widget(widget)
    }
}

#[derive(Clone)]
pub enum WeakBuilderObject {
    Widget(WeakOwnedWidget),
    Object(Weak<dyn Any>),
}

impl WeakBuilderObject {
    pub fn upgrade(&self) -> Option<BuilderObject> {
        match self {
            Self::Widget(widget) => widget.upgrade().map(BuilderObject::Widget),
            Self::Object(object) => object.upgrade().map(BuilderObject::Object),
        }
    }
}

/// Services GTK reaches through process defaults. Font, application and place catalogs are
/// explicit, as their classes' constructors take them; while one is unset its classes refuse.
#[derive(Clone, Default)]
pub struct BuilderEnvironment {
    pub main_context: crate::context::MainContext,
    pub menus: crate::menu::MenuEnvironment,
    pub tools: crate::tool_item::ToolEnvironment,
    pub actions: crate::action::ActionEnvironment,
    pub size_groups: crate::size_group::SizeGroupRegistry,
    pub font_map: Option<crate::font_chooser::FontMap>,
    pub app_catalog: Option<crate::app_chooser::AppCatalog>,
    pub places: Option<crate::places_sidebar::PlacesCatalog>,
    pub application: Option<crate::application::Application>,
    /// The screen icon theme for the image-missing fallback; unset uses a new default theme.
    pub icon_theme: Option<crate::icon_theme::IconTheme>,
    /// Binary resources for resource:/// pixbuf values, after the UI resource bundles.
    pub image_resources: Option<crate::image::ImageResourceNamespace>,
}

/// One child element offered to a container class: its object, the child type attribute and
/// the packing properties in XML order, which the class applies after admission.
pub struct BuilderChild<'a> {
    pub object: &'a BuilderObject,
    pub kind: Option<&'a str>,
    pub packing: &'a [(String, String)],
}

/// An element subtree handed to a custom tag hook, with translatable text already translated.
#[derive(Clone, Debug, Default)]
pub struct BuilderElement {
    pub name: String,
    pub attributes: BTreeMap<String, String>,
    pub text: String,
    pub children: Vec<BuilderElement>,
}

impl BuilderElement {
    fn from_node(document: &Xml, index: usize) -> Self {
        let node = &document.nodes[index];
        Self {
            name: node.name.clone(),
            attributes: node.attributes.clone(),
            text: node.text.clone(),
            children: node
                .children
                .iter()
                .map(|child| Self::from_node(document, *child))
                .collect(),
        }
    }

    pub fn attribute(&self, name: &str) -> Result<&str, BuilderError> {
        self.attributes
            .get(name)
            .map(String::as_str)
            .ok_or_else(|| BuilderError::Invalid(format!("{} missing {name}", self.name)))
    }

    /// Children of this element, each of which must carry the given name.
    pub fn items(&self, name: &str) -> Result<&[BuilderElement], BuilderError> {
        match self.children.iter().find(|child| child.name != name) {
            Some(other) => Err(BuilderError::Unsupported(format!(
                "{} element {}",
                self.name, other.name
            ))),
            None => Ok(&self.children),
        }
    }
}

/// Object lookup and services for class hooks. A lookup of an ID that is not built yet records
/// it, so a failing property is retried once the whole definition exists (GTK delayed props).
pub struct BuilderContext<'a> {
    lookup: &'a dyn Fn(&str) -> Option<BuilderObject>,
    environment: &'a BuilderEnvironment,
    missing: Option<String>,
    builder: Option<Builder>,
}

impl BuilderContext<'_> {
    pub fn object(&mut self, id: &str) -> Result<BuilderObject, BuilderError> {
        let id = id.trim();
        valid_name(id)?;
        match (self.lookup)(id) {
            Some(object) => Ok(object),
            None => {
                self.missing = Some(id.to_owned());
                Err(invalid("unknown object", id))
            }
        }
    }

    pub fn widget(&mut self, id: &str) -> Result<OwnedWidget, BuilderError> {
        self.object(id)?
            .widget()
            .cloned()
            .ok_or_else(|| invalid("object is not a widget", id))
    }

    pub fn environment(&self) -> &BuilderEnvironment {
        self.environment
    }

    /// GdkPixbuf text: an image file relative to the definition, loaded as
    /// gtk_builder_value_from_string_type does (None when it cannot be loaded).
    pub fn pixbuf(
        &self,
        text: &str,
    ) -> Result<Option<std::sync::Arc<crate::image::ImagePixels>>, BuilderError> {
        let builder = self
            .builder
            .as_ref()
            .ok_or_else(|| BuilderError::Construction("builder released".into()))?;
        match builder.value_from_string_type(&BuilderValueType::Pixbuf, text)? {
            BuilderValue::Pixbuf(pixels) => Ok(pixels),
            _ => Err(invalid("pixbuf", text)),
        }
    }
}

/// A signal connection request: the base name, its optional detail, the phase and the typed
/// invocation that delivers the source's emission to the handler.
pub struct BuilderSignalRequest<'a> {
    pub name: &'a str,
    pub detail: Option<&'a str>,
    pub after: bool,
    pub invoke: Rc<dyn Fn(BuilderSignalDetail)>,
}

/// Class hooks return Ok(false) or None for names they do not own, so the parent class runs.
pub type BuilderConstructor =
    dyn Fn(&mut BuilderContext<'_>, &[(String, String)]) -> Result<BuilderObject, BuilderError>;
pub type BuilderPropertySetter =
    dyn Fn(&BuilderObject, &mut BuilderContext<'_>, &str, &str) -> Result<bool, BuilderError>;
pub type BuilderPropertyGetter = dyn Fn(&BuilderObject, &str) -> Option<String>;
pub type BuilderPropertyWatch =
    dyn Fn(&BuilderObject, &str, Rc<dyn Fn()>) -> Result<Option<BuilderConnection>, BuilderError>;
pub type BuilderChildAdder = dyn Fn(
    &BuilderObject,
    &mut BuilderContext<'_>,
    &BuilderChild<'_>,
) -> Result<bool, BuilderError>;
pub type BuilderInternalChild = dyn Fn(&BuilderObject, &str) -> Option<BuilderObject>;
pub type BuilderChildConstructor =
    dyn Fn(&BuilderObject, &str) -> Result<Option<BuilderObject>, BuilderError>;
pub type BuilderCustomTag = dyn Fn(
    &BuilderObject,
    &mut BuilderContext<'_>,
    Option<&BuilderObject>,
    &BuilderElement,
) -> Result<bool, BuilderError>;
pub type BuilderSignalConnector = dyn Fn(
    &BuilderObject,
    &BuilderSignalRequest<'_>,
) -> Result<Option<BuilderConnection>, BuilderError>;

/// An application class registered by name (g_type_register analog): a parent class, an
/// optional constructor (none means abstract) and hooks that extend or override the parent's.
#[derive(Clone, Default)]
pub struct BuilderClassInfo {
    pub name: String,
    pub parent: Option<BuilderClass>,
    pub construct: Option<Rc<BuilderConstructor>>,
    pub construct_only: Vec<String>,
    pub set_property: Option<Rc<BuilderPropertySetter>>,
    pub get_property: Option<Rc<BuilderPropertyGetter>>,
    pub watch_property: Option<Rc<BuilderPropertyWatch>>,
    pub add_child: Option<Rc<BuilderChildAdder>>,
    pub internal_child: Option<Rc<BuilderInternalChild>>,
    pub construct_child: Option<Rc<BuilderChildConstructor>>,
    pub custom_tag: Option<Rc<BuilderCustomTag>>,
    /// Signal names with whether an after phase exists.
    pub signals: Vec<(String, bool)>,
    pub connect_signal: Option<Rc<BuilderSignalConnector>>,
    pub is_instance: Option<Rc<dyn Fn(&BuilderObject) -> bool>>,
}

/// A class known to a builder: a built-in toolkit class or a registered application class.
#[derive(Clone)]
pub struct BuilderClass(ClassSource);

#[derive(Clone)]
enum ClassSource {
    Builtin(&'static BuiltinClass),
    Registered(Rc<BuilderClassInfo>),
}

impl std::fmt::Debug for BuilderClass {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "BuilderClass({})", self.name())
    }
}

impl PartialEq for BuilderClass {
    fn eq(&self, other: &Self) -> bool {
        self.name() == other.name()
    }
}

impl BuilderClass {
    pub fn name(&self) -> &str {
        match &self.0 {
            ClassSource::Builtin(class) => class.name,
            ClassSource::Registered(info) => &info.name,
        }
    }

    pub fn parent(&self) -> Option<BuilderClass> {
        match &self.0 {
            ClassSource::Builtin(class) => class.parent.and_then(BuilderClass::builtin),
            ClassSource::Registered(info) => info.parent.clone(),
        }
    }

    /// Built-in toolkit class by exact GTK name.
    pub fn builtin(name: &str) -> Option<BuilderClass> {
        crate::builder_classes::builtin_class(name).map(|class| Self(ClassSource::Builtin(class)))
    }

    /// This class followed by its ancestors, ending at GObject.
    pub fn ancestry(&self) -> Vec<BuilderClass> {
        let mut chain = vec![self.clone()];
        while let Some(parent) = chain.last().and_then(BuilderClass::parent) {
            if chain.len() > MAX_CLASS_DEPTH {
                break;
            }
            chain.push(parent);
        }
        chain
    }

    pub fn is_a(&self, ancestor: &BuilderClass) -> bool {
        self.ancestry().iter().any(|class| class == ancestor)
    }

    pub fn is_abstract(&self) -> bool {
        match &self.0 {
            ClassSource::Builtin(class) => {
                class.construct.is_none()
                    && class.construct_with_tags.is_none()
                    && class.concrete.is_none()
            }
            ClassSource::Registered(info) => info.construct.is_none(),
        }
    }

    /// The type-func symbol GTK derives from the class name (gtk_builder type_name_mangle).
    pub fn type_func_name(&self) -> String {
        type_name_mangle(self.name())
    }

    /// Whether the object is an instance of this exact class or a subclass body.
    pub fn is_instance(&self, object: &BuilderObject) -> bool {
        match &self.0 {
            ClassSource::Builtin(class) => match class.is_instance {
                Some(test) => test(object),
                None => self
                    .parent()
                    .is_some_and(|parent| parent.is_instance(object)),
            },
            ClassSource::Registered(info) => match &info.is_instance {
                Some(test) => test(object),
                None => info
                    .parent
                    .as_ref()
                    .is_some_and(|parent| parent.is_instance(object)),
            },
        }
    }

    fn concrete(&self) -> Option<Concrete> {
        match &self.0 {
            ClassSource::Builtin(class) => class.concrete,
            ClassSource::Registered(_) => None,
        }
    }

    fn construct_only(&self) -> Vec<String> {
        let mut names = Vec::new();
        for class in self.ancestry() {
            match &class.0 {
                ClassSource::Builtin(builtin) => {
                    names.extend(builtin.construct_only.iter().map(|name| (*name).to_owned()))
                }
                ClassSource::Registered(info) => names.extend(info.construct_only.iter().cloned()),
            }
        }
        names
    }

    fn construct(
        &self,
        context: &mut BuilderContext<'_>,
        properties: &[(String, String)],
        tags: &[BuilderElement],
    ) -> Result<BuilderObject, BuilderError> {
        let abstract_class = || BuilderError::Invalid(format!("abstract class {}", self.name()));
        match &self.0 {
            ClassSource::Builtin(class) => match class.construct_with_tags {
                Some(construct) => construct(context, properties, tags),
                None => class.construct.ok_or_else(abstract_class)?(context, properties),
            },
            ClassSource::Registered(info) => {
                info.construct.as_ref().ok_or_else(abstract_class)?(context, properties)
            }
        }
    }

    fn set_property(
        &self,
        object: &BuilderObject,
        context: &mut BuilderContext<'_>,
        name: &str,
        value: &str,
    ) -> Result<bool, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .set_property
                .map_or(Ok(false), |hook| hook(object, context, name, value)),
            ClassSource::Registered(info) => info
                .set_property
                .as_ref()
                .map_or(Ok(false), |hook| hook(object, context, name, value)),
        }
    }

    fn get_property(&self, object: &BuilderObject, name: &str) -> Option<String> {
        match &self.0 {
            ClassSource::Builtin(class) => class.get_property.and_then(|hook| hook(object, name)),
            ClassSource::Registered(info) => info
                .get_property
                .as_ref()
                .and_then(|hook| hook(object, name)),
        }
    }

    fn watch_property(
        &self,
        object: &BuilderObject,
        name: &str,
        callback: Rc<dyn Fn()>,
    ) -> Result<Option<BuilderConnection>, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .watch_property
                .map_or(Ok(None), |hook| hook(object, name, callback)),
            ClassSource::Registered(info) => info
                .watch_property
                .as_ref()
                .map_or(Ok(None), |hook| hook(object, name, callback)),
        }
    }

    fn add_child(
        &self,
        object: &BuilderObject,
        context: &mut BuilderContext<'_>,
        child: &BuilderChild<'_>,
    ) -> Result<bool, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .add_child
                .map_or(Ok(false), |hook| hook(object, context, child)),
            ClassSource::Registered(info) => info
                .add_child
                .as_ref()
                .map_or(Ok(false), |hook| hook(object, context, child)),
        }
    }

    fn internal_child(&self, object: &BuilderObject, name: &str) -> Option<BuilderObject> {
        match &self.0 {
            ClassSource::Builtin(class) => class.internal_child.and_then(|hook| hook(object, name)),
            ClassSource::Registered(info) => info
                .internal_child
                .as_ref()
                .and_then(|hook| hook(object, name)),
        }
    }

    fn construct_child(
        &self,
        object: &BuilderObject,
        name: &str,
    ) -> Result<Option<BuilderObject>, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .construct_child
                .map_or(Ok(None), |hook| hook(object, name)),
            ClassSource::Registered(info) => info
                .construct_child
                .as_ref()
                .map_or(Ok(None), |hook| hook(object, name)),
        }
    }

    fn custom_tag(
        &self,
        object: &BuilderObject,
        context: &mut BuilderContext<'_>,
        child: Option<&BuilderObject>,
        element: &BuilderElement,
    ) -> Result<bool, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .custom_tag
                .map_or(Ok(false), |hook| hook(object, context, child, element)),
            ClassSource::Registered(info) => info
                .custom_tag
                .as_ref()
                .map_or(Ok(false), |hook| hook(object, context, child, element)),
        }
    }

    /// Some(after phase available) when this class itself declares the signal.
    fn declares_signal(&self, name: &str) -> Option<bool> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .signals
                .iter()
                .find(|(signal, _)| *signal == name)
                .map(|(_, after)| *after),
            ClassSource::Registered(info) => info
                .signals
                .iter()
                .find(|(signal, _)| signal == name)
                .map(|(_, after)| *after),
        }
    }

    fn connect_signal(
        &self,
        object: &BuilderObject,
        request: &BuilderSignalRequest<'_>,
    ) -> Result<Option<BuilderConnection>, BuilderError> {
        match &self.0 {
            ClassSource::Builtin(class) => class
                .connect_signal
                .map_or(Ok(None), |hook| hook(object, request)),
            ClassSource::Registered(info) => info
                .connect_signal
                .as_ref()
                .map_or(Ok(None), |hook| hook(object, request)),
        }
    }

    /// The most derived built-in class whose instance test accepts the object.
    pub fn of_object(object: &BuilderObject) -> Option<BuilderClass> {
        crate::builder_classes::BUILTIN_CLASSES
            .iter()
            .filter(|class| class.is_instance.is_some_and(|test| test(object)))
            .map(|class| BuilderClass(ClassSource::Builtin(class)))
            .max_by_key(|class| class.ancestry().len())
    }
}

/// Deepest class chain followed; registered parents cannot form longer chains.
const MAX_CLASS_DEPTH: usize = 128;

/// GTK type_name_mangle: GtkUIManager becomes gtk_ui_manager_get_type.
fn type_name_mangle(name: &str) -> String {
    let bytes = name.as_bytes();
    let upper =
        |index: usize| bytes[index].is_ascii_uppercase() || !bytes[index].is_ascii_alphabetic();
    let mut symbol = String::with_capacity(name.len() + TYPE_FUNC_SUFFIX.len());
    for (index, byte) in bytes.iter().enumerate() {
        let boundary = (upper(index) && index > 0 && !upper(index - 1))
            || (index > 2 && upper(index) && upper(index - 1) && upper(index - 2));
        if boundary {
            symbol.push('_');
        }
        symbol.push(byte.to_ascii_lowercase() as char);
    }
    symbol.push_str(TYPE_FUNC_SUFFIX);
    symbol
}

const TYPE_FUNC_SUFFIX: &str = "_get_type";

/// Explicit file-operation stage retained in I/O diagnostics.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BuilderFileOperation {
    Open,
    Metadata,
    Read,
}

/// Parse, semantic or construction failure; XML offsets refer to the normalized UTF-8 input.
/// Failed additions leave the published registry unchanged.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BuilderError {
    Xml {
        offset: usize,
        reason: &'static str,
    },
    /// The XML parser or UI file reader exceeded an input bound.
    Limit(&'static str),
    Unsupported(String),
    Invalid(String),
    /// Object ID is already published or duplicated in the new definition.
    DuplicateId(String),
    /// Named callback has not been registered.
    MissingCallback(String),
    /// G_RESOURCE_ERROR_NOT_FOUND: no explicit or registered resource bundle holds the path.
    ResourceNotFound(String),
    Construction(String),
    FileIo {
        path: PathBuf,
        operation: BuilderFileOperation,
        kind: io::ErrorKind,
        raw_os_error: Option<i32>,
        message: String,
    },
}

impl std::fmt::Display for BuilderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "UI builder: {self:?}")
    }
}

impl std::error::Error for BuilderError {}

impl From<crate::xml::XmlError> for BuilderError {
    fn from(error: crate::xml::XmlError) -> Self {
        match error {
            crate::xml::XmlError::Xml { offset, reason } => Self::Xml { offset, reason },
            crate::xml::XmlError::Limit(limit) => Self::Limit(limit),
        }
    }
}

/// Typed payload delivered to connected callbacks; notify-style hooks describe committed local
/// changes without a GParamSpec/GObject ABI. Run-last Entry requests are observed, not handled.
#[derive(Clone, Debug)]
pub enum BuilderSignalDetail {
    WidgetNoShowAllChanged(PropertyChange<bool>),
    WidgetFocusOnClickChanged(PropertyChange<bool>),
    WidgetCanDefaultChanged(PropertyChange<bool>),
    WidgetReceivesDefaultChanged(PropertyChange<bool>),
    LabelChanged(LabelChange),
    Clicked,
    ButtonAlignmentChanged(ButtonAlignmentChange),
    ButtonUseUnderlineChanged(PropertyChange<bool>),
    ButtonReliefChanged(ButtonReliefChange),
    Toggled(PropertyChange<bool>),
    EntryActivated(EntryActivation),
    EntryChanged(EditableSnapshot),
    EntryMaxLengthChanged(EditableChange),
    EntryDisplayChanged(EntryDisplayChange),
    EntryTruncateMultilineChanged(PropertyChange<bool>),
    EntryOverwriteModeChanged(PropertyChange<bool>),
    EntryActivatesDefaultChanged(PropertyChange<bool>),
    EntryVisibilityChanged(PropertyChange<bool>),
    EntryInvisibleCharacterChanged(EntryInvisibleCharacterChange),
    EntryToggleOverwrite(EntryOverwriteRequest),
    EntryDeleteFromCursor(EntryDeleteRequest),
    EntryMoveCursor(EntryMoveRequest),
    EntryProgressChanged(EntryProgressChange),
    EntryInputPolicyChanged(EntryInputPolicyChange),
    SwitchActivated(SwitchSnapshot),
    SwitchChanged(SwitchChange),
    ProgressProperty(ProgressBarPropertyNotification),
    SeparatorChanged(SeparatorChange),
    ExpanderChanged(ExpanderChange),
    SpinnerChanged(SpinnerChangeKind),
    SpinnerActive(bool),
    RadioGroupChanged(RadioGroupChange),
    LevelBarChanged(LevelBarChange),
    LevelBarOffsetChanged(LevelBarOffsetChange),
    EventBoxChanged(EventBoxChange),
    NotebookChanged(NotebookChange),
    HeaderBarChanged(HeaderBarChange),
    WindowChanged(WindowChange),
    LinkButtonProperty(LinkButtonPropertyNotification),
    SearchBarPropertyNotified(SearchBarPropertyNotification),
    RevealerPropertyNotified(RevealerPropertyNotification),
    StackPropertyNotified(StackPropertyNotification),
    StackSwitcherPropertyNotified(StackSwitcherPropertyNotification),
    CalendarChanged(CalendarChange),
    CalendarProperty(CalendarPropertyNotification),
    CalendarEvent(CalendarEvent),
    /// Instance notify for the named property (GObject notify through the widget record).
    Notify(String),
    /// A general class signal; the payload carries its main argument when it has one.
    Emitted(BuilderSignalArgument),
}

/// Main argument of a general class signal emission.
#[derive(Clone, Debug, PartialEq)]
pub enum BuilderSignalArgument {
    None,
    Boolean(bool),
    Integer(i64),
    Double(f64),
    Text(String),
}

/// Event from an explicitly connected Rust signal. It retains the source for the
/// callback's duration; the installed closure itself keeps only a weak source.
pub struct BuilderSignalEvent {
    pub object_id: Option<String>,
    pub signal: String,
    pub object: BuilderObject,
    pub detail: BuilderSignalDetail,
    /// The live object named by the signal object attribute, the handler's user data.
    pub user_object: Option<BuilderObject>,
    /// The swapped flag: C handlers receive user_object first and the source last.
    pub swapped: bool,
}

/// Owned typed callback symbol; no process symbol lookup or C calling convention.
pub type BuilderCallback = Rc<dyn Fn(&BuilderSignalEvent)>;

/// Pending hook offered to an application resolver outside builder borrows; signal includes any
/// literal detail and handler is the explicit UI callback name.
pub struct BuilderSignalDescription<'a> {
    pub object: &'a BuilderObject,
    pub object_id: Option<&'a str>,
    pub signal: &'a str,
    pub handler: &'a str,
    /// Resolved object attribute; a missing ID resolves to None, as GTK warns and continues.
    pub connect_object: Option<&'a BuilderObject>,
    pub after: bool,
    pub swapped: bool,
}

/// A durable Rust signal connection holding only weak access to its source.
pub struct BuilderConnection(Box<dyn Fn() -> bool>);

impl BuilderConnection {
    /// Wraps a class-specific disconnect operation; it returns false once nothing was removed.
    pub fn new(disconnect: impl Fn() -> bool + 'static) -> Self {
        Self(Box::new(disconnect))
    }

    /// Disconnect while the source still exists; repeated/missing removal is false.
    pub fn disconnect(&self) -> bool {
        (self.0)()
    }
}

#[derive(Clone, Copy)]
enum SignalKind {
    WidgetNoShowAll,
    WidgetFocusOnClick,
    WidgetCanDefault,
    WidgetReceivesDefault,
    Label(&'static str),
    ButtonClicked,
    ToggleClicked,
    ToggleToggled,
    CheckClicked,
    CheckToggled,
    ButtonAlignment(ButtonAlignmentAxis),
    ButtonUseUnderline,
    ButtonRelief,
    CalendarProperty(&'static str),
    CalendarEvent(CalendarEventKind),
    LinkClicked,
    LinkNotify(LinkButtonProperty),
    SearchBarNotify(SearchBarProperty),
    RevealerNotify(RevealerProperty),
    StackNotify(StackProperty),
    StackSwitcherNotify(StackSwitcherProperty),
    EntryActivate,
    EntryChanged,
    EntryMaxLength,
    EntryDisplay(EntryDisplayChangeKind),
    EntryTruncateMultiline,
    EntryOverwriteMode,
    EntryActivatesDefault,
    EntryVisibility,
    EntryInvisibleCharacter(EntryInvisibleCharacterChangeKind),
    EntryToggleOverwrite,
    EntryDeleteFromCursor,
    EntryMoveCursor,
    EntryProgress(EntryProgressProperty),
    EntryInputPolicy(EntryInputPolicyChangeKind),
    SwitchActivate,
    SwitchActive,
    SwitchState,
    Progress(ProgressBarProperty),
    SeparatorOrientation,
    Expander(ExpanderChangeKind),
    SpinnerActive,
    RadioClicked,
    RadioToggled,
    RadioGroup,
    LevelBarNotify(&'static str),
    LevelBarOffset,
    EventBox(EventBoxChangeKind),
    Notebook(NotebookHook),
    HeaderBar(&'static str),
    WindowProperty(&'static str),
}

impl SignalKind {
    /// Kinds whose source exposes GTK's after-handler phase.
    fn has_after_phase(self) -> bool {
        matches!(
            self,
            Self::ButtonClicked
                | Self::LinkClicked
                | Self::ToggleClicked
                | Self::CheckClicked
                | Self::RadioClicked
                | Self::EntryActivate
                | Self::ToggleToggled
                | Self::CheckToggled
                | Self::RadioToggled
        )
    }
}

#[derive(Clone, Copy)]
enum NotebookHook {
    Added,
    Removed,
    Reordered,
    SwitchPage,
    Property(&'static str),
}

/// Typed concrete hook, instance notify, or a class hook found along the class chain.
#[derive(Clone)]
enum SignalRoute {
    Typed(SignalKind),
    Notify(Option<String>),
    Class(BuilderClass),
}

struct SignalPlan {
    object: BuilderObject,
    object_id: Option<String>,
    signal: String,
    handler: String,
    route: SignalRoute,
    after: bool,
    swapped: bool,
    connect_object: Option<String>,
}

enum OverlayPacking {
    PassThrough(bool),
    Index(i32),
}

enum NotebookPacking {
    Position(i32),
    Expand(bool),
    Fill(bool),
    TabLabel(String),
}

enum HeaderBarPacking {
    Position(i32),
    Pack(HeaderBarPack),
}

/// Setter results from concrete classes: unit, a changed flag or a Result.
pub(crate) trait Applied {
    fn applied(self) -> Result<(), BuilderError>;
}

impl Applied for () {
    fn applied(self) -> Result<(), BuilderError> {
        Ok(())
    }
}

impl Applied for bool {
    fn applied(self) -> Result<(), BuilderError> {
        Ok(())
    }
}

impl<T, E: std::fmt::Display> Applied for Result<T, E> {
    fn applied(self) -> Result<(), BuilderError> {
        self.map(drop).map_err(construction)
    }
}

/// Signal connection results from concrete classes: a handler or a Result holding one.
trait Connected {
    fn handler(self) -> Result<HandlerId, BuilderError>;
}

impl Connected for HandlerId {
    fn handler(self) -> Result<HandlerId, BuilderError> {
        Ok(self)
    }
}

impl<E: std::fmt::Display> Connected for Result<HandlerId, E> {
    fn handler(self) -> Result<HandlerId, BuilderError> {
        self.map_err(construction)
    }
}

/// Clicked is run-first: after handlers follow the ordinary ones of the same emission.
fn clicked_hook(
    button: &Button,
    after: bool,
    hook: impl Fn() + 'static,
) -> Result<HandlerId, crate::widget::WidgetError> {
    if after {
        button.connect_clicked_after(move |_| hook())
    } else {
        button.connect_clicked(move |_| hook())
    }
}

/// Connect through the concrete class body of an admitted source; disconnection upgrades the
/// weak source and finds the same body again.
fn typed<W: WidgetObject, C: Connected>(
    object: &OwnedWidget,
    connect: impl FnOnce(&W) -> C,
    disconnect: impl Fn(&W, HandlerId) -> bool + 'static,
) -> Result<BuilderConnection, BuilderError> {
    let handler = connect(object.downcast_ref::<W>().expect("admitted signal class")).handler()?;
    let source = object.downgrade();
    let release = move || {
        source.upgrade().is_some_and(|object| {
            object
                .downcast_ref::<W>()
                .is_some_and(|body| disconnect(body, handler))
        })
    };
    Ok(released_on_destroy(&object.widget_state(), release))
}

/// Base widget policies keep weak WidgetState access even when the class body expires.
fn on_widget<C: Connected>(
    object: &OwnedWidget,
    connect: impl FnOnce(&WidgetState) -> C,
    disconnect: impl Fn(&WidgetState, HandlerId) -> bool + 'static,
) -> Result<BuilderConnection, BuilderError> {
    let widget = object.widget_state();
    let handler = connect(&widget).handler()?;
    let weak = widget.downgrade();
    let release = move || {
        weak.upgrade()
            .is_some_and(|widget| disconnect(&widget, handler))
    };
    Ok(released_on_destroy(&widget, release))
}

/// GTK disposes the handlers of a destroyed source: destruction removes the hook from its class
/// registry, so a later disconnect finds nothing. Explicit disconnection also drops the watcher.
fn released_on_destroy(
    widget: &WidgetState,
    release: impl Fn() -> bool + 'static,
) -> BuilderConnection {
    let release = Rc::new(release);
    let on_destroy = Rc::clone(&release);
    let watcher = widget.connect_retained_changed(move |change| {
        if matches!(change, WidgetChange::Destroyed) {
            on_destroy();
        }
    });
    let weak = widget.downgrade();
    BuilderConnection(Box::new(move || {
        let removed = release();
        if let Some(widget) = weak.upgrade() {
            widget.disconnect_changed(watcher);
        }
        removed
    }))
}

struct State {
    names: BTreeMap<String, BuilderObject>,
    objects: Vec<BuilderObject>,
    classes: BTreeMap<String, BuilderClass>,
    signals: Vec<SignalPlan>,
    callbacks: BTreeMap<String, BuilderCallback>,
}

struct Inner {
    services: BuilderServices,
    state: RefCell<State>,
    calendar: Option<BuilderCalendarContext>,
}

/// Shared local builder owning all admitted objects; callbacks run outside storage borrows.
/// New additions do not alter exposed objects.
#[derive(Clone)]
pub struct Builder {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakBuilder {
    inner: Weak<Inner>,
}

impl WeakBuilder {
    pub fn upgrade(&self) -> Option<Builder> {
        self.inner.upgrade().map(|inner| Builder { inner })
    }
}

impl Default for Builder {
    fn default() -> Self {
        Self::new()
    }
}

impl Builder {
    /// Empty builder with no import-time I/O, dynamic class loading or callbacks.
    pub fn new() -> Self {
        Self::with_context(None)
    }

    pub fn new_with_calendar_context(context: BuilderCalendarContext) -> Self {
        Self::with_context(Some(context))
    }

    fn with_context(calendar: Option<BuilderCalendarContext>) -> Self {
        let state = State {
            names: BTreeMap::new(),
            objects: Vec::new(),
            classes: BTreeMap::new(),
            signals: Vec::new(),
            callbacks: BTreeMap::new(),
        };
        let services = BuilderServices::default();
        Self {
            inner: Rc::new(Inner {
                services,
                state: RefCell::new(state),
                calendar,
            }),
        }
    }

    /// Construct and atomically publish one supported UI definition.
    pub fn from_string(xml: &str) -> Result<Self, BuilderError> {
        let builder = Self::new();
        builder.add_from_string(xml)?;
        Ok(builder)
    }

    pub fn from_string_with_calendar_context(
        xml: &str,
        context: BuilderCalendarContext,
    ) -> Result<Self, BuilderError> {
        let builder = Self::new_with_calendar_context(context);
        builder.add_from_string(xml)?;
        Ok(builder)
    }

    /// Reads a caller-selected regular UTF-8 file synchronously and builds its UI.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, BuilderError> {
        let builder = Self::new();
        builder.add_from_file(path)?;
        Ok(builder)
    }

    /// GTK aborts on a definition error; the Rust constructor returns that error instead.
    pub fn new_from_file(path: impl AsRef<Path>) -> Result<Self, BuilderError> {
        Self::from_file(path)
    }

    pub fn new_from_string(xml: &str) -> Result<Self, BuilderError> {
        Self::from_string(xml)
    }

    pub fn new_from_resource(
        path: &str,
        resources: BuilderResources,
    ) -> Result<Self, BuilderError> {
        Self::from_resource(path, resources)
    }

    /// Resolves a UI class name through the installed get_type_from_name override, else the
    /// registered application classes, else the built-in toolkit classes.
    pub fn get_type_from_name(&self, name: &str) -> Option<BuilderClass> {
        if let Some(resolver) = self.type_resolver() {
            return resolver(name);
        }
        self.registered_class(name)
            .or_else(|| BuilderClass::builtin(name))
    }

    /// The default get_type_from_name: exact GTK class names of the built-in toolkit classes.
    pub fn default_type_from_name(name: &str) -> Option<BuilderClass> {
        BuilderClass::builtin(name)
    }

    /// Registers an application class by a new name; its parent must already resolve.
    pub fn register_class(&self, info: BuilderClassInfo) -> Result<BuilderClass, BuilderError> {
        valid_name(&info.name)?;
        if self.get_type_from_name(&info.name).is_some() {
            return Err(BuilderError::DuplicateId(info.name));
        }
        let class = BuilderClass(ClassSource::Registered(Rc::new(info)));
        if class.ancestry().len() > MAX_CLASS_DEPTH {
            return Err(BuilderError::Limit("class chain depth"));
        }
        self.inner
            .services
            .classes
            .borrow_mut()
            .insert(class.name().to_owned(), class.clone());
        Ok(class)
    }

    fn registered_class(&self, name: &str) -> Option<BuilderClass> {
        self.inner.services.classes.borrow().get(name).cloned()
    }

    /// Resolves the type-func attribute: the mangled get_type symbol of a known class name.
    fn type_from_function(&self, function: &str) -> Option<BuilderClass> {
        let registered: Vec<BuilderClass> = self
            .inner
            .services
            .classes
            .borrow()
            .values()
            .cloned()
            .collect();
        registered
            .into_iter()
            .chain(
                crate::builder_classes::BUILTIN_CLASSES
                    .iter()
                    .map(|class| BuilderClass(ClassSource::Builtin(class))),
            )
            .find(|class| class.type_func_name() == function)
    }

    /// Installs or removes the get_type_from_name override, the GtkBuilder class hook.
    pub fn set_type_from_name_func(&self, resolver: Option<Rc<BuilderTypeResolver>>) {
        let retired = self.inner.services.type_resolver.replace(resolver);
        drop(retired);
    }

    fn type_resolver(&self) -> Option<Rc<BuilderTypeResolver>> {
        self.inner.services.type_resolver.borrow().clone()
    }

    pub fn set_environment(&self, environment: BuilderEnvironment) {
        let retired = self.inner.services.environment.replace(environment);
        drop(retired);
    }

    pub fn environment(&self) -> BuilderEnvironment {
        self.inner.services.environment.borrow().clone()
    }

    pub fn downgrade(&self) -> WeakBuilder {
        WeakBuilder {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn get_object(&self, name: &str) -> Option<BuilderObject> {
        self.inner.state.borrow().names.get(name).cloned()
    }

    /// The named object when it is a widget.
    pub fn get_widget(&self, name: &str) -> Option<OwnedWidget> {
        self.get_object(name)
            .and_then(|object| object.widget().cloned())
    }

    pub fn get_objects(&self) -> Vec<BuilderObject> {
        self.inner.state.borrow().objects.clone()
    }

    /// Add a caller-owned object under a new ID without assigning native metadata.
    pub fn expose_object(
        &self,
        name: &str,
        object: impl Into<BuilderObject>,
    ) -> Result<(), BuilderError> {
        valid_name(name)?;
        let object = object.into();
        let mut state = self.inner.state.borrow_mut();
        if state.names.contains_key(name) {
            return Err(BuilderError::DuplicateId(name.to_owned()));
        }
        state.objects.push(object.clone());
        state.names.insert(name.to_owned(), object);
        Ok(())
    }

    /// The class an object was built as, else its most derived built-in class.
    fn class_of(&self, id: Option<&str>, object: &BuilderObject) -> Option<BuilderClass> {
        id.and_then(|id| self.inner.state.borrow().classes.get(id).cloned())
            .or_else(|| BuilderClass::of_object(object))
    }

    /// Register/replace one owning Rust callback; the replaced hook drops outside the builder
    /// borrow and existing connections retain their admitted hook.
    pub fn add_callback_symbol(
        &self,
        name: &str,
        callback: BuilderCallback,
    ) -> Result<(), BuilderError> {
        valid_name(name)?;
        let retired = self
            .inner
            .state
            .borrow_mut()
            .callbacks
            .insert(name.to_owned(), callback);
        drop(retired);
        Ok(())
    }

    /// Registers an ordered callback batch (last duplicate wins); an invalid name rejects the
    /// whole batch before mutation.
    pub fn add_callback_symbols(
        &self,
        callbacks: &[(&str, BuilderCallback)],
    ) -> Result<(), BuilderError> {
        for (name, _) in callbacks {
            valid_name(name)?;
        }
        let mut retired = Vec::new();
        {
            let mut state = self.inner.state.borrow_mut();
            for (name, callback) in callbacks {
                retired.extend(state.callbacks.insert((*name).to_owned(), callback.clone()));
            }
        }
        drop(retired);
        Ok(())
    }

    pub fn lookup_callback_symbol(&self, name: &str) -> Option<BuilderCallback> {
        self.inner.state.borrow().callbacks.get(name).cloned()
    }

    /// Stages every object, menu, child, custom tag, delayed property and binding before atomic
    /// publication; unknown classes, properties, child types, packing and signals reject.
    pub fn add_from_string(&self, xml: &str) -> Result<(), BuilderError> {
        self.set_source_filename(None);
        self.add_definition(xml, None)
    }

    // GTK records the current input file; string and resource input use the current directory.
    fn set_source_filename(&self, path: Option<&Path>) {
        self.inner
            .services
            .filename
            .replace(path.map(Path::to_path_buf));
    }

    /// Reads one chosen regular file of at most MAX_BUILDER_BYTES; read, UTF-8, semantic and
    /// construction failures leave publication unchanged. Files are not watched or cached.
    pub fn add_from_file(&self, path: impl AsRef<Path>) -> Result<(), BuilderError> {
        let definition = read_definition(path.as_ref())?;
        self.set_source_filename(Some(path.as_ref()));
        self.add_definition(&definition, None)
    }

    /// Builds requested object and menu subtrees without ancestors, missing IDs adding nothing; as
    /// in GTK, objects that requested ones reference (models, adjustments) must be requested too.
    pub fn add_objects_from_string(
        &self,
        xml: &str,
        requested: &[&str],
    ) -> Result<(), BuilderError> {
        self.set_source_filename(None);
        self.add_selected_definition(xml, requested)
    }

    fn add_selected_definition(&self, xml: &str, requested: &[&str]) -> Result<(), BuilderError> {
        if requested.is_empty() {
            return Err(BuilderError::Invalid("empty requested object list".into()));
        }
        let mut names = BTreeSet::new();
        for name in requested {
            valid_name(name)?;
            names.insert((*name).to_owned());
        }
        self.add_definition(xml, Some(&names))
    }

    pub fn add_objects_from_file(
        &self,
        path: impl AsRef<Path>,
        requested: &[&str],
    ) -> Result<(), BuilderError> {
        if requested.is_empty() {
            return Err(BuilderError::Invalid("empty requested object list".into()));
        }
        let definition = read_definition(path.as_ref())?;
        self.set_source_filename(Some(path.as_ref()));
        self.add_selected_definition(&definition, requested)
    }

    /// g_object_new: constructs a class, applying string properties as a definition does;
    /// unknown or repeated names (underscores canonicalized) refuse.
    pub fn new_object(
        &self,
        class: &BuilderClass,
        properties: &[(&str, &str)],
    ) -> Result<BuilderObject, BuilderError> {
        let mut canonical: Vec<(String, String)> = Vec::with_capacity(properties.len());
        for (name, value) in properties {
            valid_name(name)?;
            let name = name.replace('_', "-");
            if canonical.iter().any(|(existing, _)| *existing == name) {
                return Err(BuilderError::Invalid(format!("duplicate property {name}")));
            }
            canonical.push((name, (*value).to_owned()));
        }
        let mut stage = self.stage();
        let object = stage.instantiate(class, None, &canonical, &[])?;
        stage.finish()?;
        Ok(object)
    }

    /// gtk_widget_new: properties apply in order and a repeated name keeps its last value; the
    /// first property the class refuses ends the list (GObject warns), the widget is still made.
    pub fn new_widget(
        &self,
        class: &BuilderClass,
        properties: &[(&str, &str)],
    ) -> Result<OwnedWidget, BuilderError> {
        let mut accepted: Vec<(String, String)> = Vec::new();
        for (name, value) in properties {
            if valid_name(name).is_err() {
                break;
            }
            let name = name.replace('_', "-");
            let mut trial = accepted.clone();
            match trial.iter_mut().find(|(existing, _)| *existing == name) {
                Some(entry) => entry.1 = (*value).to_owned(),
                None => trial.push((name, (*value).to_owned())),
            }
            let pairs: Vec<(&str, &str)> = trial
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str()))
                .collect();
            if self.new_object(class, &pairs).is_err() {
                break;
            }
            accepted = trial;
        }
        let pairs: Vec<(&str, &str)> = accepted
            .iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect();
        self.new_object(class, &pairs)?
            .widget()
            .cloned()
            .ok_or_else(|| invalid("not a widget class", class.name()))
    }

    fn stage(&self) -> Stage {
        let state = self.inner.state.borrow();
        Stage {
            names: BTreeMap::new(),
            classes: BTreeMap::new(),
            objects: Vec::new(),
            signals: Vec::new(),
            published: state.names.clone(),
            published_classes: state.classes.clone(),
            radio_groups: Vec::new(),
            level_offsets: Vec::new(),
            stack_switchers: Vec::new(),
            button_images: Vec::new(),
            delayed: Vec::new(),
            tags: Vec::new(),
            bindings: Vec::new(),
            calendar: self.inner.calendar,
            builder: self.downgrade(),
            environment: BuilderEnvironment {
                application: self.get_application(),
                ..self.environment()
            },
            ancestors: Vec::new(),
            closed: Vec::new(),
        }
    }

    fn add_definition(
        &self,
        xml: &str,
        requested: Option<&BTreeSet<String>>,
    ) -> Result<(), BuilderError> {
        let mut document = Xml::parse(xml)?;
        self.translate_definition(&mut document)?;
        let root = &document.nodes[document.root];
        if root.name != "interface" {
            return Err(BuilderError::Invalid("root must be interface".into()));
        }
        attributes(root, &["domain"])?;
        whitespace(root)?;
        let mut staged = self.stage();
        if requested.is_some() {
            validate_object_headers(&document, self)?;
        }
        for child in &root.children {
            let node = &document.nodes[*child];
            match (node.name.as_str(), requested) {
                ("requires", _) => requirement(node)?,
                ("object" | "menu", Some(names)) => staged.select(&document, *child, names)?,
                ("object", None) => drop(staged.construct(&document, *child)?),
                ("menu", None) => staged.construct_menu(&document, *child)?,
                (name, _) => {
                    return Err(BuilderError::Unsupported(format!(
                        "interface element {name}"
                    )));
                }
            }
        }
        self.publish_stage(staged)
    }

    /// Resolves deferred work and publishes; as in GTK a staged ID replaces a published one and
    /// the builder application gets no windows.
    fn publish_stage(&self, mut staged: Stage) -> Result<(), BuilderError> {
        staged.finish()?;
        let mut state = self.inner.state.borrow_mut();
        let replaced: Vec<BuilderObject> = staged
            .names
            .keys()
            .filter_map(|name| state.names.get(name).cloned())
            .collect();
        state
            .objects
            .retain(|object| !replaced.iter().any(|old| old.shares_object_with(object)));
        state.names.append(&mut staged.names);
        state.classes.append(&mut staged.classes);
        state.objects.append(&mut staged.objects);
        // GTK prepends each object's signals (in document order) when the object element
        // closes, so later objects and later definitions connect first.
        let mut signals =
            signal_groups_in_close_order(std::mem::take(&mut staged.signals), &staged.closed);
        signals.append(&mut state.signals);
        state.signals = signals;
        drop(state);
        drop(replaced);
        Ok(())
    }

    /// Connects pending descriptors in order and clears them; unregistered handlers (GTK warns)
    /// and destroyed sources are skipped. A missing object ID connects without user data.
    pub fn connect_signals(&self) -> Result<Vec<BuilderConnection>, BuilderError> {
        let (plans, hooks) = {
            let mut state = self.inner.state.borrow_mut();
            let pending = std::mem::take(&mut state.signals);
            let mut plans = Vec::with_capacity(pending.len());
            let mut hooks = Vec::with_capacity(pending.len());
            for plan in pending {
                let callback = state.callbacks.get(&plan.handler).cloned();
                if let (Some(callback), false) = (callback, destroyed(&plan.object)) {
                    plans.push(plan);
                    hooks.push(callback);
                }
            }
            (plans, hooks)
        };
        self.connect_plans(plans, hooks)
    }

    /// Takes the pending descriptors and asks application code for each live source's hook
    /// outside builder borrows, then installs them. A resolver error restores the descriptors.
    pub fn connect_signals_full(
        &self,
        mut resolver: impl FnMut(&BuilderSignalDescription<'_>) -> Result<BuilderCallback, BuilderError>,
    ) -> Result<Vec<BuilderConnection>, BuilderError> {
        let pending = std::mem::take(&mut self.inner.state.borrow_mut().signals);
        let (live, destroyed): (Vec<_>, Vec<_>) = pending
            .into_iter()
            .partition(|plan| !destroyed(&plan.object));
        drop(destroyed);
        let mut hooks = Vec::with_capacity(live.len());
        for plan in &live {
            let connect_object = self.connect_object(plan);
            let hook = resolver(&BuilderSignalDescription {
                object: &plan.object,
                object_id: plan.object_id.as_deref(),
                signal: &plan.signal,
                handler: &plan.handler,
                connect_object: connect_object.as_ref(),
                after: plan.after,
                swapped: plan.swapped,
            });
            match hook {
                Ok(hook) => hooks.push(hook),
                Err(error) => {
                    self.restore_signal_plans(live);
                    return Err(error);
                }
            }
        }
        self.connect_plans(live, hooks)
    }

    fn connect_object(&self, plan: &SignalPlan) -> Option<BuilderObject> {
        plan.connect_object
            .as_deref()
            .and_then(|name| self.get_object(name))
    }

    /// Put taken plans back ahead of any plans added meanwhile.
    fn restore_signal_plans(&self, mut plans: Vec<SignalPlan>) {
        let mut state = self.inner.state.borrow_mut();
        plans.append(&mut state.signals);
        state.signals = plans;
    }

    fn connect_plans(
        &self,
        plans: Vec<SignalPlan>,
        hooks: Vec<BuilderCallback>,
    ) -> Result<Vec<BuilderConnection>, BuilderError> {
        let mut connections = Vec::with_capacity(plans.len());
        for (plan, callback) in plans.iter().zip(hooks) {
            match connect_plan(plan, self.connect_object(plan), callback) {
                Ok(connection) => connections.push(connection),
                Err(error) => {
                    for connection in &connections {
                        connection.disconnect();
                    }
                    self.restore_signal_plans(plans);
                    return Err(error);
                }
            }
        }
        Ok(connections)
    }
}

fn destroyed(object: &BuilderObject) -> bool {
    object
        .widget()
        .is_some_and(|widget| widget.widget_state().is_destroyed())
}

/// Install one admitted hook; the delivered event upgrades a weak source. A connect object is
/// held weakly, so once it is gone the handler no longer runs (g_signal_connect_object).
fn connect_plan(
    plan: &SignalPlan,
    connect_object: Option<BuilderObject>,
    callback: BuilderCallback,
) -> Result<BuilderConnection, BuilderError> {
    let source = plan.object.downgrade();
    let (event_id, event_signal) = (plan.object_id.clone(), plan.signal.clone());
    let swapped = plan.swapped;
    let user = connect_object.as_ref().map(BuilderObject::downgrade);
    let invoke: Rc<dyn Fn(BuilderSignalDetail)> = Rc::new(move |detail: BuilderSignalDetail| {
        let user_object = match &user {
            Some(user) => match user.upgrade() {
                Some(object) => Some(object),
                None => return,
            },
            None => None,
        };
        if let Some(object) = source.upgrade() {
            let signal = event_signal.clone();
            callback(&BuilderSignalEvent {
                object_id: event_id.clone(),
                signal,
                object,
                detail,
                user_object,
                swapped,
            });
        }
    });
    match &plan.route {
        SignalRoute::Typed(kind) => {
            let object = plan
                .object
                .widget()
                .expect("typed signal source is a widget");
            connect_typed(object, *kind, &plan.signal, plan.after, invoke)
        }
        SignalRoute::Notify(property) => connect_notify(plan, property.clone(), invoke),
        SignalRoute::Class(class) => {
            let (name, detail) = match plan.signal.split_once("::") {
                Some((name, detail)) => (name, Some(detail)),
                None => (plan.signal.as_str(), None),
            };
            let request = BuilderSignalRequest {
                name,
                detail,
                after: plan.after,
                invoke,
            };
            for class in class.ancestry() {
                if let Some(connection) = class.connect_signal(&plan.object, &request)? {
                    return Ok(connection);
                }
            }
            Err(BuilderError::Unsupported(format!(
                "{} signal {}",
                class.name(),
                plan.signal
            )))
        }
    }
}

/// Instance notify: widgets through their notify signal (with its after phase), other objects
/// through the most derived class property watch.
fn connect_notify(
    plan: &SignalPlan,
    property: Option<String>,
    invoke: Rc<dyn Fn(BuilderSignalDetail)>,
) -> Result<BuilderConnection, BuilderError> {
    if let Some(widget) = plan.object.widget() {
        let state = widget.widget_state();
        let hook = move |event: &crate::widget::WidgetNotifyEvent| {
            if property.as_deref().is_none_or(|name| name == event.name) {
                invoke(BuilderSignalDetail::Notify(event.name.to_owned()));
            }
        };
        let handler = if plan.after {
            state.connect_notify_after(None, hook)
        } else {
            state.connect_notify(None, hook)
        };
        let weak = state.downgrade();
        return Ok(BuilderConnection::new(move || {
            weak.upgrade()
                .is_some_and(|state| state.disconnect_notify(handler))
        }));
    }
    let name = property.unwrap_or_default();
    let delivered = name.clone();
    let callback: Rc<dyn Fn()> =
        Rc::new(move || invoke(BuilderSignalDetail::Notify(delivered.clone())));
    let class = BuilderClass::of_object(&plan.object)
        .ok_or_else(|| BuilderError::Unsupported("notify source class".into()))?;
    for class in class.ancestry() {
        if let Some(connection) = class.watch_property(&plan.object, &name, callback.clone())? {
            return Ok(connection);
        }
    }
    Err(BuilderError::Unsupported(format!("notify::{name}")))
}

/// The dedicated typed hooks of the concrete classes.
fn connect_typed(
    object: &OwnedWidget,
    kind: SignalKind,
    signal: &str,
    after: bool,
    invoke: Rc<dyn Fn(BuilderSignalDetail)>,
) -> Result<BuilderConnection, BuilderError> {
    use BuilderSignalDetail as D;
    use SignalKind as K;
    match kind {
        K::WidgetNoShowAll => on_widget(
            object,
            |w| {
                w.connect_no_show_all_changed(move |c| invoke(D::WidgetNoShowAllChanged(c.clone())))
            },
            |w, id| w.disconnect_no_show_all_changed(id),
        ),
        K::WidgetFocusOnClick => on_widget(
            object,
            |w| {
                w.connect_focus_on_click_changed(move |c| {
                    invoke(D::WidgetFocusOnClickChanged(c.clone()))
                })
            },
            |w, id| w.disconnect_focus_on_click_changed(id),
        ),
        K::WidgetCanDefault => on_widget(
            object,
            |w| {
                w.connect_can_default_changed(move |c| {
                    invoke(D::WidgetCanDefaultChanged(c.clone()))
                })
            },
            |w, id| w.disconnect_can_default_changed(id),
        ),
        K::WidgetReceivesDefault => on_widget(
            object,
            |w| {
                w.connect_receives_default_changed(move |c| {
                    invoke(D::WidgetReceivesDefaultChanged(c.clone()))
                })
            },
            |w, id| w.disconnect_receives_default_changed(id),
        ),
        K::Label(property) => typed(
            object,
            |label: &Label| {
                label.connect_changed(move |change| {
                    if label_notifies(property, change) {
                        invoke(D::LabelChanged(change.clone()));
                    }
                })
            },
            Label::disconnect_changed,
        ),
        K::ButtonClicked => typed(
            object,
            |button: &Button| clicked_hook(button, after, move || invoke(D::Clicked)),
            Button::disconnect_clicked,
        ),
        K::ButtonUseUnderline => typed(
            object,
            |button: &Button| {
                button.connect_use_underline_changed(move |c| {
                    invoke(D::ButtonUseUnderlineChanged(c.clone()))
                })
            },
            Button::disconnect_use_underline_changed,
        ),
        K::ButtonRelief => typed(
            object,
            |button: &Button| {
                button.connect_relief_changed(move |c| invoke(D::ButtonReliefChanged(*c)))
            },
            Button::disconnect_relief_changed,
        ),
        K::ButtonAlignment(axis) => typed(
            object,
            |button: &Button| {
                button.connect_alignment_changed(move |change| {
                    if change.axis == axis {
                        invoke(D::ButtonAlignmentChanged(*change));
                    }
                })
            },
            Button::disconnect_alignment_changed,
        ),
        K::CalendarProperty(property) => typed(
            object,
            |calendar: &Calendar| {
                calendar.connect_property_notify(move |notification| {
                    if notification.name == property {
                        invoke(D::CalendarProperty(notification.clone()));
                    }
                })
            },
            Calendar::disconnect_property_notify,
        ),
        K::CalendarEvent(kind) => typed(
            object,
            |calendar: &Calendar| {
                calendar.connect_event(move |event| {
                    if event.kind == kind {
                        invoke(D::CalendarEvent(event.clone()));
                    }
                })
            },
            Calendar::disconnect_event,
        ),
        K::LinkClicked => typed(
            object,
            |link: &LinkButton| clicked_hook(link.button(), after, move || invoke(D::Clicked)),
            |link: &LinkButton, id| link.button().disconnect_clicked(id),
        ),
        K::LinkNotify(kind) => typed(
            object,
            |link: &LinkButton| {
                link.connect_property_notify(move |notification| {
                    if notification.property == kind {
                        invoke(D::LinkButtonProperty(notification.clone()));
                    }
                })
            },
            LinkButton::disconnect_property_notify,
        ),
        K::SearchBarNotify(property) => typed(
            object,
            |bar: &SearchBar| {
                bar.connect_property_notify(move |notification| {
                    if notification.property == property {
                        invoke(D::SearchBarPropertyNotified(*notification));
                    }
                })
            },
            SearchBar::disconnect_property_notify,
        ),
        K::RevealerNotify(property) => typed(
            object,
            |revealer: &Revealer| {
                revealer.connect_property_notified(move |notification| {
                    if notification.property == property {
                        invoke(D::RevealerPropertyNotified(*notification));
                    }
                })
            },
            Revealer::disconnect_property_notified,
        ),
        K::StackNotify(property) => typed(
            object,
            |stack: &Stack| {
                stack.connect_property_notified(move |notification| {
                    if notification.property == property {
                        invoke(D::StackPropertyNotified(notification.clone()));
                    }
                })
            },
            Stack::disconnect_property_notified,
        ),
        K::StackSwitcherNotify(property) => typed(
            object,
            |switcher: &StackSwitcher| {
                switcher.connect_property_notified(move |notification| {
                    if notification.property == property {
                        invoke(D::StackSwitcherPropertyNotified(*notification));
                    }
                })
            },
            StackSwitcher::disconnect_property_notified,
        ),
        K::ToggleClicked => typed(
            object,
            |button: &ToggleButton| {
                clicked_hook(&button.button(), after, move || invoke(D::Clicked))
            },
            ToggleButton::disconnect_clicked,
        ),
        K::ToggleToggled => typed(
            object,
            |button: &ToggleButton| {
                let hook = move |c: &PropertyChange<bool>| invoke(D::Toggled(c.clone()));
                if after {
                    button.connect_toggled_after(hook)
                } else {
                    button.connect_toggled(hook)
                }
            },
            ToggleButton::disconnect_toggled,
        ),
        K::CheckClicked => typed(
            object,
            |check: &CheckButton| clicked_hook(&check.button(), after, move || invoke(D::Clicked)),
            |check: &CheckButton, id| check.button().disconnect_clicked(id),
        ),
        K::CheckToggled => typed(
            object,
            |check: &CheckButton| {
                let hook = move |c: &PropertyChange<bool>| invoke(D::Toggled(c.clone()));
                if after {
                    check.connect_toggled_after(hook)
                } else {
                    check.connect_toggled(hook)
                }
            },
            CheckButton::disconnect,
        ),
        K::EntryActivate => typed(
            object,
            |entry: &Entry| {
                let hook = move |a: &EntryActivation| invoke(D::EntryActivated(a.clone()));
                if after {
                    entry.connect_activate_after(hook)
                } else {
                    entry.connect_activate(hook)
                }
            },
            Entry::disconnect_activate,
        ),
        // Text and length policies live in the shared editable model, which outlives the Entry.
        K::EntryChanged | K::EntryMaxLength => {
            let entry = object
                .downcast_ref::<Entry>()
                .expect("admitted Entry signal");
            let editable = entry.editable();
            let changed = matches!(kind, K::EntryChanged);
            let handler = if changed {
                editable
                    .connect_text_changed(move |s| invoke(D::EntryChanged(s.clone())))
                    .handler()?
            } else {
                entry
                    .connect_max_length_changed(move |c| {
                        invoke(D::EntryMaxLengthChanged(c.clone()))
                    })
                    .handler()?
            };
            let weak = editable.downgrade();
            Ok(BuilderConnection(Box::new(move || {
                weak.upgrade().is_some_and(|editable| {
                    if changed {
                        editable.disconnect_text_changed(handler)
                    } else {
                        editable.disconnect_max_length_changed(handler)
                    }
                })
            })))
        }
        K::EntryDisplay(kind) => typed(
            object,
            |entry: &Entry| {
                entry.connect_display_changed(move |change| {
                    if change.kind == kind {
                        invoke(D::EntryDisplayChanged(change.clone()));
                    }
                })
            },
            Entry::disconnect_display_changed,
        ),
        K::EntryTruncateMultiline => typed(
            object,
            |entry: &Entry| {
                entry.connect_truncate_multiline_changed(move |c| {
                    invoke(D::EntryTruncateMultilineChanged(c.clone()))
                })
            },
            Entry::disconnect_truncate_multiline_changed,
        ),
        K::EntryOverwriteMode => typed(
            object,
            |entry: &Entry| {
                entry.connect_overwrite_mode_changed(move |c| {
                    invoke(D::EntryOverwriteModeChanged(c.clone()))
                })
            },
            Entry::disconnect_overwrite_mode_changed,
        ),
        K::EntryActivatesDefault => typed(
            object,
            |entry: &Entry| {
                entry.connect_activates_default_changed(move |c| {
                    invoke(D::EntryActivatesDefaultChanged(c.clone()))
                })
            },
            Entry::disconnect_activates_default_changed,
        ),
        K::EntryVisibility => typed(
            object,
            |entry: &Entry| {
                entry.connect_visibility_changed(move |c| {
                    invoke(D::EntryVisibilityChanged(c.clone()))
                })
            },
            Entry::disconnect_visibility_changed,
        ),
        K::EntryInvisibleCharacter(kind) => typed(
            object,
            |entry: &Entry| {
                entry.connect_invisible_character_changed(move |change| {
                    if change.kind == kind {
                        invoke(D::EntryInvisibleCharacterChanged(*change));
                    }
                })
            },
            Entry::disconnect_invisible_character_changed,
        ),
        K::EntryToggleOverwrite => typed(
            object,
            |entry: &Entry| {
                entry.connect_toggle_overwrite(move |request| {
                    invoke(D::EntryToggleOverwrite(request.clone()));
                    false
                })
            },
            Entry::disconnect_toggle_overwrite,
        ),
        K::EntryDeleteFromCursor => typed(
            object,
            |entry: &Entry| {
                entry.connect_delete_from_cursor(move |request| {
                    invoke(D::EntryDeleteFromCursor(request.clone()));
                    false
                })
            },
            Entry::disconnect_delete_from_cursor,
        ),
        K::EntryMoveCursor => typed(
            object,
            |entry: &Entry| {
                entry.connect_move_cursor(move |request| {
                    invoke(D::EntryMoveCursor(request.clone()));
                    false
                })
            },
            Entry::disconnect_move_cursor,
        ),
        K::EntryProgress(property) => typed(
            object,
            |entry: &Entry| {
                entry.connect_progress_changed(move |change| {
                    if change.notified == Some(property) {
                        invoke(D::EntryProgressChanged(*change));
                    }
                })
            },
            Entry::disconnect_progress_changed,
        ),
        K::EntryInputPolicy(kind) => typed(
            object,
            |entry: &Entry| {
                entry.connect_input_policy_changed(move |change| {
                    if change.kind == kind {
                        invoke(D::EntryInputPolicyChanged(*change));
                    }
                })
            },
            Entry::disconnect_input_policy_changed,
        ),
        K::SwitchActivate => typed(
            object,
            |switch: &Switch| switch.on_activated(move |s| invoke(D::SwitchActivated(*s))),
            Switch::disconnect,
        ),
        K::SwitchActive | K::SwitchState => {
            let kind = if matches!(kind, K::SwitchActive) {
                SwitchChangeKind::Active
            } else {
                SwitchChangeKind::State
            };
            typed(
                object,
                |switch: &Switch| {
                    switch.on_changed(move |change| {
                        if change.kind == kind {
                            invoke(D::SwitchChanged(*change));
                        }
                    })
                },
                Switch::disconnect,
            )
        }
        K::Progress(property) => typed(
            object,
            |progress: &ProgressBar| {
                progress.connect_property_notify(move |notification| {
                    if notification.property == property {
                        invoke(D::ProgressProperty(notification.clone()));
                    }
                })
            },
            ProgressBar::disconnect_property_notify,
        ),
        K::SeparatorOrientation => typed(
            object,
            |separator: &Separator| {
                separator.connect_changed(move |change| invoke(D::SeparatorChanged(*change)))
            },
            Separator::disconnect_changed,
        ),
        K::Expander(kind) => typed(
            object,
            |expander: &Expander| {
                expander.connect_changed(move |change| {
                    if change.kind == kind {
                        invoke(D::ExpanderChanged(change.clone()));
                    }
                })
            },
            Expander::disconnect_changed,
        ),
        K::EventBox(kind) => typed(
            object,
            |event_box: &EventBox| {
                event_box.connect_changed(move |change| {
                    if change.kind == kind {
                        invoke(D::EventBoxChanged(change.clone()));
                    }
                })
            },
            EventBox::disconnect_changed,
        ),
        K::Notebook(hook) => typed(
            object,
            |notebook: &Notebook| {
                notebook.connect_changed(move |change| {
                    if notebook_hook_matches(hook, change) {
                        invoke(D::NotebookChanged(change.clone()));
                    }
                })
            },
            Notebook::disconnect_changed,
        ),
        K::HeaderBar(property) => typed(
            object,
            |bar: &HeaderBar| {
                bar.connect_changed(move |change| {
                    if header_bar_notifies(property, change) {
                        invoke(D::HeaderBarChanged(change.clone()));
                    }
                })
            },
            HeaderBar::disconnect_changed,
        ),
        K::WindowProperty(property) => typed(
            object,
            |window: &Window| {
                window.connect_changed(move |change| {
                    if window_notifies(property, change) {
                        invoke(D::WindowChanged(change.clone()));
                    }
                })
            },
            Window::disconnect_changed,
        ),
        K::SpinnerActive => typed(
            object,
            |spinner: &Spinner| {
                spinner.connect_active_notify(move |a| invoke(D::SpinnerActive(*a)))
            },
            Spinner::disconnect_active_notify,
        ),
        K::RadioClicked => typed(
            object,
            |radio: &RadioButton| clicked_hook(&radio.button(), after, move || invoke(D::Clicked)),
            |radio: &RadioButton, id| radio.button().disconnect_clicked(id),
        ),
        K::RadioToggled => typed(
            object,
            |radio: &RadioButton| {
                let hook = move |c: &PropertyChange<bool>| invoke(D::Toggled(c.clone()));
                if after {
                    radio.connect_toggled_after(hook)
                } else {
                    radio.connect_toggled(hook)
                }
            },
            RadioButton::disconnect,
        ),
        K::RadioGroup => typed(
            object,
            |radio: &RadioButton| {
                radio.connect_group_changed(move |c| invoke(D::RadioGroupChanged(c.clone())))
            },
            RadioButton::disconnect,
        ),
        K::LevelBarNotify(property) => typed(
            object,
            |bar: &LevelBar| {
                bar.connect_changed(move |change| {
                    if level_bar_notifies(property, change) {
                        invoke(D::LevelBarChanged(change.clone()));
                    }
                })
            },
            LevelBar::disconnect_changed,
        ),
        K::LevelBarOffset => typed(
            object,
            |bar: &LevelBar| {
                let callback = move |change: &LevelBarOffsetChange| {
                    invoke(D::LevelBarOffsetChanged(change.clone()))
                };
                match signal.strip_prefix("offset-changed::") {
                    Some(detail) => bar.connect_offset_changed_for(detail, callback).handler(),
                    None => bar.connect_offset_changed(callback).handler(),
                }
            },
            LevelBar::disconnect_offset_changed,
        ),
    }
}

pub(crate) fn construction(error: impl std::fmt::Display) -> BuilderError {
    BuilderError::Construction(error.to_string())
}

pub(crate) fn invalid(what: &str, value: &str) -> BuilderError {
    BuilderError::Invalid(format!("{what} {value}"))
}

fn file_error(path: &Path, operation: BuilderFileOperation, source: io::Error) -> BuilderError {
    BuilderError::FileIo {
        path: path.to_owned(),
        operation,
        kind: source.kind(),
        raw_os_error: source.raw_os_error(),
        message: source.to_string(),
    }
}

fn read_definition(path: &Path) -> Result<String, BuilderError> {
    let file = File::open(path).map_err(|e| file_error(path, BuilderFileOperation::Open, e))?;
    let metadata = file
        .metadata()
        .map_err(|e| file_error(path, BuilderFileOperation::Metadata, e))?;
    // g_file_get_contents: a directory is G_FILE_ERROR_ISDIR, other non-regular files refuse.
    if !metadata.is_file() {
        let kind = if metadata.is_dir() {
            io::ErrorKind::IsADirectory
        } else {
            io::ErrorKind::InvalidInput
        };
        return Err(file_error(
            path,
            BuilderFileOperation::Read,
            io::Error::new(kind, "UI input must be a regular file"),
        ));
    }
    let mut bytes = Vec::new();
    file.take((MAX_BUILDER_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| file_error(path, BuilderFileOperation::Read, e))?;
    if bytes.len() > MAX_BUILDER_BYTES {
        return Err(BuilderError::Limit("UI file bytes"));
    }
    String::from_utf8(bytes).map_err(|error| {
        BuilderError::Invalid(format!(
            "UI UTF-8 at byte {}",
            error.utf8_error().valid_up_to()
        ))
    })
}

/// Override-aware class lookup shared by get_type_from_name and definition staging.
pub type BuilderTypeResolver = dyn Fn(&str) -> Option<BuilderClass>;

/// Resolves an object element's class from its type-func attribute, else its class attribute.
fn object_class(builder: &Builder, node: &Node) -> Result<BuilderClass, BuilderError> {
    // As GTK's parser, a type-func attribute wins over the class name and must resolve.
    if let Some(function) = node.attributes.get("type-func") {
        valid_name(function)?;
        return builder
            .type_from_function(function)
            .ok_or_else(|| BuilderError::Unsupported(format!("type-func {function}")));
    }
    let class = required(node, "class")?;
    valid_name(class)?;
    if let Some(found) = builder.get_type_from_name(class) {
        return Ok(found);
    }
    Err(BuilderError::Unsupported(format!("class {class}")))
}

fn validate_object_headers(document: &Xml, builder: &Builder) -> Result<(), BuilderError> {
    let mut ids = BTreeSet::new();
    for node in document
        .nodes
        .iter()
        .filter(|node| matches!(node.name.as_str(), "object" | "menu"))
    {
        if node.name == "object" {
            attributes(node, &OBJECT_ATTRIBUTES)?;
            object_class(builder, node)?;
        }
        if let Some(id) = node.attributes.get("id") {
            valid_name(id)?;
            if !ids.insert(id.clone()) {
                return Err(BuilderError::DuplicateId(id.clone()));
            }
        }
    }
    Ok(())
}

const OBJECT_ATTRIBUTES: [&str; 4] = ["class", "id", "constructor", "type-func"];

pub(crate) fn valid_name(name: &str) -> Result<(), BuilderError> {
    if name.is_empty() || name.contains('\0') {
        return Err(BuilderError::Invalid("empty or NUL name".into()));
    }
    Ok(())
}

// Groups plans by source object, the last closed object first; each group keeps document
// order. Plans of objects that never closed in the stage (a template instance) come first.
fn signal_groups_in_close_order(
    plans: Vec<SignalPlan>,
    closed: &[BuilderObject],
) -> Vec<SignalPlan> {
    let mut pending: Vec<Option<SignalPlan>> = plans.into_iter().map(Some).collect();
    let mut ordered = Vec::with_capacity(pending.len());
    let mut take = |matches: &dyn Fn(&BuilderObject) -> bool| {
        for slot in pending.iter_mut() {
            if slot.as_ref().is_some_and(|plan| matches(&plan.object)) {
                ordered.extend(slot.take());
            }
        }
    };
    take(&|object| !closed.iter().any(|done| done.shares_object_with(object)));
    for object in closed.iter().rev() {
        take(&|candidate| candidate.shares_object_with(object));
    }
    ordered
}

/// GTK-compatible boolean spelling, with ASCII case folding and no whitespace trim.
pub fn builder_boolean(value: &str) -> Result<bool, BuilderError> {
    let is = |choices: [&str; 5]| {
        choices
            .iter()
            .any(|choice| value.eq_ignore_ascii_case(choice))
    };
    if is(["1", "y", "t", "yes", "true"]) {
        Ok(true)
    } else if is(["0", "n", "f", "no", "false"]) {
        Ok(false)
    } else {
        Err(invalid("boolean", value))
    }
}

pub(crate) fn numeric<T: std::str::FromStr>(text: &str) -> Result<T, BuilderError> {
    text.trim().parse().map_err(|_| invalid("numeric", text))
}

/// Finite number within [0,1].
pub(crate) fn unit_fraction<T: std::str::FromStr + Into<f64> + Copy>(
    value: &str,
    property: &str,
) -> Result<T, BuilderError> {
    let number = numeric::<T>(value)?;
    let wide: f64 = number.into();
    if !wide.is_finite() || !(0.0..=1.0).contains(&wide) {
        return Err(BuilderError::Invalid(format!(
            "{property} must be finite within [0,1]"
        )));
    }
    Ok(number)
}

const INPUT_POLICY_DECIMAL_RADIX: u32 = 10;
const INPUT_POLICY_OCTAL_RADIX: u32 = 8;
const INPUT_POLICY_HEXADECIMAL_RADIX: u32 = 16;

// GTK base-zero decimal/octal/hex forms are admitted only as complete tokens;
// unlike its numeric-prefix parser, trailing junk never succeeds here.
fn input_policy_number(value: &str) -> Option<Result<u32, BuilderError>> {
    let token = value.trim();
    let unsigned = token.strip_prefix('+').unwrap_or(token);
    if !unsigned.as_bytes().first().is_some_and(u8::is_ascii_digit) && !unsigned.starts_with('-') {
        return None;
    }
    let (digits, radix) = if let Some(hex) = unsigned
        .strip_prefix("0x")
        .or_else(|| unsigned.strip_prefix("0X"))
    {
        (hex, INPUT_POLICY_HEXADECIMAL_RADIX)
    } else if unsigned.starts_with('0') && unsigned.len() > 1 {
        (&unsigned[1..], INPUT_POLICY_OCTAL_RADIX)
    } else {
        (unsigned, INPUT_POLICY_DECIMAL_RADIX)
    };
    Some(u32::from_str_radix(digits, radix).map_err(|_| invalid("input policy numeric", value)))
}

/// Match a nick, GTK enum name or numeric value against a choice table.
pub(crate) fn choice<T: Copy>(
    value: &str,
    what: &str,
    choices: &[(&[&str], T)],
) -> Result<T, BuilderError> {
    choices
        .iter()
        .find(|(names, _)| names.contains(&value))
        .map(|(_, choice)| *choice)
        .ok_or_else(|| invalid(what, value))
}

fn input_purpose(value: &str) -> Result<EntryInputPurpose, BuilderError> {
    use EntryInputPurpose as P;
    if let Some(number) = input_policy_number(value) {
        let number = i32::try_from(number?).map_err(|_| invalid("input purpose", value))?;
        return EntryInputPurpose::from_raw(number).map_err(construction);
    }
    choice(
        value.trim(),
        "input purpose",
        &[
            (&["free-form", "GTK_INPUT_PURPOSE_FREE_FORM"], P::FreeForm),
            (&["alpha", "GTK_INPUT_PURPOSE_ALPHA"], P::Alpha),
            (&["digits", "GTK_INPUT_PURPOSE_DIGITS"], P::Digits),
            (&["number", "GTK_INPUT_PURPOSE_NUMBER"], P::Number),
            (&["phone", "GTK_INPUT_PURPOSE_PHONE"], P::Phone),
            (&["url", "GTK_INPUT_PURPOSE_URL"], P::Url),
            (&["email", "GTK_INPUT_PURPOSE_EMAIL"], P::Email),
            (&["name", "GTK_INPUT_PURPOSE_NAME"], P::Name),
            (&["password", "GTK_INPUT_PURPOSE_PASSWORD"], P::Password),
            (&["pin", "GTK_INPUT_PURPOSE_PIN"], P::Pin),
            (&["terminal", "GTK_INPUT_PURPOSE_TERMINAL"], P::Terminal),
        ],
    )
}

fn input_hints(value: &str) -> Result<EntryInputHints, BuilderError> {
    use EntryInputHints as H;
    if let Some(number) = input_policy_number(value) {
        return EntryInputHints::from_bits(number?).map_err(construction);
    }
    let mut hints = H::NONE;
    for flag in value
        .split('|')
        .map(str::trim)
        .filter(|flag| !flag.is_empty())
    {
        hints = hints.union(choice(
            flag,
            "input hint",
            &[
                (&["none", "GTK_INPUT_HINT_NONE"], H::NONE),
                (&["spellcheck", "GTK_INPUT_HINT_SPELLCHECK"], H::SPELLCHECK),
                (
                    &["no-spellcheck", "GTK_INPUT_HINT_NO_SPELLCHECK"],
                    H::NO_SPELLCHECK,
                ),
                (
                    &["word-completion", "GTK_INPUT_HINT_WORD_COMPLETION"],
                    H::WORD_COMPLETION,
                ),
                (&["lowercase", "GTK_INPUT_HINT_LOWERCASE"], H::LOWERCASE),
                (
                    &["uppercase-chars", "GTK_INPUT_HINT_UPPERCASE_CHARS"],
                    H::UPPERCASE_CHARS,
                ),
                (
                    &["uppercase-words", "GTK_INPUT_HINT_UPPERCASE_WORDS"],
                    H::UPPERCASE_WORDS,
                ),
                (
                    &["uppercase-sentences", "GTK_INPUT_HINT_UPPERCASE_SENTENCES"],
                    H::UPPERCASE_SENTENCES,
                ),
                (
                    &["inhibit-osk", "GTK_INPUT_HINT_INHIBIT_OSK"],
                    H::INHIBIT_OSK,
                ),
                (
                    &["vertical-writing", "GTK_INPUT_HINT_VERTICAL_WRITING"],
                    H::VERTICAL_WRITING,
                ),
                (&["emoji", "GTK_INPUT_HINT_EMOJI"], H::EMOJI),
                (&["no-emoji", "GTK_INPUT_HINT_NO_EMOJI"], H::NO_EMOJI),
            ],
        )?);
    }
    Ok(hints)
}

pub(crate) fn button_relief(value: &str) -> Result<ButtonRelief, BuilderError> {
    choice(
        value.trim(),
        "button relief",
        &[
            (&["normal", "GTK_RELIEF_NORMAL", "0"], ButtonRelief::Normal),
            (&["half", "GTK_RELIEF_HALF", "1"], ButtonRelief::Half),
            (&["none", "GTK_RELIEF_NONE", "2"], ButtonRelief::None),
        ],
    )
}

fn revealer_transition(value: &str) -> Result<RevealerTransitionType, BuilderError> {
    use RevealerTransitionType as T;
    choice(
        value.trim(),
        "revealer transition",
        &[
            (&["none", "GTK_REVEALER_TRANSITION_TYPE_NONE", "0"], T::None),
            (
                &["crossfade", "GTK_REVEALER_TRANSITION_TYPE_CROSSFADE", "1"],
                T::Crossfade,
            ),
            (
                &[
                    "slide-right",
                    "GTK_REVEALER_TRANSITION_TYPE_SLIDE_RIGHT",
                    "2",
                ],
                T::SlideRight,
            ),
            (
                &["slide-left", "GTK_REVEALER_TRANSITION_TYPE_SLIDE_LEFT", "3"],
                T::SlideLeft,
            ),
            (
                &["slide-up", "GTK_REVEALER_TRANSITION_TYPE_SLIDE_UP", "4"],
                T::SlideUp,
            ),
            (
                &["slide-down", "GTK_REVEALER_TRANSITION_TYPE_SLIDE_DOWN", "5"],
                T::SlideDown,
            ),
        ],
    )
}

fn stack_transition(value: &str) -> Result<StackTransitionType, BuilderError> {
    let value = value.trim();
    if let Some(transition) = value
        .parse::<usize>()
        .ok()
        .and_then(|index| STACK_TRANSITION_TYPES.get(index))
    {
        return Ok(*transition);
    }
    let canonical = value
        .strip_prefix("GTK_STACK_TRANSITION_TYPE_")
        .map(|name| name.to_ascii_lowercase().replace('_', "-"));
    let name = canonical.as_deref().unwrap_or(value);
    STACK_TRANSITION_TYPES
        .iter()
        .copied()
        .find(|transition| transition.name() == name)
        .ok_or_else(|| invalid("stack transition", value))
}

pub(crate) fn ellipsize(value: &str) -> Result<ProgressBarEllipsize, BuilderError> {
    use ProgressBarEllipsize as E;
    choice(
        value,
        "ellipsize",
        &[
            (&["none", "PANGO_ELLIPSIZE_NONE", "0"], E::None),
            (&["start", "PANGO_ELLIPSIZE_START", "1"], E::Start),
            (&["middle", "PANGO_ELLIPSIZE_MIDDLE", "2"], E::Middle),
            (&["end", "PANGO_ELLIPSIZE_END", "3"], E::End),
        ],
    )
}

pub(crate) fn button_image_position(value: &str) -> Result<ButtonImagePosition, BuilderError> {
    use ButtonImagePosition as P;
    choice(
        value.trim(),
        "Button image position",
        &[
            (&["left", "GTK_POS_LEFT", "0"], P::Left),
            (&["right", "GTK_POS_RIGHT", "1"], P::Right),
            (&["top", "GTK_POS_TOP", "2"], P::Top),
            (&["bottom", "GTK_POS_BOTTOM", "3"], P::Bottom),
        ],
    )
}

fn notebook_position(value: &str) -> Result<NotebookTabPosition, BuilderError> {
    use NotebookTabPosition as P;
    choice(
        value.trim(),
        "notebook tab-pos",
        &[
            (&["left", "GTK_POS_LEFT", "0"], P::Left),
            (&["right", "GTK_POS_RIGHT", "1"], P::Right),
            (&["top", "GTK_POS_TOP", "2"], P::Top),
            (&["bottom", "GTK_POS_BOTTOM", "3"], P::Bottom),
        ],
    )
}

pub(crate) fn label_justification(value: &str) -> Result<LabelJustification, BuilderError> {
    use LabelJustification as J;
    choice(
        value.trim(),
        "justify",
        &[
            (&["left", "GTK_JUSTIFY_LEFT", "0"], J::Left),
            (&["right", "GTK_JUSTIFY_RIGHT", "1"], J::Right),
            (&["center", "GTK_JUSTIFY_CENTER", "2"], J::Center),
            (&["fill", "GTK_JUSTIFY_FILL", "3"], J::Fill),
        ],
    )
}

pub(crate) fn label_wrap_mode(value: &str) -> Result<LabelWrapMode, BuilderError> {
    choice(
        value,
        "wrap-mode",
        &[
            (&["word", "PANGO_WRAP_WORD", "0"], LabelWrapMode::Word),
            (&["char", "PANGO_WRAP_CHAR", "1"], LabelWrapMode::Character),
            (
                &["word-char", "PANGO_WRAP_WORD_CHAR", "2"],
                LabelWrapMode::WordCharacter,
            ),
        ],
    )
}

fn header_bar_pack(value: &str) -> Result<HeaderBarPack, BuilderError> {
    choice(
        value.trim(),
        "header bar pack-type",
        &[
            (&["start", "GTK_PACK_START", "0"], HeaderBarPack::Start),
            (&["end", "GTK_PACK_END", "1"], HeaderBarPack::End),
        ],
    )
}

pub(crate) fn box_pack(value: &str) -> Result<WidgetBoxPack, BuilderError> {
    choice(
        value,
        "pack-type",
        &[
            (&["start", "GTK_PACK_START", "0"], WidgetBoxPack::Start),
            (&["end", "GTK_PACK_END", "1"], WidgetBoxPack::End),
        ],
    )
}

fn level_bar_mode(value: &str) -> Result<LevelBarMode, BuilderError> {
    choice(
        value.trim(),
        "level mode",
        &[
            (
                &["continuous", "GTK_LEVEL_BAR_MODE_CONTINUOUS", "0"],
                LevelBarMode::Continuous,
            ),
            (
                &["discrete", "GTK_LEVEL_BAR_MODE_DISCRETE", "1"],
                LevelBarMode::Discrete,
            ),
        ],
    )
}

pub(crate) fn orientation(value: &str) -> Result<BoxOrientation, BuilderError> {
    choice(
        value,
        "orientation",
        &[
            (
                &["horizontal", "GTK_ORIENTATION_HORIZONTAL", "0"],
                BoxOrientation::Horizontal,
            ),
            (
                &["vertical", "GTK_ORIENTATION_VERTICAL", "1"],
                BoxOrientation::Vertical,
            ),
        ],
    )
}

fn mask_character(value: &str) -> Result<char, BuilderError> {
    if let Ok(number) = value.trim().parse::<u32>() {
        return char::from_u32(number)
            .ok_or_else(|| BuilderError::Invalid("invisible-char needs a Unicode scalar".into()));
    }
    let mut characters = value.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => Ok(character),
        _ => Err(BuilderError::Invalid(
            "invisible-char needs one Unicode scalar".into(),
        )),
    }
}

fn calendar_detail_size(value: &str) -> Result<i32, BuilderError> {
    let size = numeric::<i32>(value)?;
    if !(0..=MAX_CALENDAR_PROPERTY_DETAIL_SIZE).contains(&size) {
        return Err(BuilderError::Invalid(
            "Calendar detail size must be within 0 through 127".into(),
        ));
    }
    Ok(size)
}

fn character_width_selector(value: &str, property: &str) -> Result<i32, BuilderError> {
    let width = numeric::<i32>(value)?;
    if width < -1 {
        return Err(BuilderError::Invalid(format!(
            "{property} must be at least -1"
        )));
    }
    Ok(width)
}

fn notebook_index(value: &str) -> Result<i32, BuilderError> {
    let index = numeric::<i32>(value)?;
    if index < LAST_NOTEBOOK_PAGE_INDEX {
        return Err(BuilderError::Invalid(
            "notebook page/position must be at least -1".into(),
        ));
    }
    Ok(index)
}

fn level_bar_number(value: &str) -> Result<f64, BuilderError> {
    let number = numeric::<f64>(value)?;
    if !number.is_finite() || number < 0.0 {
        return Err(BuilderError::Invalid(
            "level property must be finite and nonnegative".into(),
        ));
    }
    Ok(number)
}

/// The typed GtkLabel text and layout properties; false for any other name.
pub(crate) fn set_label_text_property(
    label: &Label,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    match name {
        "label" => label.set_label(value).applied(),
        "use-underline" => label.set_use_underline(builder_boolean(value)?).applied(),
        "xalign" => label.set_xalign(unit_fraction(value, "xalign")?).applied(),
        "yalign" => label.set_yalign(unit_fraction(value, "yalign")?).applied(),
        "wrap" => label.set_line_wrap(builder_boolean(value)?).applied(),
        "single-line-mode" => label
            .set_single_line_mode(builder_boolean(value)?)
            .applied(),
        "selectable" => label.set_selectable(builder_boolean(value)?).applied(),
        "wrap-mode" => label.set_line_wrap_mode(label_wrap_mode(value)?).applied(),
        "ellipsize" => label.set_ellipsize(ellipsize(value)?).applied(),
        "lines" => label.set_lines_property(numeric::<i32>(value)?).applied(),
        "width-chars" => label
            .set_width_chars(character_width_selector(value, name)?)
            .applied(),
        "max-width-chars" => label
            .set_max_width_chars(character_width_selector(value, name)?)
            .applied(),
        "justify" => label.set_justify(label_justification(value)?).applied(),
        _ => return Ok(false),
    }?;
    Ok(true)
}

fn apply_base_property(
    widget: &WidgetState,
    name: &str,
    value: &str,
) -> Result<bool, BuilderError> {
    if !BASE_PROPERTIES.contains(&name) {
        return Ok(false);
    }
    let value = builder_boolean(value)?;
    match name {
        "visible" => widget.set_visible(value).applied(),
        "sensitive" => widget.set_sensitive(value).applied(),
        "no-show-all" => widget.set_no_show_all(value).applied(),
        "focus-on-click" => widget.set_focus_on_click(value).applied(),
        "can-default" => widget.set_can_default(value).applied(),
        _ => widget.set_receives_default(value).applied(),
    }?;
    Ok(true)
}

fn supported_property(class: Concrete, name: &str) -> bool {
    use Concrete as C;
    if BASE_PROPERTIES.contains(&name) {
        return true;
    }
    let names: &[&str] = match class {
        C::Label => &[
            "selectable",
            "label",
            "use-underline",
            "single-line-mode",
            "xalign",
            "yalign",
            "wrap",
            "wrap-mode",
            "ellipsize",
            "lines",
            "width-chars",
            "max-width-chars",
            "justify",
        ],
        C::Image => &["file", "pixel-size"],
        C::Button => &[
            "label",
            "use-underline",
            "xalign",
            "yalign",
            "relief",
            "image",
            "image-position",
            "always-show-image",
        ],
        C::Calendar => &CALENDAR_PROPERTIES,
        C::LinkButton => &["label", "uri", "visited"],
        C::SearchBar => &["search-mode-enabled", "show-close-button"],
        C::Revealer => {
            return RevealerProperty::from_name(name).is_some_and(RevealerProperty::is_writable);
        }
        C::Stack => &[
            "homogeneous",
            "hhomogeneous",
            "vhomogeneous",
            "interpolate-size",
            "transition-duration",
            "transition-type",
        ],
        C::StackSwitcher => &["stack", "icon-size"],
        C::ToggleButton => &["label", "active"],
        C::Box => &["orientation", "spacing", "homogeneous"],
        C::Entry => &[
            "text",
            "editable",
            "max-length",
            "visibility",
            "invisible-char",
            "invisible-char-set",
            "truncate-multiline",
            "overwrite-mode",
            "activates-default",
            "placeholder-text",
            "xalign",
            "width-chars",
            "max-width-chars",
            "has-frame",
            "progress-fraction",
            "progress-pulse-step",
            "input-purpose",
            "input-hints",
            "caps-lock-warning",
        ],
        C::CheckButton => &["label", "active", "inconsistent", "draw-indicator"],
        C::Switch => &["active", "state"],
        C::ProgressBar => &[
            "fraction",
            "pulse-step",
            "text",
            "show-text",
            "ellipsize",
            "inverted",
            "orientation",
        ],
        C::Separator => &["orientation"],
        C::Expander => &[
            "label",
            "expanded",
            "spacing",
            "label-fill",
            "resize-toplevel",
            "use-markup",
            "use-underline",
        ],
        C::Spinner => &["active"],
        C::RadioButton => &["label", "active", "inconsistent", "draw-indicator", "group"],
        C::LevelBar => &LEVEL_BAR_PROPERTIES,
        C::Fixed | C::Overlay => &["border-width"],
        C::EventBox => &["visible-window", "above-child"],
        C::DrawingArea => &["width-request", "height-request"],
        C::Notebook => &NOTEBOOK_PROPERTIES,
        C::Window => &WINDOW_PROPERTIES,
        C::HeaderBar => &HEADER_BAR_PROPERTIES[..HEADER_BAR_PROPERTIES.len() - 1],
    };
    names.contains(&name)
}

/// The named notify:: property when it is one of the listed static spellings.
fn notify_property(signal: &str, properties: &[&'static str]) -> Option<&'static str> {
    let name = signal.strip_prefix(NOTIFY_PREFIX)?;
    properties
        .iter()
        .copied()
        .find(|property| *property == name)
}

fn window_notifies(property: &str, change: &WindowChange) -> bool {
    let (before, after) = (&change.before, &change.after);
    match property {
        "title" => before.title != after.title,
        "default-width" => before.default_size.width != after.default_size.width,
        "default-height" => before.default_size.height != after.default_size.height,
        "resizable" => before.resizable != after.resizable,
        "deletable" => before.deletable != after.deletable,
        "accept-focus" => before.accept_focus != after.accept_focus,
        _ => false,
    }
}

fn label_notifies(property: &str, change: &LabelChange) -> bool {
    let (before, after) = (&change.before, &change.after);
    match property {
        "label" => before.label != after.label,
        "use-underline" => before.use_underline != after.use_underline,
        "mnemonic-keyval" => before.mnemonic_keyval != after.mnemonic_keyval,
        "xalign" => before.xalign != after.xalign,
        "yalign" => before.yalign != after.yalign,
        "wrap" => before.wrap != after.wrap,
        "single-line-mode" => before.single_line_mode != after.single_line_mode,
        "selectable" => before.selectable != after.selectable,
        "cursor-position" => before.selection.cursor != after.selection.cursor,
        "selection-bound" => before.selection.anchor != after.selection.anchor,
        "wrap-mode" => before.wrap_mode != after.wrap_mode,
        "ellipsize" => before.ellipsize != after.ellipsize,
        "lines" => before.lines != after.lines,
        "width-chars" => before.width_chars != after.width_chars,
        "max-width-chars" => before.max_width_chars != after.max_width_chars,
        "justify" => before.justification != after.justification,
        _ => false,
    }
}

fn header_bar_notifies(property: &str, change: &HeaderBarChange) -> bool {
    use HeaderBarChangeKind as K;
    matches!(
        (property, &change.kind),
        ("title", K::Title)
            | ("subtitle", K::Subtitle)
            | ("has-subtitle", K::HasSubtitle)
            | ("spacing", K::Spacing)
            | ("show-close-button", K::ShowCloseButton)
            | ("decoration-layout", K::DecorationLayout)
            | ("decoration-layout-set", K::DecorationLayoutSet)
            | ("custom-title", K::CustomTitle)
    )
}

fn notebook_hook_matches(hook: NotebookHook, change: &NotebookChange) -> bool {
    let (before, after) = (&change.before, &change.after);
    match hook {
        NotebookHook::Added => matches!(change.kind, NotebookChangeKind::Added(_)),
        NotebookHook::Removed => matches!(change.kind, NotebookChangeKind::Removed(_)),
        NotebookHook::Reordered => matches!(change.kind, NotebookChangeKind::Reordered(_)),
        NotebookHook::SwitchPage => before.current != after.current && after.current.is_some(),
        NotebookHook::Property("show-tabs") => before.show_tabs != after.show_tabs,
        NotebookHook::Property("show-border") => before.show_border != after.show_border,
        NotebookHook::Property("tab-pos") => before.tab_position != after.tab_position,
        NotebookHook::Property("page") => {
            before.current != after.current || before.current_page() != after.current_page()
        }
        NotebookHook::Property("scrollable") => before.scrollable != after.scrollable,
        NotebookHook::Property("border-width") => before.border_width != after.border_width,
        NotebookHook::Property(_) => false,
    }
}

fn level_bar_notifies(property: &str, change: &LevelBarChange) -> bool {
    matches!(
        (property, change),
        ("value", LevelBarChange::Value)
            | ("min-value", LevelBarChange::Minimum)
            | ("max-value", LevelBarChange::Maximum)
            | ("mode", LevelBarChange::Mode)
            | ("orientation", LevelBarChange::Orientation)
            | ("inverted", LevelBarChange::Inverted)
    )
}

/// Admitted signal hook for one class; notify details name only implemented properties.
fn signal_kind(class: Concrete, name: &str) -> Option<SignalKind> {
    use CalendarEventKind as Event;
    use Concrete as C;
    use EntryDisplayChangeKind as Display;
    use EntryInputPolicyChangeKind as Policy;
    use ProgressBarProperty as Progress;
    use SignalKind as K;
    let notify = name.strip_prefix(NOTIFY_PREFIX);
    Some(match (class, name) {
        (_, "notify::no-show-all") => K::WidgetNoShowAll,
        (_, "notify::focus-on-click") => K::WidgetFocusOnClick,
        (_, "notify::can-default") => K::WidgetCanDefault,
        (_, "notify::receives-default") => K::WidgetReceivesDefault,
        (C::Label, _) => K::Label(notify_property(name, &LABEL_PROPERTIES)?),
        (C::Button, "clicked") => K::ButtonClicked,
        (C::Button, "notify::use-underline") => K::ButtonUseUnderline,
        (C::Button, "notify::relief") => K::ButtonRelief,
        (C::Button, "notify::xalign") => K::ButtonAlignment(ButtonAlignmentAxis::X),
        (C::Button, "notify::yalign") => K::ButtonAlignment(ButtonAlignmentAxis::Y),
        (C::Calendar, "month-changed") => K::CalendarEvent(Event::MonthChanged),
        (C::Calendar, "day-selected") => K::CalendarEvent(Event::DaySelected),
        (C::Calendar, "day-selected-double-click") => {
            K::CalendarEvent(Event::DaySelectedDoubleClick)
        }
        (C::Calendar, "prev-month") => K::CalendarEvent(Event::PreviousMonth),
        (C::Calendar, "next-month") => K::CalendarEvent(Event::NextMonth),
        (C::Calendar, "prev-year") => K::CalendarEvent(Event::PreviousYear),
        (C::Calendar, "next-year") => K::CalendarEvent(Event::NextYear),
        (C::Calendar, _) => K::CalendarProperty(notify_property(name, &CALENDAR_PROPERTIES)?),
        (C::LinkButton, "clicked") => K::LinkClicked,
        (C::LinkButton, "notify::uri") => K::LinkNotify(LinkButtonProperty::Uri),
        (C::LinkButton, "notify::visited") => K::LinkNotify(LinkButtonProperty::Visited),
        (C::SearchBar, "notify::search-mode-enabled") => {
            K::SearchBarNotify(SearchBarProperty::SearchModeEnabled)
        }
        (C::SearchBar, "notify::show-close-button") => {
            K::SearchBarNotify(SearchBarProperty::ShowCloseButton)
        }
        (C::Revealer, _) => K::RevealerNotify(RevealerProperty::from_name(notify?)?),
        (C::Stack, _) => K::StackNotify(StackProperty::from_name(notify?)?),
        (C::StackSwitcher, "notify::stack") => K::StackSwitcherNotify(StackSwitcherProperty::Stack),
        (C::StackSwitcher, "notify::icon-size") => {
            K::StackSwitcherNotify(StackSwitcherProperty::IconSize)
        }
        (C::ToggleButton, "clicked") => K::ToggleClicked,
        (C::ToggleButton, "toggled") => K::ToggleToggled,
        (C::CheckButton, "clicked") => K::CheckClicked,
        (C::CheckButton, "toggled") => K::CheckToggled,
        (C::RadioButton, "clicked") => K::RadioClicked,
        (C::RadioButton, "toggled") => K::RadioToggled,
        (C::RadioButton, "group-changed") => K::RadioGroup,
        (C::Entry, "activate") => K::EntryActivate,
        (C::Entry, "changed") => K::EntryChanged,
        (C::Entry, "notify::max-length") => K::EntryMaxLength,
        (C::Entry, "notify::truncate-multiline") => K::EntryTruncateMultiline,
        (C::Entry, "notify::overwrite-mode") => K::EntryOverwriteMode,
        (C::Entry, "notify::activates-default") => K::EntryActivatesDefault,
        (C::Entry, "notify::visibility") => K::EntryVisibility,
        (C::Entry, "notify::invisible-char") => {
            K::EntryInvisibleCharacter(EntryInvisibleCharacterChangeKind::Character)
        }
        (C::Entry, "notify::invisible-char-set") => {
            K::EntryInvisibleCharacter(EntryInvisibleCharacterChangeKind::Explicit)
        }
        (C::Entry, "notify::placeholder-text") => K::EntryDisplay(Display::PlaceholderText),
        (C::Entry, "notify::xalign") => K::EntryDisplay(Display::Alignment),
        (C::Entry, "notify::width-chars") => K::EntryDisplay(Display::WidthChars),
        (C::Entry, "notify::max-width-chars") => K::EntryDisplay(Display::MaxWidthChars),
        (C::Entry, "notify::has-frame") => K::EntryDisplay(Display::HasFrame),
        (C::Entry, "toggle-overwrite") => K::EntryToggleOverwrite,
        (C::Entry, "delete-from-cursor") => K::EntryDeleteFromCursor,
        (C::Entry, "move-cursor") => K::EntryMoveCursor,
        (C::Entry, "notify::progress-fraction") => {
            K::EntryProgress(EntryProgressProperty::Fraction)
        }
        (C::Entry, "notify::progress-pulse-step") => {
            K::EntryProgress(EntryProgressProperty::PulseStep)
        }
        (C::Entry, "notify::input-purpose") => K::EntryInputPolicy(Policy::Purpose),
        (C::Entry, "notify::input-hints") => K::EntryInputPolicy(Policy::Hints),
        (C::Entry, "notify::caps-lock-warning") => K::EntryInputPolicy(Policy::CapsLockWarning),
        (C::Switch, "activate") => K::SwitchActivate,
        (C::Switch, "notify::active") => K::SwitchActive,
        (C::Switch, "notify::state") => K::SwitchState,
        (C::ProgressBar, "notify::fraction") => K::Progress(Progress::Fraction),
        (C::ProgressBar, "notify::pulse-step") => K::Progress(Progress::PulseStep),
        (C::ProgressBar, "notify::text") => K::Progress(Progress::Text),
        (C::ProgressBar, "notify::show-text") => K::Progress(Progress::ShowText),
        (C::ProgressBar, "notify::ellipsize") => K::Progress(Progress::Ellipsize),
        (C::ProgressBar, "notify::inverted") => K::Progress(Progress::Inverted),
        (C::ProgressBar, "notify::orientation") => K::Progress(Progress::Orientation),
        (C::Separator, "notify::orientation") => K::SeparatorOrientation,
        (C::EventBox, "notify::visible-window") => K::EventBox(EventBoxChangeKind::VisibleWindow),
        (C::EventBox, "notify::above-child") => K::EventBox(EventBoxChangeKind::AboveChild),
        (C::Notebook, "page-added") => K::Notebook(NotebookHook::Added),
        (C::Notebook, "page-removed") => K::Notebook(NotebookHook::Removed),
        (C::Notebook, "page-reordered") => K::Notebook(NotebookHook::Reordered),
        (C::Notebook, "switch-page") => K::Notebook(NotebookHook::SwitchPage),
        (C::Notebook, _) => K::Notebook(NotebookHook::Property(notify_property(
            name,
            &NOTEBOOK_PROPERTIES,
        )?)),
        (C::Window, _) => K::WindowProperty(notify_property(name, &WINDOW_PROPERTIES)?),
        (C::HeaderBar, _) => K::HeaderBar(notify_property(name, &HEADER_BAR_PROPERTIES)?),
        (C::Spinner, "notify::active") => K::SpinnerActive,
        (C::LevelBar, "offset-changed") => K::LevelBarOffset,
        (C::LevelBar, _)
            if name
                .strip_prefix("offset-changed::")
                .is_some_and(|d| !d.is_empty()) =>
        {
            K::LevelBarOffset
        }
        (C::LevelBar, _) => K::LevelBarNotify(notify_property(name, &LEVEL_BAR_PROPERTIES)?),
        (C::Expander, "notify::expanded") => K::Expander(ExpanderChangeKind::Expanded),
        (C::Expander, "notify::spacing") => K::Expander(ExpanderChangeKind::Spacing),
        (C::Expander, "notify::label-fill") => K::Expander(ExpanderChangeKind::LabelFill),
        (C::Expander, "notify::resize-toplevel") => K::Expander(ExpanderChangeKind::ResizeToplevel),
        (C::Expander, "notify::label" | "notify::label-widget") => {
            K::Expander(ExpanderChangeKind::Slot(ExpanderSlot::Label))
        }
        _ => return None,
    })
}

/// An object property whose object reference was not built yet; retried at finish.
struct DelayedProperty {
    object: BuilderObject,
    class: BuilderClass,
    name: String,
    value: String,
}

/// A custom tag of an object or of one of its children, kept until it can run.
struct PendingTag {
    object: BuilderObject,
    class: BuilderClass,
    child: Option<BuilderObject>,
    element: BuilderElement,
}

/// GBinding flags of a bind-source property.
#[derive(Clone, Copy, Default)]
struct BindingFlags {
    bidirectional: bool,
    sync_create: bool,
    invert_boolean: bool,
}

struct BindingPlan {
    target: BuilderObject,
    target_class: BuilderClass,
    property: String,
    source: String,
    source_property: String,
    flags: BindingFlags,
}

/// The parsed parts of one object element, in document order within each list.
#[derive(Default)]
struct ObjectParts<'a> {
    properties: Vec<(String, String)>,
    bindings: Vec<(String, String, String, BindingFlags)>,
    children: Vec<&'a Node>,
    signals: Vec<&'a Node>,
    tags: Vec<usize>,
    level_offsets: Vec<Vec<(String, f64)>>,
}

struct Stage {
    names: BTreeMap<String, BuilderObject>,
    classes: BTreeMap<String, BuilderClass>,
    objects: Vec<BuilderObject>,
    signals: Vec<SignalPlan>,
    published: BTreeMap<String, BuilderObject>,
    published_classes: BTreeMap<String, BuilderClass>,
    radio_groups: Vec<(RadioButton, String)>,
    level_offsets: Vec<(LevelBar, Vec<(String, f64)>)>,
    stack_switchers: Vec<(StackSwitcher, String)>,
    button_images: Vec<(Button, String)>,
    delayed: Vec<DelayedProperty>,
    tags: Vec<PendingTag>,
    bindings: Vec<BindingPlan>,
    calendar: Option<BuilderCalendarContext>,
    builder: WeakBuilder,
    environment: BuilderEnvironment,
    /// Objects whose children are being admitted, outermost first (internal-child lookup).
    ancestors: Vec<(BuilderObject, BuilderClass)>,
    /// Objects in the order their elements close (children before parents), for signal order.
    closed: Vec<BuilderObject>,
}

/// Sets one property through the class chain; the first class owning the name applies it.
fn set_class_property(
    class: &BuilderClass,
    object: &BuilderObject,
    context: &mut BuilderContext<'_>,
    name: &str,
    value: &str,
) -> Result<(), BuilderError> {
    for ancestor in class.ancestry() {
        if ancestor.set_property(object, context, name, value)? {
            return Ok(());
        }
    }
    Err(BuilderError::Unsupported(format!(
        "{} property {name}",
        class.name()
    )))
}

/// Reads one property as its UI text through the class chain.
fn get_class_property(class: &BuilderClass, object: &BuilderObject, name: &str) -> Option<String> {
    class
        .ancestry()
        .iter()
        .find_map(|ancestor| ancestor.get_property(object, name))
}

/// Watches one property through the most derived class that offers a watch for it.
fn watch_class_property(
    class: &BuilderClass,
    object: &BuilderObject,
    name: &str,
    callback: Rc<dyn Fn()>,
) -> Result<BuilderConnection, BuilderError> {
    for ancestor in class.ancestry() {
        if let Some(connection) = ancestor.watch_property(object, name, callback.clone())? {
            return Ok(connection);
        }
    }
    Err(BuilderError::Unsupported(format!(
        "{} property {name} notification",
        class.name()
    )))
}

impl Stage {
    fn builder(&self) -> Result<Builder, BuilderError> {
        self.builder
            .upgrade()
            .ok_or_else(|| BuilderError::Construction("builder released".into()))
    }

    fn lookup(&self, id: &str) -> Option<BuilderObject> {
        self.names
            .get(id)
            .or_else(|| self.published.get(id))
            .cloned()
    }

    fn class_for(&self, id: &str, object: &BuilderObject) -> Option<BuilderClass> {
        self.classes
            .get(id)
            .or_else(|| self.published_classes.get(id))
            .cloned()
            .or_else(|| BuilderClass::of_object(object))
    }

    /// Runs a class hook with object lookup; also returns an ID that was missing.
    fn hook<T>(&self, call: impl FnOnce(&mut BuilderContext<'_>) -> T) -> (T, Option<String>) {
        let lookup = |id: &str| self.lookup(id);
        let mut context = BuilderContext {
            lookup: &lookup,
            environment: &self.environment,
            missing: None,
            builder: self.builder.upgrade(),
        };
        let result = call(&mut context);
        (result, context.missing)
    }

    /// Applies one property; an object reference that is not built yet delays it to finish.
    fn apply_property(
        &mut self,
        object: &BuilderObject,
        class: &BuilderClass,
        name: &str,
        value: &str,
    ) -> Result<(), BuilderError> {
        let (result, missing) =
            self.hook(|context| set_class_property(class, object, context, name, value));
        match (result, missing) {
            (Err(_), Some(_)) => {
                self.delayed.push(DelayedProperty {
                    object: object.clone(),
                    class: class.clone(),
                    name: name.to_owned(),
                    value: value.to_owned(),
                });
                Ok(())
            }
            (result, _) => result,
        }
    }

    /// A named object of this addition or of the builder with the expected concrete class, as
    /// gtk_builder_get_object resolves a delayed object property.
    fn staged<T: WidgetObject + Clone>(&self, name: &str, what: &str) -> Result<T, BuilderError> {
        let object = self
            .lookup(name)
            .ok_or_else(|| invalid(&format!("unknown {what}"), name))?;
        object
            .widget_ref::<T>()
            .cloned()
            .ok_or_else(|| invalid(&format!("wrong class for {what}"), name))
    }

    /// Resolve deferred concrete references, then run custom tags, delayed properties and
    /// bindings in that order (gtkbuilderparser custom_finished, then _gtk_builder_finish).
    fn finish(&mut self) -> Result<(), BuilderError> {
        let mut groups = Vec::with_capacity(self.radio_groups.len());
        for (radio, name) in &self.radio_groups {
            groups.push((
                radio.clone(),
                self.staged::<RadioButton>(name, "radio group source")?,
            ));
        }
        for (radio, source) in groups {
            radio.join_group(Some(&source)).applied()?;
        }
        // GTK finalizes blocks in source order, visiting each prepended offset list.
        for (bar, offsets) in &self.level_offsets {
            for (name, value) in offsets.iter().rev() {
                bar.add_offset_value(Some(name), *value).applied()?;
            }
        }
        for (button, name) in &self.button_images {
            button
                .set_image(Some(&self.staged::<Image>(name, "Button image reference")?))
                .applied()?;
        }
        for (switcher, name) in &self.stack_switchers {
            let stack = self.staged::<Stack>(name, "switcher Stack reference")?;
            switcher.set_stack(Some(&stack)).applied()?;
        }
        self.radio_groups.clear();
        self.level_offsets.clear();
        self.button_images.clear();
        self.stack_switchers.clear();
        for tag in std::mem::take(&mut self.tags) {
            self.run_tag(&tag).0?;
        }
        for delayed in std::mem::take(&mut self.delayed) {
            let (result, _) = self.hook(|context| {
                set_class_property(
                    &delayed.class,
                    &delayed.object,
                    context,
                    &delayed.name,
                    &delayed.value,
                )
            });
            result?;
        }
        for binding in std::mem::take(&mut self.bindings) {
            self.bind(binding)?;
        }
        Ok(())
    }

    /// Runs a custom tag through the class chain; also returns an object ID it missed.
    fn run_tag(&self, tag: &PendingTag) -> (Result<(), BuilderError>, Option<String>) {
        for class in tag.class.ancestry() {
            let (handled, missing) = self.hook(|context| {
                class.custom_tag(&tag.object, context, tag.child.as_ref(), &tag.element)
            });
            match handled {
                Ok(true) => return (Ok(()), None),
                Ok(false) => {}
                Err(error) => return (Err(error), missing),
            }
        }
        let error = BuilderError::Unsupported(format!(
            "{} custom tag {}",
            tag.class.name(),
            tag.element.name
        ));
        (Err(error), None)
    }

    /// A custom tag runs when its element ends (custom_tag_end); one that names an object built
    /// later waits for the end of the definition (custom_finished).
    fn custom_tag(&mut self, tag: PendingTag) -> Result<(), BuilderError> {
        // GTK applies widget accelerators in parser_finished, once the toplevel exists.
        if tag.element.name == "accelerator" && tag.child.is_none() && tag.object.widget().is_some()
        {
            self.tags.push(tag);
            return Ok(());
        }
        match self.run_tag(&tag) {
            (Err(_), Some(_)) => {
                self.tags.push(tag);
                Ok(())
            }
            (result, _) => result,
        }
    }

    /// GBinding: copies the source property to the target (and back when bidirectional) on
    /// every notification; sync-create copies once now. Booleans invert on request.
    fn bind(&self, plan: BindingPlan) -> Result<(), BuilderError> {
        let source = self
            .lookup(&plan.source)
            .ok_or_else(|| invalid("unknown bind-source", &plan.source))?;
        let source_class = self
            .class_for(&plan.source, &source)
            .ok_or_else(|| invalid("bind-source class", &plan.source))?;
        if get_class_property(&source_class, &source, &plan.source_property).is_none() {
            return Err(invalid("unreadable bind-property", &plan.source_property));
        }
        let environment = Rc::new(self.environment.clone());
        let busy = Rc::new(Cell::new(false));
        let forward = binding_transfer(
            (&source, &source_class, &plan.source_property),
            (&plan.target, &plan.target_class, &plan.property),
            plan.flags,
            environment.clone(),
            busy.clone(),
        );
        if plan.flags.sync_create {
            forward()?;
        }
        let forward = Rc::new(move || drop(forward()));
        watch_class_property(&source_class, &source, &plan.source_property, forward)?;
        if plan.flags.bidirectional {
            let backward = binding_transfer(
                (&plan.target, &plan.target_class, &plan.property),
                (&source, &source_class, &plan.source_property),
                plan.flags,
                environment,
                busy,
            );
            let backward = Rc::new(move || drop(backward()));
            watch_class_property(&plan.target_class, &plan.target, &plan.property, backward)?;
        }
        Ok(())
    }

    fn select(
        &mut self,
        document: &Xml,
        index: usize,
        names: &BTreeSet<String>,
    ) -> Result<(), BuilderError> {
        let node = &document.nodes[index];
        let requested = node
            .attributes
            .get("id")
            .is_some_and(|id| names.contains(id));
        match (node.name.as_str(), requested) {
            ("object", true) => drop(self.construct(document, index)?),
            ("menu", true) => self.construct_menu(document, index)?,
            _ => {
                for child in &node.children {
                    self.select(document, *child, names)?;
                }
            }
        }
        Ok(())
    }

    /// Splits an object element into properties, bindings, children, signals and custom tags.
    fn object_parts<'a>(
        &self,
        document: &'a Xml,
        node: &'a Node,
        class: &BuilderClass,
    ) -> Result<ObjectParts<'a>, BuilderError> {
        let concrete = class.concrete();
        let ordered_parent = matches!(
            concrete,
            Some(Concrete::Notebook | Concrete::HeaderBar | Concrete::Window | Concrete::Stack)
        );
        let mut parts = ObjectParts::default();
        for child in &node.children {
            let child_node = &document.nodes[*child];
            match child_node.name.as_str() {
                "property" if ordered_parent && !parts.children.is_empty() => {
                    return Err(BuilderError::Unsupported(
                        "ordered parent properties after children".into(),
                    ));
                }
                "property" => read_property_node(child_node, &mut parts)?,
                "signal" => parts.signals.push(child_node),
                "child" => parts.children.push(child_node),
                "offsets" if concrete == Some(Concrete::LevelBar) => {
                    parts
                        .level_offsets
                        .push(read_level_offsets(document, child_node)?);
                }
                _ => parts.tags.push(*child),
            }
        }
        Ok(parts)
    }

    fn construct(&mut self, document: &Xml, index: usize) -> Result<BuilderObject, BuilderError> {
        let node = &document.nodes[index];
        attributes(node, &OBJECT_ATTRIBUTES)?;
        whitespace(node)?;
        let class = object_class(&self.builder()?, node)?;
        let id = node.attributes.get("id").cloned();
        if let Some(name) = &id {
            valid_name(name)?;
            // Only one definition must not repeat an ID; a published one is replaced (GTK).
            if self.names.contains_key(name) {
                return Err(BuilderError::DuplicateId(name.clone()));
            }
        }
        let parts = self.object_parts(document, node, &class)?;
        let object = match node.attributes.get("constructor") {
            Some(constructor) => {
                let object = self.construct_by(constructor, id.as_deref(), &class)?;
                if let Some(id) = &id {
                    self.names.insert(id.clone(), object.clone());
                    self.classes.insert(id.clone(), class.clone());
                }
                self.objects.push(object.clone());
                for (name, value) in &parts.properties {
                    self.apply_property(&object, &class, name, value)?;
                }
                object
            }
            None => {
                let tags: Vec<BuilderElement> = parts
                    .tags
                    .iter()
                    .map(|tag| BuilderElement::from_node(document, *tag))
                    .collect();
                self.instantiate(&class, id.as_deref(), &parts.properties, &tags)?
            }
        };
        if let Some(bar) = object.widget_ref::<LevelBar>() {
            self.level_offsets.extend(
                parts
                    .level_offsets
                    .iter()
                    .map(|offsets| (bar.clone(), offsets.clone())),
            );
        }
        self.populate(document, &object, &class, id, parts)?;
        self.closed.push(object.clone());
        Ok(object)
    }

    /// The constructor attribute: the named object's construct_child builds this object.
    fn construct_by(
        &mut self,
        constructor: &str,
        id: Option<&str>,
        class: &BuilderClass,
    ) -> Result<BuilderObject, BuilderError> {
        valid_name(constructor)?;
        let source = self
            .lookup(constructor)
            .ok_or_else(|| invalid("unknown constructor object", constructor))?;
        let source_class = self
            .class_for(constructor, &source)
            .ok_or_else(|| invalid("constructor class", constructor))?;
        let name = id.ok_or_else(|| BuilderError::Invalid("constructed object needs id".into()))?;
        for ancestor in source_class.ancestry() {
            if let Some(object) = ancestor.construct_child(&source, name)? {
                if !class.is_instance(&object) {
                    return Err(invalid("constructed object class", class.name()));
                }
                return Ok(object);
            }
        }
        Err(invalid("constructor cannot build", name))
    }

    /// Construct an object: the dedicated typed path for the concrete classes, else the class
    /// constructor with the construct-only properties; the rest apply in XML order.
    fn instantiate(
        &mut self,
        class: &BuilderClass,
        id: Option<&str>,
        properties: &[(String, String)],
        tags: &[BuilderElement],
    ) -> Result<BuilderObject, BuilderError> {
        let (object, applied) = match class.concrete() {
            Some(concrete) => {
                let (typed, rest): (Vec<_>, Vec<_>) = properties
                    .iter()
                    .cloned()
                    .partition(|(name, _)| supported_property(concrete, name));
                (BuilderObject::Widget(self.create(concrete, &typed)?), rest)
            }
            None => {
                let (object, _) = self.hook(|context| class.construct(context, properties, tags));
                let construct_only = class.construct_only();
                let rest = properties
                    .iter()
                    .filter(|(name, _)| !construct_only.contains(name))
                    .cloned()
                    .collect();
                (object?, rest)
            }
        };
        if let Some(id) = id {
            self.names.insert(id.to_owned(), object.clone());
            self.classes.insert(id.to_owned(), class.clone());
        }
        self.objects.push(object.clone());
        for (name, value) in &applied {
            self.apply_property(&object, class, name, value)?;
        }
        Ok(object)
    }

    /// Children, notebook placeholders, custom tags, signals and bindings of a built object.
    fn populate(
        &mut self,
        document: &Xml,
        object: &BuilderObject,
        class: &BuilderClass,
        id: Option<String>,
        parts: ObjectParts<'_>,
    ) -> Result<(), BuilderError> {
        let mut expander_slots = BTreeSet::new();
        let mut notebook_placeholders = Vec::new();
        self.ancestors.push((object.clone(), class.clone()));
        for child in parts.children {
            let added = self.add_child(
                document,
                object,
                class,
                child,
                &mut expander_slots,
                &mut notebook_placeholders,
            );
            if added.is_err() {
                self.ancestors.pop();
            }
            added?;
        }
        self.ancestors.pop();
        if let Some(notebook) = object.widget_ref::<Notebook>() {
            for (page_id, placeholder) in &notebook_placeholders {
                if notebook
                    .tab_label(*page_id)
                    .map_err(construction)?
                    .shares_object_with(placeholder)
                {
                    return Err(BuilderError::Unsupported(
                        "notebook automatic default tab label; supply a tab child or tab-label packing"
                            .into(),
                    ));
                }
            }
        }
        for tag in parts.tags {
            self.custom_tag(PendingTag {
                object: object.clone(),
                class: class.clone(),
                child: None,
                element: BuilderElement::from_node(document, tag),
            })?;
        }
        for node in parts.signals {
            self.plan_signal(object, class, id.as_deref(), node)?;
        }
        for (property, source, source_property, flags) in parts.bindings {
            self.bindings.push(BindingPlan {
                target: object.clone(),
                target_class: class.clone(),
                property,
                source,
                source_property,
                flags,
            });
        }
        Ok(())
    }

    /// Validates a signal element against the class and records its pending descriptor.
    fn plan_signal(
        &mut self,
        object: &BuilderObject,
        class: &BuilderClass,
        id: Option<&str>,
        node: &Node,
    ) -> Result<(), BuilderError> {
        attributes(
            node,
            &[
                "name",
                "handler",
                "after",
                "swapped",
                "object",
                "last_modification_time",
            ],
        )?;
        empty(node)?;
        let flag = |name: &str| {
            node.attributes
                .get(name)
                .map(|value| builder_boolean(value))
                .transpose()
        };
        let name = required(node, "name")?;
        let handler = required(node, "handler")?;
        valid_name(name)?;
        valid_name(handler)?;
        let name = canonical_signal_name(name);
        let after = flag("after")?.unwrap_or(false);
        let route = signal_route(object, class, &name, after)?;
        let connect_object = node.attributes.get("object").cloned();
        if let Some(name) = &connect_object {
            valid_name(name)?;
        }
        // GTK: swapped defaults to true when an object attribute names user data.
        let swapped = flag("swapped")?.unwrap_or(connect_object.is_some());
        self.signals.push(SignalPlan {
            object: object.clone(),
            object_id: id.map(str::to_owned),
            signal: name,
            handler: handler.to_owned(),
            route,
            after,
            swapped,
            connect_object,
        });
        Ok(())
    }

    /// Admit one child element: a placeholder is skipped, an internal child is configured in
    /// place, and a new object goes to the concrete slot code or the class add_child chain.
    fn add_child(
        &mut self,
        document: &Xml,
        object: &BuilderObject,
        class: &BuilderClass,
        node: &Node,
        expander_slots: &mut BTreeSet<usize>,
        notebook_placeholders: &mut Vec<(crate::notebook::NotebookPageId, OwnedWidget)>,
    ) -> Result<(), BuilderError> {
        attributes(node, &["type", "internal-child"])?;
        whitespace(node)?;
        let items: Vec<&Node> = node
            .children
            .iter()
            .map(|index| &document.nodes[*index])
            .collect();
        if items.iter().all(|item| item.name == "placeholder") {
            return items.iter().try_for_each(|item| empty(item));
        }
        if let Some(name) = node.attributes.get("internal-child") {
            return self.add_internal_child(document, object, class, node, name);
        }
        let typed_parent = class.concrete().is_some() && object.widget().is_some();
        let custom_child_tags = items
            .iter()
            .any(|item| !matches!(item.name.as_str(), "object" | "packing"));
        if typed_parent && !custom_child_tags && typed_slots(object) {
            let widget = object.widget().expect("typed parent widget").clone();
            return self.add_typed_child(
                document,
                &widget,
                class.name(),
                node,
                expander_slots,
                notebook_placeholders,
            );
        }
        let mut child = None;
        let mut packing = None;
        let mut tags = Vec::new();
        for index in &node.children {
            let item = &document.nodes[*index];
            match item.name.as_str() {
                "object" if child.is_none() => child = Some(self.construct(document, *index)?),
                "packing" if packing.is_none() => packing = Some(read_packing(document, item)?),
                "object" | "packing" => {
                    return Err(BuilderError::Invalid(
                        "child needs exactly one object and optional packing".into(),
                    ));
                }
                _ => tags.push(*index),
            }
        }
        let child = child.ok_or_else(|| BuilderError::Invalid("child without object".into()))?;
        let packing = packing.unwrap_or_default();
        let kind = node.attributes.get("type").map(String::as_str);
        self.add_class_child(object, class, &child, kind, &packing)?;
        for tag in tags {
            self.custom_tag(PendingTag {
                object: object.clone(),
                class: class.clone(),
                child: Some(child.clone()),
                element: BuilderElement::from_node(document, tag),
            })?;
        }
        Ok(())
    }

    /// The class add_child chain: the most derived class that admits the child wins.
    fn add_class_child(
        &self,
        parent: &BuilderObject,
        class: &BuilderClass,
        child: &BuilderObject,
        kind: Option<&str>,
        packing: &[(String, String)],
    ) -> Result<(), BuilderError> {
        let request = BuilderChild {
            object: child,
            kind,
            packing,
        };
        for ancestor in class.ancestry() {
            let (added, _) = self.hook(|context| ancestor.add_child(parent, context, &request));
            if added? {
                return Ok(());
            }
        }
        Err(BuilderError::Unsupported(format!(
            "children of {}",
            class.name()
        )))
    }

    /// An internal child comes from the parent, else the nearest enclosing object having it
    /// (gtk_builder_get_internal_child); its packing applies in the container that holds it.
    fn add_internal_child(
        &mut self,
        document: &Xml,
        parent: &BuilderObject,
        class: &BuilderClass,
        node: &Node,
        name: &str,
    ) -> Result<(), BuilderError> {
        valid_name(name)?;
        let (index, packing) = internal_child_parts(document, node)?;
        let child = internal_child(parent, class, name)
            .or_else(|| {
                self.ancestors
                    .iter()
                    .rev()
                    .find_map(|(object, class)| internal_child(object, class, name))
            })
            .ok_or_else(|| invalid("missing internal child", name))?;
        self.configure(document, index, &child)?;
        crate::builder_classes::internal_child_packing(&child, &packing)
    }

    /// Runs build with object as the innermost enclosing object of internal-child lookups.
    fn enclosed<T>(
        &mut self,
        object: &BuilderObject,
        class: &BuilderClass,
        build: impl FnOnce(&mut Self) -> Result<T, BuilderError>,
    ) -> Result<T, BuilderError> {
        self.ancestors.push((object.clone(), class.clone()));
        let built = build(self);
        self.ancestors.pop();
        built
    }

    /// Applies an object element to an existing object (internal and template children).
    fn configure(
        &mut self,
        document: &Xml,
        index: usize,
        object: &BuilderObject,
    ) -> Result<(), BuilderError> {
        let node = &document.nodes[index];
        if node.name != "object" {
            return Err(BuilderError::Invalid(
                "child needs an object element".into(),
            ));
        }
        attributes(node, &["class", "id", "type-func"])?;
        whitespace(node)?;
        // GTK sets an internal child's properties by its actual type, not the declared class.
        let declared = object_class(&self.builder()?, node)?;
        let class = if declared.is_instance(object) {
            declared
        } else {
            BuilderClass::of_object(object)
                .ok_or_else(|| invalid("internal child class", declared.name()))?
        };
        let id = node.attributes.get("id").cloned();
        if let Some(id) = &id {
            valid_name(id)?;
            if self.names.contains_key(id) {
                return Err(BuilderError::DuplicateId(id.clone()));
            }
            self.names.insert(id.clone(), object.clone());
            self.classes.insert(id.clone(), class.clone());
            self.objects.push(object.clone());
        }
        let parts = self.object_parts(document, node, &class)?;
        for (name, value) in &parts.properties {
            self.apply_property(object, &class, name, value)?;
        }
        self.populate(document, object, &class, id, parts)?;
        self.closed.push(object.clone());
        Ok(())
    }

    /// The menu element: a GMenu model (ApplicationMenu) whose sections and submenus with an id
    /// are objects too (gtkbuilder-menus.c).
    fn construct_menu(&mut self, document: &Xml, index: usize) -> Result<(), BuilderError> {
        let node = &document.nodes[index];
        attributes(node, &["id", "domain"])?;
        let id = required(node, "id")?.to_owned();
        valid_name(&id)?;
        whitespace(node)?;
        let items: Vec<&Node> = node
            .children
            .iter()
            .map(|index| &document.nodes[*index])
            .collect();
        let entries = self.menu_entries(document, &items)?;
        let menu = crate::application::ApplicationMenu::from_entries(Some(&id), entries)
            .map_err(construction)?;
        self.add_menu_object(&id, menu)
    }

    fn add_menu_object(
        &mut self,
        id: &str,
        menu: crate::application::ApplicationMenu,
    ) -> Result<(), BuilderError> {
        if self.names.contains_key(id) {
            return Err(BuilderError::DuplicateId(id.to_owned()));
        }
        let object = BuilderObject::new(menu);
        self.names.insert(id.to_owned(), object.clone());
        if let Some(class) = BuilderClass::builtin("GMenu") {
            self.classes.insert(id.to_owned(), class);
        }
        self.objects.push(object);
        Ok(())
    }

    /// Entries of a menu, section or submenu element: items, sections and submenus.
    fn menu_entries(
        &mut self,
        document: &Xml,
        items: &[&Node],
    ) -> Result<Vec<crate::application::ApplicationMenuEntry>, BuilderError> {
        let mut entries = Vec::with_capacity(items.len());
        for item in items {
            entries.push(match item.name.as_str() {
                "item" => self.menu_item(document, item)?,
                "section" | "submenu" => {
                    attributes(item, &["id"])?;
                    whitespace(item)?;
                    let (fields, links): (Vec<&Node>, Vec<&Node>) = item
                        .children
                        .iter()
                        .map(|index| &document.nodes[*index])
                        .partition(|child| child.name == "attribute");
                    let id = item.attributes.get("id").map(String::as_str);
                    let model = self.nested_menu(document, &links, id)?;
                    let fields = menu_attributes(&fields)?;
                    if item.name == "section" {
                        fields.section(model)
                    } else {
                        fields.entry(Some(model))?
                    }
                }
                other => {
                    return Err(BuilderError::Unsupported(format!("menu element {other}")));
                }
            });
        }
        Ok(entries)
    }

    /// A section or submenu model; one with an id is also published as an object.
    fn nested_menu(
        &mut self,
        document: &Xml,
        items: &[&Node],
        id: Option<&str>,
    ) -> Result<crate::application::ApplicationMenu, BuilderError> {
        let entries = self.menu_entries(document, items)?;
        let model =
            crate::application::ApplicationMenu::from_entries(id, entries).map_err(construction)?;
        if let Some(id) = id {
            valid_name(id)?;
            self.add_menu_object(id, model.clone())?;
        }
        Ok(model)
    }

    /// An item element: attributes plus optional submenu or section links.
    fn menu_item(
        &mut self,
        document: &Xml,
        item: &Node,
    ) -> Result<crate::application::ApplicationMenuEntry, BuilderError> {
        attributes(item, &["id"])?;
        whitespace(item)?;
        let mut fields = Vec::new();
        let mut link = None;
        for index in &item.children {
            let child = &document.nodes[*index];
            match child.name.as_str() {
                "attribute" => fields.push(child),
                "link" => {
                    attributes(child, &["name", "id"])?;
                    whitespace(child)?;
                    let name = required(child, "name")?;
                    let items: Vec<&Node> = child
                        .children
                        .iter()
                        .map(|index| &document.nodes[*index])
                        .collect();
                    let id = child.attributes.get("id").map(String::as_str);
                    let model = self.nested_menu(document, &items, id)?;
                    if link.replace((name.to_owned(), model)).is_some() {
                        return Err(BuilderError::Unsupported("second menu item link".into()));
                    }
                }
                other => {
                    return Err(BuilderError::Unsupported(format!(
                        "menu item element {other}"
                    )));
                }
            }
        }
        let fields = menu_attributes(&fields)?;
        match link {
            Some((name, model)) if name == "section" => Ok(fields.section(model)),
            Some((name, model)) if name == "submenu" => fields.entry(Some(model)),
            Some((name, _)) => Err(BuilderError::Unsupported(format!("menu link {name}"))),
            None => fields.entry(None),
        }
    }

    /// The group property: a built source joins now, a later one when the definition ends.
    fn radio_group(&mut self, radio: &RadioButton, source: &str) -> Result<(), BuilderError> {
        valid_name(source)?;
        if self.lookup(source).is_some() {
            let source = self.staged::<RadioButton>(source, "radio group source")?;
            radio.join_group(Some(&source)).applied()
        } else {
            self.radio_groups.push((radio.clone(), source.to_owned()));
            Ok(())
        }
    }

    /// Create one concrete object. Interacting setters run in XML order with base properties;
    /// other classes use a fixed setter order, then XML-ordered base properties.
    fn create(
        &mut self,
        class: Concrete,
        properties: &[(String, String)],
    ) -> Result<OwnedWidget, BuilderError> {
        let get = |name: &str| {
            properties
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, v)| v.as_str())
        };
        let object = match class {
            Concrete::Label => {
                let label = Label::new("");
                in_order(properties, label.widget(), |name, value| {
                    set_label_text_property(&label, name, value).map(drop)
                })?;
                OwnedWidget::new(label)
            }
            Concrete::Image => {
                let image = Image::new();
                in_order(properties, &image.widget(), |name, value| match name {
                    "pixel-size" => image.set_pixel_size(numeric::<i32>(value)?).applied(),
                    _ => {
                        let options = PngDecodeOptions {
                            unmarked_profile: Some(RgbProfile::Srgb),
                            ..PngDecodeOptions::default()
                        };
                        image
                            .set_from_file(Some(Path::new(value)), options)
                            .applied()
                    }
                })?;
                OwnedWidget::new(image)
            }
            Concrete::Button => {
                let button = Button::new_empty();
                if get("label").is_none() {
                    button.set_caption_visible(false).applied()?;
                }
                let images = &mut self.button_images;
                in_order(properties, button.widget(), |name, value| match name {
                    "label" => button.set_label(value).applied(),
                    "use-underline" => button.set_use_underline(builder_boolean(value)?).applied(),
                    "xalign" => button.set_xalign(unit_fraction(value, "xalign")?).applied(),
                    "yalign" => button.set_yalign(unit_fraction(value, "yalign")?).applied(),
                    "relief" => button.set_relief(button_relief(value)?).applied(),
                    "image-position" => button
                        .set_image_position(button_image_position(value)?)
                        .applied(),
                    "always-show-image" => button
                        .set_always_show_image(builder_boolean(value)?)
                        .applied(),
                    _ => {
                        valid_name(value.trim())?;
                        images.push((button.clone(), value.trim().to_owned()));
                        Ok(())
                    }
                })?;
                OwnedWidget::new(button)
            }
            Concrete::Calendar => {
                let context = self.calendar.ok_or_else(|| {
                    BuilderError::Unsupported(
                        "Calendar requires an explicit BuilderCalendarContext".into(),
                    )
                })?;
                let calendar =
                    Calendar::with_date(context.date, context.week_start).map_err(construction)?;
                in_order(properties, &calendar.widget(), |name, value| {
                    let date = calendar.snapshot().date;
                    match name {
                        "year" => calendar.select_month(date.month, numeric::<u32>(value)?),
                        "month" => calendar.select_month(numeric::<u32>(value)?, date.year),
                        "day" => calendar.select_day(numeric::<u32>(value)?),
                        "detail-width-chars" | "detail-height-rows" => calendar.set_property(
                            name,
                            CalendarPropertyValue::Number(calendar_detail_size(value)?),
                        ),
                        _ => calendar.set_property(
                            name,
                            CalendarPropertyValue::Bool(builder_boolean(value)?),
                        ),
                    }
                    .applied()
                })?;
                OwnedWidget::new(calendar)
            }
            Concrete::LinkButton => {
                let link = LinkButton::new_with_label("", Some("")).map_err(construction)?;
                in_order(properties, link.widget(), |name, value| match name {
                    "label" => link.button().set_label(value).applied(),
                    "uri" => link
                        .set_property(
                            LinkButtonProperty::Uri,
                            LinkButtonPropertyValue::Uri(Some(std::sync::Arc::from(value))),
                        )
                        .applied(),
                    _ => link
                        .set_property(
                            LinkButtonProperty::Visited,
                            LinkButtonPropertyValue::Visited(builder_boolean(value)?),
                        )
                        .applied(),
                })?;
                OwnedWidget::new(link)
            }
            Concrete::SearchBar => {
                // UI construction supplies no symbolic icon or caption service; applications
                // may configure the close Button after publication.
                let bar = SearchBar::new().map_err(construction)?;
                in_order(properties, &bar.widget(), |name, value| match name {
                    "search-mode-enabled" => bar.set_search_mode(builder_boolean(value)?).applied(),
                    _ => bar.set_show_close_button(builder_boolean(value)?).applied(),
                })?;
                OwnedWidget::new(bar)
            }
            Concrete::Revealer => {
                let mut initial = RevealerProperties::default();
                if let Some(value) = get("transition-type") {
                    initial.transition_type = revealer_transition(value)?;
                }
                if let Some(value) = get("transition-duration") {
                    initial.transition_duration_ms = numeric::<u32>(value)?;
                }
                if let Some(value) = get("reveal-child") {
                    initial.reveal_child = builder_boolean(value)?;
                }
                OwnedWidget::new(Revealer::with_properties(initial))
            }
            Concrete::Stack => {
                let stack = Stack::new();
                in_order(properties, &stack.widget(), |name, value| {
                    let kind = StackProperty::from_name(name).expect("admitted Stack property");
                    let value = match kind {
                        StackProperty::TransitionDuration => {
                            StackPropertyValue::Milliseconds(numeric::<u32>(value)?)
                        }
                        StackProperty::TransitionType => {
                            StackPropertyValue::Transition(stack_transition(value)?)
                        }
                        _ => StackPropertyValue::Boolean(builder_boolean(value)?),
                    };
                    stack.set_property(kind, value).applied()
                })?;
                OwnedWidget::new(stack)
            }
            Concrete::StackSwitcher => {
                let switcher = StackSwitcher::new().map_err(construction)?;
                let switchers = &mut self.stack_switchers;
                in_order(properties, &switcher.widget(), |name, value| match name {
                    "icon-size" => switcher.set_icon_size(numeric::<i32>(value)?).applied(),
                    _ if value.trim().is_empty() => Ok(()),
                    _ => {
                        valid_name(value.trim())?;
                        switchers.push((switcher.clone(), value.trim().to_owned()));
                        Ok(())
                    }
                })?;
                OwnedWidget::new(switcher)
            }
            Concrete::Entry => {
                let entry = Entry::new("").map_err(construction)?;
                in_order(properties, &entry.widget(), |name, value| match name {
                    "text" => entry.set_text(value).applied(),
                    "editable" => {
                        entry.editable().set_editable(builder_boolean(value)?);
                        Ok(())
                    }
                    "max-length" => {
                        let maximum = numeric::<i32>(value)?;
                        if !(0..=MAX_EDITABLE_CHARACTERS as i32).contains(&maximum) {
                            return Err(BuilderError::Invalid(
                                "Entry max-length outside property domain".into(),
                            ));
                        }
                        entry.set_max_length(maximum).applied()
                    }
                    "truncate-multiline" => entry
                        .set_truncate_multiline(builder_boolean(value)?)
                        .applied(),
                    "overwrite-mode" => entry.set_overwrite_mode(builder_boolean(value)?).applied(),
                    "activates-default" => entry
                        .set_activates_default(builder_boolean(value)?)
                        .applied(),
                    "placeholder-text" => entry.set_placeholder_text(Some(value)).applied(),
                    "xalign" => entry
                        .set_alignment(unit_fraction(value, "xalign")?)
                        .applied(),
                    "width-chars" => entry
                        .set_width_chars(character_width_selector(value, name)?)
                        .applied(),
                    "max-width-chars" => entry
                        .set_max_width_chars(character_width_selector(value, name)?)
                        .applied(),
                    "has-frame" => entry.set_has_frame(builder_boolean(value)?).applied(),
                    "caps-lock-warning" => entry
                        .set_caps_lock_warning(builder_boolean(value)?)
                        .applied(),
                    "input-purpose" => entry.set_input_purpose(input_purpose(value)?).applied(),
                    "input-hints" => entry.set_input_hints(input_hints(value)?).applied(),
                    "progress-fraction" => entry
                        .set_progress_fraction(unit_fraction(value, name)?)
                        .applied(),
                    "progress-pulse-step" => entry
                        .set_progress_pulse_step(unit_fraction(value, name)?)
                        .applied(),
                    "visibility" => entry.set_visibility(builder_boolean(value)?).applied(),
                    "invisible-char" => entry.set_invisible_char(mask_character(value)?).applied(),
                    _ if builder_boolean(value)? => entry
                        .set_invisible_char(entry.get_invisible_char())
                        .applied(),
                    _ => entry.unset_invisible_char().applied(),
                })?;
                OwnedWidget::new(entry)
            }
            Concrete::Window => {
                let window = Window::new();
                in_order(properties, &window.widget(), |name, value| match name {
                    "title" => window.set_title(Some(value)).applied(),
                    "default-width" => window.set_default_width(numeric::<i32>(value)?).applied(),
                    "default-height" => window.set_default_height(numeric::<i32>(value)?).applied(),
                    "resizable" => window.set_resizable(builder_boolean(value)?).applied(),
                    "deletable" => window.set_deletable(builder_boolean(value)?).applied(),
                    _ => window.set_accept_focus(builder_boolean(value)?).applied(),
                })?;
                OwnedWidget::new(window)
            }
            Concrete::HeaderBar => {
                let bar = HeaderBar::new().map_err(construction)?;
                in_order(properties, &bar.widget(), |name, value| match name {
                    "title" => bar.set_title(Some(value)).applied(),
                    "subtitle" => bar.set_subtitle(Some(value)).applied(),
                    "has-subtitle" => bar.set_has_subtitle(builder_boolean(value)?).applied(),
                    "spacing" => bar.set_spacing(numeric::<u32>(value)?).applied(),
                    "show-close-button" => {
                        bar.set_show_close_button(builder_boolean(value)?).applied()
                    }
                    "decoration-layout" => bar.set_decoration_layout(Some(value)).applied(),
                    _ => bar
                        .set_decoration_layout_set(builder_boolean(value)?)
                        .applied(),
                })?;
                OwnedWidget::new(bar)
            }
            Concrete::Notebook => {
                let notebook = Notebook::new();
                in_order(properties, &notebook.widget(), |name, value| match name {
                    "show-tabs" => notebook.set_show_tabs(builder_boolean(value)?).applied(),
                    "show-border" => notebook.set_show_border(builder_boolean(value)?).applied(),
                    "tab-pos" => notebook
                        .set_tab_position(notebook_position(value)?)
                        .applied(),
                    "page" => notebook.set_current_page(notebook_index(value)?).applied(),
                    "scrollable" => notebook.set_scrollable(builder_boolean(value)?).applied(),
                    _ => notebook.set_border_width(numeric::<u16>(value)?).applied(),
                })?;
                OwnedWidget::new(notebook)
            }
            // Active/state and bounds/value/mode setters interact; they keep XML order.
            Concrete::Switch => {
                let switch = Switch::new();
                in_order(properties, &switch.widget(), |name, value| match name {
                    "active" => switch.set_active(builder_boolean(value)?).applied(),
                    _ => switch.set_state(builder_boolean(value)?).applied(),
                })?;
                OwnedWidget::new(switch)
            }
            Concrete::LevelBar => {
                let bar = LevelBar::new();
                in_order(properties, &bar.widget(), |name, value| match name {
                    "value" => bar.set_value(level_bar_number(value)?).applied(),
                    "min-value" => bar.set_min_value(level_bar_number(value)?).applied(),
                    "max-value" => bar.set_max_value(level_bar_number(value)?).applied(),
                    "mode" => bar.set_mode(level_bar_mode(value)?).applied(),
                    "orientation" => bar.set_orientation(orientation(value)?).applied(),
                    _ => bar.set_inverted(builder_boolean(value)?).applied(),
                })?;
                OwnedWidget::new(bar)
            }
            Concrete::RadioButton => {
                let radio = RadioButton::new(get("label").unwrap_or(""));
                if let Some(value) = get("inconsistent") {
                    radio.set_inconsistent(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("draw-indicator") {
                    radio
                        .set_draw_indicator(builder_boolean(value)?)
                        .applied()?;
                }
                for (name, value) in properties {
                    match name.as_str() {
                        "group" => self.radio_group(&radio, value)?,
                        "active" => radio.set_active(builder_boolean(value)?).applied()?,
                        _ => {}
                    }
                }
                OwnedWidget::new(radio)
            }
            Concrete::ToggleButton => {
                let button = ToggleButton::new(get("label").unwrap_or(""));
                if let Some(value) = get("active") {
                    button.set_active(builder_boolean(value)?).applied()?;
                }
                OwnedWidget::new(button)
            }
            Concrete::CheckButton => {
                let check = CheckButton::new(get("label").unwrap_or(""));
                if let Some(value) = get("active") {
                    check.set_active(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("inconsistent") {
                    check.set_inconsistent(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("draw-indicator") {
                    check
                        .set_draw_indicator(builder_boolean(value)?)
                        .applied()?;
                }
                OwnedWidget::new(check)
            }
            Concrete::ProgressBar => {
                let progress = ProgressBar::new();
                let values = [
                    get("fraction")
                        .map(|v| unit_fraction(v, "fraction").map(ProgressBarValue::Fraction)),
                    get("pulse-step")
                        .map(|v| unit_fraction(v, "pulse-step").map(ProgressBarValue::PulseStep)),
                    get("text").map(|v| Ok(ProgressBarValue::Text(Some(v.to_owned())))),
                    get("show-text").map(|v| builder_boolean(v).map(ProgressBarValue::ShowText)),
                    get("ellipsize").map(|v| ellipsize(v).map(ProgressBarValue::Ellipsize)),
                    get("inverted").map(|v| builder_boolean(v).map(ProgressBarValue::Inverted)),
                    get("orientation").map(|v| orientation(v).map(ProgressBarValue::Orientation)),
                ];
                for value in values.into_iter().flatten() {
                    progress.set_property(value?).applied()?;
                }
                OwnedWidget::new(progress)
            }
            Concrete::Separator => {
                let axis = get("orientation").map(orientation).transpose()?;
                OwnedWidget::new(Separator::new(axis.unwrap_or(BoxOrientation::Horizontal)))
            }
            Concrete::Spinner => {
                let spinner = Spinner::new();
                if let Some(value) = get("active") {
                    spinner
                        .set_active_property(builder_boolean(value)?)
                        .applied()?;
                }
                OwnedWidget::new(spinner)
            }
            Concrete::Expander => {
                let expander = Expander::new(get("label")).map_err(construction)?;
                if let Some(value) = get("use-underline") {
                    expander
                        .set_use_underline(builder_boolean(value)?)
                        .applied()?;
                }
                if let Some(value) = get("use-markup") {
                    expander.set_use_markup(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("expanded") {
                    expander.set_expanded(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("spacing") {
                    expander.set_spacing(numeric::<u32>(value)?).applied()?;
                }
                if let Some(value) = get("label-fill") {
                    expander.set_label_fill(builder_boolean(value)?).applied()?;
                }
                if let Some(value) = get("resize-toplevel") {
                    expander
                        .set_resize_toplevel(builder_boolean(value)?)
                        .applied()?;
                }
                OwnedWidget::new(expander)
            }
            Concrete::Box => {
                let axis = get("orientation").map(orientation).transpose()?;
                let spacing = get("spacing").map(numeric::<i16>).transpose()?.unwrap_or(0);
                if spacing < 0 {
                    return Err(BuilderError::Invalid("negative box spacing".into()));
                }
                let container = WidgetBox::new(axis.unwrap_or(BoxOrientation::Horizontal), spacing);
                if let Some(value) = get("homogeneous") {
                    container
                        .set_homogeneous(builder_boolean(value)?)
                        .applied()?;
                }
                OwnedWidget::new(container)
            }
            Concrete::Fixed => {
                let fixed = Fixed::new();
                if let Some(value) = get("border-width") {
                    fixed.set_border_width(numeric::<u16>(value)?).applied()?;
                }
                OwnedWidget::new(fixed)
            }
            Concrete::Overlay => {
                let overlay = Overlay::new();
                if let Some(value) = get("border-width") {
                    overlay.set_border_width(numeric::<u16>(value)?).applied()?;
                }
                OwnedWidget::new(overlay)
            }
            Concrete::EventBox => {
                let event_box = EventBox::new();
                if let Some(value) = get("visible-window") {
                    event_box
                        .set_visible_window(builder_boolean(value)?)
                        .applied()?;
                }
                if let Some(value) = get("above-child") {
                    event_box
                        .set_above_child(builder_boolean(value)?)
                        .applied()?;
                }
                OwnedWidget::new(event_box)
            }
            Concrete::DrawingArea => {
                let area = DrawingArea::new();
                let unset = crate::widget_layout::UNSET_WIDGET_SIZE_REQUEST;
                let width = get("width-request")
                    .map(numeric::<i32>)
                    .transpose()?
                    .unwrap_or(unset);
                let height = get("height-request")
                    .map(numeric::<i32>)
                    .transpose()?
                    .unwrap_or(unset);
                area.widget().set_size_request(width, height).applied()?;
                OwnedWidget::new(area)
            }
        };
        let applied_in_order = matches!(
            class,
            Concrete::Label
                | Concrete::Image
                | Concrete::Button
                | Concrete::Calendar
                | Concrete::LinkButton
                | Concrete::SearchBar
                | Concrete::Stack
                | Concrete::StackSwitcher
                | Concrete::Entry
                | Concrete::Notebook
                | Concrete::HeaderBar
                | Concrete::Window
                | Concrete::Switch
                | Concrete::LevelBar
        );
        if !applied_in_order {
            for (name, value) in properties {
                apply_base_property(&object.widget_state(), name, value)?;
            }
        }
        Ok(object)
    }

    /// Admit one child element with its optional packing into a concrete container slot.
    fn add_typed_child(
        &mut self,
        document: &Xml,
        object: &OwnedWidget,
        class: &str,
        node: &Node,
        expander_slots: &mut BTreeSet<usize>,
        notebook_placeholders: &mut Vec<(crate::notebook::NotebookPageId, OwnedWidget)>,
    ) -> Result<(), BuilderError> {
        let typed_container = object.downcast_ref::<Expander>().is_some()
            || object.downcast_ref::<WidgetBox>().is_some()
            || object.downcast_ref::<Overlay>().is_some()
            || object.downcast_ref::<Notebook>().is_some()
            || object.downcast_ref::<Window>().is_some()
            || object.downcast_ref::<HeaderBar>().is_some();
        if typed_container {
            attributes(node, &["type"])?;
        } else {
            attributes(node, &[])?;
            if object.downcast_ref::<Fixed>().is_none()
                && object.downcast_ref::<EventBox>().is_none()
                && object.downcast_ref::<SearchBar>().is_none()
                && object.downcast_ref::<Revealer>().is_none()
                && object.downcast_ref::<Stack>().is_none()
            {
                return Err(BuilderError::Unsupported(format!("children of {class}")));
            }
        }
        let kind = node.attributes.get("type").map(String::as_str);
        whitespace(node)?;
        let mut child_object = None;
        let mut packing = None;
        for item in &node.children {
            let item_node = &document.nodes[*item];
            match item_node.name.as_str() {
                "object" if child_object.is_none() => {
                    let child = self.construct(document, *item)?;
                    let widget = child
                        .widget()
                        .cloned()
                        .ok_or_else(|| BuilderError::Invalid("child is not a widget".into()))?;
                    child_object = Some(widget);
                }
                "packing" if packing.is_none() => {
                    attributes(item_node, &[])?;
                    whitespace(item_node)?;
                    let mut properties = Vec::new();
                    for property in &item_node.children {
                        let property = &document.nodes[*property];
                        if property.name != "property" {
                            return Err(BuilderError::Unsupported(format!(
                                "packing element {}",
                                property.name
                            )));
                        }
                        read_property(property, &mut properties)?;
                    }
                    packing = Some(properties);
                }
                _ => {
                    return Err(BuilderError::Invalid(
                        "child needs exactly one object and optional packing".into(),
                    ));
                }
            }
        }
        let child =
            child_object.ok_or_else(|| BuilderError::Invalid("child without object".into()))?;
        let has_packing = packing.is_some();
        let packing = packing.unwrap_or_default();
        let unpacked = |container: &str| {
            if has_packing {
                Err(BuilderError::Unsupported(format!(
                    "{container} child packing"
                )))
            } else {
                Ok(())
            }
        };
        if let Some(window) = object.downcast_ref::<Window>() {
            unpacked("window")?;
            let slot = child_kind(
                kind,
                "window",
                &[
                    (None, WindowSlot::Content),
                    (Some("titlebar"), WindowSlot::Titlebar),
                ],
            )?;
            if window.snapshot().child(slot).is_some() {
                return Err(BuilderError::Invalid("duplicate window child slot".into()));
            }
            return match slot {
                WindowSlot::Titlebar => window.set_titlebar(Some(&child)).applied(),
                WindowSlot::Content => window.set_child(Some(&child)).applied(),
            };
        }
        if let Some(bar) = object.downcast_ref::<HeaderBar>() {
            let title = child_kind(kind, "header bar", &[(None, false), (Some("title"), true)])?;
            let mut operations = Vec::with_capacity(packing.len());
            for (name, value) in &packing {
                operations.push(match name.as_str() {
                    "pack-type" => HeaderBarPacking::Pack(header_bar_pack(value)?),
                    "position" => HeaderBarPacking::Position(numeric::<i32>(value)?),
                    _ => {
                        return Err(BuilderError::Unsupported(format!(
                            "header bar packing property {name}"
                        )));
                    }
                });
            }
            if title {
                if bar.custom_title().is_some() {
                    return Err(BuilderError::Invalid(
                        "duplicate header custom-title child".into(),
                    ));
                }
                return bar.set_custom_title(Some(&child)).applied();
            }
            let id = bar.pack_start(&child).map_err(construction)?;
            for operation in operations {
                match operation {
                    HeaderBarPacking::Pack(pack) => bar.set_child_pack(id, pack).applied()?,
                    HeaderBarPacking::Position(position) => {
                        bar.reorder_child(id, position).applied()?
                    }
                }
            }
            return Ok(());
        }
        if let Some(expander) = object.downcast_ref::<Expander>() {
            unpacked("expander")?;
            let slot = child_kind(
                kind,
                "expander",
                &[
                    (None, ExpanderSlot::Content),
                    (Some("label"), ExpanderSlot::Label),
                ],
            )?;
            if !expander_slots.insert(usize::from(matches!(slot, ExpanderSlot::Label))) {
                return Err(BuilderError::Invalid(
                    "duplicate expander child slot".into(),
                ));
            }
            return expander.set_child(slot, Some(child)).applied();
        }
        if let Some(event_box) = object.downcast_ref::<EventBox>() {
            unpacked("event box")?;
            return event_box.add(&child).applied();
        }
        if let Some(revealer) = object.downcast_ref::<Revealer>() {
            unpacked("revealer")?;
            if revealer.child().is_some() {
                return Err(BuilderError::Invalid("duplicate revealer child".into()));
            }
            return revealer.set_child(Some(child)).applied();
        }
        if let Some(bar) = object.downcast_ref::<SearchBar>() {
            unpacked("search bar")?;
            return bar.add(&child).applied();
        }
        if let Some(stack) = object.downcast_ref::<Stack>() {
            let mut operations = Vec::with_capacity(packing.len());
            for (name, value) in &packing {
                let property = StackChildProperty::from_name(name).ok_or_else(|| {
                    BuilderError::Unsupported(format!("stack packing property {name}"))
                })?;
                operations.push((
                    property,
                    match property {
                        StackChildProperty::Name
                        | StackChildProperty::Title
                        | StackChildProperty::IconName => {
                            StackChildPropertyValue::Text(Some(value.clone()))
                        }
                        StackChildProperty::Position => {
                            StackChildPropertyValue::Position(numeric::<i32>(value)?)
                        }
                        StackChildProperty::NeedsAttention => {
                            StackChildPropertyValue::Boolean(builder_boolean(value)?)
                        }
                    },
                ));
            }
            let id = stack.add(child).map_err(construction)?;
            for (property, value) in operations {
                stack.set_child_property(id, property, value).applied()?;
            }
            return Ok(());
        }
        if let Some(notebook) = object.downcast_ref::<Notebook>() {
            let tab = child_kind(kind, "notebook", &[(None, false), (Some("tab"), true)])?;
            let mut operations = Vec::with_capacity(packing.len());
            for (name, value) in &packing {
                operations.push(match name.as_str() {
                    "position" => NotebookPacking::Position(notebook_index(value)?),
                    "tab-expand" => NotebookPacking::Expand(builder_boolean(value)?),
                    "tab-fill" => NotebookPacking::Fill(builder_boolean(value)?),
                    "tab-label" => NotebookPacking::TabLabel(value.clone()),
                    _ => {
                        return Err(BuilderError::Unsupported(format!(
                            "notebook packing property {name}"
                        )));
                    }
                });
            }
            if tab {
                let page = notebook.nth_page(LAST_NOTEBOOK_PAGE_INDEX).ok_or_else(|| {
                    BuilderError::Invalid("notebook tab without preceding content".into())
                })?;
                let visible = notebook.show_tabs() && page.content.widget.is_visible();
                child.widget_state().set_visible(visible).applied()?;
                // GTK's child-property setter ignores tab bodies that are not pages.
                return notebook.set_tab_label(page.id, &child).applied();
            }
            let placeholder = OwnedWidget::new(Label::new(""));
            let page_id = notebook
                .append_page(&child, &placeholder)
                .map_err(construction)?;
            notebook_placeholders.push((page_id, placeholder));
            for operation in operations {
                let snapshot = notebook.snapshot();
                let page = snapshot
                    .pages
                    .iter()
                    .find(|page| page.id == page_id)
                    .expect("new Notebook page");
                match operation {
                    NotebookPacking::Position(value) => {
                        notebook.reorder_page(page_id, value).applied()?
                    }
                    NotebookPacking::Expand(value) => notebook
                        .set_tab_packing(page_id, value, page.tab_fill)
                        .applied()?,
                    NotebookPacking::Fill(value) => notebook
                        .set_tab_packing(page_id, page.tab_expand, value)
                        .applied()?,
                    NotebookPacking::TabLabel(value) => {
                        let label = Label::new(&value);
                        let visible = snapshot.show_tabs && page.content.widget.is_visible();
                        label.widget().set_visible(visible).applied()?;
                        notebook
                            .set_tab_label(page_id, &OwnedWidget::new(label))
                            .applied()?;
                    }
                }
            }
            return Ok(());
        }
        if let Some(overlay) = object.downcast_ref::<Overlay>() {
            let on_top = child_kind(kind, "overlay", &[(None, false), (Some("overlay"), true)])?;
            let mut operations = Vec::with_capacity(packing.len());
            for (name, value) in &packing {
                operations.push(match name.as_str() {
                    "pass-through" => OverlayPacking::PassThrough(builder_boolean(value)?),
                    "index" => OverlayPacking::Index(numeric::<i32>(value)?),
                    _ => {
                        return Err(BuilderError::Unsupported(format!(
                            "overlay packing property {name}"
                        )));
                    }
                });
            }
            let added = if on_top {
                overlay.add_overlay(&child)
            } else {
                overlay.add(&child)
            };
            let id = added.map_err(construction)?;
            for operation in operations {
                match operation {
                    OverlayPacking::PassThrough(value) => {
                        overlay.set_overlay_pass_through(id, value).applied()?
                    }
                    OverlayPacking::Index(value) => overlay.reorder_overlay(id, value).applied()?,
                }
            }
            return Ok(());
        }
        if let Some(fixed) = object.downcast_ref::<Fixed>() {
            let mut coordinates = Vec::with_capacity(packing.len());
            for (name, value) in &packing {
                if !matches!(name.as_str(), "x" | "y") {
                    return Err(BuilderError::Unsupported(format!(
                        "fixed packing property {name}"
                    )));
                }
                coordinates.push((name == "x", numeric::<i32>(value)?));
            }
            let id = fixed.add(&child).map_err(construction)?;
            let (mut x, mut y) = (0, 0);
            for (horizontal, value) in coordinates {
                if horizontal {
                    x = value;
                } else {
                    y = value;
                }
                fixed.move_child(id, x, y).applied()?;
            }
            return Ok(());
        }
        let container = object
            .downcast_ref::<WidgetBox>()
            .expect("admitted box child");
        let center = child_kind(kind, "box", &[(None, false), (Some("center"), true)])?;
        let mut options = WidgetBoxPacking::default();
        let mut position = None;
        for (name, value) in &packing {
            match name.as_str() {
                "expand" => options.expand = builder_boolean(value)?,
                "fill" => options.fill = builder_boolean(value)?,
                "padding" => options.padding = numeric::<u16>(value)?,
                "pack-type" => options.pack = box_pack(value)?,
                "position" => position = Some(numeric::<i32>(value)?),
                _ => {
                    return Err(BuilderError::Unsupported(format!(
                        "packing property {name}"
                    )));
                }
            }
        }
        let child_id = if center {
            let child_id = container
                .set_center_widget(Some(&child))
                .map_err(construction)?
                .ok_or_else(|| BuilderError::Invalid("center child was not admitted".into()))?;
            container.set_child_packing(child_id, options).applied()?;
            child_id
        } else {
            let (expand, fill, padding) = (options.expand, options.fill, options.padding);
            match options.pack {
                WidgetBoxPack::Start => container.pack_start(child, expand, fill, padding),
                WidgetBoxPack::End => container.pack_end(child, expand, fill, padding),
            }
            .map_err(construction)?
        };
        match position {
            Some(position) => container.reorder_child(child_id, position).applied(),
            None => Ok(()),
        }
    }
}

/// Containers whose child slots and packing keep the dedicated concrete code.
/// The object element and optional packing of an internal child element.
fn internal_child_parts(
    document: &Xml,
    node: &Node,
) -> Result<(usize, Vec<(String, String)>), BuilderError> {
    let mut object = None;
    let mut packing = None;
    for index in &node.children {
        let item = &document.nodes[*index];
        match item.name.as_str() {
            "object" if object.is_none() => object = Some(*index),
            "packing" if packing.is_none() => packing = Some(read_packing(document, item)?),
            _ => {
                return Err(BuilderError::Invalid(
                    "internal child needs one object and optional packing".into(),
                ));
            }
        }
    }
    let object = object.ok_or_else(|| BuilderError::Invalid("child without object".into()))?;
    Ok((object, packing.unwrap_or_default()))
}

fn typed_slots(object: &BuilderObject) -> bool {
    object.widget_ref::<Expander>().is_some()
        || object.widget_ref::<WidgetBox>().is_some()
        || object.widget_ref::<Overlay>().is_some()
        || object.widget_ref::<Notebook>().is_some()
        || object.widget_ref::<Window>().is_some()
        || object.widget_ref::<HeaderBar>().is_some()
        || object.widget_ref::<Fixed>().is_some()
        || object.widget_ref::<EventBox>().is_some()
        || object.widget_ref::<SearchBar>().is_some()
        || object.widget_ref::<Revealer>().is_some()
        || object.widget_ref::<Stack>().is_some()
}

/// The internal child of an object: a template child declared internal, else the class chain.
fn internal_child(
    object: &BuilderObject,
    class: &BuilderClass,
    name: &str,
) -> Option<BuilderObject> {
    if let Some(widget) = object.widget() {
        if let Ok(Some(child)) = widget.widget_state().template_internal_child(name) {
            return Some(BuilderObject::Widget(child));
        }
    }
    class
        .ancestry()
        .iter()
        .find_map(|ancestor| ancestor.internal_child(object, name))
}

/// GLib canonical signal spelling: underscores become dashes in the name and the detail.
fn canonical_signal_name(name: &str) -> String {
    name.replace('_', "-")
}

/// Chooses the connection route at parse time, as g_signal_parse_name validates the name.
fn signal_route(
    object: &BuilderObject,
    class: &BuilderClass,
    name: &str,
    after: bool,
) -> Result<SignalRoute, BuilderError> {
    let (base, detail) = match name.split_once("::") {
        Some((base, detail)) if !detail.is_empty() => (base, Some(detail)),
        Some(_) => return Err(invalid("empty signal detail", name)),
        None => (name, None),
    };
    if let Some(kind) = class
        .concrete()
        .and_then(|concrete| signal_kind(concrete, name))
    {
        if !after || kind.has_after_phase() {
            return Ok(SignalRoute::Typed(kind));
        }
    }
    if base == "notify" {
        if object.widget().is_none() && after {
            return Err(BuilderError::Unsupported(format!(
                "{} signal {name} after phase",
                class.name()
            )));
        }
        return Ok(SignalRoute::Notify(detail.map(str::to_owned)));
    }
    let declared = class
        .ancestry()
        .iter()
        .find_map(|ancestor| ancestor.declares_signal(base));
    match declared {
        Some(false) if after => Err(BuilderError::Unsupported(format!(
            "{} signal {name} after phase",
            class.name()
        ))),
        Some(_) => Ok(SignalRoute::Class(class.clone())),
        None => Err(BuilderError::Unsupported(format!(
            "{} signal {name}",
            class.name()
        ))),
    }
}

/// GBinding flags: nicks or G_BINDING names joined by '|', or a number.
fn binding_flags(text: &str) -> Result<BindingFlags, BuilderError> {
    const BIDIRECTIONAL: u64 = 1;
    const SYNC_CREATE: u64 = 2;
    const INVERT_BOOLEAN: u64 = 4;
    let bits = if c_integer_prefix(text).2 > 0 {
        c_strtoull(text)?
    } else {
        let mut bits = 0;
        for item in text
            .split('|')
            .map(str::trim)
            .filter(|item| !item.is_empty())
        {
            bits |= match item {
                "default" | "G_BINDING_DEFAULT" => 0,
                "bidirectional" | "G_BINDING_BIDIRECTIONAL" => BIDIRECTIONAL,
                "sync-create" | "G_BINDING_SYNC_CREATE" => SYNC_CREATE,
                "invert-boolean" | "G_BINDING_INVERT_BOOLEAN" => INVERT_BOOLEAN,
                _ => return Err(invalid("binding flag", item)),
            };
        }
        bits
    };
    Ok(BindingFlags {
        bidirectional: bits & BIDIRECTIONAL != 0,
        sync_create: bits & SYNC_CREATE != 0,
        invert_boolean: bits & INVERT_BOOLEAN != 0,
    })
}

/// One binding direction: reads the source text, inverts booleans on request and writes the
/// target through its class chain. A shared flag stops the reverse direction from echoing.
fn binding_transfer(
    from: (&BuilderObject, &BuilderClass, &str),
    to: (&BuilderObject, &BuilderClass, &str),
    flags: BindingFlags,
    environment: Rc<BuilderEnvironment>,
    busy: Rc<Cell<bool>>,
) -> impl Fn() -> Result<(), BuilderError> + 'static {
    let (source, source_class, source_property) =
        (from.0.downgrade(), from.1.clone(), from.2.to_owned());
    let (target, target_class, target_property) = (to.0.downgrade(), to.1.clone(), to.2.to_owned());
    move || {
        if busy.get() {
            return Ok(());
        }
        let (Some(source), Some(target)) = (source.upgrade(), target.upgrade()) else {
            return Ok(());
        };
        let Some(mut value) = get_class_property(&source_class, &source, &source_property) else {
            return Ok(());
        };
        if flags.invert_boolean {
            value = (!builder_boolean(&value)?).to_string();
        }
        busy.set(true);
        let lookup = |_: &str| None;
        let mut context = BuilderContext {
            lookup: &lookup,
            environment: &environment,
            missing: None,
            builder: None,
        };
        let result = set_class_property(
            &target_class,
            &target,
            &mut context,
            &target_property,
            &value,
        );
        busy.set(false);
        result
    }
}

/// Attributes of a menu item, section or submenu element.
#[derive(Default)]
struct MenuFields {
    label: Option<String>,
    action: Option<String>,
    target: Option<crate::variant::VariantValue>,
    icon: Option<String>,
    accel: Option<String>,
    hidden_when: crate::application::ApplicationMenuHideWhen,
    presentation: Vec<crate::application::ApplicationMenuAttribute>,
}

impl MenuFields {
    /// The menu entry these attributes describe, with an optional submenu model.
    fn entry(
        &self,
        submenu: Option<crate::application::ApplicationMenu>,
    ) -> Result<crate::application::ApplicationMenuEntry, BuilderError> {
        use crate::application::{ApplicationMenuEntry as Entry, ApplicationMenuItem};
        let label = self.label.clone().unwrap_or_default();
        let mut entry = match &self.action {
            Some(action) => Entry::NamedAction {
                label,
                action: action.clone(),
                target: self
                    .target
                    .clone()
                    .map(|value| Rc::new(value) as crate::action::WidgetActionTarget),
                submenu,
                hidden_when: self.hidden_when,
            },
            None => Entry::Item(ApplicationMenuItem {
                label,
                action: None,
                submenu,
            }),
        };
        if let Some(icon) = &self.icon {
            entry = entry.with_icon(themed_icon(icon));
        }
        if let Some(accel) = &self.accel {
            entry = entry.with_accelerator(accel.clone());
        }
        Ok(self.decorate(entry))
    }

    fn section(
        &self,
        model: crate::application::ApplicationMenu,
    ) -> crate::application::ApplicationMenuEntry {
        self.decorate(crate::application::ApplicationMenuEntry::Section {
            label: self.label.clone(),
            model,
        })
    }

    /// Presentation attributes (display-hint, text-direction, verb-icon, submenu-action).
    fn decorate(
        &self,
        mut entry: crate::application::ApplicationMenuEntry,
    ) -> crate::application::ApplicationMenuEntry {
        for attribute in &self.presentation {
            entry = entry.with_attribute(attribute.clone());
        }
        entry
    }
}

pub(crate) fn themed_icon(name: &str) -> std::sync::Arc<crate::image::ImageGicon> {
    let names: std::sync::Arc<[std::sync::Arc<str>]> =
        std::sync::Arc::from([std::sync::Arc::<str>::from(name)]);
    std::sync::Arc::new(crate::image::ImageGicon::Themed(names))
}

/// Reads attribute elements: label, action, target (typed by its type attribute), icon, accel,
/// hidden-when and the presentation attributes the menu trackers read.
fn menu_attributes(nodes: &[&Node]) -> Result<MenuFields, BuilderError> {
    use crate::application::ApplicationMenuAttribute as Presentation;
    use crate::application::ApplicationMenuHideWhen as Hide;
    let mut fields = MenuFields::default();
    for node in nodes {
        if node.name != "attribute" {
            return Err(BuilderError::Unsupported(format!(
                "menu element {}",
                node.name
            )));
        }
        attributes(
            node,
            &["name", "type", "translatable", "context", "comments"],
        )?;
        if !node.children.is_empty() {
            return Err(BuilderError::Invalid(
                "attribute with child elements".into(),
            ));
        }
        let text = node.text.clone();
        match required(node, "name")? {
            "label" => fields.label = Some(text),
            "action" => fields.action = Some(text),
            "target" => {
                let expected = node
                    .attributes
                    .get("type")
                    .map(|kind| {
                        crate::variant::VariantType::parse(kind)
                            .map_err(|_| invalid("variant type", kind))
                    })
                    .transpose()?;
                let value = match &expected {
                    Some(kind) => crate::variant::VariantValue::parse_as(&text, Some(kind)),
                    None => crate::variant::VariantValue::parse(&text),
                };
                fields.target = Some(value.map_err(|_| invalid("menu target", &text))?);
            }
            "icon" => fields.icon = Some(text),
            "accel" => fields.accel = Some(text),
            "verb-icon" => fields
                .presentation
                .push(Presentation::VerbIcon(themed_icon(&text))),
            "action-namespace" => fields
                .presentation
                .push(Presentation::ActionNamespace(text)),
            "display-hint" => fields.presentation.push(Presentation::DisplayHint(text)),
            "submenu-action" => fields.presentation.push(Presentation::SubmenuAction(text)),
            "text-direction" => {
                use crate::widget_layout::WidgetLayoutDirection as Direction;
                let direction = match text.as_str() {
                    "ltr" => Some(Direction::LeftToRight),
                    "rtl" => Some(Direction::RightToLeft),
                    "none" => None,
                    _ => return Err(invalid("text-direction", &text)),
                };
                fields
                    .presentation
                    .push(Presentation::TextDirection(direction));
            }
            "hidden-when" => {
                fields.hidden_when = match text.as_str() {
                    "action-missing" => Hide::ActionMissing,
                    "action-disabled" => Hide::ActionDisabled,
                    "never" => Hide::Never,
                    _ => return Err(invalid("hidden-when", &text)),
                }
            }
            other => {
                return Err(BuilderError::Unsupported(format!("menu attribute {other}")));
            }
        }
    }
    Ok(fields)
}

/// Reads a property element: plain text, or a bind-source/bind-property/bind-flags binding.
fn read_property_node(node: &Node, parts: &mut ObjectParts<'_>) -> Result<(), BuilderError> {
    let binding = ["bind-source", "bind-property", "bind-flags"]
        .iter()
        .any(|name| node.attributes.contains_key(*name));
    if !binding {
        return read_property(node, &mut parts.properties);
    }
    attributes(
        node,
        &[
            "name",
            "bind-source",
            "bind-property",
            "bind-flags",
            "translatable",
            "comments",
            "context",
        ],
    )?;
    if !node.children.is_empty() {
        return Err(BuilderError::Invalid("property with child elements".into()));
    }
    // GTK requires both attributes and ignores any value text of a bound property.
    let name = required(node, "name")?.replace('_', "-");
    let source = required(node, "bind-source")?;
    valid_name(source)?;
    let source_property = required(node, "bind-property")?.replace('_', "-");
    let flags = node
        .attributes
        .get("bind-flags")
        .map(|flags| binding_flags(flags))
        .transpose()?
        .unwrap_or_default();
    parts
        .bindings
        .push((name, source.to_owned(), source_property, flags));
    Ok(())
}

/// Packing properties in XML order.
fn read_packing(document: &Xml, node: &Node) -> Result<Vec<(String, String)>, BuilderError> {
    attributes(node, &[])?;
    whitespace(node)?;
    let mut properties = Vec::new();
    for property in &node.children {
        let property = &document.nodes[*property];
        if property.name != "property" {
            return Err(BuilderError::Unsupported(format!(
                "packing element {}",
                property.name
            )));
        }
        read_property(property, &mut properties)?;
    }
    Ok(properties)
}

/// Typed child slot from the optional child type attribute; None selects the default entry.
fn child_kind<T: Copy>(
    kind: Option<&str>,
    container: &str,
    choices: &[(Option<&str>, T)],
) -> Result<T, BuilderError> {
    choices
        .iter()
        .find(|(name, _)| *name == kind)
        .map(|(_, value)| *value)
        .ok_or_else(|| {
            BuilderError::Unsupported(format!(
                "{container} child type {}",
                kind.unwrap_or_default()
            ))
        })
}

fn read_level_offsets(document: &Xml, node: &Node) -> Result<Vec<(String, f64)>, BuilderError> {
    attributes(node, &[])?;
    whitespace(node)?;
    let mut offsets = Vec::with_capacity(node.children.len());
    for index in &node.children {
        let offset = &document.nodes[*index];
        if offset.name != "offset" {
            return Err(BuilderError::Unsupported(format!(
                "level offsets element {}",
                offset.name
            )));
        }
        attributes(offset, &["name", "value"])?;
        empty(offset)?;
        let name = required(offset, "name")?;
        if name.contains('\0') {
            return Err(BuilderError::Invalid("NUL level offset name".into()));
        }
        let value = numeric::<f64>(required(offset, "value")?)?;
        if !value.is_finite() {
            return Err(BuilderError::Invalid("nonfinite level offset".into()));
        }
        offsets.push((name.to_owned(), value));
    }
    Ok(offsets)
}

fn attributes(node: &Node, supported: &[&str]) -> Result<(), BuilderError> {
    match node
        .attributes
        .keys()
        .find(|name| !supported.contains(&name.as_str()))
    {
        Some(name) => Err(BuilderError::Unsupported(format!(
            "{} attribute {name}",
            node.name
        ))),
        None => Ok(()),
    }
}

fn required<'a>(node: &'a Node, name: &str) -> Result<&'a str, BuilderError> {
    node.attributes
        .get(name)
        .map(String::as_str)
        .ok_or_else(|| BuilderError::Invalid(format!("{} missing {name}", node.name)))
}

fn whitespace(node: &Node) -> Result<(), BuilderError> {
    if node
        .text
        .chars()
        .all(|character| matches!(character, ' ' | '\t' | '\n' | '\r'))
    {
        Ok(())
    } else {
        Err(BuilderError::Invalid(format!("text within {}", node.name)))
    }
}

fn empty(node: &Node) -> Result<(), BuilderError> {
    whitespace(node)?;
    if node.children.is_empty() {
        Ok(())
    } else {
        Err(BuilderError::Invalid(format!(
            "children within {}",
            node.name
        )))
    }
}

/// Append one untranslated property with its underscore-normalized name; duplicates reject.
fn read_property(node: &Node, properties: &mut Vec<(String, String)>) -> Result<(), BuilderError> {
    attributes(node, &["name", "translatable", "comments", "context"])?;
    if !node.children.is_empty() {
        return Err(BuilderError::Invalid("property with child elements".into()));
    }
    let translatable = node
        .attributes
        .get("translatable")
        .map(|value| builder_boolean(value));
    if translatable.transpose()? == Some(true) {
        return Err(BuilderError::Unsupported("translated property".into()));
    }
    let name = required(node, "name")?;
    valid_name(name)?;
    let normalized = name.replace('_', "-");
    if properties
        .iter()
        .any(|(existing, _)| *existing == normalized)
    {
        return Err(BuilderError::Invalid(format!("duplicate property {name}")));
    }
    properties.push((normalized, node.text.clone()));
    Ok(())
}

fn requirement(node: &Node) -> Result<(), BuilderError> {
    attributes(node, &["lib", "version"])?;
    empty(node)?;
    let library = required(node, "lib")?;
    let version = required(node, "version")?;
    let Some((major, minor)) = version.split_once('.') else {
        return Err(BuilderError::Invalid("version needs major.minor".into()));
    };
    let decimal = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
    if !decimal(major) || !decimal(minor) {
        return Err(BuilderError::Invalid(
            "version needs unsigned decimal major.minor".into(),
        ));
    }
    let (major, minor) = (numeric::<u32>(major)?, numeric::<u32>(minor)?);
    // GTK checks only its own version; requirements of other libraries are accepted unchecked.
    if library == "gtk+"
        && !crate::application::GtkApiVersion::SOURCE.accepts_builder_requirement(major, minor)
    {
        return Err(BuilderError::Unsupported(format!("required GTK {version}")));
    }
    Ok(())
}

/// Apply properties in XML order: base widget properties directly, the rest through set.
fn in_order(
    properties: &[(String, String)],
    widget: &WidgetState,
    mut set: impl FnMut(&str, &str) -> Result<(), BuilderError>,
) -> Result<(), BuilderError> {
    for (name, value) in properties {
        if !apply_base_property(widget, name, value)? {
            set(name, value)?;
        }
    }
    Ok(())
}

/// Custom Rust objects deserialize through the same XML arena as built-in widgets; class hooks
/// own object-specific children, properties and tags. Failed hooks keep committed effects.
pub trait BuildableClass {
    fn get_name(&self, object: &Buildable) -> Option<String> {
        object.0.name.borrow().clone()
    }

    fn set_name(&self, object: &Buildable, name: &str) -> Result<(), BuilderError> {
        object.0.name.replace(Some(name.to_owned()));
        Ok(())
    }

    /// Default: the property through the object's class chain (template parent class first).
    fn set_buildable_property(
        &self,
        object: &Buildable,
        builder: &Builder,
        name: &str,
        value: &str,
    ) -> Result<(), BuilderError> {
        let target = BuilderObject::Widget(object.object());
        let class = object.class(builder);
        builder.apply_class_property(&target, &class, name, value)
    }

    /// Default: the child through the object's class add_child chain.
    fn add_child(
        &self,
        object: &Buildable,
        builder: &Builder,
        child: &OwnedWidget,
        kind: Option<&str>,
    ) -> Result<(), BuilderError> {
        let parent = BuilderObject::Widget(object.object());
        let class = object.class(builder);
        let child = BuilderObject::Widget(child.clone());
        builder.in_stage(|stage| stage.add_class_child(&parent, &class, &child, kind, &[]))
    }

    fn construct_child(
        &self,
        _object: &Buildable,
        _builder: &Builder,
        name: &str,
    ) -> Result<OwnedWidget, BuilderError> {
        Err(BuilderError::Unsupported(format!(
            "constructed child {name}"
        )))
    }

    fn get_internal_child(
        &self,
        object: &Buildable,
        _builder: &Builder,
        name: &str,
    ) -> Result<Option<OwnedWidget>, BuilderError> {
        if let Some(child) = object
            .0
            .object
            .widget_state()
            .template_internal_child(name)?
        {
            return Ok(Some(child));
        }
        let Some(dialog) = object
            .0
            .object
            .downcast_ref::<crate::dialog::DialogWindow>()
        else {
            return Ok(None);
        };
        Ok(match name {
            "vbox" => Some(OwnedWidget::new(dialog.get_content_area())),
            "action_area" => Some(OwnedWidget::new(dialog.get_action_area())),
            _ => None,
        })
    }

    fn custom_tag_start(
        &self,
        _object: &Buildable,
        _builder: &Builder,
        _child: Option<&OwnedWidget>,
        _tag: &str,
    ) -> Result<Option<Box<dyn BuildableParser>>, BuilderError> {
        Ok(None)
    }

    fn custom_tag_end(
        &self,
        _object: &Buildable,
        _builder: &Builder,
        _child: Option<&OwnedWidget>,
        _tag: &str,
        _parser: &mut dyn BuildableParser,
    ) -> Result<(), BuilderError> {
        Ok(())
    }

    fn custom_finished(
        &self,
        _object: &Buildable,
        _builder: &Builder,
        _child: Option<&OwnedWidget>,
        _tag: &str,
        _parser: &mut dyn BuildableParser,
    ) -> Result<(), BuilderError> {
        Ok(())
    }

    fn parser_finished(&self, _object: &Buildable, _builder: &Builder) -> Result<(), BuilderError> {
        Ok(())
    }
}

pub trait BuildableParser {
    fn start_element(
        &mut self,
        name: &str,
        attributes: &BTreeMap<String, String>,
    ) -> Result<(), BuilderError>;

    fn text(&mut self, text: &str) -> Result<(), BuilderError>;

    fn end_element(&mut self, name: &str) -> Result<(), BuilderError>;
}

struct DefaultBuildableClass;

impl BuildableClass for DefaultBuildableClass {}

struct BuildableInner {
    object: OwnedWidget,
    name: RefCell<Option<String>>,
    class: Rc<dyn BuildableClass>,
    builder_class: RefCell<Option<BuilderClass>>,
}

/// A custom tag parser retained until custom_finished runs for its tag.
type FinishedTag = (String, Option<OwnedWidget>, Box<dyn BuildableParser>);

#[derive(Clone)]
pub struct Buildable(Rc<BuildableInner>);

impl Buildable {
    pub fn new(object: OwnedWidget) -> Self {
        Self::with_class(object, Rc::new(DefaultBuildableClass))
    }

    pub fn with_class(object: OwnedWidget, class: Rc<dyn BuildableClass>) -> Self {
        Self(Rc::new(BuildableInner {
            object,
            name: RefCell::new(None),
            class,
            builder_class: RefCell::new(None),
        }))
    }

    /// The UI class whose hooks serve this object: the template parent class once a template
    /// names it, else the most derived built-in class of the body, else GtkWidget.
    fn class(&self, builder: &Builder) -> BuilderClass {
        if let Some(class) = self.0.builder_class.borrow().clone() {
            return class;
        }
        let object = BuilderObject::Widget(self.object());
        builder
            .class_of(None, &object)
            .or_else(|| BuilderClass::builtin(WIDGET_CLASS))
            .expect("GtkWidget built-in class")
    }

    fn set_class(&self, class: BuilderClass) {
        self.0.builder_class.replace(Some(class));
    }

    pub fn object(&self) -> OwnedWidget {
        self.0.object.clone()
    }

    pub fn get_name(&self) -> Option<String> {
        self.0.class.get_name(self)
    }

    pub fn set_name(&self, name: &str) -> Result<(), BuilderError> {
        valid_name(name)?;
        self.0.class.set_name(self, name)
    }

    pub fn set_buildable_property(
        &self,
        builder: &Builder,
        name: &str,
        value: &str,
    ) -> Result<(), BuilderError> {
        self.0
            .class
            .set_buildable_property(self, builder, name, value)
    }

    pub fn add_child(
        &self,
        builder: &Builder,
        child: &OwnedWidget,
        kind: Option<&str>,
    ) -> Result<(), BuilderError> {
        self.0.class.add_child(self, builder, child, kind)
    }

    pub fn construct_child(
        &self,
        builder: &Builder,
        name: &str,
    ) -> Result<OwnedWidget, BuilderError> {
        self.0.class.construct_child(self, builder, name)
    }

    pub fn get_internal_child(
        &self,
        builder: &Builder,
        name: &str,
    ) -> Result<Option<OwnedWidget>, BuilderError> {
        self.0.class.get_internal_child(self, builder, name)
    }

    pub fn custom_tag_start(
        &self,
        builder: &Builder,
        child: Option<&OwnedWidget>,
        tag: &str,
    ) -> Result<Option<Box<dyn BuildableParser>>, BuilderError> {
        self.0.class.custom_tag_start(self, builder, child, tag)
    }

    pub fn custom_tag_end(
        &self,
        builder: &Builder,
        child: Option<&OwnedWidget>,
        tag: &str,
        parser: &mut dyn BuildableParser,
    ) -> Result<(), BuilderError> {
        self.0
            .class
            .custom_tag_end(self, builder, child, tag, parser)
    }

    pub fn custom_finished(
        &self,
        builder: &Builder,
        child: Option<&OwnedWidget>,
        tag: &str,
        parser: &mut dyn BuildableParser,
    ) -> Result<(), BuilderError> {
        self.0
            .class
            .custom_finished(self, builder, child, tag, parser)
    }

    pub fn parser_finished(&self, builder: &Builder) -> Result<(), BuilderError> {
        self.0.class.parser_finished(self, builder)
    }

    /// Run custom_finished for every retained tag parser, then parser_finished.
    fn finish_tags(
        &self,
        builder: &Builder,
        finished: Vec<FinishedTag>,
    ) -> Result<(), BuilderError> {
        for (tag, child, mut parser) in finished {
            self.custom_finished(builder, child.as_ref(), &tag, parser.as_mut())?;
        }
        self.parser_finished(builder)
    }
}

const WIDGET_CLASS: &str = "GtkWidget";

impl Builder {
    /// Sets one property through a class chain; inside a template a reference to an object
    /// built later waits for the end of the template, elsewhere it must be published.
    fn apply_class_property(
        &self,
        object: &BuilderObject,
        class: &BuilderClass,
        name: &str,
        value: &str,
    ) -> Result<(), BuilderError> {
        self.in_stage(|stage| stage.apply_property(object, class, name, value))
    }

    /// Runs a stage operation on the template being extended, so references resolve across the
    /// whole template; outside one, on a fresh stage finished at once (nothing is published).
    fn in_stage<T>(
        &self,
        call: impl FnOnce(&mut Stage) -> Result<T, BuilderError>,
    ) -> Result<T, BuilderError> {
        let loading = self.inner.services.template.borrow_mut().take();
        let Some(mut stage) = loading else {
            let mut stage = self.stage();
            let value = call(&mut stage)?;
            stage.finish()?;
            return Ok(value);
        };
        let result = call(&mut stage);
        self.inner.services.template.replace(Some(stage));
        result
    }

    /// Applies an object description to a supplied Rust subclass; child references use ref or
    /// constructor attributes. Custom parsing is prefix-committing.
    pub fn apply_buildable(&self, object: &Buildable, xml: &str) -> Result<(), BuilderError> {
        let document = Xml::parse(xml)?;
        let root = &document.nodes[document.root];
        if root.name != "object" {
            return Err(BuilderError::Invalid("buildable root needs object".into()));
        }
        attributes(root, &["id"])?;
        whitespace(root)?;
        // As GTK's construction: every property first, then the name, then children and tags
        // in document order.
        for index in &root.children {
            let node = &document.nodes[*index];
            if node.name == "property" {
                self.apply_property(object, node)?;
            }
        }
        if let Some(name) = root.attributes.get("id") {
            object.set_name(name)?;
        }
        let mut finished = Vec::new();
        for index in &root.children {
            let node = &document.nodes[*index];
            match node.name.as_str() {
                "property" => {}
                "child" => {
                    attributes(node, &["ref", "constructor", "internal-child", "type"])?;
                    whitespace(node)?;
                    let sources: Vec<_> = ["ref", "constructor", "internal-child"]
                        .into_iter()
                        .filter(|name| node.attributes.contains_key(*name))
                        .collect();
                    let [source] = sources[..] else {
                        return Err(BuilderError::Invalid(
                            "child needs exactly one source".into(),
                        ));
                    };
                    let name = &node.attributes[source];
                    let child = match source {
                        "ref" => self
                            .get_widget(name)
                            .ok_or_else(|| invalid("missing child", name))?,
                        "constructor" => object.construct_child(self, name)?,
                        _ => object
                            .get_internal_child(self, name)?
                            .ok_or_else(|| invalid("missing internal child", name))?,
                    };
                    if source != "internal-child" {
                        object.add_child(
                            self,
                            &child,
                            node.attributes.get("type").map(String::as_str),
                        )?;
                    }
                    for tag in &node.children {
                        self.parse_buildable_tag(
                            object,
                            Some(&child),
                            &document,
                            *tag,
                            &mut finished,
                        )?;
                    }
                }
                _ => self.parse_buildable_tag(object, None, &document, *index, &mut finished)?,
            }
        }
        object.finish_tags(self, finished)
    }

    fn apply_property(&self, object: &Buildable, node: &Node) -> Result<(), BuilderError> {
        let mut property = Vec::new();
        read_property(node, &mut property)?;
        for (name, value) in property {
            object.set_buildable_property(self, &name, &value)?;
        }
        Ok(())
    }

    fn parse_buildable_tag(
        &self,
        object: &Buildable,
        child: Option<&OwnedWidget>,
        document: &Xml,
        index: usize,
        finished: &mut Vec<FinishedTag>,
    ) -> Result<(), BuilderError> {
        fn walk(
            document: &Xml,
            index: usize,
            parser: &mut dyn BuildableParser,
        ) -> Result<(), BuilderError> {
            let node = &document.nodes[index];
            parser.start_element(&node.name, &node.attributes)?;
            for content in &node.content {
                match content {
                    XmlContent::Text(range) => parser.text(&node.text[range.clone()])?,
                    XmlContent::Child(index) => walk(document, *index, parser)?,
                }
            }
            parser.end_element(&node.name)
        }
        let node = &document.nodes[index];
        let mut parser = object
            .custom_tag_start(self, child, &node.name)?
            .ok_or_else(|| BuilderError::Unsupported(format!("custom tag {}", node.name)))?;
        walk(document, index, parser.as_mut())?;
        object.custom_tag_end(self, child, &node.name, parser.as_mut())?;
        finished.push((node.name.clone(), child.cloned(), parser));
        Ok(())
    }
}

/// In-memory UI definitions addressed by absolute resource path.
#[derive(Clone, Default)]
pub struct BuilderResources(BTreeMap<String, Rc<str>>);

impl BuilderResources {
    pub fn new(entries: impl IntoIterator<Item = (String, String)>) -> Result<Self, BuilderError> {
        let mut resources = BTreeMap::new();
        for (path, xml) in entries {
            if !path.starts_with('/') || path.contains('\0') {
                return Err(BuilderError::Invalid("resource path".into()));
            }
            if resources
                .insert(path.clone(), Rc::<str>::from(xml))
                .is_some()
            {
                return Err(BuilderError::DuplicateId(path));
            }
        }
        Ok(Self(resources))
    }

    pub fn get(&self, path: &str) -> Option<Rc<str>> {
        self.0.get(path).cloned()
    }

    /// Absolute resource paths in this bundle, sorted.
    pub fn paths(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
}

pub type BuilderTranslator =
    dyn Fn(Option<&str>, Option<&str>, &str) -> Result<String, BuilderError>;

#[derive(Default)]
struct BuilderServices {
    resources: RefCell<Option<BuilderResources>>,
    domain: RefCell<Option<String>>,
    translator: RefCell<Option<Rc<BuilderTranslator>>>,
    application: RefCell<Option<crate::application::Application>>,
    domain_changed: Signal<Option<String>>,
    filename: RefCell<Option<PathBuf>>,
    type_resolver: RefCell<Option<Rc<BuilderTypeResolver>>>,
    classes: RefCell<BTreeMap<String, BuilderClass>>,
    environment: RefCell<BuilderEnvironment>,
    /// The stage of the template being extended; one stage spans the whole template.
    template: RefCell<Option<Stage>>,
}

impl Builder {
    pub fn set_resources(&self, resources: Option<BuilderResources>) {
        self.inner.services.resources.replace(resources);
    }

    pub fn from_resource(path: &str, resources: BuilderResources) -> Result<Self, BuilderError> {
        let builder = Self::new();
        builder.set_resources(Some(resources));
        builder.add_from_resource(path)?;
        Ok(builder)
    }

    // Explicit resources first, then the builder's application bundles, then the thread's
    // resource registry that every runtime registers into (g_resources_register).
    fn resource(&self, path: &str) -> Result<Rc<str>, BuilderError> {
        let own = self
            .inner
            .services
            .resources
            .borrow()
            .as_ref()
            .and_then(|resources| resources.get(path));
        own.or_else(|| self.get_application()?.resource_bundle(path)?.get(path))
            .or_else(|| {
                let bytes = crate::resource_registry::ResourceRegistry::get_default()
                    .lookup_data(path)
                    .ok()?;
                String::from_utf8(bytes).ok().map(Rc::from)
            })
            .ok_or_else(|| BuilderError::ResourceNotFound(path.to_owned()))
    }

    /// Bytes of a resource:/// pixbuf: a UI resource bundle entry, else the environment's
    /// image resources, else the thread's registry, binary bundles included (g_resources).
    fn resource_bytes(&self, path: &str) -> Result<Vec<u8>, BuilderError> {
        if let Ok(text) = self.resource(path) {
            return Ok(text.as_bytes().to_vec());
        }
        let images = self.environment().image_resources;
        let reader = images
            .as_ref()
            .and_then(|images| crate::image::ImageResourceProvider::open(images, path).ok());
        if let Some(mut reader) = reader {
            let mut bytes = Vec::new();
            if reader.read_to_end(&mut bytes).is_ok() {
                return Ok(bytes);
            }
        }
        crate::resource_registry::ResourceRegistry::get_default()
            .lookup_data(path)
            .map_err(|_| BuilderError::ResourceNotFound(path.to_owned()))
    }

    pub fn add_from_resource(&self, path: &str) -> Result<(), BuilderError> {
        self.add_from_string(&self.resource(path)?)
    }

    pub fn add_objects_from_resource(
        &self,
        path: &str,
        requested: &[&str],
    ) -> Result<(), BuilderError> {
        self.add_objects_from_string(&self.resource(path)?, requested)
    }

    pub fn get_translation_domain(&self) -> Option<String> {
        self.inner.services.domain.borrow().clone()
    }

    /// Store the domain, then notify translation-domain observers with the new value.
    pub fn set_translation_domain(&self, domain: Option<&str>) {
        let domain = domain.map(str::to_owned);
        self.inner.services.domain.replace(domain.clone());
        self.inner.services.domain_changed.emit(&domain);
    }

    pub fn connect_translation_domain_notify(
        &self,
        callback: impl Fn(&Option<String>) + 'static,
    ) -> HandlerId {
        self.inner.services.domain_changed.connect(callback)
    }

    pub fn disconnect_translation_domain_notify(&self, id: HandlerId) -> bool {
        self.inner.services.domain_changed.disconnect(id)
    }

    pub fn set_translator(&self, translator: Option<Rc<BuilderTranslator>>) {
        let retired = self.inner.services.translator.replace(translator);
        drop(retired);
    }

    pub fn get_application(&self) -> Option<crate::application::Application> {
        self.inner.services.application.borrow().clone()
    }

    pub fn set_translation_context(&self, context: &crate::localization::TranslationContext) {
        let context = context.clone();
        self.set_translator(Some(Rc::new(move |domain, message_context, text| {
            match message_context {
                Some(message_context) => {
                    context.translate_with_context(domain, message_context, text)
                }
                None => context.translate(domain, text),
            }
            .map_err(construction)
        })));
    }

    pub fn set_application(&self, application: Option<&crate::application::Application>) {
        let retired = self
            .inner
            .services
            .application
            .replace(application.cloned());
        drop(retired);
    }

    /// Replace translatable element text through the translator (or keep it untranslated) and
    /// mark it translated; the explicit domain wins over the interface domain attribute.
    fn translate_definition(&self, document: &mut Xml) -> Result<(), BuilderError> {
        let domain = self.get_translation_domain().or_else(|| {
            document.nodes[document.root]
                .attributes
                .get("domain")
                .cloned()
        });
        let translator = self.inner.services.translator.borrow().clone();
        // Properties, menu attributes and the custom tags (items, marks, columns) translate alike.
        for node in document
            .nodes
            .iter_mut()
            .filter(|node| node.attributes.contains_key("translatable"))
        {
            let translatable = node
                .attributes
                .get("translatable")
                .map(|value| builder_boolean(value));
            if translatable.transpose()? != Some(true) {
                continue;
            }
            if let Some(translator) = &translator {
                let context = node.attributes.get("context").map(String::as_str);
                // An accessibility action carries its translatable text in the description.
                let description = (node.name == "action")
                    .then(|| node.attributes.get("description").cloned())
                    .flatten();
                match description {
                    Some(text) => {
                        let text = translator(domain.as_deref(), context, &text)?;
                        node.attributes.insert("description".into(), text);
                    }
                    None => node.text = translator(domain.as_deref(), context, &node.text)?,
                }
            }
            node.attributes
                .insert("translatable".into(), "false".into());
        }
        Ok(())
    }
}

impl Builder {
    /// Build a composite template for object (class an ancestor type of the instance). Like one
    /// GtkBuilder parse, the whole template shares a stage, so references resolve across it.
    pub fn extend_with_template(
        &self,
        object: &Buildable,
        template_type: &crate::widget::WidgetStyleClass,
        xml: &str,
    ) -> Result<(), BuilderError> {
        let widget = object.object().widget_state();
        if !widget.style_class().is_a(template_type) {
            return Err(BuilderError::Invalid(
                "template type is not an instance ancestor".into(),
            ));
        }
        let mut document = Xml::parse(xml)?;
        self.translate_definition(&mut document)?;
        let root = &document.nodes[document.root];
        if root.name != "interface" {
            return Err(BuilderError::Invalid(
                "template root needs interface".into(),
            ));
        }
        attributes(root, &["domain"])?;
        whitespace(root)?;
        let templates: Vec<_> = root
            .children
            .iter()
            .filter(|index| document.nodes[**index].name == "template")
            .collect();
        let [template] = templates[..] else {
            return Err(BuilderError::Invalid(
                "interface needs exactly one template".into(),
            ));
        };
        let template = &document.nodes[*template];
        attributes(template, &["class", "parent"])?;
        whitespace(template)?;
        let parent = template_type.parent_type_name();
        if required(template, "class")? != template_type.get_type_name()
            || template
                .attributes
                .get("parent")
                .is_some_and(|name| Some(name) != parent.as_ref())
        {
            return Err(BuilderError::Invalid(
                "template class or parent mismatch".into(),
            ));
        }
        // The instance keeps its own class when the builder knows it (GTK applies the template
        // to the instance); an unknown template type is served by its parent class.
        if let Some(class) = self
            .get_type_from_name(&template_type.get_type_name())
            .or_else(|| {
                parent
                    .as_deref()
                    .and_then(|name| self.get_type_from_name(name))
            })
        {
            object.set_class(class);
        }
        self.expose_object(&template_type.get_type_name(), object.object())?;
        let outer = self.inner.services.template.replace(Some(self.stage()));
        let mut finished = Vec::new();
        let built = self.build_template(object, &document, &mut finished);
        let staged = self.inner.services.template.replace(outer);
        built?;
        let staged =
            staged.ok_or_else(|| BuilderError::Construction("template stage released".into()))?;
        self.publish_stage(staged)?;
        object.finish_tags(self, finished)
    }

    /// The interface elements in document order: toplevel objects and menus build into the
    /// template stage, the template element applies to the instance.
    fn build_template(
        &self,
        object: &Buildable,
        document: &Xml,
        finished: &mut Vec<FinishedTag>,
    ) -> Result<(), BuilderError> {
        for index in &document.nodes[document.root].children {
            let node = &document.nodes[*index];
            match node.name.as_str() {
                "requires" => requirement(node)?,
                "object" => drop(self.in_stage(|stage| stage.construct(document, *index))?),
                "menu" => self.in_stage(|stage| stage.construct_menu(document, *index))?,
                "template" => self.apply_template_body(object, document, *index, finished)?,
                name => {
                    return Err(BuilderError::Unsupported(format!(
                        "template interface element {name}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Template root content: properties, signals (connected with the other pending signals),
    /// children with type and packing, internal children of the parent class, custom tags.
    fn apply_template_body(
        &self,
        object: &Buildable,
        document: &Xml,
        index: usize,
        finished: &mut Vec<FinishedTag>,
    ) -> Result<(), BuilderError> {
        let target = BuilderObject::Widget(object.object());
        let class = object.class(self);
        let template_id = object.object().widget_state().style_class();
        for index in &document.nodes[index].children {
            let node = &document.nodes[*index];
            match node.name.as_str() {
                "property" => self.apply_property(object, node)?,
                "child" => self.apply_template_child(object, &target, &class, document, node)?,
                "signal" => {
                    let id = template_id.get_type_name();
                    self.in_stage(|stage| stage.plan_signal(&target, &class, Some(&id), node))?;
                }
                _ => self.parse_buildable_tag(object, None, document, *index, finished)?,
            }
        }
        Ok(())
    }

    /// One template child: the template instance is the enclosing object for internal-child
    /// lookups below it (gtk_builder_get_internal_child walks the parser stack).
    fn apply_template_child(
        &self,
        object: &Buildable,
        target: &BuilderObject,
        class: &BuilderClass,
        document: &Xml,
        node: &Node,
    ) -> Result<(), BuilderError> {
        attributes(node, &["type", "internal-child"])?;
        whitespace(node)?;
        let items: Vec<(usize, &Node)> = node
            .children
            .iter()
            .map(|index| (*index, &document.nodes[*index]))
            .collect();
        if items.iter().all(|(_, item)| item.name == "placeholder") {
            return items.iter().try_for_each(|(_, item)| empty(item));
        }
        let mut child_index = None;
        let mut packing = Vec::new();
        for (index, item) in &items {
            match item.name.as_str() {
                "object" if child_index.is_none() => child_index = Some(*index),
                "packing" if packing.is_empty() => packing = read_packing(document, item)?,
                _ => {
                    return Err(BuilderError::Invalid(
                        "template child needs one object and optional packing".into(),
                    ));
                }
            }
        }
        let child_index =
            child_index.ok_or_else(|| BuilderError::Invalid("child without object".into()))?;
        if let Some(name) = node.attributes.get("internal-child") {
            let child = match object.get_internal_child(self, name)? {
                Some(child) => BuilderObject::Widget(child),
                None => internal_child(target, class, name)
                    .ok_or_else(|| invalid("missing internal template child", name))?,
            };
            return self.in_stage(|stage| {
                stage.enclosed(target, class, |stage| {
                    stage.configure(document, child_index, &child)
                })?;
                crate::builder_classes::internal_child_packing(&child, &packing)
            });
        }
        let child = self.in_stage(|stage| {
            stage.enclosed(target, class, |stage| {
                stage.construct(document, child_index)
            })
        })?;
        let kind = node.attributes.get("type").map(String::as_str);
        match (child.widget(), packing.is_empty()) {
            (Some(widget), true) => object.add_child(self, widget, kind),
            _ => {
                self.in_stage(|stage| stage.add_class_child(target, class, &child, kind, &packing))
            }
        }
    }
}

/// One named enum or flags member; names and nicks are matched exactly, as GLib does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BuilderEnumValue {
    pub value: i64,
    pub name: &'static str,
    pub nick: &'static str,
}

/// Value types of value_from_string_type. Unichar and a typed Variant are parameter-spec
/// refinements honored only by value_from_string; Bytes and Object are refused, as in GTK 3.24.
#[derive(Clone, Debug, PartialEq)]
pub enum BuilderValueType {
    Char,
    UChar,
    Unichar,
    Boolean,
    Int,
    UInt,
    Long,
    ULong,
    Int64,
    UInt64,
    Float,
    Double,
    String,
    Strv,
    Bytes,
    Enum(&'static [BuilderEnumValue]),
    Flags(&'static [BuilderEnumValue]),
    Color,
    Rgba,
    Variant(Option<crate::variant::VariantType>),
    Pixbuf,
    Object,
}

/// A converted value. An unloadable Pixbuf is the image-missing icon; None only when that
/// icon is unavailable too, as in GTK.
#[derive(Clone)]
pub enum BuilderValue {
    Char(i8),
    UChar(u8),
    Boolean(bool),
    Int(i32),
    UInt(u32),
    Long(i64),
    ULong(u64),
    Int64(i64),
    UInt64(u64),
    Float(f32),
    Double(f64),
    String(String),
    Strv(Vec<String>),
    Bytes(Vec<u8>),
    Enum(i32),
    Flags(u32),
    Color(crate::gdk_values::GdkColor),
    Rgba(crate::color::GdkRgba),
    Variant(crate::variant::VariantValue),
    Pixbuf(Option<std::sync::Arc<crate::image::ImagePixels>>),
    Object(BuilderObject),
}

impl Builder {
    /// Converts property text for a parameter specification: Unichar takes the first valid UTF-8
    /// character (else 0) and a typed Variant parses against its type.
    pub fn value_from_string(
        &self,
        value_type: &BuilderValueType,
        text: &str,
    ) -> Result<BuilderValue, BuilderError> {
        match value_type {
            BuilderValueType::Unichar => {
                Ok(BuilderValue::UInt(text.chars().next().map_or(0, u32::from)))
            }
            BuilderValueType::Variant(Some(expected)) => {
                crate::variant::VariantValue::parse_as(text, Some(expected))
                    .map(BuilderValue::Variant)
                    .map_err(|_| invalid("variant", text))
            }
            other => self.value_from_string_type(other, text),
        }
    }

    /// GTK conversion rules: C strtoll/strtoull/strtod prefixes with base detection (hex floats
    /// too), enum and flags by number, name or nick, and newline-split string vectors.
    pub fn value_from_string_type(
        &self,
        value_type: &BuilderValueType,
        text: &str,
    ) -> Result<BuilderValue, BuilderError> {
        use BuilderValueType as T;
        let first = text.bytes().next().unwrap_or(0);
        Ok(match value_type {
            T::Char => BuilderValue::Char(first as i8),
            T::UChar => BuilderValue::UChar(first),
            T::Boolean => BuilderValue::Boolean(builder_boolean(text)?),
            T::Int => BuilderValue::Int(c_strtoll(text)? as i32),
            T::Long => BuilderValue::Long(c_strtoll(text)?),
            T::Int64 => BuilderValue::Int64(c_strtoll(text)?),
            T::UInt | T::Unichar => BuilderValue::UInt(c_strtoull(text)? as u32),
            T::ULong => BuilderValue::ULong(c_strtoull(text)?),
            T::UInt64 => BuilderValue::UInt64(c_strtoull(text)?),
            T::Float => BuilderValue::Float(c_strtod(text)? as f32),
            T::Double => BuilderValue::Double(c_strtod(text)?),
            T::String => BuilderValue::String(text.to_owned()),
            T::Strv if text.is_empty() => BuilderValue::Strv(Vec::new()),
            T::Strv => BuilderValue::Strv(text.split('\n').map(str::to_owned).collect()),
            // GTK 3.24 converts no GBytes and no object from text here: object properties
            // resolve IDs in the parser, so both report an invalid value.
            T::Bytes => return Err(invalid("GBytes value", text)),
            T::Enum(values) => BuilderValue::Enum(builder_enum(values, text)?),
            T::Flags(values) => BuilderValue::Flags(builder_flags(values, text)?),
            T::Color => BuilderValue::Color(
                crate::gdk_values::GdkColor::parse(text).map_err(|_| invalid("color", text))?,
            ),
            T::Rgba => BuilderValue::Rgba(
                crate::color::GdkRgba::parse(text).map_err(|_| invalid("RGBA color", text))?,
            ),
            T::Variant(_) => BuilderValue::Variant(
                crate::variant::VariantValue::parse(text).map_err(|_| invalid("variant", text))?,
            ),
            T::Pixbuf => match self.get_object(text) {
                Some(_) => return Err(invalid("pixbuf object type", text)),
                None => BuilderValue::Pixbuf(
                    self.load_pixbuf(text)
                        .ok()
                        .or_else(|| self.missing_image_pixbuf()),
                ),
            },
            T::Object => return Err(invalid("object value", text)),
        })
    }

    /// A resource:/// URI (percent-decoded) loads from the resources, else the name is a file.
    fn load_pixbuf(
        &self,
        text: &str,
    ) -> Result<std::sync::Arc<crate::image::ImagePixels>, BuilderError> {
        let options = PngDecodeOptions::pixbuf();
        let Some(path) = text.strip_prefix(RESOURCE_URI_PREFIX) else {
            return crate::image::load_image_file_pixels(&self.absolute_filename(text), options)
                .map_err(|_| invalid("image file", text));
        };
        let path = uri_unescape(path).ok_or_else(|| invalid("resource URI", text))?;
        if !path.starts_with('/') {
            return Err(invalid("resource URI", text));
        }
        let bytes = self.resource_bytes(&path)?;
        crate::image::decode_image_bytes(&bytes, options)
            .map(|image| image.first_frame())
            .map_err(|_| invalid("resource image", text))
    }

    /// GTK's fallback for an unloadable pixbuf: image-missing at 16 pixels, builtin allowed.
    fn missing_image_pixbuf(&self) -> Option<std::sync::Arc<crate::image::ImagePixels>> {
        let theme = self
            .environment()
            .icon_theme
            .unwrap_or_else(crate::icon_theme::IconTheme::new);
        let flags = crate::icon_theme::IconLookupFlags {
            allow_builtin: true,
            ..Default::default()
        };
        theme
            .load_icon(
                crate::icon_theme::MISSING_IMAGE_ICON,
                MISSING_PIXBUF_SIZE,
                flags,
            )
            .ok()
    }

    // Relative names resolve against the directory of the file being loaded, else the
    // current directory, as gtk_builder_get_absolute_filename does.
    fn absolute_filename(&self, name: &str) -> PathBuf {
        let path = Path::new(name);
        if path.is_absolute() {
            return path.to_path_buf();
        }
        let source = self.inner.services.filename.borrow().clone();
        let directory = source
            .as_deref()
            .and_then(Path::parent)
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(Path::to_path_buf)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_default();
        directory.join(path)
    }
}

const C_OCTAL_RADIX: u32 = 8;
const C_DECIMAL_RADIX: u32 = 10;
const C_HEX_RADIX: u32 = 16;
/// Bits one hexadecimal digit carries in a C hex float mantissa.
const HEX_DIGIT_BITS: u32 = 4;
/// The scheme part of a resource URI; the remainder is the absolute resource path.
const RESOURCE_URI_PREFIX: &str = "resource://";
const MISSING_PIXBUF_SIZE: u32 = 16;
const URI_ESCAPE_DIGITS: usize = 2;

/// g_uri_unescape_string: %XX escapes decode to bytes; a bad escape, NUL or non-UTF-8 fails.
fn uri_unescape(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'%' {
            decoded.push(bytes[at]);
            at += 1;
            continue;
        }
        let digits = text.get(at + 1..at + 1 + URI_ESCAPE_DIGITS)?;
        if !digits.bytes().all(|digit| digit.is_ascii_hexdigit()) {
            return None;
        }
        let byte = u8::from_str_radix(digits, C_HEX_RADIX).ok()?;
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
        at += 1 + URI_ESCAPE_DIGITS;
    }
    String::from_utf8(decoded).ok()
}

/// C isspace in the POSIX locale.
fn c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// Parses a C integer prefix with base 0. Returns the sign, the magnitude (None on overflow)
/// and the parsed length; zero length means no digits, like endptr == nptr.
fn c_integer_prefix(text: &str) -> (bool, Option<u64>, usize) {
    let bytes = text.as_bytes();
    let mut at = bytes.iter().take_while(|byte| c_space(**byte)).count();
    let negative = bytes.get(at) == Some(&b'-');
    if matches!(bytes.get(at), Some(b'-' | b'+')) {
        at += 1;
    }
    let hex_digit = |at: usize| bytes.get(at).is_some_and(u8::is_ascii_hexdigit);
    let (radix, start) = match (bytes.get(at), bytes.get(at + 1)) {
        (Some(b'0'), Some(b'x' | b'X')) if hex_digit(at + 2) => (C_HEX_RADIX, at + 2),
        (Some(b'0'), _) => (C_OCTAL_RADIX, at),
        _ => (C_DECIMAL_RADIX, at),
    };
    let mut magnitude = Some(0_u64);
    let mut end = start;
    while let Some(digit) = bytes
        .get(end)
        .and_then(|byte| (*byte as char).to_digit(radix))
    {
        magnitude = magnitude
            .and_then(|value| value.checked_mul(u64::from(radix)))
            .and_then(|value| value.checked_add(u64::from(digit)));
        end += 1;
    }
    if end == start {
        return (false, Some(0), 0);
    }
    (negative, magnitude, end)
}

pub(crate) fn c_strtoll(text: &str) -> Result<i64, BuilderError> {
    let (negative, magnitude, length) = c_integer_prefix(text);
    let value = magnitude.and_then(|magnitude| {
        if negative {
            0_i64.checked_sub_unsigned(magnitude)
        } else {
            i64::try_from(magnitude).ok()
        }
    });
    match value {
        Some(value) if length > 0 => Ok(value),
        _ => Err(invalid("integer", text)),
    }
}

// Like strtoull, a negative number is the negated magnitude modulo 2^64.
pub(crate) fn c_strtoull(text: &str) -> Result<u64, BuilderError> {
    match c_integer_prefix(text) {
        (negative, Some(magnitude), length) if length > 0 => Ok(if negative {
            magnitude.wrapping_neg()
        } else {
            magnitude
        }),
        _ => Err(invalid("integer", text)),
    }
}

/// Decimal strtod prefix with optional exponent, plus inf, infinity and nan; overflow and
/// underflow to zero or subnormal report ERANGE, which GTK treats as a parse error.
pub(crate) fn c_strtod(text: &str) -> Result<f64, BuilderError> {
    let bytes = text.as_bytes();
    let skip = bytes.iter().take_while(|byte| c_space(**byte)).count();
    let body = &text[skip..];
    let sign = usize::from(body.starts_with(['+', '-']));
    let rest = &body[sign..];
    for word in ["infinity", "inf", "nan"] {
        if rest
            .get(..word.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(word))
        {
            return body[..sign + word.len()]
                .parse()
                .map_err(|_| invalid("double", text));
        }
    }
    if let Some(value) = c_hex_strtod(rest) {
        let value = if body.starts_with('-') { -value } else { value };
        if value.is_infinite() {
            return Err(invalid("double", text));
        }
        return Ok(value);
    }
    let digits = |from: usize| {
        rest.as_bytes()[from..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let integer = digits(0);
    let mut end = integer;
    let mut fraction = 0;
    if rest.as_bytes().get(end) == Some(&b'.') {
        fraction = digits(end + 1);
        end += 1 + fraction;
    }
    if integer + fraction == 0 {
        return Err(invalid("double", text));
    }
    if matches!(rest.as_bytes().get(end), Some(b'e' | b'E')) {
        let signed = usize::from(matches!(rest.as_bytes().get(end + 1), Some(b'+' | b'-')));
        let exponent = digits(end + 1 + signed);
        if exponent > 0 {
            end += 1 + signed + exponent;
        }
    }
    let literal = &body[..sign + end];
    let value: f64 = literal.parse().map_err(|_| invalid("double", text))?;
    let nonzero = rest[..end]
        .bytes()
        .take_while(|byte| !matches!(byte, b'e' | b'E'))
        .any(|byte| matches!(byte, b'1'..=b'9'));
    if value.is_infinite() || (nonzero && !value.is_normal()) {
        return Err(invalid("double", text));
    }
    Ok(value)
}

/// The unsigned C99 hexadecimal float prefix of strtod ("0x1.8p3"): hex digits with an optional
/// fraction and binary exponent; None when no hex digit follows "0x" (strtod then reads "0").
fn c_hex_strtod(text: &str) -> Option<f64> {
    let bytes = text.as_bytes();
    if !matches!(bytes, [b'0', b'x' | b'X', ..]) {
        return None;
    }
    let mut at = 2;
    let mut mantissa = 0.0_f64;
    let mut scale = 0_i64;
    let mut seen = false;
    while let Some(digit) = bytes
        .get(at)
        .and_then(|byte| (*byte as char).to_digit(C_HEX_RADIX))
    {
        mantissa = mantissa * f64::from(C_HEX_RADIX) + f64::from(digit);
        seen = true;
        at += 1;
    }
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        while let Some(digit) = bytes
            .get(at)
            .and_then(|byte| (*byte as char).to_digit(C_HEX_RADIX))
        {
            mantissa = mantissa * f64::from(C_HEX_RADIX) + f64::from(digit);
            scale -= i64::from(HEX_DIGIT_BITS);
            seen = true;
            at += 1;
        }
    }
    if !seen {
        return None;
    }
    if matches!(bytes.get(at), Some(b'p' | b'P')) {
        let mut cursor = at + 1;
        let negative = bytes.get(cursor) == Some(&b'-');
        if matches!(bytes.get(cursor), Some(b'+' | b'-')) {
            cursor += 1;
        }
        let mut exponent = None::<i64>;
        while let Some(digit) = bytes.get(cursor).filter(|byte| byte.is_ascii_digit()) {
            let value = i64::from(digit - b'0');
            exponent = Some(
                exponent
                    .unwrap_or(0)
                    .saturating_mul(i64::from(C_DECIMAL_RADIX))
                    .saturating_add(value),
            );
            cursor += 1;
        }
        if let Some(exponent) = exponent {
            scale = scale.saturating_add(if negative { -exponent } else { exponent });
        }
    }
    let exponent = i32::try_from(scale.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).ok()?;
    Some(mantissa * 2.0_f64.powi(exponent))
}

// strtoul base 0 accepts a numeric prefix; otherwise the name, then the nick, must match.
fn builder_enum(values: &[BuilderEnumValue], text: &str) -> Result<i32, BuilderError> {
    if let (_, Some(_), length) = c_integer_prefix(text) {
        if length > 0 {
            return Ok(c_strtoull(text)? as i32);
        }
    }
    enum_member(values, text)
        .map(|member| member.value as i32)
        .ok_or_else(|| invalid("enum", text))
}

// GTK 3.24 matches a member name or nick ignoring ASCII case and treating '-' and '_' alike
// ("VERTICAL", "gtk-orientation-vertical"); surrounding spaces do not match.
fn enum_member<'a>(values: &'a [BuilderEnumValue], text: &str) -> Option<&'a BuilderEnumValue> {
    let same = |candidate: &str| {
        candidate.len() == text.len()
            && candidate.bytes().zip(text.bytes()).all(|(left, right)| {
                let fold = |byte: u8| match byte.to_ascii_lowercase() {
                    b'_' => b'-',
                    other => other,
                };
                fold(left) == fold(right)
            })
    };
    values
        .iter()
        .find(|member| same(member.name))
        .or_else(|| values.iter().find(|member| same(member.nick)))
}

pub(crate) fn builder_flags(values: &[BuilderEnumValue], text: &str) -> Result<u32, BuilderError> {
    if c_integer_prefix(text).2 > 0 {
        return Ok(c_strtoull(text)? as u32);
    }
    let mut flags = 0_u32;
    for item in text.split('|').map(str::trim) {
        if item.is_empty() {
            continue;
        }
        let member = enum_member(values, item).ok_or_else(|| invalid("flag", item))?;
        flags |= member.value as u32;
    }
    Ok(flags)
}
