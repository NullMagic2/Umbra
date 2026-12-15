//! Module: hex_toolkit.list_box
//! Purpose: Own ordered row bodies, filtered headers and source selection actions.
//! Created: 2026-10-25
//! Architecture: Actual WidgetBox admissions retain rows and internal headers;
//! sort/filter/header callbacks run outside storage borrows. Key bindings, a primary
//! multipress gesture and pointer motion drive typed class hooks; row hit lookup and cursor
//! geometry consume list-owned content bands. One native child window follows the shared
//! realize/allocate/unrealize path; CSS gadget painting and accessible interfaces are external.
//! Provenance: GTK3.24.52 gtklistbox.c, Alexander Larsson and GTK contributors,
//! LGPL-2.0-or-later.

use crate::accessibility::AccessibleRole;
use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::event_controller::{
    ControllerError, EventController, EventControllerClass, EventControllerKey,
    EventControllerMotion, PropagationPhase,
};
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::GdkRectangle;
use crate::gesture::{GestureMultiPress, GesturePress};
use crate::list_model::{ListModel, ListModelError, ListRowHandle};
use crate::list_selection::ListSelectionMode;
use crate::signal::{HandlerId, Signal};
use crate::widget::WidgetFocusDirection;
use crate::widget::{PropertyChange, WidgetChange, WidgetError, WidgetState, WidgetStateFlags};
use crate::widget::{WidgetClass, WidgetClassError, WidgetNativeError, WidgetStyleError};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetRequestMode};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fmt;
use std::rc::{Rc, Weak};

pub const LIST_BOX_DRAG_HIGHLIGHT_WIDTH: u32 = 1;
pub const LIST_BOX_DEFAULT_PAGE_INCREMENT: f64 = 100.0;
const LIST_BOX_NATIVE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::ENTER_NOTIFY
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::POINTER_MOTION)
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE);
// ATK role numbers of the list box and row accessibles.
const LIST_BOX_ACCESSIBLE_ROLE: AccessibleRole = AccessibleRole(96);
const LIST_ROW_ACCESSIBLE_ROLE: AccessibleRole = AccessibleRole(31);
const INVALID_SIZE: WidgetAxisSize = WidgetAxisSize {
    minimum: -1,
    natural: -1,
};
const EMPTY_SIZE: WidgetAxisSize = WidgetAxisSize {
    minimum: 0,
    natural: 0,
};

#[derive(Debug)]
pub enum ListBoxError {
    Widget(WidgetError),
    Style(WidgetStyleError),
    Native(WidgetNativeError),
    Ownership(WidgetBoxError),
    Layout(WidgetClassError),
    Model(ListModelError),
    Adjustment(crate::adjustment::AdjustmentError),
    Accessibility(String),
    ForeignRow,
}

fn accessible_error(error: impl fmt::Display) -> ListBoxError {
    ListBoxError::Accessibility(error.to_string())
}

impl fmt::Display for ListBoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "list box: {self:?}")
    }
}

impl std::error::Error for ListBoxError {}

impl From<WidgetError> for ListBoxError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for ListBoxError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Ownership(error)
    }
}

impl From<WidgetStyleError> for ListBoxError {
    fn from(error: WidgetStyleError) -> Self {
        Self::Style(error)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListBoxRowProperty {
    Activatable,
    Selectable,
}

#[derive(Clone)]
pub struct ListBoxRowPropertyChange {
    pub row: ListBoxRow,
    pub property: ListBoxRowProperty,
    pub value: PropertyChange<bool>,
}

#[derive(Clone)]
pub enum ListBoxPolicyChange {
    SelectionMode(PropertyChange<ListSelectionMode>),
    ActivateOnSingleClick(PropertyChange<bool>),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListBoxMovementStep {
    BufferEnds,
    DisplayLines,
    Pages,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListBoxAction {
    ActivateCursorRow,
    ToggleCursorRow,
    MoveCursor,
}

#[derive(Clone)]
pub struct ListBoxActionRequest {
    pub list: ListBox,
    pub action: ListBoxAction,
    pub step: ListBoxMovementStep,
    pub count: i32,
    pub extend: bool,
    pub modify: bool,
}

/// Overridable list class handlers; defaults run the source behavior.
pub trait ListBoxClass {
    fn activate_cursor_row(&self, list: &ListBox) -> Result<(), ListBoxError> {
        list.default_activate_cursor_row()
    }

    fn toggle_cursor_row(&self, list: &ListBox) -> Result<(), ListBoxError> {
        list.default_toggle_cursor_row()
    }

    fn move_cursor(&self, request: &ListBoxActionRequest) -> Result<(), ListBoxError> {
        request.list.default_move_cursor(request)
    }

    fn row_selected(&self, _list: &ListBox, _row: Option<&ListBoxRow>) -> Result<(), ListBoxError> {
        Ok(())
    }

    fn selected_rows_changed(&self, _list: &ListBox) -> Result<(), ListBoxError> {
        Ok(())
    }

    fn row_activated(&self, _list: &ListBox, _row: &ListBoxRow) -> Result<(), ListBoxError> {
        Ok(())
    }

    fn select_all(&self, list: &ListBox) -> Result<(), ListBoxError> {
        list.select_all()
    }

    fn unselect_all(&self, list: &ListBox) -> Result<(), ListBoxError> {
        list.unselect_all()
    }
}

struct DefaultListBoxClass;

impl ListBoxClass for DefaultListBoxClass {}

pub trait ListBoxRowClass {
    fn activate(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        match row.list_box() {
            Some(list) => list.select_and_activate(row),
            None => Ok(()),
        }
    }
}

struct DefaultListBoxRowClass;

impl ListBoxRowClass for DefaultListBoxRowClass {}

// Cached half-open content bands belong to the list allocation, not row Widget allocation
// or visibility; empty at start, they keep the last committed allocation until next layout.
#[derive(Clone, Copy, Default)]
struct RowBand {
    y: i32,
    height: i32,
}

impl RowBand {
    fn compare(self, y: i32) -> Ordering {
        if y < self.y {
            Ordering::Greater
        } else if i64::from(y) >= i64::from(self.y) + i64::from(self.height) {
            Ordering::Less
        } else {
            Ordering::Equal
        }
    }
}

fn owning_body(widget: OwnedWidget) -> Result<OwnedWidget, WidgetError> {
    if widget.downcast_ref::<WidgetState>().is_some() {
        widget.widget_state().capture_owning_body()
    } else {
        Ok(widget)
    }
}

fn same_widget(left: &OwnedWidget, right: &OwnedWidget) -> bool {
    left.widget_state().shares_state_with(&right.widget_state())
}

fn shown(row: &ListBoxRow) -> bool {
    let widget = row.widget();
    widget.is_visible() && widget.is_child_visible()
}

struct RowInner {
    body: WidgetBox,
    child: RefCell<Option<(WidgetBoxChildId, OwnedWidget)>>,
    header: RefCell<Option<OwnedWidget>>,
    parent: RefCell<Option<WeakListBox>>,
    activatable: Cell<bool>,
    selectable: Cell<bool>,
    selected: Cell<bool>,
    property: Signal<ListBoxRowPropertyChange>,
    activated: Signal<ListBoxRow>,
    class: Rc<dyn ListBoxRowClass>,
    destroy_handler: Cell<Option<HandlerId>>,
    band: Cell<RowBand>,
}

impl Drop for RowInner {
    fn drop(&mut self) {
        if let Some(handler) = self.destroy_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct ListBoxRow(Rc<RowInner>);

#[derive(Clone)]
pub struct WeakListBoxRow(Weak<RowInner>);

impl WeakListBoxRow {
    pub fn upgrade(&self) -> Option<ListBoxRow> {
        self.0.upgrade().map(ListBoxRow)
    }
}

impl WidgetObject for ListBoxRow {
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

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

impl Default for ListBoxRow {
    fn default() -> Self {
        Self::new()
    }
}

impl ListBoxRow {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultListBoxRowClass))
    }

    pub fn with_class(class: Rc<dyn ListBoxRowClass>) -> Self {
        let row = Self(Rc::new_cyclic(|weak| RowInner {
            body: WidgetBox::with_internal_widget(
                WidgetState::with_builtin_class(
                    Rc::new(ListRowWidgetClass(weak.clone())),
                    "GtkListBoxRow",
                    "row",
                ),
                BoxOrientation::Vertical,
                0,
            ),
            child: RefCell::new(None),
            header: RefCell::new(None),
            parent: RefCell::new(None),
            activatable: Cell::new(true),
            selectable: Cell::new(true),
            selected: Cell::new(false),
            property: Signal::new(),
            activated: Signal::new(),
            class,
            destroy_handler: Cell::new(None),
            band: Cell::new(RowBand::default()),
        }));
        let weak = row.downgrade();
        row.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh ListBoxRow body");
        row.widget().set_can_focus(true).expect("fresh row is live");
        row.widget()
            .style_class()
            .set_accessible_role(LIST_ROW_ACCESSIBLE_ROLE);
        row.update_style().expect("fresh row style");
        let weak = row.downgrade();
        let handler = row
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(row) = weak.upgrade() {
                        row.0.child.take();
                        row.0.header.take();
                        // As GObject dispose: the row's signals lose every handler.
                        row.0.activated.disconnect_all();
                        row.0.property.disconnect_all();
                    }
                }
            })
            .expect("fresh row destruction observer");
        row.0.destroy_handler.set(Some(handler));
        row
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn downgrade(&self) -> WeakListBoxRow {
        WeakListBoxRow(Rc::downgrade(&self.0))
    }

    pub fn same_row(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.0
            .child
            .borrow()
            .as_ref()
            .map(|(_, child)| child.clone())
    }

    pub fn set_child(&self, child: Option<OwnedWidget>) -> Result<(), ListBoxError> {
        let child = child.map(owning_body).transpose()?;
        if let Some(child) = &child {
            if self
                .child()
                .is_some_and(|current| same_widget(&current, child))
            {
                return Ok(());
            }
            if child.widget_state().has_container_parent() {
                return Err(WidgetError::AlreadyParented.into());
            }
        }
        let previous = self.0.child.take();
        if let Some((id, _)) = previous {
            self.0.body.remove(id)?;
        }
        if let Some(child) = child {
            let id = self.0.body.pack_start(child.clone(), false, true, 0)?;
            self.0.child.replace(Some((id, child)));
        }
        Ok(())
    }

    pub fn header(&self) -> Option<OwnedWidget> {
        self.0.header.borrow().clone()
    }

    pub fn set_header(&self, header: Option<OwnedWidget>) -> Result<(), ListBoxError> {
        let header = header.map(owning_body).transpose()?;
        self.0.header.replace(header);
        Ok(())
    }

    /// gtk_list_box_row_focus: a focused row enters its child for Right/Tab; a focused child moves
    /// first, then Left/Shift+Tab focus the row; else the row takes the focus (and selection).
    pub fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        use WidgetFocusDirection as D;
        let widget = self.widget();
        let child = self.child().map(|child| child.widget_state());
        let enter = |allowed: bool| -> Result<bool, WidgetError> {
            match &child {
                Some(child) if allowed => child.child_focus(direction),
                _ => Ok(false),
            }
        };
        let leftward = matches!(direction, D::Left | D::TabBackward);
        if widget.has_focus() {
            return enter(matches!(direction, D::Right | D::TabForward));
        }
        if widget.get_focus_child().is_some() {
            if enter(true)? {
                return Ok(true);
            }
            if !leftward {
                return Ok(false);
            }
        } else if enter(leftward)? {
            return Ok(true);
        }
        if let Some(list) = self.list_box() {
            let result = list.focus_row(self);
            list.keep_error(result);
        }
        Ok(true)
    }

    pub fn list_box(&self) -> Option<ListBox> {
        self.0
            .parent
            .borrow()
            .as_ref()
            .and_then(WeakListBox::upgrade)
    }

    pub fn index(&self) -> i32 {
        self.list_box()
            .and_then(|list| list.rows().iter().position(|row| row.same_row(self)))
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or(-1)
    }

    pub fn activatable(&self) -> bool {
        self.0.activatable.get()
    }

    pub fn selectable(&self) -> bool {
        self.0.selectable.get()
    }

    pub fn is_selected(&self) -> bool {
        self.0.selected.get()
    }

    pub fn set_activatable(&self, value: bool) -> Result<(), ListBoxError> {
        self.set_flag(ListBoxRowProperty::Activatable, value)
    }

    pub fn set_selectable(&self, value: bool) -> Result<(), ListBoxError> {
        self.set_flag(ListBoxRowProperty::Selectable, value)
    }

    fn set_flag(&self, property: ListBoxRowProperty, value: bool) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        let slot = match property {
            ListBoxRowProperty::Activatable => &self.0.activatable,
            ListBoxRowProperty::Selectable => &self.0.selectable,
        };
        let previous = slot.get();
        if previous == value {
            return Ok(());
        }
        if property == ListBoxRowProperty::Selectable && !value && self.0.selected.replace(false) {
            self.widget()
                .unset_state_flags(WidgetStateFlags::SELECTED)?;
        }
        slot.set(value);
        self.update_style()?;
        self.widget().notify_property(match property {
            ListBoxRowProperty::Activatable => "activatable",
            ListBoxRowProperty::Selectable => "selectable",
        });
        self.0.property.emit(&ListBoxRowPropertyChange {
            row: self.clone(),
            property,
            value: PropertyChange {
                previous,
                current: value,
            },
        });
        Ok(())
    }

    fn update_style(&self) -> Result<(), ListBoxError> {
        let can_select = self
            .list_box()
            .is_some_and(|list| list.selection_mode() != ListSelectionMode::None);
        let context = self.widget().get_style_context()?;
        if self.activatable() || (self.selectable() && can_select) {
            context
                .add_class("activatable")
                .map_err(WidgetStyleError::from)?;
        } else {
            context.remove_class("activatable");
        }
        Ok(())
    }

    pub fn changed(&self) -> Result<(), ListBoxError> {
        match self.list_box() {
            Some(list) => list.row_changed(self),
            None => Ok(()),
        }
    }

    /// Runs the class handler, then the activate signal; a class error is returned afterwards.
    pub fn activate(&self) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        let result = self.0.class.activate(self);
        self.0.activated.emit(self);
        result
    }

    pub fn connect_activate(&self, callback: impl Fn(&ListBoxRow) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn disconnect_activate(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ListBoxRowPropertyChange) + 'static,
    ) -> HandlerId {
        self.0.property.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.0.property.disconnect(handler)
    }
}

pub type ListBoxSortCallback = dyn Fn(&ListBoxRow, &ListBoxRow) -> Ordering;
pub type ListBoxFilterCallback = dyn Fn(&ListBoxRow) -> bool;
pub type ListBoxHeaderCallback = dyn Fn(&ListBoxRow, Option<&ListBoxRow>);

// Internal header or placeholder child; dropping it disconnects its destruction observer.
struct ChildAdmission {
    id: WidgetBoxChildId,
    css: crate::widget::WidgetCssChildLease,
    object: OwnedWidget,
    handler: HandlerId,
}

impl Drop for ChildAdmission {
    fn drop(&mut self) {
        self.object.widget_state().disconnect_changed(self.handler);
    }
}

struct RowAdmission {
    row: ListBoxRow,
    object: OwnedWidget,
    css: crate::widget::WidgetCssChildLease,
    body_id: WidgetBoxChildId,
    header: Option<ChildAdmission>,
    handler: HandlerId,
}

impl Drop for RowAdmission {
    fn drop(&mut self) {
        self.row.widget().disconnect_changed(self.handler);
    }
}

// Type-erased model binding: a single generic implementation behind dyn for each item type.
trait ListModelBinding {
    fn refresh(&self, list: &ListBox) -> Result<(), ListBoxError>;
}

struct BoundListRow<T> {
    handle: ListRowHandle,
    value: Rc<T>,
    row: ListBoxRow,
}

type ListBoxFactory<T> = dyn Fn(&Rc<T>) -> Result<OwnedWidget, ListBoxError>;

struct TypedListBinding<T> {
    model: ListModel<T>,
    factory: Box<ListBoxFactory<T>>,
    rows: RefCell<Vec<BoundListRow<T>>>,
    handler: Cell<Option<HandlerId>>,
}

impl<T> Drop for TypedListBinding<T> {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.model.disconnect_changed(handler);
        }
    }
}

impl<T: 'static> ListModelBinding for TypedListBinding<T> {
    fn refresh(&self, list: &ListBox) -> Result<(), ListBoxError> {
        let source = self.model.rows();
        let mut wanted = Vec::with_capacity(source.len());
        for item in &source {
            let reuse = self
                .rows
                .borrow()
                .iter()
                .find(|entry| {
                    entry.handle == item.handle
                        && Rc::ptr_eq(&entry.value, &item.value)
                        && list.contains(&entry.row)
                })
                .map(|entry| entry.row.clone());
            wanted.push(match reuse {
                Some(row) => Ok(row),
                None => {
                    let widget = (self.factory)(&item.value)?;
                    let state = widget.widget_state();
                    if state.has_container_parent() {
                        return Err(WidgetError::AlreadyParented.into());
                    }
                    state.set_visible(true)?;
                    Err(widget)
                }
            });
        }
        let retired: Vec<_> = self
            .rows
            .borrow()
            .iter()
            .filter(|entry| {
                !wanted
                    .iter()
                    .any(|row| row.as_ref().is_ok_and(|row| row.same_row(&entry.row)))
            })
            .map(|entry| entry.row.clone())
            .collect();
        for row in retired {
            if list.contains(&row) {
                list.remove(&row)?;
            }
            row.widget().destroy();
            self.rows
                .borrow_mut()
                .retain(|entry| !entry.row.same_row(&row));
        }
        let mut order = Vec::with_capacity(source.len());
        for (index, (item, wanted)) in source.iter().zip(wanted).enumerate() {
            let row = match wanted {
                Ok(row) => row,
                Err(widget) => {
                    let row = list.insert(widget, index as i32)?;
                    self.rows.borrow_mut().push(BoundListRow {
                        handle: item.handle,
                        value: item.value.clone(),
                        row: row.clone(),
                    });
                    row
                }
            };
            order.push(row);
        }
        // Stable model handles retain unaffected row widgets, selection and callback captures.
        if list.0.sort.borrow().is_none() {
            list.reorder_rows(&order);
        }
        list.refresh_css_order()?;
        list.refresh_headers()?;
        list.reorder_bodies()?;
        list.widget().queue_resize()?;
        Ok(())
    }
}

// The class owns the native child window; dropping it queues the window's destruction.
struct ListNativeWindow(GdkWindow);

impl Drop for ListNativeWindow {
    fn drop(&mut self) {
        let _ = self.0.destroy_queued();
    }
}

struct ListInner {
    body: WidgetBox,
    css_children: crate::widget::WidgetCssChildrenOwner,
    native_window: RefCell<Option<ListNativeWindow>>,
    rows: RefCell<Vec<RowAdmission>>,
    placeholder: RefCell<Option<ChildAdmission>>,
    selected_row: RefCell<Option<WeakListBoxRow>>,
    selection_mode: Cell<ListSelectionMode>,
    activate_single_click: Cell<bool>,
    sort: RefCell<Option<Rc<ListBoxSortCallback>>>,
    filter: RefCell<Option<Rc<ListBoxFilterCallback>>>,
    header: RefCell<Option<Rc<ListBoxHeaderCallback>>>,
    adjustment: RefCell<Option<Adjustment>>,
    class: Rc<dyn ListBoxClass>,
    selected: Signal<Option<ListBoxRow>>,
    selection_changed: Signal<ListBox>,
    activated: Signal<ListBoxRow>,
    select_all: Signal<ListBox>,
    unselect_all: Signal<ListBox>,
    policy: Signal<ListBoxPolicyChange>,
    actions: Signal<ListBoxActionRequest>,
    base_handler: Cell<Option<HandlerId>>,
    cursor: RefCell<Option<WeakListBoxRow>>,
    drag_highlight: RefCell<Option<ListBoxRow>>,
    model_binding: RefCell<Option<Rc<dyn ListModelBinding>>>,
    model_refreshing: Cell<bool>,
    model_dirty: Cell<bool>,
    key_controller: RefCell<Option<EventControllerKey>>,
    drag_controller: RefCell<Option<EventController>>,
    press: RefCell<Option<GestureMultiPress>>,
    motion: RefCell<Option<EventControllerMotion>>,
    prelight_row: RefCell<Option<WeakListBoxRow>>,
    active_row: RefCell<Option<WeakListBoxRow>>,
    active_row_active: Cell<bool>,
    in_widget: Cell<bool>,
    source_error: RefCell<Option<ListBoxError>>,
}

impl Drop for ListInner {
    fn drop(&mut self) {
        self.css_children.retire();
        if let Some(controller) = self.drag_controller.get_mut().take() {
            let _ = controller.detach();
        }
        if let Some(controller) = self.key_controller.get_mut().take() {
            let _ = controller.controller().detach();
        }
        if let Some(press) = self.press.get_mut().take() {
            let _ = press.controller().detach();
        }
        if let Some(motion) = self.motion.get_mut().take() {
            let _ = motion.controller().detach();
        }
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        for admission in self.rows.get_mut().drain(..) {
            admission.row.0.parent.take();
        }
    }
}

#[derive(Clone)]
pub struct ListBox(Rc<ListInner>);

#[derive(Clone)]
pub struct WeakListBox(Weak<ListInner>);

impl WeakListBox {
    pub fn upgrade(&self) -> Option<ListBox> {
        self.0.upgrade().map(ListBox)
    }
}

impl WidgetObject for ListBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_list_box_add appends, wrapping a non-row child in a new row.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.insert(child.clone(), -1)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_list_box_remove takes a row, the direct child.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let row = self
            .rows()
            .into_iter()
            .find(|row| row.widget().shares_state_with(&target))
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(&row)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self
            .0
            .rows
            .borrow()
            .iter()
            .map(|entry| entry.object.clone())
            .collect())
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let mut result = Vec::new();
        if let Some(placeholder) = self.0.placeholder.borrow().as_ref() {
            result.push(placeholder.object.clone());
        }
        for entry in self.0.rows.borrow().iter() {
            if let Some(header) = entry.header.as_ref() {
                result.push(header.object.clone());
            }
            result.push(entry.object.clone());
        }
        Ok(result)
    }
}

impl Default for ListBox {
    fn default() -> Self {
        Self::new()
    }
}

// Selection-intent masks of the bound screen keymap; without one GTK's Shift and Control
// fallbacks apply. Binding lookups compare only modifiers inside the default mask.
#[derive(Clone, Copy)]
struct SelectionMasks {
    extend: u32,
    modify: u32,
    default: u32,
}

#[derive(Clone, Copy)]
enum PointerChange {
    Enter(f64),
    Motion(f64),
    Leave,
}

enum ListKeyBinding {
    Cursor(ListBoxAction, ListBoxMovementStep, i32),
    SelectAll,
    UnselectAll,
}

// Class bindings: movement keys alone or with extend/modify masks, Control-space toggle,
// Control(-Shift)-a selection; the toplevel activate-focus keys activate the cursor row.
fn key_binding(
    event: &crate::event_controller::ControllerKeyEvent,
    masks: SelectionMasks,
) -> Option<ListKeyBinding> {
    use crate::accelerator::{ACCEL_CONTROL, ACCEL_SHIFT};
    use ListBoxAction::{ActivateCursorRow, MoveCursor, ToggleCursorRow};
    use ListBoxMovementStep::{BufferEnds, DisplayLines, Pages};
    let state = event.state & masks.default;
    let is = |names: &[&str]| {
        names
            .iter()
            .any(|name| crate::keysym::keyval_from_name(name) == event.keyval)
    };
    if crate::keysym::lower_keyval(event.keyval) == crate::keysym::keyval_from_name("a") {
        if state == ACCEL_CONTROL {
            return Some(ListKeyBinding::SelectAll);
        }
        if state == ACCEL_CONTROL | ACCEL_SHIFT {
            return Some(ListKeyBinding::UnselectAll);
        }
    }
    if is(&["space", "KP_Space"]) && state == ACCEL_CONTROL {
        return Some(ListKeyBinding::Cursor(ToggleCursorRow, DisplayLines, 0));
    }
    let activate = ["Return", "ISO_Enter", "KP_Enter", "space", "KP_Space"];
    if is(&activate) && state == 0 {
        return Some(ListKeyBinding::Cursor(ActivateCursorRow, DisplayLines, 0));
    }
    let (extend, modify) = (masks.extend, masks.modify);
    if ![0, extend, modify, extend | modify].contains(&state) {
        return None;
    }
    let (step, count) = if is(&["Up", "KP_Up"]) {
        (DisplayLines, -1)
    } else if is(&["Down", "KP_Down"]) {
        (DisplayLines, 1)
    } else if is(&["Home", "KP_Home"]) {
        (BufferEnds, -1)
    } else if is(&["End", "KP_End"]) {
        (BufferEnds, 1)
    } else if is(&["Page_Up", "KP_Page_Up"]) {
        (Pages, -1)
    } else if is(&["Page_Down", "KP_Page_Down"]) {
        (Pages, 1)
    } else {
        return None;
    };
    Some(ListKeyBinding::Cursor(MoveCursor, step, count))
}

impl ListBox {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultListBoxClass))
    }

    pub fn with_class(class: Rc<dyn ListBoxClass>) -> Self {
        let list = Self(Rc::new_cyclic(|weak| {
            let body = WidgetBox::with_internal_widget(
                WidgetState::with_builtin_class(
                    Rc::new(ListWidgetClass(weak.clone())),
                    "GtkListBox",
                    "list",
                ),
                BoxOrientation::Vertical,
                0,
            );
            let css_children = body
                .widget()
                .own_css_children()
                .expect("fresh ListBox CSS authority");
            ListInner {
                body,
                css_children,
                native_window: RefCell::new(None),
                rows: RefCell::new(Vec::new()),
                placeholder: RefCell::new(None),
                selected_row: RefCell::new(None),
                selection_mode: Cell::new(ListSelectionMode::Single),
                activate_single_click: Cell::new(true),
                sort: RefCell::new(None),
                filter: RefCell::new(None),
                header: RefCell::new(None),
                adjustment: RefCell::new(None),
                class,
                selected: Signal::new(),
                selection_changed: Signal::new(),
                activated: Signal::new(),
                select_all: Signal::new(),
                unselect_all: Signal::new(),
                policy: Signal::new(),
                actions: Signal::new(),
                base_handler: Cell::new(None),
                cursor: RefCell::new(None),
                drag_highlight: RefCell::new(None),
                model_binding: RefCell::new(None),
                model_refreshing: Cell::new(false),
                model_dirty: Cell::new(false),
                key_controller: RefCell::new(None),
                drag_controller: RefCell::new(None),
                press: RefCell::new(None),
                motion: RefCell::new(None),
                prelight_row: RefCell::new(None),
                active_row: RefCell::new(None),
                active_row_active: Cell::new(false),
                in_widget: Cell::new(false),
                source_error: RefCell::new(None),
            }
        }));
        list.widget()
            .set_has_window(true)
            .expect("fresh ListBox window policy");
        let weak = list.downgrade();
        list.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh ListBox body");
        let weak = list.downgrade();
        let handler = list
            .widget()
            .connect_changed(move |change| {
                if let Some(list) = weak.upgrade() {
                    if matches!(change, WidgetChange::Destroyed) {
                        list.cleanup();
                    } else if matches!(change, WidgetChange::Visible(_)) {
                        let _ = list.invalidate_headers();
                    }
                }
            })
            .expect("fresh list box is live");
        list.0.base_handler.set(Some(handler));
        list.widget()
            .style_class()
            .set_accessible_role(LIST_BOX_ACCESSIBLE_ROLE);
        let controller = EventControllerKey::new(&list.widget()).expect("fresh list is live");
        // GtkListBox's cursor keys are class bindings, run after the bubble controllers.
        controller
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = list.downgrade();
        controller.connect_key_pressed(move |event| {
            weak.upgrade().is_some_and(|list| list.route_key(event))
        });
        *list.0.key_controller.borrow_mut() = Some(controller);
        list.install_pointer_controllers();
        let drag = EventController::with_class(
            &list.widget(),
            Rc::new(ListDragLifecycle(list.downgrade())),
        )
        .expect("fresh list drag controller");
        drag.set_propagation_phase(PropagationPhase::Target)
            .expect("fresh list drag target phase");
        list.0.drag_controller.replace(Some(drag));
        list
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn downgrade(&self) -> WeakListBox {
        WeakListBox(Rc::downgrade(&self.0))
    }

    /// Model factories run outside internal borrows. Replacing the binding disconnects the
    /// old observer; unchanged stable rows retain identity across model changes.
    pub fn bind_model<T: 'static>(
        &self,
        model: &ListModel<T>,
        factory: impl Fn(&Rc<T>) -> Result<OwnedWidget, ListBoxError> + 'static,
    ) -> Result<(), ListBoxError> {
        let binding = Rc::new(TypedListBinding {
            model: model.clone(),
            factory: Box::new(factory),
            rows: RefCell::new(Vec::new()),
            handler: Cell::new(None),
        });
        let weak = self.downgrade();
        binding.handler.set(Some(model.connect_changed(move |_| {
            if let Some(list) = weak.upgrade() {
                let _ = list.refresh_bound_model();
            }
        })));
        self.0.model_binding.replace(Some(binding));
        self.clear_rows()?;
        self.refresh_bound_model()
    }

    pub fn unbind_model(&self) -> Result<(), ListBoxError> {
        self.0.model_binding.replace(None);
        self.clear_rows()
    }

    fn clear_rows(&self) -> Result<(), ListBoxError> {
        for row in self.rows() {
            self.remove(&row)?;
            row.widget().destroy();
        }
        Ok(())
    }

    // Model changes during a refresh mark it dirty; the outer refresh then runs again.
    fn refresh_bound_model(&self) -> Result<(), ListBoxError> {
        self.0.model_dirty.set(true);
        if self.0.model_refreshing.replace(true) {
            return Ok(());
        }
        let result = loop {
            self.0.model_dirty.set(false);
            let binding = self.0.model_binding.borrow().clone();
            let Some(binding) = binding else {
                break Ok(());
            };
            let result = binding.refresh(self);
            if !self.0.model_dirty.get() {
                break result;
            }
        };
        self.0.model_refreshing.set(false);
        result
    }

    pub fn rows(&self) -> Vec<ListBoxRow> {
        self.0
            .rows
            .borrow()
            .iter()
            .map(|entry| entry.row.clone())
            .collect()
    }

    fn contains(&self, row: &ListBoxRow) -> bool {
        self.0
            .rows
            .borrow()
            .iter()
            .any(|entry| entry.row.same_row(row))
    }

    fn admitted(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        if self.contains(row) {
            Ok(())
        } else {
            Err(ListBoxError::ForeignRow)
        }
    }

    pub fn row_at_index(&self, index: i32) -> Option<ListBoxRow> {
        let index = usize::try_from(index).ok()?;
        self.0
            .rows
            .borrow()
            .get(index)
            .map(|entry| entry.row.clone())
    }

    pub fn row_at_y(&self, y: i32) -> Option<ListBoxRow> {
        let rows = self.0.rows.borrow();
        rows.binary_search_by(|entry| entry.row.0.band.get().compare(y))
            .ok()
            .map(|index| rows[index].row.clone())
    }

    pub fn insert(&self, child: OwnedWidget, position: i32) -> Result<ListBoxRow, ListBoxError> {
        let child = owning_body(child)?;
        let supplied = match child.downcast_ref::<ListBoxRow>() {
            Some(row) => Some(row.clone()),
            None => child
                .widget_state()
                .capture_typed_owned_body::<ListBoxRow>()?
                .and_then(|body| body.downcast_ref::<ListBoxRow>().cloned()),
        };
        let (row, object) = match supplied {
            Some(row) => (row, child),
            None => {
                let row = ListBoxRow::new();
                row.set_child(Some(child))?;
                row.widget().set_visible(true)?;
                (row.clone(), OwnedWidget::new(row))
            }
        };
        if row.list_box().is_some() || row.widget().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        let position = self.insertion_position(&row, position);
        let previous_css = position
            .checked_sub(1)
            .and_then(|index| Some(self.0.rows.borrow().get(index)?.css.id()));
        let weak = self.downgrade();
        let weak_row = row.downgrade();
        let handler = row.widget().connect_changed(move |change| {
            if let (Some(list), Some(row)) = (weak.upgrade(), weak_row.upgrade()) {
                if matches!(change, WidgetChange::Destroyed) {
                    let _ = list.remove_inner(&row, true);
                } else if matches!(change, WidgetChange::Visible(_)) {
                    let _ = list.invalidate_headers();
                }
            }
        })?;
        // The row's CSS node joins the list's before packing: under a realized list the pack
        // realizes the row, whose style context needs that node in the hierarchy.
        let admitted = self
            .0
            .css_children
            .admit_after(&row.widget(), previous_css)
            .map_err(ListBoxError::from)
            .and_then(
                |css| match self.0.body.pack_start(object.clone(), false, true, 0) {
                    Ok(body_id) => Ok((body_id, css)),
                    Err(error) => {
                        css.retire();
                        Err(error.into())
                    }
                },
            );
        let (body_id, css) = match admitted {
            Ok(admitted) => admitted,
            Err(error) => {
                row.widget().disconnect_changed(handler);
                return Err(error);
            }
        };
        row.0.parent.replace(Some(self.downgrade()));
        {
            let mut rows = self.0.rows.borrow_mut();
            let position = position.min(rows.len());
            rows.insert(
                position,
                RowAdmission {
                    row: row.clone(),
                    object,
                    css,
                    body_id,
                    header: None,
                    handler,
                },
            );
        }
        self.reorder_bodies()?;
        self.apply_row_filter(&row)?;
        row.update_style()?;
        self.update_placeholder()?;
        if self.widget().is_visible() {
            let callback = self.0.header.borrow().clone();
            self.update_header(&row, callback.as_ref())?;
            if let Some(next) = self.next_visible_row(&row) {
                self.update_header(&next, callback.as_ref())?;
            }
            self.reorder_bodies()?;
        }
        self.widget().queue_resize()?;
        Ok(row)
    }

    pub fn prepend(&self, child: OwnedWidget) -> Result<ListBoxRow, ListBoxError> {
        self.insert(child, 0)
    }

    pub fn remove(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        self.remove_inner(row, false)
    }

    // A destroyed row is removed silently and without header/order refresh.
    fn remove_inner(&self, row: &ListBoxRow, destroyed: bool) -> Result<(), ListBoxError> {
        let index = self
            .0
            .rows
            .borrow()
            .iter()
            .position(|entry| entry.row.same_row(row));
        let Some(index) = index else {
            return if destroyed {
                Ok(())
            } else {
                Err(ListBoxError::ForeignRow)
            };
        };
        let admission = self.0.rows.borrow_mut().remove(index);
        admission.css.retire();
        row.0.parent.take();
        if self
            .selected_row()
            .is_some_and(|selected| selected.same_row(row))
        {
            self.0.selected_row.take();
        }
        self.retire_pointer_row(row)?;
        if let Some(header) = admission.header.as_ref() {
            header.css.retire();
            let _ = self.0.body.remove(header.id);
        }
        let _ = self.0.body.remove(admission.body_id);
        row.0.header.take();
        drop(admission);
        // gtk_list_box_remove emits no selection signals while the list is being destroyed.
        if self.widget().is_destroyed() || self.widget().is_in_destruction() {
            return Ok(());
        }
        if !destroyed {
            self.refresh_headers()?;
            self.reorder_bodies()?;
        }
        if row.is_selected() {
            self.emit_selection(None)
        } else {
            Ok(())
        }
    }

    fn cleanup(&self) {
        self.0.css_children.retire();
        self.0.native_window.take();
        let _ = self.drag_unhighlight_row();
        self.0.model_binding.take();
        let rows = self.0.rows.take();
        self.0.selected_row.take();
        let placeholder = self.0.placeholder.take();
        for admission in rows {
            admission.row.0.parent.take();
            admission.row.0.header.take();
        }
        drop(placeholder);
        // As GObject dispose: the list's signals lose every handler, pending ones included.
        self.0.selected.disconnect_all();
        self.0.selection_changed.disconnect_all();
        self.0.activated.disconnect_all();
        self.0.select_all.disconnect_all();
        self.0.unselect_all.disconnect_all();
        self.0.policy.disconnect_all();
        self.0.actions.disconnect_all();
    }

    pub fn selected_row(&self) -> Option<ListBoxRow> {
        self.0
            .selected_row
            .borrow()
            .as_ref()
            .and_then(WeakListBoxRow::upgrade)
    }

    pub fn selected_rows(&self) -> Vec<ListBoxRow> {
        self.rows()
            .into_iter()
            .filter(ListBoxRow::is_selected)
            .collect()
    }

    pub fn selection_mode(&self) -> ListSelectionMode {
        self.0.selection_mode.get()
    }

    fn clear_selection(&self) -> bool {
        if self.selection_mode() == ListSelectionMode::None {
            return false;
        }
        let mut dirty = false;
        for row in self.rows() {
            if row.selectable() {
                dirty |= row.0.selected.replace(false);
            }
        }
        self.0.selected_row.take();
        dirty
    }

    // Class handler errors are returned after the remaining emissions complete.
    fn emit_selection(&self, selected: Option<ListBoxRow>) -> Result<(), ListBoxError> {
        self.synchronize_selection_flags()?;
        self.0.selected.emit(&selected);
        let class = self.0.class.row_selected(self, selected.as_ref());
        self.emit_selection_changed()?;
        class
    }

    fn emit_selection_changed(&self) -> Result<(), ListBoxError> {
        self.synchronize_selection_flags()?;
        let class = self.0.class.selected_rows_changed(self);
        self.0.selection_changed.emit(self);
        class
    }

    fn synchronize_selection_flags(&self) -> Result<(), ListBoxError> {
        for row in self.rows() {
            let widget = row.widget();
            if widget.is_destroyed() {
                continue;
            }
            if row.is_selected() {
                widget.set_state_flags(WidgetStateFlags::SELECTED, false)?;
            } else {
                widget.unset_state_flags(WidgetStateFlags::SELECTED)?;
            }
        }
        Ok(())
    }

    pub fn select_row(&self, row: Option<&ListBoxRow>) -> Result<(), ListBoxError> {
        let Some(row) = row else {
            return if self.clear_selection() {
                self.emit_selection(None)
            } else {
                Ok(())
            };
        };
        self.admitted(row)?;
        if !row.selectable()
            || row.is_selected()
            || self.selection_mode() == ListSelectionMode::None
        {
            return Ok(());
        }
        if self.selection_mode() != ListSelectionMode::Multiple {
            self.clear_selection();
        }
        row.0.selected.set(true);
        self.0.selected_row.replace(Some(row.downgrade()));
        self.emit_selection(Some(row.clone()))
    }

    pub fn unselect_row(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        self.admitted(row)?;
        if !row.is_selected() || self.selection_mode() == ListSelectionMode::None {
            return Ok(());
        }
        if self.selection_mode() != ListSelectionMode::Multiple {
            self.clear_selection();
        } else if row.selectable() {
            row.0.selected.set(false);
        }
        self.emit_selection(None)
    }

    pub fn select_all(&self) -> Result<(), ListBoxError> {
        if self.selection_mode() != ListSelectionMode::Multiple || self.0.rows.borrow().is_empty() {
            return Ok(());
        }
        for row in self.rows() {
            if row.selectable() && shown(&row) {
                row.0.selected.set(true);
            }
        }
        self.emit_selection_changed()
    }

    pub fn unselect_all(&self) -> Result<(), ListBoxError> {
        if self.selection_mode() == ListSelectionMode::Browse || !self.clear_selection() {
            return Ok(());
        }
        self.emit_selection(None)
    }

    pub fn selected_foreach(&self, mut callback: impl FnMut(&ListBox, &ListBoxRow)) -> usize {
        let mut count = 0;
        for row in self.rows() {
            if self.contains(&row) && row.is_selected() {
                callback(self, &row);
                count += 1;
            }
        }
        count
    }

    pub fn set_selection_mode(&self, mode: ListSelectionMode) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        let previous = self.selection_mode();
        if previous == mode {
            return Ok(());
        }
        let dirty = (mode == ListSelectionMode::None || previous == ListSelectionMode::Multiple)
            && self.clear_selection();
        self.0.selection_mode.set(mode);
        for row in self.rows() {
            row.update_style()?;
        }
        self.widget().notify_property("selection-mode");
        self.0
            .policy
            .emit(&ListBoxPolicyChange::SelectionMode(PropertyChange {
                previous,
                current: mode,
            }));
        if dirty {
            self.emit_selection(None)?;
        }
        Ok(())
    }

    pub fn activate_on_single_click(&self) -> bool {
        self.0.activate_single_click.get()
    }

    pub fn set_activate_on_single_click(&self, value: bool) {
        // Terminal destroy: a destroyed list keeps its policy and notifies nothing.
        if self.widget().is_destroyed() {
            return;
        }
        let previous = self.0.activate_single_click.replace(value);
        if previous != value {
            self.widget().notify_property("activate-on-single-click");
            self.0
                .policy
                .emit(&ListBoxPolicyChange::ActivateOnSingleClick(
                    PropertyChange {
                        previous,
                        current: value,
                    },
                ));
        }
    }

    pub fn select_and_activate(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        self.select_and_activate_full(row, true)
    }

    /// A primary press and release on row without modifiers, as the multipress gesture
    /// handles them.
    pub fn click_row(&self, row: &ListBoxRow, click_count: u32) -> Result<(), ListBoxError> {
        self.widget().ensure_interactive()?;
        row.widget().ensure_interactive()?;
        self.admitted(row)?;
        self.0.active_row.take();
        self.press_row(row, click_count)?;
        self.release_row(click_count, false, false)
    }

    /// Emit the select-all action signal, then run the class handler.
    pub fn emit_select_all(&self) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        self.0.select_all.emit(self);
        self.0.class.select_all(self)
    }

    pub fn emit_unselect_all(&self) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        self.0.unselect_all.emit(self);
        self.0.class.unselect_all(self)
    }

    pub fn cursor_row(&self) -> Option<ListBoxRow> {
        self.0
            .cursor
            .borrow()
            .as_ref()
            .and_then(WeakListBoxRow::upgrade)
            .filter(|row| self.contains(row) && shown(row))
    }

    /// Emit the keybinding action signal, then run the matching class handler.
    pub fn emit_cursor_action(
        &self,
        action: ListBoxAction,
        step: ListBoxMovementStep,
        count: i32,
        extend: bool,
        modify: bool,
    ) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        let request = ListBoxActionRequest {
            list: self.clone(),
            action,
            step,
            count,
            extend,
            modify,
        };
        self.0.actions.emit(&request);
        match action {
            ListBoxAction::ActivateCursorRow => self.0.class.activate_cursor_row(self),
            ListBoxAction::ToggleCursorRow => self.0.class.toggle_cursor_row(self),
            ListBoxAction::MoveCursor => self.0.class.move_cursor(&request),
        }
    }

    pub fn default_activate_cursor_row(&self) -> Result<(), ListBoxError> {
        match self.cursor_row() {
            Some(row) => self.select_and_activate(&row),
            None => Ok(()),
        }
    }

    pub fn default_toggle_cursor_row(&self) -> Result<(), ListBoxError> {
        let Some(row) = self.cursor_row() else {
            return Ok(());
        };
        if row.is_selected()
            && matches!(
                self.selection_mode(),
                ListSelectionMode::Single | ListSelectionMode::Multiple
            )
        {
            self.unselect_row(&row)
        } else {
            self.select_and_activate(&row)
        }
    }

    /// GTK's move-cursor handler: edges or no cursor run keynav-failed (unhandled, toplevel
    /// focus moves); else the cursor row takes focus and, without modify, the selection.
    pub fn default_move_cursor(&self, request: &ListBoxActionRequest) -> Result<(), ListBoxError> {
        let rows = self.rows();
        let cursor = self.cursor_row();
        let count = request.count;
        let index = cursor
            .as_ref()
            .and_then(|cursor| rows.iter().position(|row| row.same_row(cursor)));
        let focusable = |row: &ListBoxRow| shown(row) && row.widget().is_effectively_sensitive();
        let target = match request.step {
            ListBoxMovementStep::BufferEnds if count < 0 => rows.iter().find(|row| focusable(row)),
            ListBoxMovementStep::BufferEnds => rows.iter().rev().find(|row| focusable(row)),
            ListBoxMovementStep::DisplayLines => index.and_then(|mut index| {
                for _ in count..0 {
                    index = rows[..index].iter().rposition(focusable)?;
                }
                for _ in 0..count {
                    index += 1 + rows[index + 1..].iter().position(focusable)?;
                }
                rows.get(index)
            }),
            ListBoxMovementStep::Pages => {
                index.and_then(|index| self.page_target(&rows, index, count))
            }
        };
        let target = target
            .filter(|row| !cursor.as_ref().is_some_and(|cursor| cursor.same_row(row)))
            .cloned();
        let Some(row) = target else {
            let (direction, tab) = if count < 0 {
                (WidgetFocusDirection::Up, WidgetFocusDirection::TabBackward)
            } else {
                (WidgetFocusDirection::Down, WidgetFocusDirection::TabForward)
            };
            if !self.widget().keynav_failed(direction)? {
                self.widget().get_toplevel()?.child_focus(tab)?;
            }
            return Ok(());
        };
        let (modify, extend) = self.selection_modifiers(request)?;
        self.update_cursor(&row, true)?;
        if !modify {
            self.update_selection_full(&row, false, extend, true)?;
        }
        Ok(())
    }

    // Row at the cursor band start plus count page increments, clamped like GTK's CLAMP into
    // the list height; without a hit, the last shown row forward or the first row backward.
    fn page_target<'a>(
        &self,
        rows: &'a [ListBoxRow],
        index: usize,
        count: i32,
    ) -> Option<&'a ListBoxRow> {
        let page = self
            .adjustment()
            .map_or(LIST_BOX_DEFAULT_PAGE_INCREMENT, |adjustment| {
                adjustment.get_page_increment()
            });
        let page = page.trunc().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i64;
        let start = i64::from(rows[index].0.band.get().y);
        let last_y = i64::from(self.widget().allocation().height) - 1;
        let wanted = start + page * i64::from(count);
        let end = if wanted > last_y {
            last_y
        } else {
            wanted.max(0)
        };
        let hit = i32::try_from(end).ok().and_then(|end| self.row_at_y(end));
        let hit = match hit {
            Some(hit) => rows.iter().find(|row| row.same_row(&hit)),
            None if count > 0 => rows[index..].iter().rev().find(|row| shown(row)),
            None => rows.first(),
        }?;
        if !hit.same_row(&rows[index]) {
            return Some(hit);
        }
        let next = if count < 0 {
            index.saturating_sub(1)
        } else {
            index + 1
        };
        rows.get(next).or(Some(hit))
    }

    // Modify and extend intents of the current event; explicit emissions outside event
    // dispatch use the request flags.
    fn selection_modifiers(
        &self,
        request: &ListBoxActionRequest,
    ) -> Result<(bool, bool), ListBoxError> {
        Ok(self
            .current_selection_modifiers()?
            .unwrap_or((request.modify, request.extend)))
    }

    // get_current_selection_modifiers: (modify, extend) of the current event's state; None
    // outside event dispatch, both false for an event without a state.
    fn current_selection_modifiers(&self) -> Result<Option<(bool, bool)>, ListBoxError> {
        let Some(runtime) = self.widget().current_event_runtime()? else {
            return Ok(None);
        };
        let Some(state) = runtime.get_current_event_state() else {
            return Ok(Some((false, false)));
        };
        let masks = self.selection_masks();
        Ok(Some((
            state & masks.modify == masks.modify,
            state & masks.extend == masks.extend,
        )))
    }

    /// gtk_list_box_focus: the focus child moves first, then rows step with their headers; entry
    /// picks the selected row, else the first (last backward) one; Up/Down edges keynav-fail.
    pub fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        use WidgetFocusDirection as D;
        let rows = self.rows();
        let focusable = |row: &&ListBoxRow| shown(row) && row.widget().is_sensitive();
        let header = |row: &ListBoxRow| row.header().map(|header| header.widget_state());
        let backward = matches!(direction, D::Up | D::TabBackward);
        let forward = matches!(direction, D::Down | D::TabForward);
        let next = if let Some(focus) = self.widget().get_focus_child() {
            if focus.child_focus(direction)? {
                return Ok(true);
            }
            let row_index = rows
                .iter()
                .position(|row| row.widget().shares_state_with(&focus));
            let header_index = rows
                .iter()
                .position(|row| header(row).is_some_and(|header| header.shares_state_with(&focus)));
            if backward {
                if let Some(owner) = row_index.and_then(|index| header(&rows[index])) {
                    if owner.child_focus(direction)? {
                        return Ok(true);
                    }
                }
                row_index
                    .or(header_index)
                    .and_then(|index| rows[..index].iter().rev().find(focusable))
            } else if forward {
                let start = row_index.map(|index| index + 1).or(header_index);
                start.and_then(|start| rows[start..].iter().find(focusable))
            } else {
                None
            }
            .cloned()
        } else if backward {
            self.selected_row()
                .or_else(|| rows.iter().rev().find(focusable).cloned())
        } else {
            self.selected_row()
                .or_else(|| rows.iter().find(focusable).cloned())
        };
        let Some(row) = next else {
            return Ok(
                matches!(direction, D::Up | D::Down) && self.widget().keynav_failed(direction)?
            );
        };
        if forward {
            if let Some(header) = header(&row) {
                if header.child_focus(direction)? {
                    return Ok(true);
                }
            }
        }
        row.widget().child_focus(direction)
    }

    // gtk_list_box_row_set_focus: Ctrl moves only the cursor; otherwise the row is selected.
    fn focus_row(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        let (modify, _) = self.current_selection_modifiers()?.unwrap_or_default();
        if modify {
            self.update_cursor(row, true)
        } else {
            self.update_selection_full(row, false, false, true)
        }
    }

    fn selection_masks(&self) -> SelectionMasks {
        use crate::accelerator::{ACCEL_CONTROL, ACCEL_SHIFT, AcceleratorPolicy};
        use crate::gdk_keymap::GdkModifierIntent;
        let widget = self.widget();
        let keymap = widget
            .bound_native_screen()
            .ok()
            .flatten()
            .and_then(|screen| screen.get_prepared_keymap().ok().flatten());
        let mask = |intent, fallback| {
            keymap
                .as_ref()
                .and_then(|keymap| widget.get_modifier_mask(keymap, intent).ok())
                .unwrap_or(fallback)
        };
        let default = match widget.containing_window() {
            Ok(Some(window)) => window.accelerator_policy().get_default_mod_mask(),
            _ => mask(
                GdkModifierIntent::DefaultModMask,
                AcceleratorPolicy::default().get_default_mod_mask(),
            ),
        };
        SelectionMasks {
            extend: mask(GdkModifierIntent::ExtendSelection, ACCEL_SHIFT),
            modify: mask(GdkModifierIntent::ModifySelection, ACCEL_CONTROL),
            default,
        }
    }

    // Key bindings run their action signal; failures are kept for take_source_error.
    fn route_key(&self, event: &crate::event_controller::ControllerKeyEvent) -> bool {
        let masks = self.selection_masks();
        let Some(binding) = key_binding(event, masks) else {
            return false;
        };
        let result = match binding {
            ListKeyBinding::Cursor(action, step, count) => {
                let extend = event.state & masks.extend == masks.extend;
                let modify = event.state & masks.modify == masks.modify;
                self.emit_cursor_action(action, step, count, extend, modify)
            }
            ListKeyBinding::SelectAll => self.emit_select_all(),
            ListKeyBinding::UnselectAll => self.emit_unselect_all(),
        };
        self.keep_error(result);
        true
    }

    fn keep_error(&self, result: Result<(), ListBoxError>) {
        if let Err(error) = result {
            self.0.source_error.replace(Some(error));
        }
    }

    /// The last failure raised inside a key, pointer or model callback.
    pub fn take_source_error(&self) -> Option<ListBoxError> {
        self.0.source_error.take()
    }

    // Cursor update: scroll the row and a drawable header into the adjustment page, focus it
    // when asked, redraw and report the active descendant.
    fn update_cursor(&self, row: &ListBoxRow, grab: bool) -> Result<(), ListBoxError> {
        self.0.cursor.replace(Some(row.downgrade()));
        if let Some(adjustment) = self.adjustment() {
            let allocation = row.widget().allocation();
            let (mut y, mut height) = (allocation.y, allocation.height);
            let header = row.header().map(|header| header.widget_state());
            if let Some(header) = header.filter(WidgetState::is_drawable) {
                let allocation = header.allocation();
                y = allocation.y;
                height = height.saturating_add(allocation.height);
            }
            let start = f64::from(y);
            adjustment
                .clamp_page(start, start + f64::from(height))
                .map_err(ListBoxError::Adjustment)?;
        }
        if grab {
            row.widget().grab_focus()?;
        }
        row.widget().queue_draw()?;
        let accessible = self.widget().get_accessible().map_err(accessible_error)?;
        let descendant = row.widget().get_accessible().map_err(accessible_error)?;
        accessible.notify_active_descendant(Some(&descendant));
        Ok(())
    }

    // GTK's update_selection_full: the selection rule of each mode after moving the cursor.
    fn update_selection_full(
        &self,
        row: &ListBoxRow,
        modify: bool,
        extend: bool,
        grab: bool,
    ) -> Result<(), ListBoxError> {
        self.update_cursor(row, grab)?;
        let mode = self.selection_mode();
        if mode == ListSelectionMode::None || !row.selectable() {
            return Ok(());
        }
        match mode {
            ListSelectionMode::Multiple if extend => {
                let anchor = self.selected_row();
                self.clear_selection();
                let Some(anchor) = anchor else {
                    row.0.selected.set(true);
                    self.0.selected_row.replace(Some(row.downgrade()));
                    return self.emit_selection(Some(row.clone()));
                };
                self.select_all_between(&anchor, row);
                self.0.selected_row.replace(Some(anchor.downgrade()));
                self.emit_selection_changed()
            }
            ListSelectionMode::Multiple if modify => {
                let selected = !row.is_selected();
                row.0.selected.set(selected);
                self.emit_selection(selected.then(|| row.clone()))
            }
            ListSelectionMode::Single => {
                let was_selected = row.is_selected();
                self.clear_selection();
                let selected = !modify || !was_selected;
                row.0.selected.set(selected);
                let current = selected.then(|| row.clone());
                self.0
                    .selected_row
                    .replace(current.as_ref().map(ListBoxRow::downgrade));
                self.emit_selection(current)
            }
            _ => {
                self.clear_selection();
                row.0.selected.set(true);
                self.0.selected_row.replace(Some(row.downgrade()));
                self.emit_selection(Some(row.clone()))
            }
        }
    }

    // Selects every shown selectable row between the two rows, inclusive.
    fn select_all_between(&self, first: &ListBoxRow, last: &ListBoxRow) {
        let rows = self.rows();
        let position = |target: &ListBoxRow| rows.iter().position(|row| row.same_row(target));
        let (Some(first), Some(last)) = (position(first), position(last)) else {
            return;
        };
        for row in &rows[first.min(last)..=first.max(last)] {
            if shown(row) && row.selectable() {
                row.0.selected.set(true);
            }
        }
    }

    fn activate_row(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        if !row.activatable() {
            return Ok(());
        }
        // An Actionable row with an action helper activates its action instead of row-activated.
        let widget = row.widget_state();
        if widget.action_binding_snapshot().is_some() {
            let _ = widget.activate_bound_action();
            return Ok(());
        }
        self.0.activated.emit(row);
        self.0.class.row_activated(self, row)
    }

    fn select_and_activate_full(&self, row: &ListBoxRow, grab: bool) -> Result<(), ListBoxError> {
        self.admitted(row)?;
        self.select_row(Some(row))?;
        self.update_cursor(row, grab)?;
        self.activate_row(row)
    }

    fn install_pointer_controllers(&self) {
        let press = GestureMultiPress::new(&self.widget()).expect("fresh list press gesture");
        press.set_button(crate::gdk_event::GDK_BUTTON_PRIMARY);
        press.set_touch_only(false);
        press
            .controller()
            .set_propagation_phase(PropagationPhase::Bubble)
            .expect("fresh list press phase");
        let weak = self.downgrade();
        press.connect_pressed(move |event| {
            if let Some(list) = weak.upgrade() {
                list.keep_error(list.multipress_pressed(event));
            }
        });
        let weak = self.downgrade();
        press.connect_released(move |event| {
            let Some(list) = weak.upgrade() else {
                return;
            };
            let gesture = list
                .0
                .press
                .borrow()
                .as_ref()
                .map(GestureMultiPress::gesture);
            if let Some(gesture) = gesture {
                list.keep_error(list.multipress_released(&gesture, event));
            }
        });
        self.0.press.replace(Some(press));
        let motion = EventControllerMotion::new(&self.widget()).expect("fresh list motion");
        // Stands in for the enter, motion and leave vfuncs, which run before bubble controllers.
        motion
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
        let track = |list: &WeakListBox, change: PointerChange| {
            if let Some(list) = list.upgrade() {
                list.keep_error(list.track_pointer(change));
            }
        };
        let weak = self.downgrade();
        motion.connect_enter(move |point| track(&weak, PointerChange::Enter(point.y)));
        let weak = self.downgrade();
        motion.connect_motion(move |point| track(&weak, PointerChange::Motion(point.y)));
        let weak = self.downgrade();
        motion.connect_leave(move |_| track(&weak, PointerChange::Leave));
        self.0.motion.replace(Some(motion));
    }

    // Enter and in-widget motion prelight the row under the pointer and keep the pressed row
    // active only while the pointer stays on it; leaving clears both.
    fn track_pointer(&self, change: PointerChange) -> Result<(), ListBoxError> {
        let y = match change {
            PointerChange::Enter(y) => {
                self.0.in_widget.set(true);
                Some(y)
            }
            PointerChange::Motion(y) if self.0.in_widget.get() => Some(y),
            PointerChange::Motion(_) => return Ok(()),
            PointerChange::Leave => {
                self.0.in_widget.set(false);
                None
            }
        };
        let row = y.and_then(|y| self.row_at_y(y as i32));
        self.update_prelight(row.as_ref())?;
        self.update_active(row.as_ref())
    }

    fn update_prelight(&self, row: Option<&ListBoxRow>) -> Result<(), ListBoxError> {
        let current = self
            .0
            .prelight_row
            .borrow()
            .as_ref()
            .and_then(WeakListBoxRow::upgrade);
        let unchanged = match (&current, row) {
            (None, None) => true,
            (Some(current), Some(row)) => current.same_row(row),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        if let Some(current) = current {
            current
                .widget()
                .unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        }
        let row = row.filter(|row| row.widget().is_effectively_sensitive());
        self.0.prelight_row.replace(row.map(ListBoxRow::downgrade));
        if let Some(row) = row {
            row.widget()
                .set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    fn update_active(&self, row: Option<&ListBoxRow>) -> Result<(), ListBoxError> {
        let Some(active) = self.active_row() else {
            return Ok(());
        };
        let value = row.is_some_and(|row| row.same_row(&active));
        if self.0.active_row_active.replace(value) == value {
            return Ok(());
        }
        if value {
            active
                .widget()
                .set_state_flags(WidgetStateFlags::ACTIVE, false)?;
        } else {
            active
                .widget()
                .unset_state_flags(WidgetStateFlags::ACTIVE)?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    // A removed row loses its prelight and active state and stops being the cursor.
    fn retire_pointer_row(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        let is_row = |slot: &RefCell<Option<WeakListBoxRow>>| {
            let current = slot.borrow().as_ref().and_then(WeakListBoxRow::upgrade);
            current.is_some_and(|current| current.same_row(row))
        };
        if is_row(&self.0.cursor) {
            self.0.cursor.take();
        }
        if is_row(&self.0.prelight_row) {
            self.0.prelight_row.take();
            row.widget().unset_state_flags(WidgetStateFlags::PRELIGHT)?;
        }
        if is_row(&self.0.active_row) {
            self.0.active_row.take();
            row.widget().unset_state_flags(WidgetStateFlags::ACTIVE)?;
        }
        Ok(())
    }

    fn active_row(&self) -> Option<ListBoxRow> {
        self.0
            .active_row
            .borrow()
            .as_ref()
            .and_then(WeakListBoxRow::upgrade)
    }

    // A primary press arms the sensitive row under the pointer; a second press activates it
    // when single-click activation is off.
    fn multipress_pressed(&self, press: &GesturePress) -> Result<(), ListBoxError> {
        self.0.active_row.take();
        match self.row_at_y(press.position.y as i32) {
            Some(row) => self.press_row(&row, press.count),
            None => Ok(()),
        }
    }

    fn press_row(&self, row: &ListBoxRow, count: u32) -> Result<(), ListBoxError> {
        if !row.widget().is_effectively_sensitive() {
            return Ok(());
        }
        self.0.active_row.replace(Some(row.downgrade()));
        self.0.active_row_active.set(true);
        row.widget()
            .set_state_flags(WidgetStateFlags::ACTIVE, false)?;
        self.widget().queue_draw()?;
        if count == 2 && !self.activate_on_single_click() {
            self.activate_row(row)?;
        }
        Ok(())
    }

    // Releasing over the still-active row selects and activates it on a single click, else
    // applies the Shift/Control selection rule; touch input inverts the modify intent.
    fn multipress_released(
        &self,
        gesture: &crate::gesture::Gesture,
        press: &GesturePress,
    ) -> Result<(), ListBoxError> {
        let event = gesture.get_last_event(gesture.get_current_sequence());
        let state = event
            .as_ref()
            .and_then(|event| event.get_state())
            .unwrap_or(0);
        let touch = event
            .and_then(|event| event.get_source_device())
            .is_some_and(|device| {
                device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            });
        let masks = self.selection_masks();
        let modify = (state & masks.modify == masks.modify) != touch;
        let extend = state & masks.extend == masks.extend;
        self.release_row(press.count, modify, extend)
    }

    fn release_row(&self, count: u32, modify: bool, extend: bool) -> Result<(), ListBoxError> {
        let active = self.active_row().filter(|_| self.0.active_row_active.get());
        let result = match &active {
            Some(row) => {
                row.widget().unset_state_flags(WidgetStateFlags::ACTIVE)?;
                let grab = row.widget().focus_on_click();
                if count == 1 && self.activate_on_single_click() {
                    self.select_and_activate_full(row, grab)
                } else {
                    self.update_selection_full(row, modify, extend, grab)
                }
            }
            None => Ok(()),
        };
        if let Some(row) = self.0.active_row.take().and_then(|row| row.upgrade()) {
            if self.0.active_row_active.replace(false) {
                row.widget().unset_state_flags(WidgetStateFlags::ACTIVE)?;
            }
            self.widget().queue_draw()?;
        }
        result
    }

    pub fn connect_cursor_action(
        &self,
        action: ListBoxAction,
        callback: impl Fn(&ListBoxActionRequest) + 'static,
    ) -> HandlerId {
        self.0.actions.connect(move |request| {
            if request.action == action {
                callback(request);
            }
        })
    }

    pub fn drag_highlight_row(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        self.widget().ensure_live()?;
        self.admitted(row)?;
        if self
            .0
            .drag_highlight
            .borrow()
            .as_ref()
            .is_some_and(|current| current.same_row(row))
        {
            return Ok(());
        }
        self.drag_unhighlight_row()?;
        self.0.drag_highlight.replace(Some(row.clone()));
        row.widget()
            .set_state_flags(WidgetStateFlags::DROP_ACTIVE, false)?;
        row.widget().queue_draw()?;
        Ok(())
    }

    pub fn drag_unhighlight_row(&self) -> Result<(), ListBoxError> {
        let previous = self.0.drag_highlight.take();
        if let Some(row) = previous {
            if !row.widget().is_destroyed() {
                row.widget()
                    .unset_state_flags(WidgetStateFlags::DROP_ACTIVE)?;
                row.widget().queue_draw()?;
            }
        }
        Ok(())
    }

    pub fn connect_select_all(&self, callback: impl Fn(&ListBox) + 'static) -> HandlerId {
        self.0.select_all.connect(callback)
    }

    pub fn connect_unselect_all(&self, callback: impl Fn(&ListBox) + 'static) -> HandlerId {
        self.0.unselect_all.connect(callback)
    }

    pub fn adjustment(&self) -> Option<Adjustment> {
        self.0.adjustment.borrow().clone()
    }

    // Parent scroll authority for focus and page navigation. ListBox neither configures it
    // nor shifts content on change; the scrolling container owns that.
    pub fn set_adjustment(&self, adjustment: Option<Adjustment>) {
        if self.widget().is_destroyed() {
            return;
        }
        self.0.adjustment.replace(adjustment);
    }

    pub fn set_sort_func(
        &self,
        callback: Option<Rc<ListBoxSortCallback>>,
    ) -> Result<(), ListBoxError> {
        self.0.sort.replace(callback);
        self.invalidate_sort()
    }

    pub fn set_filter_func(
        &self,
        callback: Option<Rc<ListBoxFilterCallback>>,
    ) -> Result<(), ListBoxError> {
        self.0.filter.replace(callback);
        self.invalidate_filter()
    }

    pub fn set_header_func(
        &self,
        callback: Option<Rc<ListBoxHeaderCallback>>,
    ) -> Result<(), ListBoxError> {
        self.0.header.replace(callback);
        self.invalidate_headers()
    }

    pub fn invalidate_sort(&self) -> Result<(), ListBoxError> {
        if self.refresh_sort() {
            self.refresh_css_order()?;
        }
        self.invalidate_headers()
    }

    pub fn invalidate_filter(&self) -> Result<(), ListBoxError> {
        self.refresh_filter()?;
        self.invalidate_headers()
    }

    pub fn invalidate_headers(&self) -> Result<(), ListBoxError> {
        self.refresh_headers()?;
        self.reorder_bodies()
    }

    fn row_changed(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        self.admitted(row)?;
        self.refresh_sort();
        self.refresh_filter()?;
        self.invalidate_headers()?;
        self.widget().queue_resize()?;
        Ok(())
    }

    // Upper bound of the sorted insertion point; never panics on inconsistent comparators.
    fn insertion_position(&self, row: &ListBoxRow, position: i32) -> usize {
        let rows = self.rows();
        let sort = self.0.sort.borrow().clone();
        match sort {
            Some(sort) => rows.partition_point(|existing| sort(existing, row) != Ordering::Greater),
            None => usize::try_from(position)
                .ok()
                .filter(|index| *index <= rows.len())
                .unwrap_or(rows.len()),
        }
    }

    fn apply_row_filter(&self, row: &ListBoxRow) -> Result<(), ListBoxError> {
        let filter = self.0.filter.borrow().clone();
        let visible = filter.is_none_or(|filter| filter(row));
        row.widget().set_child_visible(visible)?;
        Ok(())
    }

    fn next_visible_row(&self, row: &ListBoxRow) -> Option<ListBoxRow> {
        let rows = self.rows();
        let position = rows.iter().position(|entry| entry.same_row(row))?;
        rows[position + 1..]
            .iter()
            .find(|entry| !entry.widget().is_destroyed() && shown(entry))
            .cloned()
    }

    fn reorder_rows(&self, order: &[ListBoxRow]) {
        self.0.rows.borrow_mut().sort_by_key(|entry| {
            order
                .iter()
                .position(|row| row.same_row(&entry.row))
                .unwrap_or(usize::MAX)
        });
    }

    // Stable insertion sort through upper bounds, tolerant of inconsistent comparators.
    fn refresh_sort(&self) -> bool {
        let sort = self.0.sort.borrow().clone();
        let Some(sort) = sort else {
            return false;
        };
        let mut sorted: Vec<ListBoxRow> = Vec::new();
        for row in self.rows() {
            let index =
                sorted.partition_point(|existing| sort(existing, &row) != Ordering::Greater);
            sorted.insert(index, row);
        }
        self.reorder_rows(&sorted);
        true
    }

    fn refresh_css_order(&self) -> Result<(), ListBoxError> {
        let order: Vec<_> = self
            .0
            .rows
            .borrow()
            .iter()
            .map(|entry| entry.css.id())
            .collect();
        for pair in order.windows(2) {
            self.0.css_children.move_after(pair[1], Some(pair[0]))?;
        }
        Ok(())
    }

    fn refresh_filter(&self) -> Result<(), ListBoxError> {
        for row in self.rows() {
            self.apply_row_filter(&row)?;
        }
        self.update_placeholder()
    }

    // Pack an internal child and remove it from the list again when it is destroyed.
    fn admit_child(
        &self,
        object: OwnedWidget,
        on_destroyed: impl Fn(&ListBox, WidgetBoxChildId) + 'static,
    ) -> Result<ChildAdmission, ListBoxError> {
        let css = self.0.css_children.admit_append(&object.widget_state())?;
        let id = self.0.body.pack_start(object.clone(), false, true, 0)?;
        let weak = self.downgrade();
        let handler = object.widget_state().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let Some(list) = weak.upgrade() {
                    on_destroyed(&list, id);
                }
            }
        });
        match handler {
            Ok(handler) => Ok(ChildAdmission {
                id,
                css,
                object,
                handler,
            }),
            Err(error) => {
                let _ = self.0.body.remove(id);
                Err(error.into())
            }
        }
    }

    fn refresh_headers(&self) -> Result<(), ListBoxError> {
        if self.widget().is_visible() {
            let callback = self.0.header.borrow().clone();
            for row in self.rows() {
                self.update_header(&row, callback.as_ref())?;
            }
        }
        self.update_placeholder()
    }

    fn with_entry<R>(
        &self,
        row: &ListBoxRow,
        action: impl FnOnce(&mut RowAdmission) -> R,
    ) -> Result<R, ListBoxError> {
        let mut rows = self.0.rows.borrow_mut();
        let entry = rows
            .iter_mut()
            .find(|entry| entry.row.same_row(row))
            .ok_or(ListBoxError::ForeignRow)?;
        Ok(action(entry))
    }

    fn update_header(
        &self,
        row: &ListBoxRow,
        callback: Option<&Rc<ListBoxHeaderCallback>>,
    ) -> Result<(), ListBoxError> {
        let previous = {
            let rows = self.rows();
            let position = rows
                .iter()
                .position(|entry| entry.same_row(row))
                .ok_or(ListBoxError::ForeignRow)?;
            rows[..position]
                .iter()
                .rev()
                .find(|entry| !entry.widget().is_destroyed() && shown(entry))
                .cloned()
        };
        let before = row.header();
        let callback = callback.filter(|_| shown(row));
        match callback {
            Some(callback) => callback(row, previous.as_ref()),
            None => row.set_header(None)?,
        }
        let desired = row.header();
        let unchanged = match (&before, &desired) {
            (None, None) => true,
            (Some(before), Some(desired)) => same_widget(before, desired),
            _ => false,
        };
        if callback.is_some() && unchanged {
            return Ok(());
        }
        let old = self.with_entry(row, |entry| entry.header.take())?;
        if let Some(old) = old {
            if desired
                .as_ref()
                .is_some_and(|desired| same_widget(&old.object, desired))
            {
                self.with_entry(row, |entry| entry.header = Some(old))?;
                return Ok(());
            }
            old.css.retire();
            self.0.body.remove(old.id)?;
        }
        let Some(header) = desired else {
            return Ok(());
        };
        let reused = self
            .0
            .rows
            .borrow_mut()
            .iter_mut()
            .find(|entry| {
                entry
                    .header
                    .as_ref()
                    .is_some_and(|current| same_widget(&current.object, &header))
            })
            .and_then(|entry| entry.header.take());
        let admission = match reused {
            Some(admission) => admission,
            None => self.admit_child(header.clone(), |list, id| {
                let retired = list
                    .0
                    .rows
                    .borrow_mut()
                    .iter_mut()
                    .find(|entry| entry.header.as_ref().is_some_and(|header| header.id == id))
                    .and_then(|entry| Some((entry.row.clone(), entry.header.take()?)));
                if let Some((row, header)) = retired {
                    if row
                        .header()
                        .is_some_and(|desired| same_widget(&desired, &header.object))
                    {
                        row.0.header.take();
                    }
                    header.css.retire();
                    let _ = list.0.body.remove(id);
                }
            })?,
        };
        let id = admission.id;
        if self
            .with_entry(row, |entry| entry.header = Some(admission))
            .is_err()
        {
            let _ = self.0.body.remove(id);
            return Err(ListBoxError::ForeignRow);
        }
        header.widget_state().set_visible(true)?;
        Ok(())
    }

    fn reorder_bodies(&self) -> Result<(), ListBoxError> {
        let mut order = Vec::new();
        if let Some(placeholder) = self.0.placeholder.borrow().as_ref() {
            order.push(placeholder.id);
        }
        for row in self.0.rows.borrow().iter() {
            if let Some(header) = row.header.as_ref() {
                order.push(header.id);
            }
            order.push(row.body_id);
        }
        for (position, id) in order.into_iter().enumerate() {
            self.0.body.reorder_child(id, position as i32)?;
        }
        Ok(())
    }

    pub fn set_placeholder(&self, placeholder: Option<OwnedWidget>) -> Result<(), ListBoxError> {
        let placeholder = placeholder.map(owning_body).transpose()?;
        let old = self.0.placeholder.take();
        if let Some(old) = old {
            old.css.retire();
            self.0.body.remove(old.id)?;
        }
        if let Some(placeholder) = placeholder {
            let admission = self.admit_child(placeholder, |list, id| {
                let retired = {
                    let mut slot = list.0.placeholder.borrow_mut();
                    if slot.as_ref().is_some_and(|admission| admission.id == id) {
                        slot.take()
                    } else {
                        None
                    }
                };
                if let Some(retired) = retired {
                    retired.css.retire();
                    let _ = list.0.body.remove(id);
                }
            })?;
            self.0.placeholder.replace(Some(admission));
        }
        self.update_placeholder()?;
        self.reorder_bodies()
    }

    fn update_placeholder(&self) -> Result<(), ListBoxError> {
        let placeholder = self
            .0
            .placeholder
            .borrow()
            .as_ref()
            .map(|placeholder| placeholder.object.clone());
        if let Some(placeholder) = placeholder {
            let empty = !self.rows().iter().any(shown);
            placeholder.widget_state().set_child_visible(empty)?;
        }
        Ok(())
    }

    pub fn connect_row_selected(
        &self,
        callback: impl Fn(&Option<ListBoxRow>) + 'static,
    ) -> HandlerId {
        self.0.selected.connect(callback)
    }

    pub fn connect_selected_rows_changed(
        &self,
        callback: impl Fn(&ListBox) + 'static,
    ) -> HandlerId {
        self.0.selection_changed.connect(callback)
    }

    pub fn connect_row_activated(&self, callback: impl Fn(&ListBoxRow) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_row_activated_after(
        &self,
        callback: impl Fn(&ListBoxRow) + 'static,
    ) -> HandlerId {
        self.0.activated.connect_after(callback)
    }

    pub fn connect_policy_changed(
        &self,
        callback: impl Fn(&ListBoxPolicyChange) + 'static,
    ) -> HandlerId {
        self.0.policy.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.selected.disconnect(handler)
            || self.0.selection_changed.disconnect(handler)
            || self.0.activated.disconnect(handler)
            || self.0.policy.disconnect(handler)
            || self.0.actions.disconnect(handler)
            || self.0.select_all.disconnect(handler)
            || self.0.unselect_all.disconnect(handler)
    }
}

struct ListRowWidgetClass(Weak<RowInner>);

impl ListRowWidgetClass {
    fn row(&self) -> Option<ListBoxRow> {
        self.0.upgrade().map(ListBoxRow)
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(child) = self.row().and_then(|row| row.child()) else {
            return EMPTY_SIZE;
        };
        let state = child.widget_state();
        if !state.is_visible() || !state.is_child_visible() {
            return EMPTY_SIZE;
        }
        state.preferred_axis(axis, for_size).unwrap_or(INVALID_SIZE)
    }
}

// Drop highlight: a frame of LIST_BOX_DRAG_HIGHLIGHT_WIDTH in the selected foreground color.
fn draw_drag_highlight(
    row: &ListBoxRow,
    draw: &crate::widget::WidgetDraw,
) -> Result<(), WidgetError> {
    let invalid = |_| WidgetError::HierarchyUnavailable;
    let rect = row.widget().allocation();
    let width = u32::try_from(rect.width).map_err(invalid)?;
    let height = u32::try_from(rect.height).map_err(invalid)?;
    let thickness = LIST_BOX_DRAG_HIGHLIGHT_WIDTH.min(width).min(height);
    if thickness == 0 {
        return Ok(());
    }
    let color = row
        .widget()
        .get_style_context()
        .map_err(|_| WidgetError::HierarchyUnavailable)?
        .get_color(crate::widget_path::WidgetPathState::SELECTED)
        .map_err(|_| WidgetError::HierarchyUnavailable)?
        .convert(crate::color::RgbProfile::Srgb)
        .color
        .to_pixel();
    let (x, y) = (i64::from(rect.x), i64::from(rect.y));
    let middle = height.saturating_sub(thickness * 2);
    let mut rectangles = vec![(x, y, width, thickness)];
    if height > thickness {
        let bottom = thickness.min(height - thickness);
        rectangles.push((x, y + i64::from(height - thickness), width, bottom));
    }
    if middle > 0 {
        rectangles.push((x, y + i64::from(thickness), thickness, middle));
        if width > thickness {
            let right = thickness.min(width - thickness);
            rectangles.push((
                x + i64::from(width - thickness),
                y + i64::from(thickness),
                right,
                middle,
            ));
        }
    }
    for (x, y, width, height) in rectangles {
        let rect = crate::geometry::PixelRect::new(x, y, width, height)
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        draw.context.fill(rect, color)?;
    }
    Ok(())
}

impl WidgetClass for ListRowWidgetClass {
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    // GtkBin's draw propagates to the child clipped to its clip area, then the drop highlight.
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(row) = self.row() else {
            return Ok(false);
        };
        crate::container::draw_container_children(draw)?;
        if !row
            .widget()
            .get_state_flags()
            .contains(WidgetStateFlags::DROP_ACTIVE)
        {
            return Ok(false);
        }
        let _ = draw_drag_highlight(&row, draw);
        Ok(true)
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        self.row()
            .and_then(|row| row.child())
            .and_then(|child| child.widget_state().request_mode().ok())
            .unwrap_or_default()
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let Some(child) = self.row().and_then(|row| row.child()) else {
            return Ok(());
        };
        let state = child.widget_state();
        if state.is_visible() {
            state.size_allocate_with_baseline(
                allocation,
                crate::widget_layout::NO_WIDGET_BASELINE,
            )?;
        }
        Ok(())
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        match self.row() {
            Some(row) => row.focus(request.direction),
            None => request.widget.focus_class_default(request.direction),
        }
    }

    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        let focused = widget.grab_focus_default()?;
        if focused {
            if let Some(row) = self.row() {
                if let Some(list) = row.list_box() {
                    list.0.cursor.replace(Some(row.downgrade()));
                }
            }
        }
        Ok(focused)
    }
}

struct ListWidgetClass(Weak<ListInner>);

impl ListWidgetClass {
    fn list(&self) -> Option<ListBox> {
        self.0.upgrade().map(ListBox)
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(list) = self.list() else {
            return EMPTY_SIZE;
        };
        let vertical = axis == WidgetLayoutAxis::Vertical;
        let for_size = if vertical && for_size < 0 {
            let width = self.measure(WidgetLayoutAxis::Horizontal, -1);
            if width.minimum < 0 {
                return width;
            }
            width.natural
        } else {
            for_size
        };
        let children = list.0.body.snapshot().children;
        let placeholder = list.0.placeholder.borrow().as_ref().map(|entry| entry.id);
        let mut total = EMPTY_SIZE;
        for child in children.iter().filter(|child| {
            child.visible && (child.child_visible || (!vertical && Some(child.id) != placeholder))
        }) {
            let Ok(request) = child
                .widget
                .preferred_axis(axis, if vertical { for_size } else { -1 })
            else {
                return INVALID_SIZE;
            };
            if vertical {
                let Some(minimum) = total.minimum.checked_add(request.minimum) else {
                    return INVALID_SIZE;
                };
                total = WidgetAxisSize {
                    minimum,
                    natural: minimum,
                };
            } else {
                total.minimum = total.minimum.max(request.minimum);
                total.natural = total.natural.max(request.natural);
            }
        }
        total
    }
}

impl ListBox {
    async fn create_native_window(
        &self,
        parent: &GdkWindow,
    ) -> Result<GdkWindow, WidgetNativeError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        // Like gdk_window_new, any mask is accepted: the gesture's touch interests stay logical.
        let events = widget.get_events().union(LIST_BOX_NATIVE_EVENTS);
        if widget.get_visual().await? != parent.get_visual().await? {
            return Err(GdkWindowError::UnsupportedVisual.into());
        }
        let created = parent
            .native_display()
            .create_child_logical(parent, allocation, events, false)
            .await?;
        Ok(created.window)
    }

    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if self.0.native_window.borrow().is_some() || widget.get_realized() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = parent
            .native_display()
            .worker()
            .wait_native(self.create_native_window(&parent))
            .map_err(GdkWindowError::Worker)??;
        self.0
            .native_window
            .replace(Some(ListNativeWindow(window.clone())));
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.set_realized(true)?;
            widget.register_window(window.clone())?;
            widget.set_window(Some(window.clone()))?;
            Ok(())
        })();
        if result.is_err() {
            if widget.owns_registered_window(&window) {
                let _ = widget.unregister_window(&window);
            }
            self.0.native_window.take();
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    fn configure_native(&self) -> Result<(), WidgetNativeError> {
        let window = self
            .0
            .native_window
            .borrow()
            .as_ref()
            .map(|native| native.0.clone())
            .ok_or(WidgetNativeError::MissingWindow)?;
        let allocation = self.widget().allocation();
        let move_resize = async {
            window
                .move_resize(
                    f64::from(allocation.x),
                    f64::from(allocation.y),
                    f64::from(allocation.width),
                    f64::from(allocation.height),
                )
                .await?;
            Ok(())
        };
        window
            .native_display()
            .worker()
            .wait_native(move_resize)
            .map_err(GdkWindowError::Worker)?
    }

    // Shared default teardown unrealizes the owned child graph, then unregisters and destroys
    // this parent window and clears the Widget window.
    async fn unrealize_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let request = self.widget().unrealize_default().await?;
        self.0.native_window.take();
        Ok(request)
    }
}

impl WidgetClass for ListWidgetClass {
    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        match self.list() {
            Some(list) => list.focus(request.direction),
            None => request.widget.focus_class_default(request.direction),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.list()
            .ok_or(WidgetNativeError::StaleOperation)?
            .realize_native()
    }

    fn unrealize<'a>(
        &'a self,
        _widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            self.list()
                .ok_or(WidgetNativeError::StaleOperation)?
                .unrealize_native()
                .await
        })
    }

    // GtkContainer's draw: each drawable row in the window being painted, clipped to its clip.
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        if self.list().is_none() {
            return Ok(false);
        }
        crate::container::draw_container_children(draw)
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::HeightForWidth
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    // Placeholder, then each shown row's header and row stack vertically at minimum height;
    // hidden rows keep a zero-height hit band at the current offset.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let Some(list) = self.list() else {
            return Ok(());
        };
        if widget.get_realized() {
            list.configure_native()
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        let request = |state: &WidgetState| -> Result<i32, WidgetClassError> {
            let size = state.preferred_axis(WidgetLayoutAxis::Vertical, allocation.width)?;
            if size.minimum < 0 {
                return Err(WidgetClassError::InvalidRequest);
            }
            Ok(size.minimum)
        };
        let allocate = |state: &WidgetState, y: i32, height: i32| {
            state.size_allocate_with_baseline(
                GdkRectangle {
                    x: 0,
                    y,
                    width: allocation.width,
                    height,
                },
                crate::widget_layout::NO_WIDGET_BASELINE,
            )
        };
        let advance = |y: i32, height: i32| {
            y.checked_add(height)
                .ok_or(WidgetClassError::InvalidRequest)
        };
        let placeholder = list
            .0
            .placeholder
            .borrow()
            .as_ref()
            .map(|entry| entry.object.widget_state());
        let rows: Vec<_> = list
            .0
            .rows
            .borrow()
            .iter()
            .map(|entry| {
                let header = entry
                    .header
                    .as_ref()
                    .map(|header| header.object.widget_state());
                (entry.row.clone(), header)
            })
            .collect();
        let mut y = 0_i32;
        if let Some(state) = placeholder.filter(WidgetState::is_child_visible) {
            let minimum = request(&state)?;
            allocate(&state, y, allocation.height)?;
            y = advance(y, minimum)?;
        }
        for (row, header) in rows {
            if !shown(&row) {
                row.0.band.set(RowBand { y, height: 0 });
                continue;
            }
            if let Some(state) = header {
                let minimum = request(&state)?;
                allocate(&state, y, minimum)?;
                y = advance(y, minimum)?;
            }
            let state = row.widget();
            let minimum = request(&state)?;
            row.0.band.set(RowBand { y, height: minimum });
            allocate(&state, y, minimum)?;
            y = advance(y, minimum)?;
        }
        Ok(())
    }
}

struct ListDragLifecycle(WeakListBox);

impl EventControllerClass for ListDragLifecycle {
    fn handle_event(
        &self,
        _: &EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ControllerError> {
        if event.get_event_type() == crate::gdk_event::GdkEventType::DragLeave {
            if let Some(list) = self.0.upgrade() {
                let _ = list.drag_unhighlight_row();
            }
        }
        Ok(false)
    }

    fn reset(&self, _: &EventController) -> Result<(), ControllerError> {
        if let Some(list) = self.0.upgrade() {
            let _ = list.drag_unhighlight_row();
        }
        Ok(())
    }
}
