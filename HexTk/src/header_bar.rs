//! Module: hex_toolkit.header_bar
//! Purpose: Own widget titlebars with side/center geometry and window control requests.
//! Created: 2026-10-06
//! Architecture: WidgetObject bodies share exclusive WidgetState claims; caller preferred-size
//! providers feed child dispatch rectangles. Builtin Label/WidgetBox title bundles follow title
//! changes; window facts and the containing Window build GTK title-control boxes.
//! Provenance: GTK3.24.52 gtkheaderbar.c (GTK contributors, LGPL-2.0-or-later);
//! independent translation.

use crate::box_layout::BoxOrientation;
use crate::geometry::{GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize, distribute_natural_allocation};
use crate::signal::{HandlerId, Signal};
use crate::text_layout::TextEllipsizeMode;
use crate::widget::{
    Button, Label, WidgetChange, WidgetError, WidgetParentTransition, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection, WidgetLayoutError,
    WidgetLayoutProperties, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use crate::window::WindowControlRequest;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// GTK's default inter-widget spacing, in logical integer units.
pub const DEFAULT_HEADER_BAR_SPACING: u32 = 6;
/// GTK's builtin title minimum width hint; providers resolve its font-dependent width.
pub const HEADER_BAR_MIN_TITLE_CHARACTERS: u32 = 5;
/// Explicit fallback, not a host setting. Both direction-specific strings place
/// minimize/maximize/close in that physical left-to-right order on the right.
pub const DEFAULT_HEADER_BAR_DECORATION_LAYOUT: &str = ":minimize,maximize,close";
pub const DEFAULT_HEADER_BAR_DECORATION_LAYOUT_RTL: &str = "close,maximize,minimize:";
const TITLE_LABEL_COUNT: usize = 2;
const BUILTIN_LABEL_COUNT: usize = TITLE_LABEL_COUNT * 2;
const CENTER_EDGES: i64 = 2;
const DECORATION_GROUP_COUNT: usize = 2;
// GTK title-button node classes, window-icon pixel sizes for a bare icon and an application menu
// image, and the menu image used when the window has no icon.
const TITLE_BUTTON_CLASS: &str = "titlebutton";
const TITLE_ICON_PIXEL_SIZE: u32 = 20;
const TITLE_MENU_ICON_PIXEL_SIZE: u32 = 16;
const TITLE_MENU_FALLBACK_ICON: &str = "application-x-executable-symbolic";
const SHELL_SHOWS_APP_MENU_SETTING: &str = "gtk-shell-shows-app-menu";
// The gtk-decoration-layout setting and its GtkSettings default, used when no Settings are bound.
const DECORATION_LAYOUT_SETTING: &str = "gtk-decoration-layout";
const DEFAULT_DECORATION_LAYOUT_SETTING: &str = "menu:minimize,maximize,close";
// Window state seen by every contained header bar (window-state-event) and the window
// properties GtkWindow forwards only to its titlebar header bar.
const WINDOW_STATE_PROPERTY: &str = "is-maximized";
const TITLEBAR_WINDOW_PROPERTIES: &[&str] =
    &["modal", "transient-for", "icon", "icon-name", "application"];

/// Stable owner-scoped admission. Removal never reuses the sequence.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct HeaderBarChildId {
    owner: OwnerId,
    sequence: u64,
}

/// Side packing follows logical direction; first End child is outermost.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarPack {
    Start,
    End,
}

impl HeaderBarPack {
    fn index(self) -> usize {
        match self {
            Self::Start => 0,
            Self::End => 1,
        }
    }
}

/// Explicit native observations, not discovered by this widget; Sovereign means nonmodal,
/// nontransient, normal window (GTK control filter). Recapture a plan when they change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarDecorationContext {
    pub is_toplevel: bool,
    pub sovereign: bool,
    pub resizable: bool,
    pub deletable: bool,
    pub maximized: bool,
    pub window_icon_available: bool,
    pub application_menu_available: bool,
    pub shell_shows_application_menu: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarDecorationKind {
    Icon,
    Menu,
    Minimize,
    Maximize,
    Close,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarDecorationSide {
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarDecorationLayoutSource {
    Override,
    CallerFallback,
    WindowsDefault,
}

/// Items keep logical group and original comma-token index; plans store physical left-to-right
/// order per side. Icon/menu have no WindowControlRequest.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarDecorationItem {
    pub kind: HeaderBarDecorationKind,
    pub pack: HeaderBarPack,
    pub side: HeaderBarDecorationSide,
    pub token_index: usize,
    pub action: Option<WindowControlRequest>,
}

/// One admitted body and its destroy observer.
#[derive(Clone)]
pub struct HeaderBarBodySnapshot {
    pub id: HeaderBarChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
    handler: Option<HandlerId>,
}

impl HeaderBarBodySnapshot {
    fn visible(&self) -> bool {
        self.widget.is_visible() && !self.widget.is_destroyed()
    }
}

/// Original-order side admission, independent of physical RTL draw order.
#[derive(Clone)]
pub struct HeaderBarChildSnapshot {
    pub body: HeaderBarBodySnapshot,
    pub pack: HeaderBarPack,
}

/// Builtin display and detached sizing boxes with no-wrap End-ellipsis Labels; only the display
/// subtitle excludes show_all. Font and theme are caller-resolved.
#[derive(Clone)]
pub struct HeaderBarBuiltinTitle {
    pub display: HeaderBarBodySnapshot,
    pub sizing: OwnedWidget,
    labels: [Label; BUILTIN_LABEL_COUNT],
}

/// Header bar children and properties; nullable literal texts keep empty distinct from unset.
#[derive(Clone)]
pub struct HeaderBarSnapshot {
    pub children: Vec<HeaderBarChildSnapshot>,
    pub custom_title: Option<HeaderBarBodySnapshot>,
    /// Default display/sizing bodies, absent while a custom title is active.
    pub builtin_title: Option<HeaderBarBuiltinTitle>,
    pub title: Option<Arc<str>>,
    pub subtitle: Option<Arc<str>>,
    /// Reserve the builtin subtitle line even with empty text.
    pub has_subtitle: bool,
    /// Logical spacing after each visible side body.
    pub spacing: u32,
    /// Title controls are rebuilt synchronously while a toplevel Window contains the bar.
    pub show_close_button: bool,
    /// Raw nullable override and its independent selector. An empty override
    /// suppresses controls; false selects the caller fallback without erasing it.
    pub decoration_layout: Option<Arc<str>>,
    pub decoration_layout_set: bool,
    /// Explicit direction for physical geometry.
    pub direction: WidgetLayoutDirection,
}

impl HeaderBarSnapshot {
    fn center(&self) -> Option<&HeaderBarBodySnapshot> {
        self.custom_title
            .as_ref()
            .or_else(|| self.builtin_title.as_ref().map(|bundle| &bundle.display))
    }

    fn bodies(&self) -> impl Iterator<Item = &HeaderBarBodySnapshot> {
        self.children
            .iter()
            .map(|child| &child.body)
            .chain(self.center())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarChangeKind {
    Added(HeaderBarChildId),
    /// Body detached, including destroyed custom/default center.
    Removed(HeaderBarChildId),
    Packing(HeaderBarChildId),
    CustomTitle,
    Title,
    Subtitle,
    HasSubtitle,
    Spacing,
    ShowCloseButton,
    DecorationLayout,
    DecorationLayoutSet,
    /// Caller direction changed.
    Direction,
    Destroyed,
}

/// Committed local change, delivered after the state is updated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarChange {
    pub kind: HeaderBarChangeKind,
}

/// A control request. Generated maximize controls ask the native adapter to toggle fresh
/// state; explicit semantic requests stay fixed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarWindowRequest {
    pub action: WindowControlRequest,
    pub toggle_maximized: bool,
}

#[derive(Debug)]
pub enum HeaderBarError {
    InvalidProperty,
    Widget(WidgetError),
    Box(WidgetBoxError),
    WidgetLayout(WidgetLayoutError),
    Request(LayoutError),
    Geometry(GeometryError),
    MissingChild,
    /// Signed GTK-domain arithmetic cannot be represented.
    ArithmeticOverflow,
    InsufficientSpace,
    ProviderRejected(String),
    /// GTK's opposing-axis contextual request path is not supplied by this slice.
    UnsupportedContextualMeasure,
    MissingDecoration,
    DecorationHasNoWindowAction,
    /// A plan or layout capture of another header bar.
    ForeignCapture,
    /// The bar, its ancestry, a child or a builtin title label changed since the capture.
    StaleCapture,
}

impl fmt::Display for HeaderBarError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "header bar rejected: {self:?}")
    }
}

impl std::error::Error for HeaderBarError {}

impl From<WidgetError> for HeaderBarError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for HeaderBarError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

impl From<WidgetLayoutError> for HeaderBarError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::WidgetLayout(error)
    }
}

impl From<LayoutError> for HeaderBarError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for HeaderBarError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

fn provider_error(error: impl fmt::Display) -> HeaderBarError {
    HeaderBarError::ProviderRejected(error.to_string())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarProperty {
    CustomTitle,
    DecorationLayout,
    DecorationLayoutSet,
    HasSubtitle,
    ShowCloseButton,
    Spacing,
    Title,
    Subtitle,
}

impl HeaderBarProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::CustomTitle => "custom-title",
            Self::DecorationLayout => "decoration-layout",
            Self::DecorationLayoutSet => "decoration-layout-set",
            Self::HasSubtitle => "has-subtitle",
            Self::ShowCloseButton => "show-close-button",
            Self::Spacing => "spacing",
            Self::Title => "title",
            Self::Subtitle => "subtitle",
        }
    }
}

#[derive(Clone)]
pub enum HeaderBarPropertyValue {
    Widget(Option<OwnedWidget>),
    Text(Option<Arc<str>>),
    Bool(bool),
    Spacing(u32),
}

#[derive(Clone)]
pub struct HeaderBarPropertyNotification {
    pub property: HeaderBarProperty,
    pub value: HeaderBarPropertyValue,
}

struct HeaderBarControl {
    item: HeaderBarDecorationItem,
    widget: OwnedWidget,
}

/// One packed side box of title controls with its titlebutton separator toward the other
/// children of that side.
struct HeaderBarTitleBox {
    pack: HeaderBarPack,
    body: WidgetBox,
    separator: crate::separator::Separator,
}

/// Window icon inputs of the current controls: a changed icon source rebuilds them.
#[derive(Clone)]
enum HeaderBarIconSource {
    Missing,
    Name(Arc<str>),
    Pixels(Vec<Arc<crate::image::ImagePixels>>),
}

impl PartialEq for HeaderBarIconSource {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Missing, Self::Missing) => true,
            (Self::Name(left), Self::Name(right)) => left == right,
            (Self::Pixels(left), Self::Pixels(right)) => {
                left.len() == right.len() && left.iter().zip(right).all(|(a, b)| Arc::ptr_eq(a, b))
            }
            _ => false,
        }
    }
}

/// Observers of the containing toplevel Window, moved on every hierarchy change.
struct HeaderBarWindowHook {
    window: crate::window::WeakWindow,
    notify: HandlerId,
    changed: HandlerId,
}

impl HeaderBarWindowHook {
    fn release(self) {
        if let Some(window) = self.window.upgrade() {
            window.widget().disconnect_notify(self.notify);
            window.disconnect_changed(self.changed);
        }
    }
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    state: RefCell<HeaderBarSnapshot>,
    next_child: Cell<u64>,
    changed: Signal<HeaderBarChange>,
    requested: Signal<HeaderBarWindowRequest>,
    properties: Signal<HeaderBarPropertyNotification>,
    controls: RefCell<Vec<HeaderBarControl>>,
    title_boxes: RefCell<Vec<HeaderBarTitleBox>>,
    control_source: RefCell<Option<(Vec<HeaderBarDecorationItem>, HeaderBarIconSource)>>,
    translations: RefCell<crate::localization::TranslationContext>,
    window_hook: RefCell<Option<HeaderBarWindowHook>>,
    /// Advances on every committed property or child change.
    revision: Cell<u64>,
}

impl Inner {
    fn state_mut(&self) -> std::cell::RefMut<'_, HeaderBarSnapshot> {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.state.borrow_mut()
    }
}

// Dropping the last handle releases parent claims that destruction did not clear.
impl Drop for Inner {
    fn drop(&mut self) {
        for body in self.state.get_mut().bodies() {
            if let Some(handler) = body.handler {
                body.widget.disconnect_changed(handler);
            }
            body.widget.release_container_parent(self.owner);
        }
        if let Some(hook) = self.window_hook.get_mut().take() {
            hook.release();
        }
    }
}

/// Concrete owning titlebar; removal and last-owner drop detach, destruction also destroys body
/// states. Capture WeakHeaderBar in callbacks to avoid cycles.
#[derive(Clone)]
pub struct HeaderBar {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakHeaderBar {
    inner: Weak<Inner>,
}

impl WeakHeaderBar {
    pub fn upgrade(&self) -> Option<HeaderBar> {
        self.inner.upgrade().map(|inner| HeaderBar { inner })
    }
}

impl WidgetObject for HeaderBar {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_header_bar_add packs at the start.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.pack_start(child)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_header_bar_remove: a packed child or the custom title.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let custom = self
            .custom_title()
            .is_some_and(|title| title.widget_state().shares_state_with(&target));
        if custom {
            return self
                .set_custom_title(None)
                .map_err(crate::widget_object::WidgetChildRemovalError::class);
        }
        let id = self
            .inner
            .state
            .borrow()
            .children
            .iter()
            .find(|entry| entry.body.widget.shares_state_with(&target))
            .map(|entry| entry.body.id)
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    // Default title boxes and decoration controls are internal children.
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        let side = |pack: HeaderBarPack| {
            state
                .children
                .iter()
                .filter(move |child| {
                    child.pack == pack && !self.internal_control(&child.body.widget)
                })
                .map(|child| child.body.object.clone())
        };
        Ok(side(HeaderBarPack::Start)
            .chain(state.custom_title.iter().map(|child| child.object.clone()))
            .chain(side(HeaderBarPack::End))
            .collect())
    }

    // The display box is parent-claimed; the private sizing box is detached.
    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        let side = |pack: HeaderBarPack| {
            state
                .children
                .iter()
                .filter(move |child| child.pack == pack)
                .map(|child| child.body.object.clone())
        };
        Ok(side(HeaderBarPack::Start)
            .chain(state.custom_title.iter().map(|child| child.object.clone()))
            .chain(
                state
                    .builtin_title
                    .iter()
                    .map(|bundle| bundle.display.object.clone()),
            )
            .chain(side(HeaderBarPack::End))
            .collect())
    }
}

impl HeaderBar {
    /// Construct hidden and sensitive with actual empty builtin title Labels.
    pub fn new() -> Result<Self, HeaderBarError> {
        let class = Rc::new(HeaderBarWidgetClass(RefCell::new(Weak::new())));
        let bar = Self {
            inner: Rc::new(Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(class.clone(), "GtkHeaderBar", "headerbar"),
                state: RefCell::new(HeaderBarSnapshot {
                    children: Vec::new(),
                    custom_title: None,
                    builtin_title: None,
                    title: None,
                    subtitle: None,
                    has_subtitle: true,
                    spacing: DEFAULT_HEADER_BAR_SPACING,
                    show_close_button: false,
                    decoration_layout: None,
                    decoration_layout_set: false,
                    direction: WidgetLayoutDirection::LeftToRight,
                }),
                next_child: Cell::new(0),
                changed: Signal::new(),
                requested: Signal::new(),
                properties: Signal::new(),
                controls: RefCell::new(Vec::new()),
                title_boxes: RefCell::new(Vec::new()),
                control_source: RefCell::new(None),
                translations: RefCell::new(crate::localization::TranslationContext::new()),
                window_hook: RefCell::new(None),
                revision: Cell::new(0),
            }),
        };
        *class.0.borrow_mut() = Rc::downgrade(&bar.inner);
        let (builtin, transition) = bar.make_builtin()?;
        bar.inner.state.borrow_mut().builtin_title = Some(builtin);
        bar.publish_parent(transition)?;
        let body_source = bar.downgrade();
        bar.widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = bar.downgrade();
        bar.widget().connect_changed(move |change| {
            if let (Some(bar), WidgetChange::Destroyed) = (weak.upgrade(), change) {
                bar.destroy_bodies();
            }
        })?;
        let weak = bar.downgrade();
        bar.widget().connect_settings_changed(move |_| {
            if let Some(bar) = weak.upgrade() {
                let _ = bar.update_window_buttons();
            }
        })?;
        Ok(bar)
    }

    fn property_of(
        state: &HeaderBarSnapshot,
        property: HeaderBarProperty,
    ) -> HeaderBarPropertyValue {
        use HeaderBarPropertyValue as V;
        match property {
            HeaderBarProperty::CustomTitle => {
                V::Widget(state.custom_title.as_ref().map(|body| body.object.clone()))
            }
            HeaderBarProperty::DecorationLayout => V::Text(state.decoration_layout.clone()),
            HeaderBarProperty::DecorationLayoutSet => V::Bool(state.decoration_layout_set),
            HeaderBarProperty::HasSubtitle => V::Bool(state.has_subtitle),
            HeaderBarProperty::ShowCloseButton => V::Bool(state.show_close_button),
            HeaderBarProperty::Spacing => V::Spacing(state.spacing),
            HeaderBarProperty::Title => V::Text(state.title.clone()),
            HeaderBarProperty::Subtitle => V::Text(state.subtitle.clone()),
        }
    }

    pub fn property(&self, property: HeaderBarProperty) -> HeaderBarPropertyValue {
        Self::property_of(&self.inner.state.borrow(), property)
    }

    pub fn set_property(
        &self,
        property: HeaderBarProperty,
        value: HeaderBarPropertyValue,
    ) -> Result<(), HeaderBarError> {
        self.live()?;
        use HeaderBarProperty as P;
        use HeaderBarPropertyValue as V;
        // g_object_set freezes notify: each name emits once, newest first, at the end.
        let _freeze = self.inner.widget.freeze_notify();
        match (property, value) {
            (P::CustomTitle, V::Widget(value)) => self.set_custom_title(value.as_ref())?,
            (P::DecorationLayout, V::Text(value)) => self.set_decoration_layout(value.as_deref()),
            (P::DecorationLayoutSet, V::Bool(value)) => {
                // The GObject property setter notifies even an unchanged selector.
                if self.decoration_layout_set() == value {
                    self.notify_property(P::DecorationLayoutSet);
                }
                self.set_decoration_layout_set(value);
            }
            (P::HasSubtitle, V::Bool(value)) => self.set_has_subtitle(value)?,
            (P::ShowCloseButton, V::Bool(value)) => self.set_show_close_button(value),
            (P::Spacing, V::Spacing(value)) => self.set_spacing(value)?,
            (P::Title, V::Text(value)) => self.set_title(value.as_deref())?,
            (P::Subtitle, V::Text(value)) => self.set_subtitle(value.as_deref())?,
            _ => return Err(HeaderBarError::InvalidProperty),
        }
        Ok(())
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&HeaderBarPropertyNotification) + 'static,
    ) -> HandlerId {
        self.inner.properties.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.inner.properties.disconnect(id)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakHeaderBar {
        WeakHeaderBar {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> HeaderBarSnapshot {
        self.inner.state.borrow().clone()
    }

    pub fn title(&self) -> Option<Arc<str>> {
        self.inner.state.borrow().title.clone()
    }

    pub fn subtitle(&self) -> Option<Arc<str>> {
        self.inner.state.borrow().subtitle.clone()
    }

    pub fn has_subtitle(&self) -> bool {
        self.inner.state.borrow().has_subtitle
    }

    pub fn custom_title(&self) -> Option<OwnedWidget> {
        let state = self.inner.state.borrow();
        state.custom_title.as_ref().map(|body| body.object.clone())
    }

    pub fn spacing(&self) -> u32 {
        self.inner.state.borrow().spacing
    }

    pub fn show_close_button(&self) -> bool {
        self.inner.state.borrow().show_close_button
    }

    pub fn decoration_layout(&self) -> Option<Arc<str>> {
        self.inner.state.borrow().decoration_layout.clone()
    }

    pub fn decoration_layout_set(&self) -> bool {
        self.inner.state.borrow().decoration_layout_set
    }

    fn live(&self) -> Result<(), HeaderBarError> {
        Ok(self.widget().ensure_live()?)
    }

    // notify::<name> on the widget, then the typed observers with the current value.
    fn notify_property(&self, property: HeaderBarProperty) {
        self.widget().notify_property(property.name());
        let value = self.property(property);
        self.inner
            .properties
            .emit(&HeaderBarPropertyNotification { property, value });
    }

    // Queues relayout when asked, then emits the change and its property notifications.
    fn publish(&self, kind: HeaderBarChangeKind, properties: &[HeaderBarProperty], resize: bool) {
        if resize && !self.widget().is_destroyed() {
            let _ = self
                .widget()
                .queue_resize()
                .and_then(|()| self.widget().queue_draw());
        }
        self.inner.changed.emit(&HeaderBarChange { kind });
        for property in properties {
            self.notify_property(*property);
        }
    }

    fn detach(&self, body: &HeaderBarBodySnapshot) {
        if let Some(handler) = body.handler {
            body.widget.disconnect_changed(handler);
        }
        body.widget.release_container_parent(self.inner.owner);
    }

    // gtk_widget_unparent of a body the state no longer lists: unmap and unrealize while the
    // claim holds, release it, then parent-set, hierarchy-changed and notify::parent.
    fn unparent_body(&self, body: &HeaderBarBodySnapshot) -> Result<(), HeaderBarError> {
        let transition = if body.widget.is_destroyed() {
            None
        } else {
            Some(body.widget.prepare_parent_transition(None)?)
        };
        self.detach(body);
        match transition {
            Some(transition) => self.publish_parent(transition),
            None => Ok(()),
        }
    }

    // gtk_widget_set_parent's signals and native phase for a body the state already lists.
    fn publish_parent(&self, transition: WidgetParentTransition) -> Result<(), HeaderBarError> {
        transition
            .publish_now()
            .map_err(|error| HeaderBarError::Widget(error.into_widget_error()))
    }

    /// Claims a body; the caller lists it in the state, then publishes the returned transition.
    fn admit(
        &self,
        object: &OwnedWidget,
    ) -> Result<(HeaderBarBodySnapshot, WidgetParentTransition), HeaderBarError> {
        let sequence = self.inner.next_child.get() + 1;
        let id = HeaderBarChildId {
            owner: self.inner.owner,
            sequence,
        };
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.widget()))?;
        widget.claim_container_parent(self.inner.owner, &self.widget())?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            let Some(bar) = weak.upgrade() else {
                return;
            };
            match change {
                WidgetChange::Destroyed => {
                    let _ = bar.remove_body(id);
                }
                WidgetChange::Visible(_) => bar.update_separator_visibility(),
                _ => {}
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        self.inner.next_child.set(sequence);
        let body = HeaderBarBodySnapshot {
            id,
            object: object.clone(),
            widget,
            handler: Some(handler),
        };
        Ok((body, transition))
    }

    fn make_builtin(
        &self,
    ) -> Result<(HeaderBarBuiltinTitle, WidgetParentTransition), HeaderBarError> {
        let labels: [Label; BUILTIN_LABEL_COUNT] = std::array::from_fn(|_| Label::new(""));
        let display_box = WidgetBox::new(BoxOrientation::Vertical, 0);
        let sizing_box = WidgetBox::new(BoxOrientation::Vertical, 0);
        for (index, label) in labels.iter().enumerate() {
            label.set_line_wrap(false)?;
            label.set_single_line_mode(true)?;
            label.set_ellipsize(TextEllipsizeMode::End)?;
            if index % TITLE_LABEL_COUNT == 0 {
                label.set_width_chars(HEADER_BAR_MIN_TITLE_CHARACTERS as i32)?;
            }
            if index == 1 {
                label.widget().set_no_show_all(true)?;
            }
            let container = if index < TITLE_LABEL_COUNT {
                &display_box
            } else {
                &sizing_box
            };
            container.pack_start(OwnedWidget::new(label.clone()), false, false, 0)?;
        }
        display_box.widget().set_visible(true)?;
        sizing_box.widget().set_visible(true)?;
        display_box
            .widget()
            .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
        let (display, transition) = self.admit(&OwnedWidget::new(display_box))?;
        let bundle = HeaderBarBuiltinTitle {
            display,
            sizing: OwnedWidget::new(sizing_box),
            labels,
        };
        let state = self.inner.state.borrow().clone();
        sync_builtin(&bundle, &state)?;
        Ok((bundle, transition))
    }

    /// Append a concrete leading child without changing its public visibility.
    pub fn pack_start(&self, object: &OwnedWidget) -> Result<HeaderBarChildId, HeaderBarError> {
        self.pack(object, HeaderBarPack::Start)
    }

    /// Append a concrete trailing child; the first trailing admission is outermost.
    pub fn pack_end(&self, object: &OwnedWidget) -> Result<HeaderBarChildId, HeaderBarError> {
        self.pack(object, HeaderBarPack::End)
    }

    fn pack(
        &self,
        object: &OwnedWidget,
        pack: HeaderBarPack,
    ) -> Result<HeaderBarChildId, HeaderBarError> {
        self.live()?;
        let (body, transition) = self.admit(object)?;
        let (id, widget) = (body.id, body.widget.clone());
        self.inner
            .state
            .borrow_mut()
            .children
            .push(HeaderBarChildSnapshot { body, pack });
        let published = self.publish_parent(transition);
        self.publish(HeaderBarChangeKind::Added(id), &[], true);
        published?;
        self.update_separator_visibility();
        let present = || self.side_index(id).is_ok();
        if present() {
            widget.child_notify("position")?;
            if present() {
                widget.child_notify("pack-type")?;
            }
        }
        Ok(id)
    }

    /// Replace the optional center; the same base is a no-op and clearing restores the builtin
    /// title.
    pub fn set_custom_title(&self, object: Option<&OwnedWidget>) -> Result<(), HeaderBarError> {
        self.live()?;
        {
            let state = self.inner.state.borrow();
            let same = match (&state.custom_title, object) {
                (Some(old), Some(new)) => old.widget.shares_state_with(&new.widget_state()),
                (None, None) => state.builtin_title.is_some(),
                _ => false,
            };
            if same {
                return Ok(());
            }
        }
        let (custom, builtin, transition) = match object {
            Some(object) => {
                let (body, transition) = self.admit(object)?;
                let aligned = body
                    .widget
                    .set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center);
                if let Err(error) = aligned {
                    self.detach(&body);
                    return Err(error.into());
                }
                (Some(body), None, transition)
            }
            None => {
                let (bundle, transition) = self.make_builtin()?;
                (None, Some(bundle), transition)
            }
        };
        let (old_custom, old_builtin) = {
            let mut state = self.inner.state_mut();
            (
                std::mem::replace(&mut state.custom_title, custom),
                std::mem::replace(&mut state.builtin_title, builtin),
            )
        };
        let old_center = old_custom
            .as_ref()
            .or(old_builtin.as_ref().map(|bundle| &bundle.display));
        let removed = old_center.map(|old| self.unparent_body(old)).transpose();
        let added = self.publish_parent(transition);
        self.publish(
            HeaderBarChangeKind::CustomTitle,
            &[HeaderBarProperty::CustomTitle],
            true,
        );
        removed?;
        added
    }

    /// Nullable text updates retain GTK's unconditional property notification.
    pub fn set_title(&self, text: Option<&str>) -> Result<(), HeaderBarError> {
        self.set_text(text, false)
    }

    /// Set literal nullable subtitle; nonempty text displays its actual Label.
    pub fn set_subtitle(&self, text: Option<&str>) -> Result<(), HeaderBarError> {
        self.set_text(text, true)
    }

    fn set_text(&self, text: Option<&str>, subtitle: bool) -> Result<(), HeaderBarError> {
        self.live()?;
        let text = text.map(Arc::from);
        let (kind, property) = if subtitle {
            self.inner.state_mut().subtitle = text;
            (HeaderBarChangeKind::Subtitle, HeaderBarProperty::Subtitle)
        } else {
            self.inner.state_mut().title = text;
            (HeaderBarChangeKind::Title, HeaderBarProperty::Title)
        };
        let builtin = self.sync_builtin()?;
        self.publish(kind, &[property], builtin);
        Ok(())
    }

    // Updates the builtin labels from the stored texts; false without a builtin title.
    fn sync_builtin(&self) -> Result<bool, HeaderBarError> {
        let state = self.inner.state.borrow().clone();
        match &state.builtin_title {
            Some(bundle) => sync_builtin(bundle, &state).map(|()| true),
            None => Ok(false),
        }
    }

    /// Change default sizing-line reservation without inventing a native font height.
    pub fn set_has_subtitle(&self, has_subtitle: bool) -> Result<(), HeaderBarError> {
        self.live()?;
        if self.has_subtitle() == has_subtitle {
            return Ok(());
        }
        self.inner.state_mut().has_subtitle = has_subtitle;
        self.sync_builtin()?;
        self.publish(
            HeaderBarChangeKind::HasSubtitle,
            &[HeaderBarProperty::HasSubtitle],
            true,
        );
        Ok(())
    }

    /// Set nonnegative GTK-domain spacing.
    pub fn set_spacing(&self, spacing: u32) -> Result<(), HeaderBarError> {
        if spacing > MAX_PIXEL_COUNT {
            return Err(HeaderBarError::ArithmeticOverflow);
        }
        if self.spacing() != spacing {
            self.inner.state_mut().spacing = spacing;
            self.publish(
                HeaderBarChangeKind::Spacing,
                &[HeaderBarProperty::Spacing],
                true,
            );
        }
        Ok(())
    }

    /// GTK order: store, rebuild the title controls of a contained header bar, then notify.
    pub fn set_show_close_button(&self, show: bool) {
        // Terminal destroy: a destroyed bar keeps its controls policy and notifies nothing.
        if self.inner.widget.is_destroyed() {
            return;
        }
        if self.show_close_button() != show {
            self.inner.state_mut().show_close_button = show;
            let _ = self.update_window_buttons();
            let property = HeaderBarProperty::ShowCloseButton;
            self.publish(HeaderBarChangeKind::ShowCloseButton, &[property], true);
        }
    }

    /// GTK sets the selector to layout.is_some(), rebuilds the title controls, and notifies
    /// layout then layout-set even for equal input.
    pub fn set_decoration_layout(&self, layout: Option<&str>) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        {
            let mut state = self.inner.state_mut();
            state.decoration_layout_set = layout.is_some();
            state.decoration_layout = layout.map(Arc::from);
        }
        let _ = self.update_window_buttons();
        let layout = HeaderBarProperty::DecorationLayout;
        self.publish(HeaderBarChangeKind::DecorationLayout, &[layout], false);
        let layout_set = HeaderBarProperty::DecorationLayoutSet;
        self.publish(
            HeaderBarChangeKind::DecorationLayoutSet,
            &[layout_set],
            false,
        );
    }

    /// Select stored override vs caller fallback without erasing the raw string; as in GTK it
    /// does not rebuild gadgets.
    pub fn set_decoration_layout_set(&self, enabled: bool) {
        if self.inner.widget.is_destroyed() {
            return;
        }
        if self.decoration_layout_set() != enabled {
            self.inner.state_mut().decoration_layout_set = enabled;
            let property = HeaderBarProperty::DecorationLayoutSet;
            self.publish(HeaderBarChangeKind::DecorationLayoutSet, &[property], false);
        }
    }

    /// Set resolved logical direction; RTL mirrors the source allocation coordinates.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) {
        if self.inner.state.borrow().direction != direction {
            self.inner.state_mut().direction = direction;
            self.publish(HeaderBarChangeKind::Direction, &[], true);
        }
    }

    /// Reorder the side list (negative or past the end appends), keeping the packing side;
    /// position is child-notified even when the child stays put, as child_set does.
    pub fn reorder_child(&self, id: HeaderBarChildId, position: i32) -> Result<(), HeaderBarError> {
        self.live()?;
        let index = self.side_index(id)?;
        let widget = {
            let mut state = self.inner.state_mut();
            let target = usize::try_from(position)
                .unwrap_or(usize::MAX)
                .min(state.children.len() - 1);
            let widget = state.children[index].body.widget.clone();
            if index == target {
                drop(state);
                widget.child_notify("position")?;
                return Ok(());
            }
            let child = state.children.remove(index);
            state.children.insert(target, child);
            widget
        };
        self.publish(HeaderBarChangeKind::Packing(id), &[], true);
        widget.child_notify("position")?;
        Ok(())
    }

    /// Set a side body's packing without changing original list position.
    pub fn set_child_pack(
        &self,
        id: HeaderBarChildId,
        pack: HeaderBarPack,
    ) -> Result<(), HeaderBarError> {
        self.live()?;
        let index = self.side_index(id)?;
        let widget = self.inner.state.borrow().children[index]
            .body
            .widget
            .clone();
        if self.inner.state.borrow().children[index].pack != pack {
            self.inner.state_mut().children[index].pack = pack;
            self.publish(HeaderBarChangeKind::Packing(id), &[], true);
        }
        // The pack-type child property: child-notified even for an unchanged side.
        widget.child_notify("pack-type")?;
        Ok(())
    }

    fn side_index(&self, id: HeaderBarChildId) -> Result<usize, HeaderBarError> {
        self.inner
            .state
            .borrow()
            .children
            .iter()
            .position(|child| child.body.id == id)
            .ok_or(HeaderBarError::MissingChild)
    }

    /// Remove a side/custom/default body by exact ID; center removal does not recreate the
    /// builtin (use set_custom_title(None)).
    pub fn remove(&self, id: HeaderBarChildId) -> Result<OwnedWidget, HeaderBarError> {
        self.live()?;
        self.remove_body(id)
    }

    fn remove_body(&self, id: HeaderBarChildId) -> Result<OwnedWidget, HeaderBarError> {
        let (body, custom) = {
            let mut state = self.inner.state_mut();
            let body = state.bodies().find(|body| body.id == id).cloned();
            let body = body.ok_or(HeaderBarError::MissingChild)?;
            let custom = match state.children.iter().position(|child| child.body.id == id) {
                Some(index) => {
                    state.children.remove(index);
                    false
                }
                None => {
                    state.builtin_title = None;
                    state.custom_title.take().is_some()
                }
            };
            (body, custom)
        };
        let unparented = self.unparent_body(&body);
        let properties: &[HeaderBarProperty] = if custom {
            &[HeaderBarProperty::CustomTitle]
        } else {
            &[]
        };
        self.publish(HeaderBarChangeKind::Removed(id), properties, true);
        self.update_separator_visibility();
        unparented?;
        Ok(body.object)
    }

    fn destroy_bodies(&self) {
        let bodies: Vec<HeaderBarBodySnapshot> = {
            let mut state = self.inner.state_mut();
            let bodies = state.bodies().cloned().collect();
            state.children.clear();
            state.custom_title = None;
            state.builtin_title = None;
            bodies
        };
        for body in &bodies {
            self.detach(body);
        }
        for body in &bodies {
            body.widget.destroy();
        }
        self.publish(HeaderBarChangeKind::Destroyed, &[], false);
    }

    /// Observe committed ownership/property changes outside owner borrows.
    pub fn connect_changed(&self, callback: impl Fn(&HeaderBarChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Observe window-control requests; each is emitted before the containing Window acts on it.
    pub fn connect_window_request(
        &self,
        callback: impl Fn(&HeaderBarWindowRequest) + 'static,
    ) -> HandlerId {
        self.inner.requested.connect(callback)
    }

    pub fn disconnect_window_request(&self, handler: HandlerId) -> bool {
        self.inner.requested.disconnect(handler)
    }

    /// After ancestor visibility/sensitivity checks, emits the request, then the containing
    /// toplevel Window runs it as a title button would (see emit_window_request).
    pub fn request_window_action(
        &self,
        action: WindowControlRequest,
    ) -> Result<(), HeaderBarError> {
        self.emit_window_request(action, false)
    }

    fn emit_window_request(
        &self,
        action: WindowControlRequest,
        toggle_maximized: bool,
    ) -> Result<(), HeaderBarError> {
        self.widget().ensure_interactive()?;
        self.inner.requested.emit(&HeaderBarWindowRequest {
            action,
            toggle_maximized,
        });
        // GTK connects title buttons to the toplevel itself, wherever the bar sits in it.
        if let Some(window) = self.widget().containing_window()? {
            window.run_title_button(action, toggle_maximized);
        }
        Ok(())
    }

    /// Plan controls from exact-case comma tokens and the first colon; duplicates survive and
    /// unrecognized names are ignored. Creates no controls and queries no host.
    pub fn capture_decorations(
        &self,
        context: HeaderBarDecorationContext,
        fallback: Option<&str>,
    ) -> HeaderBarDecorationPlan {
        let state = self.inner.state.borrow();
        let (layout_source, layout) = if state.decoration_layout_set {
            (
                HeaderBarDecorationLayoutSource::Override,
                state.decoration_layout.clone(),
            )
        } else if let Some(fallback) = fallback {
            (
                HeaderBarDecorationLayoutSource::CallerFallback,
                Some(Arc::from(fallback)),
            )
        } else {
            let layout = if state.direction == WidgetLayoutDirection::RightToLeft {
                DEFAULT_HEADER_BAR_DECORATION_LAYOUT_RTL
            } else {
                DEFAULT_HEADER_BAR_DECORATION_LAYOUT
            };
            (
                HeaderBarDecorationLayoutSource::WindowsDefault,
                Some(Arc::from(layout)),
            )
        };
        let items = decoration_items(&state, layout.as_deref(), context);
        drop(state);
        HeaderBarDecorationPlan {
            context,
            layout_source,
            layout,
            items,
            owner: Rc::downgrade(&self.inner),
            revision: self.revision(),
            guard: crate::widget_object::WidgetAncestryGuard::capture(&self.widget()).ok(),
        }
    }

    /// Advances on every committed property or child change of this bar.
    pub fn revision(&self) -> u64 {
        self.inner.revision.get()
    }

    // The plan must belong to this bar, which must be live, unchanged and in its captured
    // ancestry.
    fn admit_plan(&self, plan: &HeaderBarDecorationPlan) -> Result<(), HeaderBarError> {
        let owner = plan.owner.upgrade().ok_or(HeaderBarError::StaleCapture)?;
        if !Rc::ptr_eq(&owner, &self.inner) {
            return Err(HeaderBarError::ForeignCapture);
        }
        self.widget().ensure_live()?;
        let guarded = plan
            .guard
            .as_ref()
            .is_some_and(|guard| guard.check(&self.widget()).is_ok());
        if plan.revision != self.revision() || !guarded {
            return Err(HeaderBarError::StaleCapture);
        }
        Ok(())
    }

    /// Dispatch a planned control through the request signal; icon/menu refuse (external
    /// services).
    pub fn request_decoration_action(
        &self,
        plan: &HeaderBarDecorationPlan,
        index: usize,
    ) -> Result<(), HeaderBarError> {
        self.admit_plan(plan)?;
        let item = *plan
            .items
            .get(index)
            .ok_or(HeaderBarError::MissingDecoration)?;
        let action = item
            .action
            .ok_or(HeaderBarError::DecorationHasNoWindowAction)?;
        self.emit_window_request(action, item.kind == HeaderBarDecorationKind::Maximize)
    }

    /// Capture the current children for explicit provider-driven layout.
    pub fn capture_layout(&self) -> HeaderBarLayoutCapture {
        self.bind_sizing_services();
        let snapshot = self.snapshot();
        let mut latch = crate::widget_object::WidgetChangeLatch::new();
        for body in snapshot.bodies() {
            latch.watch(&body.widget);
        }
        if let Some(builtin) = &snapshot.builtin_title {
            latch.watch(&builtin.sizing.widget_state());
            for label in &builtin.labels {
                latch.watch_label(label);
            }
        }
        HeaderBarLayoutCapture {
            snapshot,
            owner_layout: self.widget().layout_properties(),
            drawable: self.widget().is_effectively_visible(),
            guard: HeaderBarCaptureGuard {
                owner: Rc::downgrade(&self.inner),
                revision: self.revision(),
                ancestry: crate::widget_object::WidgetAncestryGuard::capture(&self.widget()).ok(),
                latch,
            },
        }
    }
}

impl HeaderBar {
    // The detached sizing box takes the bar's effective font map and label services, as GTK's
    // unparented sizing labels use the default screen's; an unbound bar leaves it unchanged.
    fn bind_sizing_services(&self) {
        let Some(sizing) = self
            .inner
            .state
            .borrow()
            .builtin_title
            .as_ref()
            .map(|bundle| bundle.sizing.widget_state())
        else {
            return;
        };
        let widget = self.widget();
        if let Ok(Some(map)) = widget.effective_font_map() {
            let _ = sizing.set_font_map(Some(&map));
        }
        if let Ok(Some(services)) = widget.effective_label_render_services() {
            let _ = sizing.set_label_render_services(Some(services));
        }
    }
}

// Applies stored title texts and subtitle reservation to the builtin labels.
fn sync_builtin(
    bundle: &HeaderBarBuiltinTitle,
    state: &HeaderBarSnapshot,
) -> Result<(), HeaderBarError> {
    let has_text = state
        .subtitle
        .as_deref()
        .is_some_and(|text| !text.is_empty());
    let [title, subtitle, _, sizing_subtitle] = &bundle.labels;
    title.set_text(state.title.as_deref().unwrap_or(""))?;
    subtitle.set_text(state.subtitle.as_deref().unwrap_or(""))?;
    subtitle.widget().set_visible(has_text)?;
    for label in [&bundle.labels[0], &bundle.labels[2]] {
        label.widget().set_visible(true)?;
    }
    sizing_subtitle
        .widget()
        .set_visible(state.has_subtitle || has_text)?;
    Ok(())
}

/// Desired-control plan with its layout source and caller context. It holds its bar weakly
/// with the bar revision and guarded ancestry; requests refuse it once either changed.
pub struct HeaderBarDecorationPlan {
    context: HeaderBarDecorationContext,
    layout_source: HeaderBarDecorationLayoutSource,
    layout: Option<Arc<str>>,
    items: Vec<HeaderBarDecorationItem>,
    owner: Weak<Inner>,
    revision: u64,
    guard: Option<crate::widget_object::WidgetAncestryGuard>,
}

impl HeaderBarDecorationPlan {
    pub const fn context(&self) -> HeaderBarDecorationContext {
        self.context
    }

    pub const fn layout_source(&self) -> HeaderBarDecorationLayoutSource {
        self.layout_source
    }

    pub fn layout(&self) -> Option<&str> {
        self.layout.as_deref()
    }

    pub fn items(&self) -> &[HeaderBarDecorationItem] {
        &self.items
    }
}

fn decoration_items(
    source: &HeaderBarSnapshot,
    layout: Option<&str>,
    context: HeaderBarDecorationContext,
) -> Vec<HeaderBarDecorationItem> {
    let mut items = Vec::new();
    if !source.show_close_button || !context.is_toplevel {
        return items;
    }
    let Some(layout) = layout else {
        return items;
    };
    let mut split = layout.splitn(DECORATION_GROUP_COUNT, ':');
    let groups: [Option<&str>; DECORATION_GROUP_COUNT] = [split.next(), split.next()];
    let rtl = source.direction == WidgetLayoutDirection::RightToLeft;
    for (group_index, group) in groups.into_iter().enumerate() {
        let Some(group) = group.filter(|group| !group.is_empty()) else {
            continue;
        };
        let pack = if group_index == 0 {
            HeaderBarPack::Start
        } else {
            HeaderBarPack::End
        };
        let side = if (pack == HeaderBarPack::Start) != rtl {
            HeaderBarDecorationSide::Left
        } else {
            HeaderBarDecorationSide::Right
        };
        for (token_index, token) in group.split(',').enumerate() {
            let (kind, action) = match token {
                "icon" if context.sovereign && context.window_icon_available => {
                    (HeaderBarDecorationKind::Icon, None)
                }
                "menu"
                    if context.sovereign
                        && context.application_menu_available
                        && !context.shell_shows_application_menu =>
                {
                    (HeaderBarDecorationKind::Menu, None)
                }
                "minimize" if context.sovereign => (
                    HeaderBarDecorationKind::Minimize,
                    Some(WindowControlRequest::Minimize),
                ),
                "maximize" if context.sovereign && context.resizable => (
                    HeaderBarDecorationKind::Maximize,
                    Some(if context.maximized {
                        WindowControlRequest::Restore
                    } else {
                        WindowControlRequest::Maximize
                    }),
                ),
                "close" if context.deletable => (
                    HeaderBarDecorationKind::Close,
                    Some(WindowControlRequest::Close),
                ),
                _ => continue,
            };
            items.push(HeaderBarDecorationItem {
                kind,
                pack,
                side,
                token_index,
                action,
            });
        }
    }
    // Both horizontal GTK boxes inherit RTL: group sides swap and each group's
    // packed children reverse physically. One full reverse preserves both rules.
    if rtl {
        items.reverse();
    }
    items
}

/// Measurement target: the default display or its private sizing box. Requests include child
/// CSS/margins/size groups; any minimum-title-character font hint is caller-supplied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HeaderBarMeasureTarget {
    Body,
    BuiltinDisplay,
    BuiltinSizing,
}

/// Owned query boundary; callbacks run without owner borrows. External content/font/style changes
/// must invalidate the HeaderBar.
#[derive(Clone)]
pub struct HeaderBarMeasureQuery {
    /// Exact body admission (sizing queries use their corresponding display ID).
    pub id: HeaderBarChildId,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    pub target: HeaderBarMeasureTarget,
    pub layout: WidgetLayoutProperties,
    /// Caller-selected direction.
    pub direction: WidgetLayoutDirection,
    /// Minimum title characters for builtin targets; ordinary bodies receive zero.
    pub minimum_title_characters: u32,
}

/// Exact caller-resolved subtree horizontal expansion for every admitted side and
/// center body, including hidden bodies. No automatic subtree/class discovery occurs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarExpand {
    pub id: HeaderBarChildId,
    /// Effective horizontal expansion, after the child's override/subtree policy.
    pub horizontal: bool,
}

/// Class dispatch rectangle, before child-specific base alignment/allocation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeaderBarChildAllocation {
    pub id: HeaderBarChildId,
    pub rectangle: PixelRect,
    pub drawable: bool,
}

/// Original-order geometry. Label painting and child class allocation remain caller operations.
#[derive(Clone, Debug)]
pub struct HeaderBarGeometry {
    /// Caller-resolved gadget content bounds, including parent coordinate origin.
    pub bounds: PixelRect,
    pub children: Vec<HeaderBarChildAllocation>,
    pub center: Option<HeaderBarChildAllocation>,
    pub drawable: bool,
}

/// Children captured for provider-driven layout. Measurement callbacks run outside all
/// borrows.
pub struct HeaderBarLayoutCapture {
    snapshot: HeaderBarSnapshot,
    owner_layout: WidgetLayoutProperties,
    drawable: bool,
    guard: HeaderBarCaptureGuard,
}

// Bar revision and ancestry plus observers on every captured body and builtin title label
// (presentation, visibility, no-show-all, reparenting); they disconnect with the capture.
struct HeaderBarCaptureGuard {
    owner: Weak<Inner>,
    revision: u64,
    ancestry: Option<crate::widget_object::WidgetAncestryGuard>,
    latch: crate::widget_object::WidgetChangeLatch,
}

impl HeaderBarLayoutCapture {
    pub fn snapshot(&self) -> &HeaderBarSnapshot {
        &self.snapshot
    }

    /// Ok while this capture still describes the given bar: same bar, unchanged revision and
    /// ancestry, and no captured body or builtin label changed, even transiently.
    pub fn check_current(&self, bar: &HeaderBar) -> Result<(), HeaderBarError> {
        let guard = &self.guard;
        let owner = guard.owner.upgrade().ok_or(HeaderBarError::StaleCapture)?;
        if !Rc::ptr_eq(&owner, &bar.inner) {
            return Err(HeaderBarError::ForeignCapture);
        }
        bar.widget().ensure_live()?;
        let ancestry = guard
            .ancestry
            .as_ref()
            .is_some_and(|ancestry| ancestry.check(&bar.widget()).is_ok());
        if guard.revision != bar.revision() || !ancestry || guard.latch.is_latched() {
            return Err(HeaderBarError::StaleCapture);
        }
        Ok(())
    }

    /// allocate, admitted only while current before and after its providers run, so callback
    /// policy changes invalidate the stale geometry instead of returning it.
    pub fn allocate_current(
        &self,
        bar: &HeaderBar,
        bounds: PixelRect,
        expansion: &[HeaderBarExpand],
        provider: impl FnMut(&HeaderBarMeasureQuery) -> Result<RequestedSize, HeaderBarError>,
    ) -> Result<HeaderBarGeometry, HeaderBarError> {
        self.check_current(bar)?;
        let geometry = self.allocate(bounds, expansion, provider)?;
        self.check_current(bar)?;
        Ok(geometry)
    }

    /// measure under the same guard as allocate_current.
    pub fn measure_current(
        &self,
        bar: &HeaderBar,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: impl FnMut(&HeaderBarMeasureQuery) -> Result<RequestedSize, HeaderBarError>,
    ) -> Result<WidgetAxisSize, HeaderBarError> {
        self.check_current(bar)?;
        let request = self.measure(axis, for_size, provider)?;
        self.check_current(bar)?;
        Ok(request)
    }

    /// Source unconstrained sum/max or horizontal width-for-height (center spacing counted only
    /// when unconstrained, as GTK). Opposing-axis HFW unsupported.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        mut provider: impl FnMut(&HeaderBarMeasureQuery) -> Result<RequestedSize, HeaderBarError>,
    ) -> Result<WidgetAxisSize, HeaderBarError> {
        if for_size.is_some_and(|size| size > MAX_PIXEL_COUNT) {
            return Err(HeaderBarError::ArithmeticOverflow);
        }
        if axis == WidgetLayoutAxis::Vertical && for_size.is_some() {
            return Err(HeaderBarError::UnsupportedContextualMeasure);
        }
        let (mut minimum, mut natural, mut visible) = (0i64, 0i64, 0i64);
        for child in self
            .snapshot
            .children
            .iter()
            .filter(|child| child.body.visible())
        {
            let target = HeaderBarMeasureTarget::Body;
            let request = self.query(&child.body, target, axis, for_size, &mut provider)?;
            combine(axis, &mut minimum, &mut natural, request)?;
            visible += 1;
        }
        if let Some(center) = self.snapshot.center().filter(|center| center.visible()) {
            let target = if self.snapshot.builtin_title.is_none() {
                HeaderBarMeasureTarget::Body
            } else if for_size.is_some() || axis == WidgetLayoutAxis::Vertical {
                HeaderBarMeasureTarget::BuiltinSizing
            } else {
                HeaderBarMeasureTarget::BuiltinDisplay
            };
            let request = self.query(center, target, axis, None, &mut provider)?;
            combine(axis, &mut minimum, &mut natural, request)?;
            if for_size.is_none() {
                visible += 1;
            }
        }
        if axis == WidgetLayoutAxis::Horizontal {
            let spacing = visible * i64::from(self.snapshot.spacing);
            minimum += spacing;
            natural += spacing;
        }
        let request = WidgetAxisSize {
            minimum: narrow(minimum)?,
            natural: narrow(natural)?,
        };
        Ok(self.owner_layout.adjust_size_request(axis, request)?)
    }

    /// Allocate caller-resolved gadget bounds with GTK natural growth, expansion reserves, title
    /// centering/clamping and RTL. Expansion must list every side and center body exactly once.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        expansion: &[HeaderBarExpand],
        mut provider: impl FnMut(&HeaderBarMeasureQuery) -> Result<RequestedSize, HeaderBarError>,
    ) -> Result<HeaderBarGeometry, HeaderBarError> {
        check_bounds(bounds)?;
        let mut expansions = expansion.to_vec();
        expansions.sort_unstable_by_key(|entry| entry.id);
        if expansions.len() != self.snapshot.bodies().count()
            || expansions.windows(2).any(|pair| pair[0].id == pair[1].id)
            || self.snapshot.bodies().any(|body| {
                expansions
                    .binary_search_by_key(&body.id, |entry| entry.id)
                    .is_err()
            })
        {
            return Err(HeaderBarError::MissingChild);
        }
        let expands = |id| -> bool {
            expansions
                .binary_search_by_key(&id, |entry| entry.id)
                .is_ok_and(|index| expansions[index].horizontal)
        };
        let visible: Vec<&HeaderBarChildSnapshot> = self
            .snapshot
            .children
            .iter()
            .filter(|child| child.body.visible())
            .collect();
        let mut sizes = Vec::with_capacity(visible.len());
        let mut counts = [0i64; 2];
        for child in &visible {
            sizes.push(self.query(
                &child.body,
                HeaderBarMeasureTarget::Body,
                WidgetLayoutAxis::Horizontal,
                Some(bounds.height()),
                &mut provider,
            )?);
            if expands(child.body.id) {
                counts[child.pack.index()] += 1;
            }
        }
        let center = self.snapshot.center().filter(|center| center.visible());
        let title_natural = match center {
            Some(center) => {
                let target = if self.snapshot.builtin_title.is_some() {
                    HeaderBarMeasureTarget::BuiltinDisplay
                } else {
                    HeaderBarMeasureTarget::Body
                };
                let axis = WidgetLayoutAxis::Horizontal;
                let request =
                    self.query(center, target, axis, Some(bounds.height()), &mut provider)?;
                i64::from(request.natural())
            }
            None => 0,
        };
        let spacing = i64::from(self.snapshot.spacing);
        let width = i64::from(bounds.width());
        let mut extra = width - visible.len() as i64 * spacing - title_natural;
        for size in &sizes {
            extra -= i64::from(size.minimum());
        }
        let extra = u32::try_from(extra.max(0)).map_err(|_| HeaderBarError::ArithmeticOverflow)?;
        let mut remaining = i64::from(distribute_natural_allocation(extra, &mut sizes)?);
        let mut side = [0i64; 2];
        for (child, size) in visible.iter().zip(&sizes) {
            side[child.pack.index()] += i64::from(size.minimum()) + spacing;
        }
        let title_expands = center.is_some_and(|center| expands(center.id));
        let mut bonus = [0i64; 2];
        let mut leftovers = [0i64; 2];
        for index in 0..2 {
            let mut free = width / CENTER_EDGES - title_natural / CENTER_EDGES - side[index];
            if free > 0 && counts[index] > 0 {
                remaining -= free;
                if title_expands {
                    free -= free / CENTER_EDGES;
                }
                side[index] += free;
                bonus[index] = free / counts[index];
                leftovers[index] = free % counts[index];
            }
        }
        let mut children = Vec::with_capacity(visible.len());
        let mut positions = [0i64, width];
        for (child, size) in visible.iter().zip(&sizes) {
            let index = child.pack.index();
            let mut child_width = i64::from(size.minimum());
            if expands(child.body.id) {
                child_width += bonus[index];
                if leftovers[index] > 0 {
                    child_width += 1;
                    leftovers[index] -= 1;
                }
            }
            let x = if index == 0 {
                let x = positions[index];
                positions[index] += child_width + spacing;
                x
            } else {
                positions[index] -= child_width;
                let x = positions[index];
                positions[index] -= spacing;
                x
            };
            children.push(HeaderBarChildAllocation {
                id: child.body.id,
                rectangle: self.rectangle(bounds, x, child_width)?,
                drawable: child.body.widget.is_effectively_visible(),
            });
        }
        let center = match center {
            Some(center) => {
                let mut title_width = (width - side[0] - side[1]).min(title_natural);
                if title_width < 0 {
                    return Err(HeaderBarError::InsufficientSpace);
                }
                let mut x = (width - title_width) / CENTER_EDGES;
                if title_expands && remaining > 0 {
                    title_width += remaining;
                    x -= remaining / CENTER_EDGES;
                }
                if side[0] > x {
                    x = side[0];
                } else if width - side[1] < x + title_width {
                    x = width - side[1] - title_width;
                }
                if x < side[0] || x + title_width > width - side[1] {
                    return Err(HeaderBarError::InsufficientSpace);
                }
                Some(HeaderBarChildAllocation {
                    id: center.id,
                    rectangle: self.rectangle(bounds, x, title_width)?,
                    drawable: center.widget.is_effectively_visible(),
                })
            }
            None if side[0] + side[1] > width => return Err(HeaderBarError::InsufficientSpace),
            None => None,
        };
        Ok(HeaderBarGeometry {
            bounds,
            children,
            center,
            drawable: self.drawable,
        })
    }

    fn query(
        &self,
        body: &HeaderBarBodySnapshot,
        target: HeaderBarMeasureTarget,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&HeaderBarMeasureQuery) -> Result<RequestedSize, HeaderBarError>,
    ) -> Result<RequestedSize, HeaderBarError> {
        let object = match (target, &self.snapshot.builtin_title) {
            (HeaderBarMeasureTarget::BuiltinSizing, Some(bundle)) => &bundle.sizing,
            (HeaderBarMeasureTarget::BuiltinSizing, None) => {
                return Err(HeaderBarError::MissingChild);
            }
            _ => &body.object,
        };
        provider(&HeaderBarMeasureQuery {
            id: body.id,
            object: object.downgrade(),
            axis,
            for_size,
            target,
            layout: object.widget_state().layout_properties(),
            direction: self.snapshot.direction,
            minimum_title_characters: if target == HeaderBarMeasureTarget::Body {
                0
            } else {
                HEADER_BAR_MIN_TITLE_CHARACTERS
            },
        })
    }

    fn rectangle(
        &self,
        bounds: PixelRect,
        mut x: i64,
        width: i64,
    ) -> Result<PixelRect, HeaderBarError> {
        if width < 0 || x < 0 || x + width > i64::from(bounds.width()) {
            return Err(HeaderBarError::InsufficientSpace);
        }
        if self.snapshot.direction == WidgetLayoutDirection::RightToLeft {
            x = i64::from(bounds.width()) - x - width;
        }
        let rectangle = PixelRect::new(
            bounds
                .x()
                .checked_add(x)
                .ok_or(HeaderBarError::ArithmeticOverflow)?,
            bounds.y(),
            u32::try_from(width).map_err(|_| HeaderBarError::ArithmeticOverflow)?,
            bounds.height(),
        )?;
        check_bounds(rectangle)?;
        Ok(rectangle)
    }
}

fn combine(
    axis: WidgetLayoutAxis,
    minimum: &mut i64,
    natural: &mut i64,
    request: RequestedSize,
) -> Result<(), HeaderBarError> {
    if axis == WidgetLayoutAxis::Horizontal {
        *minimum += i64::from(request.minimum());
        *natural += i64::from(request.natural());
    } else {
        *minimum = (*minimum).max(i64::from(request.minimum()));
        *natural = (*natural).max(i64::from(request.natural()));
    }
    Ok(())
}

fn narrow(value: i64) -> Result<i32, HeaderBarError> {
    i32::try_from(value).map_err(|_| HeaderBarError::ArithmeticOverflow)
}

fn check_bounds(bounds: PixelRect) -> Result<(), HeaderBarError> {
    if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
        return Err(HeaderBarError::ArithmeticOverflow);
    }
    narrow(bounds.x())?;
    narrow(bounds.y())?;
    narrow(bounds.right())?;
    narrow(bounds.bottom())?;
    Ok(())
}

impl HeaderBar {
    fn internal_control(&self, widget: &WidgetState) -> bool {
        self.inner
            .title_boxes
            .borrow()
            .iter()
            .any(|side| side.body.widget().shares_state_with(widget))
    }

    /// The generated Button controls (minimize, maximize and close) with their plan items.
    pub fn window_controls(&self) -> Vec<(HeaderBarDecorationItem, Button)> {
        self.inner
            .controls
            .borrow()
            .iter()
            .filter_map(|control| {
                let button = control.widget.downcast_ref::<Button>()?.clone();
                Some((control.item, button))
            })
            .collect()
    }

    /// Every generated title control (window icon Image, application MenuButton and Buttons).
    pub fn window_control_widgets(&self) -> Vec<(HeaderBarDecorationItem, OwnedWidget)> {
        self.inner
            .controls
            .borrow()
            .iter()
            .map(|control| (control.item, control.widget.clone()))
            .collect()
    }

    /// Catalogs for the gtk30 accessible names of generated title controls.
    pub fn set_translation_context(&self, translations: &crate::localization::TranslationContext) {
        self.inner.translations.replace(translations.clone());
        self.inner.control_source.replace(None);
    }

    fn translate(&self, message: &str) -> Result<String, HeaderBarError> {
        self.inner
            .translations
            .borrow()
            .translate(
                Some(crate::localization::GTK_COMPAT_TRANSLATION_DOMAIN),
                message,
            )
            .map_err(provider_error)
    }

    // GTK separator rule: a side separator shows while a visible packed child shares its side.
    fn update_separator_visibility(&self) {
        let visible = |pack| {
            self.inner.state.borrow().children.iter().any(|child| {
                child.pack == pack
                    && !self.internal_control(&child.body.widget)
                    && child.body.widget.is_visible()
            })
        };
        let sides: Vec<_> = self
            .inner
            .title_boxes
            .borrow()
            .iter()
            .map(|side| (side.pack, side.separator.widget()))
            .collect();
        for (pack, separator) in sides {
            let _ = separator.set_visible(visible(pack));
        }
    }

    /// _gtk_header_bar_update_window_buttons: controls stay as they are outside a toplevel Window;
    /// inside one they follow its policy and maximized state and the decoration layout.
    pub fn update_window_buttons(&self) -> Result<(), HeaderBarError> {
        let Some(window) = self.widget().containing_window()? else {
            return Ok(());
        };
        let context = HeaderBarDecorationContext {
            is_toplevel: true,
            sovereign: !window.get_modal()
                && window.transient_for().is_none()
                && window.requested_type_hint() == crate::gdk_window::GdkWindowTypeHint::Normal,
            resizable: window.resizable(),
            deletable: window.deletable(),
            maximized: window.is_maximized(),
            window_icon_available: false,
            application_menu_available: false,
            shell_shows_application_menu: false,
        };
        let layout = self.decoration_layout_setting()?;
        self.synchronize_window_controls(context, Some(&layout))
    }

    fn decoration_layout_setting(&self) -> Result<String, HeaderBarError> {
        let value = match self.widget().bound_settings()? {
            Some(settings) => settings.get(DECORATION_LAYOUT_SETTING).ok(),
            None => None,
        };
        Ok(match value {
            Some(crate::settings::SettingValue::Text(value)) => {
                value.as_deref().unwrap_or("").to_owned()
            }
            _ => DEFAULT_DECORATION_LAYOUT_SETTING.to_owned(),
        })
    }

    /// GTK hierarchy-changed: moves the window observers to the new toplevel Window, then
    /// updates the title controls.
    fn toplevel_changed(&self) -> Result<(), HeaderBarError> {
        let old = self.inner.window_hook.borrow_mut().take();
        if let Some(hook) = old {
            hook.release();
        }
        if let Some(window) = self.widget().containing_window()? {
            let weak = self.downgrade();
            let notify = window.widget().connect_notify(None, move |event| {
                let Some(bar) = weak.upgrade() else {
                    return;
                };
                let titlebar_policy =
                    TITLEBAR_WINDOW_PROPERTIES.contains(&event.name) && bar.is_window_titlebar();
                if event.name == WINDOW_STATE_PROPERTY || titlebar_policy {
                    let _ = bar.update_window_buttons();
                }
            });
            let weak = self.downgrade();
            let changed = window.connect_changed(move |change| {
                use crate::window::WindowChangeKind;
                let policy = matches!(
                    change.kind,
                    WindowChangeKind::Resizable | WindowChangeKind::Deletable
                );
                let bar = weak
                    .upgrade()
                    .filter(|bar| policy && bar.is_window_titlebar());
                if let Some(bar) = bar {
                    let _ = bar.update_window_buttons();
                }
            });
            self.inner.window_hook.replace(Some(HeaderBarWindowHook {
                window: window.downgrade(),
                notify,
                changed,
            }));
        }
        self.update_window_buttons()
    }

    fn is_window_titlebar(&self) -> bool {
        let window = self.widget().containing_window().ok().flatten();
        window.is_some_and(|window| {
            let snapshot = window.snapshot();
            let titlebar = snapshot.titlebar.as_ref();
            titlebar.is_some_and(|child| child.widget.shares_state_with(&self.widget()))
        })
    }

    /// GTK update_window_buttons on plan or icon change: per layout group an outermost box of icon
    /// Image, app MenuButton and symbolic Buttons; the containing Window supplies icon and menu.
    pub fn synchronize_window_controls(
        &self,
        context: HeaderBarDecorationContext,
        fallback: Option<&str>,
    ) -> Result<(), HeaderBarError> {
        self.set_direction(self.widget().direction());
        let window = self.widget().containing_window()?;
        let mut context = context;
        let icon_source = window
            .as_ref()
            .map_or(HeaderBarIconSource::Missing, window_icon_source);
        let menu = window
            .as_ref()
            .and_then(crate::window::Window::get_application)
            .and_then(|application| application.get_app_menu());
        context.window_icon_available |= window
            .as_ref()
            .map(|window| window_icon_pixels(window, &icon_source, TITLE_ICON_PIXEL_SIZE))
            .transpose()?
            .flatten()
            .is_some();
        context.application_menu_available |= menu.is_some();
        context.shell_shows_application_menu |= self.shell_shows_app_menu()?;
        let plan = self.capture_decorations(context, fallback);
        let source = (plan.items.clone(), icon_source.clone());
        let current = self.inner.control_source.borrow().as_ref() == Some(&source)
            && self.inner.title_boxes.borrow().iter().all(|side| {
                let widget = side.body.widget();
                !widget.is_destroyed()
                    && self
                        .inner
                        .state
                        .borrow()
                        .children
                        .iter()
                        .any(|child| child.body.widget.shares_state_with(&widget))
            });
        if current {
            return Ok(());
        }
        self.clear_window_controls()?;
        self.inner.control_source.replace(Some(source));
        let spacing =
            i16::try_from(self.spacing()).map_err(|_| HeaderBarError::ArithmeticOverflow)?;
        for (group, pack) in [HeaderBarPack::Start, HeaderBarPack::End]
            .into_iter()
            .enumerate()
        {
            let mut items: Vec<_> = plan
                .items
                .iter()
                .copied()
                .filter(|item| item.pack == pack)
                .collect();
            items.sort_by_key(|item| item.token_index);
            let body = WidgetBox::new(BoxOrientation::Horizontal, spacing);
            let context_class = if group == 0 { "left" } else { "right" };
            add_style_class(&body.widget(), context_class)?;
            let separator = crate::separator::Separator::new(BoxOrientation::Vertical);
            separator.widget().set_no_show_all(true)?;
            add_style_class(&separator.widget(), TITLE_BUTTON_CLASS)?;
            let mut count = 0;
            for item in items {
                let Some(widget) =
                    self.title_control(item, window.as_ref(), &icon_source, menu.as_ref())?
                else {
                    continue;
                };
                body.pack_start(widget.clone(), false, false, 0)?;
                self.inner
                    .controls
                    .borrow_mut()
                    .push(HeaderBarControl { item, widget });
                count += 1;
            }
            if count == 0 {
                body.widget().destroy();
                continue;
            }
            let separator_object = OwnedWidget::new(separator.clone());
            if pack == HeaderBarPack::Start {
                body.pack_end(separator_object, false, false, 0)?;
            } else {
                body.pack_start(separator_object, false, false, 0)?;
                let first = body.snapshot().children.last().map(|child| child.id);
                if let Some(first) = first {
                    body.reorder_child(first, 0)?;
                }
            }
            body.widget().set_visible(true)?;
            self.inner.title_boxes.borrow_mut().push(HeaderBarTitleBox {
                pack,
                body: body.clone(),
                separator,
            });
            let id = self.pack(&OwnedWidget::new(body), pack)?;
            self.reorder_child(id, 0)?;
        }
        self.update_separator_visibility();
        Ok(())
    }

    /// _gtk_header_bar_shows_app_menu: the window controls include the application menu.
    pub(crate) fn shows_app_menu(&self) -> bool {
        let controls = self.inner.controls.borrow();
        controls
            .iter()
            .any(|control| control.item.kind == HeaderBarDecorationKind::Menu)
    }

    fn shell_shows_app_menu(&self) -> Result<bool, HeaderBarError> {
        let Some(settings) = self.widget().bound_settings()? else {
            return Ok(false);
        };
        Ok(matches!(
            settings.get(SHELL_SHOWS_APP_MENU_SETTING),
            Ok(crate::settings::SettingValue::Boolean(true))
        ))
    }

    fn clear_window_controls(&self) -> Result<(), HeaderBarError> {
        self.inner.controls.borrow_mut().clear();
        let old = std::mem::take(&mut *self.inner.title_boxes.borrow_mut());
        for side in old.into_iter().rev() {
            let widget = side.body.widget();
            let child = self
                .inner
                .state
                .borrow()
                .children
                .iter()
                .find(|child| child.body.widget.shares_state_with(&widget))
                .map(|child| child.body.id);
            if let Some(child) = child {
                self.remove(child)?;
            }
            widget.destroy();
        }
        Ok(())
    }

    // One GTK title control for a plan item; icon items without window icon pixels are omitted.
    fn title_control(
        &self,
        item: HeaderBarDecorationItem,
        window: Option<&crate::window::Window>,
        icon_source: &HeaderBarIconSource,
        menu: Option<&crate::application::ApplicationMenu>,
    ) -> Result<Option<OwnedWidget>, HeaderBarError> {
        let icon = |size| {
            window
                .map(|window| window_icon_pixels(window, icon_source, size))
                .transpose()
                .map(Option::flatten)
        };
        let widget = match item.kind {
            HeaderBarDecorationKind::Icon => {
                let Some(pixels) = icon(TITLE_ICON_PIXEL_SIZE)? else {
                    return Ok(None);
                };
                let image = crate::image::Image::new_from_pixels(pixels);
                let widget = image.widget();
                widget.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
                add_style_class(&widget, TITLE_BUTTON_CLASS)?;
                add_style_class(&widget, "icon")?;
                let size = TITLE_ICON_PIXEL_SIZE as i32;
                widget.set_size_request(size, size)?;
                widget.set_visible(true)?;
                OwnedWidget::new(image)
            }
            HeaderBarDecorationKind::Menu => {
                let button = crate::menu_button::MenuButton::new();
                let widget = button.widget();
                widget.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
                button.set_menu_model(menu).map_err(provider_error)?;
                button.set_use_popover(true).map_err(provider_error)?;
                add_style_class(&widget, TITLE_BUTTON_CLASS)?;
                add_style_class(&widget, "appmenu")?;
                let image = match icon(TITLE_MENU_ICON_PIXEL_SIZE)? {
                    Some(pixels) => crate::image::Image::new_from_pixels(pixels),
                    None => named_menu_image(TITLE_MENU_FALLBACK_ICON)?,
                };
                image.widget().set_visible(true)?;
                button.body().button().set_image(Some(&image))?;
                widget.set_can_focus(false)?;
                widget.set_visible(true)?;
                self.set_accessible_name(&widget, "Application menu")?;
                OwnedWidget::new(button)
            }
            kind => {
                let action = item
                    .action
                    .ok_or(HeaderBarError::DecorationHasNoWindowAction)?;
                let (class, icon, name) = match action {
                    WindowControlRequest::Minimize => {
                        ("minimize", "window-minimize-symbolic", "Minimize")
                    }
                    WindowControlRequest::Maximize => {
                        ("maximize", "window-maximize-symbolic", "Maximize")
                    }
                    WindowControlRequest::Restore => {
                        ("maximize", "window-restore-symbolic", "Restore")
                    }
                    WindowControlRequest::Close => ("close", "window-close-symbolic", "Close"),
                };
                let button = Button::new_empty();
                let image = named_menu_image(icon)?;
                image.set_use_fallback(true).map_err(provider_error)?;
                image.widget().set_visible(true)?;
                button.set_image(Some(&image))?;
                let widget = button.widget();
                widget.set_alignment(WidgetLayoutAxis::Vertical, WidgetAlignment::Center)?;
                add_style_class(&widget, TITLE_BUTTON_CLASS)?;
                add_style_class(&widget, class)?;
                widget.set_can_focus(false)?;
                widget.set_visible(true)?;
                self.set_accessible_name(&widget, name)?;
                let weak = self.downgrade();
                let source = widget.downgrade();
                button.connect_clicked(move |_| {
                    let (Some(bar), Some(widget)) = (weak.upgrade(), source.upgrade()) else {
                        return;
                    };
                    let owned =
                        bar.inner.controls.borrow().iter().any(|control| {
                            control.widget.widget_state().shares_state_with(&widget)
                        });
                    if owned {
                        let maximize = kind == HeaderBarDecorationKind::Maximize;
                        let _ = bar.emit_window_request(action, maximize);
                    }
                })?;
                OwnedWidget::new(button)
            }
        };
        Ok(Some(widget))
    }

    fn set_accessible_name(&self, widget: &WidgetState, name: &str) -> Result<(), HeaderBarError> {
        let name = self.translate(name)?;
        widget
            .get_accessible()
            .map_err(provider_error)?
            .set_name(Some(&name));
        Ok(())
    }

    // Measures and allocates the real children from their widget classes.
    fn allocate_widget_children(
        &self,
        bounds: crate::geometry::GdkRectangle,
    ) -> Result<(), HeaderBarError> {
        let capture = self.capture_layout();
        let mut expansion = Vec::new();
        for body in capture.snapshot.bodies() {
            let horizontal = body
                .widget
                .compute_expand(WidgetLayoutAxis::Horizontal)
                .map_err(provider_error)?;
            expansion.push(HeaderBarExpand {
                id: body.id,
                horizontal,
            });
        }
        let overflow = |_| HeaderBarError::ArithmeticOverflow;
        let bounds = PixelRect::new(
            i64::from(bounds.x),
            i64::from(bounds.y),
            u32::try_from(bounds.width).map_err(overflow)?,
            u32::try_from(bounds.height).map_err(overflow)?,
        )?;
        let geometry = capture.allocate(bounds, &expansion, header_bar_widget_request)?;
        for slot in geometry.children.iter().chain(geometry.center.iter()) {
            let body = capture
                .snapshot
                .bodies()
                .find(|body| body.id == slot.id)
                .ok_or(HeaderBarError::MissingChild)?;
            let rect = slot.rectangle;
            body.widget
                .size_allocate(crate::geometry::GdkRectangle {
                    x: i32::try_from(rect.x()).map_err(overflow)?,
                    y: i32::try_from(rect.y()).map_err(overflow)?,
                    width: i32::try_from(rect.width()).map_err(overflow)?,
                    height: i32::try_from(rect.height()).map_err(overflow)?,
                })
                .map_err(provider_error)?;
        }
        Ok(())
    }
}

struct HeaderBarWidgetClass(RefCell<Weak<Inner>>);

impl HeaderBarWidgetClass {
    fn owner(&self) -> Option<HeaderBar> {
        self.0.borrow().upgrade().map(|inner| HeaderBar { inner })
    }

    // Measurement failures fall back to an empty request, as class callbacks cannot fail.
    fn measure(&self, axis: WidgetLayoutAxis, constraint: i32) -> WidgetAxisSize {
        let result = self.owner().and_then(|owner| {
            let mut capture = owner.capture_layout();
            // The public Widget request wrapper applies this owner's adjustment.
            capture.owner_layout = WidgetLayoutProperties::default();
            let constraint = u32::try_from(constraint).ok();
            capture
                .measure(axis, constraint, header_bar_widget_request)
                .ok()
        });
        result.unwrap_or(WidgetAxisSize {
            minimum: 0,
            natural: 0,
        })
    }
}

impl crate::widget::WidgetClass for HeaderBarWidgetClass {
    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::WidthForHeight
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        widget.set_allocation(allocation)?;
        let owner = self
            .owner()
            .ok_or(crate::widget::WidgetClassError::InvalidRequest)?;
        owner
            .allocate_widget_children(allocation)
            .map_err(|_| crate::widget::WidgetClassError::InvalidRequest)
    }

    fn direction_changed(&self, _widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(owner) = self.owner() {
            owner.set_direction(owner.widget().direction());
            let _ = owner.update_window_buttons();
        }
    }

    fn hierarchy_changed(&self, _event: &crate::widget::WidgetParentEvent) {
        if let Some(owner) = self.owner() {
            let _ = owner.toplevel_changed();
        }
    }
}

fn header_bar_widget_request(
    query: &HeaderBarMeasureQuery,
) -> Result<RequestedSize, HeaderBarError> {
    let object = query.object.upgrade().ok_or(HeaderBarError::MissingChild)?;
    let widget = object.widget_state();
    let size = match (query.axis, query.for_size) {
        (WidgetLayoutAxis::Horizontal, None) => widget.get_preferred_width(),
        (WidgetLayoutAxis::Vertical, None) => widget.get_preferred_height(),
        (WidgetLayoutAxis::Horizontal, Some(size)) => {
            widget.get_preferred_width_for_height(size as i32)
        }
        (WidgetLayoutAxis::Vertical, Some(size)) => {
            widget.get_preferred_height_for_width(size as i32)
        }
    }
    .map_err(provider_error)?;
    let overflow = |_| HeaderBarError::ArithmeticOverflow;
    Ok(RequestedSize::new(
        u32::try_from(size.minimum).map_err(overflow)?,
        u32::try_from(size.natural).map_err(overflow)?,
    )?)
}

fn add_style_class(widget: &WidgetState, class: &str) -> Result<(), HeaderBarError> {
    widget
        .get_style_context()
        .map_err(provider_error)?
        .add_class(class)
        .map_err(provider_error)
}

fn named_menu_image(name: &str) -> Result<crate::image::Image, HeaderBarError> {
    crate::image::Image::new_from_named_resource(name, crate::icon_set::IconSize::MENU, None)
        .map_err(provider_error)
}

// GTK gtk_window_get_icon_for_size inputs: icon name, icon list, then the default name or list.
fn window_icon_source(window: &crate::window::Window) -> HeaderBarIconSource {
    use crate::window::WindowIconSource;
    if let Some(name) = window.get_icon_name() {
        return HeaderBarIconSource::Name(name);
    }
    let list = window.get_icon_list();
    if !list.is_empty() {
        return HeaderBarIconSource::Pixels(list);
    }
    match window.environment().default_icon_source() {
        WindowIconSource::Name(name) => HeaderBarIconSource::Name(name),
        WindowIconSource::Pixels(list) if !list.is_empty() => HeaderBarIconSource::Pixels(list),
        _ => HeaderBarIconSource::Missing,
    }
}

// Named icons load from the window's theme at the forced size; a theme miss gives no icon. Lists
// follow GTK icon_from_list, which tests only the first image and scales it bilinearly when wider.
fn window_icon_pixels(
    window: &crate::window::Window,
    source: &HeaderBarIconSource,
    size: u32,
) -> Result<Option<Arc<crate::image::ImagePixels>>, HeaderBarError> {
    match source {
        HeaderBarIconSource::Missing => Ok(None),
        HeaderBarIconSource::Name(name) => {
            let flags = crate::icon_theme::IconLookupFlags {
                force_size: true,
                ..Default::default()
            };
            Ok(window
                .environment()
                .icon_theme()
                .load_icon(name, size, flags)
                .ok())
        }
        HeaderBarIconSource::Pixels(list) => {
            let first = &list[0];
            if first.dimensions().width() <= size {
                return Ok(Some(first.clone()));
            }
            scale_icon_pixels(first, size).map(|pixels| Some(Arc::new(pixels)))
        }
    }
}

// Bilinear resampling to size x size with alpha-weighted color, as gdk_pixbuf_scale_simple.
fn scale_icon_pixels(
    source: &crate::image::ImagePixels,
    size: u32,
) -> Result<crate::image::ImagePixels, HeaderBarError> {
    use crate::surface::{CpuSurface, RgbaPixel};
    let dimensions = source.dimensions();
    let target = crate::geometry::PixelDimensions::new(size, size)?;
    let transparent = RgbaPixel {
        red: 0,
        green: 0,
        blue: 0,
        alpha: 0,
    };
    let mut surface = CpuSurface::new(target, transparent).map_err(provider_error)?;
    let axis = |position: u32, extent: u32| {
        let scaled = (f64::from(position) + 0.5) * f64::from(extent) / f64::from(size) - 0.5;
        let coordinate = scaled.clamp(0.0, f64::from(extent - 1));
        let low = coordinate.floor() as u32;
        (low, (low + 1).min(extent - 1), coordinate - f64::from(low))
    };
    for y in 0..size {
        let (y0, y1, fy) = axis(y, dimensions.height());
        for x in 0..size {
            let (x0, x1, fx) = axis(x, dimensions.width());
            let mut alpha = 0.0;
            let mut color = [0.0; 3];
            for (sx, sy, weight) in [
                (x0, y0, (1.0 - fx) * (1.0 - fy)),
                (x1, y0, fx * (1.0 - fy)),
                (x0, y1, (1.0 - fx) * fy),
                (x1, y1, fx * fy),
            ] {
                let pixel = source
                    .surface()
                    .pixel(sx, sy)
                    .ok_or(HeaderBarError::ArithmeticOverflow)?;
                let weighted = weight * f64::from(pixel.alpha);
                alpha += weighted;
                for (total, channel) in color.iter_mut().zip([pixel.red, pixel.green, pixel.blue]) {
                    *total += weighted * f64::from(channel);
                }
            }
            let channel = |total: f64| {
                if alpha == 0.0 {
                    0
                } else {
                    (total / alpha).round().clamp(0.0, f64::from(u8::MAX)) as u8
                }
            };
            let pixel = RgbaPixel {
                red: channel(color[0]),
                green: channel(color[1]),
                blue: channel(color[2]),
                alpha: alpha.round().clamp(0.0, f64::from(u8::MAX)) as u8,
            };
            surface.set_pixel(x, y, pixel).map_err(provider_error)?;
        }
    }
    Ok(crate::image::ImagePixels::new(surface, source.profile()))
}
