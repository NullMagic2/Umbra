//! Module: hex_toolkit.expander
//! Purpose: Own an expandable content/title pair and box-gadget geometry.
//! Created: 2026-10-06
//! Architecture: WidgetState parent claims and committed signals feed the box-gadget core; a weak
//! WidgetClass measures and paints the expander, title and arrow CSS nodes, allocates children,
//! owns the title event window, multipress gesture, focus sites and drag expand timer.
//! Derives from GTK 3.24.52 gtkexpander.c, gtkboxgadget.c and gtksizerequest.c (GTK
//! contributors, LGPL-2.0-or-later); independent Rust implementation.

use crate::container::{CssBoxExtents, draw_css_box, draw_css_outline, draw_css_style_box};
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::GdkWindow;
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::MAX_PIXEL_COUNT;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::{PathError, PathPoint};
use crate::widget::{
    Label, PropertyChange, WidgetChange, WidgetClass, WidgetClassError, WidgetDragDestinationEvent,
    WidgetDragLeave, WidgetDraw, WidgetError, WidgetEvent, WidgetFocusDirection,
    WidgetFocusRequest, WidgetNativeClassFuture, WidgetNativeError, WidgetParentError, WidgetState,
    WidgetStateFlags,
};
use crate::widget_layout::{
    WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutDirection, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use crate::widget_path::WidgetPathState;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Exactly one content and one independently owned title slot.
pub const EXPANDER_SLOT_COUNT: usize = 2;
/// GtkExpander expander-size style property default, the arrow request without CSS minimum.
pub const EXPANDER_DEFAULT_ARROW_SIZE: u32 = 12;
/// GTK expands a collapsed expander after a drag hovers over it this long.
pub const EXPANDER_DRAG_EXPAND_TIMEOUT_MS: u64 = 500;
const TITLE_NODE: &str = "title";
const ARROW_NODE: &str = "arrow";
const ARROW_CLASS: &str = "horizontal";
// gtk_css_image_builtin_draw_expander: one-pixel stroke, three-pixel minimum diameter and the
// stroke overshoot past the triangle tip, 1/tan(pi/8) half widths.
const ARROW_LINE_WIDTH: f64 = 1.0;
const ARROW_MINIMUM_DIAMETER: f64 = 3.0;

/// Concrete semantic admission slot.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpanderSlot {
    Content,
    Label,
}

impl ExpanderSlot {
    fn index(self) -> usize {
        match self {
            Self::Content => 0,
            Self::Label => 1,
        }
    }
}

/// Cause of a committed change.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpanderChangeKind {
    Slot(ExpanderSlot),
    Expanded,
    Spacing,
    LabelFill,
    ResizeToplevel,
    UseUnderline,
    UseMarkup,
    /// Resolved direction changed.
    Direction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpanderChange {
    pub kind: ExpanderChangeKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpanderProperty {
    Expanded,
    Label,
    LabelWidget,
    LabelFill,
    ResizeToplevel,
    Spacing,
    UseUnderline,
    UseMarkup,
}

impl ExpanderProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Expanded => "expanded",
            Self::Label => "label",
            Self::LabelWidget => "label-widget",
            Self::LabelFill => "label-fill",
            Self::ResizeToplevel => "resize-toplevel",
            Self::Spacing => "spacing",
            Self::UseUnderline => "use-underline",
            Self::UseMarkup => "use-markup",
        }
    }
}

#[derive(Clone)]
pub enum ExpanderPropertyValue {
    Bool(bool),
    Spacing(u32),
    Label(Option<String>),
    Widget(Option<OwnedWidget>),
}

#[derive(Clone)]
pub struct ExpanderPropertyChange {
    pub property: ExpanderProperty,
    pub previous: ExpanderPropertyValue,
    pub current: ExpanderPropertyValue,
}

#[derive(Clone)]
pub struct ExpanderActivation {
    pub expander: Expander,
}

pub trait ExpanderClass {
    fn activate(&self, expander: &Expander) -> Result<(), ExpanderError> {
        expander.set_expanded(!expander.expanded())
    }
}

struct DefaultExpanderClass;

impl ExpanderClass for DefaultExpanderClass {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExpanderError {
    Widget(WidgetError),
    /// A measurement provider returned an inconsistent request.
    InvalidRequest,
    /// Signed logical arithmetic exceeds the supported range.
    ArithmeticOverflow,
    WrongProperty,
    Geometry(GeometryError),
    /// A captured allocation no longer describes this expander: another expander, a committed
    /// expander or child change (also reverted), reparenting, destruction or drop.
    Stale(crate::widget_object::WidgetAncestryError),
}

impl From<WidgetError> for ExpanderError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<GeometryError> for ExpanderError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl fmt::Display for ExpanderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "expander rejected: {self:?}")
    }
}

impl std::error::Error for ExpanderError {}

struct Child {
    object: OwnedWidget,
    handler: HandlerId,
}

impl Child {
    fn widget(&self) -> WidgetState {
        self.object.widget_state()
    }
}

struct State {
    children: [Option<Child>; EXPANDER_SLOT_COUNT],
    expanded: bool,
    use_underline: bool,
    use_markup: bool,
    /// Retained deprecated property; GTK3.24.52 gadget layout does not use it.
    spacing: u32,
    /// Retained property with no layout effect since GTK3.20.
    label_fill: bool,
    resize_toplevel: bool,
    direction: WidgetLayoutDirection,
}

struct Inner {
    class: Rc<dyn ExpanderClass>,
    owner: OwnerId,
    activated: Signal<ExpanderActivation>,
    property: Signal<ExpanderPropertyChange>,
    widget: WidgetState,
    state: RefCell<State>,
    changed: Signal<ExpanderChange>,
    base_handler: RefCell<Option<HandlerId>>,
    event_window: RefCell<Option<GdkWindow>>,
    title_border: Cell<GdkRectangle>,
    prelight: Cell<bool>,
    press: RefCell<Option<crate::gesture::Gesture>>,
    expand_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    class_error: RefCell<Option<WidgetClassError>>,
}

impl Inner {
    fn release(&self, child: Child, destroy: bool) {
        let widget = child.widget();
        widget.disconnect_changed(child.handler);
        widget.release_container_parent(self.owner);
        if destroy {
            widget.destroy();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.get_mut().take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(press) = self.press.get_mut().take() {
            let _ = press.controller().detach();
        }
        for child in std::mem::take(&mut self.state.get_mut().children)
            .into_iter()
            .flatten()
        {
            self.release(child, false);
        }
    }
}

/// Owning expandable widget. Explicit destruction destroys detached child states;
/// final body drop only releases claims. Capture weak handles in its own callbacks.
#[derive(Clone)]
pub struct Expander {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakExpander {
    inner: Weak<Inner>,
}

impl WeakExpander {
    pub fn upgrade(&self) -> Option<Expander> {
        self.inner.upgrade().map(|inner| Expander { inner })
    }
}

impl Default for Expander {
    fn default() -> Self {
        Self::with_class(Rc::new(DefaultExpanderClass))
    }
}

impl WidgetObject for Expander {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<crate::widget_object::WidgetActivationReceipt> {
        Some(crate::widget_object::WidgetActivationReceipt::new(
            self.activate(),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: crate::widget_object::WidgetActivationObserver,
    ) -> Result<
        Option<crate::widget_object::WidgetActivationConnection>,
        crate::widget_object::WidgetActivationError,
    > {
        let source = self.clone();
        let handler = self.connect_activate(move |_| callback());
        Ok(Some(crate::widget_object::WidgetActivationConnection::new(
            self.widget(),
            move || {
                source.disconnect_activate(handler);
            },
        )))
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// GtkBin add: the content slot, refused while occupied.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        if self.child(ExpanderSlot::Content).is_some() {
            return Err(crate::widget_object::WidgetChildAdditionError::Refused);
        }
        self.set_child(ExpanderSlot::Content, Some(child.clone()))
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_expander_remove: the label widget or the content.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let slot = [ExpanderSlot::Content, ExpanderSlot::Label]
            .into_iter()
            .find(|slot| {
                self.child(*slot)
                    .is_some_and(|entry| entry.widget_state().shares_state_with(&target))
            })
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.set_child(slot, None)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        Ok(state
            .children
            .iter()
            .flatten()
            .map(|child| child.object.clone())
            .collect())
    }
}

fn notified_properties(kind: ExpanderChangeKind) -> &'static [ExpanderProperty] {
    match kind {
        ExpanderChangeKind::Expanded => &[ExpanderProperty::Expanded],
        ExpanderChangeKind::Spacing => &[ExpanderProperty::Spacing],
        ExpanderChangeKind::LabelFill => &[ExpanderProperty::LabelFill],
        ExpanderChangeKind::ResizeToplevel => &[ExpanderProperty::ResizeToplevel],
        ExpanderChangeKind::UseUnderline => &[ExpanderProperty::UseUnderline],
        ExpanderChangeKind::UseMarkup => &[ExpanderProperty::UseMarkup],
        ExpanderChangeKind::Slot(ExpanderSlot::Label) => {
            &[ExpanderProperty::Label, ExpanderProperty::LabelWidget]
        }
        ExpanderChangeKind::Slot(ExpanderSlot::Content) | ExpanderChangeKind::Direction => &[],
    }
}

impl Expander {
    /// gtk_expander_init: focusable and windowless, a drag destination tracking motion, with the
    /// title multipress gesture; class hooks run the expander's activate.
    pub fn with_class(class: Rc<dyn ExpanderClass>) -> Self {
        let expander = Self {
            inner: Rc::new_cyclic(|weak| {
                let widget = WidgetState::with_builtin_class(
                    Rc::new(ExpanderWidgetClass(weak.clone())),
                    "GtkExpander",
                    "expander",
                );
                let direction = widget.direction();
                Inner {
                    class,
                    owner: OwnerId::new(),
                    activated: Signal::new(),
                    property: Signal::new(),
                    widget,
                    state: RefCell::new(State {
                        children: [None, None],
                        expanded: false,
                        use_underline: false,
                        use_markup: false,
                        spacing: 0,
                        label_fill: false,
                        resize_toplevel: false,
                        direction,
                    }),
                    changed: Signal::new(),
                    base_handler: RefCell::new(None),
                    event_window: RefCell::new(None),
                    title_border: Cell::new(GdkRectangle::default()),
                    prelight: Cell::new(false),
                    press: RefCell::new(None),
                    expand_timer: RefCell::new(None),
                    class_error: RefCell::new(None),
                }
            }),
        };
        let widget = expander.widget();
        widget
            .set_can_focus(true)
            .expect("fresh focusable expander");
        widget
            .drag_dest_set(
                crate::widget::WidgetDragDefaults::new(0).expect("empty drag defaults"),
                None,
                crate::gdk_drag::GdkDragActions::new([]),
            )
            .expect("fresh expander drag destination");
        widget
            .drag_dest_set_track_motion(true)
            .expect("fresh expander drag motion");
        expander
            .install_press_gesture()
            .expect("fresh expander title gesture");
        widget
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::TOGGLE_BUTTON);
        let body_source = expander.downgrade();
        widget
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = expander.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                let Some(expander) = weak.upgrade() else {
                    return;
                };
                if matches!(change, WidgetChange::Destroyed) {
                    expander.destroy_children();
                } else {
                    let _ = expander.widget().queue_resize();
                    let _ = expander.widget().queue_draw();
                }
            })
            .expect("new expander state is live");
        expander.inner.base_handler.replace(Some(handler));
        expander
    }

    /// Construct hidden, sensitive and collapsed with a visible plain Label.
    /// Markup and native mnemonic registration remain separate.
    pub fn new(label: Option<&str>) -> Result<Self, ExpanderError> {
        let expander = Self::default();
        if let Some(label) = label {
            expander.set_label(Some(label))?;
        }
        Ok(expander)
    }

    pub fn new_with_mnemonic(label: Option<&str>) -> Result<Self, ExpanderError> {
        let expander = Self::new(label)?;
        expander.set_use_underline(true)?;
        Ok(expander)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakExpander {
        WeakExpander {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Read an admitted body, including concealed content.
    pub fn child(&self, slot: ExpanderSlot) -> Option<OwnedWidget> {
        let state = self.inner.state.borrow();
        state.children[slot.index()]
            .as_ref()
            .map(|child| child.object.clone())
    }

    /// Current literal Label text, or None for absent/custom title bodies.
    pub fn label(&self) -> Option<String> {
        self.child(ExpanderSlot::Label)?
            .downcast_ref::<Label>()
            .map(Label::label)
    }

    pub fn label_widget(&self) -> Option<OwnedWidget> {
        self.child(ExpanderSlot::Label)
    }

    pub fn expanded(&self) -> bool {
        self.inner.state.borrow().expanded
    }

    pub fn spacing(&self) -> u32 {
        self.inner.state.borrow().spacing
    }

    pub fn label_fill(&self) -> bool {
        self.inner.state.borrow().label_fill
    }

    pub fn resize_toplevel(&self) -> bool {
        self.inner.state.borrow().resize_toplevel
    }

    pub fn use_underline(&self) -> bool {
        self.inner.state.borrow().use_underline
    }

    pub fn use_markup(&self) -> bool {
        self.inner.state.borrow().use_markup
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.inner.state.borrow().direction
    }

    pub fn property(&self, property: ExpanderProperty) -> ExpanderPropertyValue {
        match property {
            ExpanderProperty::Expanded => ExpanderPropertyValue::Bool(self.expanded()),
            ExpanderProperty::LabelFill => ExpanderPropertyValue::Bool(self.label_fill()),
            ExpanderProperty::ResizeToplevel => ExpanderPropertyValue::Bool(self.resize_toplevel()),
            ExpanderProperty::Spacing => ExpanderPropertyValue::Spacing(self.spacing()),
            ExpanderProperty::UseUnderline => ExpanderPropertyValue::Bool(self.use_underline()),
            ExpanderProperty::UseMarkup => ExpanderPropertyValue::Bool(self.use_markup()),
            ExpanderProperty::Label => ExpanderPropertyValue::Label(self.label()),
            ExpanderProperty::LabelWidget => ExpanderPropertyValue::Widget(self.label_widget()),
        }
    }

    pub fn set_property(
        &self,
        property: ExpanderProperty,
        value: ExpanderPropertyValue,
    ) -> Result<(), ExpanderError> {
        use ExpanderPropertyValue::{Bool, Label, Spacing, Widget};
        // g_object_set freezes notify: repeated names merge into one, newest first.
        let _freeze = self.widget().freeze_notify();
        match (property, value) {
            (ExpanderProperty::UseMarkup, Bool(value)) => self.set_use_markup(value),
            (ExpanderProperty::UseUnderline, Bool(value)) => self.set_use_underline(value),
            (ExpanderProperty::Expanded, Bool(value)) => self.set_expanded(value),
            (ExpanderProperty::LabelFill, Bool(value)) => self.set_label_fill(value),
            (ExpanderProperty::ResizeToplevel, Bool(value)) => self.set_resize_toplevel(value),
            (ExpanderProperty::Spacing, Spacing(value)) => self.set_spacing(value),
            (ExpanderProperty::Label, Label(value)) => self.set_label(value.as_deref()),
            // g_object_set notifies label-widget even when the setter refuses or keeps it.
            (ExpanderProperty::LabelWidget, Widget(value)) => {
                let result = self.set_label_widget(value);
                if !self.widget().is_destroyed() {
                    self.widget()
                        .notify_property(ExpanderProperty::LabelWidget.name());
                }
                result
            }
            _ => Err(ExpanderError::WrongProperty),
        }
    }

    // Queues layout and paint, requests the toplevel resize, then notifies the content's
    // child-visible change, changed observers and properties, in that order.
    fn publish(
        &self,
        kind: ExpanderChangeKind,
        previous: Vec<(ExpanderProperty, ExpanderPropertyValue)>,
        resize: bool,
        visibility: Option<(WidgetState, PropertyChange<bool>)>,
    ) {
        if resize {
            let _ = self.widget().queue_resize();
        }
        if !matches!(
            kind,
            ExpanderChangeKind::UseMarkup
                | ExpanderChangeKind::UseUnderline
                | ExpanderChangeKind::ResizeToplevel
        ) {
            let _ = self.widget().queue_draw();
        }
        if kind == ExpanderChangeKind::Expanded {
            self.request_toplevel_resize();
        }
        if let Some((widget, change)) = visibility {
            widget.emit_child_visible_change(change);
        }
        self.inner.changed.emit(&ExpanderChange { kind });
        {
            // One freeze, as gtk_expander_set_label_widget: names are requested in GTK's order
            // (label-widget, then label), so the newest-first thaw matches the typed order.
            let _freeze = self.widget().freeze_notify();
            for (property, _) in previous.iter().rev() {
                self.widget().notify_property(property.name());
            }
        }
        for (property, previous) in previous {
            let current = self.property(property);
            self.inner.property.emit(&ExpanderPropertyChange {
                property,
                previous,
                current,
            });
        }
    }

    fn previous_values(
        &self,
        kind: ExpanderChangeKind,
    ) -> Vec<(ExpanderProperty, ExpanderPropertyValue)> {
        notified_properties(kind)
            .iter()
            .map(|property| (*property, self.property(*property)))
            .collect()
    }

    // Applies one changed-only edit; content child-visibility follows the expanded state.
    fn update(
        &self,
        kind: ExpanderChangeKind,
        edit: impl FnOnce(&mut State) -> bool,
    ) -> Result<(), ExpanderError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let previous = self.previous_values(kind);
        let (resize, visibility) = {
            let mut state = self.inner.state.borrow_mut();
            if !edit(&mut state) {
                return Ok(());
            }
            let content = state.children[ExpanderSlot::Content.index()]
                .as_ref()
                .map(Child::widget);
            let label_present = state.children[ExpanderSlot::Label.index()].is_some();
            let visibility = match (&content, kind) {
                (Some(widget), ExpanderChangeKind::Expanded) => widget
                    .commit_child_visible_for_parent(self.inner.owner, state.expanded)?
                    .map(|change| (widget.clone(), change)),
                _ => None,
            };
            let resize = match kind {
                ExpanderChangeKind::ResizeToplevel
                | ExpanderChangeKind::UseMarkup
                | ExpanderChangeKind::UseUnderline => false,
                ExpanderChangeKind::Expanded => content.is_some(),
                ExpanderChangeKind::LabelFill => label_present,
                _ => true,
            };
            (resize, visibility)
        };
        self.publish(kind, previous, resize, visibility);
        Ok(())
    }

    pub fn set_use_underline(&self, enabled: bool) -> Result<(), ExpanderError> {
        self.set_label_policy(enabled, false)
    }

    pub fn set_use_markup(&self, enabled: bool) -> Result<(), ExpanderError> {
        self.set_label_policy(enabled, true)
    }

    // The policy also applies to a plain Label title; a custom title body is not coerced.
    fn set_label_policy(&self, enabled: bool, markup: bool) -> Result<(), ExpanderError> {
        let current = if markup {
            self.use_markup()
        } else {
            self.use_underline()
        };
        if current == enabled {
            return Ok(());
        }
        let label = self.child(ExpanderSlot::Label);
        if let Some(label) = label
            .as_ref()
            .and_then(|label| label.downcast_ref::<Label>())
        {
            if markup {
                label.set_use_markup(enabled)?;
            } else {
                label.set_use_underline(enabled)?;
            }
        }
        if markup {
            self.update(ExpanderChangeKind::UseMarkup, |state| {
                std::mem::replace(&mut state.use_markup, enabled) != enabled
            })
        } else {
            self.update(ExpanderChangeKind::UseUnderline, |state| {
                std::mem::replace(&mut state.use_underline, enabled) != enabled
            })
        }
    }

    fn adopt(
        &self,
        slot: ExpanderSlot,
        object: &OwnedWidget,
    ) -> Result<(Child, Option<PropertyChange<bool>>), ExpanderError> {
        let widget = object.widget_state();
        widget.claim_container_parent(self.inner.owner, &self.widget())?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let Some(expander) = weak.upgrade() {
                expander.child_changed(slot, change);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        let child = Child {
            object: object.clone(),
            handler,
        };
        if slot != ExpanderSlot::Content {
            return Ok((child, None));
        }
        match widget.commit_child_visible_for_parent(self.inner.owner, self.expanded()) {
            Ok(change) => Ok((child, change)),
            Err(error) => {
                self.inner.release(child, false);
                Err(error.into())
            }
        }
    }

    // A destroyed child is detached; other changes re-assert content visibility and relayout.
    fn child_changed(&self, slot: ExpanderSlot, change: &WidgetChange) {
        if matches!(change, WidgetChange::Destroyed) {
            let _ = self.set_child(slot, None);
            return;
        }
        let content = self
            .child(ExpanderSlot::Content)
            .filter(|_| slot == ExpanderSlot::Content);
        let visibility = content.and_then(|content| {
            let widget = content.widget_state();
            let change = widget
                .commit_child_visible_for_parent(self.inner.owner, self.expanded())
                .ok()??;
            Some((widget, change))
        });
        let _ = self.widget().queue_resize();
        let _ = self.widget().queue_draw();
        if let Some((widget, change)) = visibility {
            widget.emit_child_visible_change(change);
        }
    }

    /// Replace a slot through parent transitions (unparent old, set_parent new) with a live, cycle
    /// safe body. Exact reuse is a no-op; detached content restores ChildVisible=true.
    pub fn set_child(
        &self,
        slot: ExpanderSlot,
        object: Option<OwnedWidget>,
    ) -> Result<(), ExpanderError> {
        let same = match (self.child(slot), &object) {
            (None, None) => true,
            (Some(old), Some(new)) => old.widget_state().shares_state_with(&new.widget_state()),
            _ => false,
        };
        if same {
            return Ok(());
        }
        let kind = ExpanderChangeKind::Slot(slot);
        let previous = self.previous_values(kind);
        let mut transitions = Vec::new();
        let old = self.child(slot).map(|old| old.widget_state());
        if let Some(old) = old.filter(|old| !old.is_destroyed()) {
            transitions.push(old.prepare_parent_transition(None)?);
        }
        if let Some(object) = &object {
            let widget = object.widget_state();
            transitions.push(widget.prepare_parent_transition(Some(&self.widget()))?);
        }
        let (replacement, visibility) = match &object {
            Some(object) => {
                let (child, visibility) = self.adopt(slot, object)?;
                (
                    Some(child),
                    visibility.map(|change| (object.widget_state(), change)),
                )
            }
            None => (None, None),
        };
        let retired = std::mem::replace(
            &mut self.inner.state.borrow_mut().children[slot.index()],
            replacement,
        );
        if let Some(child) = retired {
            self.inner.release(child, false);
        }
        let published: Vec<_> = transitions
            .into_iter()
            .map(|transition| transition.publish_now())
            .collect();
        self.publish(kind, previous, true, visibility);
        for result in published {
            result.map_err(WidgetParentError::into_widget_error)?;
        }
        Ok(())
    }

    /// Replace the title body without changing expansion.
    pub fn set_label_widget(&self, object: Option<OwnedWidget>) -> Result<(), ExpanderError> {
        self.set_child(ExpanderSlot::Label, object)
    }

    /// A new shown Label with the current underline/markup policies replaces the title (None
    /// removes it); label is then notified again, after set_label_widget's notifications.
    pub fn set_label(&self, text: Option<&str>) -> Result<(), ExpanderError> {
        // Terminal destroy: a destroyed expander keeps its title and notifies nothing.
        self.widget().ensure_live()?;
        let object = match text {
            Some(text) => {
                let label = Label::new(text);
                label.set_use_underline(self.use_underline())?;
                label.set_use_markup(self.use_markup())?;
                label.widget().set_visible(true)?;
                Some(OwnedWidget::new(label))
            }
            None => None,
        };
        self.set_label_widget(object)?;
        self.widget()
            .notify_property(ExpanderProperty::Label.name());
        let current = self.property(ExpanderProperty::Label);
        self.inner.property.emit(&ExpanderPropertyChange {
            property: ExpanderProperty::Label,
            previous: current.clone(),
            current,
        });
        Ok(())
    }

    /// Change disclosure, committing content input gating before callbacks.
    pub fn set_expanded(&self, expanded: bool) -> Result<(), ExpanderError> {
        self.update(ExpanderChangeKind::Expanded, |state| {
            std::mem::replace(&mut state.expanded, expanded) != expanded
        })
    }

    /// Store nonnegative deprecated spacing within GTK's signed range.
    pub fn set_spacing(&self, spacing: u32) -> Result<(), ExpanderError> {
        if spacing > MAX_PIXEL_COUNT {
            return Err(ExpanderError::ArithmeticOverflow);
        }
        self.update(ExpanderChangeKind::Spacing, |state| {
            std::mem::replace(&mut state.spacing, spacing) != spacing
        })
    }

    /// Store source property without inventing a layout effect.
    pub fn set_label_fill(&self, fill: bool) -> Result<(), ExpanderError> {
        self.update(ExpanderChangeKind::LabelFill, |state| {
            std::mem::replace(&mut state.label_fill, fill) != fill
        })
    }

    /// Changed-only policy for actual realized top-level height requests.
    pub fn set_resize_toplevel(&self, resize: bool) -> Result<(), ExpanderError> {
        self.update(ExpanderChangeKind::ResizeToplevel, |state| {
            std::mem::replace(&mut state.resize_toplevel, resize) != resize
        })
    }

    /// Resolve caller direction for leading title placement and mirrored arrow.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), ExpanderError> {
        self.update(ExpanderChangeKind::Direction, |state| {
            std::mem::replace(&mut state.direction, direction) != direction
        })
    }

    /// Explicit user activation toggles disclosure through real ancestor eligibility.
    pub fn activate(&self) -> Result<(), ExpanderError> {
        self.widget().ensure_interactive()?;
        self.emit_activate()
    }

    /// Emits activate to observers, then runs the class handler last.
    pub fn emit_activate(&self) -> Result<(), ExpanderError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        self.inner.activated.emit(&ExpanderActivation {
            expander: self.clone(),
        });
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let class = self.inner.class.clone();
        class.activate(self)
    }

    pub fn connect_activate(&self, callback: impl Fn(&ExpanderActivation) + 'static) -> HandlerId {
        self.inner.activated.connect(callback)
    }

    pub fn disconnect_activate(&self, handler: HandlerId) -> bool {
        self.inner.activated.disconnect(handler)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ExpanderPropertyChange) + 'static,
    ) -> HandlerId {
        self.inner.property.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.inner.property.disconnect(handler)
    }

    /// Observe committed state; weak self captures avoid ownership cycles.
    pub fn connect_changed(&self, callback: impl Fn(&ExpanderChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    fn destroy_children(&self) {
        let children = std::mem::take(&mut self.inner.state.borrow_mut().children);
        for child in children.into_iter().flatten() {
            self.inner.release(child, true);
        }
        // As GObject dispose: activate loses every handler, pending ones included.
        self.inner.activated.disconnect_all();
    }

    // GTK resizes a realized toplevel by the content height when disclosure changes.
    fn request_toplevel_resize(&self) {
        let Some(content) = self.child(ExpanderSlot::Content) else {
            return;
        };
        if !self.resize_toplevel() || !self.widget().get_realized() {
            return;
        }
        let Ok(Some(window)) = self.widget().containing_window() else {
            return;
        };
        if !window.widget().get_realized() {
            return;
        }
        // Expanding adds the content's minimum height for its allocated width; collapsing removes
        // its allocated height, as gtk_expander_resize_toplevel does.
        let content = content.widget_state();
        let allocation = content.allocation();
        let expanded = self.expanded();
        let delta = if expanded {
            let Ok(request) = content.preferred_axis(WidgetLayoutAxis::Vertical, allocation.width)
            else {
                return;
            };
            request.minimum
        } else {
            allocation.height.saturating_neg()
        };
        let weak = self.downgrade();
        let current = move || {
            weak.upgrade().is_some_and(|expander| {
                expander.expanded() == expanded && expander.widget().get_realized()
            })
        };
        let _ = window.queue_relative_height_resize(delta, Rc::new(current));
    }
}

/// Raw preferred request: aggregated baselines can give natural<minimum and are preserved.
/// Application measurements need nonnegative minimum/natural and valid baselines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpanderRequest {
    /// Minimum logical extent.
    pub minimum: u32,
    pub natural: u32,
    /// Paired vertical baselines, or None when unavailable.
    pub baselines: Option<WidgetBaselines>,
    pub expand: bool,
}

impl ExpanderRequest {
    /// Validate an application request; aggregation itself may preserve raw ordering.
    pub fn new(
        minimum: u32,
        natural: u32,
        baselines: Option<WidgetBaselines>,
        expand: bool,
    ) -> Result<Self, ExpanderError> {
        let request = Self {
            minimum,
            natural,
            baselines,
            expand,
        };
        request.validate()?;
        Ok(request)
    }

    const ZERO: Self = Self {
        minimum: 0,
        natural: 0,
        baselines: None,
        expand: false,
    };

    fn validate(self) -> Result<(), ExpanderError> {
        let baselines_valid = self.baselines.is_none_or(|baselines| {
            baselines.minimum >= 0
                && baselines.natural >= 0
                && baselines.minimum as u32 <= self.minimum
                && baselines.natural as u32 <= self.natural
        });
        if self.natural > MAX_PIXEL_COUNT || self.natural < self.minimum || !baselines_valid {
            return Err(ExpanderError::InvalidRequest);
        }
        Ok(())
    }
}

/// Explicit resolved arrow gadget requests, including its own CSS extents. Root
/// and title CSS box extents/minima are external; zero requests form an unstyled core.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpanderArrowMetrics {
    pub horizontal: ExpanderRequest,
    pub vertical: ExpanderRequest,
}

impl Default for ExpanderArrowMetrics {
    fn default() -> Self {
        Self {
            horizontal: ExpanderRequest::ZERO,
            vertical: ExpanderRequest::ZERO,
        }
    }
}

impl ExpanderArrowMetrics {
    fn validate(self) -> Result<(), ExpanderError> {
        self.horizontal.validate()?;
        self.vertical.validate()?;
        if self.horizontal.baselines.is_some() || self.horizontal.expand || self.vertical.expand {
            return Err(ExpanderError::InvalidRequest);
        }
        Ok(())
    }
}

/// One effective preferred-size query, like the widget boundary beneath GTK box gadgets. None is
/// unconstrained, Some(0) a real constraint.
#[derive(Clone)]
pub struct ExpanderMeasureQuery {
    pub slot: ExpanderSlot,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    /// Counterpart logical allocation, if constrained.
    pub for_size: Option<u32>,
    pub layout: crate::widget_layout::WidgetLayoutProperties,
}

/// An admitted child's raw allocation argument, before its own base alignment,
/// margins, final widget floor and native allocation virtual methods.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpanderChildAllocation {
    pub slot: ExpanderSlot,
    pub bounds: PixelRect,
    pub baseline: Option<i32>,
}

/// Immutable unstyled gadget geometry. Undersized parents keep GTK minimum overflow rather than
/// shrinking; clip when painting overflow. Outer CSS adjustment is caller-owned.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExpanderGeometry {
    pub bounds: PixelRect,
    /// Leading title gadget rectangle, including its CSS box, capped to its natural width.
    pub title: PixelRect,
    pub arrow: PixelRect,
    /// Visible title body allocation, if present.
    pub label: Option<ExpanderChildAllocation>,
    /// Visible expanded content allocation, if present.
    pub content: Option<ExpanderChildAllocation>,
    pub expanded: bool,
    pub direction: WidgetLayoutDirection,
}

impl ExpanderGeometry {
    /// Three logical vertices for a caller-styled filled triangle; a toolkit primitive, not GTK's
    /// themed icon. Path coordinate limits reject geometry outside the paint domain.
    pub fn triangle(self) -> Result<[PathPoint; 3], PathError> {
        let left = self.arrow.x() as f64;
        let top = self.arrow.y() as f64;
        let right = self.arrow.right() as f64;
        let bottom = self.arrow.bottom() as f64;
        let center_x = left + f64::from(self.arrow.width()) / 2.0;
        let center_y = top + f64::from(self.arrow.height()) / 2.0;
        let points = if self.expanded {
            [(left, top), (right, top), (center_x, bottom)]
        } else if self.direction == WidgetLayoutDirection::RightToLeft {
            [(right, top), (right, bottom), (left, center_y)]
        } else {
            [(left, top), (left, bottom), (right, center_y)]
        };
        Ok([
            PathPoint::new(points[0].0, points[0].1)?,
            PathPoint::new(points[1].0, points[1].1)?,
            PathPoint::new(points[2].0, points[2].1)?,
        ])
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Node {
    Root,
    Title,
    Arrow,
    Child(ExpanderSlot),
}

#[derive(Clone, Copy, Eq, PartialEq)]
struct CacheKey {
    node: Node,
    axis: WidgetLayoutAxis,
    for_size: Option<u32>,
}

// One measurement or allocation pass over the committed children; requests are cached per pass.
struct Operation {
    children: [Option<OwnedWidget>; EXPANDER_SLOT_COUNT],
    expanded: bool,
    direction: WidgetLayoutDirection,
    metrics: ExpanderArrowMetrics,
    title_box: CssBoxExtents,
    cache: Vec<(CacheKey, ExpanderRequest)>,
}

fn checked_extent(value: i64) -> Result<u32, ExpanderError> {
    if !(0..=i64::from(MAX_PIXEL_COUNT)).contains(&value) {
        return Err(ExpanderError::ArithmeticOverflow);
    }
    Ok(value as u32)
}

fn add_origin(origin: i64, offset: u32) -> Result<i64, ExpanderError> {
    origin
        .checked_add(i64::from(offset))
        .ok_or(ExpanderError::ArithmeticOverflow)
}

type Provider<'a> = dyn FnMut(&ExpanderMeasureQuery) -> Result<ExpanderRequest, ExpanderError> + 'a;

impl Operation {
    fn new(expander: &Expander, metrics: ExpanderArrowMetrics) -> Result<Self, ExpanderError> {
        if expander.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        metrics.validate()?;
        Ok(Self {
            children: [
                expander.child(ExpanderSlot::Content),
                expander.child(ExpanderSlot::Label),
            ],
            expanded: expander.expanded(),
            direction: expander.direction(),
            metrics,
            title_box: CssBoxExtents::default(),
            cache: Vec::new(),
        })
    }

    fn title_extra(&self, axis: WidgetLayoutAxis) -> u32 {
        let extra = match axis {
            WidgetLayoutAxis::Horizontal => self.title_box.left + self.title_box.right,
            WidgetLayoutAxis::Vertical => self.title_box.top + self.title_box.bottom,
        };
        extra.max(0) as u32
    }

    // The title gadget raises its content to the CSS minimum and adds its box, as GTK gadgets do.
    fn title_outer(
        &self,
        axis: WidgetLayoutAxis,
        content: ExpanderRequest,
    ) -> Result<ExpanderRequest, ExpanderError> {
        let minimum = match axis {
            WidgetLayoutAxis::Horizontal => self.title_box.min_width,
            WidgetLayoutAxis::Vertical => self.title_box.min_height,
        }
        .max(0) as u32;
        let extra = i64::from(self.title_extra(axis));
        let outer = |value: u32| checked_extent(i64::from(value.max(minimum)) + extra);
        let top = self.title_box.top.max(0);
        Ok(ExpanderRequest {
            minimum: outer(content.minimum)?,
            natural: outer(content.natural)?,
            baselines: content.baselines.map(|baselines| WidgetBaselines {
                minimum: baselines.minimum.saturating_add(top),
                natural: baselines.natural.saturating_add(top),
            }),
            expand: content.expand,
        })
    }

    fn rtl(&self) -> bool {
        self.direction == WidgetLayoutDirection::RightToLeft
    }

    fn visible(&self, slot: ExpanderSlot) -> bool {
        self.children[slot.index()].as_ref().is_some_and(|child| {
            let widget = child.widget_state();
            widget.is_visible() && widget.is_child_visible() && !widget.is_destroyed()
        })
    }

    // Children of a container gadget in packing order, and its packing axis.
    fn nodes(&self, node: Node) -> (Vec<Node>, WidgetLayoutAxis) {
        match node {
            Node::Root => {
                let mut nodes = vec![Node::Title];
                if self.expanded && self.visible(ExpanderSlot::Content) {
                    nodes.push(Node::Child(ExpanderSlot::Content));
                }
                (nodes, WidgetLayoutAxis::Vertical)
            }
            _ => {
                let label = Node::Child(ExpanderSlot::Label);
                let nodes = match (self.visible(ExpanderSlot::Label), self.rtl()) {
                    (false, _) => vec![Node::Arrow],
                    (true, false) => vec![Node::Arrow, label],
                    (true, true) => vec![label, Node::Arrow],
                };
                (nodes, WidgetLayoutAxis::Horizontal)
            }
        }
    }

    fn query(
        &mut self,
        node: Node,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut Provider<'_>,
    ) -> Result<ExpanderRequest, ExpanderError> {
        let key = CacheKey {
            node,
            axis,
            for_size,
        };
        if let Some((_, request)) = self.cache.iter().find(|(cached, _)| *cached == key) {
            return Ok(*request);
        }
        let result = match node {
            Node::Arrow => match axis {
                WidgetLayoutAxis::Horizontal => self.metrics.horizontal,
                WidgetLayoutAxis::Vertical => self.metrics.vertical,
            },
            Node::Child(slot) => match &self.children[slot.index()] {
                Some(child) if self.visible(slot) => {
                    let query = ExpanderMeasureQuery {
                        slot,
                        object: child.downgrade(),
                        axis,
                        for_size,
                        layout: child.widget_state().layout_properties(),
                    };
                    let mut request = provider(&query)?;
                    request.validate()?;
                    if axis == WidgetLayoutAxis::Horizontal && request.baselines.is_some() {
                        return Err(ExpanderError::InvalidRequest);
                    }
                    request.expand = query.layout.expansion(axis).resolve(request.expand);
                    request
                }
                _ => ExpanderRequest::ZERO,
            },
            Node::Root => self.aggregate(node, axis, for_size, provider)?,
            Node::Title => {
                let counter = match axis {
                    WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
                    WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
                };
                let inner = for_size.map(|size| size.saturating_sub(self.title_extra(counter)));
                let content = self.aggregate(node, axis, inner, provider)?;
                self.title_outer(axis, content)?
            }
        };
        self.cache.push((key, result));
        Ok(result)
    }

    // Box-gadget request: sums along the packing axis, otherwise maxima with baseline alignment.
    fn aggregate(
        &mut self,
        node: Node,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut Provider<'_>,
    ) -> Result<ExpanderRequest, ExpanderError> {
        let (nodes, orientation) = self.nodes(node);
        if axis == orientation {
            let (mut minimum, mut natural) = (0_i64, 0_i64);
            for child in nodes {
                let request = self.query(child, axis, for_size, provider)?;
                minimum += i64::from(request.minimum);
                natural += i64::from(request.natural);
            }
            return Ok(ExpanderRequest {
                minimum: checked_extent(minimum)?,
                natural: checked_extent(natural)?,
                baselines: None,
                expand: false,
            });
        }
        let sizes = match for_size {
            Some(size) => Some(self.distribute(node, None, size, provider)?),
            None => None,
        };
        let (mut total_min, mut total_nat) = (0_i64, 0_i64);
        let mut above_min = None::<i64>;
        let (mut below_min, mut above_nat, mut below_nat) = (0_i64, 0_i64, 0_i64);
        for (index, child) in nodes.into_iter().enumerate() {
            let size = sizes.as_ref().map(|sizes| sizes[index]);
            let request = self.query(child, axis, size, provider)?;
            let (minimum, natural) = (i64::from(request.minimum), i64::from(request.natural));
            if let Some(baselines) = request.baselines {
                let (base_min, base_nat) =
                    (i64::from(baselines.minimum), i64::from(baselines.natural));
                above_min = Some(above_min.unwrap_or(0).max(base_min));
                below_min = below_min.max(minimum - base_min);
                above_nat = above_nat.max(base_nat);
                below_nat = below_nat.max(natural - base_nat);
            } else {
                total_min = total_min.max(minimum);
                total_nat = total_nat.max(natural);
            }
        }
        let baselines = match above_min {
            Some(above_min) => {
                total_min = total_min.max(above_min + below_min);
                total_nat = total_nat.max(above_nat + below_nat);
                let minimum = checked_extent(above_min + (total_min - above_min - below_min) / 2)?;
                let natural = checked_extent(above_nat + (total_nat - above_nat - below_nat) / 2)?;
                Some(WidgetBaselines {
                    minimum: minimum as i32,
                    natural: natural as i32,
                })
            }
            None => None,
        };
        Ok(ExpanderRequest {
            minimum: checked_extent(total_min)?,
            natural: checked_extent(total_nat)?,
            baselines,
            expand: false,
        })
    }

    // GTK box-gadget distribution: minima, then natural gaps smallest first, then expand shares.
    fn distribute(
        &mut self,
        node: Node,
        for_size: Option<u32>,
        size: u32,
        provider: &mut Provider<'_>,
    ) -> Result<Vec<u32>, ExpanderError> {
        let (nodes, orientation) = self.nodes(node);
        // Title sizes arrive as gadget sizes; its children share the content box.
        let (for_size, size) = if node == Node::Title {
            (
                for_size
                    .map(|size| size.saturating_sub(self.title_extra(WidgetLayoutAxis::Vertical))),
                size.saturating_sub(self.title_extra(WidgetLayoutAxis::Horizontal)),
            )
        } else {
            (for_size, size)
        };
        let count = nodes.len();
        let mut requests = Vec::with_capacity(count);
        let mut allocated = Vec::with_capacity(count);
        let mut remaining = i64::from(size);
        for child in nodes {
            let request = self.query(child, orientation, for_size, provider)?;
            allocated.push(i64::from(request.minimum));
            remaining -= i64::from(request.minimum);
            requests.push(request);
        }
        if remaining >= 0 {
            let gap = |index: usize, allocated: &[i64]| {
                (i64::from(requests[index].natural) - allocated[index]).max(0)
            };
            let mut order: Vec<usize> = (0..count).collect();
            order.sort_by_key(|index| gap(*index, &allocated));
            for (position, index) in order.into_iter().enumerate() {
                if remaining <= 0 {
                    break;
                }
                let unvisited = (count - position) as i64;
                let glue = (remaining + unvisited - 1) / unvisited;
                let extra = glue.min(i64::from(requests[index].natural) - allocated[index]);
                allocated[index] += extra;
                remaining -= extra;
            }
            let mut expanding = requests.iter().filter(|request| request.expand).count() as i64;
            for (index, request) in requests.iter().enumerate() {
                if remaining <= 0 || expanding == 0 {
                    break;
                }
                if request.expand {
                    let share = remaining / expanding;
                    allocated[index] += share;
                    remaining -= share;
                    expanding -= 1;
                }
            }
        }
        allocated.into_iter().map(checked_extent).collect()
    }

    fn geometry(
        &mut self,
        bounds: PixelRect,
        provider: &mut Provider<'_>,
    ) -> Result<ExpanderGeometry, ExpanderError> {
        let heights =
            self.distribute(Node::Root, Some(bounds.width()), bounds.height(), provider)?;
        let title_height = heights[0];
        let title_width = self
            .query(
                Node::Title,
                WidgetLayoutAxis::Horizontal,
                Some(title_height),
                provider,
            )?
            .natural
            .min(bounds.width());
        let title_x = if self.rtl() {
            add_origin(bounds.x(), bounds.width() - title_width)?
        } else {
            bounds.x()
        };
        let outer = PixelRect::new(title_x, bounds.y(), title_width, title_height)?;
        let widths = self.distribute(Node::Title, Some(outer.height()), outer.width(), provider)?;
        let title = PixelRect::new(
            add_origin(outer.x(), self.title_box.left.max(0) as u32)?,
            add_origin(outer.y(), self.title_box.top.max(0) as u32)?,
            outer
                .width()
                .saturating_sub(self.title_extra(WidgetLayoutAxis::Horizontal)),
            outer
                .height()
                .saturating_sub(self.title_extra(WidgetLayoutAxis::Vertical)),
        )?;
        let mut arrow = PixelRect::new(title.x(), title.y(), 0, 0)?;
        let mut label = None;
        // Rectangles run from the leading edge: left to right, or right to left in RTL.
        let rtl = self.rtl();
        let mut x = if rtl { title.right() } else { title.x() };
        let mut placed: Vec<_> = self.nodes(Node::Title).0.into_iter().zip(widths).collect();
        if rtl {
            placed.reverse();
        }
        for (node, width) in placed {
            if rtl {
                x = x
                    .checked_sub(i64::from(width))
                    .ok_or(ExpanderError::ArithmeticOverflow)?;
            }
            if node == Node::Arrow {
                let height = self
                    .query(
                        Node::Arrow,
                        WidgetLayoutAxis::Vertical,
                        Some(width),
                        provider,
                    )?
                    .natural
                    .min(title.height());
                let y = add_origin(title.y(), (title.height() - height) / 2)?;
                arrow = PixelRect::new(x, y, width, height)?;
            } else {
                label = Some(ExpanderChildAllocation {
                    slot: ExpanderSlot::Label,
                    bounds: PixelRect::new(x, title.y(), width, title.height())?,
                    baseline: None,
                });
            }
            if !rtl {
                x = add_origin(x, width)?;
            }
        }
        let content = match heights.get(1) {
            Some(height) => Some(ExpanderChildAllocation {
                slot: ExpanderSlot::Content,
                bounds: PixelRect::new(
                    bounds.x(),
                    add_origin(bounds.y(), title_height)?,
                    bounds.width(),
                    *height,
                )?,
                baseline: None,
            }),
            None => None,
        };
        Ok(ExpanderGeometry {
            bounds,
            title: outer,
            arrow,
            label,
            content,
            expanded: self.expanded,
            direction: self.direction,
        })
    }
}

impl Expander {
    /// Measures the nested unstyled GTK gadget core with exact contextual requests; providers run
    /// outside borrows.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        metrics: ExpanderArrowMetrics,
        provider: &mut impl FnMut(&ExpanderMeasureQuery) -> Result<ExpanderRequest, ExpanderError>,
    ) -> Result<ExpanderRequest, ExpanderError> {
        Operation::new(self, metrics)?.query(Node::Root, axis, for_size, provider)
    }

    /// Allocates the nested box-gadget core using final counterpart extents; callers do child
    /// allocation and painting.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        metrics: ExpanderArrowMetrics,
        provider: &mut impl FnMut(&ExpanderMeasureQuery) -> Result<ExpanderRequest, ExpanderError>,
    ) -> Result<ExpanderGeometry, ExpanderError> {
        Operation::new(self, metrics)?.geometry(bounds, provider)
    }

    /// allocate retained with weak ownership, the expander's change source and guarded
    /// ancestry; a change while the providers run refuses the geometry.
    pub fn capture_allocation(
        &self,
        bounds: PixelRect,
        metrics: ExpanderArrowMetrics,
        provider: &mut impl FnMut(&ExpanderMeasureQuery) -> Result<ExpanderRequest, ExpanderError>,
    ) -> Result<crate::widget_object::WidgetCapture<ExpanderGeometry>, ExpanderError> {
        let children: Vec<WidgetState> = [ExpanderSlot::Label, ExpanderSlot::Content]
            .into_iter()
            .filter_map(|slot| self.child(slot))
            .map(|child| child.widget_state())
            .collect();
        let capture = crate::widget_object::WidgetCapture::new(&self.widget(), &children, ())
            .map_err(ExpanderError::Stale)?;
        let weak = self.downgrade();
        capture.connect_source(|latch| {
            let handler = self.connect_changed(move |_| latch());
            Box::new(move || {
                if let Some(expander) = weak.upgrade() {
                    expander.disconnect_changed(handler);
                }
            })
        });
        let geometry = self.allocate(bounds, metrics, provider)?;
        capture
            .check(&self.widget())
            .map_err(ExpanderError::Stale)?;
        Ok(capture.with_value(geometry))
    }

    /// activate_at over a captured allocation, admitted only while it is current.
    pub fn activate_current(
        &self,
        capture: &crate::widget_object::WidgetCapture<ExpanderGeometry>,
        x: i64,
        y: i64,
    ) -> Result<bool, ExpanderError> {
        let geometry = *capture
            .current(&self.widget())
            .map_err(ExpanderError::Stale)?;
        self.activate_at(&geometry, x, y)
    }

    /// Primary-title release activation (half-open logical pixels); returns whether the point hit
    /// the title. No native gesture propagation or child focus dispatch.
    pub fn activate_at(
        &self,
        geometry: &ExpanderGeometry,
        x: i64,
        y: i64,
    ) -> Result<bool, ExpanderError> {
        let title = geometry.title;
        if x < title.x() || x >= title.right() || y < title.y() || y >= title.bottom() {
            return Ok(false);
        }
        self.activate()?;
        Ok(true)
    }
}

// The current-focus site and the GTK focus walk order between the expander, title and content.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FocusSite {
    None,
    Widget,
    Label,
    Child,
}

fn next_focus_site(site: FocusSite, direction: WidgetFocusDirection, ltr: bool) -> FocusSite {
    use FocusSite as S;
    use WidgetFocusDirection as D;
    match (site, direction) {
        (S::None, D::TabBackward | D::Left | D::Up) => S::Child,
        (S::None, D::TabForward | D::Down | D::Right) => S::Widget,
        (S::Widget, D::TabBackward | D::Up) => S::None,
        (S::Widget, D::Left) => {
            if ltr {
                S::None
            } else {
                S::Label
            }
        }
        (S::Widget, D::TabForward | D::Down) => S::Label,
        (S::Widget, D::Right) => {
            if ltr {
                S::Label
            } else {
                S::None
            }
        }
        (S::Label, D::TabBackward | D::Up) => S::Widget,
        (S::Label, D::Left) => {
            if ltr {
                S::Widget
            } else {
                S::Child
            }
        }
        (S::Label, D::TabForward | D::Down) => S::Child,
        (S::Label, D::Right) => {
            if ltr {
                S::Child
            } else {
                S::Widget
            }
        }
        (S::Child, D::TabBackward | D::Left | D::Up) => S::Label,
        (S::Child, D::TabForward | D::Down | D::Right) => S::None,
    }
}

/// Styles of the title and arrow sub-nodes; the title follows the expander state with prelight
/// while hovered, and the arrow adds checked while expanded.
struct ExpanderStyles {
    title: crate::css::CssComputedStyle,
    arrow: crate::css::CssComputedStyle,
}

impl Expander {
    fn install_press_gesture(&self) -> Result<(), crate::event_controller::ControllerError> {
        let press = crate::gesture::GestureMultiPress::new(&self.widget())?.gesture();
        press.set_button(crate::gdk_event::GDK_BUTTON_PRIMARY);
        press.set_touch_only(false);
        press
            .controller()
            .set_propagation_phase(crate::event_controller::PropagationPhase::Bubble)?;
        let weak = self.downgrade();
        press.connect_released(move |_| {
            if let Some(expander) = weak
                .upgrade()
                .filter(|expander| expander.inner.prelight.get())
            {
                let _ = expander.widget().activate();
            }
        });
        self.inner.press.replace(Some(press));
        Ok(())
    }

    /// The last measure, allocation or event-window failure of the widget class, cleared on read.
    pub fn take_class_error(&self) -> Option<WidgetClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn record_class_error(&self, error: WidgetClassError) {
        self.inner.class_error.replace(Some(error));
    }

    fn node_styles(&self) -> Result<ExpanderStyles, WidgetClassError> {
        let style_error = |error: crate::style_context::StyleContextError| {
            WidgetClassError::Style(Box::new(error.into()))
        };
        let widget = self.widget();
        widget
            .ensure_computed_style()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let context = widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let flags = widget.get_state_flags().bits();
        let prelight = WidgetStateFlags::PRELIGHT.bits();
        let title_bits = if self.inner.prelight.get() {
            flags | prelight
        } else {
            flags & !prelight
        };
        let checked = WidgetStateFlags::CHECKED.bits();
        let arrow_bits = if self.expanded() {
            title_bits | checked
        } else {
            title_bits & !checked
        };
        let state =
            |bits| WidgetPathState::from_bits(bits).map_err(|_| WidgetClassError::InvalidRequest);
        let (title_flags, arrow_flags) = (state(title_bits)?, state(arrow_bits)?);
        let title = context
            .capture()
            .and_then(|capture| capture.child(TITLE_NODE, &[], title_flags))
            .map_err(style_error)?
            .computed();
        let arrow = context
            .capture()
            .and_then(|capture| capture.child(TITLE_NODE, &[], title_flags))
            .and_then(|capture| capture.child(ARROW_NODE, &[ARROW_CLASS], arrow_flags))
            .map_err(style_error)?
            .computed();
        Ok(ExpanderStyles { title, arrow })
    }

    // GtkBuiltinIcon arrow: the CSS minimum, else expander-size, plus the arrow node box.
    fn arrow_metrics(
        &self,
        styles: &ExpanderStyles,
    ) -> Result<ExpanderArrowMetrics, WidgetClassError> {
        let extents = CssBoxExtents::of_style(&styles.arrow)?;
        let request = |axis, minimum: u32| -> Result<ExpanderRequest, WidgetClassError> {
            let size = if minimum > 0 {
                minimum
            } else {
                EXPANDER_DEFAULT_ARROW_SIZE
            } as i32;
            let outer = extents.request(
                axis,
                WidgetAxisSize {
                    minimum: size,
                    natural: size,
                },
            )?;
            Ok(ExpanderRequest {
                minimum: outer.minimum.max(0) as u32,
                natural: outer.natural.max(0) as u32,
                baselines: None,
                expand: false,
            })
        };
        Ok(ExpanderArrowMetrics {
            horizontal: request(WidgetLayoutAxis::Horizontal, styles.arrow.minimum_width)?,
            vertical: request(WidgetLayoutAxis::Vertical, styles.arrow.minimum_height)?,
        })
    }

    fn class_operation(&self) -> Result<(Operation, ExpanderStyles), WidgetClassError> {
        let styles = self.node_styles()?;
        let metrics = self.arrow_metrics(&styles)?;
        let mut operation =
            Operation::new(self, metrics).map_err(|_| WidgetClassError::InvalidRequest)?;
        operation.title_box = CssBoxExtents::of_style(&styles.title)?;
        Ok((operation, styles))
    }

    // Children report their own widget requests, baselines and computed expansion.
    fn child_request(query: &ExpanderMeasureQuery) -> Result<ExpanderRequest, ExpanderError> {
        let child = query
            .object
            .upgrade()
            .ok_or(ExpanderError::InvalidRequest)?
            .widget_state();
        let for_size = query.for_size.map_or(-1, |size| size as i32);
        let invalid = |_| ExpanderError::InvalidRequest;
        let (size, baselines) = match query.axis {
            WidgetLayoutAxis::Horizontal => (
                child
                    .preferred_axis(WidgetLayoutAxis::Horizontal, for_size)
                    .map_err(invalid)?,
                None,
            ),
            WidgetLayoutAxis::Vertical => {
                let (size, baselines) = child
                    .get_preferred_height_and_baseline_for_width(for_size)
                    .map_err(invalid)?;
                (size, (baselines.minimum >= 0).then_some(baselines))
            }
        };
        let expand = child.compute_expand(query.axis).map_err(invalid)?;
        ExpanderRequest::new(
            size.minimum.max(0) as u32,
            size.natural.max(size.minimum).max(0) as u32,
            baselines,
            expand,
        )
    }

    // The expander node box around the box-gadget core; for-size constraints shrink by it.
    fn measure_class(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<(WidgetAxisSize, Option<WidgetBaselines>), WidgetClassError> {
        let widget = self.widget();
        let root = CssBoxExtents::of(&widget)?;
        let counter = match axis {
            WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
            WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
        };
        let inner = root.content_constraint(counter, for_size);
        let (mut operation, _) = self.class_operation()?;
        let request = operation
            .query(
                Node::Root,
                axis,
                (inner >= 0).then_some(inner as u32),
                &mut Self::child_request,
            )
            .map_err(|_| WidgetClassError::InvalidRequest)?;
        let size = root.request(
            axis,
            WidgetAxisSize {
                minimum: request.minimum as i32,
                natural: request.natural as i32,
            },
        )?;
        let baselines = request.baselines.map(|baselines| WidgetBaselines {
            minimum: root.outer_baseline(baselines.minimum),
            natural: root.outer_baseline(baselines.natural),
        });
        Ok((size, baselines))
    }

    fn class_geometry(
        &self,
        allocation: GdkRectangle,
    ) -> Result<(ExpanderGeometry, ExpanderStyles), WidgetClassError> {
        let content = CssBoxExtents::of(&self.widget())?.content_box(allocation);
        let bounds = PixelRect::new(
            i64::from(content.x),
            i64::from(content.y),
            content.width.max(0) as u32,
            content.height.max(0) as u32,
        )
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let (mut operation, styles) = self.class_operation()?;
        let geometry = operation
            .geometry(bounds, &mut Self::child_request)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        Ok((geometry, styles))
    }

    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        widget.set_allocation(allocation)?;
        let (geometry, styles) = self.class_geometry(allocation)?;
        for (slot, placed) in [
            (ExpanderSlot::Label, geometry.label),
            (ExpanderSlot::Content, geometry.content),
        ] {
            let (Some(child), Some(placed)) = (self.child(slot), placed) else {
                continue;
            };
            child
                .widget_state()
                .size_allocate_with_baseline(gdk_rectangle(placed.bounds)?, -1)?;
        }
        let margin = styles.title.margin;
        let title = gdk_rectangle(geometry.title)?;
        let border = GdkRectangle {
            x: title.x.saturating_add(margin.left as i32),
            y: title.y.saturating_add(margin.top as i32),
            width: (title.width - margin.left as i32 - margin.right as i32).max(0),
            height: (title.height - margin.top as i32 - margin.bottom as i32).max(0),
        };
        self.inner.title_border.set(border);
        let window = self.inner.event_window.borrow().clone();
        if let Some(window) = window {
            crate::container::wait_window(
                &window,
                window.move_resize(
                    f64::from(border.x),
                    f64::from(border.y),
                    f64::from(border.width),
                    f64::from(border.height),
                ),
            )
            .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        Ok(())
    }

    // Expander box, title box, the arrow box and builtin triangle, the children, then the title
    // focus outline while focus is visible.
    fn draw_class(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        draw_css_box(&widget, &draw.context, allocation)?;
        let (geometry, styles) = self.class_geometry(allocation)?;
        let title = gdk_rectangle(geometry.title)?;
        draw_css_style_box(styles.title.clone(), &draw.context, title)?;
        let arrow = gdk_rectangle(geometry.arrow)?;
        draw_css_style_box(styles.arrow.clone(), &draw.context, arrow)?;
        let content = CssBoxExtents::of_style(&styles.arrow)?.content_box(arrow);
        self.draw_arrow(draw, content, styles.arrow.color)?;
        let handled = crate::container::draw_container_children(draw)?;
        if widget.has_visible_focus()? {
            draw_css_outline(&styles.title, &draw.context, title)?;
        }
        Ok(handled)
    }

    // gtk_css_image_builtin_draw_expander for the collapsed or expanded state: the right-pointing
    // triangle rotated down when expanded, mirrored in RTL, filled and stroked one pixel wide.
    fn draw_arrow(
        &self,
        draw: &WidgetDraw,
        area: GdkRectangle,
        color: crate::color::ProfiledColor,
    ) -> Result<(), WidgetClassError> {
        if area.width <= 0 || area.height <= 0 {
            return Ok(());
        }
        let (width, height) = (f64::from(area.width), f64::from(area.height));
        let progress = if self.expanded() { 1.0 } else { 0.0 };
        let rtl = self.direction() == WidgetLayoutDirection::RightToLeft;
        let quarter = std::f64::consts::FRAC_PI_2;
        let angle = if rtl {
            std::f64::consts::PI - quarter * progress
        } else {
            quarter * progress
        };
        let overshoot = ARROW_LINE_WIDTH / 2.0 / (std::f64::consts::PI / 8.0).tan();
        let overshoot = (0.5 + overshoot).ceil() - 0.5;
        let mut diameter = (width - 2.0 * overshoot)
            .max(ARROW_MINIMUM_DIAMETER)
            .trunc();
        diameter -= 1.0 - (diameter + ARROW_LINE_WIDTH) % 2.0;
        let radius = diameter / 2.0;
        let vertical_x = ((width / 2.0) - (radius + ARROW_LINE_WIDTH) / 2.0).floor()
            + (radius + ARROW_LINE_WIDTH) / 2.0;
        let vertical_y = height / 2.0 - 0.5;
        let horizontal_x = width / 2.0 - 0.5;
        let horizontal_y = ((height / 2.0) - (radius + ARROW_LINE_WIDTH) / 2.0).floor()
            + (radius + ARROW_LINE_WIDTH) / 2.0;
        let center_x = vertical_x * (1.0 - progress) + horizontal_x * progress;
        let center_y = vertical_y * (1.0 - progress) + horizontal_y * progress;
        let (sin, cos) = angle.sin_cos();
        // The stroke grows the filled triangle by half the line width on every edge.
        let corners = [
            (-radius / 2.0, -radius),
            (radius / 2.0, 0.0),
            (-radius / 2.0, radius),
        ];
        let grown = grow_triangle(corners, ARROW_LINE_WIDTH / 2.0);
        let points = grown.map(|(x, y)| {
            (
                f64::from(area.x) + center_x + x * cos - y * sin,
                f64::from(area.y) + center_y + x * sin + y * cos,
            )
        });
        let fill = crate::widget_paint::polygon_fill(
            &points,
            color,
            crate::vector_path::FlattenOptions::default(),
        )
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        draw.context
            .paint_vector_fills(&[crate::vector_render::VectorClippedFill { fill, clip: None }])
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
    }

    fn realize_class(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let events = GdkEventMask::BUTTON_PRESS
            .union(GdkEventMask::BUTTON_RELEASE)
            .union(GdkEventMask::ENTER_NOTIFY)
            .union(GdkEventMask::LEAVE_NOTIFY);
        let window = crate::container::create_widget_child_window(
            widget,
            &parent,
            self.inner.title_border.get(),
            events,
            true,
        )?;
        self.inner.event_window.replace(Some(window));
        Ok(())
    }

    fn is_event_window(&self, event: &WidgetEvent) -> bool {
        let window = self.inner.event_window.borrow();
        match (window.as_ref(), event.event.get_window()) {
            (Some(window), Some(target)) => {
                target.native_id() == u64::from(window.native_window().id())
            }
            _ => false,
        }
    }

    // Crossing the title event window, except into an inferior, changes title prelight, mirrored
    // on the title body.
    fn crossing(&self, event: &WidgetEvent, entered: bool) {
        let inferior = matches!(
            event.event.payload(),
            crate::gdk_event::GdkEventPayload::Crossing { detail, .. }
                if *detail == crate::gdk_event::GdkNotifyType::Inferior as u32
        );
        if !self.is_event_window(event) || inferior {
            return;
        }
        self.inner.prelight.set(entered);
        if let Some(label) = self.child(ExpanderSlot::Label) {
            let label = label.widget_state();
            let _ = if entered {
                label.set_state_flags(WidgetStateFlags::PRELIGHT, false)
            } else {
                label.unset_state_flags(WidgetStateFlags::PRELIGHT)
            };
        }
        let _ = self.widget().queue_draw();
    }

    fn focus_site_owner(&self, site: FocusSite) -> Option<WidgetState> {
        let slot = match site {
            FocusSite::Label => ExpanderSlot::Label,
            FocusSite::Child => ExpanderSlot::Content,
            FocusSite::None | FocusSite::Widget => return None,
        };
        self.child(slot).map(|child| child.widget_state())
    }

    // gtk_expander_focus: the child holding focus moves within itself first, then the walk
    // visits the expander, its title body and its disclosed content.
    fn focus_class(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        let widget = self.widget();
        let focused = widget
            .containing_window()?
            .and_then(|window| window.get_focus())
            .map(|focused| focused.widget_state());
        let mut site = FocusSite::None;
        if let Some(focused) = focused {
            for candidate in [FocusSite::Label, FocusSite::Child] {
                let Some(owner) = self.focus_site_owner(candidate) else {
                    continue;
                };
                if owner.shares_state_with(&focused) || focused.is_ancestor(&owner)? {
                    if owner.child_focus(direction)? {
                        return Ok(true);
                    }
                    site = candidate;
                }
            }
            if site == FocusSite::None && focused.shares_state_with(&widget) {
                site = FocusSite::Widget;
            }
        }
        let ltr = widget.direction() != WidgetLayoutDirection::RightToLeft;
        loop {
            site = next_focus_site(site, direction, ltr);
            let focused = match site {
                FocusSite::None => return Ok(false),
                FocusSite::Widget => {
                    widget.grab_focus()?;
                    true
                }
                FocusSite::Label => match self.focus_site_owner(site) {
                    Some(label) => label.child_focus(direction)?,
                    None => false,
                },
                FocusSite::Child => match self.focus_site_owner(site) {
                    Some(child) if child.is_child_visible() => child.child_focus(direction)?,
                    _ => false,
                },
            };
            if focused {
                return Ok(true);
            }
        }
    }
}

fn gdk_rectangle(bounds: PixelRect) -> Result<GdkRectangle, WidgetClassError> {
    let narrow = |value: i64| i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest);
    Ok(GdkRectangle {
        x: narrow(bounds.x())?,
        y: narrow(bounds.y())?,
        width: narrow(i64::from(bounds.width()))?,
        height: narrow(i64::from(bounds.height()))?,
    })
}

// Miter offset of a triangle outward by distance: each corner moves along its bisector.
fn grow_triangle(corners: [(f64, f64); 3], distance: f64) -> [(f64, f64); 3] {
    let (cx, cy) = (
        (corners[0].0 + corners[1].0 + corners[2].0) / 3.0,
        (corners[0].1 + corners[1].1 + corners[2].1) / 3.0,
    );
    let mut grown = corners;
    for (index, corner) in corners.iter().enumerate() {
        let previous = corners[(index + 2) % 3];
        let next = corners[(index + 1) % 3];
        let unit = |(x, y): (f64, f64)| {
            let length = x.hypot(y);
            (x / length, y / length)
        };
        let a = unit((previous.0 - corner.0, previous.1 - corner.1));
        let b = unit((next.0 - corner.0, next.1 - corner.1));
        let cosine = (a.0 * b.0 + a.1 * b.1).clamp(-1.0, 1.0);
        let half = cosine.acos() / 2.0;
        let outward = unit((corner.0 - cx, corner.1 - cy));
        let reach = distance / half.sin();
        grown[index] = (corner.0 + outward.0 * reach, corner.1 + outward.1 * reach);
    }
    grown
}

/// GtkExpander class: GtkContainer request-mode vote, the expander gadget request and
/// allocation, painting, the title event window and crossing, focus and drag-expand handlers.
struct ExpanderWidgetClass(Weak<Inner>);

impl ExpanderWidgetClass {
    fn owner(&self) -> Option<Expander> {
        self.0.upgrade().map(|inner| Expander { inner })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> (WidgetAxisSize, WidgetBaselines) {
        let unset = WidgetBaselines {
            minimum: crate::widget_layout::NO_WIDGET_BASELINE,
            natural: crate::widget_layout::NO_WIDGET_BASELINE,
        };
        let unmeasured = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        let Some(expander) = self.owner() else {
            return (unmeasured, unset);
        };
        match expander.measure_class(axis, for_size) {
            Ok((size, baselines)) => (size, baselines.unwrap_or(unset)),
            Err(error) => {
                expander.record_class_error(error);
                (unmeasured, unset)
            }
        }
    }
}

impl WidgetClass for ExpanderWidgetClass {
    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(expander) = self.owner() else {
            return WidgetRequestMode::ConstantSize;
        };
        let (mut height_for_width, mut width_for_height) = (0, 0);
        for slot in [ExpanderSlot::Content, ExpanderSlot::Label] {
            let Some(child) = expander.child(slot) else {
                continue;
            };
            match child.widget_state().request_mode() {
                Ok(WidgetRequestMode::HeightForWidth) => height_for_width += 1,
                Ok(WidgetRequestMode::WidthForHeight) => width_for_height += 1,
                _ => {}
            }
        }
        if height_for_width == 0 && width_for_height == 0 {
            WidgetRequestMode::ConstantSize
        } else if width_for_height > height_for_width {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        }
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1).0
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1).0
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height).0
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width).0
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        true
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        width: i32,
    ) -> (WidgetAxisSize, WidgetBaselines) {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn size_allocate(
        &self,
        _widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let expander = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        expander.allocate_class(allocation)
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let expander = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        expander.draw_class(draw)
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        let expander = self.owner().ok_or(WidgetNativeError::StaleOperation)?;
        expander.realize_class(widget)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_container_default().await?;
            let window = self
                .owner()
                .and_then(|expander| expander.inner.event_window.borrow().clone());
            if let Some(window) = window {
                window.show().await?;
            }
            Ok(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let window = self
                .owner()
                .and_then(|expander| expander.inner.event_window.borrow().clone());
            let hidden = match window {
                Some(window) => Some(window.hide().await?),
                None => None,
            };
            Ok(hidden.or(widget.unmap_container_default().await?))
        })
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let retired = self
                .owner()
                .and_then(|expander| expander.inner.event_window.borrow_mut().take());
            let first = match retired {
                Some(window) => {
                    crate::container::destroy_widget_child_window(widget, &window).await?
                }
                None => None,
            };
            Ok(first.or(widget.unrealize_default().await?))
        })
    }

    fn enter_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(expander) = self.owner() {
            expander.crossing(event, true);
        }
        event.widget.button_event_default(event)
    }

    fn leave_notify_event(&self, event: &WidgetEvent) -> bool {
        if let Some(expander) = self.owner() {
            expander.crossing(event, false);
        }
        event.widget.button_event_default(event)
    }

    fn focus(&self, request: &WidgetFocusRequest) -> Result<bool, WidgetError> {
        match self.owner() {
            Some(expander) => expander.focus_class(request.direction),
            None => Ok(false),
        }
    }

    fn state_flags_changed(&self, change: &crate::widget::WidgetStateFlagsChange) {
        let _ = change.widget.queue_draw();
    }

    fn direction_changed(&self, widget: &WidgetState, _previous: WidgetLayoutDirection) {
        if let Some(expander) = self.owner() {
            let _ = expander.set_direction(widget.direction());
        }
        let _ = widget.queue_resize();
    }

    // A drag over a collapsed expander arms a one-shot timer that expands it.
    fn drag_motion(&self, event: &WidgetDragDestinationEvent) -> bool {
        let Some(expander) = self.owner() else {
            return false;
        };
        if expander.expanded() || expander.inner.expand_timer.borrow().is_some() {
            return true;
        }
        let weak = expander.downgrade();
        let timer = event
            .widget
            .timer_event_runtime()
            .ok()
            .flatten()
            .and_then(|runtime| runtime.timing_service())
            .and_then(|timing| timing.upgrade())
            .and_then(|timing| {
                timing
                    .timeout(EXPANDER_DRAG_EXPAND_TIMEOUT_MS, move || {
                        if let Some(expander) = weak.upgrade() {
                            drop(expander.inner.expand_timer.borrow_mut().take());
                            let _ = expander.set_expanded(true);
                        }
                    })
                    .ok()
            });
        expander.inner.expand_timer.replace(timer);
        true
    }

    fn drag_leave(&self, _event: &WidgetDragLeave) {
        if let Some(expander) = self.owner() {
            drop(expander.inner.expand_timer.borrow_mut().take());
        }
    }
}
