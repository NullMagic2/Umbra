//! Module: hex_toolkit.style_context
//! Purpose: Bind CSS identity/providers to local widgets and style captures.
//! Created: 2026-10-05
//! Architecture: Weak widget lifetimes and retained acyclic style parents own CSS inputs;
//! invalidations run outside borrows and captures freeze nodes, provider scopes and values.
//! Button captures derive flat from relief; captures complete CSS images and run per-node
//! transitions and animations at the frame time. No native themes or hierarchy repair.
//! Button class policy follows pinned GTK3.24.52 gtkbutton.c1588; no native style context or
//! retained C is used.

#![deny(unsafe_code)]

use crate::color::ProfiledColor;
use crate::css::{
    CssBackgroundImage, CssBackgroundPaintStyle, CssComputedStyle, CssError, CssNode,
    CssPropertyOverride, CssSiblingPosition, CssState, CssStylesheet, button_relief_node,
};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::style_values::{StyleProperties, StyleValue};
use crate::widget::{
    Button, ButtonRelief, WeakButton, WeakWidgetState, WidgetChange, WidgetError, WidgetState,
};
use crate::widget_paint::WidgetPaintStyle;
use crate::widget_path::{WidgetPath, WidgetPathError, WidgetPathRegionFlags, WidgetPathState};
use crate::window::Window;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

const DEFAULT_STYLE_SCALE: i32 = 1;
const STYLE_MODIFIER_PRIORITY: u32 = 600;
const LEGACY_CURSOR_COLOR_PROPERTIES: [&str; 2] = ["cursor-color", "secondary-cursor-color"];

/// Nonreusable local CSS context identity, independent of native widget IDs.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StyleContextId(OwnerId);

/// Provider admission; removing and readmitting a sheet never revives an ID.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct StyleProviderId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StyleScreenProviderId(OwnerId);

/// Why one local context changed; this is not a native GTK property notification.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StyleChangeCause {
    Identity,
    State,
    Region,
    Junction,
    Scale,
    Path,
    Save,
    Restore,
    Parent,
    Provider,
    Explicit,
    ButtonRelief,
    Widget,
    Destroyed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StyleContextChange {
    pub cause: StyleChangeCause,
}

/// Solid/transparent request chosen from current color and corner radii.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StyleWindowBackground {
    pub opaque: bool,
    pub color: crate::surface::RgbaPixel,
}

#[derive(Debug)]
pub enum StyleBackgroundError {
    Context(StyleContextError),
    Window(crate::gdk_window::GdkWindowError),
}

impl fmt::Display for StyleBackgroundError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "style background: {self:?}")
    }
}

impl Error for StyleBackgroundError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Context(error) => Some(error),
            Self::Window(error) => Some(error),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StyleContextError {
    Css(CssError),
    Provider(crate::css::CssProviderError),
    Value(crate::style_values::StyleValueError),
    Path(WidgetPathError),
    Settings(crate::settings::SettingsError),
    FontDescription(crate::text_attributes::TextAttributeError),
    FontSource(StyleFontSourceError),
    UnpairedRestore,
    InvalidRegion,
    InvalidScale,
    InvalidJunction,
    UnsupportedProperty(String),
    Widget(WidgetError),
    Menu(Box<crate::menu::MenuError>),
    Destroyed,
    ParentCycle,
    SourceMismatch,
    MissingProvider,
}

impl fmt::Display for StyleContextError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "style context rejected operation: {self:?}")
    }
}

impl Error for StyleContextError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Css(source) => Some(source),
            Self::Provider(source) => Some(source),
            Self::Value(source) => Some(source),
            Self::Widget(source) => Some(source),
            Self::Menu(source) => Some(source.as_ref()),
            Self::Settings(source) => Some(source),
            Self::FontDescription(source) => Some(source),
            Self::FontSource(source) => Some(source),
            _ => None,
        }
    }
}

impl From<CssError> for StyleContextError {
    fn from(error: CssError) -> Self {
        Self::Css(error)
    }
}

impl From<WidgetError> for StyleContextError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetPathError> for StyleContextError {
    fn from(error: WidgetPathError) -> Self {
        Self::Path(error)
    }
}

impl From<crate::menu::MenuError> for StyleContextError {
    fn from(error: crate::menu::MenuError) -> Self {
        Self::Menu(Box::new(error))
    }
}

// Screen lookup can retain native errors; the cause is shared rather than cloned, and equality
// identifies the same failure.
#[derive(Clone, Debug)]
pub struct StyleFontSourceError(Rc<crate::widget::WidgetStyleError>);

impl PartialEq for StyleFontSourceError {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for StyleFontSourceError {}

impl fmt::Display for StyleFontSourceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self.0.as_ref(), formatter)
    }
}

impl Error for StyleFontSourceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.0.as_ref())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StyleDirection {
    None,
    LeftToRight,
    RightToLeft,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StyleJunctionSides(u8);

impl StyleJunctionSides {
    pub const NONE: Self = Self(0);
    pub const TOP_LEFT: Self = Self(1 << 0);
    pub const TOP_RIGHT: Self = Self(1 << 1);
    pub const BOTTOM_LEFT: Self = Self(1 << 2);
    pub const BOTTOM_RIGHT: Self = Self(1 << 3);
    pub const TOP: Self = Self(Self::TOP_LEFT.0 | Self::TOP_RIGHT.0);
    pub const BOTTOM: Self = Self(Self::BOTTOM_LEFT.0 | Self::BOTTOM_RIGHT.0);
    pub const LEFT: Self = Self(Self::TOP_LEFT.0 | Self::BOTTOM_LEFT.0);
    pub const RIGHT: Self = Self(Self::TOP_RIGHT.0 | Self::BOTTOM_RIGHT.0);

    pub fn bits(self) -> u8 {
        self.0
    }

    pub fn from_bits(bits: u8) -> Result<Self, StyleContextError> {
        if bits & !(Self::TOP.0 | Self::BOTTOM.0) != 0 {
            return Err(StyleContextError::InvalidJunction);
        }
        Ok(Self(bits))
    }

    pub fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum StylePropertyValue {
    Font(Option<crate::text_attributes::TextFontDescription>),
    BorderStyle(crate::css::CssBorderStyle),
    BoxShadows(crate::css::CssBoxShadows),
    Color(ProfiledColor),
    Number(f64),
    Length(f64),
    Insets(crate::widget_layout::Border),
    BackgroundImage(Option<CssBackgroundImage>),
    BorderImage(Option<crate::css::CssBorderImageSource>),
    CornerRadius(crate::css::CssCornerRadius),
    KeyBindings(Vec<String>),
    FontFamilies(Vec<String>),
    FontStyle(crate::text_attributes::TextFontStyle),
    FontVariant(crate::text_attributes::TextFontVariant),
    FontWeight(i32),
    FontStretch(crate::text_attributes::TextFontStretch),
    /// The engine property names a registered ThemingEngine; None is the default engine.
    Engine(Option<String>),
}

/// GTK_STYLE_PROVIDER_PRIORITY_FALLBACK, the lowest standard style provider priority.
pub const STYLE_PROVIDER_PRIORITY_FALLBACK: u32 = 1;
/// GTK_STYLE_PROVIDER_PRIORITY_APPLICATION, the priority of the widget modifier provider.
pub const STYLE_PROVIDER_PRIORITY_APPLICATION: u32 = 600;
const CSS_ENGINE_PROPERTY: &str = "engine";
const CSS_ENGINE_NONE: &str = "none";
const BORDER_RADIUS_QUERY_PERCENT_BASE: f64 = 100.0;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LegacyStyleState {
    Normal,
    Active,
    Prelight,
    Selected,
    Insensitive,
    Inconsistent,
    Focused,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StyleAnimatableRegion(std::num::NonZeroU64);

impl StyleAnimatableRegion {
    pub fn new(value: std::num::NonZeroU64) -> Self {
        Self(value)
    }

    pub fn value(self) -> std::num::NonZeroU64 {
        self.0
    }
}

// A mutable CssProvider keeps its admission while captures read an immutable priority view,
// rebuilt only when the provider's revision moves. Dropping the binding disconnects it.
struct CssSourceBinding {
    provider: crate::css::CssProvider,
    handler: HandlerId,
    priority: u32,
    view: RefCell<(u64, Arc<CssStylesheet>)>,
}

impl CssSourceBinding {
    fn new(provider: &crate::css::CssProvider, handler: HandlerId, priority: u32) -> Self {
        Self {
            provider: provider.clone(),
            handler,
            priority,
            view: RefCell::new((
                provider.revision(),
                Arc::new(provider.stylesheet().with_priority(priority)),
            )),
        }
    }

    fn view(&self) -> Arc<CssStylesheet> {
        let revision = self.provider.revision();
        let mut cached = self.view.borrow_mut();
        if cached.0 != revision {
            *cached = (
                revision,
                Arc::new(self.provider.stylesheet().with_priority(self.priority)),
            );
        }
        cached.1.clone()
    }
}

impl Drop for CssSourceBinding {
    fn drop(&mut self) {
        self.provider.disconnect_changed(self.handler);
    }
}

enum ProviderSource {
    Sheet(Arc<CssStylesheet>),
    Css(CssSourceBinding),
}

struct StyleProvider<Id> {
    id: Id,
    source: ProviderSource,
}

impl<Id> StyleProvider<Id> {
    fn sheet(&self) -> Arc<CssStylesheet> {
        match &self.source {
            ProviderSource::Sheet(sheet) => sheet.clone(),
            ProviderSource::Css(binding) => binding.view(),
        }
    }

    fn css_source(&self) -> Option<&crate::css::CssProvider> {
        match &self.source {
            ProviderSource::Css(binding) => Some(&binding.provider),
            ProviderSource::Sheet(_) => None,
        }
    }

    // Keeps the current rules but stops observing the provider.
    fn freeze(&mut self) {
        if matches!(self.source, ProviderSource::Css(_)) {
            self.source = ProviderSource::Sheet(self.sheet());
        }
    }
}

struct State {
    node: CssNode,
    flags: WidgetPathState,
    regions: BTreeMap<String, WidgetPathRegionFlags>,
    junction_sides: StyleJunctionSides,
    scale: i32,
    path: Option<WidgetPath>,
    widget_path: bool,
    saved: Vec<SavedStyleNode>,
    parent: Option<StyleContext>,
    providers: Vec<StyleProvider<StyleProviderId>>,
    destroyed: bool,
}

#[derive(Clone)]
struct SavedStyleNode {
    node: CssNode,
    flags: WidgetPathState,
    regions: BTreeMap<String, WidgetPathRegionFlags>,
    junction_sides: StyleJunctionSides,
}

struct ButtonSource {
    derived: bool,
    button: WeakButton,
    handler: Cell<Option<HandlerId>>,
}

struct Inner {
    id: StyleContextId,
    widget: WeakWidgetState,
    standalone_owner: RefCell<Option<WidgetState>>,
    state: RefCell<State>,
    changed: Signal<StyleContextChange>,
    notify: Signal<&'static str>,
    widget_handler: Cell<Option<HandlerId>>,
    button: Option<ButtonSource>,
    in_changed: Cell<bool>,
    initializing_sources: Cell<bool>,
    services: RefCell<StyleContextServices>,
    class: RefCell<Rc<dyn StyleContextClass>>,
    computed_memo: RefCell<Vec<StyleComputeEntry>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(source) = &self.button {
            if let (Some(button), Some(handler)) = (source.button.upgrade(), source.handler.take())
            {
                button.disconnect_relief_changed(handler);
            }
        }
        if let (Some(widget), Some(handler)) = (self.widget.upgrade(), self.widget_handler.take()) {
            widget.disconnect_changed(handler);
        }
    }
}

/// Cloneable CSS context with weak widgets and retained acyclic ancestors; style parents must
/// match concrete parents (repair after reparenting). New parented widgets need set_parent.
#[derive(Clone)]
pub struct StyleContext {
    inner: Rc<Inner>,
}

/// Nonowning style reference for callbacks and path watches.
#[derive(Clone)]
pub struct WeakStyleContext {
    inner: Weak<Inner>,
}

impl WeakStyleContext {
    pub fn upgrade(&self) -> Option<StyleContext> {
        self.inner.upgrade().map(|inner| StyleContext { inner })
    }
}

impl StyleContext {
    /// A standalone context retains a private base lifetime and accepts an explicit
    /// WidgetPath. It creates no display connection or native theme defaults.
    pub fn new_standalone() -> Result<Self, StyleContextError> {
        let widget = WidgetState::new();
        let context = Self::new(&widget, "widget", None, &[], CssState::default())?;
        *context.inner.standalone_owner.borrow_mut() = Some(widget);
        Ok(context)
    }

    /// gtk_style_context_new for an explicit default screen: a standalone LTR path context
    /// whose cascade includes the providers the environment admits for that screen.
    pub fn new_for_screen(
        screen: &crate::gdk_desktop::GdkScreen,
        environment: &StyleEnvironment,
    ) -> Result<Self, StyleContextError> {
        let context = Self::new_standalone()?;
        context.set_state_flags(WidgetPathState::DIR_LTR);
        context.set_screen(Some(screen), Some(environment));
        Ok(context)
    }

    /// Validate CSS identity and observe a local widget; parses no stylesheet, owns no
    /// widget body and does nothing native.
    pub fn new(
        widget: &WidgetState,
        name: &str,
        id: Option<&str>,
        classes: &[&str],
        state: CssState,
    ) -> Result<Self, StyleContextError> {
        Self::construct(widget, CssNode::new(name, id, classes, state)?, None, false)
    }

    /// Opt-in Button identity: captured flat follows canonical relief, overriding the raw flat
    /// class.
    pub fn new_button(
        button: &Button,
        id: Option<&str>,
        classes: &[&str],
        state: CssState,
    ) -> Result<Self, StyleContextError> {
        let node = CssNode::new("button", id, classes, state)?;
        Self::construct(button.widget(), node, Some(button), true)
    }

    pub(crate) fn new_owned_button(
        button: &Button,
        name: &str,
        id: Option<&str>,
        state: CssState,
    ) -> Result<Self, StyleContextError> {
        let node = CssNode::new(name, id, &[], state)?;
        Self::construct(button.widget(), node, Some(button), false)
    }

    // Retained default flags keep a CSS node after widget disposal, creating no display or
    // frame clock.
    pub(crate) fn new_retained_widget(
        widget: &WidgetState,
        name: &str,
        id: Option<&str>,
        flags: WidgetPathState,
        values: StyleProperties,
        button: Option<&Button>,
    ) -> Result<Self, StyleContextError> {
        let node = CssNode::new(name, id, &[], flags.css_state())?;
        let context = Self::construct(widget, node, button, false)?;
        context.inner.services.borrow_mut().values = values;
        context.inner.state.borrow_mut().flags = flags;
        Ok(context)
    }

    fn construct(
        widget: &WidgetState,
        mut node: CssNode,
        button: Option<&Button>,
        derived_button: bool,
    ) -> Result<Self, StyleContextError> {
        let mut flags = WidgetPathState::from_css(node.state());
        if !flags.contains(WidgetPathState::DIR_LTR) && !flags.contains(WidgetPathState::DIR_RTL) {
            flags = flags.union(WidgetPathState::DIR_LTR);
        }
        node.set_state(flags.css_state());
        let context = Self {
            inner: Rc::new(Inner {
                id: StyleContextId(OwnerId::new()),
                widget: widget.downgrade(),
                standalone_owner: RefCell::new(None),
                state: RefCell::new(State {
                    node,
                    flags,
                    regions: BTreeMap::new(),
                    junction_sides: StyleJunctionSides::NONE,
                    scale: DEFAULT_STYLE_SCALE,
                    path: None,
                    widget_path: false,
                    saved: Vec::new(),
                    parent: None,
                    providers: Vec::new(),
                    destroyed: widget.is_destroyed(),
                }),
                changed: Signal::new(),
                notify: Signal::new(),
                widget_handler: Cell::new(None),
                in_changed: Cell::new(false),
                initializing_sources: Cell::new(true),
                services: RefCell::new(StyleContextServices::default()),
                class: RefCell::new(Rc::new(DefaultStyleContextClass)),
                computed_memo: RefCell::new(Vec::new()),
                button: button.map(|button| ButtonSource {
                    derived: derived_button,
                    button: button.downgrade(),
                    handler: Cell::new(None),
                }),
            }),
        };
        if !widget.is_destroyed() {
            widget
                .synchronize_style_sources(&context)
                .map_err(|error| {
                    StyleContextError::FontSource(StyleFontSourceError(Rc::new(error)))
                })?;
            let weak = context.downgrade();
            let handler = widget.connect_changed(move |change| {
                // Mapping changes exposure and parent layout, not this widget's CSS.
                if matches!(change, WidgetChange::Visible(_)) {
                    return;
                }
                if let Some(context) = weak.upgrade() {
                    let cause = if matches!(change, WidgetChange::Destroyed) {
                        StyleChangeCause::Destroyed
                    } else {
                        StyleChangeCause::Widget
                    };
                    context.widget_changed(cause);
                }
            })?;
            context.inner.widget_handler.set(Some(handler));
        }
        if let (Some(button), Some(source)) = (
            button.filter(|_| derived_button),
            context.inner.button.as_ref(),
        ) {
            let weak = context.downgrade();
            let handler = button.connect_relief_changed(move |_| {
                if let Some(context) = weak.upgrade() {
                    context.widget_changed(StyleChangeCause::ButtonRelief);
                }
            })?;
            source.handler.set(Some(handler));
        }
        context.inner.initializing_sources.set(false);
        Ok(context)
    }

    pub fn id(&self) -> StyleContextId {
        self.inner.id
    }

    pub fn downgrade(&self) -> WeakStyleContext {
        WeakStyleContext {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn widget(&self) -> Option<WidgetState> {
        self.inner.widget.upgrade()
    }

    /// The current declared node, including caller state.
    pub fn node(&self) -> CssNode {
        self.inner.state.borrow().node.clone()
    }

    pub fn get_state(&self) -> WidgetPathState {
        self.inner.state.borrow().flags
    }

    /// GTK notifies "direction" when the direction flags change outside a save.
    pub fn set_state_flags(&self, flags: WidgetPathState) {
        let old = self.get_state();
        if old != flags {
            self.commit(StyleChangeCause::State, |state| {
                state.flags = flags;
                state.node.set_state(flags.css_state());
            });
            let direction = WidgetPathState::DIR_LTR.bits() | WidgetPathState::DIR_RTL.bits();
            let saved = !self.inner.state.borrow().saved.is_empty();
            if (old.bits() ^ flags.bits()) & direction != 0 && !saved {
                self.inner.notify.emit(&"direction");
            }
        }
    }

    pub fn set_state(&self, value: CssState) {
        self.set_state_flags(WidgetPathState::from_css(value));
    }

    pub fn get_direction(&self) -> StyleDirection {
        let flags = self.get_state();
        if flags.contains(WidgetPathState::DIR_LTR) {
            StyleDirection::LeftToRight
        } else if flags.contains(WidgetPathState::DIR_RTL) {
            StyleDirection::RightToLeft
        } else {
            StyleDirection::None
        }
    }

    pub fn set_direction(&self, direction: StyleDirection) -> Result<(), StyleContextError> {
        let mask = WidgetPathState::DIR_LTR.bits() | WidgetPathState::DIR_RTL.bits();
        let direction = match direction {
            StyleDirection::None => WidgetPathState::NORMAL,
            StyleDirection::LeftToRight => WidgetPathState::DIR_LTR,
            StyleDirection::RightToLeft => WidgetPathState::DIR_RTL,
        };
        let flags =
            WidgetPathState::from_bits((self.get_state().bits() & !mask) | direction.bits())?;
        self.set_state_flags(flags);
        Ok(())
    }

    pub fn has_class(&self, class: &str) -> bool {
        self.list_classes().iter().any(|value| value == class)
    }

    pub fn list_classes(&self) -> Vec<String> {
        self.inner.state.borrow().node.classes().to_vec()
    }

    pub(crate) fn declared_root_node(&self) -> CssNode {
        let state = self.inner.state.borrow();
        state
            .saved
            .first()
            .map_or(&state.node, |root| &root.node)
            .clone()
    }

    pub fn add_class(&self, class: &str) -> Result<(), StyleContextError> {
        let mut node = self.node();
        if node.add_class(class)? {
            self.commit(StyleChangeCause::Identity, |state| state.node = node);
        }
        Ok(())
    }

    pub fn remove_class(&self, class: &str) {
        let mut node = self.node();
        if node.remove_class(class) {
            self.commit(StyleChangeCause::Identity, |state| state.node = node);
        }
    }

    pub fn list_regions(&self) -> Vec<String> {
        self.inner.state.borrow().regions.keys().cloned().collect()
    }

    pub fn has_region(&self, name: &str) -> Option<WidgetPathRegionFlags> {
        self.inner.state.borrow().regions.get(name).copied()
    }

    /// GTK3.24 retains deprecated regions as declaration metadata without selector matching or
    /// CSS invalidation. Names are lowercase words joined by hyphens; re-adding keeps first flags.
    pub fn add_region(
        &self,
        name: &str,
        flags: WidgetPathRegionFlags,
    ) -> Result<(), StyleContextError> {
        if !name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte == b'-')
        {
            return Err(StyleContextError::InvalidRegion);
        }
        if self.has_region(name).is_none() {
            self.commit(StyleChangeCause::Region, |state| {
                state.regions.insert(name.to_owned(), flags);
            });
        }
        Ok(())
    }

    pub fn remove_region(&self, name: &str) {
        if self.has_region(name).is_some() {
            self.commit(StyleChangeCause::Region, |state| {
                state.regions.remove(name);
            });
        }
    }

    pub fn get_junction_sides(&self) -> StyleJunctionSides {
        self.inner.state.borrow().junction_sides
    }

    /// Junction sides are paint input only: GTK emits no "changed" for them.
    pub fn set_junction_sides(&self, sides: StyleJunctionSides) {
        self.forget_traversal();
        self.inner.state.borrow_mut().junction_sides = sides;
    }

    pub fn get_scale(&self) -> i32 {
        self.inner.state.borrow().scale
    }

    /// GTK stores any scale; image lookups clamp it to at least 1.
    pub fn set_scale(&self, scale: i32) -> Result<(), StyleContextError> {
        if self.get_scale() != scale {
            self.commit(StyleChangeCause::Scale, |state| state.scale = scale);
        }
        Ok(())
    }

    pub fn get_parent(&self) -> Option<Self> {
        self.inner.state.borrow().parent.clone()
    }

    pub fn save(&self) {
        self.commit(StyleChangeCause::Save, |state| {
            state.saved.push(SavedStyleNode {
                node: state.node.clone(),
                flags: state.flags,
                regions: state.regions.clone(),
                junction_sides: state.junction_sides,
            });
        });
    }

    pub fn restore(&self) -> Result<(), StyleContextError> {
        if self.inner.state.borrow().saved.is_empty() {
            return Err(StyleContextError::UnpairedRestore);
        }
        self.commit(StyleChangeCause::Restore, |state| {
            if let Some(saved) = state.saved.pop() {
                state.node = saved.node;
                state.flags = saved.flags;
                state.regions = saved.regions;
                state.junction_sides = saved.junction_sides;
            }
        });
        Ok(())
    }

    pub fn get_path(&self) -> Option<WidgetPath> {
        self.inner
            .state
            .borrow()
            .path
            .as_ref()
            .map(WidgetPath::copy)
    }

    /// Only a standalone context's root is a path node; GTK refuses a path for a widget's own
    /// context (gtk_style_context_set_path asserts GTK_IS_CSS_PATH_NODE) and keeps its path.
    pub fn set_path(&self, path: &WidgetPath) -> Result<(), StyleContextError> {
        if self.inner.standalone_owner.borrow().is_none() {
            return Err(StyleContextError::SourceMismatch);
        }
        self.set_path_kind(path, false)
    }

    pub(crate) fn set_widget_path(&self, path: &WidgetPath) -> Result<(), StyleContextError> {
        self.set_path_kind(path, true)
    }

    // A public path names the root node and supplies ancestors; as with GTK's path node, the
    // context's own declared classes stay and captures add the path leaf's classes.
    fn set_path_kind(&self, path: &WidgetPath, widget_path: bool) -> Result<(), StyleContextError> {
        let path = path.copy();
        let node = match path.css_nodes()?.pop() {
            Some(leaf) if !widget_path => {
                let declared = {
                    let state = self.inner.state.borrow();
                    let root = state.saved.first().map_or(&state.node, |root| &root.node);
                    root.classes().to_vec()
                };
                let mut node = CssNode::new(leaf.name(), leaf.id(), &[], CssState::default())?;
                for class in &declared {
                    node.add_class(class)?;
                }
                node
            }
            Some(node) => node,
            None => CssNode::new("widget", None, &[], CssState::default())?,
        };
        self.commit(StyleChangeCause::Path, |state| {
            let mut node = node;
            if let Some(root) = state.saved.first_mut() {
                node.set_state(root.flags.css_state());
                root.node = node;
            } else {
                node.set_state(state.flags.css_state());
                state.node = node;
            }
            state.path = Some(path);
            state.widget_path = widget_path;
        });
        Ok(())
    }

    /// Replace name/ID/classes atomically keeping raw caller state; bound derived Button
    /// contexts require name button.
    pub fn set_identity(
        &self,
        name: &str,
        id: Option<&str>,
        classes: &[&str],
    ) -> Result<(), StyleContextError> {
        let current = self.node();
        let node = CssNode::new(name, id, classes, current.state())?;
        if self.derived_button().is_some() && name != "button" {
            return Err(StyleContextError::SourceMismatch);
        }
        if node != current {
            self.commit(StyleChangeCause::Identity, |state| state.node = node);
        }
        Ok(())
    }

    // Widget naming changes both the current saved node and the underlying widget node;
    // restoring a temporary context must not restore the old ID.
    pub(crate) fn set_widget_id(&self, id: Option<&str>) -> Result<(), StyleContextError> {
        let (mut node, mut saved, path) = {
            let state = self.inner.state.borrow();
            let last = state
                .path
                .as_ref()
                .and_then(|path| path.length().checked_sub(1))
                .map(|last| last as i32);
            let path_current = match (&state.path, last) {
                (Some(path), Some(last)) => {
                    path.iter_get_name(last)?.as_ref().map(|name| name.as_str()) == id
                }
                _ => true,
            };
            if path_current
                && state.node.id() == id
                && state
                    .saved
                    .first()
                    .is_none_or(|saved| saved.node.id() == id)
            {
                return Ok(());
            }
            (
                state.node.clone(),
                state.saved.clone(),
                state.path.as_ref().map(WidgetPath::copy),
            )
        };
        node.set_id(id)?;
        if let Some(root) = saved.first_mut() {
            root.node.set_id(id)?;
        }
        if let Some(path) = &path {
            if let Some(last) = path.length().checked_sub(1) {
                path.iter_set_nullable_name(last as i32, id)?;
            }
        }
        self.commit(StyleChangeCause::Path, |state| {
            state.node = node;
            state.saved = saved;
            state.path = path;
        });
        Ok(())
    }

    /// Style ancestry is independent of widget containment; parents stay acyclic.
    pub fn set_parent(&self, parent: Option<&StyleContext>) -> Result<(), StyleContextError> {
        let mut current = parent.cloned();
        while let Some(context) = current {
            if context.id() == self.id() {
                return Err(StyleContextError::ParentCycle);
            }
            current = context.get_parent();
        }
        let unchanged = self.get_parent().map(|parent| parent.id()) == parent.map(Self::id);
        if !unchanged {
            let mut retired = None;
            self.commit(StyleChangeCause::Parent, |state| {
                retired = std::mem::replace(&mut state.parent, parent.cloned());
            });
            drop(retired);
            self.inner.notify.emit(&"parent");
        }
        Ok(())
    }

    /// Admits a mutable provider; readmitting the same provider replaces its old admission.
    pub fn add_css_provider(
        &self,
        source: &crate::css::CssProvider,
        priority: u32,
    ) -> StyleProviderId {
        self.remove_css_provider(source);
        let weak = self.downgrade();
        let handler = source.connect_changed(move |_| {
            if let Some(context) = weak.upgrade() {
                context.invalidate_cause(StyleChangeCause::Provider);
            }
        });
        let binding = CssSourceBinding::new(source, handler, priority);
        self.push_provider(ProviderSource::Css(binding))
    }

    pub fn remove_css_provider(&self, source: &crate::css::CssProvider) {
        let id = self
            .inner
            .state
            .borrow()
            .providers
            .iter()
            .find_map(|provider| {
                provider
                    .css_source()
                    .is_some_and(|old| old.same_provider(source))
                    .then_some(provider.id)
            });
        if let Some(id) = id {
            let _ = self.remove_provider(id);
        }
    }

    /// Admit one immutable sheet in insertion order; duplicate Arc admissions are distinct
    /// providers.
    pub fn add_provider(&self, stylesheet: Arc<CssStylesheet>) -> StyleProviderId {
        self.push_provider(ProviderSource::Sheet(stylesheet))
    }

    fn push_provider(&self, source: ProviderSource) -> StyleProviderId {
        let id = StyleProviderId(OwnerId::new());
        self.commit(StyleChangeCause::Provider, |state| {
            state.providers.push(StyleProvider { id, source });
        });
        id
    }

    /// Remove the provider admission; the widget modifier provider cannot be removed.
    pub fn remove_provider(&self, id: StyleProviderId) -> Result<(), StyleContextError> {
        let is_modifier = self
            .inner
            .services
            .borrow()
            .modifier
            .as_ref()
            .is_some_and(|modifier| modifier.provider == id);
        self.forget_traversal();
        let removed = {
            let mut state = self.inner.state.borrow_mut();
            let index = state
                .providers
                .iter()
                .position(|provider| provider.id == id)
                .filter(|_| !is_modifier)
                .ok_or(StyleContextError::MissingProvider)?;
            state.providers.remove(index)
        };
        drop(removed);
        self.invalidate_cause(StyleChangeCause::Provider);
        Ok(())
    }

    fn provider_sheets(&self) -> Vec<Arc<CssStylesheet>> {
        let mut sheets = self.screen_providers();
        let state = self.inner.state.borrow();
        sheets.extend(state.providers.iter().map(StyleProvider::sheet));
        sheets
    }

    // Mutable providers declaring this context's rules, with the revision captured now.
    fn css_sources(&self) -> Vec<(crate::css::WeakCssProvider, u64)> {
        let source =
            |provider: &crate::css::CssProvider| (provider.downgrade(), provider.revision());
        let mut sources: Vec<_> = {
            let state = self.inner.state.borrow();
            let own = state.providers.iter().filter_map(StyleProvider::css_source);
            own.map(source).collect()
        };
        let services = self.inner.services.borrow();
        if let (Some(screen), Some(environment)) = (&services.screen, &services.environment) {
            let providers = environment.0.providers.borrow();
            sources.extend(
                providers
                    .iter()
                    .filter(|entry| &entry.screen == screen)
                    .filter_map(|entry| entry.provider.css_source())
                    .map(source),
            );
        }
        sources
    }

    /// Explicitly invalidate external font/style inputs without pretending discovery.
    pub fn invalidate(&self) {
        self.invalidate_cause(StyleChangeCause::Explicit);
    }

    fn invalidate_cause(&self, cause: StyleChangeCause) {
        self.commit(cause, |_| {});
    }

    /// Terminal local context destruction: providers stop being observed and observers see
    /// Destroyed once, whether it came from here or from the widget.
    pub fn destroy(&self) {
        self.forget_traversal();
        let already_destroyed = {
            let mut state = self.inner.state.borrow_mut();
            state.providers.iter_mut().for_each(StyleProvider::freeze);
            std::mem::replace(&mut state.destroyed, true)
        };
        if !already_destroyed {
            self.deliver(StyleChangeCause::Destroyed, 0);
        }
    }

    /// Observe only this context's committed changes, not recursive ancestor relays.
    /// Use watch_path for subscriptions to the whole ancestor chain.
    pub fn connect_changed(&self, callback: impl Fn(&StyleContextChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    /// GObject notify of the context properties: direction, paint-clock, parent and screen.
    pub fn connect_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.inner.notify.connect(callback)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.inner.notify.disconnect(handler)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Freeze the style path and scoped provider resolution, bringing a live widget's own
    /// context up to date first.
    pub fn capture(&self) -> Result<StyleCapture, StyleContextError> {
        self.capture_after(None)
    }

    // A capture that may reuse the capture its caller just took of this context's CSS parent
    // (used only when it is still the parent), so ancestors are not captured once per level.
    fn capture_after(
        &self,
        parent: Option<StyleCapture>,
    ) -> Result<StyleCapture, StyleContextError> {
        self.synchronize_owner()?;
        let parent = match parent {
            Some(parent) => Some(StylePath::from(parent)),
            None => self.traversal_parent_path(),
        };
        StyleCapture::resolve(self, StyleCapture::path(self, parent)?)
    }

    /// While the result lives, captures of this context's children continue from its path.
    pub(crate) fn enter_children(&self) -> StyleTraversal {
        TRAVERSAL.with(|stack| {
            stack.borrow_mut().push(TraversalEntry {
                context: self.id(),
                path: None,
                font: None,
            })
        });
        StyleTraversal(())
    }

    // The path of this context's parent when that parent is traversing its children.
    fn traversal_parent_path(&self) -> Option<StylePath> {
        let parent = self.get_parent()?;
        let id = parent.id();
        let known = TRAVERSAL.with(|stack| {
            let stack = stack.borrow();
            stack
                .iter()
                .rev()
                .find(|entry| entry.context == id)
                .map(|entry| entry.path.clone())
        })?;
        if let Some(path) = known {
            return Some((*path).clone());
        }
        let path = Rc::new(parent.style_path().ok()?);
        Self::with_traversal(id, |entry| entry.path = Some(path.clone()));
        Some((*path).clone())
    }

    fn with_traversal<T>(
        id: StyleContextId,
        visit: impl FnOnce(&mut TraversalEntry) -> T,
    ) -> Option<T> {
        TRAVERSAL.with(|stack| {
            let mut stack = stack.borrow_mut();
            stack
                .iter_mut()
                .rev()
                .find(|entry| entry.context == id)
                .map(visit)
        })
    }

    // This context changed: the paths it is part of are no longer the ones children would
    // build.
    fn forget_traversal(&self) {
        let id = self.id();
        TRAVERSAL.with(|stack| {
            for entry in stack.borrow_mut().iter_mut() {
                let stale = entry.path.as_ref().is_some_and(|path| {
                    path.contexts.iter().any(|context| context.id() == id)
                });
                if stale {
                    entry.path = None;
                    entry.font = None;
                }
            }
        });
    }

    // Every change of the services goes through here.
    fn services_mut(&self) -> std::cell::RefMut<'_, StyleContextServices> {
        self.forget_traversal();
        self.inner.services.borrow_mut()
    }

    fn synchronize_owner(&self) -> Result<(), StyleContextError> {
        if let Some(widget) = self.widget().filter(|widget| !widget.is_destroyed()) {
            widget
                .synchronize_owned_style(self)
                .map_err(|_| StyleContextError::SourceMismatch)?;
        }
        Ok(())
    }

    // What a capture of a child takes from this context. A child needs its
    // ancestors' nodes, sheets and inputs, never their computed styles.
    fn style_path(&self) -> Result<StylePath, StyleContextError> {
        self.synchronize_owner()?;
        StyleCapture::path(self, self.traversal_parent_path())
    }

    // Named saved nodes copy the current declaration but stay children of the original root.
    // Capturing is immutable, so callbacks observe no temporary live path/state change.
    pub fn capture_named(
        &self,
        name: &str,
        flags: WidgetPathState,
    ) -> Result<StyleCapture, StyleContextError> {
        let mut capture = self.capture()?;
        let saved = !self.inner.state.borrow().saved.is_empty();
        let current = capture.leaf_node()?;
        let classes: Vec<&str> = current.classes().iter().map(String::as_str).collect();
        let mut state = flags.css_state();
        state.disabled |= current.state().disabled;
        let node = CssNode::new(name, current.id(), &classes, state)?;
        if saved {
            if let Some(last) = capture.nodes.last_mut() {
                *last = node;
            }
        } else {
            capture.push_node(node, false)?;
        }
        capture.style_owner_node = capture.nodes.len() - 1;
        if let Some(Some(modifier)) = capture.modifiers.last_mut() {
            modifier.flags = flags;
        }
        capture.recompute(flags)?;
        Ok(capture)
    }

    /// Subscribe directly to this context and its current ancestors; parent repair requires a
    /// new watch. Invalidations are not relayed recursively.
    pub fn watch_path(&self, callback: impl Fn(&StyleContextChange) + 'static) -> StyleWatch {
        let callback = Rc::new(callback);
        let mut handlers = Vec::new();
        let mut current = Some(self.clone());
        while let Some(context) = current {
            let callback = callback.clone();
            let handler = context.connect_changed(move |change| callback(change));
            handlers.push((context.downgrade(), handler));
            current = context.get_parent();
        }
        StyleWatch { handlers }
    }

    fn commit(&self, cause: StyleChangeCause, change: impl FnOnce(&mut State)) {
        let saved_depth = {
            let mut state = self.inner.state.borrow_mut();
            change(&mut state);
            state.saved.len()
        };
        self.forget_traversal();
        self.deliver(cause, saved_depth);
    }

    // Save/restore/region edits and transient edits inside a save are silent, matching GTK's
    // temporary-state queries; reentrant commits during delivery are not redelivered.
    fn deliver(&self, cause: StyleChangeCause, saved_depth: usize) {
        use StyleChangeCause as C;
        let transient = matches!(
            cause,
            C::Identity | C::State | C::Region | C::Junction | C::Save | C::Restore
        );
        let silent =
            matches!(cause, C::Save | C::Restore | C::Region) || transient && saved_depth != 0;
        if silent || self.inner.in_changed.replace(true) {
            return;
        }
        let event = StyleContextChange { cause };
        let class = self.inner.class.borrow().clone();
        class.changed(self, &event);
        self.inner.changed.emit(&event);
        self.inner.in_changed.set(false);
    }

    fn widget_changed(&self, cause: StyleChangeCause) {
        self.forget_traversal();
        let saved_depth = {
            let mut state = self.inner.state.borrow_mut();
            if state.destroyed {
                return;
            }
            state.destroyed = cause == StyleChangeCause::Destroyed;
            state.saved.len()
        };
        self.deliver(cause, saved_depth);
    }

    fn derived_button(&self) -> Option<&ButtonSource> {
        self.inner.button.as_ref().filter(|source| source.derived)
    }

    // Canonical relief of a derived Button identity; its body must still exist and be live: a
    // destroyed Button's retired flat class would otherwise read as a new Normal relief.
    fn derived_relief(&self) -> Result<Option<ButtonRelief>, StyleContextError> {
        self.derived_button()
            .map(|source| {
                source
                    .button
                    .upgrade()
                    .filter(|button| !button.widget().is_destroyed())
                    .map(|button| button.relief())
                    .ok_or(StyleContextError::Destroyed)
            })
            .transpose()
    }

    // Sibling position (and optionally full sibling nodes) of this context's widget in CSS order.
    fn css_siblings(
        &self,
        mode: CssSiblingsMode,
    ) -> Result<Option<CssSiblingData>, StyleContextError> {
        if mode == CssSiblingsMode::None {
            return Ok(None);
        }
        let Some(widget) = self.widget().filter(|widget| !widget.is_destroyed()) else {
            return Ok(None);
        };
        let Some(parent) = widget.checked_container_parent()? else {
            return Ok(None);
        };
        if let Some(owner) = parent.css_order_owner() {
            let observation = owner.observe(Some(&widget))?;
            return Ok(observation.position.map(|position| match mode {
                CssSiblingsMode::Full => CssSiblingData::Full(observation.nodes, position),
                _ => CssSiblingData::PositionOnly(position),
            }));
        }
        if mode == CssSiblingsMode::PositionOnly
            && let Some(owner) = parent.box_style_owner()
        {
            return match owner.css_child_position(&widget) {
                Ok(position) => Ok(Some(CssSiblingData::PositionOnly(position))),
                Err(crate::widget_box::WidgetBoxError::MissingChild) => Ok(None),
                Err(_) => Err(StyleContextError::SourceMismatch),
            };
        }
        let (nodes, position) = if let Some(owner) = parent.paned_style_owner() {
            let observation = owner
                .css_child_observation(&widget)
                .map_err(|_| StyleContextError::SourceMismatch)?;
            (observation.nodes, observation.position)
        } else if let Some(owner) = parent.box_style_owner() {
            // A custom child adopted by a Box widget (a TreeView editor) is no box sibling.
            if owner.child_id_of(&widget).is_none() {
                return Ok(None);
            }
            let observation = owner
                .css_child_observation(&widget)
                .map_err(|_| StyleContextError::SourceMismatch)?;
            (observation.nodes, observation.position)
        } else if let Some(owner) = parent.menu_item_owner() {
            let observation = owner.css_child_observation(&widget)?;
            (observation.nodes, observation.position)
        } else {
            return Ok(None);
        };
        Ok(position.map(|position| CssSiblingData::Full(nodes, position)))
    }
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CssSiblingsMode {
    None,
    PositionOnly,
    Full,
}

enum CssSiblingData {
    PositionOnly(CssSiblingPosition),
    Full(Vec<CssNode>, CssSiblingPosition),
}

fn apply_siblings(
    node: &mut CssNode,
    siblings: Option<CssSiblingData>,
) -> Result<(), StyleContextError> {
    match siblings {
        None => Ok(()),
        Some(CssSiblingData::PositionOnly(position)) => {
            node.set_sibling_position(Some(position));
            Ok(())
        }
        Some(CssSiblingData::Full(nodes, position)) => {
            if nodes.len() != position.count() as usize {
                return Err(StyleContextError::SourceMismatch);
            }
            node.set_owned_siblings(nodes, position.index() as usize)?;
            Ok(())
        }
    }
}

// Property queries resolve through a capture; temporary states notify no observers.
impl StyleContext {
    pub fn computed_for_state(
        &self,
        flags: WidgetPathState,
    ) -> Result<CssComputedStyle, StyleContextError> {
        self.capture()?.computed_for_state_classes(flags, &[], &[])
    }

    pub fn get_color(&self, state: WidgetPathState) -> Result<ProfiledColor, StyleContextError> {
        self.color_property("color", state)
    }

    pub fn get_background_color(
        &self,
        state: WidgetPathState,
    ) -> Result<ProfiledColor, StyleContextError> {
        self.color_property("background-color", state)
    }

    pub fn get_border_color(
        &self,
        state: WidgetPathState,
    ) -> Result<ProfiledColor, StyleContextError> {
        self.color_property("border-color", state)
    }

    fn color_property(
        &self,
        property: &'static str,
        state: WidgetPathState,
    ) -> Result<ProfiledColor, StyleContextError> {
        match self.get_property(property, state)? {
            StylePropertyValue::Color(color) => Ok(color),
            _ => Err(StyleContextError::SourceMismatch),
        }
    }

    pub fn set_background(
        &self,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<StyleWindowBackground, StyleBackgroundError> {
        let computed = self
            .capture()
            .map_err(StyleBackgroundError::Context)?
            .computed();
        let opaque = computed.background_is_opaque();
        let (color, rgba) = if opaque {
            let converted = computed.background.convert(window.raster_profile()).color;
            let [red, green, blue] = converted.channels();
            (
                converted.to_pixel(),
                crate::color::GdkRgba::new(red, green, blue, converted.alpha()),
            )
        } else {
            (
                crate::surface::RgbaPixel::TRANSPARENT,
                crate::color::GdkRgba::new(0.0, 0.0, 0.0, 0.0),
            )
        };
        window
            .set_background_rgba(Some(rgba))
            .map_err(StyleBackgroundError::Window)?;
        Ok(StyleWindowBackground { opaque, color })
    }

    pub fn get_border(
        &self,
        state: WidgetPathState,
    ) -> Result<crate::widget_layout::Border, StyleContextError> {
        Ok(rounded_border(
            self.computed_for_state(state)?.border_widths,
        ))
    }

    pub fn get_padding(
        &self,
        state: WidgetPathState,
    ) -> Result<crate::widget_layout::Border, StyleContextError> {
        Ok(signed_insets(self.computed_for_state(state)?.padding))
    }

    pub fn get_margin(
        &self,
        state: WidgetPathState,
    ) -> Result<crate::widget_layout::Border, StyleContextError> {
        Ok(signed_margin(self.computed_for_state(state)?.margin))
    }

    pub fn get_section(
        &self,
        property: &str,
    ) -> Result<Option<crate::css::CssSection>, StyleContextError> {
        let capture = self.capture()?;
        let providers: Vec<&CssStylesheet> = capture
            .scopes
            .last()
            .ok_or(StyleContextError::SourceMismatch)?
            .iter()
            .map(Arc::as_ref)
            .collect();
        let leaf_modifier = capture.modifiers.last().and_then(Option::as_ref);
        let modifier = leaf_modifier
            .map(StyleModifierCapture::resolve)
            .transpose()?;
        let font_modifier = leaf_modifier.and_then(StyleModifierCapture::font_override);
        let flags = WidgetPathState::from_css(capture.leaf_node()?.state());
        let protected = modifier.is_some_and(|modifier| match property {
            "color" => modifier.color.is_some(),
            "background-color" => modifier.background.is_some(),
            "font-size" => modifier.font_size.is_some(),
            _ => false,
        }) || font_modifier
            .as_ref()
            .is_some_and(|modifier| modifier.properties.has_property(property));
        // Opaque values carry no CSS location; a Widget modifier can suppress the legacy overlay,
        // and the CSS rank lookup decides whether that modifier or a tracked declaration wins.
        let legacy_property = match property {
            "color" | "background-color" | "font-size" | "padding-left" | "padding-top"
            | "padding-right" | "padding-bottom" => Some(property),
            "border-top-color"
            | "border-right-color"
            | "border-bottom-color"
            | "border-left-color" => Some("border-color"),
            "border-top-width"
            | "border-right-width"
            | "border-bottom-width"
            | "border-left-width" => Some("border-width"),
            _ => None,
        };
        let legacy_font = matches!(
            capture.values.explicit_property("font", flags),
            Some(StyleValue::Font(font)) if font.css_properties().has_property(property)
        );
        if !protected
            && (legacy_property
                .is_some_and(|name| capture.values.explicit_property(name, flags).is_some())
                || legacy_font)
        {
            return Ok(None);
        }
        Ok(crate::css::resolve_css_section_with_override(
            &providers,
            &capture.nodes,
            property,
            modifier,
            font_modifier.as_ref(),
        )?)
    }

    pub fn get_property(
        &self,
        property: &str,
        state: WidgetPathState,
    ) -> Result<StylePropertyValue, StyleContextError> {
        use StylePropertyValue::{BorderStyle, Color, CornerRadius, Insets, Length, Number};
        if property == "font" {
            return self.get_font(state).map(StylePropertyValue::Font);
        }
        if matches!(property, "-gtk-key-bindings" | "gtk-key-bindings") {
            return self
                .get_key_bindings(state)
                .map(StylePropertyValue::KeyBindings);
        }
        // GTK queries the computed font fields; untyped GTK properties are not gettable.
        if let Some(field) = property.strip_prefix("font-").filter(|field| {
            matches!(
                *field,
                "family" | "style" | "variant" | "weight" | "stretch"
            )
        }) {
            let font = self.get_font(state)?.unwrap_or_default();
            return Ok(match field {
                "family" => StylePropertyValue::FontFamilies(
                    font.family
                        .iter()
                        .flat_map(|family| family.split(','))
                        .map(|family| family.trim().to_owned())
                        .filter(|family| !family.is_empty())
                        .collect(),
                ),
                "style" => StylePropertyValue::FontStyle(font.style),
                "variant" => StylePropertyValue::FontVariant(font.variant),
                "weight" => StylePropertyValue::FontWeight(font.weight),
                _ => StylePropertyValue::FontStretch(font.stretch),
            });
        }
        if property == CSS_ENGINE_PROPERTY {
            let extras = self.capture()?.extra_style_for_state(state)?;
            let name = extras
                .value(CSS_ENGINE_PROPERTY)
                .filter(|name| !name.eq_ignore_ascii_case(CSS_ENGINE_NONE))
                .map(str::to_owned);
            return Ok(StylePropertyValue::Engine(name));
        }
        if crate::css::css_property_is_untyped(property) {
            return Err(StyleContextError::UnsupportedProperty(property.to_owned()));
        }
        let computed = self.computed_for_state(state)?;
        let pixels = |value: u32| Length(f64::from(value));
        Ok(match property {
            "opacity" => Number(computed.opacity),
            "-gtk-dpi" => Number(computed.dpi),
            "color" => Color(computed.color),
            "caret-color" => Color(computed.caret_color),
            "-gtk-secondary-caret-color" => Color(computed.secondary_caret_color),
            "background-color" => Color(computed.background),
            "box-shadow" => StylePropertyValue::BoxShadows(computed.box_shadows),
            "border-image-slice" | "border-image-width" => {
                // Legacy GTK boxed queries resolve percentages against 100 and
                // return raw multipliers, independently of the actual frame size.
                let [top, right, bottom, left] = if property == "border-image-slice" {
                    computed
                        .border_image
                        .slices
                        .map(crate::css::CssBorderImageSlice::value)
                } else {
                    computed
                        .border_image
                        .widths
                        .map(crate::css::CssBorderImageWidth::value)
                };
                Insets(rounded_border(crate::css::CssBorderWidths {
                    top,
                    right,
                    bottom,
                    left,
                }))
            }
            "background-image" => {
                StylePropertyValue::BackgroundImage(computed.background_image.clone())
            }
            "border-image-source" => {
                StylePropertyValue::BorderImage(computed.border_image_source.clone())
            }
            "border-color" | "border-top-color" => Color(computed.border),
            "border-right-color" => Color(computed.border_right),
            "border-bottom-color" => Color(computed.border_bottom),
            "border-left-color" => Color(computed.border_left),
            "border-radius" => Length(
                computed
                    .border_radii
                    .top_left
                    .x
                    .resolve(BORDER_RADIUS_QUERY_PERCENT_BASE)
                    .trunc(),
            ),
            "border-top-left-radius" => CornerRadius(computed.border_radii.top_left),
            "border-top-right-radius" => CornerRadius(computed.border_radii.top_right),
            "border-bottom-right-radius" => CornerRadius(computed.border_radii.bottom_right),
            "border-bottom-left-radius" => CornerRadius(computed.border_radii.bottom_left),
            "border-width" => Insets(rounded_border(computed.border_widths)),
            "border-top-width" => Length(computed.border_widths.top.round()),
            "border-right-width" => Length(computed.border_widths.right.round()),
            "border-bottom-width" => Length(computed.border_widths.bottom.round()),
            "border-left-width" => Length(computed.border_widths.left.round()),
            "border-style" | "border-top-style" => BorderStyle(computed.border_styles.top),
            "border-right-style" => BorderStyle(computed.border_styles.right),
            "border-bottom-style" => BorderStyle(computed.border_styles.bottom),
            "border-left-style" => BorderStyle(computed.border_styles.left),
            "-gtk-outline-top-left-radius" | "outline-top-left-radius" => {
                CornerRadius(computed.outline.radii.top_left)
            }
            "-gtk-outline-top-right-radius" | "outline-top-right-radius" => {
                CornerRadius(computed.outline.radii.top_right)
            }
            "-gtk-outline-bottom-right-radius" | "outline-bottom-right-radius" => {
                CornerRadius(computed.outline.radii.bottom_right)
            }
            "-gtk-outline-bottom-left-radius" | "outline-bottom-left-radius" => {
                CornerRadius(computed.outline.radii.bottom_left)
            }
            "outline-color" => Color(computed.outline.color),
            "outline-width" => Length(computed.outline.width.round()),
            "outline-offset" => Length(computed.outline.offset.round()),
            "outline-style" => BorderStyle(computed.outline.style),
            "min-width" => pixels(computed.minimum_width),
            "min-height" => pixels(computed.minimum_height),
            "font-size" => Length(computed.font_size),
            "padding" => Insets(signed_insets(computed.padding)),
            "margin" => Insets(signed_margin(computed.margin)),
            "margin-left" => Length(f64::from(computed.margin.left)),
            "margin-right" => Length(f64::from(computed.margin.right)),
            "margin-top" => Length(f64::from(computed.margin.top)),
            "margin-bottom" => Length(f64::from(computed.margin.bottom)),
            "padding-left" => pixels(computed.padding.left),
            "padding-right" => pixels(computed.padding.right),
            "padding-top" => pixels(computed.padding.top),
            "padding-bottom" => pixels(computed.padding.bottom),
            _ => return Err(StyleContextError::UnsupportedProperty(property.to_owned())),
        })
    }

    pub fn get(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<StylePropertyValue>, StyleContextError> {
        properties
            .iter()
            .map(|property| self.get_property(property, state))
            .collect()
    }

    pub fn get_valist(
        &self,
        state: WidgetPathState,
        properties: &[&str],
    ) -> Result<Vec<StylePropertyValue>, StyleContextError> {
        self.get(state, properties)
    }

    pub fn get_key_bindings(
        &self,
        state: WidgetPathState,
    ) -> Result<Vec<String>, StyleContextError> {
        self.capture()?.bindings_for_state(state)
    }

    // GTK3.24 implements these deprecated animation entry points as no-ops (state_is_running is
    // false); they imply no renderer animation, timer execution or completed transition.
    pub fn cancel_animations(&self, _region: Option<StyleAnimatableRegion>) {}

    pub fn push_animatable_region(&self, _region: StyleAnimatableRegion) {}

    pub fn pop_animatable_region(&self) {}

    pub fn notify_state_change(
        &self,
        _window: &Window,
        _region: Option<StyleAnimatableRegion>,
        _state: LegacyStyleState,
        _value: bool,
    ) {
    }

    pub fn scroll_animations(&self, _window: &Window, _dx: i32, _dy: i32) {}

    pub fn state_is_running(&self, _state: LegacyStyleState) -> bool {
        false
    }
}

fn rounded_border(widths: crate::css::CssBorderWidths) -> crate::widget_layout::Border {
    // Float-to-int casts saturate, as GtkBorder's gint16 fields clamp out-of-range widths.
    crate::widget_layout::Border {
        left: widths.left.round() as i16,
        right: widths.right.round() as i16,
        top: widths.top.round() as i16,
        bottom: widths.bottom.round() as i16,
    }
}

fn signed_insets(values: crate::widget_paint::WidgetPaintPadding) -> crate::widget_layout::Border {
    let clamp = |value: u32| i16::try_from(value).unwrap_or(i16::MAX);
    crate::widget_layout::Border {
        left: clamp(values.left),
        right: clamp(values.right),
        top: clamp(values.top),
        bottom: clamp(values.bottom),
    }
}

// GtkBorder margins are signed 16-bit values.
fn signed_margin(values: crate::css::CssInsets) -> crate::widget_layout::Border {
    let clamp = |value: i32| value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)) as i16;
    crate::widget_layout::Border {
        left: clamp(values.left),
        right: clamp(values.right),
        top: clamp(values.top),
        bottom: clamp(values.bottom),
    }
}

/// UI-local capture of nodes, provider scopes, legacy values and the computed style.
/// Copied paint values carry nothing back to the contexts.
#[derive(Clone)]
pub struct StyleCapture {
    contexts: Vec<StyleContext>,
    values: StyleProperties,
    modifiers: Vec<Option<StyleModifierCapture>>,
    nodes: Vec<CssNode>,
    scopes: Vec<Vec<Arc<CssStylesheet>>>,
    style_inputs: Vec<crate::css::CssStyleInputs>,
    style_owner_node: usize,
    sources: Vec<(crate::css::WeakCssProvider, u64)>,
    siblings_mode: CssSiblingsMode,
    computed: CssComputedStyle,
}

/// Resolved values compared by later captures to decide whether a style update changed
/// anything observable.
pub(crate) struct StyleValidationSnapshot {
    computed: CssComputedStyle,
    font: Vec<crate::css::CssFontProperties>,
    base_fonts: Vec<Option<crate::text_attributes::TextFontDescription>>,
    style_inputs: Vec<crate::css::CssStyleInputs>,
    bindings: Vec<String>,
}

impl StyleValidationSnapshot {
    pub(crate) fn matches(&self, capture: &StyleCapture) -> Result<bool, StyleContextError> {
        if self.computed != capture.computed || self.style_inputs != capture.style_inputs {
            return Ok(false);
        }
        Ok(self.bindings == capture.binding_names(&capture.nodes)?
            && self.font == capture.font_properties()?
            && self.base_fonts == capture.base_fonts())
    }

    pub(crate) fn changes(&self, capture: &StyleCapture) -> Option<crate::css::CssStyleChange> {
        let mut changes = capture.computed.changes_from(&self.computed);
        let font_inputs_changed = self.style_inputs.len() != capture.style_inputs.len()
            || self
                .style_inputs
                .iter()
                .zip(&capture.style_inputs)
                .any(|(before, after)| before.font != after.font);
        if font_inputs_changed
            || self.font != capture.font_properties().ok()?
            || self.base_fonts != capture.base_fonts()
        {
            changes.font = true;
            changes.text = true;
            changes.size = true;
            changes.clip = true;
            changes.redraw = true;
        }
        Some(changes)
    }
}

fn joined<T>(mut front: Vec<T>, mut back: Vec<T>) -> Vec<T> {
    front.append(&mut back);
    front
}

thread_local! {
    // Outermost first: the contexts of the widgets now measuring, placing or drawing their
    // children, each with its path once a child asked for it. A child continues from its
    // parent's entry instead of walking every ancestor again.
    static TRAVERSAL: RefCell<Vec<TraversalEntry>> = const { RefCell::new(Vec::new()) };
}

struct TraversalEntry {
    context: StyleContextId,
    path: Option<Rc<StylePath>>,
    // The font a child's resolution starts from and what it is after this context's level.
    font: Option<[crate::style_values::StyleFontValue; 2]>,
}

/// Held by a widget while it measures, places or draws its children.
pub(crate) struct StyleTraversal(());

impl Drop for StyleTraversal {
    fn drop(&mut self) {
        TRAVERSAL.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

// A capture before its style is computed.
#[derive(Clone)]
struct StylePath {
    contexts: Vec<StyleContext>,
    nodes: Vec<CssNode>,
    scopes: Vec<Vec<Arc<CssStylesheet>>>,
    modifiers: Vec<Option<StyleModifierCapture>>,
    style_inputs: Vec<crate::css::CssStyleInputs>,
    sources: Vec<(crate::css::WeakCssProvider, u64)>,
    siblings_mode: CssSiblingsMode,
}

impl From<StyleCapture> for StylePath {
    fn from(capture: StyleCapture) -> Self {
        Self {
            contexts: capture.contexts,
            nodes: capture.nodes,
            scopes: capture.scopes,
            modifiers: capture.modifiers,
            style_inputs: capture.style_inputs,
            sources: capture.sources,
            siblings_mode: capture.siblings_mode,
        }
    }
}

impl StyleCapture {
    fn path(leaf: &StyleContext, parent: Option<StylePath>) -> Result<StylePath, StyleContextError> {
        let standalone = leaf.inner.standalone_owner.borrow().is_some()
            || leaf.inner.state.borrow().path.is_some();
        if standalone {
            return Self::standalone_path(leaf, parent);
        }
        let siblings_mode = leaf.siblings_mode();
        // Font resolution walks from root to leaf. Extend the capture it just
        // made instead of rebuilding all ancestor nodes at every level. Saved
        // nodes and standalone paths use different rules as ancestors.
        let parent = parent.filter(|capture| {
            capture.siblings_mode >= siblings_mode
                && capture.contexts.last().is_some_and(|last| {
                    leaf.get_parent().is_some_and(|actual| actual.id() == last.id())
                        && last.inner.state.borrow().saved.is_empty()
                        && last.inner.state.borrow().path.is_none()
                        && last.inner.standalone_owner.borrow().is_none()
                })
        });
        let (contexts, mut nodes, mut scopes, mut style_inputs, mut modifiers, mut sources) =
            if let Some(mut parent) = parent {
                parent.contexts.push(leaf.clone());
                (parent.contexts, parent.nodes, parent.scopes, parent.style_inputs,
                 parent.modifiers, parent.sources)
            } else {
                let mut contexts = vec![leaf.clone()];
                while let Some(parent) = contexts.last().and_then(StyleContext::get_parent) {
                    contexts.push(parent);
                }
                contexts.reverse();
                (contexts, Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new())
            };
        for context in &contexts[nodes.len()..] {
            let defaults = context.style_inputs(context.get_state())?;
            let providers = context.provider_sheets();
            let siblings = context.css_siblings(siblings_mode)?;
            let relief = context.derived_relief()?;
            sources.extend(context.css_sources());
            let state = context.inner.state.borrow();
            let is_leaf = Rc::ptr_eq(&context.inner, &leaf.inner);
            let mut node = if is_leaf {
                state.node.clone()
            } else {
                state
                    .saved
                    .first()
                    .map_or(&state.node, |root| &root.node)
                    .clone()
            };
            if let Some(relief) = relief {
                node = button_relief_node(node, relief)?;
            }
            // A saved leaf matches its stored root declaration first, then the current node.
            match state.saved.first().filter(|_| is_leaf) {
                Some(saved) => {
                    let mut root = saved.node.clone();
                    if let Some(relief) = relief {
                        root = button_relief_node(root, relief)?;
                    }
                    apply_siblings(&mut root, siblings)?;
                    modifiers.push(context.capture_modifier(&providers, saved.flags)?);
                    nodes.push(root);
                    style_inputs.push(context.style_inputs(saved.flags)?);
                    scopes.push(providers.clone());
                }
                None => apply_siblings(&mut node, siblings)?,
            }
            modifiers.push(context.capture_modifier(&providers, state.flags)?);
            nodes.push(node);
            style_inputs.push(defaults);
            scopes.push(providers);
        }
        Ok(StylePath {
            contexts,
            nodes,
            scopes,
            modifiers,
            style_inputs,
            sources,
            siblings_mode,
        })
    }

    fn standalone_path(
        leaf: &StyleContext,
        known_parent: Option<StylePath>,
    ) -> Result<StylePath, StyleContextError> {
        let siblings_mode = leaf.siblings_mode();
        let siblings = leaf.css_siblings(siblings_mode)?;
        let relief = leaf.derived_relief()?;
        let parent = match leaf.get_parent() {
            Some(parent) => Some(
                match known_parent.filter(|known| {
                    known.siblings_mode >= siblings_mode
                        && known
                            .contexts
                            .last()
                            .is_some_and(|last| last.id() == parent.id())
                }) {
                    Some(known) => known,
                    None => parent.style_path()?,
                },
            ),
            None => None,
        };
        let state = leaf.inner.state.borrow();
        let mut nodes = match &state.path {
            Some(path) => path.css_nodes()?,
            None => Vec::new(),
        };
        let mut root = state
            .saved
            .first()
            .map_or(&state.node, |root| &root.node)
            .clone();
        if let Some(relief) = relief {
            root = button_relief_node(root, relief)?;
        }
        if let Some(node) = nodes.last() {
            root.inherit_siblings(node);
            for class in node.classes() {
                root.add_class(class)?;
            }
        }
        apply_siblings(&mut root, siblings)?;
        match nodes.last_mut() {
            Some(node) => *node = root,
            None => nodes.push(root),
        }
        if !state.saved.is_empty() {
            let mut node = state.node.clone();
            if let Some(relief) = relief {
                node = button_relief_node(node, relief)?;
            }
            nodes.push(node);
        }
        // A widget context already inherits its CSS parent capture and its public path is metadata;
        // replaying ancestors would duplicate the tree and lose private gadget sibling positions.
        if state.widget_path {
            let keep = 1 + usize::from(!state.saved.is_empty());
            if nodes.len() > keep {
                nodes.drain(..nodes.len() - keep);
            }
        }
        let providers = leaf.provider_sheets();
        let last = nodes.len() - 1;
        let mut modifiers = vec![None; nodes.len()];
        modifiers[last] = leaf.capture_modifier(&providers, state.flags)?;
        let defaults = leaf.style_inputs(leaf.get_state())?;
        let mut initial_defaults = defaults.clone();
        initial_defaults.font.legacy_size = None;
        initial_defaults.legacy_border_width = None;
        let mut style_inputs = vec![initial_defaults; nodes.len()];
        style_inputs[last] = defaults;
        if let Some(saved) = state.saved.first() {
            modifiers[last - 1] = leaf.capture_modifier(&providers, saved.flags)?;
            style_inputs[last - 1] = leaf.style_inputs(saved.flags)?;
        }
        let mut scopes = vec![providers; nodes.len()];
        // GTK's path node has no matcher without a path: the pathless root gets initial values.
        if state.path.is_none() {
            scopes[0].clear();
            modifiers[0] = None;
        }
        drop(state);
        let mut contexts = Vec::new();
        let mut sources = Vec::new();
        if let Some(parent) = parent {
            contexts = parent.contexts;
            sources = parent.sources;
            // The parent's vectors take this context's entries at their end.
            nodes = joined(parent.nodes, nodes);
            scopes = joined(parent.scopes, scopes);
            modifiers = joined(parent.modifiers, modifiers);
            style_inputs = joined(parent.style_inputs, style_inputs);
        }
        contexts.push(leaf.clone());
        sources.extend(leaf.css_sources());
        Ok(StylePath {
            contexts,
            nodes,
            scopes,
            modifiers,
            style_inputs,
            sources,
            siblings_mode,
        })
    }

    fn resolve(leaf: &StyleContext, path: StylePath) -> Result<Self, StyleContextError> {
        let StylePath {
            contexts,
            nodes,
            scopes,
            modifiers,
            style_inputs,
            sources,
            siblings_mode,
        } = path;
        let values = leaf.style_properties();
        let computed = memoized_style(
            Some(leaf),
            &scopes,
            &nodes,
            &modifiers,
            &style_inputs,
            &values,
            leaf.get_state(),
        )?;
        let mut capture = Self {
            contexts,
            values,
            modifiers,
            style_owner_node: nodes.len() - 1,
            nodes,
            scopes,
            style_inputs,
            sources,
            siblings_mode,
            computed,
        };
        if capture.computed.background_image.is_some() {
            capture.computed = capture.with_images(capture.computed.clone());
        }
        leaf.animate("", &mut capture);
        Ok(capture)
    }

    pub fn extra_style(&self) -> Result<crate::css::CssExtraStyle, StyleContextError> {
        let scopes = borrow_scopes(&self.scopes);
        let scopes: Vec<&[&CssStylesheet]> = scopes.iter().map(Vec::as_slice).collect();
        Ok(crate::css::resolve_css_extras(&scopes, &self.nodes)?)
    }

    fn extra_style_for_state(
        &self,
        flags: WidgetPathState,
    ) -> Result<crate::css::CssExtraStyle, StyleContextError> {
        let mut nodes = self.nodes.clone();
        nodes
            .last_mut()
            .ok_or(StyleContextError::SourceMismatch)?
            .set_state(flags.css_state());
        let scopes = borrow_scopes(&self.scopes);
        let scopes: Vec<&[&CssStylesheet]> = scopes.iter().map(Vec::as_slice).collect();
        Ok(crate::css::resolve_css_extras(&scopes, &nodes)?)
    }

    fn leaf_node(&self) -> Result<&CssNode, StyleContextError> {
        self.nodes.last().ok_or(StyleContextError::SourceMismatch)
    }

    // Appends a child node sharing the last scope; unnamed CSS children drop legacy size inputs.
    fn push_node(&mut self, node: CssNode, unnamed: bool) -> Result<(), StyleContextError> {
        let scope = self
            .scopes
            .last()
            .cloned()
            .ok_or(StyleContextError::SourceMismatch)?;
        let mut defaults = self
            .style_inputs
            .last()
            .cloned()
            .ok_or(StyleContextError::SourceMismatch)?;
        let modifier = if unnamed {
            defaults.font.legacy_size = None;
            defaults.legacy_border_width = None;
            None
        } else {
            self.modifiers.last().cloned().flatten()
        };
        self.style_inputs.push(defaults);
        self.nodes.push(node);
        self.scopes.push(scope);
        self.modifiers.push(modifier);
        Ok(())
    }

    /// Resolve an image using the original declaring sheet and computed color,
    /// including inherited providers. This performs no I/O or image decoding.
    pub fn icon_image_source(
        &self,
        reference: crate::css::CssIconImageReference,
    ) -> Result<crate::css::CssImageSource, StyleContextError> {
        Ok(self
            .scopes
            .iter()
            .flatten()
            .find_map(|sheet| sheet.icon_image_source(reference))
            .ok_or(StyleContextError::SourceMismatch)??)
    }

    /// Reports a failed image load through the declaring provider; false when no captured
    /// mutable provider declared it. A provider reloaded since capture is refused.
    pub(crate) fn report_image_error(
        &self,
        reference: crate::css::CssImageReference,
        url: &crate::css::CssImageUrl,
        error: &dyn fmt::Display,
    ) -> Result<bool, StyleContextError> {
        for (weak, revision) in &self.sources {
            let source = weak.upgrade().ok_or(StyleContextError::SourceMismatch)?;
            if !source.owns_image(reference) {
                continue;
            }
            if source.revision() != *revision {
                return Err(StyleContextError::SourceMismatch);
            }
            let diagnostic = crate::css::css_image_load_error(url, error);
            source
                .report_image_error(reference, *revision, diagnostic)
                .map_err(StyleContextError::Provider)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub fn image_url(
        &self,
        reference: crate::css::CssImageReference,
    ) -> Result<crate::css::CssImageUrl, StyleContextError> {
        self.scopes
            .iter()
            .flatten()
            .find_map(|sheet| sheet.image_url(reference))
            .cloned()
            .ok_or(StyleContextError::SourceMismatch)
    }

    pub(crate) fn validation_snapshot(&self) -> Result<StyleValidationSnapshot, StyleContextError> {
        Ok(StyleValidationSnapshot {
            computed: self.computed.clone(),
            font: self.font_properties()?,
            base_fonts: self.base_fonts(),
            style_inputs: self.style_inputs.clone(),
            bindings: self.binding_names(&self.nodes)?,
        })
    }

    fn base_fonts(&self) -> Vec<Option<crate::text_attributes::TextFontDescription>> {
        self.contexts
            .iter()
            .map(|context| context.inner.services.borrow().font.clone())
            .collect()
    }

    fn font_properties(&self) -> Result<Vec<crate::css::CssFontProperties>, StyleContextError> {
        let mut inherited = crate::text_attributes::TextFontDescription {
            family: self
                .style_inputs
                .first()
                .map(|defaults| defaults.font.family.clone()),
            ..Default::default()
        };
        let mut result = Vec::with_capacity(self.nodes.len());
        for (index, scope) in self.scopes.iter().enumerate() {
            let providers: Vec<_> = scope.iter().map(Arc::as_ref).collect();
            let modifier = self
                .modifiers
                .get(index)
                .and_then(Option::as_ref)
                .and_then(StyleModifierCapture::font_override);
            let properties = crate::css::resolve_css_font_properties(
                &providers,
                &self.nodes[..=index],
                &inherited,
                &self.style_inputs[index].font,
                modifier.as_ref(),
            )?;
            properties.apply(&mut inherited);
            result.push(properties);
        }
        Ok(result)
    }

    fn bindings_for_state(&self, flags: WidgetPathState) -> Result<Vec<String>, StyleContextError> {
        let mut nodes = self.nodes.clone();
        if let Some(last) = nodes.last_mut() {
            last.set_state(flags.css_state());
        }
        self.binding_names(&nodes)
    }

    fn binding_names(&self, nodes: &[CssNode]) -> Result<Vec<String>, StyleContextError> {
        let borrowed = borrow_scopes(&self.scopes);
        let scopes: Vec<&[&CssStylesheet]> = borrowed.iter().map(Vec::as_slice).collect();
        Ok(crate::css::resolve_css_bindings_scoped(&scopes, nodes)?)
    }

    fn style_inputs_for_state(
        &self,
        flags: WidgetPathState,
    ) -> Result<Vec<crate::css::CssStyleInputs>, StyleContextError> {
        let mut defaults = self.style_inputs.clone();
        if self.style_owner_node + 1 == self.nodes.len() {
            if let Some(leaf) = self.contexts.last() {
                defaults[self.style_owner_node] = leaf.style_inputs(flags)?;
            }
        }
        Ok(defaults)
    }

    // Alternative states/classes are resolved on copied nodes. A legacy style
    // query must not publish temporary entry/fallback classes or state changes.
    pub(crate) fn computed_for_state_classes(
        &self,
        flags: WidgetPathState,
        remove: &[&str],
        add: &[&str],
    ) -> Result<CssComputedStyle, StyleContextError> {
        let mut nodes = self.nodes.clone();
        let last = nodes.last_mut().ok_or(StyleContextError::SourceMismatch)?;
        last.set_state(flags.css_state());
        for class in remove {
            last.remove_class(class);
        }
        for class in add {
            last.add_class(class)?;
        }
        let mut modifiers = self.modifiers.clone();
        if let Some(Some(modifier)) = modifiers.last_mut() {
            modifier.flags = flags;
        }
        let computed = memoized_style(
            self.contexts.last(),
            &self.scopes,
            &nodes,
            &modifiers,
            &self.style_inputs_for_state(flags)?,
            &self.values,
            flags,
        )?;
        Ok(self.with_images(computed))
    }

    /// Computed styles of a @keyframes block for the leaf node, found in its providers by
    /// priority: each keyframe's declarations apply above every provider.
    fn keyframe_styles(&self, name: &str) -> Option<crate::css_animation::CssKeyframeStyles> {
        let leaf_scope = self.scopes.last()?;
        let mut sheets: Vec<&Arc<CssStylesheet>> = leaf_scope.iter().collect();
        sheets.reverse();
        sheets.sort_by_key(|sheet| std::cmp::Reverse(sheet.priority()));
        let frames = sheets
            .into_iter()
            .find_map(|sheet| sheet.keyframe_sheets(name))?;
        let flags = self
            .contexts
            .last()
            .map_or(WidgetPathState::NORMAL, StyleContext::get_state);
        let mut styles = Vec::with_capacity(frames.len());
        for (offset, sheet, properties) in frames {
            let mut scopes = self.scopes.clone();
            scopes.last_mut()?.push(Arc::new(sheet));
            let mut modifiers = self.modifiers.clone();
            modifiers.last_mut()?.take();
            let (computed, _) = compute_style_with_modifiers(
                &scopes,
                &self.nodes,
                &modifiers,
                &self.style_inputs,
                &self.values,
                flags,
                None,
            )
            .ok()?;
            styles.push((offset, computed, properties));
        }
        Some(crate::css_animation::CssKeyframeStyles { frames: styles })
    }

    /// Image services of the leaf context: environment resources (else the registered ones),
    /// icon theme and scale, which url(), -gtk-scaled and -gtk-icontheme use.
    pub fn image_services(&self) -> crate::css::CssImageServices {
        let leaf = self.contexts.last();
        let environment = leaf.and_then(StyleContext::get_style_environment);
        crate::css::CssImageServices {
            resources: environment
                .as_ref()
                .and_then(|environment| environment.0.image_resources.borrow().clone())
                .or_else(|| {
                    Some(crate::resource_registry::ResourceRegistry::get_default().namespace())
                }),
            icon_theme: environment.as_ref().and_then(|environment| {
                environment
                    .0
                    .icon_theme
                    .borrow()
                    .as_ref()
                    .map(|binding| binding.source.clone())
            }),
            scale: leaf.map_or(1, |leaf| leaf.get_scale().max(1).unsigned_abs()),
        }
    }

    // GTK loads url() images while computing: each decodes once through its sheet's cache and
    // a failure is reported once through the declaring provider; icon themes and scale attach.
    fn with_images(&self, mut computed: CssComputedStyle) -> CssComputedStyle {
        let Some(image) = computed.background_image.as_mut() else {
            return computed;
        };
        let services = self.image_services();
        for url in image.urls() {
            if let Err(error) = url.load(services.resources.as_ref()) {
                let _ = self.report_image_error(url.reference(), url.url(), &error);
            }
        }
        image.attach_services(&services);
        computed
    }

    /// Derive an unnamed-owner CSS child sharing this capture's scopes; id/classes are
    /// independent.
    pub fn child(
        mut self,
        name: &str,
        classes: &[&str],
        flags: WidgetPathState,
    ) -> Result<Self, StyleContextError> {
        let node = CssNode::new(name, None, classes, flags.css_state())?;
        self.push_node(node, true)?;
        self.recompute(flags)?;
        // Gadget nodes animate too, each with its own state in the owning context.
        if let Some(leaf) = self.contexts.last().cloned() {
            let key = self.nodes[self.style_owner_node + 1..]
                .iter()
                .map(|node| format!("{}.{}", node.name(), node.classes().join(".")))
                .collect::<Vec<_>>()
                .join("/");
            leaf.animate(&key, &mut self);
        }
        Ok(self)
    }

    pub(crate) fn with_siblings(
        mut self,
        siblings: &[CssNode],
        position: CssSiblingPosition,
        flags: WidgetPathState,
    ) -> Result<Self, StyleContextError> {
        if siblings.len() != position.count() as usize {
            return Err(StyleContextError::SourceMismatch);
        }
        self.nodes
            .last_mut()
            .ok_or(StyleContextError::SourceMismatch)?
            .set_siblings(siblings, position.index() as usize)?;
        self.recompute(flags)?;
        Ok(self)
    }

    fn recompute(&mut self, flags: WidgetPathState) -> Result<(), StyleContextError> {
        let computed = memoized_style(
            self.contexts.last(),
            &self.scopes,
            &self.nodes,
            &self.modifiers,
            &self.style_inputs_for_state(flags)?,
            &self.values,
            flags,
        )?;
        self.computed = self.with_images(computed);
        Ok(())
    }

    pub(crate) fn opacity(&self) -> f64 {
        self.computed.opacity
    }

    pub fn computed(&self) -> CssComputedStyle {
        self.computed.clone()
    }

    /// Owned paint style; rendering is caller-driven with no native discovery. A nonempty
    /// image requires paint_style_with_background.
    pub fn paint_style(
        &self,
        base: WidgetPaintStyle,
    ) -> Result<WidgetPaintStyle, StyleContextError> {
        Ok(self.computed.apply_to_paint(base)?)
    }

    pub fn paint_style_with_background(
        &self,
        base: WidgetPaintStyle,
    ) -> Result<CssBackgroundPaintStyle, StyleContextError> {
        Ok(self.computed.apply_to_background_paint(base)?)
    }
}

fn borrow_scopes(scopes: &[Vec<Arc<CssStylesheet>>]) -> Vec<Vec<&CssStylesheet>> {
    scopes
        .iter()
        .map(|scope| scope.iter().map(Arc::as_ref).collect())
        .collect()
}

/// Direct subscriptions for one context path without recursion; parent repair or
/// ancestor death requires a new watch. Dropping it disconnects every handler.
pub struct StyleWatch {
    handlers: Vec<(WeakStyleContext, HandlerId)>,
}

impl Drop for StyleWatch {
    fn drop(&mut self) {
        for (context, handler) in &self.handlers {
            if let Some(context) = context.upgrade() {
                context.disconnect_changed(*handler);
            }
        }
    }
}

/// Private named CSS child node under one context; it follows the parent widget's state flags
/// and notifies when any context on the parent path changes.
pub(crate) struct StyleChild(Rc<StyleChildInner>);

struct StyleChildInner {
    parent: StyleContext,
    name: String,
    classes: Vec<String>,
    flags: Cell<WidgetPathState>,
    watch: RefCell<Option<StyleWatch>>,
    changed: Signal<()>,
}

impl StyleContext {
    pub(crate) fn named_child(
        &self,
        name: &str,
        classes: &[&str],
        flags: WidgetPathState,
    ) -> Result<StyleChild, StyleContextError> {
        CssNode::new(name, None, classes, flags.css_state())?;
        let child = StyleChild(Rc::new(StyleChildInner {
            parent: self.clone(),
            name: name.to_owned(),
            classes: classes.iter().map(|class| (*class).to_owned()).collect(),
            flags: Cell::new(flags),
            watch: RefCell::new(None),
            changed: Signal::new(),
        }));
        let weak = Rc::downgrade(&child.0);
        let watch = self.watch_path(move |_| {
            if let Some(inner) = weak.upgrade() {
                StyleChild(inner).parent_changed();
            }
        });
        *child.0.watch.borrow_mut() = Some(watch);
        Ok(child)
    }
}

impl StyleChild {
    // Follows the parent widget's current state flags.
    fn synchronize_flags(&self) {
        let flags =
            self.0.parent.widget().and_then(|widget| {
                WidgetPathState::from_bits(widget.get_state_flags().bits()).ok()
            });
        if let Some(flags) = flags {
            self.0.flags.set(flags);
        }
    }

    fn parent_changed(&self) {
        self.synchronize_flags();
        self.0.changed.emit(&());
    }

    pub(crate) fn connect_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub(crate) fn disconnect_changed(&self, handler: HandlerId) {
        self.0.changed.disconnect(handler);
    }

    /// Stops following the parent path.
    pub(crate) fn detach(&self) {
        drop(self.0.watch.borrow_mut().take());
    }

    pub(crate) fn capture(&self) -> Result<StyleCapture, StyleContextError> {
        self.synchronize_flags();
        let classes: Vec<&str> = self.0.classes.iter().map(String::as_str).collect();
        self.0
            .parent
            .capture()?
            .child(&self.0.name, &classes, self.0.flags.get())
    }
}

#[derive(Clone)]
struct StyleModifierSource {
    provider: StyleProviderId,
    sheet: Arc<CssStylesheet>,
    values: StyleProperties,
    font_size: Option<f64>,
}

#[derive(Clone)]
struct StyleModifierCapture {
    provider: usize,
    values: StyleProperties,
    flags: WidgetPathState,
    font_size: Option<f64>,
}

impl StyleModifierCapture {
    fn font_override(&self) -> Option<crate::css::CssFontOverride> {
        let StyleValue::Font(font) = self.values.explicit_property("font", self.flags)? else {
            return None;
        };
        Some(crate::css::CssFontOverride {
            priority: STYLE_MODIFIER_PRIORITY,
            provider: self.provider,
            properties: font.css_properties(),
        })
    }

    fn resolve(&self) -> Result<CssPropertyOverride, StyleContextError> {
        let color = |name| -> Result<Option<ProfiledColor>, StyleContextError> {
            match self.values.explicit_property(name, self.flags) {
                Some(StyleValue::Color(color)) => color
                    .resolve(Some(&self.values))
                    .and_then(|color| {
                        color
                            .to_profiled(crate::color::RgbProfile::Srgb)
                            .map_err(|_| crate::style_values::StyleValueError::ColorDomain)
                    })
                    .map(Some)
                    .map_err(StyleContextError::Value),
                None => Ok(None),
                _ => Err(StyleContextError::UnsupportedProperty(name.to_owned())),
            }
        };
        Ok(CssPropertyOverride {
            priority: STYLE_MODIFIER_PRIORITY,
            provider: self.provider,
            color: color("color")?,
            background: color("background-color")?,
            font_size: self.font_size,
        })
    }
}

/// Resolutions remembered per leaf context, most recent first.
const STYLE_COMPUTE_MEMO_ENTRIES: usize = 8;

// A remembered pure CSS resolution: sheets compare by identity, nodes, inputs and state by value;
// only captures with empty legacy and modifier values are kept (GTK's per-node computed style).
struct StyleComputeEntry {
    scopes: Vec<Vec<Arc<CssStylesheet>>>,
    nodes: Vec<CssNode>,
    modifiers: Vec<Option<(usize, WidgetPathState, Option<f64>)>>,
    style_inputs: Vec<crate::css::CssStyleInputs>,
    flags: WidgetPathState,
    // Shared, so that reordering the entries moves pointers and not whole styles.
    computed: Rc<CssComputedStyle>,
    // The pure cascade behind `computed`: a child's cascade continues from it.
    cascade: Rc<crate::css::CssCascade>,
}

fn modifier_key(
    modifiers: &[Option<StyleModifierCapture>],
) -> Vec<Option<(usize, WidgetPathState, Option<f64>)>> {
    modifiers
        .iter()
        .map(|modifier| {
            modifier
                .as_ref()
                .map(|modifier| (modifier.provider, modifier.flags, modifier.font_size))
        })
        .collect()
}

impl StyleComputeEntry {
    fn matches(
        &self,
        scopes: &[Vec<Arc<CssStylesheet>>],
        nodes: &[CssNode],
        modifiers: &[Option<StyleModifierCapture>],
        style_inputs: &[crate::css::CssStyleInputs],
        flags: WidgetPathState,
    ) -> bool {
        self.flags == flags && self.matches_inputs(scopes, nodes, modifiers, style_inputs)
    }

    // The inputs of the cascade alone: the state only selects legacy values afterwards.
    fn matches_inputs(
        &self,
        scopes: &[Vec<Arc<CssStylesheet>>],
        nodes: &[CssNode],
        modifiers: &[Option<StyleModifierCapture>],
        style_inputs: &[crate::css::CssStyleInputs],
    ) -> bool {
        self.scopes.len() == scopes.len()
            && self.scopes.iter().zip(scopes).all(|(known, scope)| {
                known.len() == scope.len()
                    && known
                        .iter()
                        .zip(scope)
                        .all(|(known, sheet)| Arc::ptr_eq(known, sheet))
            })
            && self.nodes == nodes
            && self.style_inputs == style_inputs
            && self.modifiers == modifier_key(modifiers)
    }
}

// compute_style_with_modifiers through the leaf context's memo when the inputs allow it.
fn memoized_style(
    leaf: Option<&StyleContext>,
    scopes: &[Vec<Arc<CssStylesheet>>],
    nodes: &[CssNode],
    modifiers: &[Option<StyleModifierCapture>],
    style_inputs: &[crate::css::CssStyleInputs],
    values: &StyleProperties,
    flags: WidgetPathState,
) -> Result<CssComputedStyle, StyleContextError> {
    let compute = |resume: Option<&crate::css::CssCascade>| {
        compute_style_with_modifiers(scopes, nodes, modifiers, style_inputs, values, flags, resume)
    };
    let remembered = values.is_empty()
        && modifiers
            .iter()
            .flatten()
            .all(|modifier| modifier.values.is_empty());
    let Some(leaf) = leaf.filter(|_| remembered) else {
        return Ok(compute(None)?.0);
    };
    {
        let mut memo = leaf.inner.computed_memo.borrow_mut();
        let found = memo
            .iter()
            .position(|entry| entry.matches(scopes, nodes, modifiers, style_inputs, flags));
        if let Some(index) = found {
            if index != 0 {
                memo[..=index].rotate_right(1);
            }
            return Ok((*memo[0].computed).clone());
        }
    }
    // The parent's own style was resolved from a prefix of these inputs: continue from there.
    let resume = leaf.get_parent().and_then(|parent| {
        let memo = parent.inner.computed_memo.borrow();
        memo.iter()
            .find(|entry| {
                let depth = entry.cascade.depth();
                depth < nodes.len()
                    && entry.matches_inputs(
                        &scopes[..depth],
                        &nodes[..depth],
                        &modifiers[..depth],
                        &style_inputs[..depth],
                    )
            })
            .map(|entry| entry.cascade.clone())
    });
    let (computed, cascade) = compute(resume.as_deref())?;
    let mut memo = leaf.inner.computed_memo.borrow_mut();
    memo.truncate(STYLE_COMPUTE_MEMO_ENTRIES - 1);
    memo.insert(
        0,
        StyleComputeEntry {
            scopes: scopes.to_vec(),
            nodes: nodes.to_vec(),
            modifiers: modifier_key(modifiers),
            style_inputs: style_inputs.to_vec(),
            flags,
            computed: Rc::new(computed.clone()),
            cascade: Rc::new(cascade),
        },
    );
    Ok(computed)
}

fn compute_style_with_modifiers(
    scopes: &[Vec<Arc<CssStylesheet>>],
    nodes: &[CssNode],
    modifiers: &[Option<StyleModifierCapture>],
    style_inputs: &[crate::css::CssStyleInputs],
    values: &StyleProperties,
    flags: WidgetPathState,
    resume: Option<&crate::css::CssCascade>,
) -> Result<(CssComputedStyle, crate::css::CssCascade), StyleContextError> {
    let borrowed = borrow_scopes(scopes);
    let scopes: Vec<&[&CssStylesheet]> = borrowed.iter().map(Vec::as_slice).collect();
    let overrides = modifiers
        .iter()
        .map(|modifier| {
            modifier
                .as_ref()
                .map(StyleModifierCapture::resolve)
                .transpose()
        })
        .collect::<Result<Vec<_>, _>>()?;
    let cascade = crate::css::resolve_css_scoped_resuming(
        &scopes,
        &overrides,
        style_inputs,
        nodes,
        resume,
    )?;
    let mut computed = cascade.computed().clone();
    let modifier = overrides.last().and_then(Option::as_ref);
    let locked = crate::style_values::StyleValueOverrides {
        foreground: modifier
            .and_then(|modifier| modifier.color)
            .map(|_| computed.color),
        background: modifier
            .and_then(|modifier| modifier.background)
            .map(|_| computed.background),
        font_size: Some(computed.font_size),
    };
    let mut legacy = values
        .apply_to_computed(flags, computed.clone(), locked)
        .map_err(StyleContextError::Value)?;
    // Legacy foreground overrides precede CSS currentColor consumers: resolve the palette once,
    // then recompute only CSS dependencies (reapplying symbolic alpha/mix would change it).
    if locked.foreground.is_none() && legacy.color != computed.color {
        computed = crate::css::resolve_css_scoped_with_final_color(
            &scopes,
            &overrides,
            style_inputs,
            nodes,
            Some(legacy.color),
        )?;
        if values
            .explicit_property("background-color", flags)
            .is_none()
        {
            legacy.background = computed.background;
        }
        if values.explicit_property("border-color", flags).is_none() {
            legacy.border = computed.border;
            legacy.border_right = computed.border_right;
            legacy.border_bottom = computed.border_bottom;
            legacy.border_left = computed.border_left;
        }
        legacy.caret_color = computed.caret_color;
        legacy.secondary_caret_color = computed.secondary_caret_color;
        legacy.background_image = computed.background_image.clone();
        legacy.box_shadows = computed.box_shadows;
    }
    if let Some(modifier) = modifier {
        if modifier.color.is_some() {
            legacy.color = computed.color;
        }
        if modifier.background.is_some() {
            legacy.background = computed.background;
        }
        if modifier.font_size.is_some() {
            legacy.font_size = computed.font_size;
        }
    }
    Ok((legacy, cascade))
}

struct StyleContextServices {
    legacy_cursor_colors: [Option<crate::color::GdkRgba>; LEGACY_CURSOR_COLOR_PROPERTIES.len()],
    screen: Option<crate::gdk_desktop::GdkScreen>,
    environment: Option<StyleEnvironment>,
    clock: Option<crate::frame_pacing::GdkFrameClock>,
    values: StyleProperties,
    modifier: Option<StyleModifierSource>,
    icons: crate::icon_set::IconFactories,
    font: Option<crate::text_attributes::TextFontDescription>,
    settings: Option<StyleFontSettings>,
    text_screen: Option<StyleFontScreen>,
    /// One animator per CSS node of this context: "" is its own node, gadget children are
    /// keyed by their node path below it.
    animators: BTreeMap<String, Box<crate::css_animation::StyleAnimator>>,
    animation_tick: Option<StyleAnimationTick>,
    /// The last parsed gtk-font-name with the family, size and absolute flag it set.
    font_name: Option<(String, StyleFontNameDefaults)>,
}

#[derive(Clone, Default)]
struct StyleFontNameDefaults {
    family: Option<String>,
    size: Option<(f64, bool)>,
}

// While transitions or animations run, the frame clock keeps updating and each update
// invalidates the context, as GTK's style tick callback.
struct StyleAnimationTick {
    clock: crate::frame_pacing::GdkFrameClock,
    handler: HandlerId,
}

impl Drop for StyleAnimationTick {
    fn drop(&mut self) {
        self.clock.disconnect(self.handler);
        let _ = self.clock.end_updating();
    }
}

struct StyleFontScreen {
    source: crate::gdk_desktop::GdkNativeScreen,
    handler: HandlerId,
}

impl Drop for StyleFontScreen {
    fn drop(&mut self) {
        self.source.disconnect(self.handler);
    }
}

struct StyleFontSettings {
    source: crate::settings::Settings,
    handler: HandlerId,
}

impl Drop for StyleFontSettings {
    fn drop(&mut self) {
        self.source.disconnect(self.handler);
    }
}

impl Default for StyleContextServices {
    fn default() -> Self {
        Self {
            legacy_cursor_colors: [None; LEGACY_CURSOR_COLOR_PROPERTIES.len()],
            screen: None,
            environment: None,
            clock: None,
            values: StyleProperties::new(
                crate::style_values::StylePropertyRegistry::with_paint_properties(),
            ),
            modifier: None,
            icons: crate::icon_set::IconFactories::new(),
            font: None,
            settings: None,
            text_screen: None,
            animators: BTreeMap::new(),
            animation_tick: None,
            font_name: None,
        }
    }
}

struct ScreenProvider {
    screen: crate::gdk_desktop::GdkScreen,
    provider: StyleProvider<StyleScreenProviderId>,
}

// Built-in fallback theme at priority 0 (below STYLE_PROVIDER_PRIORITY_FALLBACK = 1).
// System themes (200), settings (400), application styles (600), user CSS (800), and any
// caller-added fallback providers override these defaults cleanly.
const CONTROL_DEFAULTS: &str = "
    window { background-color: #edeef0; color: #202329; font-size: 14px; }
    window.popup { background-color: transparent; }
    frame > border { border: 1px solid rgba(128,128,128,0.55); padding: 5px; }
    frame > border.flat { border: 0; padding: 0; }
    menu { background-color: #ffffff; color: #202329; border: 1px solid #d5d7dc; border-radius: 12px; padding: 6px; }
    menuitem { background-color: transparent; color: #202329; border-radius: 6px; padding: 6px 12px; margin: 1px 0; }
    menuitem:hover, menuitem:selected { background-color: #d8e5f8; color: #202329; }
    menuitem:disabled { color: #8c93a0; }
    menu separator { min-height: 1px; background-color: #e4e6ea; margin: 5px 6px; }
    menubar { background-color: #f6f6f7; color: #202329; border-bottom: 1px solid #dcdee2; padding: 0 6px; }
    menubar > menuitem { border-radius: 6px; padding: 5px 10px; margin: 0 1px; }
    menubar > menuitem:hover, menubar > menuitem:selected { background-color: #d8e5f8; color: #202329; }
    notebook > header { background-color: #e6e8eb; padding: 4px 2px 0 2px; }
    notebook tab { background-color: #cdd1d6; border-radius: 7px 7px 0 0; margin: 0 2px; padding: 3px 6px; border-bottom: 2px solid transparent; }
    notebook tab:hover { background-color: #d5e5fa; }
    notebook tab:checked { background-color: #ffffff; border-bottom-color: #346bcf; }
    button, entry, combobox { border-radius: 8px; }
    button, entry { background-color: #ffffff; color: #202329; border: 1px solid #abb2be; padding: 5px 9px; }
    button:hover { background-color: #d8e5f8; border-color: #3869bb; }
    button:active { background-color: #bfd6f6; border-color: #2b5499; }
    button:focus, entry:focus { border-color: #3869bb; }
    button:disabled, entry:disabled { color: #8c93a0; background-color: #f3f4f6; }
    textview, text { background-color: #ffffff; color: #202329; }
    textview selection, text selection, entry selection { background-color: #bfd6fb; color: #10274a; }
    scrollbar { background-color: #f3f4f5; }
    scrollbar button { min-width: 12px; min-height: 12px; padding: 1px; border: 0; border-radius: 0; background-color: transparent; }
    scrollbar button:hover { background-color: #e2e5ea; border: 0; }
    scrollbar button:active { background-color: #cfd4dc; border: 0; }
    switch { background-color: #8a9099; border-radius: 10px; padding: 2px; }
    switch:checked { background-color: #316bca; }
    switch slider { background-color: #ffffff; border-radius: 8px; }
    scrollbar slider { background-color: #8a9099; min-width: 8px; min-height: 8px; border-radius: 4px; }
    scrollbar.vertical slider { min-height: 20px; }
    scrollbar.horizontal slider { min-width: 20px; }
    scrollbar:hover slider { background-color: #687789; }
    check { border-radius: 4px; }
    progressbar trough, progressbar progress { border-radius: 50px; }
    .titlebar.default-decoration { background-color: #f3f4f6; color: #202329; border-bottom: 1px solid #d5d7dc; padding: 4px 8px; min-height: 32px; }
    .titlebar.default-decoration .title { color: #202329; font-weight: bold; }
    .titlebar.default-decoration button.titlebutton { background-color: #e4e6eb; color: #202329; border: 0; border-radius: 12px; min-width: 24px; min-height: 24px; padding: 0; }
    .titlebar.default-decoration button.titlebutton:hover { background-color: #d3d7df; }
    .titlebar.default-decoration button.titlebutton.close:hover { background-color: #e05252; color: #ffffff; }
";

struct StyleEnvironmentInner {
    defaults: Arc<CssStylesheet>,
    providers: RefCell<Vec<ScreenProvider>>,
    contexts: RefCell<Vec<WeakStyleContext>>,
    image_resources: RefCell<Option<crate::image::ImageResourceNamespace>>,
    icon_theme: RefCell<Option<StyleIconTheme>>,
}

struct StyleIconTheme {
    source: crate::icon_theme::IconTheme,
    handler: HandlerId,
}

impl Drop for StyleIconTheme {
    fn drop(&mut self) {
        self.source.disconnect_changed(self.handler);
    }
}

/// Screen-scoped providers shared by registered contexts; edits invalidate every live
/// context bound to that screen and environment.
#[derive(Clone)]
pub struct StyleEnvironment(Rc<StyleEnvironmentInner>);

impl Default for StyleEnvironment {
    fn default() -> Self {
        Self::new()
    }
}

impl StyleEnvironment {
    pub fn new() -> Self {
        Self(Rc::new(StyleEnvironmentInner {
            defaults: Arc::new(
                CssStylesheet::parse(CONTROL_DEFAULTS, 0).expect("built-in HexTk CSS"),
            ),
            providers: RefCell::new(Vec::new()),
            contexts: RefCell::new(Vec::new()),
            image_resources: RefCell::new(None),
            icon_theme: RefCell::new(None),
        }))
    }

    /// Resource namespace that resource:// CSS images of registered contexts decode from.
    pub fn set_image_resources(&self, resources: Option<&crate::image::ImageResourceNamespace>) {
        *self.0.image_resources.borrow_mut() = resources.cloned();
        self.invalidate_contexts();
    }

    /// Icon theme that -gtk-icontheme() images of registered contexts look icons up in, as
    /// GTK's per-screen icon theme.
    pub fn set_icon_theme(&self, theme: Option<&crate::icon_theme::IconTheme>) {
        let binding = theme.map(|source| {
            let weak = Rc::downgrade(&self.0);
            let handler = source.connect_changed(move |_| {
                if let Some(inner) = weak.upgrade() {
                    StyleEnvironment(inner).invalidate_contexts();
                }
            });
            StyleIconTheme {
                source: source.clone(),
                handler,
            }
        });
        let retired = self.0.icon_theme.replace(binding);
        drop(retired);
        self.invalidate_contexts();
    }

    fn invalidate_contexts(&self) {
        let contexts: Vec<_> = self
            .0
            .contexts
            .borrow()
            .iter()
            .filter_map(WeakStyleContext::upgrade)
            .collect();
        for context in contexts {
            if context
                .get_style_environment()
                .is_some_and(|current| self.same_environment(&current))
            {
                context.invalidate();
            }
        }
    }

    pub fn same_environment(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    /// Readmitting the same provider for a screen replaces its old admission.
    pub fn add_css_provider_for_screen(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        source: &crate::css::CssProvider,
        priority: u32,
    ) -> StyleScreenProviderId {
        self.remove_css_provider_for_screen(screen, source);
        let weak = Rc::downgrade(&self.0);
        let refreshed = screen.clone();
        let handler = source.connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                StyleEnvironment(inner).invalidate_screen(&refreshed, true);
            }
        });
        let binding = CssSourceBinding::new(source, handler, priority);
        self.push_provider(screen, ProviderSource::Css(binding))
    }

    pub fn remove_css_provider_for_screen(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        source: &crate::css::CssProvider,
    ) {
        let id = self.0.providers.borrow().iter().find_map(|entry| {
            (&entry.screen == screen
                && entry
                    .provider
                    .css_source()
                    .is_some_and(|old| old.same_provider(source)))
            .then_some(entry.provider.id)
        });
        if let Some(id) = id {
            let _ = self.remove_provider_for_screen(screen, id);
        }
    }

    pub fn add_provider_for_screen(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        sheet: Arc<CssStylesheet>,
    ) -> StyleScreenProviderId {
        self.push_provider(screen, ProviderSource::Sheet(sheet))
    }

    fn push_provider(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        source: ProviderSource,
    ) -> StyleScreenProviderId {
        let id = StyleScreenProviderId(OwnerId::new());
        self.0.providers.borrow_mut().push(ScreenProvider {
            screen: screen.clone(),
            provider: StyleProvider { id, source },
        });
        self.invalidate_screen(screen, true);
        id
    }

    pub fn remove_provider_for_screen(
        &self,
        screen: &crate::gdk_desktop::GdkScreen,
        id: StyleScreenProviderId,
    ) -> Result<(), StyleContextError> {
        let removed = {
            let mut providers = self.0.providers.borrow_mut();
            let index = providers
                .iter()
                .position(|entry| entry.provider.id == id && &entry.screen == screen)
                .ok_or(StyleContextError::MissingProvider)?;
            providers.remove(index)
        };
        drop(removed);
        self.invalidate_screen(screen, true);
        Ok(())
    }

    /// GTK resets the widgets of the screen's toplevels; standalone contexts are left.
    pub fn reset_widgets(&self, screen: &crate::gdk_desktop::GdkScreen) {
        self.invalidate_screen(screen, false);
    }

    // A screen provider change reaches every context of the screen, as GTK's cascade does.
    fn invalidate_screen(&self, screen: &crate::gdk_desktop::GdkScreen, standalone: bool) {
        let contexts: Vec<_> = {
            let mut contexts = self.0.contexts.borrow_mut();
            contexts.retain(|context| context.inner.strong_count() > 0);
            contexts
                .iter()
                .filter_map(WeakStyleContext::upgrade)
                .collect()
        };
        for context in contexts {
            let matches = {
                let services = context.inner.services.borrow();
                (standalone || context.inner.standalone_owner.borrow().is_none())
                    && services.screen.as_ref() == Some(screen)
                    && services
                        .environment
                        .as_ref()
                        .is_some_and(|environment| Rc::ptr_eq(&environment.0, &self.0))
            };
            if matches {
                context.invalidate();
            }
        }
    }

    fn register(&self, context: &StyleContext) {
        let mut contexts = self.0.contexts.borrow_mut();
        contexts.retain(|known| known.inner.strong_count() > 0);
        if !contexts
            .iter()
            .any(|known| known.inner.ptr_eq(&Rc::downgrade(&context.inner)))
        {
            contexts.push(context.downgrade());
        }
    }
}

// Screen, clock, legacy values and the widget modifier provider.
impl StyleContext {
    pub fn set_screen(
        &self,
        screen: Option<&crate::gdk_desktop::GdkScreen>,
        environment: Option<&StyleEnvironment>,
    ) {
        // GTK refuses a NULL screen and keeps the bound one.
        if screen.is_none() {
            return;
        }
        let (same_screen, same_environment) = {
            let services = self.inner.services.borrow();
            let same_environment = match (&services.environment, environment) {
                (Some(current), Some(next)) => current.same_environment(next),
                (None, None) => true,
                _ => false,
            };
            (services.screen.as_ref() == screen, same_environment)
        };
        if same_screen && same_environment {
            return;
        }
        if let Some(environment) = environment {
            environment.register(self);
        }
        {
            let mut services = self.services_mut();
            services.screen = screen.cloned();
            services.environment = environment.cloned();
        }
        self.invalidate();
        if !same_screen {
            self.inner.notify.emit(&"screen");
        }
    }

    pub fn get_screen(&self) -> Option<crate::gdk_desktop::GdkScreen> {
        self.inner.services.borrow().screen.clone()
    }

    /// The style environment whose screen providers this context resolves, if bound.
    pub fn get_style_environment(&self) -> Option<StyleEnvironment> {
        self.inner.services.borrow().environment.clone()
    }

    fn any_sheet(&self, mut predicate: impl FnMut(&CssStylesheet) -> bool) -> bool {
        let mut current = Some(self.clone());
        while let Some(context) = current {
            {
                let services = context.inner.services.borrow();
                if let (Some(screen), Some(environment)) = (&services.screen, &services.environment)
                {
                    if predicate(&environment.0.defaults) {
                        return true;
                    }
                    let providers = environment.0.providers.borrow();
                    if providers
                        .iter()
                        .filter(|entry| &entry.screen == screen)
                        .any(|entry| predicate(&entry.provider.sheet()))
                    {
                        return true;
                    }
                }
            }
            if context
                .inner
                .state
                .borrow()
                .providers
                .iter()
                .any(|provider| predicate(&provider.sheet()))
            {
                return true;
            }
            current = context.get_parent();
        }
        false
    }

    pub(crate) fn may_use_css_opacity(&self) -> bool {
        self.any_sheet(CssStylesheet::uses_opacity)
    }

    fn siblings_mode(&self) -> CssSiblingsMode {
        let mut mode = CssSiblingsMode::None;
        let _ = self.any_sheet(|sheet| {
            if sheet.uses_sibling_nodes() {
                mode = CssSiblingsMode::Full;
                return true;
            }
            if sheet.uses_sibling_position() {
                mode = CssSiblingsMode::PositionOnly;
            }
            false
        });
        mode
    }

    fn screen_providers(&self) -> Vec<Arc<CssStylesheet>> {
        let services = self.inner.services.borrow();
        let (Some(screen), Some(environment)) = (&services.screen, &services.environment) else {
            return Vec::new();
        };
        let providers = environment.0.providers.borrow();
        std::iter::once(environment.0.defaults.clone())
            .chain(
                providers
                    .iter()
                    .filter(|entry| &entry.screen == screen)
                    .map(|entry| entry.provider.sheet()),
            )
            .collect()
    }

    // GtkCssAnimatedStyle: with a frame clock (GTK's timestamp) and gtk-enable-animations,
    // the unanimated style advances transitions and keyframe animations at the frame time.
    fn animate(&self, node: &str, capture: &mut StyleCapture) {
        if self
            .inner
            .services
            .borrow()
            .animators
            .get(node)
            .is_some_and(|animator| animator.unchanged_static(&capture.computed))
        {
            return;
        }
        let Some(clock) = self.get_frame_clock() else {
            return;
        };
        let enabled = self
            .widget()
            .is_none_or(|widget| widget.setting_boolean("gtk-enable-animations", true));
        let Ok(now) = clock.get_frame_time() else {
            return;
        };
        if !enabled {
            return;
        }
        let mut animator = self
            .inner
            .services
            .borrow_mut()
            .animators
            .remove(node)
            .unwrap_or_default();
        let (shown, _) = animator.advance(capture.computed.clone(), now, &|name| {
            capture.keyframe_styles(name)
        });
        let (running, ticking) = {
            let mut services = self.services_mut();
            services.animators.insert(node.to_owned(), animator);
            (
                services
                    .animators
                    .values()
                    .any(|animator| animator.running()),
                services.animation_tick.is_some(),
            )
        };
        // Clock calls run outside the services borrow: they can drive a frame synchronously.
        if running && !ticking {
            let weak = self.downgrade();
            let handler =
                clock.connect_phase(crate::frame_pacing::GdkFramePhase::Update, move |_| {
                    if let Some(context) = weak.upgrade() {
                        context.invalidate();
                    }
                });
            let tick = StyleAnimationTick { clock, handler };
            let _ = tick.clock.begin_updating();
            self.services_mut().animation_tick = Some(tick);
        } else if !running && ticking {
            let retired = self.services_mut().animation_tick.take();
            drop(retired);
        }
        capture.computed = shown;
    }

    /// GTK notifies "paint-clock" on a change and emits no "changed".
    pub fn set_frame_clock(&self, clock: Option<&crate::frame_pacing::GdkFrameClock>) {
        let same = match (self.get_frame_clock(), clock) {
            (Some(current), Some(next)) => current.same_object(next),
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        let (retired, tick) = {
            let mut services = self.services_mut();
            let tick = services.animation_tick.take();
            (std::mem::replace(&mut services.clock, clock.cloned()), tick)
        };
        drop(tick);
        drop(retired);
        self.inner.notify.emit(&"paint-clock");
    }

    // Terminal widget teardown retires only its clock service without sending invalidations.
    pub(crate) fn retire_widget_frame_clock(&self) {
        let (retired, tick) = {
            let mut services = self.services_mut();
            (services.clock.take(), services.animation_tick.take())
        };
        drop(tick);
        drop(retired);
    }

    pub fn get_frame_clock(&self) -> Option<crate::frame_pacing::GdkFrameClock> {
        self.inner.services.borrow().clock.clone()
    }

    pub fn frame_time(&self) -> Result<Option<i64>, StyleContextError> {
        self.get_frame_clock()
            .map(|clock| {
                clock
                    .get_frame_time()
                    .map_err(|_| StyleContextError::SourceMismatch)
            })
            .transpose()
    }

    pub fn set_style_properties(&self, properties: &StyleProperties) {
        let retired = std::mem::replace(
            &mut self.services_mut().values,
            properties.clone(),
        );
        drop(retired);
        self.invalidate();
    }

    /// The widget modifier values, admitted on first use as an empty provider at modifier
    /// priority so CSS rank decides between modifier and stylesheet declarations.
    pub(crate) fn modifier_properties(&self) -> Result<StyleProperties, StyleContextError> {
        if let Some(modifier) = &self.inner.services.borrow().modifier {
            return Ok(modifier.values.clone());
        }
        let sheet = Arc::new(CssStylesheet::parse("", STYLE_MODIFIER_PRIORITY)?);
        let values = StyleProperties::new(
            crate::style_values::StylePropertyRegistry::with_paint_properties(),
        );
        let provider = StyleProviderId(OwnerId::new());
        self.services_mut().modifier = Some(StyleModifierSource {
            provider,
            sheet: sheet.clone(),
            values: values.clone(),
            font_size: None,
        });
        self.commit(StyleChangeCause::Provider, |state| {
            state.providers.push(StyleProvider {
                id: provider,
                source: ProviderSource::Sheet(sheet),
            });
        });
        Ok(values)
    }

    fn capture_modifier(
        &self,
        scope: &[Arc<CssStylesheet>],
        flags: WidgetPathState,
    ) -> Result<Option<StyleModifierCapture>, StyleContextError> {
        let Some(modifier) = self.inner.services.borrow().modifier.clone() else {
            return Ok(None);
        };
        let provider = scope
            .iter()
            .position(|sheet| Arc::ptr_eq(sheet, &modifier.sheet))
            .ok_or(StyleContextError::SourceMismatch)?;
        Ok(Some(StyleModifierCapture {
            provider,
            values: modifier.values,
            flags,
            font_size: modifier.font_size,
        }))
    }

    pub fn style_properties(&self) -> StyleProperties {
        self.inner.services.borrow().values.clone()
    }

    fn modifier_values(&self) -> Option<StyleProperties> {
        let services = self.inner.services.borrow();
        services
            .modifier
            .as_ref()
            .map(|modifier| modifier.values.clone())
    }

    // An explicit modifier value of the right kind wins over a legacy value, then the default.
    pub(crate) fn style_property_for_spec(
        &self,
        property: &crate::style_values::StylePropertySpec,
    ) -> StyleValue {
        let state = self.get_state();
        let kind = property.default.kind();
        self.modifier_values()
            .and_then(|modifier| modifier.explicit_property(&property.name, state))
            .filter(|value| value.kind() == kind)
            .or_else(|| {
                self.style_properties()
                    .explicit_property(&property.name, state)
                    .filter(|value| value.kind() == kind)
            })
            .unwrap_or_else(|| property.default.clone())
    }

    pub(crate) fn set_legacy_cursor_colors(
        &self,
        colors: [Option<crate::color::GdkRgba>; LEGACY_CURSOR_COLOR_PROPERTIES.len()],
    ) -> Result<(), StyleContextError> {
        let properties = self.modifier_properties()?;
        for (index, color) in colors.into_iter().enumerate() {
            if self.inner.services.borrow().legacy_cursor_colors[index] == color {
                continue;
            }
            let property = LEGACY_CURSOR_COLOR_PROPERTIES[index];
            let unsupported = |_| StyleContextError::UnsupportedProperty(property.to_owned());
            if let Some(color) = color {
                color
                    .to_profiled(crate::color::RgbProfile::Srgb)
                    .map_err(|_| StyleContextError::UnsupportedProperty(property.to_owned()))?;
                // The pinned modifier provider casts before adding its half unit;
                // conversion to guint16 therefore truncates finite positive RGB.
                let channel = |value: f64| (value * f64::from(u16::MAX)) as u16;
                let color = crate::gdk_values::GdkColor {
                    pixel: 0,
                    red: channel(color.red),
                    green: channel(color.green),
                    blue: channel(color.blue),
                };
                let value = StyleValue::Object(crate::style_values::StyleObject::new(Some(color)));
                properties
                    .set_property(property, WidgetPathState::NORMAL, value)
                    .map_err(unsupported)?;
            } else {
                properties
                    .unset_property(property, WidgetPathState::NORMAL)
                    .map_err(unsupported)?;
            }
            self.services_mut().legacy_cursor_colors[index] = color;
            self.invalidate();
        }
        Ok(())
    }

    pub fn legacy_cursor_colors(
        &self,
    ) -> Result<
        [Option<crate::gdk_values::GdkColor>; LEGACY_CURSOR_COLOR_PROPERTIES.len()],
        StyleContextError,
    > {
        let mut colors = [None; LEGACY_CURSOR_COLOR_PROPERTIES.len()];
        for (index, name) in LEGACY_CURSOR_COLOR_PROPERTIES.iter().enumerate() {
            let value = self.style_property_for_spec(&crate::style_values::StylePropertySpec {
                name: (*name).to_owned(),
                default: StyleValue::Object(crate::style_values::StyleObject::new(
                    None::<crate::gdk_values::GdkColor>,
                )),
            });
            let StyleValue::Object(value) = value else {
                return Err(StyleContextError::UnsupportedProperty((*name).to_owned()));
            };
            colors[index] = *value
                .as_any()
                .downcast_ref::<Option<crate::gdk_values::GdkColor>>()
                .ok_or_else(|| StyleContextError::UnsupportedProperty((*name).to_owned()))?;
        }
        Ok(colors)
    }

    /// gtk_style_context_get_style_property for a widget style property installed by OWNER:
    /// providers by priority (CSS -Owner-name declarations, the widget modifier at application
    /// priority), then stored legacy values, then the class default.
    pub(crate) fn widget_style_property(
        &self,
        owner: &str,
        property: &crate::style_values::StylePropertySpec,
        parser: Option<&crate::style_values::StylePropertyParser>,
    ) -> StyleValue {
        let state = self.get_state();
        let kind = property.default.kind();
        let css_name = format!("-{owner}-{}", property.name);
        // Only capture the cascade when some provider declares a widget style property.
        let declared = self
            .provider_sheets()
            .iter()
            .any(|sheet| sheet.has_style_properties());
        let css = declared
            .then(|| self.get_extra_style().ok())
            .flatten()
            .and_then(|extra| {
                let (text, priority) = extra.style_property_with_priority(&css_name)?;
                crate::style_values::parse_css_style_property(text, &property.default, parser)
                    .map(|value| (value, priority))
            });
        let modifier = self
            .modifier_values()
            .and_then(|modifier| modifier.explicit_property(&property.name, state))
            .filter(|value| value.kind() == kind);
        let (above, below) = match css {
            Some((value, priority)) if priority > STYLE_PROVIDER_PRIORITY_APPLICATION => {
                (Some(value), None)
            }
            css => (None, css.map(|(value, _)| value)),
        };
        above
            .or(modifier)
            .or(below)
            .or_else(|| {
                self.style_properties()
                    .explicit_property(&property.name, state)
                    .filter(|value| value.kind() == kind)
            })
            .unwrap_or_else(|| property.default.clone())
    }

    pub fn get_style_property(&self, name: &str) -> Result<StyleValue, StyleContextError> {
        // A widget's context answers the properties its widget class installed.
        if let Some(widget) = self.widget() {
            if let Some((owner, spec, parser)) = widget.style_class().style_property_owner(name) {
                return Ok(self.widget_style_property(&owner, &spec, parser.as_ref()));
            }
        }
        let state = self.get_state();
        let base = self
            .style_properties()
            .get_property(name, state)
            .map_err(|_| StyleContextError::UnsupportedProperty(name.to_owned()))?;
        let modified = self
            .modifier_values()
            .and_then(|modifier| modifier.explicit_property(name, state))
            .filter(|value| value.kind() == base.kind());
        Ok(modified.unwrap_or(base))
    }

    pub fn get_style(&self, properties: &[&str]) -> Result<Vec<StyleValue>, StyleContextError> {
        properties
            .iter()
            .map(|property| self.get_style_property(property))
            .collect()
    }

    pub fn get_style_valist(
        &self,
        properties: &[&str],
    ) -> Result<Vec<StyleValue>, StyleContextError> {
        self.get_style(properties)
    }

    // Symbolic colors of the whole cascade in increasing precedence, matching lookup_color.
    pub(crate) fn legacy_named_colors(
        &self,
    ) -> BTreeMap<String, crate::style_values::SymbolicColor> {
        let mut colors = self.style_properties().named_colors();
        let mut sheets: Vec<(usize, Arc<CssStylesheet>)> =
            self.provider_sheets().into_iter().enumerate().collect();
        sheets.sort_by_key(|(index, sheet)| (sheet.priority(), *index));
        let insert_sheets = |colors: &mut BTreeMap<_, _>, above: bool| {
            for (_, sheet) in &sheets {
                if (sheet.priority() > STYLE_PROVIDER_PRIORITY_APPLICATION) != above {
                    continue;
                }
                for name in sheet.defined_color_names() {
                    if let Some(expr) = sheet.defined_color(name) {
                        let color = crate::style_values::SymbolicColor::from_css(expr);
                        colors.insert(name.to_owned(), color);
                    }
                }
            }
        };
        insert_sheets(&mut colors, false);
        if let Some(modifier) = self.modifier_values() {
            colors.extend(modifier.named_colors());
        }
        insert_sheets(&mut colors, true);
        colors
    }

    /// GTK cascade lookup: CSS @define-color sheets by priority, with the widget modifier at
    /// application priority, then legacy StyleProperties; unresolvable CSS colors are absent.
    pub fn lookup_color(&self, name: &str) -> Result<Option<ProfiledColor>, StyleContextError> {
        let sheets = self.provider_sheets();
        let borrowed: Vec<&CssStylesheet> = sheets.iter().map(Arc::as_ref).collect();
        let scope = crate::css::CssColorScope::new(&borrowed);
        let modifier = self
            .modifier_values()
            .filter(|properties| properties.lookup_color(name).is_some());
        if let Some((priority, expr)) = scope.lookup_with_priority(name) {
            if modifier.is_none() || priority > STYLE_PROVIDER_PRIORITY_APPLICATION {
                let current = self.get_color(self.get_state())?;
                return Ok(scope.evaluate(expr, current, &mut Vec::new()));
            }
        }
        let properties = modifier.unwrap_or_else(|| self.style_properties());
        properties
            .lookup_color(name)
            .map(|color| {
                color
                    .resolve(Some(&properties))
                    .ok()
                    .and_then(|color| color.to_profiled(crate::color::RgbProfile::Srgb).ok())
                    .ok_or_else(|| StyleContextError::UnsupportedProperty(name.to_owned()))
            })
            .transpose()
    }

    /// Cascaded values of GTK properties outside CssComputedStyle for the current state.
    pub fn get_extra_style(&self) -> Result<crate::css::CssExtraStyle, StyleContextError> {
        self.capture()?.extra_style()
    }

    pub fn icon_factories(&self) -> crate::icon_set::IconFactories {
        self.inner.services.borrow().icons.clone()
    }

    pub fn lookup_icon_set(&self, stock_id: &str) -> Option<crate::icon_set::IconSet> {
        self.icon_factories().lookup_default(stock_id)
    }
}

// Font sources: settings gtk-font-name, screen resolution, legacy and modifier font values.
impl StyleContext {
    pub fn set_settings(&self, settings: Option<&crate::settings::Settings>) {
        let unchanged = match (&self.inner.services.borrow().settings, settings) {
            (None, None) => true,
            (Some(binding), Some(source)) => binding.source.shares_settings_with(source),
            _ => false,
        };
        if unchanged {
            return;
        }
        let next = settings.map(|source| {
            let weak = self.downgrade();
            let handler = source.connect_changed(move |notice| {
                if notice.name == "gtk-font-name" {
                    if let Some(context) = weak.upgrade() {
                        context.font_source_changed();
                    }
                }
            });
            StyleFontSettings {
                source: source.clone(),
                handler,
            }
        });
        let retired = std::mem::replace(&mut self.services_mut().settings, next);
        drop(retired);
        self.font_source_changed();
    }

    pub(crate) fn set_text_screen(&self, screen: Option<&crate::gdk_desktop::GdkNativeScreen>) {
        let unchanged = match (&self.inner.services.borrow().text_screen, screen) {
            (None, None) => true,
            (Some(binding), Some(source)) => binding.source.identity() == source.identity(),
            _ => false,
        };
        if unchanged {
            return;
        }
        let next = screen.map(|source| {
            let weak = self.downgrade();
            let handler = source.connect_text_notify(move |_| {
                if let Some(context) = weak.upgrade() {
                    context.font_source_changed();
                }
            });
            StyleFontScreen {
                source: source.clone(),
                handler,
            }
        });
        let retired = std::mem::replace(&mut self.services_mut().text_screen, next);
        drop(retired);
        self.font_source_changed();
    }

    // Initial service registration publishes no callbacks from a context that its constructor
    // has not yet returned to its owner.
    fn font_source_changed(&self) {
        if !self.inner.initializing_sources.get() {
            self.invalidate();
        }
    }

    fn style_inputs(
        &self,
        flags: WidgetPathState,
    ) -> Result<crate::css::CssStyleInputs, StyleContextError> {
        Ok(crate::css::CssStyleInputs {
            font: self.font_inputs(flags)?,
            legacy_border_width: self
                .style_properties()
                .explicit_pixel_property("border-width", flags)
                .map_err(StyleContextError::Value)?,
        })
    }

    fn font_inputs(
        &self,
        flags: WidgetPathState,
    ) -> Result<crate::css::CssFontInputs, StyleContextError> {
        use crate::text_attributes::{TEXT_FONT_SCALE, TextAttributeKey, TextFontDescriptionValue};
        let mut defaults = crate::css::CssFontInputs::default();
        let (dpi, settings) = {
            let services = self.inner.services.borrow();
            let dpi = services
                .text_screen
                .as_ref()
                .map(|binding| binding.source.get_resolution());
            let settings = services
                .settings
                .as_ref()
                .map(|binding| binding.source.clone());
            (dpi, settings)
        };
        defaults.dpi = dpi.filter(|dpi| *dpi > 0.0);
        if let Some(settings) = settings {
            match settings
                .get("gtk-font-name")
                .map_err(StyleContextError::Settings)?
            {
                crate::settings::SettingValue::Text(Some(name)) => {
                    let known = self
                        .inner
                        .services
                        .borrow()
                        .font_name
                        .as_ref()
                        .filter(|(known, _)| *known == name)
                        .map(|(_, parsed)| parsed.clone());
                    let parsed = match known {
                        Some(parsed) => parsed,
                        None => {
                            let font = TextFontDescriptionValue::from_string(&name)
                                .map_err(StyleContextError::FontDescription)?;
                            let parsed = StyleFontNameDefaults {
                                family: font
                                    .description
                                    .family
                                    .clone()
                                    .filter(|_| font.is_set(TextAttributeKey::Family)),
                                size: (font.is_set(TextAttributeKey::Size)
                                    && font.description.size != 0)
                                    .then(|| {
                                        (
                                            f64::from(font.description.size)
                                                / f64::from(TEXT_FONT_SCALE),
                                            font.description.absolute_size,
                                        )
                                    }),
                            };
                            self.services_mut().font_name =
                                Some((name, parsed.clone()));
                            parsed
                        }
                    };
                    if let Some(family) = parsed.family {
                        defaults.family = family;
                    }
                    if let Some((size, absolute)) = parsed.size {
                        defaults.size = size;
                        defaults.absolute_size = absolute;
                    }
                }
                crate::settings::SettingValue::Text(None) => {}
                _ => {
                    return Err(StyleContextError::Settings(
                        crate::settings::SettingsError::InvalidValue,
                    ));
                }
            }
        }
        let values = self.style_properties();
        if let Some(StyleValue::Font(font)) = values.explicit_property("font", flags) {
            if font
                .css_size(crate::style_values::STYLE_FONT_DEFAULT_DPI)
                .map_err(StyleContextError::Value)?
                .is_some()
            {
                let size = f64::from(font.description.size / TEXT_FONT_SCALE);
                defaults.legacy_size = Some(if font.description.absolute_size {
                    crate::css::CssFontSize::Pixels(size)
                } else {
                    crate::css::CssFontSize::Points(size)
                });
            }
        }
        if defaults.legacy_size.is_none() {
            if let Some(StyleValue::Number(size)) = values.explicit_property("font-size", flags) {
                if !size.is_finite() || size < 0.0 {
                    return Err(StyleContextError::Value(
                        crate::style_values::StyleValueError::InvalidNumber,
                    ));
                }
                defaults.legacy_size = Some(crate::css::CssFontSize::Pixels(size));
            }
        }
        Ok(defaults)
    }

    pub fn set_base_font(&self, font: Option<&crate::text_attributes::TextFontDescription>) {
        self.services_mut().font = font.cloned();
        self.invalidate();
    }

    pub(crate) fn set_modifier_font(
        &self,
        font: Option<&crate::text_attributes::TextFontDescriptionValue>,
        dpi: f64,
    ) -> Result<(), StyleContextError> {
        use crate::style_values::{StyleFontField, StyleFontValue};
        let unsupported = |_| StyleContextError::UnsupportedProperty("font".to_owned());
        let incoming = font.map(StyleFontValue::from_description);
        let size = incoming
            .as_ref()
            .map(|font| font.css_size(dpi))
            .transpose()
            .map_err(unsupported)?
            .flatten();
        let updates_size = incoming
            .as_ref()
            .is_none_or(|font| font.fields.contains(&StyleFontField::Size));
        let properties = self.modifier_properties()?;
        match incoming {
            Some(font) => {
                properties.set_property("font", WidgetPathState::NORMAL, StyleValue::Font(font))
            }
            None => properties.unset_property("font", WidgetPathState::NORMAL),
        }
        .map_err(unsupported)?;
        if updates_size {
            if let Some(modifier) = &mut self.services_mut().modifier {
                modifier.font_size = size;
            }
        }
        self.invalidate();
        Ok(())
    }

    // The public shorthand packs point units at the effective DPI; drawing uses the unrounded pixel
    // value through the same resolver rather than converting a rounded point description back.
    pub fn get_font(
        &self,
        state: WidgetPathState,
    ) -> Result<Option<crate::text_attributes::TextFontDescription>, StyleContextError> {
        self.font_description(state, false).map(|(font, _)| font)
    }

    pub(crate) fn get_font_for_render(
        &self,
        state: WidgetPathState,
    ) -> Result<Option<crate::text_attributes::TextFontDescription>, StyleContextError> {
        self.font_description(state, true).map(|(font, _)| font)
    }

    /// get_font (or get_font_for_render when absolute) together with this context's own
    /// capture, which the font resolution takes anyway; callers need not capture again.
    pub(crate) fn font_and_capture(
        &self,
        state: WidgetPathState,
        absolute_size: bool,
    ) -> Result<
        (
            Option<crate::text_attributes::TextFontDescription>,
            StyleCapture,
        ),
        StyleContextError,
    > {
        self.font_description(state, absolute_size)
    }

    fn font_description(
        &self,
        state: WidgetPathState,
        absolute_size: bool,
    ) -> Result<
        (
            Option<crate::text_attributes::TextFontDescription>,
            StyleCapture,
        ),
        StyleContextError,
    > {
        use crate::style_values::{StyleFontField, StyleFontValue};
        let mut contexts = vec![self.clone()];
        while let Some(parent) = contexts.last().and_then(Self::get_parent) {
            contexts.push(parent);
        }
        let initial = contexts
            .iter()
            .find_map(|context| context.inner.services.borrow().font.clone());
        let defaults = contexts
            .last()
            .ok_or(StyleContextError::SourceMismatch)?
            .style_inputs(state)?;
        let mut font = StyleFontValue {
            description: initial.unwrap_or_else(|| crate::text_attributes::TextFontDescription {
                family: Some(defaults.font.family),
                ..Default::default()
            }),
            fields: std::collections::BTreeSet::new(),
        };
        // Nodes a context owns in a capture where it is the leaf.
        let owned = |context: &Self| {
            let state = context.inner.state.borrow();
            let path_nodes = if state.widget_path {
                1
            } else {
                state.path.as_ref().map_or(1, |path| path.length().max(1))
            };
            path_nodes + usize::from(!state.saved.is_empty())
        };
        // One capture of this context holds each ancestor's nodes, sheets and
        // inputs as that ancestor's own capture would, so the ancestors need
        // none of their own. The exception is a context without a private path
        // below one that has a path or saved nodes: it rebuilds those ancestors
        // as plain nodes, and such chains are captured level by level.
        let mut nested = false;
        let consistent = contexts.iter().rev().all(|context| {
            let state = context.inner.state.borrow();
            let standalone =
                context.inner.standalone_owner.borrow().is_some() || state.path.is_some();
            let fits = standalone || !nested;
            nested |= standalone || !state.saved.is_empty();
            fits
        });
        let mut shared = None;
        // An ancestor traversing its children; the parent brought those above it up to date.
        let handed = |ancestor: usize, visit: &mut dyn FnMut(&mut TraversalEntry)| {
            contexts
                .get(ancestor)
                .and_then(|context| Self::with_traversal(context.id(), |entry| visit(entry)))
        };
        if consistent {
            if handed(1, &mut |_| ()).is_none() {
                for context in contexts.iter().skip(1).rev() {
                    context.synchronize_owner()?;
                }
            }
            let own = self.capture()?;
            // Synchronizing can move a context under another parent.
            if own.nodes.len() == contexts.iter().map(owned).sum::<usize>()
                && own
                    .contexts
                    .iter()
                    .map(Self::id)
                    .eq(contexts.iter().rev().map(Self::id))
            {
                shared = Some(own);
            }
        }
        let mut consumed = 0;
        // With one shared capture the levels down to an ancestor give the same font to all
        // below it: continue from the nearest ancestor one was resolved through.
        let start = font.clone();
        let mut resolved = 0;
        if shared.is_some() {
            for ancestor in 1..contexts.len() {
                let mut known = None;
                handed(ancestor, &mut |entry| {
                    known = entry
                        .font
                        .as_ref()
                        .filter(|_| entry.path.is_some())
                        .filter(|font| font[0] == start)
                        .map(|font| font[1].clone());
                });
                if let Some(known) = known {
                    font = known;
                    resolved = contexts.len() - ancestor;
                    consumed = contexts[ancestor..].iter().map(owned).sum();
                    break;
                }
            }
        }
        // Root first: each context's capture extends the one taken of its parent just before.
        let mut previous: Option<StyleCapture> = None;
        // The path down to the current level. Levels of one shared capture add their own
        // nodes to it; only the last node differs from the capture, and only for its level.
        let mut nodes: Vec<CssNode> = Vec::new();
        for (level, context) in contexts.iter().rev().enumerate().skip(resolved) {
            let flags = if context.id() == self.id() {
                state
            } else {
                context.get_state()
            };
            let modifier_font = match context
                .modifier_values()
                .and_then(|values| values.explicit_property("font", flags))
            {
                Some(StyleValue::Font(font)) => Some(font),
                _ => None,
            };
            let stepped = match shared {
                Some(_) => None,
                None => Some(context.capture_after(previous.take())?),
            };
            let local = stepped
                .as_ref()
                .or(shared.as_ref())
                .ok_or(StyleContextError::SourceMismatch)?;
            let owned_nodes = owned(context);
            // In the shared capture this context's nodes follow its ancestors'.
            let length = if stepped.is_none() {
                consumed + owned_nodes
            } else {
                local.nodes.len()
            };
            consumed = length;
            if stepped.is_some() {
                nodes.clear();
            }
            nodes.truncate(length);
            let have = nodes.len();
            nodes.extend_from_slice(&local.nodes[have..length]);
            let captured = nodes.last().cloned();
            if let Some(last) = nodes.last_mut() {
                last.set_state(flags.css_state());
            }
            let first = nodes
                .len()
                .checked_sub(owned_nodes)
                .ok_or(StyleContextError::SourceMismatch)?;
            for index in first..nodes.len() {
                let providers: Vec<_> = local.scopes[index].iter().map(Arc::as_ref).collect();
                let mut modifier = local.modifiers[index].clone();
                if let Some(modifier) = modifier.as_mut().filter(|_| index + 1 == nodes.len()) {
                    modifier.flags = flags;
                }
                let override_ = modifier
                    .as_ref()
                    .and_then(StyleModifierCapture::font_override);
                let properties = crate::css::resolve_css_font_properties(
                    &providers,
                    &nodes[..=index],
                    &font.description,
                    &local.style_inputs[index].font,
                    override_.as_ref(),
                )?;
                properties.apply(&mut font.description);
            }
            let values = context.style_properties();
            if let Some(StyleValue::Font(mut incoming)) = values.explicit_property("font", flags) {
                // A widget modifier protects its declared fields even when a higher CSS
                // provider wins them; losing legacy values must not overwrite that result.
                incoming.fields.retain(|field| {
                    *field == StyleFontField::Size
                        || !modifier_font
                            .as_ref()
                            .is_some_and(|font| font.fields.contains(field))
                });
                font.merge(&incoming, true);
            }
            if let (Some(last), Some(captured)) = (nodes.last_mut(), captured) {
                *last = captured;
            }
            previous = stepped;
            if shared.is_some() && level + 2 == contexts.len() {
                handed(1, &mut |entry| {
                    if entry.path.is_some() {
                        entry.font = Some([start.clone(), font.clone()]);
                    }
                });
            }
        }
        let own = match shared.or(previous) {
            Some(own) => own,
            None => self.capture()?,
        };
        let computed = own.computed_for_state_classes(state, &[], &[])?;
        let units = computed.font_size
            * f64::from(crate::text_attributes::TEXT_FONT_SCALE)
            * if absolute_size {
                1.0
            } else {
                crate::style_values::STYLE_FONT_POINTS_PER_INCH / computed.dpi
            };
        if !units.is_finite() || units < 0.0 {
            return Err(StyleContextError::UnsupportedProperty("font".to_owned()));
        }
        font.description.size = units.round().clamp(0.0, f64::from(i32::MAX)) as i32;
        font.description.absolute_size = absolute_size;
        font.description.gravity = crate::text_attributes::TextFontGravity::South;
        font.description.variations = None;
        font.description.features = None;
        Ok((Some(font.description), own))
    }

    /// gtk_css_node_print of the node: name#id.class:state, a hidden widget's node in brackets.
    /// RECURSE prints child CSS nodes (never the parent context); contexts keep none.
    pub fn to_string(&self, _recursive: bool) -> String {
        let state = self.inner.state.borrow();
        let node = &state.node;
        let css = node.state();
        // gtk_css_node_declaration_print's state names in GtkStateFlags bit order.
        let names = [
            (css.active, "active"),
            (css.hover, "hover"),
            (css.selected, "selected"),
            (css.disabled, "disabled"),
            (css.indeterminate, "indeterminate"),
            (css.focus, "focus"),
            (css.backdrop, "backdrop"),
            (css.dir_ltr, "dir(ltr)"),
            (css.dir_rtl, "dir(rtl)"),
            (css.link, "link"),
            (css.visited, "visited"),
            (css.checked, "checked"),
            (css.drop_active, "drop(active)"),
        ];
        let mut line = node.name().to_owned();
        if let Some(id) = node.id() {
            line.push('#');
            line.push_str(id);
        }
        for class in node.classes() {
            line.push('.');
            line.push_str(class);
        }
        for (_, name) in names.iter().filter(|(set, _)| *set) {
            line.push(':');
            line.push_str(name);
        }
        // A widget's node is hidden with the widget; GTK's destroy does not hide the node of a
        // shown widget, and a standalone context's private owner is never shown.
        let standalone = self.inner.standalone_owner.borrow().is_some();
        let hidden = !standalone
            && self
                .widget()
                .is_some_and(|widget| !widget.is_destroyed() && !widget.is_visible());
        if hidden {
            format!("[{line}]\n")
        } else {
            format!("{line}\n")
        }
    }
}

pub trait StyleContextClass {
    fn changed(&self, context: &StyleContext, _change: &StyleContextChange) {
        if let Some(widget) = context.widget().filter(|widget| !widget.is_destroyed()) {
            let _ = widget.queue_draw();
        }
    }
}

struct DefaultStyleContextClass;

impl StyleContextClass for DefaultStyleContextClass {}

impl StyleContext {
    pub fn set_class(&self, class: Rc<dyn StyleContextClass>) {
        drop(self.inner.class.replace(class));
        self.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gdk_desktop::{GdkDisplay, GdkScreen};
    use crate::surface::RgbaPixel;

    fn context_for(
        screen: &GdkScreen,
        environment: &StyleEnvironment,
        name: &str,
        classes: &[&str],
    ) -> (WidgetState, StyleContext) {
        let widget = WidgetState::new();
        let context =
            StyleContext::new(&widget, name, None, classes, CssState::default()).unwrap();
        context.set_screen(Some(screen), Some(environment));
        (widget, context)
    }

    #[test]
    fn fallback_theme_defaults_apply_and_yield_to_higher_priorities() {
        let display = GdkDisplay::new(":99").unwrap();
        let screen = GdkScreen::new(&display, 0, ":99.0").unwrap();
        let environment = StyleEnvironment::new();

        let (_window_widget, window) = context_for(&screen, &environment, "window", &[]);
        assert_eq!(
            window
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0xed, 0xee, 0xf0, 0xff)
        );
        assert_eq!(
            window.get_color(WidgetPathState::NORMAL).unwrap().to_pixel(),
            RgbaPixel::new(0x20, 0x23, 0x29, 0xff)
        );

        let (_popup_widget, popup) = context_for(&screen, &environment, "window", &["popup"]);
        assert_eq!(
            popup
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel()
                .alpha,
            0
        );

        let (_button_widget, button) = context_for(&screen, &environment, "button", &[]);
        assert_eq!(
            button
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0xff, 0xff, 0xff, 0xff)
        );
        assert_eq!(
            button
                .get_background_color(WidgetPathState::PRELIGHT)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0xd8, 0xe5, 0xf8, 0xff)
        );
        assert_eq!(
            button
                .get_border_color(WidgetPathState::FOCUSED)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0x38, 0x69, 0xbb, 0xff)
        );
        let padding = button.get_padding(WidgetPathState::NORMAL).unwrap();
        assert_eq!(
            (padding.top, padding.right, padding.bottom, padding.left),
            (5, 9, 5, 9)
        );

        let (_entry_widget, entry) = context_for(&screen, &environment, "entry", &[]);
        assert_eq!(
            entry
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0xff, 0xff, 0xff, 0xff)
        );
        assert_eq!(
            entry
                .get_border_color(WidgetPathState::FOCUSED)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0x38, 0x69, 0xbb, 0xff)
        );

        let (_textview_widget, textview) = context_for(&screen, &environment, "textview", &[]);
        assert_eq!(
            textview
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0xff, 0xff, 0xff, 0xff)
        );

        // Application CSS at priority 600 overrides built-in fallback rules cleanly.
        let app_provider = crate::css::CssProvider::new();
        app_provider
            .load_from_data(
                "window { background-color: #112233; } button { background-color: #445566; }",
                STYLE_PROVIDER_PRIORITY_APPLICATION,
            )
            .unwrap();
        environment.add_css_provider_for_screen(
            &screen,
            &app_provider,
            STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
        assert_eq!(
            window
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0x11, 0x22, 0x33, 0xff)
        );
        assert_eq!(
            button
                .get_background_color(WidgetPathState::NORMAL)
                .unwrap()
                .to_pixel(),
            RgbaPixel::new(0x44, 0x55, 0x66, 0xff)
        );
    }
}
