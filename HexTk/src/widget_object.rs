//! Module: hex_toolkit.widget_object
//! Purpose: Retain concrete Rust widget bodies through a shared container handle.
//! Created: 2026-10-05
//! Architecture: OwnedWidget caches stable base state and erases the concrete body type.
//! Class activation hooks return owning signal connections (no native class ABI). Child
//! traversal and recursive showing derive from GTK3.24.52 gtkwidget.c/gtkcontainer.c
//! (GTK Team, LGPL-2.0-or-later). Container add/remove dispatch to the class, then check
//! the resulting parent link.

use crate::entry::Entry;
use crate::link_button::LinkButton;
use crate::scale::Scale;
use crate::search_entry::SearchEntry;
use crate::spin_button::SpinButton;
use crate::widget::{Button, Label, ToggleButton, WeakWidgetState, WidgetError, WidgetState};
use std::any::Any;
use std::convert::Infallible;
use std::rc::{Rc, Weak};

mod ancestry;
pub use ancestry::*;

pub type WidgetActivationObserver = Rc<dyn Fn()>;

/// Original concrete activation result, including a class-specific refusal.
pub struct WidgetActivationReceipt(Box<dyn Any>);

impl WidgetActivationReceipt {
    pub fn new<T: 'static>(result: T) -> Self {
        Self(Box::new(result))
    }

    pub fn result<T: 'static>(&self) -> Option<&T> {
        self.0.downcast_ref()
    }

    pub fn into_result<T: 'static>(self) -> Result<T, Self> {
        self.0.downcast::<T>().map(|result| *result).map_err(Self)
    }
}

impl std::fmt::Debug for WidgetActivationReceipt {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("WidgetActivationReceipt { .. }")
    }
}

// Derived/custom bodies expose value interfaces as shared model handles, not copies.
#[derive(Clone, Default)]
pub struct WidgetValueInterfaces {
    pub label: Option<Label>,
    pub editable: Option<crate::editable::EditableModel>,
    pub slider: Option<crate::adjustment::Adjustment>,
    pub text_buffer: Option<crate::text_buffer::TextBuffer>,
}

#[derive(Debug)]
pub enum WidgetActivationError {
    Widget(WidgetError),
    Source(String),
    WrongWidget,
}

impl std::fmt::Display for WidgetActivationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget activation connection: {self:?}")
    }
}

impl std::error::Error for WidgetActivationError {}

impl From<WidgetError> for WidgetActivationError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

/// Class-specific activation signal connection; dropping it disconnects.
pub struct WidgetActivationConnection {
    widget: WidgetState,
    disconnect: Option<Box<dyn FnOnce()>>,
}

impl WidgetActivationConnection {
    pub fn new(widget: WidgetState, disconnect: impl FnOnce() + 'static) -> Self {
        Self {
            widget,
            disconnect: Some(Box::new(disconnect)),
        }
    }

    pub fn widget_state(&self) -> WidgetState {
        self.widget.clone()
    }

    /// Returns false when already disconnected.
    pub fn disconnect(&mut self) -> bool {
        let Some(disconnect) = self.disconnect.take() else {
            return false;
        };
        disconnect();
        true
    }

    pub fn for_button(
        button: &Button,
        callback: WidgetActivationObserver,
    ) -> Result<Self, WidgetActivationError> {
        let source = button.clone();
        let id = button.connect_clicked(move |_| callback())?;
        Ok(Self::new(button.widget().clone(), move || {
            source.disconnect_clicked(id);
        }))
    }

    pub fn for_entry(
        entry: &Entry,
        callback: WidgetActivationObserver,
    ) -> Result<Self, WidgetActivationError> {
        let source = entry.clone();
        let id = entry.connect_activate(move |_| callback());
        Ok(Self::new(entry.widget(), move || {
            source.disconnect_activate(id);
        }))
    }
}

impl Drop for WidgetActivationConnection {
    fn drop(&mut self) {
        self.disconnect();
    }
}

/// Class-specific error returned by a container's add or remove implementation.
#[derive(Debug)]
pub struct WidgetChildClassCause(Box<dyn std::error::Error>);

// A removal callback may readopt the child; success requires the child to end up detached.
#[derive(Debug)]
pub enum WidgetChildRemovalError {
    Widget(WidgetError),
    Unsupported,
    NotChild,
    ParentChanged,
    Refused,
    Class(WidgetChildClassCause),
}

impl WidgetChildRemovalError {
    pub fn class(error: impl std::error::Error + 'static) -> Self {
        Self::Class(WidgetChildClassCause(Box::new(error)))
    }
}

impl std::fmt::Display for WidgetChildRemovalError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget child removal: {self:?}")
    }
}

impl std::error::Error for WidgetChildRemovalError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Class(error) => Some(error.0.as_ref()),
            _ => None,
        }
    }
}

// Addition succeeds only when the child ends up parented by the target container.
#[derive(Debug)]
pub enum WidgetChildAdditionError {
    Widget(WidgetError),
    Unsupported,
    ParentChanged,
    Refused,
    Class(WidgetChildClassCause),
}

impl WidgetChildAdditionError {
    pub fn class(error: impl std::error::Error + 'static) -> Self {
        Self::Class(WidgetChildClassCause(Box::new(error)))
    }
}

impl std::fmt::Display for WidgetChildAdditionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget child addition: {self:?}")
    }
}

impl std::error::Error for WidgetChildAdditionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Class(error) => Some(error.0.as_ref()),
            _ => None,
        }
    }
}

/// Minimal owning Rust widget contract: implementations must return clones of the same base state
/// on every call. Measurement, drawing and accessibility are not supplied.
pub trait WidgetObject: 'static {
    /// Share the concrete object's stable local base widget state.
    fn widget_state(&self) -> WidgetState;

    /// Emits the class action named by activation_signal; None means no such signal.
    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        None
    }

    fn activation_signal(&self) -> Option<&'static str> {
        None
    }

    fn activatable(&self) -> Option<&dyn crate::action::Activatable> {
        None
    }

    /// The parent-class body a Rust subclass extends, so hosts can view it as its base class.
    fn parent_instance(&self) -> Option<OwnedWidget> {
        None
    }

    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces::default()
    }

    fn connect_action_activation(
        &self,
        _callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        Ok(None)
    }

    /// This container class's ordinary add policy; leaf/custom bodies refuse by default.
    fn add_child(&self, _child: &OwnedWidget) -> Result<(), WidgetChildAdditionError> {
        Err(WidgetChildAdditionError::Unsupported)
    }

    /// Removes a direct child through this container class; leaves refuse by default.
    fn remove_child(&self, _child: &OwnedWidget) -> Result<(), WidgetChildRemovalError> {
        Err(WidgetChildRemovalError::Unsupported)
    }

    /// Public owning children in class foreach order, excluding internals; default is a leaf.
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(Vec::new())
    }

    /// Direct children including parent-claimed internals in class forall order.
    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.show_all_children()
    }

    /// GtkScrollable interface of a body that scrolls its own content; None otherwise.
    fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        None
    }
}

trait ErasedWidget: WidgetObject {
    fn as_any(&self) -> &dyn Any;
}

impl<T: WidgetObject> ErasedWidget for T {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// Owned concrete body with cached base state. Clone calls no user methods; drop may run a
/// custom destructor, so release outside container borrows. This handle is not cross-thread.
#[derive(Clone)]
pub struct OwnedWidget {
    body: Rc<dyn ErasedWidget>,
    state: WidgetState,
}

#[derive(Clone)]
pub struct WeakOwnedWidget {
    body: Weak<dyn ErasedWidget>,
    state: WeakWidgetState,
}

fn is_child_of(child: &OwnedWidget, parent: &WidgetState) -> bool {
    child
        .state
        .container_parent()
        .is_some_and(|actual| actual.shares_state_with(parent))
}

impl OwnedWidget {
    /// Invokes the body's Activatable interface, which must name this exact base widget.
    pub fn with_activatable<T>(
        &self,
        callback: impl FnOnce(&dyn crate::action::Activatable) -> Result<T, crate::action::ActionError>,
    ) -> Result<Option<T>, crate::action::ActionError> {
        let Some(interface) = self.body.activatable() else {
            return Ok(None);
        };
        if !interface.widget_state().shares_state_with(&self.state) {
            return Err(crate::action::ActionError::InvalidTarget);
        }
        callback(interface).map(Some)
    }

    pub fn value_interfaces(&self) -> WidgetValueInterfaces {
        self.body.value_interfaces()
    }

    pub fn parent_instance(&self) -> Option<OwnedWidget> {
        self.body.parent_instance()
    }

    pub fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        self.body.scrollable()
    }

    pub fn new<T: WidgetObject>(widget: T) -> Self {
        Self::from_rc(Rc::new(widget))
    }

    /// Retain an existing concrete owner allocation; external Rc aliases share the record.
    pub fn from_rc<T: WidgetObject>(widget: Rc<T>) -> Self {
        let state = widget.widget_state();
        let owned = Self {
            body: widget,
            state,
        };
        owned.state.register_owned_body(owned.downgrade());
        owned
    }

    pub fn widget_state(&self) -> WidgetState {
        self.state.clone()
    }

    pub fn emit_activation(
        &self,
    ) -> Result<Option<WidgetActivationReceipt>, WidgetActivationError> {
        if self.activation_signal()?.is_none() {
            return Ok(None);
        }
        self.body.emit_activation().map(Some).ok_or_else(|| {
            WidgetActivationError::Source("declared activation signal has no class emitter".into())
        })
    }

    pub fn activation_signal(&self) -> Result<Option<&'static str>, WidgetActivationError> {
        self.state.ensure_live()?;
        Ok(self.body.activation_signal())
    }

    pub fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        self.state.ensure_live()?;
        let connection = self.body.connect_action_activation(callback)?;
        if connection
            .as_ref()
            .is_some_and(|connection| !connection.widget.shares_state_with(&self.state))
        {
            return Err(WidgetActivationError::WrongWidget);
        }
        Ok(connection)
    }

    /// Invokes this container's ordinary add policy; succeeds when the child ends up here or in
    /// a wrapper the class created for it (a ListBox row, a FlowBox child, a Viewport).
    pub fn add_child(&self, child: &OwnedWidget) -> Result<(), WidgetChildAdditionError> {
        child
            .state
            .validate_container_parent(&self.state)
            .map_err(WidgetChildAdditionError::Widget)?;
        self.body.add_child(child)?;
        let wrapped = child
            .state
            .container_parent()
            .and_then(|wrapper| wrapper.container_parent())
            .is_some_and(|owner| owner.shares_state_with(&self.state));
        if is_child_of(child, &self.state) || wrapped {
            Ok(())
        } else {
            Err(WidgetChildAdditionError::ParentChanged)
        }
    }

    /// Invokes the actual parent container's removal; succeeds when the child ends up detached.
    pub fn remove_from_parent(&self) -> Result<(), WidgetChildRemovalError> {
        let source = &self.state;
        source
            .ensure_live()
            .map_err(WidgetChildRemovalError::Widget)?;
        let Some(parent) = source
            .checked_container_parent()
            .map_err(WidgetChildRemovalError::Widget)?
        else {
            return Ok(());
        };
        let parent = parent
            .capture_container_body()
            .map_err(WidgetChildRemovalError::Widget)?
            .ok_or(WidgetChildRemovalError::Unsupported)?;
        parent.body.remove_child(self)?;
        match source.checked_container_parent() {
            Ok(None) => Ok(()),
            Ok(Some(_)) => Err(WidgetChildRemovalError::ParentChanged),
            Err(error) => Err(WidgetChildRemovalError::Widget(error)),
        }
    }

    /// Dispatches a class override first, otherwise shows public children before their parent;
    /// no_show_all skips a subtree. Earlier changes are not rolled back on error.
    pub fn show_all(&self) -> Result<(), WidgetError> {
        show_owned(self, false)
    }

    /// Inherited body policy without the root override or its no-show-all flag.
    pub fn show_all_default(&self) -> Result<(), WidgetError> {
        show_owned(self, true)
    }

    /// show_all with a bounded history: each body shown, excluded, overridden or refused
    /// (detached, repeated, too deep) and any interruption; shows are never rolled back.
    pub fn show_all_reported(&self) -> WidgetShowAllHistory {
        let mut history = WidgetShowAllHistory::default();
        let mut visited = Vec::new();
        history.interruption = show_reported(self, None, 0, &mut visited, &mut history).err();
        history
    }

    /// Direct children in the class's public foreach order, excluding internals.
    pub fn children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.children_with_policy(WidgetChildrenPolicy::Public)
    }

    pub fn children_with_policy(
        &self,
        policy: WidgetChildrenPolicy,
    ) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.state.ensure_live()?;
        match policy {
            WidgetChildrenPolicy::Public => self.body.show_all_children(),
            WidgetChildrenPolicy::All => self.body.forall_children(),
        }
    }

    /// Supported internal-inclusive class order; absent internals are not fabricated.
    pub fn all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.children_with_policy(WidgetChildrenPolicy::All)
    }

    /// Visits public children captured before the first callback; removed ones are skipped.
    pub fn foreach(&self, mut callback: impl FnMut(&OwnedWidget)) -> Result<(), WidgetError> {
        visit(self, WidgetChildrenPolicy::Public, |child| {
            callback(child);
            Ok::<(), Infallible>(())
        })
        .map_err(WidgetForeachError::into_widget)
    }

    /// Fallible public-child traversal; the first error stops delivery without rollback.
    pub fn try_foreach<E>(
        &self,
        callback: impl FnMut(&OwnedWidget) -> Result<(), E>,
    ) -> Result<(), WidgetForeachError<E>> {
        visit(self, WidgetChildrenPolicy::Public, callback)
    }

    /// Visits public and internal children under the same rules as foreach.
    pub fn forall(&self, mut callback: impl FnMut(&OwnedWidget)) -> Result<(), WidgetError> {
        visit(self, WidgetChildrenPolicy::All, |child| {
            callback(child);
            Ok::<(), Infallible>(())
        })
        .map_err(WidgetForeachError::into_widget)
    }

    pub fn try_forall<E>(
        &self,
        callback: impl FnMut(&OwnedWidget) -> Result<(), E>,
    ) -> Result<(), WidgetForeachError<E>> {
        visit(self, WidgetChildrenPolicy::All, callback)
    }

    /// Borrow the original concrete Rust type if it matches.
    pub fn downcast_ref<T: WidgetObject>(&self) -> Option<&T> {
        self.body.as_any().downcast_ref()
    }

    pub(crate) fn concrete_type_id(&self) -> std::any::TypeId {
        self.body.as_any().type_id()
    }

    pub fn downgrade(&self) -> WeakOwnedWidget {
        WeakOwnedWidget {
            body: Rc::downgrade(&self.body),
            state: self.state.downgrade(),
        }
    }

    /// Whether both handles retain the same concrete ownership record. Separately wrapping
    /// clones of one widget creates different records sharing state.
    pub fn shares_object_with(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.body, &other.body)
    }
}

impl WeakOwnedWidget {
    pub(crate) fn base_state(&self) -> Option<WidgetState> {
        self.state.upgrade()
    }

    // Recovers the real current body for a retained widget identity, never a base replacement.
    pub(crate) fn capture_current_body(&self) -> Result<Option<OwnedWidget>, WidgetError> {
        if let Some(body) = self.upgrade() {
            return Ok(Some(body));
        }
        let Some(state) = self.state.upgrade() else {
            return Ok(None);
        };
        if state.is_destroyed() {
            state.capture_retained_owning_body().map(Some)
        } else {
            state.capture_owning_body().map(Some)
        }
    }

    pub(crate) fn is_alive(&self) -> bool {
        self.body.strong_count() != 0
    }

    /// Upgrade while the concrete object still has an owner.
    pub fn upgrade(&self) -> Option<OwnedWidget> {
        let body = self.body.upgrade()?;
        let state = self.state.upgrade()?;
        Some(OwnedWidget { body, state })
    }
}

/// Select concrete public foreach or supported internal-inclusive forall order.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetChildrenPolicy {
    Public,
    All,
}

/// Traversal stops at its first child-capture error or callback error.
#[derive(Debug)]
pub enum WidgetForeachError<E = Infallible> {
    Children(WidgetError),
    Callback(E),
}

impl WidgetForeachError<Infallible> {
    fn into_widget(self) -> WidgetError {
        match self {
            Self::Children(error) => error,
            Self::Callback(never) => match never {},
        }
    }
}

impl<E: std::fmt::Display> std::fmt::Display for WidgetForeachError<E> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Children(error) => std::fmt::Display::fmt(error, formatter),
            Self::Callback(error) => std::fmt::Display::fmt(error, formatter),
        }
    }
}

impl<E: std::error::Error + 'static> std::error::Error for WidgetForeachError<E> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Children(error) => Some(error),
            Self::Callback(error) => Some(error),
        }
    }
}

fn visit<E>(
    owner: &OwnedWidget,
    policy: WidgetChildrenPolicy,
    mut callback: impl FnMut(&OwnedWidget) -> Result<(), E>,
) -> Result<(), WidgetForeachError<E>> {
    let children = owner
        .children_with_policy(policy)
        .map_err(WidgetForeachError::Children)?;
    for child in &children {
        // GTK permits callbacks to remove children; later removed children are not delivered.
        if is_child_of(child, &owner.state) {
            callback(child).map_err(WidgetForeachError::Callback)?;
        }
    }
    Ok(())
}

pub(crate) fn collect_show_all_children<'a>(
    children: impl IntoIterator<Item = &'a OwnedWidget>,
) -> Result<Vec<OwnedWidget>, WidgetError> {
    Ok(children.into_iter().cloned().collect())
}

/// Records one show_all_reported may keep; later outcomes only set truncated.
pub const MAX_SHOW_ALL_RECORDS: usize = 4096;
/// Deepest nesting show_all_reported descends; deeper children are refused explicitly.
pub const MAX_SHOW_ALL_DEPTH: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetShowAllOutcome {
    Shown,
    /// no-show-all excluded the subtree.
    Excluded,
    /// A class show_all override handled the subtree.
    Overridden,
    /// An earlier callback reparented this captured child away.
    Detached,
    /// The same widget was reached twice in one traversal.
    RepeatedIdentity,
    /// The child is deeper than MAX_SHOW_ALL_DEPTH.
    TooDeep,
}

/// One visited body in traversal order, held weakly.
#[derive(Clone)]
pub struct WidgetShowAllRecord {
    pub widget: WeakWidgetState,
    pub depth: usize,
    pub outcome: WidgetShowAllOutcome,
}

/// Owned show_all history: the bounded records, whether more were dropped, and the error
/// that interrupted the traversal after its committed prefix.
#[derive(Clone, Default)]
pub struct WidgetShowAllHistory {
    pub records: Vec<WidgetShowAllRecord>,
    pub truncated: bool,
    pub interruption: Option<WidgetError>,
}

impl WidgetShowAllHistory {
    fn record(&mut self, widget: &WidgetState, depth: usize, outcome: WidgetShowAllOutcome) {
        if self.records.len() == MAX_SHOW_ALL_RECORDS {
            self.truncated = true;
            return;
        }
        self.records.push(WidgetShowAllRecord {
            widget: widget.downgrade(),
            depth,
            outcome,
        });
    }
}

fn show_reported(
    object: &OwnedWidget,
    parent: Option<&WidgetState>,
    depth: usize,
    visited: &mut Vec<WeakWidgetState>,
    history: &mut WidgetShowAllHistory,
) -> Result<(), WidgetError> {
    let widget = &object.state;
    if parent.is_some_and(|parent| !is_child_of(object, parent)) {
        history.record(widget, depth, WidgetShowAllOutcome::Detached);
        return Ok(());
    }
    let seen = visited
        .iter()
        .filter_map(WeakWidgetState::upgrade)
        .any(|known| known.shares_state_with(widget));
    if seen {
        history.record(widget, depth, WidgetShowAllOutcome::RepeatedIdentity);
        return Ok(());
    }
    if depth >= MAX_SHOW_ALL_DEPTH {
        history.record(widget, depth, WidgetShowAllOutcome::TooDeep);
        return Ok(());
    }
    visited.push(widget.downgrade());
    widget.ensure_live()?;
    if widget.no_show_all() {
        history.record(widget, depth, WidgetShowAllOutcome::Excluded);
        return Ok(());
    }
    if widget.dispatch_show_all_override()? {
        history.record(widget, depth, WidgetShowAllOutcome::Overridden);
        return Ok(());
    }
    for child in object.body.show_all_children()? {
        show_reported(&child, Some(widget), depth + 1, visited, history)?;
    }
    widget.show()?;
    history.record(widget, depth, WidgetShowAllOutcome::Shown);
    Ok(())
}

fn show_owned(object: &OwnedWidget, skip_class: bool) -> Result<(), WidgetError> {
    let widget = &object.state;
    widget.ensure_live()?;
    if !skip_class && (widget.no_show_all() || widget.dispatch_show_all_override()?) {
        return Ok(());
    }
    for child in object.body.show_all_children()? {
        // Earlier callbacks may have reparented a captured child.
        if is_child_of(&child, widget) {
            show_owned(&child, false)?;
        }
    }
    widget.show()
}

impl WidgetObject for WidgetState {
    fn widget_state(&self) -> WidgetState {
        self.clone()
    }

    // A bare base widget acting as a custom container exposes its set_parent children.
    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.direct_children()
    }
}

impl WidgetObject for Button {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(
            self.emit_action(crate::widget::ButtonAction::Activate),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_button(self, callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget().clone()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.owned_image_children())
    }
}

impl WidgetObject for LinkButton {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(
            self.button()
                .emit_action(crate::widget::ButtonAction::Activate),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_button(&self.button(), callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget().clone()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.button().owned_image_children())
    }
}

impl WidgetObject for Label {
    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces {
            label: Some(self.clone()),
            ..Default::default()
        }
    }

    fn widget_state(&self) -> WidgetState {
        self.widget().clone()
    }
}

impl WidgetObject for ToggleButton {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(
            self.button()
                .emit_action(crate::widget::ButtonAction::Activate),
        ))
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_button(&self.button(), callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget().clone()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.button().owned_image_children())
    }
}

impl WidgetObject for Entry {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(self.activate()))
    }

    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces {
            editable: Some(self.editable()),
            ..Default::default()
        }
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_entry(self, callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl WidgetObject for SearchEntry {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(self.entry().activate()))
    }

    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces {
            editable: Some(self.entry().editable()),
            ..Default::default()
        }
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_entry(self.entry(), callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl WidgetObject for SpinButton {
    fn activation_signal(&self) -> Option<&'static str> {
        Some("activate")
    }

    fn emit_activation(&self) -> Option<WidgetActivationReceipt> {
        Some(WidgetActivationReceipt::new(self.activate()))
    }

    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces {
            editable: Some(self.entry().editable()),
            slider: Some(self.adjustment()),
            ..Default::default()
        }
    }

    fn connect_action_activation(
        &self,
        callback: WidgetActivationObserver,
    ) -> Result<Option<WidgetActivationConnection>, WidgetActivationError> {
        WidgetActivationConnection::for_entry(&self.entry(), callback).map(Some)
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl WidgetObject for Scale {
    fn value_interfaces(&self) -> WidgetValueInterfaces {
        WidgetValueInterfaces {
            slider: Some(self.adjustment()),
            ..Default::default()
        }
    }

    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

pub trait Bin: WidgetObject {
    fn get_child(&self) -> Option<OwnedWidget>;
}

impl Bin for crate::alignment::Alignment {
    fn get_child(&self) -> Option<OwnedWidget> {
        self.child()
    }
}

impl Bin for crate::viewport::Viewport {
    fn get_child(&self) -> Option<OwnedWidget> {
        self.child()
    }
}

impl Bin for crate::event_box::EventBox {
    fn get_child(&self) -> Option<OwnedWidget> {
        self.child()
    }
}

impl Bin for crate::frame::Frame {
    fn get_child(&self) -> Option<OwnedWidget> {
        self.child(crate::frame::FrameSlot::Content)
            .map(|child| child.object)
    }
}
