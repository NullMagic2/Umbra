//! Module: hex_toolkit::action
//! Purpose: Own actions/groups, live widget bindings and concrete proxy dispatch.
//! Created: 2026-10-25
//! Architecture: Environments own stock/icon/accelerator lookup; groups hold actions
//! with weak reverse membership; Button/CheckButton proxies retain related actions.
//! UIManager owns ordered nodes, merge references and coalesced updates on a MainLoop;
//! menu/tool bindings share weak action-proxy records.
//! References: GTK3.24.52 deprecated gtkaction.c, gtkactiongroup.c, gtktoggleaction.c,
//! gtkradioaction.c, gtkactivatable.c, gtkuimanager.c, GTK authors, LGPL-2.0-or-later.
//! Ownership and algorithms are independently implemented Rust.

use crate::accelerator::{
    AcceleratorClosure, AcceleratorError, AcceleratorFlags, AcceleratorGroup, AcceleratorKey,
    AcceleratorPolicy,
};
use crate::check_button::CheckButton;
use crate::gdk_desktop::GdkLaunchIcon;
use crate::identity::OwnerId;
use crate::image::{Image, ImagePixels};
use crate::signal::{HandlerId, Signal};
use crate::widget::{Button, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionError {
    InvalidName,
    InvalidTarget,
    DuplicateName,
    AlreadyGrouped,
    ForeignEnvironment,
    InvalidRadioGroup,
    MissingRadioValue,
    NotToggle,
    NotRadio,
    StaleOperation,
    ConflictingBinding,
    AcceleratorNotConnected,
    Accelerator(AcceleratorError),
    Widget(WidgetError),
    IconUnavailable,
    ProxyConstructionFailed,
    TranslationUnavailable,
}

impl fmt::Display for ActionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "action: {self:?}")
    }
}

impl std::error::Error for ActionError {}

impl From<WidgetError> for ActionError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<AcceleratorError> for ActionError {
    fn from(error: AcceleratorError) -> Self {
        Self::Accelerator(error)
    }
}

#[derive(Clone)]
pub struct ActionStockItem {
    pub label: String,
    pub accelerator: Option<AcceleratorKey>,
    pub image: Option<Arc<ImagePixels>>,
}

struct ActionResolvedStock {
    label: Option<String>,
    accelerator: Option<AcceleratorKey>,
}

struct EnvironmentInner {
    policy: AcceleratorPolicy,
    stock: RefCell<BTreeMap<String, ActionStockItem>>,
    stock_registry: crate::icon_set::StockRegistry,
    icon_theme: RefCell<Option<crate::icon_theme::IconTheme>>,
    icon_provider: RefCell<Option<Rc<dyn crate::image::ImageIconProvider>>>,
    icons: RefCell<BTreeMap<String, Arc<ImagePixels>>>,
    accelerators: RefCell<BTreeMap<String, AcceleratorKey>>,
    bindings: RefCell<Vec<Weak<ActionInner>>>,
    translation: RefCell<crate::localization::TranslationContext>,
    translation_failure: RefCell<Option<crate::localization::LocaleError>>,
}

struct ActionIconProvider(Rc<EnvironmentInner>);

impl crate::image::ImageIconProvider for ActionIconProvider {
    fn load(
        &self,
        request: &crate::image::ImageIconRequest,
    ) -> Result<Option<Arc<ImagePixels>>, crate::image::ImageError> {
        let environment = &self.0;
        let pixels = match &request.icon {
            crate::image::ImageIcon::Name(name) => {
                environment.icons.borrow().get(name.as_ref()).cloned()
            }
            crate::image::ImageIcon::Stock(id) => environment
                .stock
                .borrow()
                .get(id.as_ref())
                .and_then(|item| item.image.clone()),
            crate::image::ImageIcon::Gicon(_) => None,
        };
        if pixels.is_some() {
            return Ok(pixels);
        }
        let provider = environment.icon_provider.borrow().clone();
        let theme = environment.icon_theme.borrow().clone();
        if let Some(provider) = provider {
            provider.load(request)
        } else if let Some(theme) = theme {
            crate::image::ImageIconProvider::load(&theme, request)
        } else {
            Ok(None)
        }
    }
}

#[derive(Clone)]
pub struct ActionEnvironment(Rc<EnvironmentInner>);

impl Default for ActionEnvironment {
    fn default() -> Self {
        Self::new(AcceleratorPolicy::default())
    }
}

impl ActionEnvironment {
    pub fn new(policy: AcceleratorPolicy) -> Self {
        let registry = crate::icon_set::StockRegistry::with_services(
            &policy,
            &crate::icon_set::IconFactories::new(),
        );
        Self::with_stock_registry(policy, &registry)
    }

    pub fn with_stock_registry(
        policy: AcceleratorPolicy,
        registry: &crate::icon_set::StockRegistry,
    ) -> Self {
        Self(Rc::new(EnvironmentInner {
            policy,
            stock_registry: registry.clone(),
            icon_theme: RefCell::new(None),
            icon_provider: RefCell::new(None),
            stock: RefCell::new(BTreeMap::new()),
            icons: RefCell::new(BTreeMap::new()),
            accelerators: RefCell::new(BTreeMap::new()),
            bindings: RefCell::new(Vec::new()),
            translation: RefCell::new(crate::localization::TranslationContext::new()),
            translation_failure: RefCell::new(None),
        }))
    }

    fn same_environment(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn icon_provider(&self) -> Rc<dyn crate::image::ImageIconProvider> {
        Rc::new(ActionIconProvider(self.0.clone()))
    }

    pub fn stock_registry(&self) -> crate::icon_set::StockRegistry {
        self.0.stock_registry.clone()
    }

    pub fn translation_context(&self) -> crate::localization::TranslationContext {
        self.0.translation.borrow().clone()
    }

    pub fn set_translation_context(&self, context: crate::localization::TranslationContext) {
        let retired = self.0.translation.replace(context);
        drop(retired);
    }

    pub fn take_translation_failure(&self) -> Option<crate::localization::LocaleError> {
        self.0.translation_failure.borrow_mut().take()
    }

    pub fn set_icon_theme(&self, theme: Option<&crate::icon_theme::IconTheme>) {
        let retired = self.0.icon_theme.replace(theme.cloned());
        drop(retired);
    }

    fn has_icon_name(&self, name: &str) -> bool {
        self.0.icons.borrow().contains_key(name)
            || self
                .0
                .icon_theme
                .borrow()
                .as_ref()
                .is_some_and(|theme| theme.has_icon(name))
    }

    pub fn set_icon_provider(&self, provider: Option<Rc<dyn crate::image::ImageIconProvider>>) {
        let retired = self.0.icon_provider.replace(provider);
        drop(retired);
    }

    pub fn accelerator_policy(&self) -> &AcceleratorPolicy {
        &self.0.policy
    }

    pub fn register_stock(&self, id: &str, item: ActionStockItem) {
        let retired = self.0.stock.borrow_mut().insert(id.to_owned(), item);
        drop(retired);
    }

    pub fn register_icon(&self, name: &str, pixels: Arc<ImagePixels>) {
        let retired = self.0.icons.borrow_mut().insert(name.to_owned(), pixels);
        drop(retired);
    }

    /// Rebinds every connected action using the path; returns the first rebinding error.
    pub fn set_accelerator(
        &self,
        path: &str,
        key: Option<AcceleratorKey>,
    ) -> Result<(), ActionError> {
        {
            let mut map = self.0.accelerators.borrow_mut();
            match key {
                Some(key) => map.insert(path.to_owned(), key),
                None => map.remove(path),
            };
        }
        let bindings: Vec<_> = self
            .0
            .bindings
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(Action)
            .filter(|action| action.get_accel_path().as_deref() == Some(path))
            .collect();
        let mut result = Ok(());
        for action in bindings {
            let rebound = action.rebind_accelerator();
            if result.is_ok() {
                result = rebound;
            }
        }
        result
    }

    pub fn accelerator(&self, path: &str) -> Option<AcceleratorKey> {
        self.0.accelerators.borrow().get(path).copied()
    }

    fn stock(&self, id: &str) -> Option<ActionResolvedStock> {
        if let Some(item) = self.0.stock.borrow().get(id).cloned() {
            return Some(ActionResolvedStock {
                label: Some(item.label),
                accelerator: item.accelerator,
            });
        }
        self.0
            .stock_registry
            .lookup(id)
            .map(|item| ActionResolvedStock {
                label: item.label,
                accelerator: (item.keyval != 0).then_some(AcceleratorKey {
                    keyval: item.keyval,
                    modifiers: item.modifier,
                }),
            })
    }

    fn stock_label(&self, id: Option<&str>) -> Option<String> {
        id.and_then(|id| self.stock(id)).and_then(|item| item.label)
    }

    fn has_stock_icon(&self, id: &str) -> bool {
        self.0
            .stock
            .borrow()
            .get(id)
            .is_some_and(|item| item.image.is_some())
            || self
                .0
                .stock_registry
                .icon_factories()
                .lookup_default(id)
                .is_some()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionProperty {
    ActionGroup,
    AlwaysShowImage,
    Gicon,
    HideIfEmpty,
    IconName,
    IsImportant,
    Label,
    Name,
    Sensitive,
    ShortLabel,
    StockId,
    Tooltip,
    Visible,
    VisibleHorizontal,
    VisibleOverflown,
    VisibleVertical,
    Active,
    DrawAsRadio,
    CurrentValue,
    RadioGroup,
    /// GtkRadioAction "value": writable, and every write notifies, an equal one included.
    Value,
}

impl ActionProperty {
    /// The GTK property name.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ActionGroup => "action-group",
            Self::AlwaysShowImage => "always-show-image",
            Self::Gicon => "gicon",
            Self::HideIfEmpty => "hide-if-empty",
            Self::IconName => "icon-name",
            Self::IsImportant => "is-important",
            Self::Label => "label",
            Self::Name => "name",
            Self::Sensitive => "sensitive",
            Self::ShortLabel => "short-label",
            Self::StockId => "stock-id",
            Self::Tooltip => "tooltip",
            Self::Visible => "visible",
            Self::VisibleHorizontal => "visible-horizontal",
            Self::VisibleOverflown => "visible-overflown",
            Self::VisibleVertical => "visible-vertical",
            Self::Active => "active",
            Self::DrawAsRadio => "draw-as-radio",
            Self::CurrentValue => "current-value",
            Self::RadioGroup => "group",
            Self::Value => "value",
        }
    }
}

#[derive(Clone)]
pub enum ActionPropertyValue {
    Text(Option<String>),
    Boolean(bool),
    Icon(Option<Rc<GdkLaunchIcon>>),
    Integer(i32),
}

/// The committed property values of one action.
#[derive(Clone, Debug)]
pub struct ActionSnapshot {
    pub name: String,
    pub label: Option<String>,
    pub short_label: Option<String>,
    pub tooltip: Option<String>,
    pub stock_id: Option<String>,
    pub icon_name: Option<String>,
    pub gicon: Option<Rc<GdkLaunchIcon>>,
    pub sensitive: bool,
    pub visible: bool,
    pub visible_horizontal: bool,
    pub visible_vertical: bool,
    pub visible_overflown: bool,
    pub is_important: bool,
    pub hide_if_empty: bool,
    pub always_show_image: bool,
    pub active: Option<bool>,
    pub draw_as_radio: bool,
}

#[derive(Clone)]
pub struct ActionPropertyChange {
    pub action: Action,
    pub property: ActionProperty,
    pub snapshot: ActionSnapshot,
}

#[derive(Clone)]
pub struct RadioActionChanged {
    pub action: RadioAction,
    pub current: RadioAction,
}

/// A declared proxy type can require an exact toolkit class identity; no construction
/// or factory probing. Reuse preserves the existing instance, appearance policy and submenu.
#[derive(Clone)]
pub struct ActionProxyType {
    rust_type: std::any::TypeId,
    class: Option<crate::widget::WidgetStyleClass>,
}

impl ActionProxyType {
    pub fn of<T: WidgetObject>() -> Self {
        Self {
            rust_type: std::any::TypeId::of::<T>(),
            class: None,
        }
    }

    pub fn with_style_class(mut self, class: &crate::widget::WidgetStyleClass) -> Self {
        self.class = Some(class.clone());
        self
    }

    pub fn matches(&self, object: &OwnedWidget) -> bool {
        if object.concrete_type_id() != self.rust_type {
            return false;
        }
        self.class.as_ref().is_none_or(|expected| {
            let actual = object.widget_state().style_class();
            actual.is_a(expected) && expected.is_a(&actual)
        })
    }
}

/// Hooks are ordinary Rust virtual dispatch. Standard activation preserves GTK's
/// run-first toggle/radio state change; application callbacks run afterwards.
pub trait ActionClass {
    fn activate(&self, action: &Action) -> Result<(), ActionError> {
        action.activate_default()
    }

    // Proxy-list hooks run from do_set_related_action; overrides chain to the defaults.
    fn connect_proxy(&self, action: &Action, proxy: &ActionProxy) -> Result<(), ActionError> {
        action.connect_proxy_default(proxy);
        Ok(())
    }

    fn disconnect_proxy(&self, action: &Action, proxy: &ActionProxy) -> Result<bool, ActionError> {
        Ok(action.disconnect_proxy_default(proxy))
    }

    fn connect_widget_proxy(
        &self,
        action: &Action,
        proxy: &ActionWidgetProxy,
    ) -> Result<(), ActionError> {
        action.connect_widget_proxy_default(proxy)
    }

    fn disconnect_widget_proxy(
        &self,
        action: &Action,
        proxy: &ActionWidgetProxy,
    ) -> Result<(), ActionError> {
        action.disconnect_widget_proxy_default(proxy)
    }

    fn create_menu(&self, _action: &Action) -> Result<Option<OwnedWidget>, ActionError> {
        Ok(None)
    }

    fn menu_item_type(&self, action: &Action) -> ActionProxyType {
        action.menu_item_type_default()
    }

    fn tool_item_type(&self, action: &Action) -> ActionProxyType {
        action.tool_item_type_default()
    }

    // These factories represent the class's selected widget types. The base
    // creation vfuncs use them without connecting the new widget to an action.
    fn construct_menu_item_type(&self, action: &Action) -> Result<OwnedWidget, ActionError> {
        action.construct_menu_item_type_default()
    }

    fn construct_tool_item_type(&self, action: &Action) -> Result<OwnedWidget, ActionError> {
        action.construct_tool_item_type_default()
    }

    fn create_menu_item(&self, action: &Action) -> Result<OwnedWidget, ActionError> {
        action.create_menu_item_default()
    }

    fn create_tool_item(&self, action: &Action) -> Result<OwnedWidget, ActionError> {
        action.create_tool_item_default()
    }

    fn toggled(&self, _action: &ToggleAction) {}

    fn changed(&self, _action: &RadioAction, _current: &RadioAction) {}
}

struct StandardActionClass;

impl ActionClass for StandardActionClass {}

struct Membership {
    identity: OwnerId,
    group: Weak<GroupInner>,
}

type RadioGroup = Rc<RefCell<Vec<Weak<ActionInner>>>>;

struct RadioState {
    value: i32,
    group: RadioGroup,
}

enum ActionMode {
    Plain,
    Toggle,
    Radio(RadioState),
}

struct ActionState {
    snapshot: ActionSnapshot,
    label_set: bool,
    short_label_set: bool,
    blocked: bool,
    group: Option<Membership>,
    accel_path: Option<String>,
    accel_group: Option<AcceleratorGroup>,
    accel_count: u32,
    mode: ActionMode,
}

struct ActionInner {
    identity: OwnerId,
    environment: ActionEnvironment,
    state: RefCell<ActionState>,
    class: Rc<dyn ActionClass>,
    activated: Signal<Action>,
    changed: Signal<ActionPropertyChange>,
    notify: crate::signal::NotifySignal,
    toggled: Signal<ToggleAction>,
    radio_changed: Signal<RadioActionChanged>,
    proxies: RefCell<Vec<Weak<ProxyInner>>>,
    widget_proxies: RefCell<Vec<ActionWidgetProxyRecord>>,
    accel_closure: AcceleratorClosure,
    notification_freezes: Cell<usize>,
    pending_notifications: RefCell<Vec<ActionProperty>>,
    icon_error: RefCell<Option<crate::image::ImageError>>,
    // G_SIGNAL_NO_RECURSE "activate" and radio "changed": emission running, restart requested.
    activating: Cell<bool>,
    activate_restart: Cell<bool>,
    changing: Cell<bool>,
    change_restart: Cell<bool>,
}

#[derive(Clone)]
pub struct Action(Rc<ActionInner>);

#[derive(Clone)]
pub struct WeakAction(Weak<ActionInner>);

impl WeakAction {
    pub fn upgrade(&self) -> Option<Action> {
        self.0.upgrade().map(Action)
    }
}

impl fmt::Debug for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Action")
            .field("identity", &self.0.identity)
            .field("name", &self.get_name())
            .finish()
    }
}

pub(crate) fn action_proxy_failure<T>(_error: T) -> ActionError {
    ActionError::ProxyConstructionFailed
}

impl Action {
    pub fn new(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
    ) -> Result<Self, ActionError> {
        Self::with_class(
            environment,
            name,
            label,
            tooltip,
            stock_id,
            Rc::new(StandardActionClass),
        )
    }

    pub fn with_class(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
        class: Rc<dyn ActionClass>,
    ) -> Result<Self, ActionError> {
        let fallback = if label.is_none() {
            environment.stock_label(stock_id)
        } else {
            None
        };
        let resolved_label = label.map(str::to_owned).or(fallback);
        let action = Self(Rc::new_cyclic(|weak: &Weak<ActionInner>| {
            let closure_owner = weak.clone();
            ActionInner {
                identity: OwnerId::new(),
                environment: environment.clone(),
                class,
                state: RefCell::new(ActionState {
                    snapshot: ActionSnapshot {
                        name: name.to_owned(),
                        label: resolved_label.clone(),
                        short_label: resolved_label.clone(),
                        tooltip: tooltip.map(str::to_owned),
                        stock_id: stock_id.map(str::to_owned),
                        icon_name: None,
                        gicon: None,
                        sensitive: true,
                        visible: true,
                        visible_horizontal: true,
                        visible_vertical: true,
                        visible_overflown: true,
                        is_important: false,
                        hide_if_empty: true,
                        always_show_image: false,
                        active: None,
                        draw_as_radio: false,
                    },
                    label_set: label.is_some(),
                    short_label_set: false,
                    blocked: false,
                    group: None,
                    accel_path: None,
                    accel_group: None,
                    accel_count: 0,
                    mode: ActionMode::Plain,
                }),
                activated: Signal::new(),
                changed: Signal::new(),
                notify: crate::signal::NotifySignal::new(),
                toggled: Signal::new(),
                radio_changed: Signal::new(),
                proxies: RefCell::new(Vec::new()),
                widget_proxies: RefCell::new(Vec::new()),
                notification_freezes: Cell::new(0),
                pending_notifications: RefCell::new(Vec::new()),
                icon_error: RefCell::new(None),
                activating: Cell::new(false),
                activate_restart: Cell::new(false),
                changing: Cell::new(false),
                change_restart: Cell::new(false),
                accel_closure: AcceleratorClosure::new(move |_| {
                    let Some(inner) = closure_owner.upgrade() else {
                        return false;
                    };
                    let action = Action(inner);
                    action.is_sensitive() && action.emit_activate().is_ok()
                }),
            }
        }));
        Ok(action)
    }

    pub fn snapshot(&self) -> ActionSnapshot {
        self.0.state.borrow().snapshot.clone()
    }

    pub fn downgrade(&self) -> WeakAction {
        WeakAction(Rc::downgrade(&self.0))
    }

    pub fn same_action(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn get_action_group(&self) -> Option<ActionGroup> {
        self.0
            .state
            .borrow()
            .group
            .as_ref()
            .and_then(|membership| membership.group.upgrade())
            .map(ActionGroup)
    }

    pub fn is_sensitive(&self) -> bool {
        self.get_sensitive()
            && self
                .get_action_group()
                .is_none_or(|group| group.get_sensitive())
    }

    pub fn is_visible(&self) -> bool {
        self.get_visible()
            && self
                .get_action_group()
                .is_none_or(|group| group.get_visible())
    }

    pub fn block_activate(&self) {
        self.0.state.borrow_mut().blocked = true;
    }

    pub fn unblock_activate(&self) {
        self.0.state.borrow_mut().blocked = false;
    }

    /// Blocked or insensitive actions ignore activation.
    pub fn activate(&self) -> Result<(), ActionError> {
        if self.0.state.borrow().blocked || !self.is_sensitive() {
            return Ok(());
        }
        self.emit_activate()
    }

    /// Group pre-activate, class default, activate handlers, then group post-activate.
    fn emit_activate(&self) -> Result<(), ActionError> {
        let group = self.get_action_group();
        if let Some(group) = &group {
            group.0.pre.emit(self);
        }
        let result = self.emit_activate_signal();
        if let Some(group) = &group {
            group.0.post.emit(self);
        }
        result
    }

    /// "activate" is G_SIGNAL_NO_RECURSE and run-first: a request while it runs only flags the
    /// running emission, which restarts at its class handler once the current handler returns.
    fn emit_activate_signal(&self) -> Result<(), ActionError> {
        let inner = &self.0;
        if inner.activating.replace(true) {
            inner.activate_restart.set(true);
            return Ok(());
        }
        let result = loop {
            inner.activate_restart.set(false);
            if let Err(error) = inner.class.activate(self) {
                break Err(error);
            }
            if inner.activate_restart.get() {
                continue;
            }
            let ids = inner.activated.snapshot_ids();
            let restart = &inner.activate_restart;
            inner
                .activated
                .emit_in(self, &ids, |_, ()| false, || restart.get());
            if !restart.get() {
                break Ok(());
            }
        };
        inner.activating.set(false);
        result
    }

    pub fn activate_default(&self) -> Result<(), ActionError> {
        let (toggle, radio) = {
            let state = self.0.state.borrow();
            (
                !matches!(state.mode, ActionMode::Plain),
                matches!(state.mode, ActionMode::Radio(_)),
            )
        };
        if radio {
            return RadioAction(self.clone()).activate_radio();
        }
        if toggle {
            let active = !self.snapshot().active.unwrap_or(false);
            self.set_active_raw(active)?;
            ToggleAction(self.clone()).toggled();
        }
        Ok(())
    }

    pub fn connect_activate(&self, callback: impl Fn(&Action) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&ActionPropertyChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    /// GObject "notify" (optionally "notify::detail") per property change, after the proxies
    /// resynchronized and before the typed changed signal; frozen changes thaw newest first.
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&crate::signal::PropertyNotify) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(detail, callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
            || self.0.changed.disconnect(handler)
            || self.0.notify.disconnect(handler)
            || self.0.toggled.disconnect(handler)
            || self.0.radio_changed.disconnect(handler)
    }

    /// An unset label falls back to the stock label; an unset short label follows the label.
    pub fn set_label(&self, label: Option<&str>) -> Result<(), ActionError> {
        let stock_id = {
            let mut state = self.0.state.borrow_mut();
            state.label_set = label.is_some();
            state.snapshot.label = label.map(str::to_owned);
            state.snapshot.stock_id.clone()
        };
        if label.is_none() && stock_id.is_some() {
            let resolved = self.0.environment.stock_label(stock_id.as_deref());
            self.0.state.borrow_mut().snapshot.label = resolved;
        }
        self.notify(ActionProperty::Label);
        if !self.0.state.borrow().short_label_set {
            let label = self.get_label();
            let result = self.set_short_label(label.as_deref());
            self.0.state.borrow_mut().short_label_set = false;
            result?;
        }
        Ok(())
    }

    pub fn set_short_label(&self, label: Option<&str>) -> Result<(), ActionError> {
        {
            let mut state = self.0.state.borrow_mut();
            state.short_label_set = label.is_some();
            state.snapshot.short_label = label
                .map(str::to_owned)
                .or_else(|| state.snapshot.label.clone());
        }
        self.notify(ActionProperty::ShortLabel);
        Ok(())
    }

    pub fn set_stock_id(&self, stock_id: Option<&str>) -> Result<(), ActionError> {
        self.0.state.borrow_mut().snapshot.stock_id = stock_id.map(str::to_owned);
        self.notify(ActionProperty::StockId);
        if !self.0.state.borrow().label_set {
            let resolved = self
                .0
                .environment
                .stock_label(self.get_stock_id().as_deref());
            let result = self.set_label(resolved.as_deref());
            self.0.state.borrow_mut().label_set = false;
            result?;
        }
        Ok(())
    }

    pub fn set_gicon(&self, icon: Option<Rc<GdkLaunchIcon>>) -> Result<(), ActionError> {
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().snapshot.gicon, icon);
        drop(retired);
        self.notify(ActionProperty::Gicon);
        Ok(())
    }

    fn icon_failure(&self, error: crate::image::ImageError) -> ActionError {
        self.0.icon_error.replace(Some(error));
        ActionError::IconUnavailable
    }

    pub fn take_icon_error(&self) -> Option<crate::image::ImageError> {
        self.0.icon_error.borrow_mut().take()
    }

    pub fn create_icon(&self) -> Result<Option<Image>, ActionError> {
        self.create_icon_at_size(crate::icon_set::IconSize::MENU)
    }

    pub fn create_icon_at_size(
        &self,
        size: crate::icon_set::IconSize,
    ) -> Result<Option<Image>, ActionError> {
        self.create_icon_for_property_at_size(None, size)
    }

    pub(crate) fn create_icon_for_property_at_size(
        &self,
        property: Option<ActionProperty>,
        size: crate::icon_set::IconSize,
    ) -> Result<Option<Image>, ActionError> {
        let mut snapshot = self.snapshot();
        match property {
            Some(ActionProperty::IconName) => {
                snapshot.stock_id = None;
                snapshot.gicon = None;
            }
            Some(ActionProperty::StockId) => {
                snapshot.gicon = None;
                snapshot.icon_name = None;
            }
            Some(ActionProperty::Gicon) => {
                if snapshot
                    .stock_id
                    .as_deref()
                    .is_some_and(|id| self.0.environment.has_stock_icon(id))
                {
                    return Ok(None);
                }
                snapshot.stock_id = None;
                snapshot.icon_name = None;
            }
            _ => {}
        }
        let environment = &self.0.environment;
        let image = Image::new();
        let fail = |error| self.icon_failure(error);
        image
            .set_icon_factories(&environment.stock_registry().icon_factories())
            .map_err(fail)?;
        image
            .set_icon_provider(Some(environment.icon_provider()))
            .map_err(fail)?;
        if let Some(id) = snapshot.stock_id.as_deref() {
            let explicit = environment
                .0
                .stock
                .borrow()
                .get(id)
                .and_then(|item| item.image.clone());
            if let Some(pixels) = explicit {
                let set = crate::icon_set::IconSet::new_from_pixbuf(pixels);
                image.set_from_icon_set(Some(set), size).map_err(fail)?;
                return Ok(Some(image));
            }
            if environment.has_stock_icon(id) {
                image.set_from_stock(Some(id), size).map_err(fail)?;
                return Ok(Some(image));
            }
        }
        if let Some(icon) = &snapshot.gicon {
            let icon = crate::image::ImageGicon::from_launch_icon(icon).map_err(fail)?;
            image
                .set_from_gicon(Some(Arc::new(icon)), size)
                .map_err(fail)?;
            return Ok(Some(image));
        }
        if let Some(name) = snapshot.icon_name.as_deref() {
            image.set_from_icon_name(Some(name), size).map_err(fail)?;
            return Ok(Some(image));
        }
        Ok(None)
    }

    pub fn get_accel_closure(&self) -> AcceleratorClosure {
        self.0.accel_closure.clone()
    }

    pub fn get_accel_path(&self) -> Option<String> {
        self.0.state.borrow().accel_path.clone()
    }

    pub fn set_accel_path(&self, path: Option<&str>) -> Result<(), ActionError> {
        self.0.state.borrow_mut().accel_path = path.map(str::to_owned);
        self.rebind_accelerator()
    }

    pub fn set_accel_group(&self, group: Option<AcceleratorGroup>) -> Result<(), ActionError> {
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().accel_group, group);
        drop(retired);
        self.rebind_accelerator()
    }

    pub fn connect_accelerator(&self) -> Result<(), ActionError> {
        self.acquire_accelerator().map(|_| ())
    }

    /// Counts one accelerator user; the first one installs the closure. False without path/group.
    pub(crate) fn acquire_accelerator(&self) -> Result<bool, ActionError> {
        let first = {
            let mut state = self.0.state.borrow_mut();
            if state.accel_path.is_none() || state.accel_group.is_none() {
                return Ok(false);
            }
            state.accel_count += 1;
            state.accel_count == 1
        };
        self.track_accelerator();
        if first {
            if let Err(error) = self.rebind_accelerator() {
                self.0.state.borrow_mut().accel_count -= 1;
                return Err(error);
            }
        }
        Ok(true)
    }

    pub fn disconnect_accelerator(&self) -> Result<(), ActionError> {
        let last = {
            let mut state = self.0.state.borrow_mut();
            if state.accel_path.is_none() || state.accel_group.is_none() {
                return Ok(());
            }
            state.accel_count = state
                .accel_count
                .checked_sub(1)
                .ok_or(ActionError::AcceleratorNotConnected)?;
            state.accel_count == 0
        };
        if last {
            if let Some(group) = self.0.accel_closure.group() {
                group.disconnect(Some(&self.0.accel_closure));
            }
        }
        Ok(())
    }

    fn track_accelerator(&self) {
        let mut bindings = self.0.environment.0.bindings.borrow_mut();
        bindings.retain(|binding| binding.strong_count() != 0);
        if !bindings
            .iter()
            .any(|binding| std::ptr::eq(binding.as_ptr(), Rc::as_ptr(&self.0)))
        {
            bindings.push(Rc::downgrade(&self.0));
        }
    }

    fn rebind_accelerator(&self) -> Result<(), ActionError> {
        if let Some(group) = self.0.accel_closure.group() {
            group.disconnect(Some(&self.0.accel_closure));
        }
        let (group, path, count) = {
            let state = self.0.state.borrow();
            (
                state.accel_group.clone(),
                state.accel_path.clone(),
                state.accel_count,
            )
        };
        let key = path
            .as_deref()
            .and_then(|path| self.0.environment.accelerator(path));
        if let (true, Some(group), Some(key)) = (count != 0, group, key) {
            group.connect(key, AcceleratorFlags::VISIBLE, &self.0.accel_closure)?;
        }
        Ok(())
    }

    pub fn get_proxies(&self) -> Vec<ActionProxy> {
        self.0
            .proxies
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(ActionProxy)
            .collect()
    }

    /// Actual bound controls, newest connection first across both control families.
    /// Ownership stays with the application/container; this result retains base states.
    pub fn get_proxy_widgets(&self) -> Vec<WidgetState> {
        let mut widgets = Vec::new();
        for proxy in self.get_proxies() {
            let binding = proxy.0.binding.borrow();
            if let Some(binding) = binding
                .as_ref()
                .filter(|binding| binding.action.same_action(self))
            {
                widgets.push((binding.connection, proxy.widget()));
            }
        }
        for proxy in self.0.widget_proxies.borrow().iter() {
            if let Some(widget) = proxy.widget.upgrade() {
                widgets.push((proxy.connection, widget));
            }
        }
        widgets.sort_by_key(|(connection, _)| std::cmp::Reverse(*connection));
        widgets.into_iter().map(|(_, widget)| widget).collect()
    }

    /// Makes this the proxy's related action, as gtk_activatable_set_related_action does.
    pub fn connect_proxy(&self, proxy: &ActionProxy) -> Result<(), ActionError> {
        proxy.set_related_action(Some(self))
    }

    /// Clears the proxy's related action when it is this action; false otherwise.
    pub fn disconnect_proxy(&self, proxy: &ActionProxy) -> Result<bool, ActionError> {
        if !proxy
            .related_action()
            .is_some_and(|action| action.same_action(self))
        {
            return Ok(false);
        }
        proxy.set_related_action(None)?;
        Ok(true)
    }

    pub fn create_menu(&self) -> Result<Option<OwnedWidget>, ActionError> {
        self.0.class.create_menu(self)
    }

    pub fn menu_item_type(&self) -> ActionProxyType {
        self.0.class.menu_item_type(self)
    }

    pub fn tool_item_type(&self) -> ActionProxyType {
        self.0.class.tool_item_type(self)
    }

    pub fn menu_item_type_default(&self) -> ActionProxyType {
        if self.snapshot().active.is_some() {
            ActionProxyType::of::<crate::menu::CheckMenuItem>()
        } else {
            ActionProxyType::of::<crate::menu::ImageMenuItem>()
        }
    }

    pub fn tool_item_type_default(&self) -> ActionProxyType {
        if self.snapshot().active.is_some() {
            ActionProxyType::of::<crate::tool_item::ToggleToolButton>()
        } else {
            ActionProxyType::of::<crate::tool_item::ToolButton>()
        }
    }

    pub fn create_menu_item(&self) -> Result<OwnedWidget, ActionError> {
        let created = self.0.class.create_menu_item(self)?;
        self.bind_created_proxy(&created)?;
        Ok(created)
    }

    pub fn create_tool_item(&self) -> Result<OwnedWidget, ActionError> {
        let created = self.0.class.create_tool_item(self)?;
        self.bind_created_proxy(&created)?;
        Ok(created)
    }

    pub fn create_menu_item_default(&self) -> Result<OwnedWidget, ActionError> {
        let snapshot = self.snapshot();
        if snapshot.active.is_none() {
            return self.0.class.construct_menu_item_type(self);
        }
        let radio = matches!(&self.0.state.borrow().mode, ActionMode::Radio(_));
        let item = crate::menu::CheckMenuItem::new().map_err(action_proxy_failure)?;
        item.set_draw_as_radio(radio || snapshot.draw_as_radio)
            .map_err(action_proxy_failure)?;
        Ok(OwnedWidget::new(item))
    }

    pub fn construct_menu_item_type_default(&self) -> Result<OwnedWidget, ActionError> {
        if self.snapshot().active.is_some() {
            return crate::menu::CheckMenuItem::new()
                .map(OwnedWidget::new)
                .map_err(action_proxy_failure);
        }
        let environment = crate::menu::ImageMenuEnvironment::new(
            self.0.environment.stock_registry(),
            Some(self.0.environment.icon_provider()),
        );
        let item = crate::menu::ImageMenuItem::with_environment(None, false, &environment)
            .map_err(action_proxy_failure)?;
        Ok(OwnedWidget::new(item))
    }

    pub fn create_tool_item_default(&self) -> Result<OwnedWidget, ActionError> {
        self.0.class.construct_tool_item_type(self)
    }

    pub fn construct_tool_item_type_default(&self) -> Result<OwnedWidget, ActionError> {
        let environment = crate::tool_item::ToolEnvironment::with_stock_registry(
            &self.0.environment.stock_registry(),
        );
        environment.set_icon_provider(Some(self.0.environment.icon_provider()));
        if self.snapshot().active.is_some() {
            let item = crate::tool_item::ToggleToolButton::new(&environment)
                .map_err(action_proxy_failure)?;
            Ok(OwnedWidget::new(item))
        } else {
            let item = crate::tool_item::ToolButton::new(&environment, None, None)
                .map_err(action_proxy_failure)?;
            Ok(OwnedWidget::new(item))
        }
    }

    /// Views a proxy as its MenuItem base, following Rust subclass parent instances.
    fn menu_item_body(body: &OwnedWidget) -> Option<crate::menu::MenuItem> {
        let mut current = Some(body.clone());
        while let Some(body) = current {
            let item = body
                .downcast_ref::<crate::menu::MenuItem>()
                .cloned()
                .or_else(|| {
                    body.downcast_ref::<crate::menu::ImageMenuItem>()
                        .map(|item| item.item())
                })
                .or_else(|| {
                    body.downcast_ref::<crate::menu::CheckMenuItem>()
                        .map(|item| item.item().clone())
                })
                .or_else(|| {
                    body.downcast_ref::<crate::menu::RadioMenuItem>()
                        .map(|item| item.item().clone())
                });
            if item.is_some() {
                return item;
            }
            current = body.parent_instance();
        }
        None
    }

    /// Views a proxy as its ToolItem base, following Rust subclass parent instances.
    fn tool_item_body(body: &OwnedWidget) -> Option<crate::tool_item::ToolItem> {
        use crate::tool_item as tool;
        let mut current = Some(body.clone());
        while let Some(body) = current {
            let item = body
                .downcast_ref::<tool::ToolItem>()
                .cloned()
                .or_else(|| {
                    body.downcast_ref::<tool::ToolButton>()
                        .map(|b| b.item().clone())
                })
                .or_else(|| {
                    body.downcast_ref::<tool::ToggleToolButton>()
                        .map(|b| b.item().clone())
                })
                .or_else(|| {
                    body.downcast_ref::<tool::RadioToolButton>()
                        .map(|b| b.item().clone())
                })
                .or_else(|| {
                    body.downcast_ref::<tool::MenuToolButton>()
                        .map(|b| b.item().clone())
                })
                .or_else(|| {
                    body.downcast_ref::<tool::SeparatorToolItem>()
                        .map(|b| b.item().clone())
                });
            if item.is_some() {
                return item;
            }
            current = body.parent_instance();
        }
        None
    }

    fn bind_created_proxy(&self, body: &OwnedWidget) -> Result<(), ActionError> {
        body.with_activatable(|interface| {
            interface.set_use_action_appearance(true)?;
            interface.set_related_action(Some(self))
        })?
        .ok_or(ActionError::ProxyConstructionFailed)
    }

    fn set_active_raw(&self, active: bool) -> Result<(), ActionError> {
        {
            let mut state = self.0.state.borrow_mut();
            if state.snapshot.active.is_none() {
                return Err(ActionError::NotToggle);
            }
            state.snapshot.active = Some(active);
        }
        self.notify(ActionProperty::Active);
        Ok(())
    }

    pub fn freeze_notify(&self) {
        self.0
            .notification_freezes
            .set(self.0.notification_freezes.get() + 1);
    }

    /// The outermost thaw delivers queued notifications, newest first; extra thaws are ignored.
    pub fn thaw_notify(&self) {
        let depth = self.0.notification_freezes.get();
        if depth == 0 {
            return;
        }
        self.0.notification_freezes.set(depth - 1);
        if depth == 1 {
            for property in self.0.pending_notifications.take() {
                self.dispatch_notification(property);
            }
        }
    }

    fn notify(&self, property: ActionProperty) {
        if self.0.notification_freezes.get() == 0 {
            self.dispatch_notification(property);
            return;
        }
        let mut pending = self.0.pending_notifications.borrow_mut();
        if !pending.contains(&property) {
            pending.insert(0, property);
        }
    }

    /// Proxies resynchronize before observers; a proxy rendering failure does not stop others.
    fn dispatch_notification(&self, property: ActionProperty) {
        for proxy in self.get_proxies() {
            let _ = proxy.update(self, property);
        }
        // GObject notifies only readable properties; GtkRadioAction "group" is write-only.
        if property != ActionProperty::RadioGroup {
            self.0.notify.emit(property.name());
        }
        self.0.changed.emit(&ActionPropertyChange {
            action: self.clone(),
            property,
            snapshot: self.snapshot(),
        });
    }

    pub fn property(&self, property: ActionProperty) -> Result<ActionPropertyValue, ActionError> {
        use ActionPropertyValue::{Boolean, Icon, Text};
        let snapshot = self.snapshot();
        let value = match property {
            ActionProperty::Name => Text(Some(snapshot.name)),
            ActionProperty::Label => Text(snapshot.label),
            ActionProperty::ShortLabel => Text(snapshot.short_label),
            ActionProperty::StockId => Text(snapshot.stock_id),
            ActionProperty::Tooltip => Text(snapshot.tooltip),
            ActionProperty::IconName => Text(snapshot.icon_name),
            ActionProperty::Gicon => Icon(snapshot.gicon),
            ActionProperty::IsImportant => Boolean(snapshot.is_important),
            ActionProperty::HideIfEmpty => Boolean(snapshot.hide_if_empty),
            ActionProperty::Sensitive => Boolean(snapshot.sensitive),
            ActionProperty::Visible => Boolean(snapshot.visible),
            ActionProperty::VisibleHorizontal => Boolean(snapshot.visible_horizontal),
            ActionProperty::VisibleVertical => Boolean(snapshot.visible_vertical),
            ActionProperty::VisibleOverflown => Boolean(snapshot.visible_overflown),
            ActionProperty::AlwaysShowImage => Boolean(snapshot.always_show_image),
            ActionProperty::DrawAsRadio if snapshot.active.is_some() => {
                Boolean(snapshot.draw_as_radio)
            }
            ActionProperty::Active if snapshot.active.is_some() => {
                Boolean(snapshot.active.unwrap_or(false))
            }
            ActionProperty::CurrentValue => match RadioAction::from_action(self) {
                Some(radio) => ActionPropertyValue::Integer(radio.get_current_value()),
                None => return Err(ActionError::InvalidTarget),
            },
            ActionProperty::Value => match RadioAction::from_action(self) {
                Some(radio) => ActionPropertyValue::Integer(radio.value()),
                None => return Err(ActionError::InvalidTarget),
            },
            _ => return Err(ActionError::InvalidTarget),
        };
        Ok(value)
    }

    /// Property writes freeze explicit and implicit notifications together. Equal
    /// property writes still notify; direct boolean setter equality remains quiet.
    pub fn set_property(
        &self,
        property: ActionProperty,
        value: ActionPropertyValue,
    ) -> Result<(), ActionError> {
        use ActionPropertyValue::{Boolean, Icon, Text};
        self.freeze_notify();
        let result = match (property, value) {
            (ActionProperty::Label, Text(value)) => self.set_label(value.as_deref()),
            (ActionProperty::ShortLabel, Text(value)) => self.set_short_label(value.as_deref()),
            (ActionProperty::StockId, Text(value)) => self.set_stock_id(value.as_deref()),
            (ActionProperty::Tooltip, Text(value)) => self.set_tooltip(value.as_deref()),
            (ActionProperty::IconName, Text(value)) => self.set_icon_name(value.as_deref()),
            (ActionProperty::Gicon, Icon(value)) => self.set_gicon(value),
            (ActionProperty::IsImportant, Boolean(value)) => self.set_is_important(value),
            (ActionProperty::HideIfEmpty, Boolean(value)) => self.set_hide_if_empty(value),
            (ActionProperty::Sensitive, Boolean(value)) => self.set_sensitive(value),
            (ActionProperty::Visible, Boolean(value)) => self.set_visible(value),
            (ActionProperty::VisibleHorizontal, Boolean(value)) => {
                self.set_visible_horizontal(value)
            }
            (ActionProperty::VisibleVertical, Boolean(value)) => self.set_visible_vertical(value),
            (ActionProperty::VisibleOverflown, Boolean(value)) => self.set_visible_overflown(value),
            (ActionProperty::AlwaysShowImage, Boolean(value)) => self.set_always_show_image(value),
            (ActionProperty::DrawAsRadio, Boolean(value)) if self.snapshot().active.is_some() => {
                ToggleAction(self.clone()).set_draw_as_radio(value)
            }
            (ActionProperty::Active, Boolean(value)) if self.snapshot().active.is_some() => {
                ToggleAction(self.clone()).set_active(value)
            }
            // GTK warns about a value no member holds and still notifies the write.
            (ActionProperty::CurrentValue, ActionPropertyValue::Integer(value)) => {
                match RadioAction::from_action(self).map(|radio| radio.set_current_value(value)) {
                    Some(Err(ActionError::MissingRadioValue)) => Ok(()),
                    Some(result) => result,
                    None => Err(ActionError::InvalidTarget),
                }
            }
            (ActionProperty::Value, ActionPropertyValue::Integer(value)) => {
                match RadioAction::from_action(self) {
                    Some(radio) => {
                        radio.store_value(value);
                        Ok(())
                    }
                    None => Err(ActionError::InvalidTarget),
                }
            }
            _ => Err(ActionError::InvalidTarget),
        };
        if result.is_ok() {
            self.notify(property);
        }
        self.thaw_notify();
        result
    }

    /// Writes one property through select and notifies; quiet only when compare is equal.
    fn set_field<T: PartialEq>(
        &self,
        property: ActionProperty,
        value: T,
        quiet_if_equal: bool,
        select: impl FnOnce(&mut ActionSnapshot) -> &mut T,
    ) -> Result<(), ActionError> {
        {
            let mut state = self.0.state.borrow_mut();
            let field = select(&mut state.snapshot);
            if quiet_if_equal && *field == value {
                return Ok(());
            }
            *field = value;
        }
        self.notify(property);
        Ok(())
    }
}

impl Action {
    pub fn get_name(&self) -> String {
        self.0.state.borrow().snapshot.name.clone()
    }

    pub fn get_label(&self) -> Option<String> {
        self.0.state.borrow().snapshot.label.clone()
    }

    pub fn get_short_label(&self) -> Option<String> {
        self.0.state.borrow().snapshot.short_label.clone()
    }

    pub fn get_tooltip(&self) -> Option<String> {
        self.0.state.borrow().snapshot.tooltip.clone()
    }

    pub fn set_tooltip(&self, value: Option<&str>) -> Result<(), ActionError> {
        let value = value.map(str::to_owned);
        self.set_field(ActionProperty::Tooltip, value, false, |s| &mut s.tooltip)
    }

    pub fn get_stock_id(&self) -> Option<String> {
        self.0.state.borrow().snapshot.stock_id.clone()
    }

    pub fn get_icon_name(&self) -> Option<String> {
        self.0.state.borrow().snapshot.icon_name.clone()
    }

    pub fn set_icon_name(&self, value: Option<&str>) -> Result<(), ActionError> {
        let value = value.map(str::to_owned);
        self.set_field(ActionProperty::IconName, value, false, |s| &mut s.icon_name)
    }

    pub fn get_gicon(&self) -> Option<Rc<GdkLaunchIcon>> {
        self.0.state.borrow().snapshot.gicon.clone()
    }

    pub fn get_sensitive(&self) -> bool {
        self.0.state.borrow().snapshot.sensitive
    }

    pub fn set_sensitive(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::Sensitive, value, true, |s| &mut s.sensitive)
    }

    pub fn get_visible(&self) -> bool {
        self.0.state.borrow().snapshot.visible
    }

    pub fn set_visible(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::Visible, value, true, |s| &mut s.visible)
    }

    pub fn get_visible_horizontal(&self) -> bool {
        self.0.state.borrow().snapshot.visible_horizontal
    }

    pub fn set_visible_horizontal(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::VisibleHorizontal, value, true, |s| {
            &mut s.visible_horizontal
        })
    }

    pub fn get_visible_vertical(&self) -> bool {
        self.0.state.borrow().snapshot.visible_vertical
    }

    pub fn set_visible_vertical(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::VisibleVertical, value, true, |s| {
            &mut s.visible_vertical
        })
    }

    pub fn get_visible_overflown(&self) -> bool {
        self.0.state.borrow().snapshot.visible_overflown
    }

    pub fn set_visible_overflown(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::VisibleOverflown, value, true, |s| {
            &mut s.visible_overflown
        })
    }

    pub fn get_is_important(&self) -> bool {
        self.0.state.borrow().snapshot.is_important
    }

    pub fn set_is_important(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::IsImportant, value, true, |s| {
            &mut s.is_important
        })
    }

    pub fn get_hide_if_empty(&self) -> bool {
        self.0.state.borrow().snapshot.hide_if_empty
    }

    pub fn set_hide_if_empty(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::HideIfEmpty, value, true, |s| {
            &mut s.hide_if_empty
        })
    }

    pub fn get_always_show_image(&self) -> bool {
        self.0.state.borrow().snapshot.always_show_image
    }

    pub fn set_always_show_image(&self, value: bool) -> Result<(), ActionError> {
        self.set_field(ActionProperty::AlwaysShowImage, value, true, |s| {
            &mut s.always_show_image
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionGroupProperty {
    Name,
    Sensitive,
    Visible,
    AccelGroup,
    Translation,
}

impl ActionGroupProperty {
    /// The GObject property name; None for the translation function, which is not one.
    pub fn name(self) -> Option<&'static str> {
        match self {
            Self::Name => Some("name"),
            Self::Sensitive => Some("sensitive"),
            Self::Visible => Some("visible"),
            Self::AccelGroup => Some("accel-group"),
            Self::Translation => None,
        }
    }
}

#[derive(Clone)]
pub struct ActionGroupChange {
    pub group: ActionGroup,
    pub property: ActionGroupProperty,
}

#[derive(Clone)]
pub struct ActionProxyEvent {
    pub action: Action,
    pub proxy: ActionProxyId,
    pub widget: WidgetState,
}

struct ActionWidgetProxyRecord {
    id: ActionProxyId,
    connection: OwnerId,
    widget: crate::widget::WeakWidgetState,
}

// Control bindings publish after synchronization and retire at their binding lifetime.
// Records hold weak widgets; a retired binding never announces again.
pub struct ActionWidgetProxy {
    action: Action,
    widget: crate::widget::WeakWidgetState,
    id: ActionProxyId,
    connection: Cell<Option<OwnerId>>,
    started: Cell<bool>,
    retired: Cell<bool>,
}

impl ActionWidgetProxy {
    pub fn id(&self) -> ActionProxyId {
        self.id
    }

    pub fn widget(&self) -> Option<WidgetState> {
        self.widget.upgrade()
    }

    pub(crate) fn prepare(action: &Action, widget: &WidgetState) -> Rc<Self> {
        Rc::new(Self {
            action: action.clone(),
            widget: widget.downgrade(),
            id: ActionProxyId(OwnerId::new()),
            connection: Cell::new(None),
            started: Cell::new(false),
            retired: Cell::new(false),
        })
    }

    pub(crate) fn announce(&self) -> Result<(), ActionError> {
        if self.retired.get() || self.started.replace(true) {
            return Ok(());
        }
        self.action.0.class.connect_widget_proxy(&self.action, self)
    }

    pub(crate) fn retire(&self) -> Result<(), ActionError> {
        if self.retired.replace(true) || !self.started.get() {
            return Ok(());
        }
        self.action
            .0
            .class
            .disconnect_widget_proxy(&self.action, self)
    }
}

impl Action {
    pub fn connect_widget_proxy_default(
        &self,
        proxy: &ActionWidgetProxy,
    ) -> Result<(), ActionError> {
        if !proxy.action.same_action(self) {
            return Err(ActionError::InvalidTarget);
        }
        if proxy.retired.get() || proxy.connection.get().is_some() {
            return Ok(());
        }
        let Some(widget) = proxy.widget() else {
            return Ok(());
        };
        let connection = OwnerId::new();
        {
            let mut records = self.0.widget_proxies.borrow_mut();
            records.retain(|record| record.widget.upgrade().is_some());
            records.insert(
                0,
                ActionWidgetProxyRecord {
                    id: proxy.id,
                    connection,
                    widget: proxy.widget.clone(),
                },
            );
        }
        proxy.connection.set(Some(connection));
        if let Some(group) = self.get_action_group() {
            group.0.proxy_connected.emit(&ActionProxyEvent {
                action: self.clone(),
                proxy: proxy.id,
                widget,
            });
        }
        Ok(())
    }

    pub fn disconnect_widget_proxy_default(
        &self,
        proxy: &ActionWidgetProxy,
    ) -> Result<(), ActionError> {
        if !proxy.action.same_action(self) {
            return Err(ActionError::InvalidTarget);
        }
        if proxy.connection.take().is_none() {
            return Ok(());
        }
        self.0
            .widget_proxies
            .borrow_mut()
            .retain(|record| record.id != proxy.id);
        if let (Some(group), Some(widget)) = (self.get_action_group(), proxy.widget()) {
            group.0.proxy_disconnected.emit(&ActionProxyEvent {
                action: self.clone(),
                proxy: proxy.id,
                widget,
            });
        }
        Ok(())
    }
}

impl Drop for ActionWidgetProxy {
    fn drop(&mut self) {
        let _ = self.retire();
    }
}

pub type ActionTranslator = Rc<dyn Fn(&str) -> Option<String>>;
pub type DomainTranslator = Rc<dyn Fn(Option<&str>, &str) -> Option<String>>;

pub type ActionTranslateFunction =
    fn(&ActionGroup, &str, Option<&dyn Any>) -> Result<Option<String>, ActionError>;
pub type ActionTranslateDestroy = fn(Option<&dyn Any>);

/// Function, owned data and destroy notifier; replacement runs the old notifier on its data.
#[derive(Default)]
pub struct ActionTranslateProvider {
    function: Option<ActionTranslateFunction>,
    data: Option<Rc<dyn Any>>,
    destroy: Option<ActionTranslateDestroy>,
}

impl ActionTranslateProvider {
    pub fn with_data(
        function: Option<ActionTranslateFunction>,
        data: Option<Rc<dyn Any>>,
        destroy: Option<ActionTranslateDestroy>,
    ) -> Self {
        Self {
            function,
            data,
            destroy,
        }
    }

    fn retire(self) {
        if let Some(destroy) = self.destroy {
            destroy(self.data.as_deref());
        }
    }
}

struct ClosureActionTranslator(ActionTranslator);

fn closure_action_translate(
    _group: &ActionGroup,
    text: &str,
    data: Option<&dyn Any>,
) -> Result<Option<String>, ActionError> {
    let translator = data
        .and_then(|data| data.downcast_ref::<ClosureActionTranslator>())
        .ok_or(ActionError::InvalidTarget)?;
    Ok((translator.0)(text))
}

struct DomainActionTranslator {
    domain: Option<String>,
    environment: ActionEnvironment,
}

fn domain_action_translate(
    group: &ActionGroup,
    text: &str,
    data: Option<&dyn Any>,
) -> Result<Option<String>, ActionError> {
    // The source gettext adapter bypasses empty inputs instead of returning a
    // catalog header; arbitrary custom callbacks still receive empty strings.
    if text.is_empty() {
        return Ok(Some(String::new()));
    }
    let data = data
        .and_then(|data| data.downcast_ref::<DomainActionTranslator>())
        .ok_or(ActionError::InvalidTarget)?;
    let custom = group.0.state.borrow().domain_translator.clone();
    if let Some(custom) = custom {
        return Ok(custom(data.domain.as_deref(), text));
    }
    // g_dgettext returns the message itself when its catalog cannot be used; the failure stays
    // observable on the environment.
    match data
        .environment
        .translation_context()
        .translate(data.domain.as_deref(), text)
    {
        Ok(translated) => Ok(Some(translated)),
        Err(error) => {
            data.environment.0.translation_failure.replace(Some(error));
            Ok(Some(text.to_owned()))
        }
    }
}

struct GroupState {
    name: String,
    sensitive: bool,
    visible: bool,
    actions: BTreeMap<String, Action>,
    accel_group: Option<AcceleratorGroup>,
    domain_translator: Option<DomainTranslator>,
}

struct GroupInner {
    identity: OwnerId,
    environment: ActionEnvironment,
    state: RefCell<GroupState>,
    class: Rc<dyn ActionGroupClass>,
    pre: Signal<Action>,
    post: Signal<Action>,
    proxy_connected: Signal<ActionProxyEvent>,
    proxy_disconnected: Signal<ActionProxyEvent>,
    changed: Signal<ActionGroupChange>,
    notify: crate::signal::NotifySignal,
    translation: RefCell<ActionTranslateProvider>,
}

impl Drop for GroupInner {
    fn drop(&mut self) {
        std::mem::take(self.translation.get_mut()).retire();
        let actions = std::mem::take(&mut self.state.get_mut().actions);
        for action in actions.into_values() {
            let detached = {
                let mut state = action.0.state.borrow_mut();
                let owned = state
                    .group
                    .as_ref()
                    .is_some_and(|membership| membership.identity == self.identity);
                if owned {
                    state.group = None;
                }
                owned
            };
            if detached {
                action.notify(ActionProperty::ActionGroup);
            }
        }
    }
}

#[derive(Clone)]
pub struct ActionGroup(Rc<GroupInner>);

/// A group reference that does not keep the group alive.
#[derive(Clone)]
pub struct WeakActionGroup(Weak<GroupInner>);

impl WeakActionGroup {
    pub fn upgrade(&self) -> Option<ActionGroup> {
        self.0.upgrade().map(ActionGroup)
    }
}

/// A GObject property value of an action group.
#[derive(Clone)]
pub enum ActionGroupPropertyValue {
    Text(Option<String>),
    Boolean(bool),
    AccelGroup(Option<AcceleratorGroup>),
}

impl fmt::Debug for ActionGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionGroup")
            .field("identity", &self.0.identity)
            .field("name", &self.get_name())
            .finish()
    }
}

pub trait ActionGroupClass {
    fn get_action(&self, group: &ActionGroup, name: &str) -> Option<Action> {
        group.stored_action(name)
    }
}

struct StandardActionGroupClass;

impl ActionGroupClass for StandardActionGroupClass {}

impl ActionGroup {
    pub fn new(environment: &ActionEnvironment, name: &str) -> Self {
        Self::with_class(environment, name, Rc::new(StandardActionGroupClass))
    }

    pub fn with_class(
        environment: &ActionEnvironment,
        name: &str,
        class: Rc<dyn ActionGroupClass>,
    ) -> Self {
        Self(Rc::new(GroupInner {
            identity: OwnerId::new(),
            environment: environment.clone(),
            class,
            state: RefCell::new(GroupState {
                name: name.to_owned(),
                sensitive: true,
                visible: true,
                actions: BTreeMap::new(),
                accel_group: None,
                domain_translator: None,
            }),
            pre: Signal::new(),
            post: Signal::new(),
            proxy_connected: Signal::new(),
            proxy_disconnected: Signal::new(),
            changed: Signal::new(),
            notify: crate::signal::NotifySignal::new(),
            translation: RefCell::new(ActionTranslateProvider::default()),
        }))
    }

    pub fn downgrade(&self) -> WeakActionGroup {
        WeakActionGroup(Rc::downgrade(&self.0))
    }

    pub fn get_name(&self) -> String {
        self.0.state.borrow().name.clone()
    }

    pub fn get_sensitive(&self) -> bool {
        self.0.state.borrow().sensitive
    }

    pub fn get_visible(&self) -> bool {
        self.0.state.borrow().visible
    }

    pub fn get_accel_group(&self) -> Option<AcceleratorGroup> {
        self.0.state.borrow().accel_group.clone()
    }

    pub fn get_action(&self, name: &str) -> Option<Action> {
        self.0.class.get_action(self, name)
    }

    pub fn stored_action(&self, name: &str) -> Option<Action> {
        self.0.state.borrow().actions.get(name).cloned()
    }

    pub fn list_actions(&self) -> Vec<Action> {
        self.0.state.borrow().actions.values().cloned().collect()
    }

    fn owns(&self, action: &Action) -> bool {
        action
            .0
            .state
            .borrow()
            .group
            .as_ref()
            .is_some_and(|membership| membership.identity == self.0.identity)
    }

    fn check_admission(&self, action: &Action) -> Result<(), ActionError> {
        if !self.0.environment.same_environment(&action.0.environment) {
            return Err(ActionError::ForeignEnvironment);
        }
        if action.get_action_group().is_some() {
            return Err(ActionError::AlreadyGrouped);
        }
        Ok(())
    }

    pub fn add_action(&self, action: &Action) -> Result<(), ActionError> {
        self.check_admission(action)?;
        let name = action.get_name();
        // GTK's uniqueness check looks the name up through the get_action class method.
        if self.get_action(&name).is_some() {
            return Err(ActionError::DuplicateName);
        }
        action.0.state.borrow_mut().group = Some(Membership {
            identity: self.0.identity,
            group: Rc::downgrade(&self.0),
        });
        self.0
            .state
            .borrow_mut()
            .actions
            .insert(name, action.clone());
        if let Some(group) = self.get_accel_group() {
            action.set_accel_group(Some(group))?;
        }
        action.notify(ActionProperty::ActionGroup);
        Ok(())
    }

    /// Unparsable accelerator text leaves the action without a default key, as GTK warns.
    pub fn add_action_with_accel(
        &self,
        action: &Action,
        accelerator: Option<&str>,
    ) -> Result<(), ActionError> {
        self.check_admission(action)?;
        let name = action.get_name();
        if self.get_action(&name).is_some() {
            return Err(ActionError::DuplicateName);
        }
        let path = format!("<Actions>/{}/{}", self.get_name(), name);
        let key = match accelerator {
            Some("") => None,
            Some(text) => self
                .0
                .environment
                .accelerator_policy()
                .parse(text)
                .ok()
                .filter(|key| key.keyval != 0),
            None => action
                .get_stock_id()
                .as_deref()
                .and_then(|id| self.0.environment.stock(id))
                .and_then(|item| item.accelerator),
        };
        if let Some(key) = key {
            if self.0.environment.accelerator(&path).is_none() {
                self.0.environment.set_accelerator(&path, Some(key))?;
            }
        }
        action.set_accel_path(Some(&path))?;
        self.add_action(action)
    }

    pub fn remove_action(&self, action: &Action) -> Option<Action> {
        let removed = self.0.state.borrow_mut().actions.remove(&action.get_name());
        if let Some(removed) = &removed {
            if self.owns(removed) {
                removed.0.state.borrow_mut().group = None;
            }
            removed.notify(ActionProperty::ActionGroup);
        }
        removed
    }

    fn set_flag(
        &self,
        value: bool,
        select: impl Fn(&mut GroupState) -> &mut bool,
        property: ActionProperty,
        group_property: ActionGroupProperty,
    ) {
        if self.write_flag(value, select, property) {
            self.emit_changed(group_property);
        }
    }

    // GObject notify of a group property (the translation function is not one), then the
    // typed changed signal.
    fn emit_changed(&self, property: ActionGroupProperty) {
        if let Some(name) = property.name() {
            self.0.notify.emit(name);
        }
        self.0.changed.emit(&ActionGroupChange {
            group: self.clone(),
            property,
        });
    }

    pub fn set_sensitive(&self, sensitive: bool) {
        self.set_flag(
            sensitive,
            |state| &mut state.sensitive,
            ActionProperty::Sensitive,
            ActionGroupProperty::Sensitive,
        );
    }

    pub fn set_visible(&self, visible: bool) {
        self.set_flag(
            visible,
            |state| &mut state.visible,
            ActionProperty::Visible,
            ActionGroupProperty::Visible,
        );
    }

    /// Setting the group already held changes nothing and notifies nothing, as GTK.
    pub fn set_accel_group(&self, group: Option<AcceleratorGroup>) -> Result<(), ActionError> {
        let same = match (&self.0.state.borrow().accel_group, &group) {
            (Some(held), Some(new)) => held.same_group(new),
            (None, None) => true,
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.store_accel_group(group)?;
        self.emit_changed(ActionGroupProperty::AccelGroup);
        Ok(())
    }

    fn store_accel_group(&self, group: Option<AcceleratorGroup>) -> Result<(), ActionError> {
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().accel_group, group.clone());
        drop(retired);
        for action in self.list_actions() {
            if self.owns(&action) {
                action.set_accel_group(group.clone())?;
            }
        }
        Ok(())
    }

    pub fn property(
        &self,
        property: ActionGroupProperty,
    ) -> Result<ActionGroupPropertyValue, ActionError> {
        let state = self.0.state.borrow();
        let value = match property {
            ActionGroupProperty::Name => ActionGroupPropertyValue::Text(Some(state.name.clone())),
            ActionGroupProperty::Sensitive => ActionGroupPropertyValue::Boolean(state.sensitive),
            ActionGroupProperty::Visible => ActionGroupPropertyValue::Boolean(state.visible),
            ActionGroupProperty::AccelGroup => {
                ActionGroupPropertyValue::AccelGroup(state.accel_group.clone())
            }
            ActionGroupProperty::Translation => return Err(ActionError::InvalidTarget),
        };
        Ok(value)
    }

    /// g_object_set twin: every accepted write notifies once, even an equal one; the
    /// construct-only name is refused without a notify.
    pub fn set_property(
        &self,
        property: ActionGroupProperty,
        value: ActionGroupPropertyValue,
    ) -> Result<(), ActionError> {
        use ActionGroupPropertyValue::{AccelGroup, Boolean};
        match (property, value) {
            (ActionGroupProperty::Sensitive, Boolean(value)) => {
                self.write_flag(
                    value,
                    |state| &mut state.sensitive,
                    ActionProperty::Sensitive,
                );
            }
            (ActionGroupProperty::Visible, Boolean(value)) => {
                self.write_flag(value, |state| &mut state.visible, ActionProperty::Visible);
            }
            (ActionGroupProperty::AccelGroup, AccelGroup(group)) => {
                self.store_accel_group(group)?
            }
            _ => return Err(ActionError::InvalidTarget),
        }
        self.emit_changed(property);
        Ok(())
    }

    /// Stores a flag and notifies the owned actions when it changed (true); no group notify.
    fn write_flag(
        &self,
        value: bool,
        select: impl Fn(&mut GroupState) -> &mut bool,
        property: ActionProperty,
    ) -> bool {
        if std::mem::replace(select(&mut self.0.state.borrow_mut()), value) == value {
            return false;
        }
        for action in self.list_actions() {
            if self.owns(&action) {
                action.notify(property);
            }
        }
        true
    }

    pub fn set_translate_func(&self, translator: Option<ActionTranslator>) {
        let provider = match translator {
            Some(translator) => ActionTranslateProvider::with_data(
                Some(closure_action_translate),
                Some(Rc::new(ClosureActionTranslator(translator))),
                None,
            ),
            None => ActionTranslateProvider::default(),
        };
        self.set_translate_provider(provider);
    }

    pub fn set_translation_domain(&self, domain: Option<&str>) {
        self.set_translate_provider(ActionTranslateProvider::with_data(
            Some(domain_action_translate),
            Some(Rc::new(DomainActionTranslator {
                domain: domain.map(str::to_owned),
                environment: self.0.environment.clone(),
            })),
            None,
        ));
    }

    pub fn set_translate_provider(&self, provider: ActionTranslateProvider) {
        self.0.translation.replace(provider).retire();
        self.emit_changed(ActionGroupProperty::Translation);
    }

    pub fn translate_function(&self) -> Option<ActionTranslateFunction> {
        self.0.translation.borrow().function
    }

    pub fn translate_data(&self) -> Option<Rc<dyn Any>> {
        self.0.translation.borrow().data.clone()
    }

    pub fn set_domain_translator(&self, translator: Option<DomainTranslator>) {
        let retired =
            std::mem::replace(&mut self.0.state.borrow_mut().domain_translator, translator);
        drop(retired);
    }

    pub fn translate_string(&self, text: Option<&str>) -> Result<Option<String>, ActionError> {
        let Some(text) = text else {
            return Ok(None);
        };
        let (function, data) = {
            let translation = self.0.translation.borrow();
            (translation.function, translation.data.clone())
        };
        match function {
            Some(function) => function(self, text, data.as_deref()),
            None => Ok(Some(text.to_owned())),
        }
    }

    pub fn connect_pre_activate(&self, callback: impl Fn(&Action) + 'static) -> HandlerId {
        self.0.pre.connect(callback)
    }

    pub fn connect_post_activate(&self, callback: impl Fn(&Action) + 'static) -> HandlerId {
        self.0.post.connect(callback)
    }

    pub fn connect_proxy_connected(
        &self,
        callback: impl Fn(&ActionProxyEvent) + 'static,
    ) -> HandlerId {
        self.0.proxy_connected.connect(callback)
    }

    pub fn connect_proxy_disconnected(
        &self,
        callback: impl Fn(&ActionProxyEvent) + 'static,
    ) -> HandlerId {
        self.0.proxy_disconnected.connect(callback)
    }

    pub fn connect_changed(&self, callback: impl Fn(&ActionGroupChange) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    /// GObject "notify" (optionally "notify::detail") of name, sensitive, visible and
    /// accel-group, before the typed changed signal.
    pub fn connect_notify(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&crate::signal::PropertyNotify) + 'static,
    ) -> HandlerId {
        self.0.notify.connect(detail, callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.notify.disconnect(handler)
            || self.0.pre.disconnect(handler)
            || self.0.post.disconnect(handler)
            || self.0.proxy_connected.disconnect(handler)
            || self.0.proxy_disconnected.disconnect(handler)
            || self.0.changed.disconnect(handler)
    }
}

#[derive(Clone, Debug)]
pub struct ToggleAction(Action);

impl ToggleAction {
    pub fn new(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
    ) -> Result<Self, ActionError> {
        Self::with_class(
            environment,
            name,
            label,
            tooltip,
            stock_id,
            Rc::new(StandardActionClass),
        )
    }

    pub fn with_class(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
        class: Rc<dyn ActionClass>,
    ) -> Result<Self, ActionError> {
        let action = Action::with_class(environment, name, label, tooltip, stock_id, class)?;
        {
            let mut state = action.0.state.borrow_mut();
            state.mode = ActionMode::Toggle;
            state.snapshot.active = Some(false);
        }
        Ok(Self(action))
    }

    pub fn action(&self) -> &Action {
        &self.0
    }

    /// GTK_TOGGLE_ACTION() of an action: the toggle view of a toggle or radio action.
    pub fn from_action(action: &Action) -> Option<Self> {
        let toggle = !matches!(action.0.state.borrow().mode, ActionMode::Plain);
        toggle.then(|| Self(action.clone()))
    }

    pub fn get_active(&self) -> bool {
        self.0.snapshot().active.unwrap_or(false)
    }

    pub fn get_draw_as_radio(&self) -> bool {
        self.0.snapshot().draw_as_radio
    }

    /// A differing state activates the action, which flips it through the class default.
    pub fn set_active(&self, active: bool) -> Result<(), ActionError> {
        if self.get_active() == active {
            return Ok(());
        }
        self.0.emit_activate()
    }

    pub fn set_draw_as_radio(&self, draw: bool) -> Result<(), ActionError> {
        self.0
            .set_field(ActionProperty::DrawAsRadio, draw, true, |s| {
                &mut s.draw_as_radio
            })
    }

    pub fn toggled(&self) {
        self.0.0.class.toggled(self);
        self.0.0.toggled.emit(self);
    }

    pub fn connect_toggled(&self, callback: impl Fn(&ToggleAction) + 'static) -> HandlerId {
        self.0.0.toggled.connect(callback)
    }
}

#[derive(Clone, Debug)]
pub struct RadioAction(Action);

impl RadioAction {
    pub fn new(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
        value: i32,
    ) -> Result<Self, ActionError> {
        Self::with_class(
            environment,
            name,
            label,
            tooltip,
            stock_id,
            value,
            Rc::new(StandardActionClass),
        )
    }

    pub fn with_class(
        environment: &ActionEnvironment,
        name: &str,
        label: Option<&str>,
        tooltip: Option<&str>,
        stock_id: Option<&str>,
        value: i32,
        class: Rc<dyn ActionClass>,
    ) -> Result<Self, ActionError> {
        let toggle = ToggleAction::with_class(environment, name, label, tooltip, stock_id, class)?;
        let group = Rc::new(RefCell::new(vec![Rc::downgrade(&toggle.0.0)]));
        {
            let mut state = toggle.0.0.state.borrow_mut();
            state.mode = ActionMode::Radio(RadioState { value, group });
            state.snapshot.draw_as_radio = true;
        }
        Ok(Self(toggle.0))
    }

    pub fn action(&self) -> &Action {
        &self.0
    }

    /// GTK_RADIO_ACTION() of an action: the radio view of a radio action.
    pub fn from_action(action: &Action) -> Option<Self> {
        let radio = matches!(action.0.state.borrow().mode, ActionMode::Radio(_));
        radio.then(|| Self(action.clone()))
    }

    pub fn toggle(&self) -> ToggleAction {
        ToggleAction(self.0.clone())
    }

    fn radio<T>(&self, read: impl FnOnce(&RadioState) -> T) -> T {
        match &self.0.0.state.borrow().mode {
            ActionMode::Radio(radio) => read(radio),
            _ => unreachable!("radio action mode"),
        }
    }

    pub fn value(&self) -> i32 {
        self.radio(|radio| radio.value)
    }

    /// The "value" property write (GTK has no typed setter): the group's current value follows
    /// when this member is active, and "value" notifies every time, even for an equal value.
    pub fn set_value(&self, value: i32) -> Result<(), ActionError> {
        self.0
            .set_property(ActionProperty::Value, ActionPropertyValue::Integer(value))
    }

    fn store_value(&self, value: i32) {
        if let ActionMode::Radio(radio) = &mut self.0.0.state.borrow_mut().mode {
            radio.value = value;
        }
    }

    fn group_storage(&self) -> RadioGroup {
        self.radio(|radio| radio.group.clone())
    }

    pub fn get_group(&self) -> Vec<RadioAction> {
        let group = self.group_storage();
        let members: Vec<_> = group
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .map(|inner| RadioAction(Action(inner)))
            .collect();
        members
            .into_iter()
            .filter(|member| Rc::ptr_eq(&member.group_storage(), &group))
            .collect()
    }

    fn active_peer(&self) -> Option<RadioAction> {
        self.get_group()
            .into_iter()
            .find(|member| !member.0.same_action(&self.0) && member.toggle().get_active())
    }

    pub fn get_current_value(&self) -> i32 {
        self.get_group()
            .into_iter()
            .find(|member| member.toggle().get_active())
            .map_or_else(|| self.value(), |member| member.value())
    }

    pub fn set_current_value(&self, value: i32) -> Result<(), ActionError> {
        let member = self
            .get_group()
            .into_iter()
            .find(|member| member.value() == value)
            .ok_or(ActionError::MissingRadioValue)?;
        member.toggle().set_active(true)
    }

    pub fn join_group(&self, member: Option<&RadioAction>) -> Result<(), ActionError> {
        self.set_group(member)
    }

    pub fn set_group(&self, member: Option<&RadioAction>) -> Result<(), ActionError> {
        let old = self.group_storage();
        let next = member.map_or_else(
            || Rc::new(RefCell::new(Vec::new())),
            RadioAction::group_storage,
        );
        if Rc::ptr_eq(&old, &next) {
            return Err(ActionError::InvalidRadioGroup);
        }
        match &mut self.0.0.state.borrow_mut().mode {
            ActionMode::Radio(radio) => radio.group = next.clone(),
            _ => return Err(ActionError::NotRadio),
        }
        old.borrow_mut().retain(|member| {
            member.strong_count() != 0 && member.as_ptr() != Rc::as_ptr(&self.0.0)
        });
        {
            let mut members = next.borrow_mut();
            members.retain(|member| member.strong_count() != 0);
            members.insert(0, Rc::downgrade(&self.0.0));
        }
        self.0.notify(ActionProperty::RadioGroup);
        if member.is_none() {
            self.toggle().set_active(true)?;
        }
        Ok(())
    }

    pub fn connect_changed(&self, callback: impl Fn(&RadioActionChanged) + 'static) -> HandlerId {
        self.0.0.radio_changed.connect(callback)
    }

    /// "changed" is G_SIGNAL_NO_RECURSE and run-first: a request while it runs is dropped and
    /// the running emission restarts, with its own current action, once the handler returns.
    fn emit_changed(&self, current: &RadioAction) {
        let inner = &self.0.0;
        if inner.changing.replace(true) {
            inner.change_restart.set(true);
            return;
        }
        let event = RadioActionChanged {
            action: self.clone(),
            current: current.clone(),
        };
        loop {
            inner.change_restart.set(false);
            inner.class.changed(self, current);
            if inner.change_restart.get() {
                continue;
            }
            let ids = inner.radio_changed.snapshot_ids();
            let restart = &inner.change_restart;
            inner
                .radio_changed
                .emit_in(&event, &ids, |_, ()| false, || restart.get());
            if !restart.get() {
                break;
            }
        }
        inner.changing.set(false);
    }

    /// Activating an inactive member deactivates its active peer, then every member observes
    /// changed; an active member only turns off when another member is also active.
    fn activate_radio(&self) -> Result<(), ActionError> {
        if self.toggle().get_active() {
            if self.active_peer().is_some() {
                self.0.set_active_raw(false)?;
            } else {
                self.0.notify(ActionProperty::Active);
            }
        } else {
            self.0.set_active_raw(true)?;
            if let Some(previous) = self.active_peer() {
                previous.0.emit_activate()?;
            }
            for member in self.get_group() {
                member.0.notify(ActionProperty::CurrentValue);
                member.emit_changed(self);
            }
        }
        self.toggle().toggled();
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ActionProxyId(OwnerId);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionProxyKind {
    Button,
    MenuItem,
    ToolItem,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionProxyOrientation {
    Horizontal,
    Vertical,
    Overflow,
}

/// Object-safe legacy action interface for widget bodies. Implementors retain
/// related-action ownership and synchronize properties; WidgetObject exposes it.
pub trait Activatable: WidgetObject {
    fn get_related_action(&self) -> Option<Action>;

    fn set_related_action(&self, action: Option<&Action>) -> Result<(), ActionError>;

    fn get_use_action_appearance(&self) -> bool;

    fn set_use_action_appearance(&self, enabled: bool) -> Result<(), ActionError>;
}

/// Action appearance last applied to a proxy, for host container placement policies.
#[derive(Clone, Debug)]
pub struct ActionProxyAppearance {
    pub tooltip: Option<String>,
    pub important: bool,
    pub draw_as_radio: bool,
    pub visible_horizontal: bool,
    pub visible_vertical: bool,
    pub visible_overflown: bool,
    pub hide_if_empty: bool,
}

/// Hooks operate on the retained Button/CheckButton body. A replacement class can chain
/// default operations.
pub trait ActivatableClass {
    fn update(
        &self,
        proxy: &ActionProxy,
        action: &Action,
        property: ActionProperty,
    ) -> Result<(), ActionError> {
        proxy.update_default(action, property)
    }

    fn sync_action_properties(
        &self,
        proxy: &ActionProxy,
        action: Option<&Action>,
    ) -> Result<(), ActionError> {
        proxy.sync_action_properties_default(action)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActivatableProperty {
    RelatedAction,
    UseActionAppearance,
}

#[derive(Clone, Debug)]
pub struct ActivatablePropertyChange {
    pub proxy: ActionProxy,
    pub property: ActivatableProperty,
}

struct ProxyBinding {
    action: Action,
    connection: OwnerId,
}

enum ProxyBody {
    Button(Button),
    Toggle(CheckButton),
}

impl ProxyBody {
    fn button(&self) -> Button {
        match self {
            Self::Button(button) => button.clone(),
            Self::Toggle(button) => button.button(),
        }
    }
}

pub(crate) struct WidgetRelatedAction {
    present: Box<dyn Fn() -> bool>,
    activate: Box<dyn Fn()>,
}

impl WidgetRelatedAction {
    pub(crate) fn present(&self) -> bool {
        (self.present)()
    }

    pub(crate) fn activate(&self) {
        (self.activate)();
    }
}

struct ProxyInner {
    identity: ActionProxyId,
    kind: ActionProxyKind,
    body: ProxyBody,
    binding: RefCell<Option<ProxyBinding>>,
    appearance: RefCell<Option<ActionProxyAppearance>>,
    orientation: Cell<ActionProxyOrientation>,
    submenu_empty: Cell<Option<bool>>,
    use_action_appearance: Cell<bool>,
    class: RefCell<Option<Rc<dyn ActivatableClass>>>,
    changed: Signal<ActivatablePropertyChange>,
}

impl Drop for ProxyInner {
    fn drop(&mut self) {
        let Some(binding) = self.binding.get_mut().take() else {
            return;
        };
        self.body.button().configure_action_clicked(false);
        binding
            .action
            .0
            .proxies
            .borrow_mut()
            .retain(|proxy| proxy.strong_count() != 0);
        if let Some(group) = binding.action.get_action_group() {
            group.0.proxy_disconnected.emit(&ActionProxyEvent {
                action: binding.action.clone(),
                proxy: self.identity,
                widget: self.body.button().widget().clone(),
            });
        }
    }
}

/// A control owns its related action; the action keeps only weak proxies. Menu/tool policies
/// are exposed to host containers; label, image, active and visibility update the body.
#[derive(Clone)]
pub struct ActionProxy(Rc<ProxyInner>);

impl fmt::Debug for ActionProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActionProxy")
            .field("id", &self.id())
            .field("kind", &self.kind())
            .finish()
    }
}

impl WidgetObject for ActionProxy {
    fn activatable(&self) -> Option<&dyn Activatable> {
        Some(self)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.button().owned_image_children())
    }
}

impl Activatable for ActionProxy {
    fn get_related_action(&self) -> Option<Action> {
        ActionProxy::get_related_action(self)
    }

    fn set_related_action(&self, action: Option<&Action>) -> Result<(), ActionError> {
        ActionProxy::set_related_action(self, action)
    }

    fn get_use_action_appearance(&self) -> bool {
        ActionProxy::get_use_action_appearance(self)
    }

    fn set_use_action_appearance(&self, enabled: bool) -> Result<(), ActionError> {
        ActionProxy::set_use_action_appearance(self, enabled)
    }
}

impl ActionProxy {
    pub fn new(action: &Action, kind: ActionProxyKind) -> Result<Self, ActionError> {
        let proxy = Self::new_unbound(kind, action.snapshot().active.is_some())?;
        action.connect_proxy(&proxy)?;
        Ok(proxy)
    }

    pub fn new_unbound(kind: ActionProxyKind, toggle: bool) -> Result<Self, ActionError> {
        // gtk_button_new and gtk_check_button_new: no label until an action supplies one.
        let body = if toggle {
            ProxyBody::Toggle(CheckButton::new_empty())
        } else {
            ProxyBody::Button(Button::new_empty())
        };
        body.button().set_use_underline(true)?;
        let proxy = Self(Rc::new(ProxyInner {
            identity: ActionProxyId(OwnerId::new()),
            kind,
            body,
            binding: RefCell::new(None),
            appearance: RefCell::new(None),
            orientation: Cell::new(ActionProxyOrientation::Horizontal),
            submenu_empty: Cell::new(None),
            use_action_appearance: Cell::new(true),
            class: RefCell::new(None),
            changed: Signal::new(),
        }));
        let getter = Rc::downgrade(&proxy.0);
        let activation = Rc::downgrade(&proxy.0);
        proxy
            .widget()
            .install_related_action(Rc::new(WidgetRelatedAction {
                present: Box::new(move || {
                    getter
                        .upgrade()
                        .is_some_and(|inner| ActionProxy(inner).related_action().is_some())
                }),
                activate: Box::new(move || {
                    let Some(proxy) = activation.upgrade().map(ActionProxy) else {
                        return;
                    };
                    // gtk_real_button_clicked only activates; a toggle action's new state comes
                    // back through its active update, never a full resync of the appearance.
                    if let Some(action) = proxy.related_action() {
                        let _ = action.activate();
                        let _ = proxy.update(&action, ActionProperty::Active);
                    }
                }),
            }));
        // Like GtkButton dispose, destruction leaves the related action through its hooks.
        let destroyed = Rc::downgrade(&proxy.0);
        proxy.widget().connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(proxy) = destroyed.upgrade().map(ActionProxy) {
                    let _ = proxy.do_set_related_action(None);
                }
            }
        })?;
        Ok(proxy)
    }

    pub fn set_class(&self, class: Option<Rc<dyn ActivatableClass>>) {
        let retired = self.0.class.replace(class);
        drop(retired);
    }

    pub fn get_related_action(&self) -> Option<Action> {
        self.related_action()
    }

    pub fn get_use_action_appearance(&self) -> bool {
        self.0.use_action_appearance.get()
    }

    /// A change resynchronizes the body; like g_object_set, every assignment notifies.
    pub fn set_use_action_appearance(&self, use_appearance: bool) -> Result<(), ActionError> {
        // Terminal destroy: a destroyed proxy keeps its binding and appearance policy.
        self.widget().ensure_live().map_err(ActionError::Widget)?;
        let result = if self.0.use_action_appearance.replace(use_appearance) == use_appearance {
            Ok(())
        } else {
            self.sync_action_properties(self.related_action().as_ref())
        };
        self.notify_activatable(ActivatableProperty::UseActionAppearance);
        result
    }

    /// Like gtk_button_set_related_action, an Actionable binding does not block the change;
    /// like g_object_set, an equal assignment still notifies.
    pub fn set_related_action(&self, action: Option<&Action>) -> Result<(), ActionError> {
        self.widget().ensure_live().map_err(ActionError::Widget)?;
        // g_object_set freezes notify: the synced label and related-action emit newest first.
        let _freeze = self.widget().freeze_notify();
        if same_optional_action(self.related_action().as_ref(), action) {
            self.notify_activatable(ActivatableProperty::RelatedAction);
            return Ok(());
        }
        // GtkButton reconnects its after-phase clicked activation before the shared helper.
        self.button().configure_action_clicked(action.is_some());
        let result = self.do_set_related_action(action);
        self.notify_activatable(ActivatableProperty::RelatedAction);
        result
    }

    /// GTK order: old disconnect_proxy hook, sync while the old action is blocked, new
    /// connect_proxy hook, then record. Failures keep committed steps; the first returns.
    pub fn do_set_related_action(&self, action: Option<&Action>) -> Result<(), ActionError> {
        let previous = self.related_action();
        if same_optional_action(previous.as_ref(), action) {
            return Ok(());
        }
        let disconnected = match &previous {
            Some(previous) => previous.0.class.disconnect_proxy(previous, self).map(drop),
            None => Ok(()),
        };
        let synchronized = {
            let _block = previous.as_ref().map(ActionActivationBlock::new);
            self.sync_action_properties(action)
        };
        let connected = match action {
            Some(action) => action.0.class.connect_proxy(action, self),
            None => Ok(()),
        };
        let retired = self.0.binding.replace(action.map(|action| ProxyBinding {
            action: action.clone(),
            connection: OwnerId::new(),
        }));
        drop(retired);
        disconnected.and(synchronized).and(connected)
    }

    pub fn connect_activatable_changed(
        &self,
        callback: impl Fn(&ActivatablePropertyChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_activatable_changed(&self, id: HandlerId) -> bool {
        self.0.changed.disconnect(id)
    }

    /// Emits the proxy change signal and the widget notify detail of the property.
    fn notify_activatable(&self, property: ActivatableProperty) {
        self.0.changed.emit(&ActivatablePropertyChange {
            proxy: self.clone(),
            property,
        });
        self.widget().notify_property(match property {
            ActivatableProperty::RelatedAction => "related-action",
            ActivatableProperty::UseActionAppearance => "use-action-appearance",
        });
    }

    pub fn update(&self, action: &Action, property: ActionProperty) -> Result<(), ActionError> {
        let class = self.0.class.borrow().clone();
        match class {
            Some(class) => class.update(self, action, property),
            None => self.update_default(action, property),
        }
    }

    pub fn sync_action_properties(&self, action: Option<&Action>) -> Result<(), ActionError> {
        self.widget().ensure_live().map_err(ActionError::Widget)?;
        let class = self.0.class.borrow().clone();
        match class {
            Some(class) => class.sync_action_properties(self, action),
            None => self.sync_action_properties_default(action),
        }
    }

    pub fn update_default(
        &self,
        action: &Action,
        property: ActionProperty,
    ) -> Result<(), ActionError> {
        self.sync_body(action, Some(property))
    }

    pub fn sync_action_properties_default(
        &self,
        action: Option<&Action>,
    ) -> Result<(), ActionError> {
        match action {
            Some(action) => self.sync_body(action, None),
            None => Ok(()),
        }
    }

    pub fn id(&self) -> ActionProxyId {
        self.0.identity
    }

    pub fn kind(&self) -> ActionProxyKind {
        self.0.kind
    }

    pub fn button(&self) -> Button {
        self.0.body.button()
    }

    pub fn check_button(&self) -> Option<CheckButton> {
        match &self.0.body {
            ProxyBody::Toggle(button) => Some(button.clone()),
            _ => None,
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.button().widget().clone()
    }

    pub fn related_action(&self) -> Option<Action> {
        self.0
            .binding
            .borrow()
            .as_ref()
            .map(|binding| binding.action.clone())
    }

    pub fn appearance(&self) -> Option<ActionProxyAppearance> {
        self.0.appearance.borrow().clone()
    }

    pub fn set_orientation(&self, orientation: ActionProxyOrientation) -> Result<(), ActionError> {
        self.0.orientation.set(orientation);
        self.resync()
    }

    pub fn set_submenu_empty(&self, empty: Option<bool>) -> Result<(), ActionError> {
        self.0.submenu_empty.set(empty);
        self.resync()
    }

    pub fn activate(&self) -> Result<(), ActionError> {
        match &self.0.body {
            ProxyBody::Button(button) => {
                button.activate()?;
            }
            ProxyBody::Toggle(button) => {
                button.activate()?;
            }
        }
        Ok(())
    }

    fn resync(&self) -> Result<(), ActionError> {
        match self.related_action() {
            Some(action) => self.sync_action_properties(Some(&action)),
            None => Ok(()),
        }
    }

    /// Applies the action to the body; property limits the update to affected parts.
    fn sync_body(
        &self,
        action: &Action,
        property: Option<ActionProperty>,
    ) -> Result<(), ActionError> {
        let snapshot = action.snapshot();
        let button = self.button();
        let includes = |choices: &[ActionProperty]| {
            property.is_none_or(|property| choices.contains(&property))
        };
        if includes(&[ActionProperty::Sensitive, ActionProperty::ActionGroup]) {
            self.widget().set_sensitive(action.is_sensitive())?;
        }
        if includes(&[
            ActionProperty::Visible,
            ActionProperty::ActionGroup,
            ActionProperty::VisibleHorizontal,
            ActionProperty::VisibleVertical,
            ActionProperty::VisibleOverflown,
            ActionProperty::HideIfEmpty,
        ]) {
            let orientation_visible = self.kind() != ActionProxyKind::ToolItem
                || match self.0.orientation.get() {
                    ActionProxyOrientation::Horizontal => snapshot.visible_horizontal,
                    ActionProxyOrientation::Vertical => snapshot.visible_vertical,
                    ActionProxyOrientation::Overflow => snapshot.visible_overflown,
                };
            let empty_hidden = self.kind() == ActionProxyKind::MenuItem
                && snapshot.hide_if_empty
                && self.0.submenu_empty.get() == Some(true);
            self.widget()
                .set_visible(action.is_visible() && orientation_visible && !empty_hidden)?;
        }
        if includes(&[ActionProperty::Active]) {
            if let (ProxyBody::Toggle(button), Some(active)) = (&self.0.body, snapshot.active) {
                let _guard = ActionActivationBlock::new(action);
                button.set_active(active)?;
            }
        }
        if includes(&[ActionProperty::Tooltip]) {
            self.widget()
                .set_tooltip_text(snapshot.tooltip.as_deref())?;
        }
        if self.get_use_action_appearance() {
            if let ProxyBody::Toggle(check) = &self.0.body {
                if self.kind() == ActionProxyKind::MenuItem
                    && includes(&[ActionProperty::DrawAsRadio])
                {
                    check.set_indicator_kind(if snapshot.draw_as_radio {
                        crate::widget_paint::WidgetIndicatorKind::Radio
                    } else {
                        crate::widget_paint::WidgetIndicatorKind::Check
                    })?;
                }
            }
            // Buttons and tool items show the short label (GtkButton updates on short-label,
            // not label); menu items show the label.
            let menu_item = self.kind() == ActionProxyKind::MenuItem;
            let label_property = if menu_item {
                ActionProperty::Label
            } else {
                ActionProperty::ShortLabel
            };
            if includes(&[label_property, ActionProperty::StockId]) {
                let label = if menu_item {
                    snapshot.label.as_deref()
                } else {
                    snapshot.short_label.as_deref()
                };
                button.set_label(label.unwrap_or_default())?;
            }
            if includes(&[
                ActionProperty::StockId,
                ActionProperty::IconName,
                ActionProperty::Gicon,
            ]) {
                // An unavailable icon renders as none; its detail stays on the action.
                let image = action.create_icon().unwrap_or(None);
                if let Some(image) = &image {
                    image.widget().set_visible(true)?;
                }
                button.set_image(image.as_ref())?;
            }
            *self.0.appearance.borrow_mut() = Some(ActionProxyAppearance {
                tooltip: snapshot.tooltip.clone(),
                important: snapshot.is_important,
                draw_as_radio: snapshot.draw_as_radio,
                visible_horizontal: snapshot.visible_horizontal,
                visible_vertical: snapshot.visible_vertical,
                visible_overflown: snapshot.visible_overflown,
                hide_if_empty: snapshot.hide_if_empty,
            });
        }
        if includes(&[ActionProperty::AlwaysShowImage]) {
            button.set_always_show_image(snapshot.always_show_image)?;
        }
        Ok(())
    }
}

fn same_optional_action(first: Option<&Action>, second: Option<&Action>) -> bool {
    match (first, second) {
        (None, None) => true,
        (Some(first), Some(second)) => first.same_action(second),
        _ => false,
    }
}

/// Blocks activation while a body is synchronized; drop restores the previous block state.
pub(crate) struct ActionActivationBlock {
    action: Action,
    previously_blocked: bool,
}

impl ActionActivationBlock {
    pub(crate) fn new(action: &Action) -> Self {
        let previously_blocked = action.0.state.borrow().blocked;
        action.block_activate();
        Self {
            action: action.clone(),
            previously_blocked,
        }
    }
}

impl Drop for ActionActivationBlock {
    fn drop(&mut self) {
        self.action.0.state.borrow_mut().blocked = self.previously_blocked;
    }
}

impl Action {
    /// Default connect_proxy: prepends the proxy to the proxy list, then the group emits
    /// connect-proxy.
    pub fn connect_proxy_default(&self, proxy: &ActionProxy) {
        {
            let mut proxies = self.0.proxies.borrow_mut();
            proxies.retain(|candidate| {
                candidate.strong_count() != 0 && candidate.as_ptr() != Rc::as_ptr(&proxy.0)
            });
            proxies.insert(0, Rc::downgrade(&proxy.0));
        }
        if let Some(group) = self.get_action_group() {
            group.0.proxy_connected.emit(&ActionProxyEvent {
                action: self.clone(),
                proxy: proxy.id(),
                widget: proxy.widget(),
            });
        }
    }

    /// Default disconnect_proxy: removes a listed proxy, then the group emits disconnect-proxy.
    pub fn disconnect_proxy_default(&self, proxy: &ActionProxy) -> bool {
        let listed = {
            let mut proxies = self.0.proxies.borrow_mut();
            let before = proxies.len();
            proxies.retain(|candidate| candidate.as_ptr() != Rc::as_ptr(&proxy.0));
            let listed = proxies.len() != before;
            proxies.retain(|candidate| candidate.strong_count() != 0);
            listed
        };
        if !listed {
            return false;
        }
        if let Some(group) = self.get_action_group() {
            group.0.proxy_disconnected.emit(&ActionProxyEvent {
                action: self.clone(),
                proxy: proxy.id(),
                widget: proxy.widget(),
            });
        }
        true
    }
}

impl Drop for ActionInner {
    fn drop(&mut self) {
        if let ActionMode::Radio(radio) = &self.state.get_mut().mode {
            radio
                .group
                .borrow_mut()
                .retain(|member| member.strong_count() != 0);
        }
        if let Some(group) = self.accel_closure.group() {
            group.disconnect(Some(&self.accel_closure));
        }
    }
}

/// Shared callback data has one final owner. A destroy callback runs after the
/// last retained signal capture is released, including when no entries connect.
#[derive(Clone)]
pub struct ActionCallbackData(Rc<CallbackDataInner>);

struct CallbackDataInner {
    value: Option<Box<dyn Any>>,
    destroy: Option<Box<dyn FnOnce(Box<dyn Any>)>>,
}

impl Drop for CallbackDataInner {
    fn drop(&mut self) {
        if let (Some(value), Some(destroy)) = (self.value.take(), self.destroy.take()) {
            destroy(value);
        }
    }
}

impl ActionCallbackData {
    pub fn new<T: Any>(value: T) -> Self {
        Self(Rc::new(CallbackDataInner {
            value: Some(Box::new(value)),
            destroy: None,
        }))
    }

    pub fn with_destroy<T: Any>(value: T, destroy: impl FnOnce(T) + 'static) -> Self {
        Self(Rc::new(CallbackDataInner {
            value: Some(Box::new(value)),
            destroy: Some(Box::new(move |value| {
                let value = value
                    .downcast::<T>()
                    .expect("callback data type remains fixed");
                destroy(*value);
            })),
        }))
    }

    pub fn downcast_ref<T: Any>(&self) -> Option<&T> {
        self.0.value.as_deref()?.downcast_ref()
    }
}

pub type ActionCallback = Rc<dyn Fn(&Action, &ActionCallbackData)>;
pub type RadioActionCallback = Rc<dyn Fn(&RadioActionChanged, &ActionCallbackData)>;

#[derive(Clone)]
pub struct ActionEntry {
    pub name: String,
    pub label: Option<String>,
    pub tooltip: Option<String>,
    pub stock_id: Option<String>,
    pub accelerator: Option<String>,
    pub callback: Option<ActionCallback>,
}

#[derive(Clone)]
pub struct ToggleActionEntry {
    pub entry: ActionEntry,
    pub active: bool,
}

#[derive(Clone)]
pub struct RadioActionEntry {
    pub entry: ActionEntry,
    pub value: i32,
}

#[derive(Clone, Copy)]
enum ActionEntryKind {
    Plain,
    Toggle,
    Radio,
}

/// Batch additions stop at the first failing entry; earlier entries stay added.
impl ActionGroup {
    pub fn add_actions(
        &self,
        entries: &[ActionEntry],
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        self.add_actions_full(entries, data)
    }

    pub fn add_actions_full(
        &self,
        entries: &[ActionEntry],
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        for entry in entries {
            let action = self.entry_action(entry, ActionEntryKind::Plain, |env, n, l, t, s| {
                Action::new(env, n, l, t, s)
            })?;
            connect_entry_callback(&action, entry, &data);
            self.add_action_with_accel(&action, entry.accelerator.as_deref())?;
        }
        Ok(())
    }

    pub fn add_toggle_actions(
        &self,
        entries: &[ToggleActionEntry],
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        self.add_toggle_actions_full(entries, data)
    }

    pub fn add_toggle_actions_full(
        &self,
        entries: &[ToggleActionEntry],
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        for entry in entries {
            let action =
                self.entry_action(&entry.entry, ActionEntryKind::Toggle, |env, n, l, t, s| {
                    ToggleAction::new(env, n, l, t, s).map(|toggle| toggle.0)
                })?;
            ToggleAction(action.clone()).set_active(entry.active)?;
            connect_entry_callback(&action, &entry.entry, &data);
            self.add_action_with_accel(&action, entry.entry.accelerator.as_deref())?;
        }
        Ok(())
    }

    pub fn add_radio_actions(
        &self,
        entries: &[RadioActionEntry],
        value: i32,
        changed: Option<RadioActionCallback>,
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        self.add_radio_actions_full(entries, value, changed, data)
    }

    /// The changed callback connects to the first radio action of the batch.
    pub fn add_radio_actions_full(
        &self,
        entries: &[RadioActionEntry],
        value: i32,
        changed: Option<RadioActionCallback>,
        data: ActionCallbackData,
    ) -> Result<(), ActionError> {
        let mut first = None;
        let mut previous: Option<RadioAction> = None;
        for entry in entries {
            let action =
                self.entry_action(&entry.entry, ActionEntryKind::Radio, |env, n, l, t, s| {
                    RadioAction::new(env, n, l, t, s, entry.value).map(|radio| radio.0)
                })?;
            let radio = RadioAction(action.clone());
            radio.set_group(previous.as_ref())?;
            if entry.value == value {
                radio.toggle().set_active(true)?;
            }
            self.add_action_with_accel(&action, entry.entry.accelerator.as_deref())?;
            first.get_or_insert_with(|| radio.clone());
            previous = Some(radio);
        }
        if let (Some(first), Some(changed)) = (first, changed) {
            first.connect_changed(move |event| changed(event, &data));
        }
        Ok(())
    }

    fn entry_action(
        &self,
        entry: &ActionEntry,
        kind: ActionEntryKind,
        constructor: impl FnOnce(
            &ActionEnvironment,
            &str,
            Option<&str>,
            Option<&str>,
            Option<&str>,
        ) -> Result<Action, ActionError>,
    ) -> Result<Action, ActionError> {
        if self.get_action(&entry.name).is_some() {
            return Err(ActionError::DuplicateName);
        }
        let label = self.translate_string(entry.label.as_deref())?;
        let tooltip = self.translate_string(entry.tooltip.as_deref())?;
        let action = constructor(
            &self.0.environment,
            &entry.name,
            label.as_deref(),
            tooltip.as_deref(),
            None,
        )?;
        if let Some(id) = entry.stock_id.as_deref() {
            match kind {
                ActionEntryKind::Plain => {
                    action.set_stock_id(Some(id))?;
                    if self.0.environment.has_icon_name(id) {
                        action.set_icon_name(Some(id))?;
                    }
                }
                ActionEntryKind::Toggle | ActionEntryKind::Radio => {
                    if self.0.environment.has_stock_icon(id) {
                        action.set_stock_id(Some(id))?;
                    } else {
                        action.set_icon_name(Some(id))?;
                    }
                }
            }
        }
        Ok(action)
    }
}

fn connect_entry_callback(action: &Action, entry: &ActionEntry, data: &ActionCallbackData) {
    if let Some(callback) = &entry.callback {
        let callback = callback.clone();
        let data = data.clone();
        action.connect_activate(move |action| callback(action, &data));
    }
}

const UI_MANAGER_ROOT_OPEN: &str = "<ui>";
const UI_MANAGER_ROOT_CLOSE: &str = "</ui>";
/// Spaces per nesting level in gtk_ui_manager_get_ui output.
const UI_PRINT_INDENT: usize = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiManagerItemType {
    Auto,
    Menubar,
    Menu,
    Toolbar,
    Placeholder,
    Popup,
    MenuItem,
    ToolItem,
    Separator,
    Accelerator,
    PopupWithAccels,
}

impl UiManagerItemType {
    fn requires_action(self) -> bool {
        matches!(
            self,
            Self::Menu | Self::MenuItem | Self::ToolItem | Self::Accelerator
        )
    }

    fn is_popup(self) -> bool {
        matches!(self, Self::Popup | Self::PopupWithAccels)
    }

    fn same_node_type(self, other: Self) -> bool {
        self == other || (self.is_popup() && other.is_popup())
    }
}

/// Markup offsets describe parser input, including an inserted UI root.
#[derive(Debug)]
pub enum UiManagerError {
    Action(ActionError),
    Menu(crate::menu::MenuError),
    Tool(crate::tool_item::ToolError),
    Box(crate::widget_box::WidgetBoxError),
    Io(std::io::Error),
    InvalidPath,
    InvalidType,
    InvalidXml,
    Markup {
        offset: Option<usize>,
        reason: &'static str,
    },
    MissingResource,
    Reentered,
    /// A host shell or toolbar no longer holds the sibling an item is placed after.
    StaleOperation,
    Scheduling(crate::context::ContextError),
}

impl fmt::Display for UiManagerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "UI manager: {self:?}")
    }
}

impl std::error::Error for UiManagerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Action(error) => Some(error),
            Self::Menu(error) => Some(error),
            Self::Tool(error) => Some(error),
            Self::Box(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::Scheduling(error) => Some(error),
            _ => None,
        }
    }
}

impl From<ActionError> for UiManagerError {
    fn from(error: ActionError) -> Self {
        Self::Action(error)
    }
}

impl From<WidgetError> for UiManagerError {
    fn from(error: WidgetError) -> Self {
        Self::Action(ActionError::Widget(error))
    }
}

impl From<crate::menu::MenuError> for UiManagerError {
    fn from(error: crate::menu::MenuError) -> Self {
        Self::Menu(error)
    }
}

impl From<crate::tool_item::ToolError> for UiManagerError {
    fn from(error: crate::tool_item::ToolError) -> Self {
        Self::Tool(error)
    }
}

impl From<crate::widget_box::WidgetBoxError> for UiManagerError {
    fn from(error: crate::widget_box::WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

#[derive(Clone)]
pub struct UiManagerProxy {
    pub action: Action,
    pub widget: WidgetState,
}

/// Class handlers run before the connected handlers of the matching signal.
pub trait UiManagerClass {
    fn actions_changed(&self, _manager: &UiManager) {}

    fn add_widget(&self, _manager: &UiManager, _widget: &OwnedWidget) {}

    fn connect_proxy(&self, _manager: &UiManager, _proxy: &UiManagerProxy) {}

    fn disconnect_proxy(&self, _manager: &UiManager, _proxy: &UiManagerProxy) {}

    fn pre_activate(&self, _manager: &UiManager, _action: &Action) {}

    fn post_activate(&self, _manager: &UiManager, _action: &Action) {}

    fn get_action(
        &self,
        manager: &UiManager,
        path: &str,
    ) -> Result<Option<Action>, UiManagerError> {
        manager.get_action_default(path)
    }

    fn get_widget(
        &self,
        manager: &UiManager,
        path: &str,
    ) -> Result<Option<OwnedWidget>, UiManagerError> {
        manager.get_widget_default(path)
    }
}

struct DefaultUiManagerClass;

impl UiManagerClass for DefaultUiManagerClass {}

#[derive(Clone)]
struct UiDefinition {
    merge: u32,
    path: String,
    parent: String,
    name: String,
    action: Option<String>,
    kind: UiManagerItemType,
    top: bool,
    expand: bool,
    always_show_image: Option<bool>,
    anonymous: bool,
    original_action: Option<String>,
    referenced: bool,
}

#[derive(Clone)]
struct UiReference {
    merge: u32,
    action: Option<String>,
}

#[derive(Clone)]
struct UiNode {
    definition: UiDefinition,
    references: Vec<UiReference>,
}

// Ordering and metadata live in the persistent tree; the newest reference selects the action.
// Unreferenced parents stay while descendants remain (GTK3.24.52 node_prepend/remove_ui_reference).
#[derive(Clone, Default)]
struct UiTree {
    nodes: Vec<UiNode>,
}

impl UiTree {
    fn live_paths(&self) -> BTreeSet<String> {
        let mut live = BTreeSet::new();
        for node in self.nodes.iter().filter(|node| !node.references.is_empty()) {
            let mut path = node.definition.path.as_str();
            while !path.is_empty() {
                if !live.insert(path.to_owned()) {
                    break;
                }
                path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
            }
        }
        live
    }

    fn admit(
        &mut self,
        definition: UiDefinition,
        sibling: Option<&str>,
        markup: bool,
    ) -> Result<(), UiManagerError> {
        let existing = self
            .nodes
            .iter()
            .position(|node| node.definition.path == definition.path);
        let coalesces = existing.is_some_and(|index| {
            self.nodes[index]
                .references
                .last()
                .is_some_and(|reference| reference.merge == definition.merge)
        });
        if let Some(sibling) = sibling {
            if !self.nodes.iter().any(|node| {
                node.definition.path == sibling && node.definition.parent == definition.parent
            }) {
                return Err(UiManagerError::InvalidPath);
            }
        }
        let dead = existing.is_some_and(|_| !self.live_paths().contains(&definition.path));
        if dead && sibling == Some(definition.path.as_str()) {
            return Err(UiManagerError::InvalidPath);
        }
        let mut node = match existing {
            Some(index) => self.nodes.remove(index),
            None => UiNode {
                definition: definition.clone(),
                references: Vec::new(),
            },
        };
        if node.definition.original_action.is_none() {
            node.definition.original_action = definition.original_action.clone();
        }
        if node.definition.kind.is_popup()
            && definition.kind.is_popup()
            && (markup || definition.kind == UiManagerItemType::PopupWithAccels)
        {
            node.definition.kind = definition.kind;
        }
        if markup && definition.kind == UiManagerItemType::Separator {
            node.definition.expand = definition.expand;
        }
        if markup && definition.kind == UiManagerItemType::MenuItem {
            node.definition.always_show_image = definition.always_show_image;
        }
        let reference = UiReference {
            merge: definition.merge,
            action: definition.action.clone(),
        };
        match node.references.last_mut() {
            Some(last) if coalesces => *last = reference,
            _ => node.references.push(reference),
        }
        let position = if let Some(index) = existing.filter(|_| !dead) {
            index
        } else if let Some(sibling) = sibling {
            self.nodes
                .iter()
                .position(|node| node.definition.path == sibling)
                .map(|index| index + usize::from(!definition.top))
                .expect("retained UI sibling")
        } else if definition.top {
            self.nodes
                .iter()
                .position(|node| node.definition.parent == definition.parent)
                .unwrap_or(self.nodes.len())
        } else {
            self.nodes
                .iter()
                .rposition(|node| node.definition.parent == definition.parent)
                .map(|index| index + 1)
                .unwrap_or(self.nodes.len())
        };
        self.nodes.insert(position, node);
        Ok(())
    }

    fn remove_merge(&mut self, merge: u32) {
        for node in &mut self.nodes {
            if let Some(index) = node
                .references
                .iter()
                .rposition(|reference| reference.merge == merge)
            {
                node.references.remove(index);
            }
        }
    }

    /// Depth-first definitions in sibling order; dead nodes only when include_dead is set.
    fn snapshot(&self, include_dead: bool) -> Vec<UiDefinition> {
        let live = self.live_paths();
        let mut children: BTreeMap<&str, Vec<usize>> = BTreeMap::new();
        for (index, node) in self.nodes.iter().enumerate() {
            if include_dead || live.contains(&node.definition.path) {
                children
                    .entry(&node.definition.parent)
                    .or_default()
                    .push(index);
            }
        }
        let mut stack = children.get("/").cloned().unwrap_or_default();
        stack.reverse();
        let mut definitions = Vec::new();
        while let Some(index) = stack.pop() {
            let node = &self.nodes[index];
            let mut definition = node.definition.clone();
            definition.referenced = !node.references.is_empty();
            definition.action = node
                .references
                .last()
                .and_then(|reference| reference.action.clone());
            definitions.push(definition);
            if let Some(descendants) = children.get(node.definition.path.as_str()) {
                stack.extend(descendants.iter().rev().copied());
            }
        }
        definitions
    }

    fn sweep_dead(&mut self, preserved: &BTreeSet<String>) {
        let live = self.live_paths();
        self.nodes.retain(|node| {
            live.contains(&node.definition.path) || preserved.contains(&node.definition.path)
        });
    }
}

struct UiGroup {
    group: ActionGroup,
    handlers: Vec<HandlerId>,
}

#[derive(Clone)]
enum UiBody {
    Bar(crate::menu::MenuBar),
    Popup(crate::menu::Menu),
    Menu(crate::menu::MenuItem, crate::menu::Menu, OwnedWidget),
    Item(crate::menu::MenuItem, OwnedWidget),
    Toolbar(crate::tool_item::Toolbar),
    Tool(crate::tool_item::ToolItem, OwnedWidget),
    Placeholder(Box<UiBody>, Box<UiBody>),
    None,
}

impl UiBody {
    fn widget_state(&self) -> Option<WidgetState> {
        match self {
            Self::Bar(body) => Some(body.widget()),
            Self::Popup(body) => Some(body.widget()),
            Self::Menu(_, _, object) | Self::Item(_, object) => Some(object.widget_state()),
            Self::Toolbar(body) => Some(body.widget()),
            Self::Tool(_, object) => Some(object.widget_state()),
            Self::Placeholder(first, _) => first.widget_state(),
            Self::None => None,
        }
    }

    fn same_body(&self, other: &Self) -> bool {
        if let (
            Self::Placeholder(left_first, left_last),
            Self::Placeholder(right_first, right_last),
        ) = (self, other)
        {
            return left_first.same_body(right_first) && left_last.same_body(right_last);
        }
        match (self.widget_state(), other.widget_state()) {
            (Some(left), Some(right)) => left.shares_state_with(&right),
            (None, None) => true,
            _ => false,
        }
    }

    fn refreshed_submenu(&self) -> Result<Self, UiManagerError> {
        if let Self::Menu(item, _, object) = self {
            let menu = item
                .get_submenu()
                .ok_or(crate::menu::MenuError::MissingChild)?;
            Ok(Self::Menu(item.clone(), menu, object.clone()))
        } else {
            Ok(self.clone())
        }
    }

    fn last_widget(&self) -> Option<WidgetState> {
        match self {
            Self::Placeholder(_, last) => last.widget_state(),
            _ => self.widget_state(),
        }
    }

    fn object(&self) -> Option<OwnedWidget> {
        Some(match self {
            Self::Bar(body) => OwnedWidget::new(body.clone()),
            Self::Popup(body) => OwnedWidget::new(body.clone()),
            Self::Menu(_, _, object) | Self::Item(_, object) => object.clone(),
            Self::Toolbar(body) => OwnedWidget::new(body.clone()),
            Self::Tool(_, object) => object.clone(),
            Self::Placeholder(first, _) => return first.object(),
            Self::None => return None,
        })
    }

    fn retirement_objects(&self) -> Vec<OwnedWidget> {
        match self {
            Self::Placeholder(first, last) => {
                first.object().into_iter().chain(last.object()).collect()
            }
            _ => self.object().into_iter().collect(),
        }
    }

    fn synchronize_content(&self) -> Result<(), UiManagerError> {
        match self {
            Self::Bar(bar) => bar.shell().synchronize_ui_content()?,
            Self::Popup(menu) | Self::Menu(_, menu, _) => {
                menu.shell().synchronize_ui_content()?;
            }
            Self::Toolbar(toolbar) => toolbar.synchronize_ui_content()?,
            _ => {}
        }
        Ok(())
    }

    fn detach_from_host(&self) -> Result<(), UiManagerError> {
        match self {
            Self::Menu(item, _, _) | Self::Item(item, _) => {
                if let Some(shell) = item.parent_shell() {
                    shell.remove(item)?;
                }
            }
            Self::Tool(item, _) => {
                if let Some(toolbar) = item.toolbar() {
                    toolbar.remove(item)?;
                }
            }
            Self::Placeholder(first, last) => {
                first.detach_from_host()?;
                last.detach_from_host()?;
            }
            _ => {}
        }
        Ok(())
    }

    /// Inserts child right after previous in this shell or toolbar; an attached child must
    /// already belong to this host.
    fn attach_after(
        &self,
        child: &UiBody,
        previous: Option<&UiBody>,
    ) -> Result<(), UiManagerError> {
        if matches!(child, Self::None) {
            return Ok(());
        }
        let after = |widgets: Vec<WidgetState>| -> Result<Option<usize>, UiManagerError> {
            let Some(previous) = previous else {
                return Ok(None);
            };
            let widget = previous
                .widget_state()
                .ok_or(UiManagerError::StaleOperation)?;
            widgets
                .iter()
                .position(|item| item.shares_state_with(&widget))
                .map(|index| Some(index + 1))
                .ok_or(UiManagerError::StaleOperation)
        };
        let shell = match self {
            Self::Bar(bar) => Some(bar.shell()),
            Self::Popup(menu) | Self::Menu(_, menu, _) => Some(menu.shell()),
            _ => None,
        };
        if let (Some(shell), Self::Menu(item, _, _) | Self::Item(item, _)) = (shell, child) {
            if let Some(parent) = item.parent_shell() {
                return if parent.id() == shell.id() {
                    Ok(())
                } else {
                    Err(UiManagerError::InvalidType)
                };
            }
            let items = shell.items();
            let first = usize::from(items.first().is_some_and(|item| item.is_tearoff()));
            let widgets = items.iter().map(|item| item.widget()).collect();
            let position = after(widgets)?.unwrap_or(first);
            shell.insert(item, position as i32)?;
            return Ok(());
        }
        if let (Self::Toolbar(toolbar), Self::Tool(item, _)) = (self, child) {
            if let Some(parent) = item.toolbar() {
                return if parent.widget().shares_state_with(&toolbar.widget()) {
                    Ok(())
                } else {
                    Err(UiManagerError::InvalidType)
                };
            }
            let widgets = toolbar.items().iter().map(|item| item.widget()).collect();
            let position = after(widgets)?.unwrap_or(0);
            toolbar.insert(item, position as i32)?;
            return Ok(());
        }
        Err(UiManagerError::InvalidType)
    }
}

#[derive(Clone)]
struct UiResolved {
    definition: UiDefinition,
    action: Option<Action>,
    body: UiBody,
    order: usize,
}

fn ui_in_subtree(path: &str, root: &str) -> bool {
    path == root
        || path
            .strip_prefix(root)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

/// Children each host widget should hold, flattening placeholders into their first and last
/// separators around the placeholder content.
fn ui_desired_children(
    definitions: &[UiDefinition],
    nodes: &BTreeMap<String, UiResolved>,
) -> BTreeMap<String, Vec<UiBody>> {
    let mut desired: BTreeMap<String, Vec<UiBody>> = BTreeMap::new();
    let mut open: Vec<(&str, String, UiBody)> = Vec::new();
    for definition in definitions {
        while open
            .last()
            .is_some_and(|(path, _, _)| !ui_in_subtree(&definition.parent, path))
        {
            let (_, host, last) = open.pop().expect("open UI placeholder");
            desired.entry(host).or_default().push(last);
        }
        let mut parent = definition.parent.as_str();
        while let Some(node) = nodes
            .get(parent)
            .filter(|node| node.definition.kind == UiManagerItemType::Placeholder)
        {
            parent = &node.definition.parent;
        }
        let Some(node) = nodes.get(&definition.path) else {
            continue;
        };
        let children = desired.entry(parent.to_owned()).or_default();
        match &node.body {
            UiBody::Placeholder(first, last) => {
                children.push((**first).clone());
                open.push((&definition.path, parent.to_owned(), (**last).clone()));
            }
            body => children.push(body.clone()),
        }
    }
    while let Some((_, host, last)) = open.pop() {
        desired.entry(host).or_default().push(last);
    }
    desired
}

fn ui_postorder(nodes: &BTreeMap<String, UiResolved>) -> Vec<String> {
    let mut children: BTreeMap<&str, Vec<(&str, usize)>> = BTreeMap::new();
    for (path, node) in nodes {
        children
            .entry(&node.definition.parent)
            .or_default()
            .push((path, node.order));
    }
    for siblings in children.values_mut() {
        siblings.sort_by_key(|(_, order)| *order);
    }
    let mut stack: Vec<_> = children
        .get("/")
        .into_iter()
        .flatten()
        .rev()
        .map(|(path, _)| (*path, false))
        .collect();
    let mut order = Vec::new();
    while let Some((path, visited)) = stack.pop() {
        if visited {
            order.push(path.to_owned());
        } else {
            stack.push((path, true));
            if let Some(descendants) = children.get(path) {
                stack.extend(descendants.iter().rev().map(|(path, _)| (*path, false)));
            }
        }
    }
    order
}

/// The first popup ancestor kind of a definition, if any.
fn ui_enclosing_popup(
    definition: &UiDefinition,
    definitions: &BTreeMap<&str, &UiDefinition>,
) -> Option<UiManagerItemType> {
    let mut parent = definition.parent.as_str();
    while let Some(ancestor) = definitions.get(parent) {
        if ancestor.kind.is_popup() {
            return Some(ancestor.kind);
        }
        parent = &ancestor.parent;
    }
    None
}

/// One accelerator connection of a merged action; dropping it releases the connection.
struct UiActionLease(Action);

impl Drop for UiActionLease {
    fn drop(&mut self) {
        let _ = self.0.disconnect_accelerator();
    }
}

struct UiManagerInner {
    environment: ActionEnvironment,
    tools: crate::tool_item::ToolEnvironment,
    menus: crate::menu::MenuEnvironment,
    group: AcceleratorGroup,
    groups: RefCell<Vec<UiGroup>>,
    tree: RefCell<UiTree>,
    resolved: RefCell<BTreeMap<String, UiResolved>>,
    leases: RefCell<BTreeMap<OwnerId, Rc<UiActionLease>>>,
    next_merge: Cell<u32>,
    dirty: Cell<bool>,
    updates: UiUpdateQueue,
    add_tearoffs: Cell<bool>,
    updating: Cell<bool>,
    class: Rc<dyn UiManagerClass>,
    actions_changed: Signal<()>,
    add_widget: Signal<OwnedWidget>,
    connect_proxy: Signal<UiManagerProxy>,
    disconnect_proxy: Signal<UiManagerProxy>,
    pre_activate: Signal<Action>,
    post_activate: Signal<Action>,
    properties: Signal<&'static str>,
    resources: RefCell<BTreeMap<String, String>>,
    error: RefCell<Option<UiManagerError>>,
}

// The idle source holds a weak manager. A dispatch during a running update (from a nested
// loop) is deferred until that update ends.
#[derive(Default)]
struct UiUpdateQueue {
    main_loop: RefCell<Option<crate::context::MainLoop>>,
    source: Cell<Option<crate::context::MainSourceId>>,
    // The loop holding the source: the bound loop or the fallback default loop.
    source_loop: RefCell<Option<crate::context::WeakMainLoop>>,
    deferred: Cell<bool>,
}

impl UiUpdateQueue {
    fn cancel_source(&self) {
        let source = self.source.take();
        let main_loop = self.source_loop.borrow_mut().take();
        if let (Some(main_loop), Some(source)) = (main_loop.and_then(|weak| weak.upgrade()), source)
        {
            main_loop.source_remove(source);
        }
    }
}

impl Drop for UiUpdateQueue {
    fn drop(&mut self) {
        self.cancel_source();
    }
}

/// Ends an update; a deferred idle dispatch is rescheduled when changes remain.
struct UiUpdating<'a>(&'a UiManager);

impl Drop for UiUpdating<'_> {
    fn drop(&mut self) {
        let manager = self.0;
        manager.0.updating.set(false);
        if manager.0.updates.deferred.replace(false) && manager.updates_pending() {
            if let Err(error) = manager.schedule_update() {
                manager.0.error.replace(Some(error));
            }
        }
    }
}

impl Drop for UiManagerInner {
    fn drop(&mut self) {
        for entry in std::mem::take(self.groups.get_mut()) {
            for id in entry.handlers {
                entry.group.disconnect(id);
            }
        }
    }
}

#[derive(Clone)]
pub struct UiManager(Rc<UiManagerInner>);

/// The merge id GtkUIManager's construction consumes for its root node.
const UI_ROOT_MERGE_ID: u32 = 1;

impl UiManager {
    pub fn new(environment: &ActionEnvironment, tools: &crate::tool_item::ToolEnvironment) -> Self {
        Self::with_class(environment, tools, Rc::new(DefaultUiManagerClass))
    }

    pub fn with_class(
        environment: &ActionEnvironment,
        tools: &crate::tool_item::ToolEnvironment,
        class: Rc<dyn UiManagerClass>,
    ) -> Self {
        Self(Rc::new(UiManagerInner {
            environment: environment.clone(),
            tools: tools.clone(),
            menus: tools.menus().clone(),
            group: AcceleratorGroup::new(environment.accelerator_policy()),
            groups: RefCell::new(Vec::new()),
            tree: RefCell::new(UiTree::default()),
            resolved: RefCell::new(BTreeMap::new()),
            leases: RefCell::new(BTreeMap::new()),
            // GtkUIManager's root node takes the first merge id, so callers start at 2.
            next_merge: Cell::new(UI_ROOT_MERGE_ID),
            dirty: Cell::new(false),
            updates: UiUpdateQueue::default(),
            add_tearoffs: Cell::new(false),
            updating: Cell::new(false),
            class,
            actions_changed: Signal::new(),
            add_widget: Signal::new(),
            connect_proxy: Signal::new(),
            disconnect_proxy: Signal::new(),
            pre_activate: Signal::new(),
            post_activate: Signal::new(),
            properties: Signal::new(),
            resources: RefCell::new(BTreeMap::new()),
            error: RefCell::new(None),
        }))
    }

    /// Rebinding cancels the idle, keeping changes. Unbound, the idle uses the default loop of its
    /// widgets' runtime, else getters flush synchronously; failures reach take_error.
    pub fn set_update_main_loop(
        &self,
        main_loop: Option<crate::context::MainLoop>,
    ) -> Result<(), UiManagerError> {
        let queue = &self.0.updates;
        queue.cancel_source();
        queue.deferred.set(false);
        let retired = queue.main_loop.replace(main_loop);
        drop(retired);
        self.schedule_update()
    }

    pub fn updates_pending(&self) -> bool {
        self.0.dirty.get()
    }

    fn schedule_update(&self) -> Result<(), UiManagerError> {
        let queue = &self.0.updates;
        if !self.0.dirty.get() || queue.source.get().is_some() {
            return Ok(());
        }
        let Some(main_loop) = self.update_loop() else {
            return Ok(());
        };
        let owner = Rc::downgrade(&self.0);
        let source = main_loop
            .idle_add(move || {
                if let Some(inner) = owner.upgrade() {
                    let manager = UiManager(inner);
                    manager.0.updates.source.set(None);
                    if manager.0.updating.get() {
                        manager.0.updates.deferred.set(true);
                    } else if let Err(error) = manager.ensure_update() {
                        manager.0.error.replace(Some(error));
                    }
                }
                false
            })
            .map_err(UiManagerError::Scheduling)?;
        queue.source.set(Some(source));
        queue.source_loop.replace(Some(main_loop.downgrade()));
        Ok(())
    }

    // The bound loop, else the default loop of the first merged widget's runtime.
    fn update_loop(&self) -> Option<crate::context::MainLoop> {
        if let Some(main_loop) = self.0.updates.main_loop.borrow().clone() {
            return Some(main_loop);
        }
        let widgets: Vec<OwnedWidget> = self
            .0
            .resolved
            .try_borrow()
            .ok()?
            .values()
            .filter_map(|node| node.body.object())
            .collect();
        widgets.iter().find_map(|widget| {
            let runtime = widget.widget_state().timer_event_runtime().ok()??;
            runtime.context().default_main_loop()
        })
    }

    /// Marks the merged UI as changed, schedules the idle update and notifies the property.
    fn changed(&self, property: &'static str) -> Result<(), UiManagerError> {
        self.0.dirty.set(true);
        let scheduled = self.schedule_update();
        self.0.properties.emit(&property);
        scheduled
    }

    pub fn new_merge_id(&self) -> u32 {
        let id = self.0.next_merge.get() + 1;
        self.0.next_merge.set(id);
        id
    }

    pub fn get_action_groups(&self) -> Vec<ActionGroup> {
        self.0
            .groups
            .borrow()
            .iter()
            .map(|entry| entry.group.clone())
            .collect()
    }

    fn forward<T: 'static>(
        &self,
        emit: impl Fn(&UiManager, &T) + 'static,
    ) -> impl Fn(&T) + 'static {
        let owner = Rc::downgrade(&self.0);
        move |value: &T| {
            if let Some(inner) = owner.upgrade() {
                emit(&UiManager(inner), value);
            }
        }
    }

    fn emit_proxy(&self, event: &ActionProxyEvent, connected: bool) {
        let proxy = UiManagerProxy {
            action: event.action.clone(),
            widget: event.widget.clone(),
        };
        if connected {
            self.0.class.connect_proxy(self, &proxy);
            self.0.connect_proxy.emit(&proxy);
        } else {
            self.0.class.disconnect_proxy(self, &proxy);
            self.0.disconnect_proxy.emit(&proxy);
        }
    }

    fn emit_activation(&self, action: &Action, pre: bool) {
        if pre {
            self.0.class.pre_activate(self, action);
            self.0.pre_activate.emit(action);
        } else {
            self.0.class.post_activate(self, action);
            self.0.post_activate.emit(action);
        }
    }

    fn emit_actions_changed(&self) {
        self.0.class.actions_changed(self);
        self.0.actions_changed.emit(&());
    }

    /// A negative or too large position appends; an inserted group forwards its signals.
    pub fn insert_action_group(
        &self,
        group: &ActionGroup,
        position: i32,
    ) -> Result<(), UiManagerError> {
        if self
            .0
            .groups
            .borrow()
            .iter()
            .any(|entry| Rc::ptr_eq(&entry.group.0, &group.0))
        {
            return Ok(());
        }
        if !group.0.environment.same_environment(&self.0.environment) {
            return Err(ActionError::ForeignEnvironment.into());
        }
        self.0.dirty.set(true);
        let handlers = vec![
            group.connect_pre_activate(
                self.forward(|manager, action| manager.emit_activation(action, true)),
            ),
            group.connect_post_activate(
                self.forward(|manager, action| manager.emit_activation(action, false)),
            ),
            group.connect_proxy_connected(
                self.forward(|manager, event| manager.emit_proxy(event, true)),
            ),
            group.connect_proxy_disconnected(
                self.forward(|manager, event| manager.emit_proxy(event, false)),
            ),
        ];
        {
            let mut groups = self.0.groups.borrow_mut();
            let position = usize::try_from(position).map_or(groups.len(), |p| p.min(groups.len()));
            groups.insert(
                position,
                UiGroup {
                    group: group.clone(),
                    handlers,
                },
            );
        }
        self.schedule_update()?;
        self.emit_actions_changed();
        Ok(())
    }

    pub fn remove_action_group(&self, group: &ActionGroup) -> Result<(), UiManagerError> {
        let position = self
            .0
            .groups
            .borrow()
            .iter()
            .position(|entry| Rc::ptr_eq(&entry.group.0, &group.0));
        let Some(position) = position else {
            return Ok(());
        };
        self.0.dirty.set(true);
        let entry = self.0.groups.borrow_mut().remove(position);
        for id in entry.handlers {
            entry.group.disconnect(id);
        }
        self.schedule_update()?;
        self.emit_actions_changed();
        Ok(())
    }

    pub fn get_accel_group(&self) -> AcceleratorGroup {
        self.0.group.clone()
    }

    fn find_action(&self, name: Option<&str>) -> Option<Action> {
        let name = name?;
        self.get_action_groups()
            .iter()
            .find_map(|group| group.get_action(name))
    }

    pub fn add_ui(
        &self,
        merge: u32,
        path: &str,
        name: &str,
        action: Option<&str>,
        kind: UiManagerItemType,
        top: bool,
    ) -> Result<(), UiManagerError> {
        self.add_ui_named(merge, path, Some(name), action, kind, top)
    }

    /// A null name creates an unmergeable anonymous separator. Leaf paths are sibling
    /// anchors (top before, bottom after); live named nodes keep position on re-merge.
    pub fn add_ui_named(
        &self,
        merge: u32,
        path: &str,
        name: Option<&str>,
        action: Option<&str>,
        mut kind: UiManagerItemType,
        top: bool,
    ) -> Result<(), UiManagerError> {
        if merge == 0 {
            return Err(UiManagerError::InvalidPath);
        }
        match name {
            Some(name) if name.is_empty() || name.contains('/') => {
                return Err(UiManagerError::InvalidPath);
            }
            None if kind != UiManagerItemType::Separator => {
                return Err(UiManagerError::InvalidPath);
            }
            _ => {}
        }
        let mut parent = ui_path(path)?;
        let mut sibling = None;
        let mut next = self.0.tree.borrow().clone();
        let definitions: Vec<_> = next
            .nodes
            .iter()
            .map(|node| node.definition.clone())
            .collect();
        while parent != "/" {
            let Some(anchor) = definitions.iter().find(|node| node.path == parent) else {
                return Ok(());
            };
            if !matches!(
                anchor.kind,
                UiManagerItemType::MenuItem
                    | UiManagerItemType::ToolItem
                    | UiManagerItemType::Separator
            ) {
                break;
            }
            sibling = Some(parent);
            parent = anchor.parent.clone();
        }
        let parent_kind = ui_parent_kind(&parent, &definitions);
        if kind == UiManagerItemType::Auto {
            kind = match (parent_kind, action.is_some()) {
                (None, _) => return Err(UiManagerError::InvalidType),
                (_, false) => UiManagerItemType::Separator,
                (Some(UiManagerItemType::Toolbar), true) => UiManagerItemType::ToolItem,
                (Some(_), true) => UiManagerItemType::MenuItem,
            };
        }
        let valid = if parent == "/" {
            matches!(
                kind,
                UiManagerItemType::Menubar
                    | UiManagerItemType::Toolbar
                    | UiManagerItemType::Popup
                    | UiManagerItemType::PopupWithAccels
                    | UiManagerItemType::Accelerator
            )
        } else {
            match parent_kind {
                Some(UiManagerItemType::Toolbar) => matches!(
                    kind,
                    UiManagerItemType::ToolItem
                        | UiManagerItemType::Separator
                        | UiManagerItemType::Placeholder
                ),
                Some(
                    UiManagerItemType::Menubar
                    | UiManagerItemType::Menu
                    | UiManagerItemType::Popup
                    | UiManagerItemType::PopupWithAccels
                    | UiManagerItemType::Placeholder,
                ) => matches!(
                    kind,
                    UiManagerItemType::Menu
                        | UiManagerItemType::MenuItem
                        | UiManagerItemType::Separator
                        | UiManagerItemType::Placeholder
                ),
                _ => false,
            }
        };
        if !valid {
            return Err(UiManagerError::InvalidType);
        }
        let key = name.map_or_else(ui_anonymous_key, str::to_owned);
        next.admit(
            UiDefinition {
                merge,
                path: ui_child_path(&parent, &key),
                parent,
                name: name.unwrap_or("separator").to_owned(),
                action: action.map(str::to_owned),
                kind,
                top,
                expand: false,
                always_show_image: None,
                anonymous: name.is_none(),
                original_action: action.map(str::to_owned),
                referenced: true,
            },
            sibling.as_deref(),
            false,
        )?;
        self.0.tree.replace(next);
        self.changed("ui")
    }

    pub fn remove_ui(&self, merge: u32) -> Result<(), UiManagerError> {
        self.0.tree.borrow_mut().remove_merge(merge);
        self.changed("ui")
    }

    fn make_body(
        &self,
        definition: &UiDefinition,
        action: Option<&Action>,
        toolbar_parent: bool,
    ) -> Result<UiBody, UiManagerError> {
        use crate::menu::MenuItem;
        use crate::tool_item::Toolbar;
        let required = || action.ok_or(UiManagerError::InvalidType);
        Ok(match definition.kind {
            UiManagerItemType::Menubar => {
                let bar = crate::menu::MenuBar::new(&self.0.menus);
                bar.shell().enable_ui_separators();
                UiBody::Bar(bar)
            }
            UiManagerItemType::Popup | UiManagerItemType::PopupWithAccels => {
                let menu = crate::menu::Menu::new(&self.0.menus)?;
                menu.shell().enable_ui_separators();
                UiBody::Popup(menu)
            }
            UiManagerItemType::Menu => {
                let menu = crate::menu::Menu::new(&self.0.menus)?;
                menu.shell().enable_ui_separators();
                menu.widget().set_name(Some(&definition.name))?;
                let tearoff = crate::menu::TearoffMenuItem::new()?;
                tearoff.widget().set_no_show_all(true)?;
                menu.shell().append(&tearoff.menu_item())?;
                let filler_label = self
                    .0
                    .environment
                    .translation_context()
                    .translate(
                        Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                        "Empty",
                    )
                    .map_err(|error| {
                        self.0
                            .environment
                            .0
                            .translation_failure
                            .replace(Some(error));
                        ActionError::TranslationUnavailable
                    })?;
                let filler = MenuItem::new_with_label(&filler_label)?;
                filler.widget().set_no_show_all(true)?;
                filler.widget().set_sensitive(false)?;
                menu.shell().append(&filler)?;
                filler.mark_ui_empty_filler();
                let object = required()?.create_menu_item()?;
                let item = Action::menu_item_body(&object).ok_or(UiManagerError::InvalidType)?;
                item.set_submenu(Some(&menu))?;
                UiBody::Menu(item, menu, object)
            }
            UiManagerItemType::MenuItem => {
                let object = required()?.create_menu_item()?;
                let item = Action::menu_item_body(&object).ok_or(UiManagerError::InvalidType)?;
                if let (Some(always_show), Some(image_item)) = (
                    definition.always_show_image,
                    object.downcast_ref::<crate::menu::ImageMenuItem>(),
                ) {
                    image_item.set_always_show_image(always_show)?;
                }
                UiBody::Item(item, object)
            }
            UiManagerItemType::Toolbar => {
                let toolbar = Toolbar::new(&self.0.tools);
                toolbar.enable_ui_separators();
                UiBody::Toolbar(toolbar)
            }
            UiManagerItemType::ToolItem => {
                let object = required()?.create_tool_item()?;
                let tool = Action::tool_item_body(&object).ok_or(UiManagerError::InvalidType)?;
                UiBody::Tool(tool, object)
            }
            UiManagerItemType::Separator => self.make_separator(
                toolbar_parent,
                if toolbar_parent && definition.expand {
                    crate::menu::UiSeparatorMode::Visible
                } else {
                    crate::menu::UiSeparatorMode::Smart
                },
            )?,
            UiManagerItemType::Placeholder => UiBody::Placeholder(
                Box::new(
                    self.make_separator(toolbar_parent, crate::menu::UiSeparatorMode::Hidden)?,
                ),
                Box::new(
                    self.make_separator(toolbar_parent, crate::menu::UiSeparatorMode::Hidden)?,
                ),
            ),
            UiManagerItemType::Accelerator => UiBody::None,
            UiManagerItemType::Auto => return Err(UiManagerError::InvalidType),
        })
    }

    fn make_separator(
        &self,
        toolbar: bool,
        mode: crate::menu::UiSeparatorMode,
    ) -> Result<UiBody, UiManagerError> {
        let body = if toolbar {
            let item = crate::tool_item::SeparatorToolItem::new(&self.0.tools)?;
            item.item().set_ui_separator_mode(mode);
            if mode == crate::menu::UiSeparatorMode::Visible {
                item.item().set_expand(true)?;
                item.set_draw(false)?;
            }
            UiBody::Tool(item.item().clone(), OwnedWidget::new(item))
        } else {
            let separator = crate::menu::SeparatorMenuItem::new()?;
            let item = separator.menu_item();
            item.set_ui_separator_mode(mode);
            UiBody::Item(item, OwnedWidget::new(separator))
        };
        let widget = body.widget_state().expect("owned UI separator");
        widget.set_no_show_all(true)?;
        if mode != crate::menu::UiSeparatorMode::Hidden {
            widget.show()?;
        }
        Ok(body)
    }

    /// Rebinds a cached body of the same node type when the action's proxy type still matches.
    fn reuse_body(
        &self,
        cached: &UiResolved,
        definition: &UiDefinition,
        action: Option<&Action>,
    ) -> Result<Option<UiBody>, UiManagerError> {
        if !cached.definition.kind.same_node_type(definition.kind) {
            return Ok(None);
        }
        let same_action = same_optional_action(cached.action.as_ref(), action);
        if same_action && cached.body.widget_state().is_some() {
            return Ok(Some(cached.body.refreshed_submenu()?));
        }
        if matches!(
            cached.body,
            UiBody::Bar(_) | UiBody::Toolbar(_) | UiBody::Popup(_)
        ) {
            return Ok(Some(cached.body.clone()));
        }
        let (Some(action), Some(object)) = (action, cached.body.object()) else {
            return Ok(None);
        };
        let selected = match definition.kind {
            UiManagerItemType::Menu | UiManagerItemType::MenuItem => action.menu_item_type(),
            UiManagerItemType::ToolItem => action.tool_item_type(),
            _ => return Ok(None),
        };
        if !selected.matches(&object) {
            return Ok(None);
        }
        match &cached.body {
            UiBody::Menu(item, _, _) => {
                item.set_related_action(Some(action.clone()))?;
            }
            UiBody::Item(item, _) => {
                item.set_submenu(None)?;
                item.set_related_action(Some(action.clone()))?;
            }
            UiBody::Tool(_, object) => {
                object
                    .with_activatable(|proxy| proxy.set_related_action(Some(action)))?
                    .ok_or(UiManagerError::InvalidType)?;
            }
            _ => return Ok(None),
        }
        Ok(Some(cached.body.refreshed_submenu()?))
    }

    fn synchronize_menu_tearoff(
        &self,
        body: &UiBody,
        definition: &UiDefinition,
        definitions: &BTreeMap<&str, &UiDefinition>,
    ) -> Result<(), UiManagerError> {
        let UiBody::Menu(_, menu, _) = body else {
            return Ok(());
        };
        let in_popup = ui_enclosing_popup(definition, definitions).is_some();
        let first = menu.shell().items().first().cloned();
        if let Some(item) = first.filter(|item| item.is_tearoff()) {
            item.widget()
                .set_visible(self.get_add_tearoffs() && !in_popup)?;
        }
        Ok(())
    }

    /// Menu items inside a popup without accelerators hide their accelerator caption.
    fn suppress_popup_accelerator(
        &self,
        body: &UiBody,
        definition: &UiDefinition,
        definitions: &BTreeMap<&str, &UiDefinition>,
    ) -> Result<(), UiManagerError> {
        if definition.kind != UiManagerItemType::MenuItem
            || ui_enclosing_popup(definition, definitions) != Some(UiManagerItemType::Popup)
        {
            return Ok(());
        }
        if let UiBody::Item(item, _) = body {
            if let Some(label) = item.accelerator_caption() {
                label.set_accel_closure(None).map_err(|error| {
                    crate::menu::MenuError::AcceleratorLabel(crate::menu::MenuErrorCause::new(
                        error,
                    ))
                })?;
            }
        }
        Ok(())
    }

    /// A failed update keeps the merged UI marked as changed so a later call retries it.
    pub fn ensure_update(&self) -> Result<(), UiManagerError> {
        if !self.0.dirty.get() {
            return Ok(());
        }
        if self.0.updating.replace(true) {
            return Err(UiManagerError::Reentered);
        }
        let _updating = UiUpdating(self);
        self.0.updates.cancel_source();
        self.0.dirty.set(false);
        let result = self.apply_update();
        if result.is_err() {
            self.0.dirty.set(true);
        }
        result
    }

    /// Keeps one accelerator lease per merged action with an accelerator path; subtrees
    /// blocked by a missing action keep their previous leases.
    fn update_leases(
        &self,
        definitions: &[UiDefinition],
        selected: &BTreeMap<String, Option<Action>>,
        blocked: &BTreeSet<String>,
        old: &BTreeMap<String, UiResolved>,
    ) -> Result<(), UiManagerError> {
        let mut leases = BTreeMap::new();
        for definition in definitions {
            let preserved = blocked.contains(&definition.path);
            let action = if definition.referenced && !preserved {
                selected.get(&definition.path).cloned().flatten()
            } else {
                old.get(&definition.path)
                    .and_then(|node| node.action.clone())
            };
            let Some(action) = action else {
                continue;
            };
            let identity = action.0.identity;
            if leases.contains_key(&identity) {
                continue;
            }
            let existing = self.0.leases.borrow().get(&identity).cloned();
            if let (true, Some(lease)) = (preserved, &existing) {
                leases.insert(identity, lease.clone());
                continue;
            }
            if action.get_accel_path().is_none() {
                continue;
            }
            let lease = match existing {
                Some(lease) => lease,
                None => {
                    action.set_accel_group(Some(self.get_accel_group()))?;
                    action.connect_accelerator()?;
                    Rc::new(UiActionLease(action))
                }
            };
            leases.insert(identity, lease);
        }
        let retired = self.0.leases.replace(leases);
        drop(retired);
        Ok(())
    }

    /// A handler of this update removed the node's definition: as GTK's update pass deletes
    /// nodes left without merge ids, the node gets no new widget.
    fn unmerged_during_update(&self, definition: &UiDefinition) -> bool {
        self.0.dirty.get()
            && !self
                .0
                .tree
                .borrow()
                .snapshot(false)
                .iter()
                .any(|live| live.path == definition.path)
    }

    /// Resolves actions, reuses or creates bodies, reattaches them in tree order and
    /// destroys bodies that were not reused. Subtrees whose action is missing stay as they were.
    fn apply_update(&self) -> Result<(), UiManagerError> {
        let effective = self.0.tree.borrow().snapshot(false);
        let old = self.0.resolved.borrow().clone();
        let live: BTreeSet<_> = effective
            .iter()
            .map(|definition| definition.path.clone())
            .collect();
        let mut blocked_roots = Vec::<String>::new();
        let mut selected = BTreeMap::new();
        for definition in &effective {
            if !definition.referenced
                || blocked_roots
                    .iter()
                    .any(|root| ui_in_subtree(&definition.path, root))
            {
                continue;
            }
            let action = self.find_action(definition.action.as_deref());
            if definition.kind.requires_action() && action.is_none() {
                blocked_roots.push(definition.path.clone());
            } else {
                selected.insert(definition.path.clone(), action);
            }
        }
        let mut blocked = BTreeSet::new();
        let definitions: Vec<_> = self
            .0
            .tree
            .borrow()
            .snapshot(true)
            .into_iter()
            .filter(|definition| {
                let preserved = blocked_roots
                    .iter()
                    .any(|root| ui_in_subtree(&definition.path, root));
                if preserved {
                    blocked.insert(definition.path.clone());
                }
                live.contains(&definition.path) || preserved
            })
            .collect();
        let definition_map: BTreeMap<_, _> = definitions
            .iter()
            .map(|definition| (definition.path.as_str(), definition))
            .collect();
        self.update_leases(&definitions, &selected, &blocked, &old)?;
        let mut last_sibling = BTreeMap::new();
        let mut previous_sibling = BTreeMap::new();
        for definition in &definitions {
            previous_sibling.insert(
                definition.path.as_str(),
                last_sibling.insert(definition.parent.as_str(), definition.path.as_str()),
            );
        }
        let mut next = BTreeMap::new();
        for (order, definition) in definitions.iter().enumerate() {
            let retained = old.get(&definition.path);
            let retained_action = retained.and_then(|node| node.action.clone());
            if blocked.contains(&definition.path) {
                let body = retained.map_or(UiBody::None, |node| node.body.clone());
                next.insert(
                    definition.path.clone(),
                    UiResolved {
                        definition: definition.clone(),
                        order,
                        action: retained_action,
                        body,
                    },
                );
                continue;
            }
            if !definition.referenced {
                let body = retained
                    .map(|node| node.body.refreshed_submenu())
                    .transpose()?
                    .unwrap_or(UiBody::None);
                self.synchronize_menu_tearoff(&body, definition, &definition_map)?;
                next.insert(
                    definition.path.clone(),
                    UiResolved {
                        definition: definition.clone(),
                        order,
                        action: retained_action,
                        body,
                    },
                );
                continue;
            }
            let action = selected.get(&definition.path).cloned().flatten();
            let reused = match retained {
                Some(cached) => self.reuse_body(cached, definition, action.as_ref())?,
                None => None,
            };
            let created = reused.is_none();
            let mut body = match reused {
                Some(body) => body,
                None => {
                    let mut host = definition.parent.as_str();
                    while let Some(node) = next
                        .get(host)
                        .filter(|node| node.definition.kind == UiManagerItemType::Placeholder)
                    {
                        host = &node.definition.parent;
                    }
                    let missing_host = host != "/"
                        && next
                            .get(host)
                            .is_none_or(|node| matches!(node.body, UiBody::None));
                    let missing_sibling = definition.parent != "/"
                        && previous_sibling
                            .get(definition.path.as_str())
                            .copied()
                            .flatten()
                            .is_some_and(|path| {
                                next.get(path)
                                    .and_then(|node| node.body.last_widget())
                                    .is_none()
                            });
                    if missing_host || missing_sibling || self.unmerged_during_update(definition) {
                        UiBody::None
                    } else {
                        let toolbar_parent = ui_parent_kind(&definition.parent, &definitions)
                            == Some(UiManagerItemType::Toolbar);
                        self.make_body(definition, action.as_ref(), toolbar_parent)?
                    }
                }
            };
            // A recreated menu item adopts the previous submenu with its current content.
            if let (true, UiBody::Menu(item, menu, _), Some(UiBody::Menu(old_item, _, _))) =
                (created, &mut body, retained.map(|node| &node.body))
            {
                if let Some(previous) = old_item.get_submenu() {
                    old_item.set_submenu(None)?;
                    item.set_submenu(Some(&previous))?;
                    *menu = previous;
                }
            }
            if created
                && definition.parent != "/"
                && definition.kind != UiManagerItemType::Placeholder
            {
                if let Some(widget) = body.widget_state() {
                    widget.set_name(Some(&definition.name))?;
                }
            }
            if created
                || retained.is_none_or(|cached| {
                    !same_optional_action(cached.action.as_ref(), action.as_ref())
                })
            {
                self.suppress_popup_accelerator(&body, definition, &definition_map)?;
            }
            self.synchronize_menu_tearoff(&body, definition, &definition_map)?;
            if definition.parent == "/" && body.widget_state().is_some() {
                if created {
                    self.publish_root(definition, order, retained_action, &body)?;
                }
                let retired = self
                    .0
                    .resolved
                    .borrow_mut()
                    .get_mut(&definition.path)
                    .and_then(|node| std::mem::replace(&mut node.action, action.clone()));
                drop(retired);
            }
            next.insert(
                definition.path.clone(),
                UiResolved {
                    definition: definition.clone(),
                    order,
                    action,
                    body,
                },
            );
        }
        let desired = ui_desired_children(&definitions, &next);
        for path in ui_postorder(&old) {
            let node = &old[&path];
            if next
                .get(&path)
                .is_none_or(|next| !node.body.same_body(&next.body))
            {
                node.body.detach_from_host()?;
            }
        }
        for definition in definitions
            .iter()
            .filter(|definition| !blocked.contains(&definition.path))
        {
            if let (Some(parent), Some(children)) =
                (next.get(&definition.path), desired.get(&definition.path))
            {
                let mut previous = None;
                for child in children {
                    parent.body.attach_after(child, previous)?;
                    previous = Some(child);
                }
            }
        }
        for definition in definitions.iter().rev() {
            if let (false, Some(node)) = (
                blocked.contains(&definition.path),
                next.get(&definition.path),
            ) {
                node.body.synchronize_content()?;
            }
        }
        let retired = self.0.resolved.replace(next);
        self.0.tree.borrow_mut().sweep_dead(&blocked);
        let doomed: Vec<OwnedWidget> = ui_postorder(&retired)
            .iter()
            .flat_map(|path| {
                let original = retired[path].body.widget_state();
                let kept = self
                    .0
                    .resolved
                    .borrow()
                    .get(path)
                    .and_then(|node| node.body.widget_state());
                match (original, kept) {
                    (Some(original), Some(kept)) if original.shares_state_with(&kept) => Vec::new(),
                    _ => retired[path].body.retirement_objects(),
                }
            })
            .collect();
        for object in doomed {
            object.widget_state().destroy();
        }
        Ok(())
    }

    /// Roots are published before descendants; toplevel bars are shown and announced.
    fn publish_root(
        &self,
        definition: &UiDefinition,
        order: usize,
        action: Option<Action>,
        body: &UiBody,
    ) -> Result<(), UiManagerError> {
        let retired = self.0.resolved.borrow_mut().insert(
            definition.path.clone(),
            UiResolved {
                definition: definition.clone(),
                order,
                action,
                body: body.clone(),
            },
        );
        drop(retired);
        let widget = body.widget_state().expect("published UI root");
        widget.set_name(Some(&definition.name))?;
        if matches!(body, UiBody::Bar(_) | UiBody::Toolbar(_)) {
            widget.show()?;
            let object = body.object().expect("published UI root");
            self.0.class.add_widget(self, &object);
            self.0.add_widget.emit(&object);
        }
        Ok(())
    }

    pub fn get_action(&self, path: &str) -> Result<Option<Action>, UiManagerError> {
        self.0.class.get_action(self, path)
    }

    fn resolved_node<T>(
        &self,
        path: &str,
        read: impl FnOnce(&UiResolved) -> Option<T>,
    ) -> Result<Option<T>, UiManagerError> {
        if !self.0.updating.get() {
            self.ensure_update()?;
        }
        let path = ui_path(path)?;
        Ok(self.0.resolved.borrow().get(&path).and_then(read))
    }

    pub fn get_action_default(&self, path: &str) -> Result<Option<Action>, UiManagerError> {
        self.resolved_node(path, |node| node.action.clone())
    }

    pub fn get_widget(&self, path: &str) -> Result<Option<OwnedWidget>, UiManagerError> {
        self.0.class.get_widget(self, path)
    }

    pub fn get_widget_default(&self, path: &str) -> Result<Option<OwnedWidget>, UiManagerError> {
        self.resolved_node(path, |node| node.body.object())
    }

    pub fn get_toplevels(
        &self,
        kinds: &[UiManagerItemType],
    ) -> Result<Vec<OwnedWidget>, UiManagerError> {
        if kinds.iter().any(|kind| {
            !matches!(
                kind,
                UiManagerItemType::Menubar | UiManagerItemType::Toolbar | UiManagerItemType::Popup
            )
        }) {
            return Err(UiManagerError::InvalidType);
        }
        let resolved = self.0.resolved.borrow();
        Ok(self
            .0
            .tree
            .borrow()
            .snapshot(true)
            .iter()
            .rev()
            .filter(|node| {
                node.parent == "/"
                    && (kinds.contains(&node.kind)
                        || (node.kind == UiManagerItemType::PopupWithAccels
                            && kinds.contains(&UiManagerItemType::Popup)))
            })
            .filter_map(|node| resolved.get(&node.path).and_then(|node| node.body.object()))
            .collect())
    }

    pub fn get_add_tearoffs(&self) -> bool {
        self.0.add_tearoffs.get()
    }

    pub fn set_add_tearoffs(&self, value: bool) -> Result<(), UiManagerError> {
        if self.0.add_tearoffs.replace(value) == value {
            return Ok(());
        }
        self.changed("add-tearoffs")
    }

    /// Serializes the merged tree; an update failure is kept for take_error.
    pub fn get_ui(&self) -> String {
        if !self.0.updating.get() {
            if let Err(error) = self.ensure_update() {
                self.0.error.replace(Some(error));
            }
        }
        // GTK's print_node: one element per line, two spaces per level, containers on their own
        // lines, self-closing leaves; values unescaped, popup accelerators flag not printed.
        fn emit(parent: &str, nodes: &[UiDefinition], depth: usize, output: &mut String) {
            for node in nodes.iter().filter(|node| node.parent == parent) {
                let (tag, container) = match node.kind {
                    UiManagerItemType::Menubar => ("menubar", true),
                    UiManagerItemType::Menu => ("menu", true),
                    UiManagerItemType::Toolbar => ("toolbar", true),
                    UiManagerItemType::Placeholder => ("placeholder", true),
                    UiManagerItemType::Popup | UiManagerItemType::PopupWithAccels => {
                        ("popup", true)
                    }
                    UiManagerItemType::MenuItem => ("menuitem", false),
                    UiManagerItemType::ToolItem => ("toolitem", false),
                    UiManagerItemType::Separator => ("separator", false),
                    UiManagerItemType::Accelerator => ("accelerator", false),
                    UiManagerItemType::Auto => continue,
                };
                let indent = " ".repeat(depth * UI_PRINT_INDENT);
                output.push_str(&format!("{indent}<{tag}"));
                if !node.anonymous {
                    output.push_str(&format!(" name=\"{}\"", node.name));
                }
                if let Some(action) = &node.original_action {
                    output.push_str(&format!(" action=\"{action}\""));
                }
                if !container {
                    output.push_str("/>\n");
                    continue;
                }
                output.push_str(">\n");
                emit(&node.path, nodes, depth + 1, output);
                output.push_str(&format!("{indent}</{tag}>\n"));
            }
        }
        let mut output = format!("{UI_MANAGER_ROOT_OPEN}\n");
        emit("/", &self.0.tree.borrow().snapshot(true), 1, &mut output);
        output.push_str(UI_MANAGER_ROOT_CLOSE);
        output.push('\n');
        output
    }

    pub fn take_error(&self) -> Option<UiManagerError> {
        self.0.error.borrow_mut().take()
    }

    pub fn connect_actions_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.actions_changed.connect(callback)
    }

    pub fn connect_add_widget(&self, callback: impl Fn(&OwnedWidget) + 'static) -> HandlerId {
        self.0.add_widget.connect(callback)
    }

    pub fn connect_connect_proxy(&self, callback: impl Fn(&UiManagerProxy) + 'static) -> HandlerId {
        self.0.connect_proxy.connect(callback)
    }

    pub fn connect_disconnect_proxy(
        &self,
        callback: impl Fn(&UiManagerProxy) + 'static,
    ) -> HandlerId {
        self.0.disconnect_proxy.connect(callback)
    }

    pub fn connect_pre_activate(&self, callback: impl Fn(&Action) + 'static) -> HandlerId {
        self.0.pre_activate.connect(callback)
    }

    pub fn connect_post_activate(&self, callback: impl Fn(&Action) + 'static) -> HandlerId {
        self.0.post_activate.connect(callback)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&&'static str) + 'static,
    ) -> HandlerId {
        self.0.properties.connect(callback)
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.actions_changed.disconnect(id)
            || self.0.add_widget.disconnect(id)
            || self.0.connect_proxy.disconnect(id)
            || self.0.disconnect_proxy.disconnect(id)
            || self.0.pre_activate.disconnect(id)
            || self.0.post_activate.disconnect(id)
            || self.0.properties.disconnect(id)
    }
}

/// Normalizes a public path: /ui prefixes drop, trailing slashes trim, empty or dot parts
/// and NUL (reserved for anonymous separators) are rejected.
fn ui_path(path: &str) -> Result<String, UiManagerError> {
    if !path.starts_with('/') || path.contains('\0') {
        return Err(UiManagerError::InvalidPath);
    }
    let path = match path.strip_prefix("/ui/") {
        Some(tail) => format!("/{tail}"),
        None if path == "/ui" => "/".into(),
        None => path.to_owned(),
    };
    let path = path.trim_end_matches('/');
    if path.is_empty() {
        return Ok("/".into());
    }
    if path
        .split('/')
        .skip(1)
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(UiManagerError::InvalidPath);
    }
    Ok(path.to_owned())
}

fn ui_child_path(parent: &str, name: &str) -> String {
    format!("{}/{name}", parent.trim_end_matches('/'))
}

// Anonymous separators cannot merge or collide with supplied names.
// Their private path contains NUL, which public path lookup rejects.
fn ui_anonymous_key() -> String {
    format!(
        "\0separator{}",
        u64::from_le_bytes(OwnerId::new().opaque_bytes())
    )
}

/// The kind of the nearest non-placeholder ancestor at or above parent.
fn ui_parent_kind(parent: &str, definitions: &[UiDefinition]) -> Option<UiManagerItemType> {
    let mut path = parent;
    loop {
        let node = definitions.iter().find(|node| node.path == path)?;
        if node.kind != UiManagerItemType::Placeholder {
            return Some(node.kind);
        }
        path = &node.parent;
    }
}

impl UiManager {
    pub fn register_ui_resource(&self, name: &str, xml: &str) {
        self.0
            .resources
            .borrow_mut()
            .insert(name.to_owned(), xml.to_owned());
    }

    pub fn add_ui_from_resource(&self, name: &str) -> Result<u32, UiManagerError> {
        let xml = self
            .0
            .resources
            .borrow()
            .get(name)
            .cloned()
            .ok_or(UiManagerError::MissingResource)?;
        self.add_ui_description(&xml, UiRootPolicy::Required)
    }

    pub fn add_ui_from_file(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<u32, UiManagerError> {
        let xml = std::fs::read_to_string(path).map_err(UiManagerError::Io)?;
        self.add_ui_description(&xml, UiRootPolicy::Required)
    }

    pub fn add_ui_from_string(&self, xml: &str) -> Result<u32, UiManagerError> {
        self.add_ui_description(xml, UiRootPolicy::Optional)
    }

    /// As GTK, the merge id is taken before parsing. A markup or merge failure runs the
    /// parser error callback, removing that merge id (queued update, ui notify), then returns.
    fn add_ui_description(
        &self,
        xml: &str,
        root_policy: UiRootPolicy,
    ) -> Result<u32, UiManagerError> {
        let merge = self.new_merge_id();
        let merged = parse_ui_description(xml, root_policy).and_then(|definitions| {
            let mut next = self.0.tree.borrow().clone();
            for mut node in definitions {
                node.merge = merge;
                next.admit(node, None, true)?;
            }
            self.0.tree.replace(next);
            Ok(())
        });
        if let Err(error) = merged {
            let _ = self.remove_ui(merge);
            return Err(error);
        }
        self.changed("ui")?;
        Ok(merge)
    }
}

#[derive(Clone, Copy)]
enum UiRootPolicy {
    Required,
    Optional,
}

#[derive(Clone, Copy)]
enum UiParseDomain {
    Root,
    Menu,
    Toolbar,
    ToolItem,
    Leaf,
}

struct UiParseFrame {
    path: String,
    domain: UiParseDomain,
}

fn ui_markup_error(error: crate::xml::XmlError) -> UiManagerError {
    match error {
        crate::xml::XmlError::Xml { offset, reason } => UiManagerError::Markup {
            offset: Some(offset),
            reason,
        },
        crate::xml::XmlError::Limit(reason) => UiManagerError::Markup {
            offset: None,
            reason,
        },
    }
}

fn ui_xml_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\r')
}

/// Parses UI markup within the XML module's input limits; an optional root is inserted.
fn parse_ui_description(
    xml: &str,
    root_policy: UiRootPolicy,
) -> Result<Vec<UiDefinition>, UiManagerError> {
    use crate::xml::{MarkupEvent, MarkupParser};
    let needs_root = matches!(root_policy, UiRootPolicy::Optional)
        && !xml
            .trim_start_matches(ui_xml_space)
            .starts_with(UI_MANAGER_ROOT_OPEN);
    let wrapped;
    let document = if needs_root {
        wrapped = format!("{UI_MANAGER_ROOT_OPEN}{xml}{UI_MANAGER_ROOT_CLOSE}");
        wrapped.as_str()
    } else {
        xml
    };
    let mut parser = MarkupParser::new(
        document,
        crate::xml::MAX_XML_BYTES + UI_MANAGER_ROOT_OPEN.len() + UI_MANAGER_ROOT_CLOSE.len(),
        crate::xml::MAX_XML_NODES,
        crate::xml::MAX_XML_DEPTH,
    )
    .map_err(ui_markup_error)?;
    let mut frames: Vec<UiParseFrame> = Vec::new();
    let mut nodes: Vec<UiDefinition> = Vec::new();
    let mut root_seen = false;
    while let Some(event) = parser.next_event().map_err(ui_markup_error)? {
        let (name, mut attributes) = match event {
            MarkupEvent::Text(text) => {
                if !text.chars().all(ui_xml_space) {
                    return Err(UiManagerError::InvalidXml);
                }
                continue;
            }
            MarkupEvent::End(_) => {
                frames.pop().ok_or(UiManagerError::InvalidXml)?;
                continue;
            }
            MarkupEvent::Start { name, attributes } => (name, attributes),
        };
        let Some(parent) = frames.last() else {
            if root_seen || name != "ui" {
                return Err(UiManagerError::InvalidXml);
            }
            root_seen = true;
            frames.push(UiParseFrame {
                path: "/".to_owned(),
                domain: UiParseDomain::Root,
            });
            continue;
        };
        let attribute_is = |attributes: &BTreeMap<String, String>, key: &str, value: &str| {
            attributes.get(key).is_some_and(|found| found == value)
        };
        let kind = match name.as_str() {
            "menubar" => UiManagerItemType::Menubar,
            "menu" => UiManagerItemType::Menu,
            "toolbar" => UiManagerItemType::Toolbar,
            "placeholder" => UiManagerItemType::Placeholder,
            "popup" if attribute_is(&attributes, "accelerators", "true") => {
                UiManagerItemType::PopupWithAccels
            }
            "popup" => UiManagerItemType::Popup,
            "menuitem" => UiManagerItemType::MenuItem,
            "toolitem" => UiManagerItemType::ToolItem,
            "separator" => UiManagerItemType::Separator,
            "accelerator" => UiManagerItemType::Accelerator,
            _ => return Err(UiManagerError::InvalidXml),
        };
        let domain = match (parent.domain, kind) {
            (
                UiParseDomain::Root,
                UiManagerItemType::Menubar
                | UiManagerItemType::Popup
                | UiManagerItemType::PopupWithAccels,
            ) => UiParseDomain::Menu,
            (UiParseDomain::Root, UiManagerItemType::Toolbar) => UiParseDomain::Toolbar,
            (UiParseDomain::Root, UiManagerItemType::Accelerator) => UiParseDomain::Leaf,
            (UiParseDomain::Menu, UiManagerItemType::Menu)
            | (UiParseDomain::ToolItem, UiManagerItemType::Menu) => UiParseDomain::Menu,
            (UiParseDomain::Menu, UiManagerItemType::MenuItem | UiManagerItemType::Separator) => {
                UiParseDomain::Leaf
            }
            (UiParseDomain::Toolbar, UiManagerItemType::ToolItem) => UiParseDomain::ToolItem,
            (UiParseDomain::Toolbar, UiManagerItemType::Separator) => UiParseDomain::Leaf,
            (UiParseDomain::Menu | UiParseDomain::Toolbar, UiManagerItemType::Placeholder) => {
                parent.domain
            }
            _ => return Err(UiManagerError::InvalidType),
        };
        let action = attributes.remove("action");
        let node_name = attributes
            .remove("name")
            .or_else(|| action.clone())
            .unwrap_or(name);
        if node_name.is_empty() || node_name.contains('/') {
            return Err(UiManagerError::InvalidPath);
        }
        let anonymous = kind == UiManagerItemType::Separator && node_name == "separator";
        let key = if anonymous {
            ui_anonymous_key()
        } else {
            node_name.clone()
        };
        let path = ui_child_path(&parent.path, &key);
        let top = !matches!(parent.domain, UiParseDomain::Root)
            && attribute_is(&attributes, "position", "top");
        let expand =
            kind == UiManagerItemType::Separator && attribute_is(&attributes, "expand", "true");
        let always_show_image = (kind == UiManagerItemType::MenuItem)
            .then(|| {
                attributes
                    .get("always-show-image")
                    .map(|value| value == "true")
            })
            .flatten();
        let original_action = (kind != UiManagerItemType::Placeholder)
            .then(|| action.clone())
            .flatten();
        nodes.push(UiDefinition {
            merge: 0,
            path: path.clone(),
            parent: parent.path.clone(),
            name: node_name,
            action,
            kind,
            top,
            expand,
            always_show_image,
            anonymous,
            original_action,
            referenced: true,
        });
        frames.push(UiParseFrame { path, domain });
    }
    if !root_seen || !frames.is_empty() {
        return Err(UiManagerError::InvalidXml);
    }
    Ok(nodes)
}

pub type WidgetActionTarget = Rc<dyn Any>;
pub type WidgetActionCallback = dyn Fn(Option<&dyn Any>) -> Result<(), ActionError>;

#[derive(Clone, Debug, PartialEq)]
pub struct DetailedActionName {
    pub name: String,
    pub target: Option<Rc<crate::variant::VariantValue>>,
}

pub fn action_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
}

const ACTION_TARGET_SEPARATOR: char = '|';

impl DetailedActionName {
    pub fn with_target(
        name: &str,
        target: Option<&crate::variant::VariantValue>,
    ) -> Result<Self, DetailedActionNameError> {
        let mut parsed = parse_detailed_action_name(name)?;
        if parsed.target.is_some() {
            return Err(DetailedActionNameError::InvalidFormat {
                offset: parsed.name.len(),
            });
        }
        if let Some(target) = target {
            target
                .checked_type()
                .map_err(DetailedActionNameError::Target)?;
            parsed.target = Some(Rc::new(target.clone()));
        }
        Ok(parsed)
    }

    /// Formats name::target for valid string targets and name(target) otherwise.
    pub fn to_text(&self) -> Result<String, DetailedActionNameError> {
        if !action_name_is_valid(&self.name) {
            return Err(DetailedActionNameError::InvalidFormat {
                offset: self
                    .name
                    .bytes()
                    .position(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'.' | b'-'))
                    .unwrap_or(0),
            });
        }
        let Some(target) = &self.target else {
            return Ok(self.name.clone());
        };
        target
            .checked_type()
            .map_err(DetailedActionNameError::Target)?;
        Ok(match target.as_ref() {
            crate::variant::VariantValue::String(text) if action_name_is_valid(text) => {
                format!("{}::{text}", self.name)
            }
            value => {
                let text = value
                    .to_canonical_text()
                    .map_err(DetailedActionNameError::Target)?;
                format!("{}({text})", self.name)
            }
        })
    }

    pub(crate) fn normalized_key(&self) -> Result<String, DetailedActionNameError> {
        if let Some(offset) = self.name.find(ACTION_TARGET_SEPARATOR) {
            return Err(DetailedActionNameError::InvalidFormat { offset });
        }
        let value = self
            .target
            .as_ref()
            .map(|value| {
                value
                    .to_canonical_text()
                    .map_err(DetailedActionNameError::Target)
            })
            .transpose()?
            .unwrap_or_default();
        Ok(format!("{value}{ACTION_TARGET_SEPARATOR}{}", self.name))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DetailedActionNameError {
    InvalidFormat { offset: usize },
    Target(crate::variant::VariantTextError),
    Widget(WidgetError),
}

impl fmt::Display for DetailedActionNameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "detailed action name: {self:?}")
    }
}

impl std::error::Error for DetailedActionNameError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Target(error) => Some(error),
            Self::Widget(error) => Some(error),
            Self::InvalidFormat { .. } => None,
        }
    }
}

// GIO's parser accepts names beyond the strict grammar and treats text after a double
// colon as a literal. The whole target is parsed before the two Actionable setters run.
pub fn parse_detailed_action_name(
    text: &str,
) -> Result<DetailedActionName, DetailedActionNameError> {
    if text.is_empty() || text.starts_with(' ') {
        return Err(DetailedActionNameError::InvalidFormat { offset: 0 });
    }
    let split = text
        .bytes()
        .position(|byte| b": ()".contains(&byte))
        .unwrap_or(text.len());
    let suffix = &text[split..];
    let target = if suffix.is_empty() {
        None
    } else if let Some(target) = suffix.strip_prefix("::") {
        Some(Rc::new(crate::variant::VariantValue::String(
            target.to_owned(),
        )))
    } else if let Some(target) = suffix
        .strip_prefix('(')
        .and_then(|text| text.strip_suffix(')'))
    {
        Some(Rc::new(
            crate::variant::VariantValue::parse(target).map_err(|mut error| {
                error.offset += split + 1;
                DetailedActionNameError::Target(error)
            })?,
        ))
    } else {
        return Err(DetailedActionNameError::InvalidFormat { offset: split });
    };
    Ok(DetailedActionName {
        name: text[..split].to_owned(),
        target,
    })
}

/// A definite variant parameter signature, kept Copy with the existing action
/// query records. Validation traverses an owned target without user equality code.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct VariantActionType {
    bytes: [u8; crate::variant::MAX_VARIANT_TYPE_BYTES],
    length: u8,
}

impl VariantActionType {
    pub fn parse(signature: &str) -> Result<Self, crate::variant::VariantTextError> {
        crate::variant::VariantType::parse(signature)?;
        let mut bytes = [0; crate::variant::MAX_VARIANT_TYPE_BYTES];
        bytes[..signature.len()].copy_from_slice(signature.as_bytes());
        Ok(Self {
            bytes,
            length: signature.len() as u8,
        })
    }

    pub fn signature(&self) -> &str {
        std::str::from_utf8(&self.bytes[..usize::from(self.length)]).unwrap_or("")
    }

    fn accepts(self, value: &crate::variant::VariantValue) -> bool {
        value.checked_type().is_ok_and(|kind| {
            kind.signature().as_bytes() == &self.bytes[..usize::from(self.length)]
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetActionParameter {
    Any,
    None,
    Typed(std::any::TypeId),
    Variant(VariantActionType),
}

impl WidgetActionParameter {
    pub fn of<T: 'static>() -> Self {
        Self::Typed(std::any::TypeId::of::<T>())
    }

    pub(crate) fn accepts(self, target: Option<&dyn Any>) -> bool {
        match self {
            Self::Any => true,
            Self::None => target.is_none(),
            Self::Typed(type_) => target.is_some_and(|target| target.type_id() == type_),
            Self::Variant(kind) => target
                .and_then(|target| target.downcast_ref::<crate::variant::VariantValue>())
                .is_some_and(|target| kind.accepts(target)),
        }
    }
}

struct WidgetActionStateInner {
    value: Rc<dyn Any>,
    equal: Rc<dyn Fn(&dyn Any, &dyn Any) -> bool>,
    type_: std::any::TypeId,
}

#[derive(Clone)]
pub struct WidgetActionState(Rc<WidgetActionStateInner>);

impl WidgetActionState {
    pub fn new<T: PartialEq + 'static>(value: T) -> Self {
        Self(Rc::new(WidgetActionStateInner {
            value: Rc::new(value),
            equal: Rc::new(|a, b| {
                a.downcast_ref::<T>()
                    .zip(b.downcast_ref::<T>())
                    .is_some_and(|(a, b)| a == b)
            }),
            type_: std::any::TypeId::of::<T>(),
        }))
    }

    pub fn value(&self) -> &dyn Any {
        self.0.value.as_ref()
    }

    /// Variant states compare by equivalence; incomparable variants are an invalid target.
    pub fn matches(&self, target: &dyn Any) -> Result<bool, ActionError> {
        if self.0.type_ != target.type_id() {
            return Ok(false);
        }
        if let (Some(current), Some(target)) = (
            self.value().downcast_ref::<crate::variant::VariantValue>(),
            target.downcast_ref::<crate::variant::VariantValue>(),
        ) {
            return Ok(current.equivalent(target));
        }
        Ok((self.0.equal)(self.value(), target))
    }
}

#[derive(Clone)]
pub struct WidgetActionInfo {
    pub enabled: bool,
    pub parameter: WidgetActionParameter,
    pub state: Option<WidgetActionState>,
}

struct WidgetActionRecord {
    enabled: Cell<bool>,
    parameter: WidgetActionParameter,
    state: RefCell<Option<WidgetActionState>>,
    callback: Rc<WidgetActionCallback>,
}

struct WidgetActionGroupInner {
    actions: RefCell<BTreeMap<String, Rc<WidgetActionRecord>>>,
    changed: Signal<String>,
    updates: Signal<WidgetActionUpdate>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetActionUpdateKind {
    Added,
    Removed,
    Enabled,
    State,
}

#[derive(Clone)]
pub struct WidgetActionUpdate {
    pub name: String,
    pub kind: WidgetActionUpdateKind,
}

// Targets own arbitrary Rust values (replacing GVariant). Actions validate type via
// downcast_ref; callbacks run without a registry borrow on their original record.
#[derive(Clone)]
pub struct WidgetActionGroup(Rc<WidgetActionGroupInner>);

#[derive(Clone)]
pub struct WeakWidgetActionGroup(Weak<WidgetActionGroupInner>);

impl WeakWidgetActionGroup {
    pub fn upgrade(&self) -> Option<WidgetActionGroup> {
        self.0.upgrade().map(WidgetActionGroup)
    }
}

impl Default for WidgetActionGroup {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetActionGroup {
    pub fn new() -> Self {
        Self(Rc::new(WidgetActionGroupInner {
            actions: RefCell::new(BTreeMap::new()),
            changed: Signal::new(),
            updates: Signal::new(),
        }))
    }

    pub fn same_group(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn downgrade(&self) -> WeakWidgetActionGroup {
        WeakWidgetActionGroup(Rc::downgrade(&self.0))
    }

    pub fn action_info(&self, name: &str) -> Option<WidgetActionInfo> {
        self.0
            .actions
            .borrow()
            .get(name)
            .map(|record| WidgetActionInfo {
                enabled: record.enabled.get(),
                parameter: record.parameter,
                state: record.state.borrow().clone(),
            })
    }

    fn record(&self, name: &str) -> Result<Rc<WidgetActionRecord>, ActionError> {
        self.0
            .actions
            .borrow()
            .get(name)
            .cloned()
            .ok_or(ActionError::InvalidName)
    }

    pub fn add_action(
        &self,
        name: &str,
        enabled: bool,
        callback: Rc<WidgetActionCallback>,
    ) -> Result<(), ActionError> {
        self.add_action_with_state(name, enabled, WidgetActionParameter::Any, None, callback)
    }

    /// Replacing an existing name reports its removal before the addition.
    pub fn add_action_with_state(
        &self,
        name: &str,
        enabled: bool,
        parameter: WidgetActionParameter,
        state: Option<WidgetActionState>,
        callback: Rc<WidgetActionCallback>,
    ) -> Result<(), ActionError> {
        if !action_name_is_valid(name) {
            return Err(ActionError::InvalidName);
        }
        let retired = self.0.actions.borrow_mut().remove(name);
        if retired.is_some() {
            drop(retired);
            self.emit_update(name, WidgetActionUpdateKind::Removed);
        }
        let record = Rc::new(WidgetActionRecord {
            enabled: Cell::new(enabled),
            parameter,
            state: RefCell::new(state),
            callback,
        });
        self.0.actions.borrow_mut().insert(name.to_owned(), record);
        self.emit_update(name, WidgetActionUpdateKind::Added);
        Ok(())
    }

    /// The new state must keep the action's state type; an equal state is not reported.
    pub fn set_state(&self, name: &str, state: WidgetActionState) -> Result<(), ActionError> {
        let record = self.record(name)?;
        let previous = record
            .state
            .borrow()
            .clone()
            .ok_or(ActionError::InvalidTarget)?;
        if previous.0.type_ != state.0.type_ {
            return Err(ActionError::InvalidTarget);
        }
        if let (Some(before), Some(after)) = (
            previous
                .value()
                .downcast_ref::<crate::variant::VariantValue>(),
            state.value().downcast_ref::<crate::variant::VariantValue>(),
        ) {
            let before = before
                .checked_type()
                .map_err(|_| ActionError::InvalidTarget)?;
            let after = after
                .checked_type()
                .map_err(|_| ActionError::InvalidTarget)?;
            if before != after {
                return Err(ActionError::InvalidTarget);
            }
        }
        if !previous.matches(state.value())? {
            let retired = record.state.replace(Some(state));
            drop(retired);
            self.emit_update(name, WidgetActionUpdateKind::State);
        }
        Ok(())
    }

    /// Action names in sorted order, as g_action_group_list_actions reports them.
    pub fn list_actions(&self) -> Vec<String> {
        self.0.actions.borrow().keys().cloned().collect()
    }

    pub fn remove_action(&self, name: &str) -> bool {
        let retired = self.0.actions.borrow_mut().remove(name);
        let removed = retired.is_some();
        drop(retired);
        if removed {
            self.emit_update(name, WidgetActionUpdateKind::Removed);
        }
        removed
    }

    pub fn enabled(&self, name: &str) -> bool {
        self.0
            .actions
            .borrow()
            .get(name)
            .is_some_and(|record| record.enabled.get())
    }

    pub fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), ActionError> {
        if self.record(name)?.enabled.replace(enabled) != enabled {
            self.emit_update(name, WidgetActionUpdateKind::Enabled);
        }
        Ok(())
    }

    /// Returns false for an absent or disabled action; a rejected target is an error.
    pub fn activate(&self, name: &str, target: Option<&dyn Any>) -> Result<bool, ActionError> {
        let Some(record) = self.0.actions.borrow().get(name).cloned() else {
            return Ok(false);
        };
        if !record.enabled.get() {
            return Ok(false);
        }
        if !record.parameter.accepts(target) {
            return Err(ActionError::InvalidTarget);
        }
        (record.callback)(target)?;
        Ok(true)
    }

    fn emit_update(&self, name: &str, kind: WidgetActionUpdateKind) {
        let event = WidgetActionUpdate {
            name: name.to_owned(),
            kind,
        };
        self.0.updates.emit(&event);
        self.0.changed.emit(&event.name);
    }

    pub fn connect_updates(&self, callback: impl Fn(&WidgetActionUpdate) + 'static) -> HandlerId {
        self.0.updates.connect(callback)
    }

    pub fn disconnect_updates(&self, handler: HandlerId) -> bool {
        self.0.updates.disconnect(handler)
    }

    pub fn connect_changed(&self, callback: impl Fn(&String) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }
}

const ACTIONABLE_PROPERTY_DETAILS: [&str; 2] = ["action-name", "action-target"];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionableProperty {
    ActionName,
    ActionTarget,
}

impl ActionableProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::ActionName => "action-name",
            Self::ActionTarget => "action-target",
        }
    }
}

#[derive(Clone)]
pub enum ActionablePropertyValue {
    Name(Option<String>),
    Target(Option<WidgetActionTarget>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ActionablePropertyError {
    WrongValue,
    Widget(WidgetError),
}

impl fmt::Display for ActionablePropertyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "actionable property: {self:?}")
    }
}

impl std::error::Error for ActionablePropertyError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::WrongValue => None,
        }
    }
}

pub trait Actionable: crate::widget_object::WidgetObject {
    fn get_action_name(&self) -> Option<String> {
        self.widget_state().get_action_name()
    }

    fn get_action_target_value(&self) -> Option<WidgetActionTarget> {
        self.widget_state().get_action_target_value()
    }

    fn set_action_name(&self, name: Option<&str>) -> Result<(), crate::widget::WidgetError> {
        self.widget_state().set_action_name(name)
    }

    fn set_action_target_value(
        &self,
        value: Option<WidgetActionTarget>,
    ) -> Result<(), crate::widget::WidgetError> {
        self.widget_state().set_action_target_value(value)
    }

    fn action_property(&self, property: ActionableProperty) -> ActionablePropertyValue {
        match property {
            ActionableProperty::ActionName => ActionablePropertyValue::Name(self.get_action_name()),
            ActionableProperty::ActionTarget => {
                ActionablePropertyValue::Target(self.get_action_target_value())
            }
        }
    }

    // The write freezes the owning Widget queue and notifies the interface property detail
    // even for an equal assignment; callbacks read current owning state.
    fn set_action_property(
        &self,
        property: ActionableProperty,
        value: ActionablePropertyValue,
    ) -> Result<(), ActionablePropertyError> {
        let widget = self.widget_state();
        let _freeze = widget.freeze_property_notify();
        let result = match (property, value) {
            (ActionableProperty::ActionName, ActionablePropertyValue::Name(value)) => {
                self.set_action_name(value.as_deref())
            }
            (ActionableProperty::ActionTarget, ActionablePropertyValue::Target(value)) => {
                self.set_action_target_value(value)
            }
            _ => return Err(ActionablePropertyError::WrongValue),
        };
        result.map_err(ActionablePropertyError::Widget)?;
        widget.notify_property(property.name());
        Ok(())
    }

    fn connect_action_property_notify(
        &self,
        callback: impl Fn(ActionableProperty) + 'static,
    ) -> HandlerId
    where
        Self: Sized,
    {
        self.widget_state()
            .connect_notify_details(&ACTIONABLE_PROPERTY_DETAILS, move |event| {
                match event.name {
                    "action-name" => callback(ActionableProperty::ActionName),
                    "action-target" => callback(ActionableProperty::ActionTarget),
                    _ => {}
                }
            })
    }

    fn disconnect_action_property_notify(&self, handler: HandlerId) -> bool {
        self.widget_state().disconnect_notify(handler)
    }

    /// Parses the whole text first, then sets the name and the target.
    fn set_detailed_action_name(&self, text: Option<&str>) -> Result<(), DetailedActionNameError> {
        let parsed = text.map(parse_detailed_action_name).transpose()?;
        self.set_action_name(parsed.as_ref().map(|parsed| parsed.name.as_str()))
            .map_err(DetailedActionNameError::Widget)?;
        let target = parsed
            .and_then(|parsed| parsed.target)
            .map(|target| target as WidgetActionTarget);
        self.set_action_target_value(target)
            .map_err(DetailedActionNameError::Widget)
    }
}

impl Actionable for Button {}

impl Actionable for CheckButton {}

impl Actionable for crate::menu_button::MenuButton {}

impl Actionable for crate::link_button::LinkButton {}

impl Actionable for crate::widget::ToggleButton {}

impl Actionable for crate::radio_button::RadioButton {}

impl Actionable for crate::model_button::ModelButton {}

impl Actionable for crate::switch::Switch {}

impl Actionable for crate::menu::CheckMenuItem {}

impl Actionable for crate::menu::RadioMenuItem {}

impl Actionable for crate::menu::ImageMenuItem {}

impl Actionable for crate::color_chooser::ColorButton {}

impl Actionable for crate::font_chooser::FontButton {}

impl Actionable for crate::lock_button::LockButton {}

impl Actionable for crate::scale_button::ScaleButton {}

impl Actionable for crate::scale_button::VolumeButton {}

impl Actionable for crate::list_box::ListBoxRow {}

// GtkToolButton forwards its Actionable accessors to the internal button, which routes clicks.
macro_rules! tool_button_actionable {
    ($($name:ty),*) => {
        $(impl Actionable for $name {
            fn get_action_name(&self) -> Option<String> {
                self.item().control_button()?.widget().get_action_name()
            }

            fn get_action_target_value(&self) -> Option<WidgetActionTarget> {
                self.item().control_button()?.widget().get_action_target_value()
            }

            fn set_action_name(&self, name: Option<&str>) -> Result<(), WidgetError> {
                self.item()
                    .control_button()
                    .ok_or(WidgetError::HierarchyUnavailable)?
                    .widget()
                    .set_action_name(name)
            }

            fn set_action_target_value(
                &self,
                value: Option<WidgetActionTarget>,
            ) -> Result<(), WidgetError> {
                self.item()
                    .control_button()
                    .ok_or(WidgetError::HierarchyUnavailable)?
                    .widget()
                    .set_action_target_value(value)
            }
        })*
    };
}

tool_button_actionable!(
    crate::tool_item::ToolButton,
    crate::tool_item::ToggleToolButton,
    crate::tool_item::RadioToolButton,
    crate::tool_item::MenuToolButton
);

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WidgetActionRole {
    #[default]
    Normal,
    Check,
    Radio,
}

#[derive(Debug)]
pub enum WidgetActionSyncError {
    Action(ActionError),
    Widget(WidgetError),
    Source(Option<Box<dyn std::error::Error>>),
    Stale,
}

impl fmt::Display for WidgetActionSyncError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "action synchronization: {self:?}")
    }
}

impl std::error::Error for WidgetActionSyncError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Action(error) => Some(error),
            Self::Widget(error) => Some(error),
            Self::Source(error) => error.as_deref(),
            Self::Stale => None,
        }
    }
}

type ActionActiveRead = dyn Fn() -> Result<bool, WidgetActionSyncError>;
type ActionActiveWrite = dyn Fn(bool) -> Result<(), WidgetActionSyncError>;
type ActionRoleWrite = dyn Fn(WidgetActionRole) -> Result<(), WidgetActionSyncError>;

/// Weak projections onto the body's active/role properties; hooks run outside storage
/// borrows. Absent projection means the body lacks the property.
#[derive(Default)]
pub struct WidgetActionPresentation {
    read: Option<Rc<ActionActiveRead>>,
    active: Option<Rc<ActionActiveWrite>>,
    role: Option<Rc<ActionRoleWrite>>,
}

impl WidgetActionPresentation {
    pub fn toggle(
        read: impl Fn() -> Result<bool, WidgetActionSyncError> + 'static,
        write: impl Fn(bool) -> Result<(), WidgetActionSyncError> + 'static,
    ) -> Self {
        Self {
            read: Some(Rc::new(read)),
            active: Some(Rc::new(write)),
            role: None,
        }
    }

    pub fn with_role(
        mut self,
        write: impl Fn(WidgetActionRole) -> Result<(), WidgetActionSyncError> + 'static,
    ) -> Self {
        self.role = Some(Rc::new(write));
        self
    }

    fn read(&self) -> Result<Option<bool>, WidgetActionSyncError> {
        self.read.as_ref().map(|read| read()).transpose()
    }

    /// Does nothing when the body has no active projection.
    fn write_active(&self, active: bool) -> Result<(), WidgetActionSyncError> {
        match &self.active {
            Some(write) => write(active),
            None => Ok(()),
        }
    }
}

/// Helper state: whether the bound action accepts the target, its enabled state, the
/// rendered active state and the presentation role.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct WidgetActionBindingSnapshot {
    pub can_activate: bool,
    pub enabled: bool,
    pub active: bool,
    pub role: WidgetActionRole,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetActionSyncKind {
    Name,
    Target,
    Context,
    Presentation,
    Group(WidgetActionUpdateKind),
}

struct ActionAncestorWatch {
    widget: crate::widget::WeakWidgetState,
    handler: HandlerId,
}

impl Drop for ActionAncestorWatch {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_action_binding_changed(self.handler);
        }
    }
}

struct ActionGroupWatch {
    group: WidgetActionGroup,
    handler: HandlerId,
}

impl Drop for ActionGroupWatch {
    fn drop(&mut self) {
        self.group.disconnect_updates(self.handler);
    }
}

struct WidgetActionHelperInner {
    widget: crate::widget::WeakWidgetState,
    state: Cell<WidgetActionBindingSnapshot>,
    name: RefCell<Option<String>>,
    reporting: Cell<usize>,
    ancestors: RefCell<Vec<ActionAncestorWatch>>,
    group: RefCell<Option<ActionGroupWatch>>,
    destroy_handler: Cell<Option<HandlerId>>,
}

impl Drop for WidgetActionHelperInner {
    fn drop(&mut self) {
        if let (Some(widget), Some(handler)) = (self.widget.upgrade(), self.destroy_handler.take())
        {
            widget.disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub(crate) struct WidgetActionHelper(Rc<WidgetActionHelperInner>);

/// Marks a synchronization in progress; widget activation is ignored meanwhile.
struct ActionReporting<'a>(&'a Cell<usize>);

impl<'a> ActionReporting<'a> {
    fn enter(count: &'a Cell<usize>) -> Self {
        count.set(count.get() + 1);
        Self(count)
    }
}

impl Drop for ActionReporting<'_> {
    fn drop(&mut self) {
        self.0.set(self.0.get() - 1);
    }
}

impl WidgetActionHelper {
    pub(crate) fn new(widget: &WidgetState) -> Result<Self, WidgetActionSyncError> {
        let active = match widget.action_presentation() {
            Some(presentation) => presentation.read()?.unwrap_or(false),
            None => false,
        };
        let helper = Self(Rc::new(WidgetActionHelperInner {
            widget: widget.downgrade(),
            state: Cell::new(WidgetActionBindingSnapshot {
                enabled: widget.is_sensitive(),
                active,
                ..Default::default()
            }),
            name: RefCell::new(None),
            reporting: Cell::new(0),
            ancestors: RefCell::new(Vec::new()),
            group: RefCell::new(None),
            destroy_handler: Cell::new(None),
        }));
        let weak = Rc::downgrade(&helper.0);
        let handler = widget
            .connect_changed(move |change| {
                if matches!(change, crate::widget::WidgetChange::Destroyed) {
                    if let Some(inner) = weak.upgrade() {
                        Self(inner).disconnect();
                    }
                }
            })
            .map_err(WidgetActionSyncError::Widget)?;
        helper.0.destroy_handler.set(Some(handler));
        Ok(helper)
    }

    pub(crate) fn snapshot(&self) -> WidgetActionBindingSnapshot {
        self.0.state.get()
    }

    pub(crate) fn reporting(&self) -> bool {
        self.0.reporting.get() != 0
    }

    fn disconnect(&self) {
        let ancestors = std::mem::take(&mut *self.0.ancestors.borrow_mut());
        let group = self.0.group.borrow_mut().take();
        drop((ancestors, group));
    }

    /// Watches every action ancestor for group changes and the selected group for updates.
    fn rebind(
        &self,
        widget: &WidgetState,
    ) -> Result<Option<WidgetActionGroup>, WidgetActionSyncError> {
        let source = widget
            .action_ancestors()
            .map_err(WidgetActionSyncError::Widget)?;
        let name = widget.get_action_name();
        let group = match name.as_deref().and_then(|name| name.split_once('.')) {
            Some((prefix, _)) => widget
                .get_action_group(prefix)
                .map_err(WidgetActionSyncError::Widget)?,
            None => None,
        };
        let mut ancestors = Vec::with_capacity(source.len());
        for ancestor in source {
            let weak = Rc::downgrade(&self.0);
            let handler = ancestor
                .connect_action_binding_changed(move |change| {
                    if *change == crate::widget::WidgetActionChange::Groups {
                        if let Some(inner) = weak.upgrade() {
                            Self(inner).synchronize(WidgetActionSyncKind::Context);
                        }
                    }
                })
                .map_err(WidgetActionSyncError::Widget)?;
            ancestors.push(ActionAncestorWatch {
                widget: ancestor.downgrade(),
                handler,
            });
        }
        let watch = group.as_ref().map(|group| {
            let weak = Rc::downgrade(&self.0);
            let original = group.downgrade();
            let handler = group.connect_updates(move |event| {
                let (Some(inner), Some(group)) = (weak.upgrade(), original.upgrade()) else {
                    return;
                };
                let helper = Self(inner);
                let Some(widget) = helper.0.widget.upgrade() else {
                    return;
                };
                let matches = widget
                    .get_action_name()
                    .as_deref()
                    .and_then(|name| name.split_once('.'))
                    .is_some_and(|(_, name)| name == event.name);
                let selected = helper
                    .0
                    .group
                    .borrow()
                    .as_ref()
                    .is_some_and(|watch| watch.group.same_group(&group));
                if matches && selected {
                    helper.synchronize(WidgetActionSyncKind::Group(event.kind));
                }
            });
            ActionGroupWatch {
                group: group.clone(),
                handler,
            }
        });
        let old_ancestors = self.0.ancestors.replace(ancestors);
        let old_group = self.0.group.replace(watch);
        drop((old_ancestors, old_group));
        Ok(group)
    }

    fn added(
        state: &mut WidgetActionBindingSnapshot,
        info: &WidgetActionInfo,
        target: Option<&dyn Any>,
    ) -> Result<(), WidgetActionSyncError> {
        state.can_activate = info.parameter.accepts(target);
        if !state.can_activate {
            return Ok(());
        }
        state.enabled = info.enabled;
        if let (Some(target), Some(value)) = (target, &info.state) {
            state.active = value
                .matches(target)
                .map_err(WidgetActionSyncError::Action)?;
            state.role = WidgetActionRole::Radio;
        } else if let Some(value) = info
            .state
            .as_ref()
            .and_then(|state| action_boolean(state.value()))
        {
            state.active = value;
            state.role = WidgetActionRole::Check;
        } else {
            state.role = WidgetActionRole::Normal;
        }
        Ok(())
    }

    fn removed(state: &mut WidgetActionBindingSnapshot) {
        if state.can_activate {
            state.can_activate = false;
            state.enabled = false;
            state.active = false;
        }
    }

    /// A failed synchronization keeps the committed prefix; the next change retries.
    pub(crate) fn synchronize(&self, kind: WidgetActionSyncKind) {
        let _ = self.synchronize_inner(kind);
    }

    fn synchronize_inner(&self, kind: WidgetActionSyncKind) -> Result<(), WidgetActionSyncError> {
        let _reporting = ActionReporting::enter(&self.0.reporting);
        let widget = self
            .0
            .widget
            .upgrade()
            .ok_or(WidgetActionSyncError::Stale)?;
        let old_group = self
            .0
            .group
            .borrow()
            .as_ref()
            .map(|watch| watch.group.clone());
        let group = if matches!(kind, WidgetActionSyncKind::Group(_)) {
            old_group.clone()
        } else {
            self.rebind(&widget)?
        };
        let name = widget.get_action_name();
        let target = widget.get_action_target_value();
        let target = target.as_deref();
        let old_name = self.0.name.borrow().clone();
        let info = group.as_ref().and_then(|group| {
            name.as_deref()
                .and_then(|name| name.split_once('.'))
                .and_then(|(_, name)| group.action_info(name))
        });
        let presentation = widget.action_presentation().unwrap_or_default();
        let original = self.snapshot();
        let context_changed = kind == WidgetActionSyncKind::Context
            && match (&old_group, &group) {
                (None, None) => false,
                (Some(old), Some(new)) => !old.same_group(new),
                _ => true,
            };
        if context_changed && old_name.is_some() {
            let mut removed = original;
            Self::removed(&mut removed);
            self.0.state.set(removed);
            if original.enabled != removed.enabled {
                widget
                    .set_sensitive(removed.enabled)
                    .map_err(WidgetActionSyncError::Widget)?;
            }
            if original.active != removed.active {
                presentation.write_active(removed.active)?;
            }
        }
        let before = self.snapshot();
        let mut next = before;
        match kind {
            WidgetActionSyncKind::Name | WidgetActionSyncKind::Presentation => {
                if old_name.is_some() {
                    Self::removed(&mut next);
                }
                if name.is_some() {
                    match &info {
                        Some(info) => Self::added(&mut next, info, target)?,
                        None => next.enabled = false,
                    }
                }
            }
            WidgetActionSyncKind::Context => {
                if name.is_some() {
                    if let Some(info) = &info {
                        Self::added(&mut next, info, target)?;
                    } else if !context_changed {
                        Self::removed(&mut next);
                    }
                }
            }
            WidgetActionSyncKind::Target => {
                if name.is_none() {
                    return Ok(());
                }
                next.can_activate = false;
                next.enabled = false;
                next.active = false;
                if let Some(info) = &info {
                    Self::added(&mut next, info, target)?;
                }
            }
            WidgetActionSyncKind::Group(update) => match update {
                WidgetActionUpdateKind::Added => {
                    if let Some(info) = &info {
                        Self::added(&mut next, info, target)?;
                    }
                }
                WidgetActionUpdateKind::Removed => Self::removed(&mut next),
                WidgetActionUpdateKind::Enabled => {
                    if let (true, Some(info)) = (next.can_activate, &info) {
                        next.enabled = info.enabled;
                    }
                }
                WidgetActionUpdateKind::State => {
                    if next.can_activate {
                        next.active =
                            match (info.as_ref().and_then(|info| info.state.as_ref()), target) {
                                (Some(state), Some(target)) => state
                                    .matches(target)
                                    .map_err(WidgetActionSyncError::Action)?,
                                (Some(state), None) => {
                                    action_boolean(state.value()).unwrap_or(false)
                                }
                                (None, _) => false,
                            };
                    }
                }
            },
        }
        self.0.state.set(next);
        *self.0.name.borrow_mut() = name;
        let added = matches!(
            kind,
            WidgetActionSyncKind::Group(WidgetActionUpdateKind::Added)
        ) || (context_changed && info.is_some());
        let force = kind == WidgetActionSyncKind::Presentation;
        let role =
            force || added || (kind == WidgetActionSyncKind::Context && before.role != next.role);
        let enabled = force
            || if added {
                next.can_activate && next.enabled
            } else {
                before.enabled != next.enabled
            };
        let active = force
            || if added {
                next.can_activate && next.active
            } else {
                before.active != next.active
            };
        if enabled {
            widget
                .set_sensitive(next.enabled)
                .map_err(WidgetActionSyncError::Widget)?;
        }
        if active {
            presentation.write_active(next.active)?;
        }
        if let (true, Some(write)) = (role && next.can_activate, &presentation.role) {
            write(next.role)?;
        }
        Ok(())
    }
}

fn action_boolean(value: &dyn Any) -> Option<bool> {
    if let Some(value) = value.downcast_ref::<bool>() {
        return Some(*value);
    }
    match value.downcast_ref::<crate::variant::VariantValue>() {
        Some(crate::variant::VariantValue::Boolean(value)) => Some(*value),
        _ => None,
    }
}
