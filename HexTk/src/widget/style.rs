//! Module: hex_toolkit::widget::style
//! Purpose: WidgetState style classes, CSS nodes, style contexts, text context and layout.
//! Created: 2026-10-05
//! Architecture: Style classes and CSS order feed style_context; text contexts and layouts
//! connect fonts and render services to label and button text.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

/// An application owns one default-direction domain and binds its widgets; the registry is weak.
/// Default changes publish real state/CSS and resize transitions.
#[derive(Clone)]
pub struct WidgetDirectionDefaults(Rc<WidgetDirectionDomain>);

struct WidgetDirectionDomain {
    value: Cell<crate::widget_layout::WidgetLayoutDirection>,
    widgets: RefCell<Vec<WeakWidgetState>>,
}

impl Default for WidgetDirectionDefaults {
    fn default() -> Self {
        Self::new(crate::widget_layout::WidgetLayoutDirection::LeftToRight)
    }
}

impl WidgetDirectionDefaults {
    pub fn new(value: crate::widget_layout::WidgetLayoutDirection) -> Self {
        Self(Rc::new(WidgetDirectionDomain {
            value: Cell::new(value),
            widgets: RefCell::new(Vec::new()),
        }))
    }

    pub fn get_default_direction(&self) -> crate::widget_layout::WidgetLayoutDirection {
        self.0.value.get()
    }

    pub(crate) fn shares_domain(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn new_widget(&self) -> Result<WidgetState, WidgetError> {
        let widget = WidgetState::new();
        widget.bind_direction_defaults(Some(self))?;
        Ok(widget)
    }

    fn admits(&self, widget: &WidgetState) -> bool {
        widget
            .inner
            .direction_defaults
            .borrow()
            .as_ref()
            .is_some_and(|domain| domain.shares_domain(self))
    }

    fn admit(&self, widget: &WidgetState) {
        let mut widgets = self.0.widgets.borrow_mut();
        widgets.retain(|entry| {
            entry.upgrade().is_some_and(|bound| {
                !bound.is_destroyed() && (bound.shares_state_with(widget) || self.admits(&bound))
            })
        });
        if !widgets
            .iter()
            .filter_map(WeakWidgetState::upgrade)
            .any(|entry| entry.shares_state_with(widget))
        {
            widgets.push(widget.downgrade());
        }
    }

    pub fn set_default_direction(
        &self,
        direction: crate::widget_layout::WidgetLayoutDirection,
    ) -> Result<(), WidgetError> {
        let previous = self.0.value.replace(direction);
        if previous == direction {
            return Ok(());
        }
        let widgets: Vec<_> = self
            .0
            .widgets
            .borrow()
            .iter()
            .filter_map(WeakWidgetState::upgrade)
            .collect();
        for widget in widgets {
            if widget.is_destroyed()
                || !self.admits(&widget)
                || widget.inner.direction.get().is_some()
            {
                continue;
            }
            widget.bump_layout_revision();
            let flags = widget.get_state_flags();
            widget.emit_direction_transition(previous, flags)?;
        }
        Ok(())
    }
}

impl WidgetState {
    pub fn direction(&self) -> crate::widget_layout::WidgetLayoutDirection {
        self.inner.direction.get().unwrap_or_else(|| {
            self.inner.direction_defaults.borrow().as_ref().map_or(
                crate::widget_layout::WidgetLayoutDirection::LeftToRight,
                WidgetDirectionDefaults::get_default_direction,
            )
        })
    }

    pub fn bind_direction_defaults(
        &self,
        defaults: Option<&WidgetDirectionDefaults>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let same = match (self.inner.direction_defaults.borrow().as_ref(), defaults) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_domain(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        if let Some(defaults) = defaults {
            defaults.admit(self);
        }
        let previous = self.direction();
        let flags = self.get_state_flags();
        self.bump_layout_revision();
        *self.inner.direction_defaults.borrow_mut() = defaults.cloned();
        self.emit_direction_transition(previous, flags)
    }

    pub fn set_direction(
        &self,
        direction: Option<crate::widget_layout::WidgetLayoutDirection>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.inner.direction.get() == direction {
            return Ok(());
        }
        let previous = self.direction();
        let flags = self.get_state_flags();
        self.bump_layout_revision();
        self.inner.direction.set(direction);
        self.emit_direction_transition(previous, flags)
    }

    fn emit_direction_transition(
        &self,
        previous: crate::widget_layout::WidgetLayoutDirection,
        flags: WidgetStateFlags,
    ) -> Result<(), WidgetError> {
        let current = self.direction();
        if previous == current {
            return Ok(());
        }
        let (set, unset) = if current == crate::widget_layout::WidgetLayoutDirection::LeftToRight {
            (WidgetStateFlags::DIR_LTR.0, WidgetStateFlags::DIR_RTL.0)
        } else {
            (WidgetStateFlags::DIR_RTL.0, WidgetStateFlags::DIR_LTR.0)
        };
        self.update_local_state_flags(flags, set, unset)?;
        self.refresh_cached_text_context()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        self.inner.class.direction_changed(self, previous);
        self.inner
            .direction_changed
            .emit(&PropertyChange { previous, current });
        let properties = self.layout_properties();
        self.inner
            .changed
            .emit(&WidgetChange::Layout(PropertyChange {
                previous: properties,
                current: properties,
            }));
        Ok(())
    }

    pub fn connect_direction_changed(
        &self,
        callback: impl Fn(&PropertyChange<crate::widget_layout::WidgetLayoutDirection>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.direction_changed.connect(callback))
    }

    pub fn disconnect_direction_changed(&self, handler: HandlerId) -> bool {
        self.inner.direction_changed.disconnect(handler)
    }
}

const WIDGET_ORIENTATION_HORIZONTAL_CLASS: &str = "horizontal";
const WIDGET_ORIENTATION_VERTICAL_CLASS: &str = "vertical";

/// Owning controls share root orientation styling without storing a second value.
pub(crate) struct WidgetOrientationStyle;

impl WidgetOrientationStyle {
    pub(crate) fn new() -> Self {
        Self
    }

    // source_current reports whether the owner still has this orientation; a newer
    // synchronization applies its own classes, so a stale one stops.
    pub(crate) fn synchronize(
        &self,
        widget: &WidgetState,
        orientation: BoxOrientation,
        source_current: impl Fn() -> bool,
    ) -> Result<(), WidgetStyleError> {
        let (class, other) = match orientation {
            BoxOrientation::Horizontal => (
                WIDGET_ORIENTATION_HORIZONTAL_CLASS,
                WIDGET_ORIENTATION_VERTICAL_CLASS,
            ),
            BoxOrientation::Vertical => (
                WIDGET_ORIENTATION_VERTICAL_CLASS,
                WIDGET_ORIENTATION_HORIZONTAL_CLASS,
            ),
        };
        let context = widget.get_style_context()?;
        context.remove_class(other);
        if !source_current() {
            return Err(WidgetStyleError::Stale);
        }
        context.add_class(class)?;
        Ok(())
    }
}

#[derive(Debug)]
pub enum WidgetStyleError {
    Widget(WidgetError),
    Native(Box<WidgetNativeError>),
    Context(crate::style_context::StyleContextError),
    Value(crate::style_values::StyleValueError),
    Path(crate::widget_path::WidgetPathError),
    ClassFrozen,
    Stale,
    RcStyle(String),
    Container(Box<crate::container::ContainerError>),
    ScreenText(crate::gdk_desktop::GdkScreenTextError),
    TextContext(Rc<WidgetTextContextError>),
    Icon(Box<crate::icon_set::IconRenderError>),
}

impl std::fmt::Display for WidgetStyleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "widget style: {self:?}")
    }
}

impl std::error::Error for WidgetStyleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Native(error) => Some(error.as_ref()),
            Self::Context(error) => Some(error),
            Self::Value(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::Container(error) => Some(error.as_ref()),
            Self::ScreenText(error) => Some(error),
            Self::TextContext(error) => Some(error.as_ref()),
            Self::Icon(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for WidgetStyleError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetNativeError> for WidgetStyleError {
    fn from(error: WidgetNativeError) -> Self {
        Self::Native(Box::new(error))
    }
}

impl From<crate::style_context::StyleContextError> for WidgetStyleError {
    fn from(error: crate::style_context::StyleContextError) -> Self {
        Self::Context(error)
    }
}

impl From<crate::style_values::StyleValueError> for WidgetStyleError {
    fn from(error: crate::style_values::StyleValueError) -> Self {
        Self::Value(error)
    }
}

impl From<crate::widget_path::WidgetPathError> for WidgetStyleError {
    fn from(error: crate::widget_path::WidgetPathError) -> Self {
        Self::Path(error)
    }
}

/// Application-owned class metadata shares inherited property specifications and
/// path type identities. Setup finishes before the first instance uses the class.
#[derive(Clone)]
pub struct WidgetStyleClass(pub(super) Rc<WidgetStyleClassInner>);

pub(super) struct WidgetStyleClassInner {
    pub(super) parent: Option<WidgetStyleClass>,
    pub(super) type_: crate::widget_path::WidgetPathType,
    pub(super) css_name: RefCell<String>,
    pub(super) registry: crate::style_values::StylePropertyRegistry,
    pub(super) frozen: Cell<bool>,
    /// Set once an instance uses the class; GTK's later CSS renames reach only new instances,
    /// so a used class keeps its name (a subclass alone does not stop a rename).
    pub(super) instantiated: Cell<bool>,
    pub(super) accessible_type: RefCell<crate::accessibility::AccessibleType>,
    pub(super) accessible_role: Cell<crate::accessibility::AccessibleRole>,
    pub(super) template: RefCell<Option<WidgetTemplateDefinition>>,
}

impl WidgetStyleClass {
    pub fn new(
        types: &crate::widget_path::WidgetPathTypes,
        name: &str,
        css_name: &str,
        parent: Option<&Self>,
    ) -> Result<Self, WidgetStyleError> {
        crate::css::CssNode::new(css_name, None, &[], crate::css::CssState::default())
            .map_err(crate::style_context::StyleContextError::Css)?;
        let type_ = types.register(name, parent.map(|parent| &parent.0.type_))?;
        if let Some(parent) = parent {
            parent.0.frozen.set(true);
        }
        let registry = parent.map_or_else(
            crate::style_values::StylePropertyRegistry::with_paint_properties,
            |parent| parent.0.registry.inherited(),
        );
        let number_properties: &[(&str, f64)] = match name {
            "GtkButton" => &[(
                BUTTON_IMAGE_SPACING_STYLE_PROPERTY,
                DEFAULT_BUTTON_IMAGE_SPACING as f64,
            )],
            "GtkToolButton" => &[(
                crate::tool_item::TOOL_ICON_SPACING_PROPERTY,
                crate::tool_item::DEFAULT_TOOL_ICON_SPACING as f64,
            )],
            "GtkToolbar" => &[(
                crate::tool_item::TOOLBAR_MAX_CHILD_EXPAND_PROPERTY,
                crate::tool_item::DEFAULT_TOOLBAR_MAX_CHILD_EXPAND as f64,
            )],
            "GtkToolItemGroup" => &[
                (
                    crate::tool_item::TOOL_GROUP_EXPANDER_SIZE_PROPERTY,
                    crate::tool_item::DEFAULT_TOOL_GROUP_EXPANDER_SIZE as f64,
                ),
                (
                    crate::tool_item::TOOL_GROUP_HEADER_SPACING_PROPERTY,
                    crate::tool_item::DEFAULT_TOOL_GROUP_HEADER_SPACING as f64,
                ),
            ],
            "GtkMenuItem" => &[
                (
                    crate::menu::MENU_ITEM_TOGGLE_SPACING_PROPERTY,
                    crate::menu::DEFAULT_MENU_ITEM_TOGGLE_SPACING as f64,
                ),
                (
                    crate::menu::MENU_ITEM_HORIZONTAL_PADDING_PROPERTY,
                    crate::menu::DEFAULT_MENU_ITEM_HORIZONTAL_PADDING as f64,
                ),
            ],
            "GtkCalendar" => &[
                (
                    crate::calendar::CALENDAR_INNER_BORDER_PROPERTY,
                    crate::calendar::DEFAULT_CALENDAR_INNER_BORDER as f64,
                ),
                (
                    crate::calendar::CALENDAR_VERTICAL_SEPARATION_PROPERTY,
                    crate::calendar::DEFAULT_CALENDAR_SEPARATION as f64,
                ),
                (
                    crate::calendar::CALENDAR_HORIZONTAL_SEPARATION_PROPERTY,
                    crate::calendar::DEFAULT_CALENDAR_SEPARATION as f64,
                ),
            ],
            "GtkNotebook" => &[
                (
                    crate::notebook::NOTEBOOK_SCROLL_ARROW_HLENGTH_PROPERTY,
                    crate::notebook::DEFAULT_NOTEBOOK_SCROLL_ARROW_LENGTH as f64,
                ),
                (
                    crate::notebook::NOTEBOOK_SCROLL_ARROW_VLENGTH_PROPERTY,
                    crate::notebook::DEFAULT_NOTEBOOK_SCROLL_ARROW_LENGTH as f64,
                ),
            ],
            "GtkScrolledWindow" => &[(
                crate::scrolled_window::SCROLLED_WINDOW_SCROLLBAR_SPACING_PROPERTY,
                crate::scrolled_window::DEFAULT_SCROLLED_WINDOW_SCROLLBAR_SPACING as f64,
            )],
            "GtkMenu" => &[
                (
                    crate::menu::MENU_HORIZONTAL_OFFSET_PROPERTY,
                    crate::menu::DEFAULT_MENU_HORIZONTAL_OFFSET as f64,
                ),
                (
                    crate::menu::MENU_VERTICAL_OFFSET_PROPERTY,
                    crate::menu::DEFAULT_MENU_VERTICAL_OFFSET as f64,
                ),
            ],
            _ => &[],
        };
        for (property, value) in number_properties {
            registry.register_property(crate::style_values::StylePropertySpec {
                name: (*property).to_owned(),
                default: crate::style_values::StyleValue::Number(*value),
            })?;
        }
        if name == "GtkNotebook" {
            for (property, value) in crate::notebook::NOTEBOOK_STEPPER_PROPERTIES {
                registry.register_property(crate::style_values::StylePropertySpec {
                    name: property.to_owned(),
                    default: crate::style_values::StyleValue::Bool(value),
                })?;
            }
        }
        if parent.is_none() {
            for property in gtk_widget_style_properties() {
                registry.register_property(property)?;
            }
        }
        Ok(Self(Rc::new(WidgetStyleClassInner {
            parent: parent.cloned(),
            type_,
            css_name: RefCell::new(css_name.to_owned()),
            registry,
            frozen: Cell::new(false),
            instantiated: Cell::new(false),
            accessible_type: RefCell::new(
                parent
                    .map(|parent| parent.0.accessible_type.borrow().clone())
                    .unwrap_or_else(crate::accessibility::AccessibleType::base),
            ),
            accessible_role: Cell::new(
                parent.map_or(crate::accessibility::AccessibleRole::INVALID, |parent| {
                    parent.0.accessible_role.get()
                }),
            ),
            template: RefCell::new(None),
        })))
    }

    pub fn accessible_type(&self) -> crate::accessibility::AccessibleType {
        self.0.accessible_type.borrow().clone()
    }

    pub fn set_accessible_type(
        &self,
        type_: &crate::accessibility::AccessibleType,
    ) -> Result<(), WidgetAccessibleError> {
        if !type_.is_a(&self.0.accessible_type.borrow()) {
            return Err(WidgetAccessibleError::InvalidSubtype);
        }
        self.0.accessible_type.replace(type_.clone());
        self.0
            .accessible_role
            .set(crate::accessibility::AccessibleRole::INVALID);
        Ok(())
    }

    pub fn set_accessible_role(&self, role: crate::accessibility::AccessibleRole) {
        self.0.accessible_role.set(role);
    }

    pub fn get_type_name(&self) -> String {
        self.0.type_.name().to_owned()
    }

    pub fn get_css_name(&self) -> String {
        self.0.css_name.borrow().clone()
    }

    /// gtk_widget_class_set_css_name stores any name, the empty one included.
    pub fn set_css_name(&self, name: &str) -> Result<(), WidgetStyleError> {
        if self.0.instantiated.get() {
            return Err(WidgetStyleError::ClassFrozen);
        }
        if !name.is_empty() {
            crate::css::CssNode::new(name, None, &[], crate::css::CssState::default())
                .map_err(crate::style_context::StyleContextError::Css)?;
        }
        *self.0.css_name.borrow_mut() = name.to_owned();
        Ok(())
    }

    pub fn install_style_property(
        &self,
        property: crate::style_values::StylePropertySpec,
    ) -> Result<(), WidgetStyleError> {
        let parser = crate::style_values::StylePropertyParser::for_default_value(&property.default);
        self.install_style_property_parser(property, parser)
    }

    pub fn install_style_property_parser(
        &self,
        property: crate::style_values::StylePropertySpec,
        parser: Option<crate::style_values::StylePropertyParser>,
    ) -> Result<(), WidgetStyleError> {
        self.0
            .registry
            .register_property_with_parser(property, parser)?;
        Ok(())
    }

    pub fn find_style_property(
        &self,
        name: &str,
    ) -> Option<crate::style_values::StylePropertySpec> {
        self.0.registry.lookup_property(name)
    }

    pub fn list_style_properties(&self) -> Vec<crate::style_values::StylePropertySpec> {
        self.0.registry.list_properties()
    }

    /// The class that installed a style property (its GType name, which names the CSS
    /// property -Owner-name), the specification and its parser.
    pub(crate) fn style_property_owner(
        &self,
        name: &str,
    ) -> Option<(
        String,
        crate::style_values::StylePropertySpec,
        Option<crate::style_values::StylePropertyParser>,
    )> {
        let mut current = Some(self.clone());
        while let Some(class) = current {
            if let Some((spec, parser)) = class.0.registry.local_property_with_parser(name) {
                return Some((class.0.type_.name().to_owned(), spec, parser));
            }
            current = class.0.parent.clone();
        }
        None
    }
}

/// GtkWidget's own style properties that the paint registry does not already hold
/// (gtk_widget_class_init installs these with these defaults in GTK 3.24).
fn gtk_widget_style_properties() -> Vec<crate::style_values::StylePropertySpec> {
    use crate::style_values::{StyleObject, StylePropertySpec, StyleValue};
    let no_color = || StyleValue::Object(StyleObject::new(None::<crate::gdk_values::GdkColor>));
    [
        (
            "focus-line-pattern",
            StyleValue::Text("\u{1}\u{1}".to_owned()),
        ),
        ("focus-line-width", StyleValue::Number(1.0)),
        ("focus-padding", StyleValue::Number(1.0)),
        ("interior-focus", StyleValue::Bool(true)),
        ("link-color", no_color()),
        ("scroll-arrow-hlength", StyleValue::Number(16.0)),
        ("scroll-arrow-vlength", StyleValue::Number(16.0)),
        ("separator-height", StyleValue::Number(0.0)),
        ("separator-width", StyleValue::Number(0.0)),
        ("visited-link-color", no_color()),
        ("wide-separators", StyleValue::Bool(false)),
        ("window-dragging", StyleValue::Bool(false)),
    ]
    .into_iter()
    .map(|(name, default)| StylePropertySpec {
        name: name.to_owned(),
        default,
    })
    .collect()
}

// Composite CSS order is independent of layout order. The owning class retires
// this order on drop; style contexts keep weak references, never class cycles.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct WidgetCssChildId(pub(super) OwnerId);

struct WidgetCssChild {
    id: WidgetCssChildId,
    widget: WeakWidgetState,
}

struct WidgetCssOrderInner {
    root: WeakWidgetState,
    active: Cell<bool>,
    children: RefCell<Vec<WidgetCssChild>>,
}

impl WidgetCssOrderInner {
    fn remove(&self, id: WidgetCssChildId) -> bool {
        let mut children = self.children.borrow_mut();
        let Some(index) = children.iter().position(|entry| entry.id == id) else {
            return false;
        };
        children.remove(index);
        true
    }
}

pub(crate) struct WidgetCssChildrenOwner(Rc<WidgetCssOrderInner>);

/// Removes its child from the order when retired or dropped.
pub(crate) struct WidgetCssChildLease {
    order: Weak<WidgetCssOrderInner>,
    id: WidgetCssChildId,
    armed: Cell<bool>,
}

impl WidgetCssChildLease {
    pub(crate) fn id(&self) -> WidgetCssChildId {
        self.id
    }

    pub(crate) fn retire(&self) {
        if self.armed.replace(false) {
            if let Some(order) = self.order.upgrade() {
                order.remove(self.id);
            }
        }
    }
}

impl Drop for WidgetCssChildLease {
    fn drop(&mut self) {
        self.retire();
    }
}

#[derive(Clone)]
pub(crate) struct WidgetCssOrder(Rc<WidgetCssOrderInner>);

#[derive(Clone)]
pub(crate) struct WeakWidgetCssOrder(Weak<WidgetCssOrderInner>);

/// Sibling nodes and position of one child among the visible ordered children.
#[derive(Clone, Eq, PartialEq)]
pub(crate) struct WidgetCssOrderObservation {
    pub(crate) target: Option<WidgetCssChildId>,
    pub(crate) position: Option<crate::css::CssSiblingPosition>,
    pub(crate) nodes: Vec<crate::css::CssNode>,
}

impl WeakWidgetCssOrder {
    pub(crate) fn upgrade(&self) -> Option<WidgetCssOrder> {
        self.0
            .upgrade()
            .filter(|order| order.active.get())
            .map(WidgetCssOrder)
    }
}

impl Drop for WidgetCssChildrenOwner {
    fn drop(&mut self) {
        self.retire();
    }
}

impl WidgetCssChildrenOwner {
    pub(crate) fn retire(&self) {
        self.0.active.set(false);
        self.0.children.borrow_mut().clear();
    }

    fn live_root(&self) -> Result<WidgetState, WidgetError> {
        if !self.0.active.get() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let root = self
            .0
            .root
            .upgrade()
            .ok_or(WidgetError::HierarchyUnavailable)?;
        root.ensure_live()?;
        Ok(root)
    }

    fn position_after(&self, previous: Option<WidgetCssChildId>) -> Result<usize, WidgetError> {
        match previous {
            Some(previous) => self
                .0
                .children
                .borrow()
                .iter()
                .position(|entry| entry.id == previous)
                .map(|index| index + 1)
                .ok_or(WidgetError::HierarchyUnavailable),
            None => Ok(0),
        }
    }

    fn insert_at(
        &self,
        child: &WidgetState,
        position: usize,
    ) -> Result<WidgetCssChildId, WidgetError> {
        if self.live_root()?.shares_state_with(child) {
            return Err(WidgetError::ParentCycle);
        }
        child.ensure_live()?;
        let weak = child.downgrade();
        let mut children = self.0.children.borrow_mut();
        if children
            .iter()
            .any(|entry| Weak::ptr_eq(&entry.widget.inner, &weak.inner))
        {
            return Err(WidgetError::AlreadyParented);
        }
        let id = WidgetCssChildId(OwnerId::new());
        children.insert(position, WidgetCssChild { id, widget: weak });
        Ok(id)
    }

    pub(crate) fn insert_after(
        &self,
        child: &WidgetState,
        previous: Option<WidgetCssChildId>,
    ) -> Result<WidgetCssChildId, WidgetError> {
        let position = self.position_after(previous)?;
        self.insert_at(child, position)
    }

    pub(crate) fn append(&self, child: &WidgetState) -> Result<WidgetCssChildId, WidgetError> {
        let position = self.0.children.borrow().len();
        self.insert_at(child, position)
    }

    pub(crate) fn move_after(
        &self,
        id: WidgetCssChildId,
        previous: Option<WidgetCssChildId>,
    ) -> Result<(), WidgetError> {
        self.live_root()?;
        if previous == Some(id) {
            return Ok(());
        }
        let target = self.position_after(previous)?;
        let mut children = self.0.children.borrow_mut();
        let source = children
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(WidgetError::HierarchyUnavailable)?;
        let target = if target > source { target - 1 } else { target };
        let entry = children.remove(source);
        children.insert(target, entry);
        Ok(())
    }

    pub(crate) fn remove(&self, id: WidgetCssChildId) -> bool {
        self.0.remove(id)
    }

    fn lease(&self, id: WidgetCssChildId) -> WidgetCssChildLease {
        WidgetCssChildLease {
            order: Rc::downgrade(&self.0),
            id,
            armed: Cell::new(true),
        }
    }

    pub(crate) fn admit_after(
        &self,
        child: &WidgetState,
        previous: Option<WidgetCssChildId>,
    ) -> Result<WidgetCssChildLease, WidgetError> {
        Ok(self.lease(self.insert_after(child, previous)?))
    }

    pub(crate) fn admit_append(
        &self,
        child: &WidgetState,
    ) -> Result<WidgetCssChildLease, WidgetError> {
        Ok(self.lease(self.append(child)?))
    }
}

impl WidgetCssOrder {
    pub(crate) fn observe(
        &self,
        child: Option<&WidgetState>,
    ) -> Result<WidgetCssOrderObservation, WidgetError> {
        let target = match child {
            Some(child) => {
                let weak = child.downgrade();
                let id = self
                    .0
                    .children
                    .borrow()
                    .iter()
                    .find(|entry| Weak::ptr_eq(&entry.widget.inner, &weak.inner))
                    .map(|entry| entry.id)
                    .ok_or(WidgetError::HierarchyUnavailable)?;
                Some(id)
            }
            None => None,
        };
        self.observe_target(target)
    }

    // Counts visible children plus the target itself when it is live but hidden.
    pub(crate) fn observe_target(
        &self,
        target: Option<WidgetCssChildId>,
    ) -> Result<WidgetCssOrderObservation, WidgetError> {
        let root = self
            .0
            .root
            .upgrade()
            .ok_or(WidgetError::HierarchyUnavailable)?;
        root.ensure_live()?;
        if !self.0.active.get() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let Some(target) = target else {
            return Ok(WidgetCssOrderObservation {
                target: None,
                position: None,
                nodes: Vec::new(),
            });
        };
        let children: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .map(|entry| (entry.id, entry.widget.upgrade()))
            .collect();
        let mut index = None;
        let mut nodes = Vec::new();
        for (id, widget) in children {
            let Some(widget) = widget.filter(|widget| !widget.is_destroyed()) else {
                continue;
            };
            if widget.is_visible() || id == target {
                if id == target {
                    index = Some(nodes.len());
                }
                nodes.push(widget.css_sibling_node()?);
            }
        }
        let index = index.ok_or(WidgetError::HierarchyUnavailable)?;
        let position = crate::css::CssSiblingPosition::new(
            u32::try_from(index).map_err(|_| WidgetError::HierarchyUnavailable)?,
            u32::try_from(nodes.len()).map_err(|_| WidgetError::HierarchyUnavailable)?,
        )
        .map_err(|_| WidgetError::HierarchyUnavailable)?;
        Ok(WidgetCssOrderObservation {
            target: Some(target),
            position: Some(position),
            nodes,
        })
    }
}

impl WidgetState {
    pub(crate) fn own_css_children(&self) -> Result<WidgetCssChildrenOwner, WidgetError> {
        self.ensure_live()?;
        if self.css_order_owner().is_some() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let order = Rc::new(WidgetCssOrderInner {
            root: self.downgrade(),
            active: Cell::new(true),
            children: RefCell::new(Vec::new()),
        });
        self.inner
            .styling
            .css_children
            .replace(Some(WeakWidgetCssOrder(Rc::downgrade(&order))));
        Ok(WidgetCssChildrenOwner(order))
    }

    pub(crate) fn css_order_owner(&self) -> Option<WidgetCssOrder> {
        self.inner
            .styling
            .css_children
            .borrow()
            .as_ref()
            .and_then(WeakWidgetCssOrder::upgrade)
    }
}

/// A retained Rust text context owns font/style inputs independently of the widget; the cached
/// context follows live owner changes. Layouts hold shaped results, never a strong widget cycle.
#[derive(Clone)]
pub struct WidgetTextContext(Rc<WidgetTextContextInner>);

struct WidgetTextContextInner {
    owner: RefCell<Option<WeakWidgetState>>,
    refreshing: Cell<bool>,
    snapshot: RefCell<Rc<WidgetTextContextSnapshot>>,
}

/// Resolution retains the raw inherited CSS number; point-size conversion uses the font-map default
/// for nonpositive values. New unanchored contexts start with default font options.
#[derive(Clone)]
pub struct WidgetTextContextSnapshot {
    pub revision: u64,
    pub font: Option<crate::text_attributes::TextFontDescription>,
    pub font_map: Option<crate::font_chooser::FontMap>,
    pub direction: crate::widget_layout::WidgetLayoutDirection,
    pub resolution: f64,
    pub screen_font_options: Option<Rc<crate::gdk_desktop::GdkFontOptions>>,
    pub widget_font_options: Option<Rc<crate::gdk_desktop::GdkFontOptions>>,
    pub(super) services: Option<Rc<WidgetTextRenderServices>>,
    screen_identity: Option<crate::gdk_desktop::GdkScreen>,
}

impl std::fmt::Debug for WidgetTextContextSnapshot {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WidgetTextContextSnapshot")
            .field("revision", &self.revision)
            .field("font", &self.font)
            .field("font_map", &self.font_map)
            .field("direction", &self.direction)
            .field("resolution", &self.resolution)
            .field("screen_font_options", &self.screen_font_options)
            .field("widget_font_options", &self.widget_font_options)
            .field("configured_shaping", &self.services.is_some())
            .finish()
    }
}

#[derive(Debug)]
pub enum WidgetTextContextError {
    Widget(WidgetError),
    Style(Box<WidgetStyleError>),
    Context(crate::style_context::StyleContextError),
    Native(Box<WidgetNativeError>),
    Screen(crate::gdk_desktop::GdkScreenTextError),
    Layout(crate::text_layout::TextLayoutError),
    ItemizedLine(crate::text_layout::ItemizedTextError),
    MissingFontMap,
    MissingFontDescription,
    MissingServices,
    UnsupportedPolicy(&'static str),
    Recursive,
}

impl std::fmt::Display for WidgetTextContextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget text context: {self:?}")
    }
}

impl std::error::Error for WidgetTextContextError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Style(error) => Some(error.as_ref()),
            Self::Context(error) => Some(error),
            Self::Native(error) => Some(error.as_ref()),
            Self::Screen(error) => Some(error),
            Self::Layout(error) => Some(error),
            Self::ItemizedLine(error) => Some(error),
            _ => None,
        }
    }
}

impl WidgetTextContextSnapshot {
    pub fn language(&self) -> Option<&str> {
        self.services
            .as_ref()
            .and_then(|services| services.shaping.language.as_deref())
    }

    fn same_settings(&self, other: &Self) -> bool {
        let map = match (&self.font_map, &other.font_map) {
            (None, None) => true,
            (Some(a), Some(b)) => a.same_map(b),
            _ => false,
        };
        let services = match (&self.services, &other.services) {
            (None, None) => true,
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            _ => false,
        };
        map && services
            && self.font == other.font
            && self.direction == other.direction
            && self.resolution == other.resolution
            && self.screen_font_options == other.screen_font_options
            && self.widget_font_options == other.widget_font_options
    }

    // Default-valued widget fields inherit screen policy; variation strings are kept separately and
    // the static outline consumer refuses them rather than inventing variable-font geometry.
    fn effective_font_options(
        &self,
    ) -> Result<crate::gdk_desktop::GdkFontOptions, WidgetTextContextError> {
        let options = self
            .screen_font_options
            .as_deref()
            .cloned()
            .unwrap_or_default();
        let options = match self.widget_font_options.as_deref() {
            Some(widget) => options.merged(widget),
            None => options,
        };
        if options
            .variations
            .as_ref()
            .is_some_and(|value| !value.is_empty())
        {
            return Err(WidgetTextContextError::UnsupportedPolicy("font variations"));
        }
        Ok(options)
    }

    pub fn coverage(
        &self,
        fallback: crate::vector_render::VectorCoverage,
    ) -> Result<crate::vector_render::VectorCoverage, WidgetTextContextError> {
        self.effective_font_options()?
            .coverage(fallback)
            .map_err(WidgetTextContextError::Screen)
    }

    /// Glyph hinting, metric rounding and antialiasing from the merged screen and widget font
    /// options; a context without any font options keeps unhinted fractional glyphs.
    pub fn raster_options(
        &self,
    ) -> Result<crate::text_run::GlyphRasterOptions, WidgetTextContextError> {
        if self.screen_font_options.is_none() && self.widget_font_options.is_none() {
            return Ok(crate::text_run::GlyphRasterOptions::default());
        }
        Ok(self.effective_font_options()?.raster_options())
    }
}

impl WidgetTextContext {
    /// An unowned context copying the screen's resolution and font options once, with explicit
    /// font map, base font and shaping services; it never follows a widget.
    pub fn for_screen(
        screen: &crate::gdk_desktop::GdkNativeScreen,
        font: Option<crate::text_attributes::TextFontDescription>,
        font_map: Option<crate::font_chooser::FontMap>,
        services: Option<Rc<WidgetTextRenderServices>>,
    ) -> Self {
        let text = screen.text_snapshot();
        Self(Rc::new(WidgetTextContextInner {
            owner: RefCell::new(None),
            refreshing: Cell::new(false),
            snapshot: RefCell::new(Rc::new(WidgetTextContextSnapshot {
                revision: 1,
                font,
                font_map,
                direction: crate::widget_layout::WidgetLayoutDirection::LeftToRight,
                resolution: text.resolution,
                screen_font_options: text.font_options,
                widget_font_options: None,
                services,
                screen_identity: Some(screen.identity()),
            })),
        }))
    }

    /// An unowned context with explicit resolution and font options and no screen (print
    /// contexts); it never follows a widget.
    pub fn new_unanchored(
        font: Option<crate::text_attributes::TextFontDescription>,
        font_map: Option<crate::font_chooser::FontMap>,
        resolution: f64,
        font_options: Option<Rc<crate::gdk_desktop::GdkFontOptions>>,
        services: Option<Rc<WidgetTextRenderServices>>,
    ) -> Self {
        Self(Rc::new(WidgetTextContextInner {
            owner: RefCell::new(None),
            refreshing: Cell::new(false),
            snapshot: RefCell::new(Rc::new(WidgetTextContextSnapshot {
                revision: 1,
                font,
                font_map,
                direction: crate::widget_layout::WidgetLayoutDirection::LeftToRight,
                resolution,
                screen_font_options: font_options,
                widget_font_options: None,
                services,
                screen_identity: None,
            })),
        }))
    }

    pub fn snapshot(&self) -> Result<Rc<WidgetTextContextSnapshot>, Rc<WidgetTextContextError>> {
        let owner = self
            .0
            .owner
            .borrow()
            .as_ref()
            .and_then(WeakWidgetState::upgrade);
        if let Some(widget) = owner.filter(|widget| !widget.is_destroyed()) {
            self.refresh(&widget)?;
        }
        Ok(self.0.snapshot.borrow().clone())
    }

    // A changed screen retires this cached context instead of refreshing it in place.
    pub(super) fn refresh(&self, widget: &WidgetState) -> Result<(), Rc<WidgetTextContextError>> {
        if self.0.refreshing.replace(true) {
            return Err(Rc::new(WidgetTextContextError::Recursive));
        }
        let _refreshing = WidgetStyleCreation(&self.0.refreshing);
        let mut snapshot = widget.capture_text_context().map_err(Rc::new)?;
        let current = self.0.snapshot.borrow().clone();
        if current.screen_identity.is_some() && current.screen_identity != snapshot.screen_identity
        {
            widget.retire_cached_text_context_matching(self);
            return Ok(());
        }
        if snapshot.screen_identity.is_none() {
            snapshot.screen_font_options = current.screen_font_options.clone();
            snapshot.widget_font_options = current.widget_font_options.clone();
        }
        if snapshot.same_settings(&current) {
            if snapshot.screen_identity != current.screen_identity {
                snapshot.revision = current.revision;
                self.0.snapshot.replace(Rc::new(snapshot));
            }
            return Ok(());
        }
        snapshot.revision = current.revision + 1;
        self.0.snapshot.replace(Rc::new(snapshot));
        Ok(())
    }
}

impl WidgetState {
    fn capture_text_context(&self) -> Result<WidgetTextContextSnapshot, WidgetTextContextError> {
        self.ensure_computed_style()
            .map_err(|error| WidgetTextContextError::Style(Box::new(error)))?;
        let context = self
            .get_style_context()
            .map_err(|error| WidgetTextContextError::Style(Box::new(error)))?;
        let font = context
            .get_font(context.get_state())
            .map_err(WidgetTextContextError::Context)?;
        let resolution = context
            .capture()
            .map_err(WidgetTextContextError::Context)?
            .computed()
            .dpi;
        let screen = self
            .bound_native_screen()
            .map_err(|error| WidgetTextContextError::Native(Box::new(error)))?;
        Ok(WidgetTextContextSnapshot {
            revision: 1,
            font,
            font_map: self
                .effective_font_map()
                .map_err(WidgetTextContextError::Widget)?,
            direction: self.direction(),
            resolution,
            screen_font_options: screen
                .as_ref()
                .and_then(|screen| screen.text_snapshot().font_options),
            widget_font_options: screen.as_ref().and_then(|_| self.get_font_options()),
            services: self
                .effective_text_render_services()
                .map_err(WidgetTextContextError::Widget)?,
            screen_identity: screen.as_ref().map(|screen| screen.identity()),
        })
    }

    pub fn create_pango_context(&self) -> Result<WidgetTextContext, Rc<WidgetTextContextError>> {
        self.make_text_context(false)
    }

    fn make_text_context(
        &self,
        follow: bool,
    ) -> Result<WidgetTextContext, Rc<WidgetTextContextError>> {
        if self.inner.styling.creating_text_context.replace(true) {
            return Err(Rc::new(WidgetTextContextError::Recursive));
        }
        let _creating = WidgetStyleCreation(&self.inner.styling.creating_text_context);
        let snapshot = self.capture_text_context().map_err(Rc::new)?;
        Ok(WidgetTextContext(Rc::new(WidgetTextContextInner {
            owner: RefCell::new(follow.then(|| self.downgrade())),
            refreshing: Cell::new(false),
            snapshot: RefCell::new(Rc::new(snapshot)),
        })))
    }

    pub fn get_pango_context(&self) -> Result<WidgetTextContext, Rc<WidgetTextContextError>> {
        self.ensure_live()
            .map_err(|error| Rc::new(WidgetTextContextError::Widget(error)))?;
        let cached = self.inner.styling.text_context.borrow().clone();
        if let Some(context) = cached {
            context.refresh(self)?;
            if self
                .inner
                .styling
                .text_context
                .borrow()
                .as_ref()
                .is_some_and(|cached| Rc::ptr_eq(&cached.0, &context.0))
            {
                return Ok(context);
            }
        }
        let context = self.make_text_context(true)?;
        self.inner
            .styling
            .text_context
            .replace(Some(context.clone()));
        Ok(context)
    }

    fn retire_cached_text_context_matching(&self, context: &WidgetTextContext) {
        context.0.owner.replace(None);
        let mut cached = self.inner.styling.text_context.borrow_mut();
        if cached
            .as_ref()
            .is_some_and(|cached| Rc::ptr_eq(&cached.0, &context.0))
        {
            *cached = None;
        }
    }

    pub(super) fn retire_cached_text_context(&self) {
        let context = self.inner.styling.text_context.borrow().clone();
        if let Some(context) = context {
            self.retire_cached_text_context_matching(&context);
        }
    }

    fn refresh_cached_text_context(&self) -> Result<(), Rc<WidgetTextContextError>> {
        let context = self.inner.styling.text_context.borrow().clone();
        match context {
            Some(context) if !context.0.refreshing.get() => context.refresh(self),
            _ => Ok(()),
        }
    }

    pub fn create_pango_layout(
        &self,
        text: Option<&str>,
    ) -> Result<WidgetTextLayout, Rc<WidgetTextContextError>> {
        Ok(WidgetTextLayout::new(
            self.get_pango_context()?,
            text.unwrap_or_default(),
        ))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WidgetTextLayoutOptions {
    pub origin: crate::vector_path::PathPoint,
    pub width: Option<f64>,
    pub wrap: crate::text_layout::ShapedTextWrapMode,
    pub alignment: crate::text_layout::TextLineAlignment,
    pub line_spacing: f64,
    pub auto_direction: bool,
    pub auto_script: bool,
}

impl WidgetTextLayoutOptions {
    pub fn new(origin: crate::vector_path::PathPoint) -> Self {
        Self {
            origin,
            width: None,
            wrap: crate::text_layout::ShapedTextWrapMode::Word,
            alignment: crate::text_layout::TextLineAlignment::Start,
            line_spacing: 0.0,
            auto_direction: true,
            auto_script: true,
        }
    }

    fn validate(self) -> Result<(), WidgetTextContextError> {
        let in_range = |value: f64| {
            value.is_finite() && (0.0..=crate::vector_path::MAX_PATH_COORDINATE).contains(&value)
        };
        if !self.width.is_none_or(in_range) || !in_range(self.line_spacing) {
            return Err(WidgetTextContextError::UnsupportedPolicy(
                "layout width or line spacing",
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct WidgetTextLayout(Rc<WidgetTextLayoutInner>);

struct WidgetTextLayoutInner {
    context: WidgetTextContext,
    revision: Cell<u64>,
    text: RefCell<Rc<str>>,
    options: Cell<WidgetTextLayoutOptions>,
    prepared: RefCell<Option<Rc<WidgetTextLayoutSnapshot>>>,
}

/// Retained layouts own actual mixed-font paragraph flow or the existing shaped
/// wrapped body. Both expose vector output; the variant retains full geometry.
pub enum WidgetPreparedTextLayout {
    Shaped(crate::text_layout::ShapedTextLayout),
    Itemized(crate::text_layout::ItemizedTextLayout),
}

impl WidgetPreparedTextLayout {
    pub fn text(&self) -> &str {
        match self {
            Self::Shaped(layout) => layout.text(),
            Self::Itemized(line) => line.text(),
        }
    }

    pub fn height(&self) -> f64 {
        match self {
            Self::Shaped(layout) => layout.height(),
            Self::Itemized(line) => line.height(),
        }
    }

    /// Logical width: the widest line of the layout.
    pub fn width(&self) -> f64 {
        match self {
            Self::Shaped(layout) => layout
                .lines()
                .iter()
                .map(|line| line.width())
                .fold(0.0, f64::max),
            Self::Itemized(line) => line.width(),
        }
    }

    pub fn vector_fills(
        &self,
        flatten: crate::vector_path::FlattenOptions,
        color: crate::color::ProfiledColor,
    ) -> Result<Vec<crate::vector_render::VectorFill>, WidgetTextContextError> {
        match self {
            Self::Shaped(layout) => layout
                .vector_fills(flatten, color)
                .map_err(WidgetTextContextError::Layout),
            Self::Itemized(line) => line
                .vector_fills(flatten, color)
                .map_err(WidgetTextContextError::ItemizedLine),
        }
    }
}

pub struct WidgetTextLayoutSnapshot {
    pub revision: u64,
    pub context: Rc<WidgetTextContextSnapshot>,
    pub layout: WidgetPreparedTextLayout,
    pub coverage: crate::vector_render::VectorCoverage,
}

impl WidgetTextLayout {
    // Text ends at the first NUL, matching the C string boundary of the GTK API.
    fn copy_text(text: &str) -> Rc<str> {
        Rc::from(text.split('\0').next().unwrap_or_default())
    }

    pub fn new(context: WidgetTextContext, text: &str) -> Self {
        let origin =
            crate::vector_path::PathPoint::new(0.0, 0.0).expect("the origin is a valid point");
        Self(Rc::new(WidgetTextLayoutInner {
            context,
            revision: Cell::new(1),
            text: RefCell::new(Self::copy_text(text)),
            options: Cell::new(WidgetTextLayoutOptions::new(origin)),
            prepared: RefCell::new(None),
        }))
    }

    pub fn context(&self) -> WidgetTextContext {
        self.0.context.clone()
    }

    pub fn text(&self) -> Rc<str> {
        self.0.text.borrow().clone()
    }

    pub fn options(&self) -> WidgetTextLayoutOptions {
        self.0.options.get()
    }

    fn invalidate(&self) {
        self.0.revision.set(self.0.revision.get() + 1);
        self.0.prepared.replace(None);
    }

    pub fn set_text(&self, text: &str) -> bool {
        let text = Self::copy_text(text);
        if *self.0.text.borrow() == text {
            return false;
        }
        self.0.text.replace(text);
        self.invalidate();
        true
    }

    pub fn set_options(
        &self,
        options: WidgetTextLayoutOptions,
    ) -> Result<bool, WidgetTextContextError> {
        options.validate()?;
        if self.options() == options {
            return Ok(false);
        }
        self.0.options.set(options);
        self.invalidate();
        Ok(true)
    }

    /// Prepares shaped paragraphs from this retained context; unsupported itemization, font policy
    /// and missing services are typed failures.
    pub fn prepare(&self) -> Result<Rc<WidgetTextLayoutSnapshot>, Rc<WidgetTextContextError>> {
        let context = self.0.context.snapshot()?;
        let revision = self.0.revision.get();
        let previous = self.0.prepared.borrow().clone();
        if let Some(previous) = previous.filter(|previous| {
            previous.revision == revision && previous.context.revision == context.revision
        }) {
            return Ok(previous);
        }
        let snapshot = Rc::new(self.layout(context, revision).map_err(Rc::new)?);
        self.0.prepared.replace(Some(snapshot.clone()));
        Ok(snapshot)
    }

    fn layout(
        &self,
        context: Rc<WidgetTextContextSnapshot>,
        revision: u64,
    ) -> Result<WidgetTextLayoutSnapshot, WidgetTextContextError> {
        let description = context
            .font
            .as_ref()
            .ok_or(WidgetTextContextError::MissingFontDescription)?;
        let non_empty = |value: &Option<String>| value.as_ref().is_some_and(|v| !v.is_empty());
        if non_empty(&description.features)
            || non_empty(&description.variations)
            || description.variant != crate::text_attributes::TextFontVariant::Normal
            || description.gravity != crate::text_attributes::TextFontGravity::South
        {
            return Err(WidgetTextContextError::UnsupportedPolicy(
                "font features, variations, variant or gravity",
            ));
        }
        let dpi = if context.resolution > 0.0 {
            context.resolution
        } else {
            crate::style_values::STYLE_FONT_DEFAULT_DPI
        };
        let scale = if description.absolute_size {
            1.0
        } else {
            dpi / crate::style_values::STYLE_FONT_POINTS_PER_INCH
        };
        let font_size = f64::from(description.size)
            / f64::from(crate::text_attributes::TEXT_FONT_SCALE)
            * scale;
        let font_map = context
            .font_map
            .as_ref()
            .ok_or(WidgetTextContextError::MissingFontMap)?;
        let services = context
            .services
            .as_ref()
            .ok_or(WidgetTextContextError::MissingServices)?;
        let text = self.text();
        let options = self.options();
        let coverage = context.coverage(crate::vector_render::VectorCoverage::FourSamples)?;
        let fallback = match context.direction {
            crate::widget_layout::WidgetLayoutDirection::LeftToRight => {
                crate::text_bidi::TextBidiDirection::LeftToRight
            }
            crate::widget_layout::WidgetLayoutDirection::RightToLeft => {
                crate::text_bidi::TextBidiDirection::RightToLeft
            }
        };
        let mut shaping = services.shaping.clone();
        shaping.raster = context.raster_options()?;
        let mut line_options =
            crate::text_layout::ItemizedTextLineOptions::new(options.origin, font_size);
        line_options.base = (!options.auto_direction).then_some(fallback);
        line_options.fallback_direction = fallback;
        line_options.missing_glyphs = services.missing_glyphs;
        line_options.auto_script = options.auto_script;
        line_options.width = options.width;
        line_options.alignment = options.alignment;
        let layout = crate::text_layout::ItemizedTextLayout::from_text_wrapped_clipped(
            font_map,
            description,
            &text,
            line_options,
            options.line_spacing,
            options.wrap,
            &shaping,
        )
        .map_err(WidgetTextContextError::ItemizedLine)?;
        Ok(WidgetTextLayoutSnapshot {
            revision,
            context,
            layout: WidgetPreparedTextLayout::Itemized(layout),
            coverage,
        })
    }
}

struct WidgetValidatedStyle {
    css: crate::style_context::StyleValidationSnapshot,
    font: Option<crate::text_attributes::TextFontDescription>,
}

// Inherited services re-derived with this widget's glyph raster options; reused while the source
// services and the options are unchanged so pointer identity stays stable.
struct RasterServices {
    source: Rc<LabelRenderServices>,
    raster: crate::text_run::GlyphRasterOptions,
    derived: Rc<LabelRenderServices>,
}

#[derive(Default)]
pub(super) struct WidgetStyling {
    text_context: RefCell<Option<WidgetTextContext>>,
    creating_text_context: Cell<bool>,
    font_options: RefCell<Option<Rc<crate::gdk_desktop::GdkFontOptions>>>,
    pub(super) font_map: RefCell<Option<crate::font_chooser::FontMap>>,
    label_render_services: RefCell<Option<Rc<LabelRenderServices>>>,
    raster_services: RefCell<Option<RasterServices>>,
    pub(super) templates: RefCell<Vec<WidgetTemplateInstance>>,
    pub(super) template_error: RefCell<Option<crate::builder::BuilderError>>,
    pub(super) creating_template: Cell<bool>,
    pub(super) accessible: RefCell<Option<crate::accessibility::Accessible>>,
    pub(super) creating_accessible: Cell<bool>,
    pub(super) class: RefCell<Option<WidgetStyleClass>>,
    pub(super) builtin_class: Cell<bool>,
    pub(super) context: RefCell<Option<crate::style_context::StyleContext>>,
    legacy: RefCell<Option<crate::legacy_style::LegacyStyle>>,
    legacy_defaults: RefCell<Option<crate::legacy_style::LegacyStyleDefaults>>,
    legacy_initialized: Cell<bool>,
    rc_modifier: RefCell<Option<crate::legacy_style::RcStyle>>,
    attached_windows: RefCell<BTreeMap<OwnerId, crate::window::WeakWindow>>,
    pub(super) button: RefCell<Option<WeakButton>>,
    css_node_name: RefCell<Option<String>>,
    paned: RefCell<Option<crate::paned::WeakPaned>>,
    widget_box: RefCell<Option<crate::widget_box::WeakWidgetBox>>,
    css_children: RefCell<Option<WeakWidgetCssOrder>>,
    creating: Cell<bool>,
    style_parent: RefCell<Option<WeakWidgetState>>,
    pub(super) pending_update: Cell<Option<OwnerId>>,
    validating_update: Cell<bool>,
    frame_validation_depth: Cell<usize>,
    last_updated_style: RefCell<Option<WidgetValidatedStyle>>,
    pub(super) changed: Signal<WidgetState>,
    pub(super) set: Signal<Option<crate::legacy_style::LegacyStyle>>,
    /// A style change applied by a lookup outside a frame: GTK computes the style there and
    /// emits style-set/style-updated only when the frame validates the widget.
    deferred_delivery: Cell<bool>,
    pub(super) error: RefCell<Option<WidgetStyleError>>,
}

impl Drop for WidgetStyling {
    fn drop(&mut self) {
        let windows = std::mem::take(self.attached_windows.get_mut());
        for (registration, window) in windows.into_iter().rev() {
            if let Some(window) = window.upgrade() {
                window.retire_attached_source(registration);
            }
        }
    }
}

impl WidgetState {
    /// Return the explicit widget override. A missing override remains None;
    /// screen defaults are selected by a rendering context, not by this getter.
    pub fn get_font_options(&self) -> Option<Rc<crate::gdk_desktop::GdkFontOptions>> {
        self.inner.styling.font_options.borrow().clone()
    }

    // gtk_widget_set_font_options: the widget keeps its own copy, compared by value, and only
    // its cached text context is updated; no resize or redraw is queued.
    pub fn set_font_options(
        &self,
        options: Option<&Rc<crate::gdk_desktop::GdkFontOptions>>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.get_font_options().as_deref() == options.map(|options| &**options) {
            return Ok(());
        }
        let copied = options.map(|options| Rc::new((**options).clone()));
        self.inner.styling.font_options.replace(copied);
        self.refresh_cached_text_context()
            .map_err(|_| WidgetError::HierarchyUnavailable)
    }

    pub fn get_font_map(&self) -> Option<crate::font_chooser::FontMap> {
        self.inner.styling.font_map.borrow().clone()
    }

    // Walks container parents until get returns a value.
    fn inherited<T>(
        &self,
        get: impl Fn(&WidgetState) -> Option<T>,
    ) -> Result<Option<T>, WidgetError> {
        self.ensure_live()?;
        let mut cursor = Some(self.clone());
        while let Some(widget) = cursor {
            if let Some(value) = get(&widget) {
                return Ok(Some(value));
            }
            cursor = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    /// The nearest bound map up the containment chain, else the installed-font default map, as
    /// GTK widgets without a font map use their screen's default Pango font map. Always Some.
    pub fn effective_font_map(&self) -> Result<Option<crate::font_chooser::FontMap>, WidgetError> {
        Ok(Some(
            self.inherited(WidgetState::get_font_map)?
                .unwrap_or_else(crate::system_fonts::default_font_map),
        ))
    }

    pub fn get_label_render_services(&self) -> Option<Rc<LabelRenderServices>> {
        self.inner.styling.label_render_services.borrow().clone()
    }

    /// Root/container services reach internal captions through ownership; a local Widget binding or
    /// Label override wins; with none bound, the thread's default text services. Always Some.
    pub fn effective_label_render_services(
        &self,
    ) -> Result<Option<Rc<LabelRenderServices>>, WidgetError> {
        let source = self
            .inherited(WidgetState::get_label_render_services)?
            .unwrap_or_else(crate::system_fonts::default_text_services);
        let raster = self.font_raster_options();
        if source.shaping.raster == raster {
            return Ok(Some(source));
        }
        let mut cache = self.inner.styling.raster_services.borrow_mut();
        if let Some(cached) = cache
            .as_ref()
            .filter(|cached| Rc::ptr_eq(&cached.source, &source) && cached.raster == raster)
        {
            return Ok(Some(cached.derived.clone()));
        }
        let mut shaping = source.shaping.clone();
        shaping.raster = raster;
        let derived = Rc::new(LabelRenderServices {
            shaping,
            width_metrics: source.width_metrics.as_ref().map(|metrics| {
                super::label::LabelRenderWidthMetrics {
                    font: metrics.font.clone(),
                    font_size: metrics.font_size,
                    metrics: metrics.metrics,
                }
            }),
            flatten: source.flatten,
            missing_glyphs: source.missing_glyphs,
            selection: source.selection,
        });
        *cache = Some(RasterServices {
            source,
            raster,
            derived: derived.clone(),
        });
        Ok(Some(derived))
    }

    // Screen font options merged with the widget's own, as update_pango_context applies them;
    // unbound widgets keep unhinted glyphs.
    pub(crate) fn font_raster_options(&self) -> crate::text_run::GlyphRasterOptions {
        let screen = self.bound_native_screen().ok().flatten();
        let screen_options = screen.and_then(|screen| screen.text_snapshot().font_options);
        let Some(screen_options) = screen_options else {
            return crate::text_run::GlyphRasterOptions::default();
        };
        match self.get_font_options() {
            Some(widget) => screen_options.merged(&widget).raster_options(),
            None => screen_options.raster_options(),
        }
    }

    pub fn set_font_map(
        &self,
        map: Option<&crate::font_chooser::FontMap>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let same = match (self.get_font_map().as_ref(), map) {
            (None, None) => true,
            (Some(previous), Some(next)) => previous.same_map(next),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.inner.styling.font_map.replace(map.cloned());
        self.refresh_text_environment(|widget| widget.get_font_map().is_some(), false)
    }

    pub fn effective_text_render_services(
        &self,
    ) -> Result<Option<Rc<WidgetTextRenderServices>>, WidgetError> {
        self.effective_label_render_services()
    }

    pub fn set_text_render_services(
        &self,
        services: Option<Rc<WidgetTextRenderServices>>,
    ) -> Result<(), WidgetError> {
        self.set_label_render_services(services)
    }

    pub fn set_label_render_services(
        &self,
        services: Option<Rc<LabelRenderServices>>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let same = match (self.get_label_render_services().as_ref(), services.as_ref()) {
            (None, None) => true,
            (Some(previous), Some(next)) => Rc::ptr_eq(previous, next),
            _ => false,
        };
        if same {
            return Ok(());
        }
        self.inner.styling.label_render_services.replace(services);
        self.refresh_text_environment(|widget| widget.get_label_render_services().is_some(), true)
    }

    // Refreshes this widget and every descendant not shadowed by its own override, as in
    // gtk_widget_set_font_map_recurse; requeue also queues resize and redraw for each one.
    fn refresh_text_environment(
        &self,
        overridden: impl Fn(&WidgetState) -> bool,
        requeue: bool,
    ) -> Result<(), WidgetError> {
        let nodes =
            self.subtree_filtered(|widget, parent| Ok(parent.is_none() || !overridden(widget)))?;
        for node in nodes {
            if node.parent.is_some() && overridden(&node.widget) {
                continue;
            }
            node.widget
                .refresh_cached_text_context()
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
            if requeue {
                node.widget.queue_resize()?;
                node.widget.queue_draw()?;
            }
        }
        Ok(())
    }
}

/// Clears a reentrancy flag when the guarded operation ends.
pub(super) struct WidgetStyleCreation<'a>(pub(super) &'a Cell<bool>);

impl Drop for WidgetStyleCreation<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

// Keep queries inside the whole Layout pass from delivering another style
// batch. Each node still resolves current CSS values when its class asks for them.
pub(super) struct WidgetFrameStyleScope(Vec<WidgetState>);

impl WidgetFrameStyleScope {
    pub(super) fn enter(widgets: &[WidgetState]) -> Self {
        for widget in widgets {
            let depth = &widget.inner.styling.frame_validation_depth;
            depth.set(depth.get() + 1);
        }
        Self(widgets.to_vec())
    }
}

impl Drop for WidgetFrameStyleScope {
    fn drop(&mut self) {
        for widget in &self.0 {
            let depth = &widget.inner.styling.frame_validation_depth;
            depth.set(depth.get() - 1);
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum ButtonSubtype {
    Button,
    Toggle,
    Check,
    Radio,
}

impl WidgetState {
    pub(crate) fn bind_box_style_owner(&self, owner: crate::widget_box::WeakWidgetBox) {
        self.inner.styling.widget_box.replace(Some(owner));
    }

    pub(crate) fn box_style_owner(&self) -> Option<crate::widget_box::WidgetBox> {
        let owner = self.inner.styling.widget_box.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    pub(crate) fn bind_paned_style_owner(&self, owner: crate::paned::WeakPaned) {
        self.inner.styling.paned.replace(Some(owner));
    }

    pub(crate) fn paned_style_owner(&self) -> Option<crate::paned::Paned> {
        let owner = self.inner.styling.paned.borrow().clone();
        owner.and_then(|owner| owner.upgrade())
    }

    pub(crate) fn install_button_subtype_metadata(&self, subtype: ButtonSubtype) {
        let (name, css) = match subtype {
            ButtonSubtype::Button => ("GtkButton", "button"),
            ButtonSubtype::Toggle => ("GtkToggleButton", "button"),
            ButtonSubtype::Check => ("GtkCheckButton", "checkbutton"),
            ButtonSubtype::Radio => ("GtkRadioButton", "radiobutton"),
        };
        self.set_constructed_type(name, css);
    }

    pub fn with_style_class(class: Rc<dyn WidgetClass>, metadata: WidgetStyleClass) -> Self {
        metadata.0.frozen.set(true);
        metadata.0.instantiated.set(true);
        let widget = Self::with_class(class);
        *widget.inner.styling.class.borrow_mut() = Some(metadata);
        widget.inner.styling.builtin_class.set(false);
        widget
    }

    pub fn style_class(&self) -> WidgetStyleClass {
        if let Some(class) = self.inner.styling.class.borrow().clone() {
            return class;
        }
        let types = crate::widget_path::WidgetPathTypes::new();
        let class = WidgetStyleClass::new(&types, "GtkWidget", "widget", None)
            .expect("fixed base CSS identity");
        class.0.type_.mark_builtin_nominal();
        class.0.frozen.set(true);
        class.0.instantiated.set(true);
        *self.inner.styling.class.borrow_mut() = Some(class.clone());
        self.inner.styling.builtin_class.set(true);
        class
    }

    // The container parent, or for a toplevel Window the widget it is attached to.
    fn checked_style_parent(&self) -> Result<Option<Self>, WidgetError> {
        if let Some(parent) = self.checked_container_parent()? {
            return Ok(Some(parent));
        }
        let window = self
            .inner
            .window
            .borrow()
            .clone()
            .and_then(|window| window.upgrade());
        match window {
            Some(window) if window.widget().shares_state_with(self) => {
                let parent = window.get_attached_to();
                if let Some(parent) = &parent {
                    parent.ensure_live()?;
                }
                Ok(parent)
            }
            _ => Ok(None),
        }
    }

    pub fn get_path(&self) -> Result<crate::widget_path::WidgetPath, WidgetStyleError> {
        self.ensure_ancestry_live()?;
        if let Some(container) = self
            .checked_container_parent()?
            .and_then(|parent| parent.tagged_container())
        {
            return container
                .get_path_for_child(self)
                .map_err(|error| WidgetStyleError::Container(Box::new(error)));
        }
        let path = match self.checked_style_parent()? {
            Some(parent) => parent.get_path()?.copy(),
            None => crate::widget_path::WidgetPath::new(),
        };
        self.append_style_path_node(&path)?;
        Ok(path)
    }

    pub(crate) fn append_style_path_node(
        &self,
        path: &crate::widget_path::WidgetPath,
    ) -> Result<(), WidgetStyleError> {
        path.append_widget(self)?;
        Ok(())
    }

    pub(crate) fn owned_style_path_node(&self) -> Option<crate::css::CssNode> {
        self.inner
            .styling
            .context
            .borrow()
            .as_ref()
            .map(|context| context.node())
    }

    pub(crate) fn css_sibling_node(&self) -> Result<crate::css::CssNode, WidgetError> {
        self.ensure_live()?;
        let mut node = match self.retained_style_context() {
            Some(context) => context.declared_root_node(),
            None => {
                let state =
                    crate::widget_path::WidgetPathState::from_bits(self.get_state_flags().bits())
                        .map_err(|_| WidgetError::HierarchyUnavailable)?;
                crate::css::CssNode::new(
                    &self.css_node_name(),
                    self.name().as_deref(),
                    &[],
                    state.css_state(),
                )
                .map_err(|_| WidgetError::HierarchyUnavailable)?
            }
        };
        node.set_sibling_position(None);
        Ok(node)
    }

    // Subclass data properties may retain the exact existing context after
    // Widget destruction. This neither creates nor synchronizes a drawing context.
    pub(crate) fn retained_style_context(&self) -> Option<crate::style_context::StyleContext> {
        self.inner.styling.context.borrow().clone()
    }

    fn watch_style_context(
        &self,
        context: &crate::style_context::StyleContext,
    ) -> Result<(), WidgetStyleError> {
        let weak = self.downgrade();
        context.connect_changed(move |_| {
            if let Some(widget) = weak.upgrade().filter(|widget| !widget.is_destroyed()) {
                if let Err(error) = widget.queue_style_update() {
                    widget.inner.styling.error.replace(Some(error));
                }
            }
        });
        Ok(())
    }

    pub(super) fn retained_default_style_context(
        &self,
    ) -> Result<crate::style_context::StyleContext, WidgetStyleError> {
        if let Some(context) = self.retained_style_context() {
            return Ok(context);
        }
        if self.inner.styling.creating.replace(true) {
            return Err(WidgetStyleError::Stale);
        }
        let _creating = WidgetStyleCreation(&self.inner.styling.creating);
        let class = self.style_class();
        let button = self
            .inner
            .styling
            .button
            .borrow()
            .as_ref()
            .and_then(WeakButton::upgrade);
        let context = crate::style_context::StyleContext::new_retained_widget(
            self,
            &self.css_node_name(),
            self.name().as_deref(),
            crate::widget_path::WidgetPathState::from_bits(self.get_state_flags().bits())?,
            crate::style_values::StyleProperties::new(class.0.registry.clone()),
            button.as_ref(),
        )?;
        if !self.is_destroyed() {
            self.watch_style_context(&context)?;
        }
        self.inner.styling.context.replace(Some(context.clone()));
        Ok(context)
    }

    pub(crate) fn style_path_type(&self) -> crate::widget_path::WidgetPathType {
        self.style_class().0.type_.clone()
    }

    pub fn get_style_context(
        &self,
    ) -> Result<crate::style_context::StyleContext, WidgetStyleError> {
        self.ensure_ancestry_live()?;
        if let Some(context) = self.retained_style_context() {
            self.synchronize_owned_style(&context)?;
            return Ok(context);
        }
        if self.inner.styling.creating.replace(true) {
            return Err(WidgetStyleError::Stale);
        }
        let _creating = WidgetStyleCreation(&self.inner.styling.creating);
        let parent_widget = self.checked_style_parent()?;
        let parent = parent_widget
            .as_ref()
            .map(WidgetState::get_style_context)
            .transpose()?;
        let class = self.style_class();
        let css_name = self.css_node_name();
        let name = self.name();
        let button = self
            .inner
            .styling
            .button
            .borrow()
            .as_ref()
            .and_then(WeakButton::upgrade);
        let context = match button {
            Some(button) => crate::style_context::StyleContext::new_owned_button(
                &button,
                &css_name,
                name.as_deref(),
                crate::css::CssState::default(),
            )?,
            None => crate::style_context::StyleContext::new(
                self,
                &css_name,
                name.as_deref(),
                &[],
                crate::css::CssState::default(),
            )?,
        };
        let path = crate::widget_path::WidgetPath::new();
        path.append_type(&class.0.type_)?;
        path.iter_set_object_name(0, Some(&css_name))?;
        if let Some(name) = &name {
            path.iter_set_name(0, name)?;
        }
        context.set_state_flags(crate::widget_path::WidgetPathState::from_bits(
            self.get_state_flags().bits(),
        )?);
        context.set_style_properties(&crate::style_values::StyleProperties::new(
            class.0.registry.clone(),
        ));
        context.set_widget_path(&path)?;
        context.set_parent(parent.as_ref())?;
        context.set_scale(self.get_integer_scale_factor()?)?;
        self.synchronize_style_sources(&context)?;
        let clock = self.inner.frame.realized_clock.borrow().clone();
        if let Some(clock) = &clock {
            context.set_frame_clock(Some(clock));
        }
        self.inner
            .styling
            .style_parent
            .replace(parent_widget.as_ref().map(WidgetState::downgrade));
        self.watch_style_context(&context)?;
        self.inner.styling.context.replace(Some(context.clone()));
        if self.has_default() {
            context.add_class(WIDGET_DEFAULT_STYLE_CLASS)?;
        }
        Ok(context)
    }

    // Widget-owned contexts take CSS/images and font inputs from the same native runtime,
    // including before realization and after a retained context moves to a different tree.
    pub(crate) fn synchronize_style_sources(
        &self,
        context: &crate::style_context::StyleContext,
    ) -> Result<(), WidgetStyleError> {
        let window = self.containing_window()?;
        let screen = self
            .bound_native_screen()?
            .or_else(|| window.as_ref().and_then(crate::window::Window::get_screen));
        if let (Some(screen), Some(window)) = (&screen, &window) {
            context.set_screen(
                Some(&screen.identity()),
                Some(&window.environment().style_environment()),
            );
        }
        let settings = match self.bound_settings()? {
            Some(settings) => Some(settings),
            None => screen
                .as_ref()
                .map(|screen| screen.get_settings())
                .transpose()
                .map_err(crate::style_context::StyleContextError::Settings)?,
        };
        context.set_text_screen(screen.as_ref());
        context.set_settings(settings.as_ref());
        Ok(())
    }

    /// The widget's own CSS node name: the instance name gtk_css_node_set_name gave it, else
    /// its class CSS name.
    pub(crate) fn css_node_name(&self) -> String {
        let name = self.inner.styling.css_node_name.borrow().clone();
        name.unwrap_or_else(|| self.style_class().get_css_name())
    }

    /// gtk_css_node_set_name on the widget node; None returns to the class CSS name. The
    /// retained context takes the new identity and the widget restyles.
    pub(crate) fn set_css_node_name(&self, name: Option<&str>) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if let Some(name) = name {
            crate::css::CssNode::new(name, None, &[], crate::css::CssState::default())
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        let name = name.map(str::to_owned);
        if *self.inner.styling.css_node_name.borrow() == name {
            return Ok(());
        }
        self.inner.styling.css_node_name.replace(name);
        if let Some(context) = self.retained_style_context() {
            self.synchronize_owned_style(&context)
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        self.queue_resize()
    }

    // Brings this widget's own context up to date with its parent, scale, fonts and identity.
    pub(crate) fn synchronize_owned_style(
        &self,
        context: &crate::style_context::StyleContext,
    ) -> Result<(), WidgetStyleError> {
        let is_owned = self
            .inner
            .styling
            .context
            .borrow()
            .as_ref()
            .is_some_and(|owned| owned.id() == context.id());
        if !is_owned {
            return Ok(());
        }
        self.synchronize_style_sources(context)?;
        let parent = self.checked_style_parent()?;
        let same_parent = match (self.inner.styling.style_parent.borrow().as_ref(), &parent) {
            (None, None) => true,
            (Some(stored), Some(parent)) => stored
                .upgrade()
                .is_some_and(|stored| stored.shares_state_with(parent)),
            _ => false,
        };
        if !same_parent {
            let parent_context = parent
                .as_ref()
                .map(WidgetState::get_style_context)
                .transpose()?;
            context.set_parent(parent_context.as_ref())?;
            self.inner
                .styling
                .style_parent
                .replace(parent.as_ref().map(WidgetState::downgrade));
        }
        context.set_scale(self.get_integer_scale_factor()?)?;
        let node = context.node();
        let name = self.css_node_name();
        let id = self.name();
        if node.name() != name || node.id() != id.as_deref() {
            let classes: Vec<_> = node.classes().iter().map(String::as_str).collect();
            context.set_identity(&name, id.as_deref(), &classes)?;
        }
        Ok(())
    }

    /// gtk_widget_ensure_style: the initial default style becomes NULL with style-set(NULL),
    /// for a widget without legacy defaults too (GTK's default style is process-wide).
    pub fn ensure_style(&self) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        if !self.inner.styling.legacy_initialized.get() && self.legacy_style_defaults()?.is_none() {
            self.inner.styling.legacy_initialized.set(true);
            self.dispatch_style_set(None);
            return Ok(());
        }
        self.drop_default_style()
    }

    // Internal style preparation leaves a lone widget's implicit default style alone.
    fn drop_default_style(&self) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        // Once dropped, there is no legacy style to compare against the display default.
        if self.inner.styling.legacy_initialized.get()
            && self.inner.styling.legacy.borrow().is_none()
        {
            return Ok(());
        }
        self.initialize_legacy_style()?;
        let Some(defaults) = self.legacy_style_defaults()? else {
            return Ok(());
        };
        let default = defaults.get_default_style();
        let is_default = self
            .inner
            .styling
            .legacy
            .borrow()
            .as_ref()
            .is_some_and(|style| style.shares_style_with(&default));
        if is_default {
            self.inner.styling.legacy.replace(None);
            self.dispatch_style_set(None);
        }
        Ok(())
    }

    pub(crate) fn ensure_computed_style(&self) -> Result<(), WidgetStyleError> {
        self.validate_pending_style()?;
        self.drop_default_style()?;
        self.get_style_context()?.capture()?;
        Ok(())
    }

    /// Style preparation of a size request: apply a queued update and synchronize the owned
    /// context; the measuring class captures what it needs, so no ancestry capture is taken.
    pub(crate) fn prepare_style_for_request(&self) -> Result<(), WidgetStyleError> {
        self.validate_pending_style()?;
        self.drop_default_style()?;
        let context = self.get_style_context()?;
        self.record_style_baseline(&context)
    }

    // The first measured style is the one later updates compare with, so a change that leaves
    // the computed style as it was emits nothing (GTK: a class without rules, a reset).
    fn record_style_baseline(
        &self,
        context: &crate::style_context::StyleContext,
    ) -> Result<(), WidgetStyleError> {
        if self.inner.styling.last_updated_style.borrow().is_some() {
            return Ok(());
        }
        let (font, capture) = context.font_and_capture(context.get_state(), false)?;
        let signature = WidgetValidatedStyle {
            css: capture.validation_snapshot()?,
            font,
        };
        self.inner
            .styling
            .last_updated_style
            .replace(Some(signature));
        Ok(())
    }

    /// Applies a queued style update outside the frame style pass; a changed style queues the
    /// resize that drops cached requests, so a request cache hit afterwards is current.
    pub(crate) fn validate_pending_style(&self) -> Result<(), WidgetStyleError> {
        if self.inner.styling.frame_validation_depth.get() == 0 {
            self.validate_style_update(None)?;
        }
        Ok(())
    }

    // Unanchored widgets get no frame style pass: drop their requests so the next measurement
    // validates the style first (GTK styles an unrooted node on lookup) instead of a stale cache.
    fn queue_style_update(&self) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        self.inner.styling.pending_update.set(Some(OwnerId::new()));
        self.request_widget_phase(crate::frame_pacing::GdkFramePhase::Layout)?;
        if !self.is_style_anchored()? {
            self.queue_resize_no_redraw()?;
        }
        Ok(())
    }

    // GTK's priv->anchored: a toplevel or a widget inside one.
    fn is_style_anchored(&self) -> Result<bool, WidgetStyleError> {
        Ok(self.is_toplevel() || self.containing_window()?.is_some())
    }

    // One pending request is consumed at a time. Reentrant changes keep a
    // newer pending request; errors restore only an otherwise empty request.
    pub(super) fn validate_style_update(
        &self,
        expected: Option<OwnerId>,
    ) -> Result<bool, WidgetStyleError> {
        self.ensure_live()?;
        let Some(request) = self.inner.styling.pending_update.get() else {
            return Ok(false);
        };
        if expected.is_some_and(|expected| expected != request)
            || self.inner.styling.validating_update.get()
        {
            return Ok(false);
        }
        self.inner.styling.pending_update.set(None);
        self.inner.styling.validating_update.set(true);
        let _validating = WidgetStyleCreation(&self.inner.styling.validating_update);
        let result = self.apply_style_update(expected.is_some());
        if result.is_err() && !self.is_destroyed() {
            if self.inner.styling.pending_update.get().is_none() {
                self.inner.styling.pending_update.set(Some(request));
            }
            if let Err(error) =
                self.request_widget_phase(crate::frame_pacing::GdkFramePhase::Layout)
            {
                self.inner.frame.error.set(Some(error));
            }
        }
        result
    }

    // Compares computed CSS and font with the last style; a lookup (deliver false) applies it
    // silently and the frame validating the widget emits the signals (GTK's CSS widget node).
    fn apply_style_update(&self, deliver: bool) -> Result<bool, WidgetStyleError> {
        self.drop_default_style()?;
        let context = self.get_style_context()?;
        let (font, capture) = context.font_and_capture(context.get_state(), false)?;
        let (changed, effects) = match self.inner.styling.last_updated_style.borrow().as_ref() {
            Some(before) => {
                let font_changed = before.font != font;
                let mut effects = before.css.changes(&capture);
                if let Some(effects) = &mut effects {
                    effects.font |= font_changed;
                    effects.text |= font_changed;
                }
                (font_changed || !before.css.matches(&capture)?, effects)
            }
            None => (true, None),
        };
        if effects.is_none_or(|effect| effect.alpha) {
            self.commit_effective_opacity(capture.opacity())?;
        }
        let signature = WidgetValidatedStyle {
            css: capture.validation_snapshot()?,
            font,
        };
        self.inner
            .styling
            .last_updated_style
            .replace(Some(signature));
        if deliver && (changed || self.inner.styling.deferred_delivery.get()) {
            self.inner.styling.deferred_delivery.set(false);
            self.style_updated(effects.filter(|_| changed))?;
        } else if changed {
            // Builtin classes refresh their cached style values at once; the signals wait.
            self.apply_style_effects(effects)?;
            self.inner.class.style_updated(self);
            self.defer_style_delivery()?;
        }
        Ok(changed)
    }

    pub fn legacy_style_defaults(
        &self,
    ) -> Result<Option<crate::legacy_style::LegacyStyleDefaults>, WidgetStyleError> {
        Ok(self.inherited(|widget| widget.inner.styling.legacy_defaults.borrow().clone())?)
    }

    fn initialize_legacy_style(&self) -> Result<(), WidgetStyleError> {
        if self.inner.styling.legacy_initialized.get() {
            return Ok(());
        }
        if let Some(defaults) = self.legacy_style_defaults()? {
            let style = defaults.get_default_style();
            if self.inner.styling.legacy.borrow().is_none() {
                self.inner.styling.legacy.replace(Some(style));
            }
            self.inner.styling.legacy_initialized.set(true);
        }
        Ok(())
    }

    pub fn bind_legacy_style_defaults(
        &self,
        defaults: Option<&crate::legacy_style::LegacyStyleDefaults>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let same = match (
            self.inner.styling.legacy_defaults.borrow().as_ref(),
            defaults,
        ) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_service_with(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let previous = self.legacy_style_defaults()?;
        let replace_default = !self.inner.styling.legacy_initialized.get()
            || self
                .inner
                .styling
                .legacy
                .borrow()
                .as_ref()
                .is_some_and(|style| {
                    previous
                        .as_ref()
                        .is_some_and(|defaults| defaults.owns_style(style))
                });
        self.inner
            .styling
            .legacy_defaults
            .replace(defaults.cloned());
        if replace_default {
            let current = self.legacy_style_defaults()?;
            let initial = current
                .as_ref()
                .map(|defaults| defaults.get_default_style());
            self.inner.styling.legacy_initialized.set(current.is_some());
            self.inner.styling.legacy.replace(initial);
        }
        Ok(())
    }

    // Keeps the deferred signals for the next frame validation of this widget.
    fn defer_style_delivery(&self) -> Result<(), WidgetStyleError> {
        self.inner.styling.deferred_delivery.set(true);
        if self.inner.styling.pending_update.get().is_none() {
            self.inner.styling.pending_update.set(Some(OwnerId::new()));
            self.request_widget_phase(crate::frame_pacing::GdkFramePhase::Layout)?;
        }
        Ok(())
    }

    pub(super) fn style_updated(
        &self,
        effects: Option<crate::css::CssStyleChange>,
    ) -> Result<(), WidgetStyleError> {
        self.apply_style_effects(effects)?;
        self.deliver_style_signals()
    }

    // The text context, resize and redraw a style change needs.
    fn apply_style_effects(
        &self,
        effects: Option<crate::css::CssStyleChange>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let has_text = self.inner.styling.text_context.borrow().is_some();
        if effects.is_none_or(|change| has_text && change.font) {
            self.refresh_cached_text_context()
                .map_err(WidgetStyleError::TextContext)?;
        }
        if self.is_style_anchored()? {
            match effects {
                None => self.queue_resize()?,
                Some(change) if change.size || (has_text && change.text) => self.queue_resize()?,
                Some(change) if change.clip => self.queue_allocate()?,
                Some(change) if change.redraw => self.queue_draw()?,
                Some(_) => {}
            }
        }
        Ok(())
    }

    fn deliver_style_signals(&self) -> Result<(), WidgetStyleError> {
        let current = self.inner.styling.legacy.borrow().clone();
        if let Some(style) = current {
            let is_default = self
                .legacy_style_defaults()?
                .is_some_and(|defaults| defaults.owns_style(&style));
            if !is_default {
                self.dispatch_style_set(Some(style));
            }
        }
        self.inner.class.style_updated(self);
        self.inner.styling.changed.emit(self);
        Ok(())
    }

    fn dispatch_style_set(&self, current: Option<crate::legacy_style::LegacyStyle>) {
        self.inner.class.style_set(self, current.as_ref());
        self.inner.styling.set.emit(&current);
    }

    pub fn get_style(&self) -> Result<crate::legacy_style::LegacyStyle, WidgetStyleError> {
        self.ensure_live()?;
        self.initialize_legacy_style()?;
        if let Some(style) = self.inner.styling.legacy.borrow().clone() {
            return Ok(style);
        }
        let context = self.get_style_context()?;
        let style = crate::legacy_style::LegacyStyle::with_context(&context);
        self.inner.styling.legacy.replace(Some(style.clone()));
        self.inner.styling.legacy_initialized.set(true);
        // GTK announces the style it creates here with style-set (probe legacy_style).
        self.dispatch_style_set(Some(style.clone()));
        Ok(style)
    }

    /// Resolves a stock ID through the Widget style context; unknown IDs return None, known sets
    /// use the caller's size/provider/decoder and return immutable pixels without drawing.
    pub fn render_icon_pixbuf(
        &self,
        stock_id: &str,
        size: crate::icon_set::IconSize,
        services: &crate::icon_set::IconRenderServices<'_>,
    ) -> Result<Option<Arc<crate::image::ImagePixels>>, WidgetStyleError> {
        self.ensure_ancestry_live()?;
        if size.0 <= crate::icon_set::IconSize::INVALID.0
            && size != crate::icon_set::IconSize::NATURAL
        {
            return Err(WidgetStyleError::Icon(Box::new(
                crate::icon_set::IconRenderError::InvalidSize,
            )));
        }
        let context = self.get_style_context()?;
        let Some(icon_set) = context.lookup_icon_set(stock_id) else {
            return Ok(None);
        };
        icon_set
            .render_icon_pixbuf(&context, size, services)
            .map(Some)
            .map_err(|error| WidgetStyleError::Icon(Box::new(error)))
    }

    /// The deprecated detail argument has no rendering effect in GTK3. As gtk_widget_render_icon,
    /// ensure_style precedes the pixel helper, including unknown IDs.
    pub fn render_icon(
        &self,
        stock_id: &str,
        size: crate::icon_set::IconSize,
        _detail: Option<&str>,
        services: &crate::icon_set::IconRenderServices<'_>,
    ) -> Result<Option<Arc<crate::image::ImagePixels>>, WidgetStyleError> {
        self.ensure_style()?;
        self.render_icon_pixbuf(stock_id, size, services)
    }

    // GTK3 deliberately ignores this deprecated setter; style context providers
    // and the widget's modifier provider retain independent lifetimes.
    pub fn set_style(
        &self,
        _style: Option<&crate::legacy_style::LegacyStyle>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        Ok(())
    }

    pub fn style_get_property(
        &self,
        name: &str,
    ) -> Result<crate::style_values::StyleValue, WidgetStyleError> {
        self.ensure_live()?;
        let (owner, property, parser) =
            self.style_class()
                .style_property_owner(name)
                .ok_or_else(|| {
                    crate::style_values::StyleValueError::UnknownProperty(name.to_owned())
                })?;
        Ok(self
            .get_style_context()?
            .widget_style_property(&owner, &property, parser.as_ref()))
    }

    pub fn style_get(
        &self,
        names: &[&str],
    ) -> Result<Vec<crate::style_values::StyleValue>, WidgetStyleError> {
        names
            .iter()
            .map(|name| self.style_get_property(name))
            .collect()
    }

    pub fn style_get_valist(
        &self,
        names: &[&str],
    ) -> Result<Vec<crate::style_values::StyleValue>, WidgetStyleError> {
        self.style_get(names)
    }

    /// gtk_widget_style_get(_valist) as GTK runs it: names are read in order and the first
    /// failing one stops the walk (GTK warns), so the values before it are still returned.
    pub fn style_get_partial(
        &self,
        names: &[&str],
    ) -> (
        Vec<crate::style_values::StyleValue>,
        Option<WidgetStyleError>,
    ) {
        let mut values = Vec::new();
        for name in names {
            match self.style_get_property(name) {
                Ok(value) => values.push(value),
                Err(error) => return (values, Some(error)),
            }
        }
        (values, None)
    }

    pub fn override_color(
        &self,
        state: crate::widget_path::WidgetPathState,
        color: Option<crate::color::GdkRgba>,
    ) -> Result<(), WidgetStyleError> {
        self.override_paint_color("color", state, color)
    }

    /// A description's set mask changes only those font fields; point sizes use the default
    /// screen's DPI at assignment, pixel sizes stay absolute. None removes its font fields.
    pub fn override_font(
        &self,
        font: Option<&crate::text_attributes::TextFontDescriptionValue>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let needs_dpi = font.is_some_and(|font| {
            font.is_set(crate::text_attributes::TextAttributeKey::Size)
                && !font.description.absolute_size
        });
        let context = self.get_style_context()?;
        context.modifier_properties()?;
        let mut dpi = crate::style_values::STYLE_FONT_DEFAULT_DPI;
        if needs_dpi {
            if let Some(resolution) = self
                .legacy_style_defaults()?
                .and_then(|defaults| defaults.font_resolution())
                .filter(|resolution| resolution.is_finite() && *resolution > 0.0)
            {
                dpi = resolution;
            }
        }
        context.set_modifier_font(font, dpi)?;
        Ok(())
    }

    pub fn modify_font(
        &self,
        font: Option<&crate::text_attributes::TextFontDescriptionValue>,
    ) -> Result<(), WidgetStyleError> {
        self.override_font(font)
    }

    pub fn override_background_color(
        &self,
        state: crate::widget_path::WidgetPathState,
        color: Option<crate::color::GdkRgba>,
    ) -> Result<(), WidgetStyleError> {
        self.override_paint_color("background-color", state, color)
    }

    fn override_paint_color(
        &self,
        name: &str,
        state: crate::widget_path::WidgetPathState,
        color: Option<crate::color::GdkRgba>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let context = self.get_style_context()?;
        let properties = context.modifier_properties()?;
        match color {
            Some(color) => {
                color
                    .to_profiled(crate::color::RgbProfile::Srgb)
                    .map_err(|_| crate::style_values::StyleValueError::ColorDomain)?;
                properties.set_property(
                    name,
                    state,
                    crate::style_values::StyleValue::Color(
                        crate::style_values::SymbolicColor::new_literal(color),
                    ),
                )?;
            }
            None => properties.unset_property(name, state)?,
        }
        context.invalidate();
        Ok(())
    }

    pub fn override_cursor(
        &self,
        primary: Option<crate::color::GdkRgba>,
        secondary: Option<crate::color::GdkRgba>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        self.get_style_context()?
            .set_legacy_cursor_colors([primary, secondary])?;
        Ok(())
    }

    pub fn modify_cursor(
        &self,
        primary: Option<&crate::gdk_values::GdkColor>,
        secondary: Option<&crate::gdk_values::GdkColor>,
    ) -> Result<(), WidgetStyleError> {
        self.override_cursor(primary.map(gdk_color_rgba), secondary.map(gdk_color_rgba))
    }

    pub fn override_symbolic_color(
        &self,
        name: &str,
        color: Option<crate::color::GdkRgba>,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let context = self.get_style_context()?;
        let properties = context.modifier_properties()?;
        // The pinned implementation retains an existing mapping for a null color.
        let Some(color) = color else {
            return Ok(());
        };
        color
            .to_profiled(crate::color::RgbProfile::Srgb)
            .map_err(|_| crate::style_values::StyleValueError::ColorDomain)?;
        properties.map_color(
            name,
            &crate::style_values::SymbolicColor::new_literal(color),
        )?;
        context.invalidate();
        Ok(())
    }

    pub fn get_modifier_style(&self) -> Result<crate::legacy_style::RcStyle, WidgetStyleError> {
        self.ensure_live()?;
        if let Some(style) = self.inner.styling.rc_modifier.borrow().clone() {
            return Ok(style);
        }
        let style = crate::legacy_style::RcStyle::new();
        *self.inner.styling.rc_modifier.borrow_mut() = Some(style.clone());
        Ok(style)
    }

    pub fn modify_style(
        &self,
        style: &crate::legacy_style::RcStyle,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let copy = style
            .copy()
            .map_err(|error| WidgetStyleError::RcStyle(error.to_string()))?;
        self.inner.styling.rc_modifier.replace(Some(copy));
        Ok(())
    }

    pub fn modify_text(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
    ) -> Result<(), WidgetStyleError> {
        self.modify_rc_color(state, color, 2)
    }

    pub fn modify_base(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
    ) -> Result<(), WidgetStyleError> {
        self.modify_rc_color(state, color, 3)
    }

    // component indexes the RcStyle color row: 2 is text, 3 is base.
    fn modify_rc_color(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
        component: usize,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let index = match state {
            WidgetLegacyState::Normal => 0,
            WidgetLegacyState::Active => 1,
            WidgetLegacyState::Prelight => 2,
            WidgetLegacyState::Selected => 3,
            WidgetLegacyState::Insensitive => 4,
            _ => return Err(crate::style_values::StyleValueError::InvalidNumber.into()),
        };
        let source = self.get_modifier_style()?;
        let mut data = source.data();
        data.colors[index][component] = color;
        source
            .set_data(data)
            .map_err(|error| WidgetStyleError::RcStyle(error.to_string()))?;
        self.modify_style(&source)
    }

    pub fn modify_fg(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
    ) -> Result<(), WidgetStyleError> {
        self.modify_legacy_color(state, color, false)
    }

    pub fn modify_bg(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
    ) -> Result<(), WidgetStyleError> {
        self.modify_legacy_color(state, color, true)
    }

    fn modify_legacy_color(
        &self,
        state: WidgetLegacyState,
        color: Option<crate::gdk_values::GdkColor>,
        background: bool,
    ) -> Result<(), WidgetStyleError> {
        self.ensure_live()?;
        let flags = match state {
            WidgetLegacyState::Normal => crate::widget_path::WidgetPathState::NORMAL,
            WidgetLegacyState::Active => crate::widget_path::WidgetPathState::ACTIVE,
            WidgetLegacyState::Prelight => crate::widget_path::WidgetPathState::PRELIGHT,
            WidgetLegacyState::Selected => crate::widget_path::WidgetPathState::SELECTED,
            WidgetLegacyState::Insensitive => crate::widget_path::WidgetPathState::INSENSITIVE,
            _ => return Err(crate::style_values::StyleValueError::InvalidNumber.into()),
        };
        let color = color.as_ref().map(gdk_color_rgba);
        if background {
            self.override_background_color(flags, color)
        } else {
            self.override_color(flags, color)
        }
    }

    pub fn has_rc_style(&self) -> bool {
        false
    }

    pub fn style_attach(&self) -> Result<(), WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Err(WidgetNativeError::NotRealized);
        }
        Ok(())
    }

    pub(crate) fn register_attached_window(
        &self,
        window: &crate::window::Window,
    ) -> Result<OwnerId, WidgetError> {
        self.ensure_live()?;
        window.widget().ensure_live()?;
        let mut windows = self.inner.styling.attached_windows.borrow_mut();
        windows.retain(|_, weak| {
            weak.upgrade()
                .is_some_and(|window| !window.widget().is_destroyed())
        });
        let id = OwnerId::new();
        windows.insert(id, window.downgrade());
        Ok(id)
    }

    pub(crate) fn clear_owned_style_parent(&self) -> Result<(), WidgetStyleError> {
        if let Some(context) = self.retained_style_context() {
            context.set_parent(None)?;
        }
        Ok(())
    }

    pub(crate) fn unregister_attached_window(&self, id: OwnerId) {
        self.inner.styling.attached_windows.borrow_mut().remove(&id);
    }

    // Pre-order: each owned context is resynchronized and invalidated before its children.
    fn reset_style_subtree(&self) -> Result<(), WidgetStyleError> {
        for node in self.subtree()? {
            if let Some(context) = node.widget.retained_style_context() {
                node.widget.synchronize_owned_style(&context)?;
                context.invalidate();
            }
        }
        Ok(())
    }

    /// Resets this subtree, then the subtree of every window attached to this widget.
    pub fn reset_style(&self) -> Result<(), WidgetStyleError> {
        self.ensure_ancestry_live()?;
        self.reset_style_subtree()?;
        let attached: Vec<_> = self
            .inner
            .styling
            .attached_windows
            .borrow()
            .values()
            .filter_map(crate::window::WeakWindow::upgrade)
            .collect();
        for window in attached {
            window.widget().reset_style_subtree()?;
        }
        Ok(())
    }

    pub fn reset_rc_styles(&self) -> Result<(), WidgetStyleError> {
        self.reset_style()
    }

    pub fn connect_style_updated(
        &self,
        callback: impl Fn(&WidgetState) + 'static,
    ) -> Result<HandlerId, WidgetStyleError> {
        self.ensure_live()?;
        Ok(self.inner.styling.changed.connect(callback))
    }

    pub fn connect_style_set(
        &self,
        callback: impl Fn(&Option<crate::legacy_style::LegacyStyle>) + 'static,
    ) -> Result<HandlerId, WidgetStyleError> {
        self.ensure_live()?;
        Ok(self.inner.styling.set.connect(callback))
    }

    pub fn disconnect_style(&self, handler: HandlerId) -> bool {
        self.inner.styling.changed.disconnect(handler) || self.inner.styling.set.disconnect(handler)
    }

    pub fn take_style_error(&self) -> Option<WidgetStyleError> {
        self.inner.styling.error.borrow_mut().take()
    }
}

fn gdk_color_rgba(color: &crate::gdk_values::GdkColor) -> crate::color::GdkRgba {
    let channel = |value: u16| f64::from(value) / f64::from(u16::MAX);
    crate::color::GdkRgba::new(
        channel(color.red),
        channel(color.green),
        channel(color.blue),
        1.0,
    )
}
