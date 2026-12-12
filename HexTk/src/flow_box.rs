//! Module: hex_toolkit.flow_box
//! Purpose: Own flow children, sorting/filtering and selection actions.
//! Created: 2026-10-25
//! Architecture: WidgetBox supplies exclusive ownership; cell allocation uses child requests
//! and GTK aligned-track distribution inside the own window. Callbacks run outside storage
//! borrows; key bindings, multipress, rubberband drag selection and motion prelight follow
//! GTK. Shared Container components own focus, traversal and revelation; CSS drawing of the
//! rubberband and gadgets is separate.
//! Provenance: GTK3.24.52 gtkflowbox.c, GTK contributors, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::container::{Container, ContainerClass, ContainerError};
use crate::event_controller::{EventControllerKey, EventControllerMotion, PropagationPhase};
use crate::gdk_keymap::{GdkKeymap, GdkModifierIntent};
use crate::geometry::GdkRectangle;
use crate::gesture::{EventSequenceState, Gesture, GestureDrag, GestureMultiPress, GesturePress};
use crate::list_model::{ListModel, ListRowHandle};
use crate::list_selection::ListSelectionMode;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    PropertyChange, WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetFocusDirection,
    WidgetNativeError, WidgetState, WidgetStateFlags,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::{WidgetAlignment, WidgetAxisSize, WidgetLayoutAxis, WidgetRequestMode};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::fmt;
use std::rc::{Rc, Weak};

pub const DEFAULT_FLOW_BOX_MAX_LINE_CHILDREN: u32 = 7;
/// Events gtk_flow_box_realize adds to the widget's own mask on its window.
const FLOW_BOX_NATIVE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::ENTER_NOTIFY
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::POINTER_MOTION)
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE);
pub const FLOW_BOX_DEFAULT_PAGE_INCREMENT: f64 = 100.0;
/// Pointer travel before a primary-button drag becomes a rubberband selection.
pub const FLOW_BOX_RUBBERBAND_START_DISTANCE: f64 = 32.0;

#[derive(Debug)]
pub enum FlowBoxError {
    Widget(WidgetError),
    Native(WidgetNativeError),
    Container(Box<ContainerError>),
    MissingKeymap,
    Keymap(Rc<crate::gdk_keymap::GdkKeymapError>),
    Ownership(WidgetBoxError),
    Allocation(WidgetClassError),
    ForeignChild,
    InvalidLayout,
    Accessibility(String),
    Controller(crate::event_controller::ControllerError),
}

impl fmt::Display for FlowBoxError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "flow box: {self:?}")
    }
}

impl std::error::Error for FlowBoxError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Keymap(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for FlowBoxError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetNativeError> for FlowBoxError {
    fn from(error: WidgetNativeError) -> Self {
        Self::Native(error)
    }
}

impl From<ContainerError> for FlowBoxError {
    fn from(error: ContainerError) -> Self {
        Self::Container(Box::new(error))
    }
}

impl From<crate::event_controller::ControllerError> for FlowBoxError {
    fn from(error: crate::event_controller::ControllerError) -> Self {
        Self::Controller(error)
    }
}

impl From<WidgetBoxError> for FlowBoxError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Ownership(error)
    }
}

fn accessible_error(error: impl fmt::Display) -> FlowBoxError {
    FlowBoxError::Accessibility(error.to_string())
}

// Class hooks have no error channel; widget errors pass through, others are unavailable.
fn widget_error(error: FlowBoxError) -> WidgetError {
    match error {
        FlowBoxError::Widget(error) => error,
        _ => WidgetError::HierarchyUnavailable,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowBoxMovementStep {
    LogicalPositions,
    VisualPositions,
    DisplayLines,
    Pages,
    BufferEnds,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowBoxAction {
    ActivateCursorChild,
    ToggleCursorChild,
    MoveCursor,
}

const FLOW_CURSOR_ACTION_COUNT: usize = FlowBoxAction::MoveCursor as usize + 1;

#[derive(Clone)]
pub struct FlowBoxActionRequest {
    pub flow: FlowBox,
    pub action: FlowBoxAction,
    pub step: FlowBoxMovementStep,
    pub count: i32,
    pub extend: bool,
    pub modify: bool,
}

struct ActiveAction {
    action: FlowBoxAction,
    stopped: Cell<bool>,
}

// Rubberband state from drag begin: the modifiers then, and once the drag passes the start
// distance, the first and last children it covered.
struct Rubberband {
    started: bool,
    first: Option<WeakFlowBoxChild>,
    last: Option<WeakFlowBoxChild>,
    modify: bool,
    extend: bool,
}

// Keeps an emission on the stop stack until it returns, including by unwinding.
struct ActiveActionGuard<'a> {
    stack: &'a RefCell<Vec<Rc<ActiveAction>>>,
    active: Rc<ActiveAction>,
}

impl Drop for ActiveActionGuard<'_> {
    fn drop(&mut self) {
        let mut stack = self.stack.borrow_mut();
        if let Some(index) = stack
            .iter()
            .rposition(|active| Rc::ptr_eq(active, &self.active))
        {
            stack.remove(index);
        }
    }
}

/// Selection-intent and default modifier masks from a widget's bound keymap and window;
/// without a keymap GTK's Shift and Control fallbacks apply.
#[derive(Clone, Copy)]
pub(crate) struct SelectionMasks {
    pub(crate) extend: u32,
    pub(crate) modify: u32,
    pub(crate) default: u32,
}

pub(crate) fn selection_masks(widget: &WidgetState) -> SelectionMasks {
    use crate::accelerator::{ACCEL_CONTROL, ACCEL_SHIFT, AcceleratorPolicy};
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

fn cursor_visible(child: &FlowBoxChild) -> bool {
    child.widget().is_visible() && child.widget().is_child_visible()
}

fn cursor_focusable(child: &FlowBoxChild) -> bool {
    cursor_visible(child) && child.widget().is_effectively_sensitive()
}

pub trait FlowBoxClass {
    fn activate_cursor_child(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        flow.default_activate_cursor_child()
    }

    fn toggle_cursor_child(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        flow.default_toggle_cursor_child()
    }

    fn move_cursor(&self, request: &FlowBoxActionRequest) -> Result<bool, FlowBoxError> {
        request.flow.default_move_cursor(request)
    }

    fn child_activated(&self, _flow: &FlowBox, _child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        Ok(())
    }

    fn selected_children_changed(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        flow.selected_children_changed_default()
    }

    fn select_all(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        flow.select_all()
    }

    fn unselect_all(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        flow.unselect_all()
    }

    fn focus(&self, flow: &FlowBox, direction: WidgetFocusDirection) -> Result<bool, FlowBoxError> {
        flow.focus_default(direction)
    }

    /// Lets a subclass replace the flow layout; returns true when it allocated the box itself.
    fn size_allocate(&self, _flow: &FlowBox, _allocation: GdkRectangle) -> bool {
        false
    }

    /// Lets a subclass replace the flow request along axis for the opposite extent for_size
    /// (-1 when unconstrained); None keeps the request of the flow layout.
    fn measure(
        &self,
        _flow: &FlowBox,
        _axis: WidgetLayoutAxis,
        _for_size: i32,
    ) -> Option<WidgetAxisSize> {
        None
    }

    /// Lets a subclass draw the box itself (its return value is the draw result); None draws
    /// the visible children.
    fn draw(&self, _flow: &FlowBox, _draw: &crate::widget::WidgetDraw) -> Option<bool> {
        None
    }
}

struct DefaultFlowBoxClass;

impl FlowBoxClass for DefaultFlowBoxClass {}

pub trait FlowBoxChildClass {
    fn activate(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        match child.flow_box() {
            Some(flow) => flow.select_and_activate(child),
            None => Ok(()),
        }
    }
}

struct DefaultFlowBoxChildClass;

impl FlowBoxChildClass for DefaultFlowBoxChildClass {}

struct FlowChildContainerClass(Weak<ChildInner>);

impl ContainerClass for FlowChildContainerClass {
    fn add(&self, _: &Container, object: &OwnedWidget) -> Result<(), ContainerError> {
        let child = self
            .0
            .upgrade()
            .map(FlowBoxChild)
            .ok_or(ContainerError::Obsolete)?;
        if child.child().is_some() {
            return Err(ContainerError::NotChild);
        }
        child
            .set_child(Some(object))
            .map_err(ContainerError::Ownership)
    }

    fn remove(&self, _: &Container, object: &OwnedWidget) -> Result<(), ContainerError> {
        let child = self
            .0
            .upgrade()
            .map(FlowBoxChild)
            .ok_or(ContainerError::Obsolete)?;
        if !child
            .child()
            .is_some_and(|actual| actual.shares_object_with(object))
        {
            return Err(ContainerError::NotChild);
        }
        child.set_child(None).map_err(ContainerError::Ownership)
    }
}

struct FlowContainerClass(Weak<FlowInner>);

impl ContainerClass for FlowContainerClass {
    fn add(&self, _: &Container, object: &OwnedWidget) -> Result<(), ContainerError> {
        let flow = self
            .0
            .upgrade()
            .map(FlowBox)
            .ok_or(ContainerError::Obsolete)?;
        flow.insert(object.clone(), -1)
            .map(drop)
            .map_err(|error| ContainerError::Layout(error.to_string()))
    }

    fn remove(&self, _: &Container, object: &OwnedWidget) -> Result<(), ContainerError> {
        let flow = self
            .0
            .upgrade()
            .map(FlowBox)
            .ok_or(ContainerError::Obsolete)?;
        let widget = object.widget_state();
        let child = flow
            .children()
            .into_iter()
            .find(|child| child.widget().shares_state_with(&widget))
            .ok_or(ContainerError::NotChild)?;
        flow.remove(&child)
            .map_err(|error| ContainerError::Layout(error.to_string()))
    }
}

struct ChildInner {
    body: WidgetBox,
    container: Container,
    parent: RefCell<Option<WeakFlowBox>>,
    selected: Cell<bool>,
    class: Rc<dyn FlowBoxChildClass>,
    activate: Signal<FlowBoxChild>,
}

#[derive(Clone)]
pub struct FlowBoxChild(Rc<ChildInner>);

#[derive(Clone)]
pub struct WeakFlowBoxChild(Weak<ChildInner>);

impl WeakFlowBoxChild {
    pub fn upgrade(&self) -> Option<FlowBoxChild> {
        self.0.upgrade().map(FlowBoxChild)
    }
}

impl Default for FlowBoxChild {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for FlowBoxChild {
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

impl FlowBoxChild {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultFlowBoxChildClass))
    }

    pub fn with_class(class: Rc<dyn FlowBoxChildClass>) -> Self {
        let child = Self(Rc::new_cyclic(|weak| {
            let body = WidgetBox::with_internal_widget(
                WidgetState::with_builtin_class(
                    Rc::new(FlowChildWidgetClass(weak.clone())),
                    "GtkFlowBoxChild",
                    "flowboxchild",
                ),
                BoxOrientation::Vertical,
                0,
            );
            // GtkFlowBox and its children handle border width automatically.
            let metadata = crate::container::ContainerClassMetadata::new(None, None, None);
            metadata
                .handle_border_width()
                .expect("fresh Flow container metadata");
            let container = Container::component_for_body_with_metadata(
                &body,
                Rc::new(FlowChildContainerClass(weak.clone())),
                weak.clone(),
                metadata,
            )
            .expect("fresh Flow child container component");
            ChildInner {
                body,
                container,
                parent: RefCell::new(None),
                selected: Cell::new(false),
                class,
                activate: Signal::new(),
            }
        }));
        let weak = child.downgrade();
        child
            .widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh FlowBoxChild body");
        child
            .widget()
            .set_can_focus(true)
            .expect("fresh flow child is live");
        child
            .widget()
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::TABLE_CELL);
        let weak = child.downgrade();
        let activation: Rc<crate::widget::WidgetActivationCallback> = Rc::new(move || {
            let Some(child) = weak.upgrade() else {
                return Ok(false);
            };
            child.activate().map_err(widget_error)?;
            Ok(true)
        });
        child
            .widget()
            .set_class_activation_callback(Some(activation))
            .expect("fresh flow child is live");
        // As GObject dispose: a destroyed child's activate loses every handler.
        let weak = child.downgrade();
        child
            .widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(child)) = (change, weak.upgrade()) {
                    child.0.activate.disconnect_all();
                }
            })
            .expect("fresh flow child is live");
        child
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn container(&self) -> Container {
        self.0.container.with_concrete_owner(self.0.clone())
    }

    pub fn downgrade(&self) -> WeakFlowBoxChild {
        WeakFlowBoxChild(Rc::downgrade(&self.0))
    }

    pub fn same_child(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.0.body.center_widget()
    }

    pub fn set_child(&self, child: Option<&OwnedWidget>) -> Result<(), WidgetBoxError> {
        self.0.body.set_center_widget(child).map(drop)
    }

    pub fn flow_box(&self) -> Option<FlowBox> {
        self.0
            .parent
            .borrow()
            .as_ref()
            .and_then(WeakFlowBox::upgrade)
    }

    fn focus_default(&self, direction: WidgetFocusDirection) -> Result<bool, FlowBoxError> {
        use WidgetFocusDirection as Direction;
        self.widget().ensure_live()?;
        let body = self.child();
        let flow = self.flow_box();
        let focus_body = || -> Result<bool, FlowBoxError> {
            Ok(match &body {
                Some(body) => body.widget_state().child_focus(direction)?,
                None => false,
            })
        };
        let set_focus = || -> Result<(), FlowBoxError> {
            if let Some(flow) = &flow {
                let (_, modify) = flow
                    .current_selection_modifiers()?
                    .unwrap_or((false, false));
                if modify {
                    flow.update_cursor(self)?;
                } else {
                    flow.update_selection(self, false, false)?;
                }
            }
            Ok(())
        };
        let backward = matches!(direction, Direction::Left | Direction::TabBackward);
        if !self.widget().can_focus() {
            if !focus_body()? {
                return Ok(false);
            }
            if let Some(flow) = &flow {
                flow.update_cursor(self)?;
            }
            return Ok(true);
        }
        if self.widget().has_focus() {
            let forward = matches!(direction, Direction::Right | Direction::TabForward);
            return if forward && body.is_some() {
                focus_body()
            } else {
                Ok(false)
            };
        }
        if self.0.container.focus_child().is_some() {
            if focus_body()? {
                return Ok(true);
            }
            if backward {
                set_focus()?;
                return Ok(true);
            }
            return Ok(false);
        }
        if backward && body.is_some() && focus_body()? {
            return Ok(true);
        }
        set_focus()?;
        Ok(true)
    }

    pub fn index(&self) -> i32 {
        self.flow_box()
            .and_then(|flow| {
                flow.children()
                    .iter()
                    .position(|child| self.same_child(child))
            })
            .and_then(|index| i32::try_from(index).ok())
            .unwrap_or(-1)
    }

    pub fn is_selected(&self) -> bool {
        self.0.selected.get()
    }

    pub fn changed(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        match self.flow_box() {
            Some(flow) => flow.child_changed(self),
            None => Ok(()),
        }
    }

    /// Runs the class handler, then the activate observers even when the class failed.
    pub fn activate(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let result = self.0.class.activate(self);
        self.widget().ensure_live()?;
        self.0.activate.emit(self);
        result
    }

    pub fn connect_activate(&self, callback: impl Fn(&FlowBoxChild) + 'static) -> HandlerId {
        self.0.activate.connect(callback)
    }

    pub fn disconnect_activate(&self, handler: HandlerId) -> bool {
        self.0.activate.disconnect(handler)
    }
}

pub type FlowBoxSortCallback = dyn Fn(&FlowBoxChild, &FlowBoxChild) -> Ordering;
pub type FlowBoxFilterCallback = dyn Fn(&FlowBoxChild) -> bool;
type ModelRefresh = dyn Fn(&FlowBox) -> Result<(), FlowBoxError>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowBoxProperty {
    SelectionMode,
    ActivateOnSingleClick,
    Homogeneous,
    ColumnSpacing,
    RowSpacing,
    MinChildrenPerLine,
    MaxChildrenPerLine,
    Orientation,
}

impl FlowBoxProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::SelectionMode => "selection-mode",
            Self::ActivateOnSingleClick => "activate-on-single-click",
            Self::Homogeneous => "homogeneous",
            Self::ColumnSpacing => "column-spacing",
            Self::RowSpacing => "row-spacing",
            Self::MinChildrenPerLine => "min-children-per-line",
            Self::MaxChildrenPerLine => "max-children-per-line",
            Self::Orientation => "orientation",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FlowBoxPropertyValue {
    SelectionMode(ListSelectionMode),
    Boolean(bool),
    Unsigned(u32),
    Orientation(BoxOrientation),
}

#[derive(Clone)]
pub struct FlowBoxPropertyChange {
    pub property: FlowBoxProperty,
    pub value: PropertyChange<FlowBoxPropertyValue>,
}

struct ChildEntry {
    child: FlowBoxChild,
    css: crate::widget::WidgetCssChildId,
    body_id: Option<WidgetBoxChildId>,
    handler: HandlerId,
}

impl Drop for ChildEntry {
    fn drop(&mut self) {
        self.child.widget().disconnect_changed(self.handler);
        self.child.0.parent.borrow_mut().take();
        self.child.0.selected.set(false);
    }
}

struct BoundFlowChild<T> {
    handle: ListRowHandle,
    value: Rc<T>,
    child: FlowBoxChild,
}

type FlowFactory<T> = dyn Fn(&Rc<T>) -> Result<OwnedWidget, FlowBoxError>;

struct TypedFlowBinding<T> {
    model: ListModel<T>,
    factory: Box<FlowFactory<T>>,
    rows: RefCell<Vec<BoundFlowChild<T>>>,
    handler: Cell<Option<HandlerId>>,
}

impl<T> Drop for TypedFlowBinding<T> {
    fn drop(&mut self) {
        if let Some(handler) = self.handler.take() {
            self.model.disconnect_changed(handler);
        }
    }
}

impl<T: 'static> TypedFlowBinding<T> {
    // Stable model handles retain unaffected child widgets, selection and callback captures.
    fn refresh(&self, flow: &FlowBox) -> Result<(), FlowBoxError> {
        let source = self.model.rows();
        let mut created = Vec::with_capacity(source.len());
        for item in &source {
            let reused = self
                .rows
                .borrow()
                .iter()
                .find(|entry| {
                    entry.handle == item.handle
                        && Rc::ptr_eq(&entry.value, &item.value)
                        && flow.contains(&entry.child)
                })
                .map(|entry| entry.child.clone());
            let child = match reused {
                Some(child) => Ok(child),
                None => {
                    let widget = (self.factory)(&item.value)?;
                    let state = widget.widget_state();
                    if state.has_container_parent() {
                        return Err(WidgetError::AlreadyParented.into());
                    }
                    state.set_visible(true)?;
                    Err(widget)
                }
            };
            created.push((item, child));
        }
        let retired: Vec<FlowBoxChild> = self
            .rows
            .borrow()
            .iter()
            .filter(|entry| {
                !created
                    .iter()
                    .any(|(_, child)| child.as_ref().is_ok_and(|c| c.same_child(&entry.child)))
            })
            .map(|entry| entry.child.clone())
            .collect();
        for child in retired {
            if flow.contains(&child) {
                flow.remove(&child)?;
            }
            child.widget().destroy();
            self.rows
                .borrow_mut()
                .retain(|entry| !entry.child.same_child(&child));
        }
        let mut order = Vec::with_capacity(created.len());
        for (index, (item, child)) in created.into_iter().enumerate() {
            let child = match child {
                Ok(child) => child,
                Err(widget) => {
                    let child = flow.insert(widget, i32::try_from(index).unwrap_or(-1))?;
                    self.rows.borrow_mut().push(BoundFlowChild {
                        handle: item.handle,
                        value: item.value.clone(),
                        child: child.clone(),
                    });
                    child
                }
            };
            order.push(child);
        }
        if flow.0.sort.borrow().is_none() {
            flow.0.children.borrow_mut().sort_by_key(|entry| {
                order
                    .iter()
                    .position(|child| child.same_child(&entry.child))
                    .unwrap_or(usize::MAX)
            });
        }
        flow.reorder()?;
        flow.widget().queue_resize()?;
        Ok(())
    }
}

// The class owns the native child window; dropping it queues the window's destruction.
struct FlowNativeWindow(crate::gdk_window::GdkWindow);

impl Drop for FlowNativeWindow {
    fn drop(&mut self) {
        let _ = self.0.destroy_queued();
    }
}

struct FlowInner {
    body: WidgetBox,
    css_children: crate::widget::WidgetCssChildrenOwner,
    native_window: RefCell<Option<FlowNativeWindow>>,
    container: Container,
    children: RefCell<Vec<ChildEntry>>,
    mode: Cell<ListSelectionMode>,
    single_click: Cell<bool>,
    homogeneous: Cell<bool>,
    column_spacing: Cell<u32>,
    row_spacing: Cell<u32>,
    minimum_line: Cell<u32>,
    maximum_line: Cell<u32>,
    orientation: Cell<BoxOrientation>,
    sort: RefCell<Option<Rc<FlowBoxSortCallback>>>,
    filter: RefCell<Option<Rc<FlowBoxFilterCallback>>>,
    /// Horizontal then vertical scroll adjustment with its value-changed handler.
    adjustments: RefCell<[Option<(Adjustment, HandlerId)>; 2]>,
    line_length: Cell<usize>,
    class: Rc<dyn FlowBoxClass>,
    activated: Signal<FlowBoxChild>,
    selection: Signal<FlowBox>,
    select_all: Signal<FlowBox>,
    unselect_all: Signal<FlowBox>,
    property: Signal<FlowBoxPropertyChange>,
    base_handler: Cell<Option<HandlerId>>,
    cursor: RefCell<Option<WeakFlowBoxChild>>,
    anchor: RefCell<Option<WeakFlowBoxChild>>,
    actions: [Signal<FlowBoxActionRequest, bool>; FLOW_CURSOR_ACTION_COUNT],
    actions_after: [Signal<FlowBoxActionRequest, bool>; FLOW_CURSOR_ACTION_COUNT],
    active_actions: RefCell<Vec<Rc<ActiveAction>>>,
    key_controller: RefCell<Option<EventControllerKey>>,
    press: RefCell<Option<GestureMultiPress>>,
    drag: RefCell<Option<GestureDrag>>,
    motion: RefCell<Option<EventControllerMotion>>,
    active_child: RefCell<Option<WeakFlowBoxChild>>,
    active_child_active: Cell<bool>,
    prelight: RefCell<Option<WeakFlowBoxChild>>,
    rubberband: RefCell<Option<Rubberband>>,
    source_error: RefCell<Option<FlowBoxError>>,
    keymap: RefCell<Option<GdkKeymap>>,
    model_binding: RefCell<Option<Rc<ModelRefresh>>>,
    model_refreshing: Cell<bool>,
    model_dirty: Cell<bool>,
}

impl Drop for FlowInner {
    fn drop(&mut self) {
        self.css_children.retire();
        if let Some(controller) = self.key_controller.get_mut().take() {
            let _ = controller.controller().detach();
        }
        let press = self.press.get_mut().take().map(|press| press.controller());
        let drag = self.drag.get_mut().take().map(|drag| drag.controller());
        let motion = self
            .motion
            .get_mut()
            .take()
            .map(|motion| motion.controller());
        for controller in [press, drag, motion].into_iter().flatten() {
            let _ = controller.detach();
        }
        for (adjustment, handler) in self.adjustments.get_mut().iter_mut().flat_map(Option::take) {
            adjustment.disconnect_value_changed(handler);
        }
        if let Some(handler) = self.base_handler.take() {
            self.body.widget().disconnect_changed(handler);
        }
        self.children.get_mut().clear();
    }
}

#[derive(Clone)]
pub struct FlowBox(Rc<FlowInner>);

#[derive(Clone)]
pub struct WeakFlowBox(Weak<FlowInner>);

impl WeakFlowBox {
    pub fn upgrade(&self) -> Option<FlowBox> {
        self.0.upgrade().map(FlowBox)
    }
}

impl Default for FlowBox {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for FlowBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_flow_box_add appends, wrapping a plain child in a new FlowBoxChild.
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.insert(child.clone(), -1)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_flow_box_remove takes a FlowBoxChild, the direct child.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        let target = child.widget_state();
        let entry = self
            .children()
            .into_iter()
            .find(|entry| entry.widget().shares_state_with(&target))
            .ok_or(crate::widget_object::WidgetChildRemovalError::NotChild)?;
        self.remove(&entry)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.body.forall_children()
    }
}

impl FlowBox {
    pub fn new() -> Self {
        Self::with_class(Rc::new(DefaultFlowBoxClass))
    }

    pub fn with_class(class: Rc<dyn FlowBoxClass>) -> Self {
        let flow = Self(Rc::new_cyclic(|weak| {
            let body = WidgetBox::with_internal_widget(
                WidgetState::with_builtin_class(
                    Rc::new(FlowWidgetClass(weak.clone())),
                    "GtkFlowBox",
                    "flowbox",
                ),
                BoxOrientation::Horizontal,
                0,
            );
            // GtkFlowBox and its children handle border width automatically.
            let metadata = crate::container::ContainerClassMetadata::new(None, None, None);
            metadata
                .handle_border_width()
                .expect("fresh Flow container metadata");
            let container = Container::component_for_body_with_metadata(
                &body,
                Rc::new(FlowContainerClass(weak.clone())),
                weak.clone(),
                metadata,
            )
            .expect("fresh Flow container component");
            let css_children = body
                .widget()
                .own_css_children()
                .expect("fresh FlowBox CSS authority");
            FlowInner {
                body,
                css_children,
                native_window: RefCell::new(None),
                container,
                children: RefCell::new(Vec::new()),
                mode: Cell::new(ListSelectionMode::Single),
                single_click: Cell::new(true),
                homogeneous: Cell::new(false),
                column_spacing: Cell::new(0),
                row_spacing: Cell::new(0),
                minimum_line: Cell::new(0),
                maximum_line: Cell::new(DEFAULT_FLOW_BOX_MAX_LINE_CHILDREN),
                orientation: Cell::new(BoxOrientation::Horizontal),
                sort: RefCell::new(None),
                filter: RefCell::new(None),
                adjustments: RefCell::new([None, None]),
                line_length: Cell::new(0),
                class,
                activated: Signal::new(),
                selection: Signal::new(),
                select_all: Signal::new(),
                unselect_all: Signal::new(),
                property: Signal::new(),
                base_handler: Cell::new(None),
                cursor: RefCell::new(None),
                anchor: RefCell::new(None),
                actions: std::array::from_fn(|_| Signal::new()),
                actions_after: std::array::from_fn(|_| Signal::new()),
                active_actions: RefCell::new(Vec::new()),
                key_controller: RefCell::new(None),
                press: RefCell::new(None),
                drag: RefCell::new(None),
                motion: RefCell::new(None),
                active_child: RefCell::new(None),
                active_child_active: Cell::new(false),
                prelight: RefCell::new(None),
                rubberband: RefCell::new(None),
                source_error: RefCell::new(None),
                keymap: RefCell::new(None),
                model_binding: RefCell::new(None),
                model_refreshing: Cell::new(false),
                model_dirty: Cell::new(false),
            }
        }));
        flow.widget()
            .style_class()
            .set_accessible_role(crate::accessibility::AccessibleRole::TABLE);
        let weak = flow.downgrade();
        flow.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .expect("fresh FlowBox body");
        let weak = flow.downgrade();
        let handler = flow
            .widget()
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    if let Some(flow) = weak.upgrade() {
                        flow.cleanup();
                    }
                }
            })
            .expect("fresh flow body is live");
        flow.0.base_handler.set(Some(handler));
        let keys = EventControllerKey::new(&flow.widget()).expect("fresh flow is live");
        // GtkFlowBox's cursor keys are class bindings, run after the bubble controllers.
        keys.controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = flow.downgrade();
        keys.connect_key_pressed(move |event| {
            weak.upgrade()
                .is_some_and(|flow| flow.route_cursor_key(event))
        });
        flow.0.key_controller.replace(Some(keys));
        flow.widget()
            .set_has_window(true)
            .expect("fresh FlowBox window policy");
        // GTK leaves the box itself unfocusable (its children take focus), so move-cursor and
        // focus fall back to the container behaviour until can-focus is set.
        flow.install_pointer_input();
        flow
    }

    // GTK's input controllers: a primary multipress in the bubble phase, a primary drag in
    // the capture phase for rubberband selection, and pointer motion for prelight.
    fn install_pointer_input(&self) {
        let widget = self.widget();
        let press = GestureMultiPress::new(&widget).expect("fresh flow press gesture");
        press.set_button(crate::gdk_event::GDK_BUTTON_PRIMARY);
        press.set_touch_only(false);
        press
            .controller()
            .set_propagation_phase(PropagationPhase::Bubble)
            .expect("fresh flow press phase");
        let weak = self.downgrade();
        press.connect_pressed(move |event| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.multipress_pressed(event);
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        press.connect_released(move |event| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.multipress_released(event);
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        press.connect_stopped(move |_| {
            if let Some(flow) = weak.upgrade() {
                flow.0.active_child.take();
                flow.0.active_child_active.set(false);
                let result = flow.widget().queue_draw().map_err(FlowBoxError::from);
                flow.keep_error(result);
            }
        });
        self.0.press.replace(Some(press));
        let drag = GestureDrag::new(&widget).expect("fresh flow drag gesture");
        drag.set_button(crate::gdk_event::GDK_BUTTON_PRIMARY);
        drag.set_touch_only(false);
        drag.controller()
            .set_propagation_phase(PropagationPhase::Capture)
            .expect("fresh flow drag phase");
        let weak = self.downgrade();
        drag.connect_drag_begin(move |_| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.rubberband_begin();
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        drag.connect_drag_update(move |offset| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.rubberband_update(*offset);
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        drag.connect_drag_end(move |_| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.rubberband_end();
                flow.keep_error(result);
            }
        });
        self.0.drag.replace(Some(drag));
        let motion = EventControllerMotion::new(&widget).expect("fresh flow motion");
        // Stands in for the enter, motion and leave vfuncs, which run before bubble controllers.
        motion
            .controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::BeforeChainUp);
        let weak = self.downgrade();
        motion.connect_enter(move |point| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.track_pointer(Some(*point));
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        motion.connect_motion(move |point| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.track_pointer(Some(*point));
                flow.keep_error(result);
            }
        });
        let weak = self.downgrade();
        motion.connect_leave(move |_| {
            if let Some(flow) = weak.upgrade() {
                let result = flow.track_pointer(None);
                flow.keep_error(result);
            }
        });
        self.0.motion.replace(Some(motion));
    }

    /// Detaches the pointer controllers for an owner that handles pointer input itself.
    pub(crate) fn detach_pointer_input(
        &self,
    ) -> Result<(), crate::event_controller::ControllerError> {
        let press = self.0.press.take().map(|press| press.controller());
        let drag = self.0.drag.take().map(|drag| drag.controller());
        let motion = self.0.motion.take().map(|motion| motion.controller());
        for controller in [press, drag, motion].into_iter().flatten() {
            controller.detach()?;
        }
        Ok(())
    }

    fn keep_error(&self, result: Result<(), FlowBoxError>) {
        if let Err(error) = result {
            self.0.source_error.replace(Some(error));
        }
    }

    /// The last failure raised inside a pointer or rubberband callback.
    pub fn take_source_error(&self) -> Option<FlowBoxError> {
        self.0.source_error.take()
    }

    fn child_at_point(&self, point: crate::gdk_event::GdkEventPoint) -> Option<FlowBoxChild> {
        self.child_at_pos(point.x as i32, point.y as i32)
    }

    // Extend and modify from an event state; touch input inverts modify, as GTK does for
    // pointer selection.
    fn pointer_modifiers(&self, event: Option<&crate::gdk_event::GdkEvent>) -> (bool, bool) {
        let masks = selection_masks(&self.widget());
        let state = event.and_then(|event| event.get_state()).unwrap_or(0);
        let touch = event
            .and_then(|event| event.get_source_device())
            .is_some_and(|device| {
                device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            });
        let modify = (state & masks.modify == masks.modify) != touch;
        (state & masks.extend == masks.extend, modify)
    }

    fn gesture_event(gesture: &Gesture) -> Option<crate::gdk_event::GdkEvent> {
        gesture.get_last_event(gesture.get_current_sequence())
    }

    // A press over a child arms it; later presses deny the rubberband drag, and a double
    // press activates when single-click activation is off.
    fn multipress_pressed(&self, press: &GesturePress) -> Result<(), FlowBoxError> {
        let Some(child) = self.child_at_point(press.position) else {
            return Ok(());
        };
        if press.count != 1 {
            let drag = self.0.drag.borrow().as_ref().map(GestureDrag::gesture);
            if let Some(drag) = drag {
                drag.set_state(EventSequenceState::Denied)?;
            }
        }
        self.0.active_child.replace(Some(child.downgrade()));
        self.0.active_child_active.set(true);
        self.widget().queue_draw()?;
        if press.count == 2 && !self.activate_on_single_click() {
            self.0.activated.emit(&child);
            self.0.class.child_activated(self, &child)?;
        }
        Ok(())
    }

    // Releasing over the armed child selects and activates it on a single click; otherwise
    // the event's modifiers drive the selection rule.
    fn multipress_released(&self, press: &GesturePress) -> Result<(), FlowBoxError> {
        let active = self
            .0
            .active_child
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade)
            .filter(|_| self.0.active_child_active.get());
        let Some(child) = active else {
            return Ok(());
        };
        if press.count == 1 && self.activate_on_single_click() {
            return self.select_and_activate(&child);
        }
        let gesture = self
            .0
            .press
            .borrow()
            .as_ref()
            .map(GestureMultiPress::gesture);
        let event = gesture.as_ref().and_then(Self::gesture_event);
        let (extend, modify) = self.pointer_modifiers(event.as_ref());
        self.update_selection(&child, modify, extend)
    }

    // Prelight follows the sensitive child under the pointer; the armed child stays active
    // only while the pointer is over it. Leaving clears both.
    fn track_pointer(
        &self,
        point: Option<crate::gdk_event::GdkEventPoint>,
    ) -> Result<(), FlowBoxError> {
        let child = point.and_then(|point| self.child_at_point(point));
        let current = self
            .0
            .prelight
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade);
        let same = |a: Option<&FlowBoxChild>, b: Option<&FlowBoxChild>| match (a, b) {
            (Some(a), Some(b)) => a.same_child(b),
            (None, None) => true,
            _ => false,
        };
        if !same(current.as_ref(), child.as_ref()) {
            if let Some(current) = &current {
                current
                    .widget()
                    .unset_state_flags(WidgetStateFlags::PRELIGHT)?;
            }
            let lit = child.clone().filter(|child| child.widget().is_sensitive());
            if let Some(lit) = &lit {
                lit.widget()
                    .set_state_flags(WidgetStateFlags::PRELIGHT, false)?;
            }
            self.0.prelight.replace(lit.map(|lit| lit.downgrade()));
            self.widget().queue_draw()?;
        }
        let active = self
            .0
            .active_child
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade);
        if let Some(active) = active {
            let over = same(Some(&active), child.as_ref());
            if self.0.active_child_active.replace(over) != over {
                self.widget().queue_draw()?;
            }
        }
        Ok(())
    }

    // Rubberband selection starts only in Multiple mode and keeps the modifiers of the
    // event that began the drag.
    fn rubberband_begin(&self) -> Result<(), FlowBoxError> {
        let gesture = self.0.drag.borrow().as_ref().map(GestureDrag::gesture);
        let Some(gesture) = gesture else {
            return Ok(());
        };
        if self.selection_mode() != ListSelectionMode::Multiple {
            gesture.set_state(EventSequenceState::Denied)?;
            return Ok(());
        }
        let event = Self::gesture_event(&gesture);
        let (extend, modify) = self.pointer_modifiers(event.as_ref());
        self.0.rubberband.replace(Some(Rubberband {
            started: false,
            first: None,
            last: None,
            modify,
            extend,
        }));
        Ok(())
    }

    // Past the start distance the drag claims its sequence and records the first and last
    // children it covered; the cursor follows the first one so Escape can cancel.
    fn rubberband_update(
        &self,
        offset: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), FlowBoxError> {
        let gesture = self.0.drag.borrow().as_ref().map(GestureDrag::gesture);
        let Some(gesture) = gesture else {
            return Ok(());
        };
        let Some(start) = gesture.get_start_point() else {
            return Ok(());
        };
        let distance = FLOW_BOX_RUBBERBAND_START_DISTANCE;
        let starting = self
            .0
            .rubberband
            .borrow()
            .as_ref()
            .is_some_and(|band| !band.started)
            && offset.x * offset.x + offset.y * offset.y > distance * distance;
        let mut cursor = None;
        if starting {
            let first = self.child_at_point(start);
            if let Some(band) = self.0.rubberband.borrow_mut().as_mut() {
                band.started = true;
                band.first = first.as_ref().map(FlowBoxChild::downgrade);
            }
            cursor = first;
            gesture.set_state(EventSequenceState::Claimed)?;
        }
        let point = crate::gdk_event::GdkEventPoint {
            x: start.x + offset.x,
            y: start.y + offset.y,
        };
        let child = self.child_at_point(point);
        let mut redraw = false;
        if let Some(band) = self
            .0
            .rubberband
            .borrow_mut()
            .as_mut()
            .filter(|band| band.started)
        {
            if band
                .first
                .as_ref()
                .and_then(WeakFlowBoxChild::upgrade)
                .is_none()
            {
                band.first = child.as_ref().map(FlowBoxChild::downgrade);
                cursor = cursor.or_else(|| child.clone());
            }
            if let Some(child) = &child {
                band.last = Some(child.downgrade());
            }
            redraw = true;
        }
        if let Some(cursor) = cursor {
            self.update_cursor(&cursor)?;
        }
        if redraw {
            self.widget().queue_draw()?;
        }
        Ok(())
    }

    // A started rubberband replaces the selection (adds with extend, toggles with modify)
    // between its first and last children and emits one selection change.
    fn rubberband_end(&self) -> Result<(), FlowBoxError> {
        let band = self.0.rubberband.take();
        let Some(band) = band.filter(|band| band.started) else {
            return Ok(());
        };
        let gesture = self.0.drag.borrow().as_ref().map(GestureDrag::gesture);
        let denied = gesture.is_some_and(|gesture| {
            gesture.get_sequence_state(gesture.get_current_sequence()) == EventSequenceState::Denied
        });
        if !denied {
            if !band.extend && !band.modify {
                self.unselect_all_internal()?;
            }
            let first = band.first.as_ref().and_then(WeakFlowBoxChild::upgrade);
            let last = band.last.as_ref().and_then(WeakFlowBoxChild::upgrade);
            if let (Some(first), Some(last)) = (first, last) {
                self.select_all_between(&first, &last, band.modify)?;
            }
            self.emit_selection_signal()?;
        }
        self.widget().queue_draw()?;
        Ok(())
    }

    /// Cancels a running rubberband selection; true when one was running.
    pub fn stop_rubberband(&self) -> Result<bool, FlowBoxError> {
        let running = self.0.rubberband.take().is_some_and(|band| band.started);
        if running {
            self.widget().queue_draw()?;
        }
        Ok(running)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    pub fn container(&self) -> Container {
        self.0.container.with_concrete_owner(self.0.clone())
    }

    pub fn downgrade(&self) -> WeakFlowBox {
        WeakFlowBox(Rc::downgrade(&self.0))
    }

    /// Replace all children with factory-built rows of the model; model changes rebuild
    /// only rows whose stable handle or value changed.
    pub fn bind_model<T: 'static>(
        &self,
        model: &ListModel<T>,
        factory: impl Fn(&Rc<T>) -> Result<OwnedWidget, FlowBoxError> + 'static,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let binding = Rc::new(TypedFlowBinding {
            model: model.clone(),
            factory: Box::new(factory),
            rows: RefCell::new(Vec::new()),
            handler: Cell::new(None),
        });
        let weak = self.downgrade();
        binding.handler.set(Some(model.connect_changed(move |_| {
            if let Some(flow) = weak.upgrade() {
                let _ = flow.refresh_bound_model();
            }
        })));
        let refresh: Rc<ModelRefresh> = Rc::new(move |flow| binding.refresh(flow));
        drop(self.0.model_binding.replace(Some(refresh)));
        self.remove_all_destroyed()?;
        self.refresh_bound_model()
    }

    pub fn unbind_model(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        drop(self.0.model_binding.replace(None));
        self.remove_all_destroyed()
    }

    fn remove_all_destroyed(&self) -> Result<(), FlowBoxError> {
        for row in self.children() {
            self.remove(&row)?;
            row.widget().destroy();
        }
        Ok(())
    }

    // Model changes during a refresh mark it dirty; the outer refresh then repeats.
    fn refresh_bound_model(&self) -> Result<(), FlowBoxError> {
        self.0.model_dirty.set(true);
        if self.0.model_refreshing.replace(true) {
            return Ok(());
        }
        let mut result = Ok(());
        while result.is_ok() && self.0.model_dirty.replace(false) {
            let Some(refresh) = self.0.model_binding.borrow().clone() else {
                break;
            };
            result = refresh(self);
        }
        self.0.model_refreshing.set(false);
        result
    }

    pub fn set_cursor_keymap(&self, keymap: Option<&GdkKeymap>) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let equal = match (self.0.keymap.borrow().as_ref(), keymap) {
            (None, None) => true,
            (Some(previous), Some(next)) => previous.same_keymap(next),
            _ => false,
        };
        if equal {
            return Ok(());
        }
        if let Some(keymap) = keymap {
            for intent in [
                GdkModifierIntent::ExtendSelection,
                GdkModifierIntent::ModifySelection,
            ] {
                self.widget().get_modifier_mask(keymap, intent)?;
            }
        }
        drop(self.0.keymap.replace(keymap.cloned()));
        Ok(())
    }

    /// The explicit keymap override, else the bound screen's prepared keymap.
    fn cursor_keymap(&self) -> Result<GdkKeymap, FlowBoxError> {
        if let Some(keymap) = self.0.keymap.borrow().clone() {
            return Ok(keymap);
        }
        let screen = self
            .widget()
            .bound_native_screen()?
            .ok_or(FlowBoxError::MissingKeymap)?;
        screen
            .get_prepared_keymap()
            .map_err(FlowBoxError::Keymap)?
            .ok_or(FlowBoxError::MissingKeymap)
    }

    fn modifier_mask(
        &self,
        keymap: &GdkKeymap,
        intent: GdkModifierIntent,
    ) -> Result<u32, FlowBoxError> {
        Ok(self.widget().get_modifier_mask(keymap, intent)?)
    }

    /// Extend/modify state of the current event; None outside event dispatch.
    fn current_selection_modifiers(&self) -> Result<Option<(bool, bool)>, FlowBoxError> {
        let Some(runtime) = self.widget().current_event_runtime()? else {
            return Ok(None);
        };
        let Some(state) = runtime
            .get_current_event()
            .and_then(|event| event.get_state())
        else {
            return Ok(Some((false, false)));
        };
        let keymap = self.cursor_keymap()?;
        let extend = self.modifier_mask(&keymap, GdkModifierIntent::ExtendSelection)?;
        let modify = self.modifier_mask(&keymap, GdkModifierIntent::ModifySelection)?;
        Ok(Some((state & extend == extend, state & modify == modify)))
    }

    /// Detaches the built-in cursor key bindings for an owner that installs its own set.
    pub(crate) fn detach_cursor_keys(
        &self,
    ) -> Result<(), crate::event_controller::ControllerError> {
        if let Some(keys) = self.0.key_controller.take() {
            keys.controller().detach()?;
        }
        Ok(())
    }

    fn route_cursor_key(&self, event: &crate::event_controller::ControllerKeyEvent) -> bool {
        let rubberband = self
            .0
            .rubberband
            .borrow()
            .as_ref()
            .is_some_and(|band| band.started);
        if rubberband && event.keyval == crate::keysym::keyval_from_name("Escape") {
            let result = self.stop_rubberband().map(drop);
            self.keep_error(result);
            return true;
        }
        self.cursor_key_action(event).unwrap_or(false)
    }

    fn cursor_key_action(
        &self,
        event: &crate::event_controller::ControllerKeyEvent,
    ) -> Result<bool, FlowBoxError> {
        use crate::accelerator::{ACCEL_CONTROL, ACCEL_SHIFT};
        let keymap = self.cursor_keymap()?;
        let extend = self.modifier_mask(&keymap, GdkModifierIntent::ExtendSelection)?;
        let modify = self.modifier_mask(&keymap, GdkModifierIntent::ModifySelection)?;
        let default_mask = match self.widget().containing_window()? {
            Some(window) => window.accelerator_policy().get_default_mod_mask(),
            None => self.modifier_mask(&keymap, GdkModifierIntent::DefaultModMask)?,
        };
        let state = event.state & default_mask;
        let named = |names: &[&str]| {
            names
                .iter()
                .any(|name| crate::keysym::keyval_from_name(name) == event.keyval)
        };
        if crate::keysym::lower_keyval(event.keyval) == crate::keysym::keyval_from_name("a") {
            if state == ACCEL_CONTROL {
                self.emit_select_all()?;
                return Ok(true);
            }
            if state == ACCEL_CONTROL | ACCEL_SHIFT {
                self.emit_unselect_all()?;
                return Ok(true);
            }
        }
        let direction = |backward: &[&str]| if named(backward) { -1 } else { 1 };
        let (action, step, count) = if named(&["Return", "KP_Enter"]) && state == 0 {
            (
                FlowBoxAction::ActivateCursorChild,
                FlowBoxMovementStep::LogicalPositions,
                0,
            )
        } else if named(&["space", "KP_Space"]) && state == ACCEL_CONTROL {
            (
                FlowBoxAction::ToggleCursorChild,
                FlowBoxMovementStep::LogicalPositions,
                0,
            )
        } else if ![0, extend, modify, extend | modify].contains(&state) {
            return Ok(false);
        } else if named(&["Home", "KP_Home", "End", "KP_End"]) {
            let count = direction(&["Home", "KP_Home"]);
            (
                FlowBoxAction::MoveCursor,
                FlowBoxMovementStep::BufferEnds,
                count,
            )
        } else if named(&["Page_Up", "KP_Page_Up", "Page_Down", "KP_Page_Down"]) {
            let count = direction(&["Page_Up", "KP_Page_Up"]);
            (FlowBoxAction::MoveCursor, FlowBoxMovementStep::Pages, count)
        } else if named(&["Left", "KP_Left", "Right", "KP_Right"]) {
            let count = direction(&["Left", "KP_Left"]);
            (
                FlowBoxAction::MoveCursor,
                FlowBoxMovementStep::VisualPositions,
                count,
            )
        } else if named(&["Up", "KP_Up", "Down", "KP_Down"]) {
            let count = direction(&["Up", "KP_Up"]);
            (
                FlowBoxAction::MoveCursor,
                FlowBoxMovementStep::DisplayLines,
                count,
            )
        } else {
            return Ok(false);
        };
        let extend = event.state & extend == extend;
        let modify = event.state & modify == modify;
        let handled = self.emit_cursor_action(action, step, count, extend, modify)?;
        Ok(action != FlowBoxAction::MoveCursor || handled)
    }

    pub fn cursor_child(&self) -> Option<FlowBoxChild> {
        self.0
            .cursor
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade)
            .filter(|child| self.contains(child) && cursor_visible(child))
    }

    /// Emits ordinary handlers, the class handler, then after handlers; stop_cursor_action
    /// ends the innermost matching emission. Returns the move-cursor result (last one wins).
    pub fn emit_cursor_action(
        &self,
        action: FlowBoxAction,
        step: FlowBoxMovementStep,
        count: i32,
        extend: bool,
        modify: bool,
    ) -> Result<bool, FlowBoxError> {
        self.widget().ensure_live()?;
        let active = Rc::new(ActiveAction {
            action,
            stopped: Cell::new(false),
        });
        self.0.active_actions.borrow_mut().push(active.clone());
        let _guard = ActiveActionGuard {
            stack: &self.0.active_actions,
            active: active.clone(),
        };
        let request = FlowBoxActionRequest {
            flow: self.clone(),
            action,
            step,
            count,
            extend,
            modify,
        };
        let ordinary = &self.0.actions[action as usize];
        let after = &self.0.actions_after[action as usize];
        let (ordinary_ids, after_ids) = (ordinary.snapshot_ids(), after.snapshot_ids());
        let mut handled = false;
        let stopped = || active.stopped.get();
        ordinary.emit_in(
            &request,
            &ordinary_ids,
            |_, result| {
                handled = result;
                false
            },
            stopped,
        );
        if !stopped() {
            handled = false;
            match action {
                FlowBoxAction::ActivateCursorChild => self.0.class.activate_cursor_child(self)?,
                FlowBoxAction::ToggleCursorChild => self.0.class.toggle_cursor_child(self)?,
                FlowBoxAction::MoveCursor => handled = self.0.class.move_cursor(&request)?,
            }
        }
        if !stopped() {
            after.emit_in(
                &request,
                &after_ids,
                |_, result| {
                    handled = result;
                    false
                },
                stopped,
            );
        }
        Ok(action == FlowBoxAction::MoveCursor && handled)
    }

    pub fn connect_cursor_action(
        &self,
        action: FlowBoxAction,
        callback: impl Fn(&FlowBoxActionRequest) + 'static,
    ) -> HandlerId {
        self.connect_cursor_result(action, false, move |request| {
            callback(request);
            false
        })
    }

    // Boolean observers use GObject's last-result rule, not a handled
    // accumulator. Explicit stop targets the innermost matching emission.
    pub fn connect_cursor_result(
        &self,
        action: FlowBoxAction,
        after: bool,
        callback: impl Fn(&FlowBoxActionRequest) -> bool + 'static,
    ) -> HandlerId {
        let signals = if after {
            &self.0.actions_after
        } else {
            &self.0.actions
        };
        signals[action as usize].connect(callback)
    }

    pub fn stop_cursor_action(&self, action: FlowBoxAction) -> bool {
        let active = self
            .0
            .active_actions
            .borrow()
            .iter()
            .rev()
            .find(|a| a.action == action)
            .cloned();
        active.inspect(|active| active.stopped.set(true)).is_some()
    }

    pub fn set_cursor_action_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0
            .actions
            .iter()
            .chain(self.0.actions_after.iter())
            .any(|signal| signal.set_blocked(handler, blocked))
    }

    pub fn default_activate_cursor_child(&self) -> Result<(), FlowBoxError> {
        match self.cursor_child() {
            Some(child) => self.select_and_activate(&child),
            None => Ok(()),
        }
    }

    pub fn default_toggle_cursor_child(&self) -> Result<(), FlowBoxError> {
        let Some(child) = self.cursor_child() else {
            return Ok(());
        };
        let mode = self.selection_mode();
        if child.is_selected()
            && matches!(
                mode,
                ListSelectionMode::Single | ListSelectionMode::Multiple
            )
        {
            self.unselect_child(&child)
        } else {
            self.select_and_activate(&child)
        }
    }

    /// GTK's move-cursor: returns whether the cursor moved or keynav failure was handled.
    pub fn default_move_cursor(
        &self,
        request: &FlowBoxActionRequest,
    ) -> Result<bool, FlowBoxError> {
        if !self.widget().can_focus() {
            return Ok(false);
        }
        let children = self.children();
        let current = self
            .0
            .cursor
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade)
            .and_then(|cursor| children.iter().position(|child| child.same_child(&cursor)));
        let vertical = self.orientation() == BoxOrientation::Vertical;
        let step = match (vertical, request.step) {
            (true, FlowBoxMovementStep::VisualPositions) => FlowBoxMovementStep::DisplayLines,
            (true, FlowBoxMovementStep::DisplayLines) => FlowBoxMovementStep::VisualPositions,
            _ => request.step,
        };
        let mut count = i64::from(request.count);
        let target = match step {
            FlowBoxMovementStep::VisualPositions | FlowBoxMovementStep::DisplayLines => {
                let line = step == FlowBoxMovementStep::DisplayLines;
                let rtl = self.widget().direction()
                    == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
                if current.is_some() && !line && rtl {
                    count = -count;
                }
                let mut index = current;
                while count != 0 {
                    let Some(from) = index else { break };
                    index = self.cursor_neighbor(&children, from, count > 0, line)?;
                    count += if count < 0 { 1 } else { -1 };
                }
                index
            }
            FlowBoxMovementStep::BufferEnds if count < 0 => {
                children.iter().position(cursor_focusable)
            }
            FlowBoxMovementStep::BufferEnds => children.iter().rposition(cursor_focusable),
            FlowBoxMovementStep::Pages => self.page_target(&children, current, count, vertical)?,
            FlowBoxMovementStep::LogicalPositions => return Err(FlowBoxError::InvalidLayout),
        };
        let Some(target) = target.filter(|target| Some(*target) != current) else {
            let direction = if count < 0 {
                WidgetFocusDirection::Up
            } else {
                WidgetFocusDirection::Down
            };
            return Ok(self.widget().keynav_failed(direction)?);
        };
        let child = &children[target];
        if !child.widget().can_focus() {
            if let Some(body) = child.child() {
                let direction = if count < 0 {
                    WidgetFocusDirection::TabBackward
                } else {
                    WidgetFocusDirection::TabForward
                };
                body.widget_state().child_focus(direction)?;
            }
        }
        let (extend, modify) = self
            .current_selection_modifiers()?
            .unwrap_or((request.extend, request.modify));
        self.update_cursor(child)?;
        if !modify {
            self.update_selection(child, false, extend)?;
        }
        Ok(true)
    }

    // Walks whole lines from the cursor until the next line start leaves one page increment.
    fn page_target(
        &self,
        children: &[FlowBoxChild],
        current: Option<usize>,
        count: i64,
        vertical: bool,
    ) -> Result<Option<usize>, FlowBoxError> {
        let adjustment = if vertical {
            self.hadjustment()
        } else {
            self.vadjustment()
        };
        let increment = adjustment
            .map_or(FLOW_BOX_DEFAULT_PAGE_INCREMENT, |axis| {
                axis.snapshot().page_increment
            })
            .trunc();
        if increment < f64::from(i32::MIN) || increment > f64::from(i32::MAX) {
            return Err(FlowBoxError::InvalidLayout);
        }
        let page = increment as i64;
        let Some(origin) = current else {
            return Ok(None);
        };
        let position = |index: usize| {
            let rectangle = children[index].widget().allocation();
            i64::from(if vertical { rectangle.x } else { rectangle.y })
        };
        let start = position(origin);
        let line = self.0.line_length.get();
        if line == 0 {
            return Err(FlowBoxError::InvalidLayout);
        }
        let (mut chosen, mut cursor) = (origin, origin);
        let mut traversed = 0usize;
        while let Some(next) = self.cursor_neighbor(children, cursor, count >= 0, false)? {
            if traversed % line == 0 {
                let position = position(next);
                if (count < 0 && position < start - page) || (count >= 0 && position > start + page)
                {
                    break;
                }
            }
            chosen = next;
            cursor = next;
            traversed += 1;
        }
        Ok(Some(chosen))
    }

    fn cursor_neighbor(
        &self,
        children: &[FlowBoxChild],
        index: usize,
        forward: bool,
        line: bool,
    ) -> Result<Option<usize>, FlowBoxError> {
        let stride = if line { self.0.line_length.get() } else { 1 };
        if stride == 0 {
            return Err(FlowBoxError::InvalidLayout);
        }
        let mut cursor = index;
        loop {
            let mut visible = 0;
            while visible < stride {
                let next = if forward {
                    cursor.checked_add(1)
                } else {
                    cursor.checked_sub(1)
                };
                let Some(next) = next.filter(|next| *next < children.len()) else {
                    return Ok(None);
                };
                cursor = next;
                if cursor_visible(&children[cursor]) {
                    visible += 1;
                }
            }
            let sensitive = if line {
                children[cursor].widget().is_sensitive()
            } else {
                children[cursor].widget().is_effectively_sensitive()
            };
            if sensitive {
                return Ok(Some(cursor));
            }
        }
    }

    fn update_cursor(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        self.0.cursor.replace(Some(child.downgrade()));
        child.widget().grab_focus()?;
        child.widget().queue_draw()?;
        let accessible = self.widget().get_accessible().map_err(accessible_error)?;
        let descendant = child.widget().get_accessible().map_err(accessible_error)?;
        accessible.notify_active_descendant(Some(&descendant));
        Ok(())
    }

    fn set_selected(&self, child: &FlowBoxChild, value: bool) -> Result<(), FlowBoxError> {
        if child.0.selected.replace(value) == value {
            return Ok(());
        }
        if value {
            child
                .widget()
                .set_state_flags(WidgetStateFlags::SELECTED, false)?;
        } else {
            child
                .widget()
                .unset_state_flags(WidgetStateFlags::SELECTED)?;
        }
        Ok(())
    }

    /// GTK's update_selection: the cursor moves first, then the mode rule runs. Single
    /// toggles with modify; Multiple extends from the selected child or toggles with modify.
    fn update_selection(
        &self,
        child: &FlowBoxChild,
        modify: bool,
        extend: bool,
    ) -> Result<(), FlowBoxError> {
        self.update_cursor(child)?;
        let mode = self.selection_mode();
        let anchor = self
            .0
            .anchor
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade);
        match mode {
            ListSelectionMode::None => return Ok(()),
            ListSelectionMode::Browse => {
                self.unselect_all_internal()?;
                self.set_selected(child, true)?;
                self.0.anchor.replace(Some(child.downgrade()));
            }
            ListSelectionMode::Single => {
                let was_selected = child.is_selected();
                self.unselect_all_internal()?;
                let selected = !modify || !was_selected;
                self.set_selected(child, selected)?;
                self.0.anchor.replace(selected.then(|| child.downgrade()));
            }
            ListSelectionMode::Multiple if extend => {
                self.unselect_all_internal()?;
                match anchor {
                    Some(anchor) => self.select_all_between(&anchor, child, false)?,
                    None => {
                        self.set_selected(child, true)?;
                        self.0.anchor.replace(Some(child.downgrade()));
                    }
                }
            }
            ListSelectionMode::Multiple if modify => {
                self.set_selected(child, !child.is_selected())?;
            }
            ListSelectionMode::Multiple => {
                self.unselect_all_internal()?;
                self.set_selected(child, true)?;
                self.0.anchor.replace(Some(child.downgrade()));
            }
        }
        self.emit_selection_signal()
    }

    fn unselect_all_internal(&self) -> Result<(), FlowBoxError> {
        for child in self.children() {
            self.set_selected(&child, false)?;
        }
        Ok(())
    }

    // Selects, or with modify toggles, every visible child in sequence order between two
    // children inclusive.
    fn select_all_between(
        &self,
        first: &FlowBoxChild,
        last: &FlowBoxChild,
        modify: bool,
    ) -> Result<(), FlowBoxError> {
        let children = self.children();
        let position = |target: &FlowBoxChild| {
            children
                .iter()
                .position(|candidate| candidate.same_child(target))
        };
        let (Some(first), Some(last)) = (position(first), position(last)) else {
            return Err(FlowBoxError::ForeignChild);
        };
        for candidate in &children[first.min(last)..=first.max(last)] {
            if cursor_visible(candidate) {
                self.set_selected(candidate, !modify || !candidate.is_selected())?;
            }
        }
        Ok(())
    }

    fn focus_default(&self, direction: WidgetFocusDirection) -> Result<bool, FlowBoxError> {
        use WidgetFocusDirection as Direction;
        self.widget().ensure_live()?;
        if !self.widget().can_focus() {
            return Ok(self.0.container.focus(direction)?);
        }
        let children = self.children();
        let target = if let Some(focused) = self.0.container.focus_child() {
            let widget = focused.widget_state();
            let index = children
                .iter()
                .position(|child| child.widget().shares_state_with(&widget))
                .ok_or(FlowBoxError::ForeignChild)?;
            if widget.child_focus(direction)? {
                return Ok(true);
            }
            let (forward, line) = match direction {
                Direction::Left | Direction::TabBackward => (false, false),
                Direction::Right | Direction::TabForward => (true, false),
                Direction::Up => (false, true),
                Direction::Down => (true, true),
            };
            self.cursor_neighbor(&children, index, forward, line)?
        } else if let Some(anchor) = self
            .0
            .anchor
            .borrow()
            .as_ref()
            .and_then(WeakFlowBoxChild::upgrade)
        {
            Some(
                children
                    .iter()
                    .position(|child| child.same_child(&anchor))
                    .ok_or(FlowBoxError::ForeignChild)?,
            )
        } else if matches!(direction, Direction::Up | Direction::TabBackward) {
            children.iter().rposition(cursor_focusable)
        } else {
            children.iter().position(cursor_focusable)
        };
        let Some(target) = target else {
            if matches!(
                direction,
                Direction::Up | Direction::Down | Direction::Left | Direction::Right
            ) {
                return Ok(self.widget().keynav_failed(direction)?);
            }
            return Ok(false);
        };
        children[target].widget().child_focus(direction)?;
        Ok(true)
    }

    fn contains(&self, child: &FlowBoxChild) -> bool {
        self.0
            .children
            .borrow()
            .iter()
            .any(|entry| entry.child.same_child(child))
    }

    pub fn children(&self) -> Vec<FlowBoxChild> {
        self.0
            .children
            .borrow()
            .iter()
            .map(|entry| entry.child.clone())
            .collect()
    }

    pub fn child_at_index(&self, index: i32) -> Option<FlowBoxChild> {
        let index = usize::try_from(index).ok()?;
        self.0
            .children
            .borrow()
            .get(index)
            .map(|entry| entry.child.clone())
    }

    pub fn child_at_pos(&self, x: i32, y: i32) -> Option<FlowBoxChild> {
        self.children().into_iter().find(|child| {
            let rect = child.widget().allocation();
            cursor_visible(child)
                && i64::from(x) >= i64::from(rect.x)
                && i64::from(x) < i64::from(rect.x) + i64::from(rect.width)
                && i64::from(y) >= i64::from(rect.y)
                && i64::from(y) < i64::from(rect.y) + i64::from(rect.height)
        })
    }

    /// Insert a FlowBoxChild body directly, or wrap any other body in a new visible child.
    /// A sort function overrides the position.
    pub fn insert(&self, object: OwnedWidget, position: i32) -> Result<FlowBoxChild, FlowBoxError> {
        self.widget().ensure_live()?;
        let object = if object.downcast_ref::<WidgetState>().is_some() {
            object.widget_state().capture_owning_body()?
        } else {
            object
        };
        let projected = match object.downcast_ref::<FlowBoxChild>() {
            Some(_) => None,
            None => object
                .widget_state()
                .capture_typed_owned_body::<FlowBoxChild>()?,
        };
        let supplied = object
            .downcast_ref::<FlowBoxChild>()
            .or_else(|| {
                projected
                    .as_ref()
                    .and_then(|body| body.downcast_ref::<FlowBoxChild>())
            })
            .cloned();
        let (child, owner) = match supplied {
            Some(child) => (child, object),
            None => {
                let child = FlowBoxChild::new();
                child.set_child(Some(&object))?;
                child.widget().set_visible(true)?;
                let owner = OwnedWidget::new(child.clone());
                (child, owner)
            }
        };
        child.widget().ensure_live()?;
        if child.flow_box().is_some() || child.widget().has_container_parent() {
            return Err(WidgetError::AlreadyParented.into());
        }
        let index = self.insertion_position(&child, position);
        let previous_css = index
            .checked_sub(1)
            .map(|index| self.0.children.borrow()[index].css);
        // GTK's insertion helper moves after a predecessor only. With no
        // predecessor, the subsequent parent admission appends the CSS node.
        let css = match previous_css {
            Some(previous) => self
                .0
                .css_children
                .insert_after(&child.widget(), Some(previous))?,
            None => self.0.css_children.append(&child.widget())?,
        };
        let weak = self.downgrade();
        let weak_child = child.downgrade();
        let handler = child.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed) {
                if let (Some(flow), Some(child)) = (weak.upgrade(), weak_child.upgrade()) {
                    let _ = flow.remove_entry(&child);
                }
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                self.0.css_children.remove(css);
                return Err(error.into());
            }
        };
        child.0.parent.replace(Some(self.downgrade()));
        child.0.selected.set(false);
        let entry = ChildEntry {
            child: child.clone(),
            css,
            body_id: None,
            handler,
        };
        self.0.children.borrow_mut().insert(index, entry);
        let body_id = match self.0.body.pack_start(owner, false, true, 0) {
            Ok(id) => id,
            Err(error) => {
                let _ = self.remove_entry(&child);
                return Err(error.into());
            }
        };
        if let Some(entry) = self
            .0
            .children
            .borrow_mut()
            .iter_mut()
            .find(|entry| entry.child.same_child(&child))
        {
            entry.body_id = Some(body_id);
        }
        self.reorder()?;
        self.apply_filter(&child)?;
        self.widget().queue_resize()?;
        Ok(child)
    }

    pub fn remove(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        if !self.contains(child) {
            return Err(FlowBoxError::ForeignChild);
        }
        self.remove_entry(child)
    }

    fn remove_entry(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        let entry = {
            let mut children = self.0.children.borrow_mut();
            let Some(index) = children
                .iter()
                .position(|entry| entry.child.same_child(child))
            else {
                return Ok(());
            };
            children.remove(index)
        };
        self.0.css_children.remove(entry.css);
        for slot in [&self.0.cursor, &self.0.anchor] {
            let mut current = slot.borrow_mut();
            if current
                .as_ref()
                .is_some_and(|current| Weak::ptr_eq(&current.0, &Rc::downgrade(&child.0)))
            {
                current.take();
            }
        }
        let selected = child.is_selected();
        let body_id = entry.body_id;
        drop(entry);
        if let Some(id) = body_id {
            self.0.body.remove(id)?;
        }
        // gtk_flow_box_remove emits no selection signal while the box is being destroyed.
        if selected && !self.widget().is_destroyed() && !self.widget().is_in_destruction() {
            self.emit_selection()?;
        }
        Ok(())
    }

    fn cleanup(&self) {
        self.0.css_children.retire();
        self.0.native_window.take();
        self.0.line_length.set(0);
        self.0.cursor.replace(None);
        self.0.anchor.replace(None);
        drop(self.0.model_binding.replace(None));
        drop(self.0.children.replace(Vec::new()));
        // As GObject dispose: the box's signals lose every handler, pending ones included.
        self.0.activated.disconnect_all();
        self.0.selection.disconnect_all();
        self.0.select_all.disconnect_all();
        self.0.unselect_all.disconnect_all();
        self.0.property.disconnect_all();
        for signal in self.0.actions.iter().chain(self.0.actions_after.iter()) {
            signal.disconnect_all();
        }
    }

    pub fn selected_children(&self) -> Vec<FlowBoxChild> {
        self.children()
            .into_iter()
            .filter(FlowBoxChild::is_selected)
            .collect()
    }

    pub fn selection_mode(&self) -> ListSelectionMode {
        self.0.mode.get()
    }

    fn clear_selection(&self) -> bool {
        let mut dirty = false;
        for child in self.children() {
            dirty |= child.0.selected.replace(false);
        }
        dirty
    }

    fn emit_selection(&self) -> Result<(), FlowBoxError> {
        for child in self.children() {
            if child.is_selected() {
                child
                    .widget()
                    .set_state_flags(WidgetStateFlags::SELECTED, false)?;
            } else {
                child
                    .widget()
                    .unset_state_flags(WidgetStateFlags::SELECTED)?;
            }
        }
        self.emit_selection_signal()
    }

    /// Runs the class handler, then selected-children-changed observers even on class failure.
    fn emit_selection_signal(&self) -> Result<(), FlowBoxError> {
        let result = self.0.class.selected_children_changed(self);
        self.widget().ensure_live()?;
        self.0.selection.emit(self);
        result
    }

    pub fn selected_children_changed_default(&self) -> Result<(), FlowBoxError> {
        let accessible = self.widget().get_accessible().map_err(accessible_error)?;
        accessible.notify_selection_changed();
        Ok(())
    }

    pub fn select_child(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        if !self.contains(child) {
            return Err(FlowBoxError::ForeignChild);
        }
        child.widget().ensure_live()?;
        let mode = self.selection_mode();
        if mode == ListSelectionMode::None || child.is_selected() {
            return Ok(());
        }
        if mode != ListSelectionMode::Multiple {
            for candidate in self.children() {
                self.set_selected(&candidate, false)?;
            }
        }
        self.set_selected(child, true)?;
        self.0.anchor.replace(Some(child.downgrade()));
        self.emit_selection_signal()
    }

    pub fn unselect_child(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        if !self.contains(child) {
            return Err(FlowBoxError::ForeignChild);
        }
        if !child.is_selected() || self.selection_mode() == ListSelectionMode::None {
            return Ok(());
        }
        if self.selection_mode() == ListSelectionMode::Multiple {
            child.0.selected.set(false);
        } else {
            self.clear_selection();
        }
        self.emit_selection()
    }

    pub fn select_all(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        if self.selection_mode() != ListSelectionMode::Multiple
            || self.0.children.borrow().is_empty()
        {
            return Ok(());
        }
        for child in self.children().iter().filter(|child| cursor_visible(child)) {
            child.0.selected.set(true);
        }
        self.emit_selection()
    }

    pub fn unselect_all(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        if self.selection_mode() != ListSelectionMode::Browse && self.clear_selection() {
            self.emit_selection()?;
        }
        Ok(())
    }

    pub fn selected_foreach(&self, mut callback: impl FnMut(&FlowBox, &FlowBoxChild)) {
        for child in self.selected_children() {
            callback(self, &child);
        }
    }

    pub fn set_selection_mode(&self, mode: ListSelectionMode) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let previous = self.selection_mode();
        if previous == mode {
            return Ok(());
        }
        self.commit_selection_mode(mode);
        let dirty = (mode == ListSelectionMode::None || previous == ListSelectionMode::Multiple)
            && self.clear_selection();
        self.notify(
            FlowBoxProperty::SelectionMode,
            FlowBoxPropertyValue::SelectionMode(previous),
            FlowBoxPropertyValue::SelectionMode(mode),
        );
        if dirty {
            self.emit_selection()?;
        }
        Ok(())
    }

    // Concrete owners keep GTK's clear-before-mode protocol while sharing this selection
    // policy; no callbacks run.
    pub(crate) fn commit_selection_mode(&self, mode: ListSelectionMode) {
        self.0.mode.set(mode);
    }

    pub fn activate_on_single_click(&self) -> bool {
        self.0.single_click.get()
    }

    pub fn set_activate_on_single_click(&self, value: bool) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let previous = self.0.single_click.replace(value);
        if previous != value {
            self.notify(
                FlowBoxProperty::ActivateOnSingleClick,
                FlowBoxPropertyValue::Boolean(previous),
                FlowBoxPropertyValue::Boolean(value),
            );
        }
        Ok(())
    }

    // Concrete owners share this input policy without emitting FlowBox property events.
    pub(crate) fn commit_activate_on_single_click(&self, value: bool) {
        self.0.single_click.set(value);
    }

    pub fn select_and_activate(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        self.select_child(child)?;
        self.update_cursor(child)?;
        self.0.activated.emit(child);
        self.0.class.child_activated(self, child)
    }

    pub fn click_child(&self, child: &FlowBoxChild, click_count: u32) -> Result<(), FlowBoxError> {
        self.widget().ensure_interactive()?;
        child.widget().ensure_interactive()?;
        let single = self.activate_on_single_click();
        if (click_count == 1 && single) || (click_count == 2 && !single) {
            self.select_and_activate(child)
        } else if click_count == 1 {
            self.select_child(child)
        } else {
            Ok(())
        }
    }

    pub fn emit_select_all(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        self.0.select_all.emit(self);
        self.0.class.select_all(self)
    }

    pub fn emit_unselect_all(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        self.0.unselect_all.emit(self);
        self.0.class.unselect_all(self)
    }

    pub fn set_sort_func(
        &self,
        callback: Option<Rc<FlowBoxSortCallback>>,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        drop(self.0.sort.replace(callback));
        self.invalidate_sort()
    }

    pub fn set_filter_func(
        &self,
        callback: Option<Rc<FlowBoxFilterCallback>>,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        drop(self.0.filter.replace(callback));
        self.refresh_filter()
    }

    pub fn invalidate_sort(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        if self.refresh_sort() {
            self.refresh_css_order()?;
        }
        self.reorder()
    }

    pub fn invalidate_filter(&self) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        self.refresh_filter()
    }

    fn child_changed(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        if !self.contains(child) {
            return Err(FlowBoxError::ForeignChild);
        }
        self.widget().ensure_live()?;
        self.refresh_sort();
        self.refresh_filter()?;
        self.reorder()
    }

    // Sorted insertion compares the unparented candidate with existing children; equal keys
    // follow existing equals (as GSequence); unrelated filters are not replayed.
    fn insertion_position(&self, child: &FlowBoxChild, position: i32) -> usize {
        let length = self.0.children.borrow().len();
        let sort = self.0.sort.borrow().clone();
        let index = match sort {
            Some(sort) => self
                .children()
                .partition_point(|existing| sort(existing, child) != Ordering::Greater),
            None => usize::try_from(position).unwrap_or(length),
        };
        index.min(self.0.children.borrow().len())
    }

    fn apply_filter(&self, child: &FlowBoxChild) -> Result<(), FlowBoxError> {
        let filter = self.0.filter.borrow().clone();
        let visible = filter.is_none_or(|filter| filter(child));
        Ok(child.widget().set_child_visible(visible)?)
    }

    /// Stable-sorts the children with the sort function; returns whether one is set.
    fn refresh_sort(&self) -> bool {
        let Some(sort) = self.0.sort.borrow().clone() else {
            return false;
        };
        let mut order = self.children();
        order.sort_by(|left, right| sort(left, right));
        self.0.children.borrow_mut().sort_by_key(|entry| {
            order
                .iter()
                .position(|child| child.same_child(&entry.child))
                .unwrap_or(usize::MAX)
        });
        true
    }

    fn refresh_css_order(&self) -> Result<(), FlowBoxError> {
        let order: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .map(|entry| entry.css)
            .collect();
        for pair in order.windows(2) {
            self.0.css_children.move_after(pair[1], Some(pair[0]))?;
        }
        Ok(())
    }

    fn refresh_filter(&self) -> Result<(), FlowBoxError> {
        for child in self.children() {
            self.apply_filter(&child)?;
        }
        Ok(())
    }

    fn reorder(&self) -> Result<(), FlowBoxError> {
        let order: Vec<_> = self
            .0
            .children
            .borrow()
            .iter()
            .filter_map(|entry| entry.body_id)
            .collect();
        for (position, id) in order.into_iter().enumerate() {
            self.0
                .body
                .reorder_child(id, i32::try_from(position).unwrap_or(i32::MAX))?;
        }
        Ok(())
    }

    fn notify(
        &self,
        property: FlowBoxProperty,
        previous: FlowBoxPropertyValue,
        current: FlowBoxPropertyValue,
    ) {
        let value = PropertyChange { previous, current };
        self.widget().notify_property(property.name());
        self.0
            .property
            .emit(&FlowBoxPropertyChange { property, value });
    }

    pub fn homogeneous(&self) -> bool {
        self.0.homogeneous.get()
    }

    pub fn column_spacing(&self) -> u32 {
        self.0.column_spacing.get()
    }

    pub fn row_spacing(&self) -> u32 {
        self.0.row_spacing.get()
    }

    pub fn min_children_per_line(&self) -> u32 {
        self.0.minimum_line.get()
    }

    pub fn max_children_per_line(&self) -> u32 {
        self.0.maximum_line.get()
    }

    pub fn orientation(&self) -> BoxOrientation {
        self.0.orientation.get()
    }

    /// Store a layout property; changes queue a resize, then notify.
    fn set_layout_property<T: Copy + PartialEq>(
        &self,
        slot: &Cell<T>,
        value: T,
        property: FlowBoxProperty,
        wrap: fn(T) -> FlowBoxPropertyValue,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let previous = slot.replace(value);
        if previous != value {
            self.widget().queue_resize()?;
            self.notify(property, wrap(previous), wrap(value));
        }
        Ok(())
    }

    pub fn set_homogeneous(&self, value: bool) -> Result<(), FlowBoxError> {
        let wrap = FlowBoxPropertyValue::Boolean;
        self.set_layout_property(
            &self.0.homogeneous,
            value,
            FlowBoxProperty::Homogeneous,
            wrap,
        )
    }

    pub fn set_column_spacing(&self, value: u32) -> Result<(), FlowBoxError> {
        let (slot, wrap) = (&self.0.column_spacing, FlowBoxPropertyValue::Unsigned);
        self.set_layout_property(slot, value, FlowBoxProperty::ColumnSpacing, wrap)
    }

    pub fn set_row_spacing(&self, value: u32) -> Result<(), FlowBoxError> {
        let (slot, wrap) = (&self.0.row_spacing, FlowBoxPropertyValue::Unsigned);
        self.set_layout_property(slot, value, FlowBoxProperty::RowSpacing, wrap)
    }

    pub fn set_min_children_per_line(&self, value: u32) -> Result<(), FlowBoxError> {
        let (slot, wrap) = (&self.0.minimum_line, FlowBoxPropertyValue::Unsigned);
        self.set_layout_property(slot, value, FlowBoxProperty::MinChildrenPerLine, wrap)
    }

    /// GTK's property range starts at one child per line.
    pub fn set_max_children_per_line(&self, value: u32) -> Result<(), FlowBoxError> {
        if value == 0 {
            return Err(FlowBoxError::InvalidLayout);
        }
        let (slot, wrap) = (&self.0.maximum_line, FlowBoxPropertyValue::Unsigned);
        self.set_layout_property(slot, value, FlowBoxProperty::MaxChildrenPerLine, wrap)
    }

    pub fn set_orientation(&self, orientation: BoxOrientation) -> Result<(), FlowBoxError> {
        let (slot, wrap) = (&self.0.orientation, FlowBoxPropertyValue::Orientation);
        self.set_layout_property(slot, orientation, FlowBoxProperty::Orientation, wrap)
    }

    pub fn set_hadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), FlowBoxError> {
        self.set_adjustment(0, adjustment)
    }

    pub fn set_vadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), FlowBoxError> {
        self.set_adjustment(1, adjustment)
    }

    fn set_adjustment(
        &self,
        axis: usize,
        adjustment: Option<Adjustment>,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        let installed = adjustment.clone().map(|adjustment| {
            let weak = self.downgrade();
            let handler = adjustment.connect_value_changed(move |_| {
                if let Some(flow) = weak.upgrade() {
                    let _ = flow.widget().queue_allocate();
                }
            });
            (adjustment, handler)
        });
        let retired = std::mem::replace(&mut self.0.adjustments.borrow_mut()[axis], installed);
        if let Some((old, handler)) = retired {
            old.disconnect_value_changed(handler);
        }
        if axis == 0 {
            self.0.container.set_focus_hadjustment(adjustment);
        } else {
            self.0.container.set_focus_vadjustment(adjustment);
        }
        Ok(self.widget().queue_allocate()?)
    }

    // Destroyed owners drop the real slots and their observers; no replacement adjustments
    // are fabricated while a destroyed body is retained.
    pub(crate) fn retire_scroll_adjustments(&self) {
        if !self.widget().is_destroyed() {
            return;
        }
        let retired = std::mem::take(&mut *self.0.adjustments.borrow_mut());
        for (adjustment, handler) in retired.into_iter().flatten() {
            adjustment.disconnect_value_changed(handler);
        }
        self.0.container.retire_focus_adjustments();
    }

    fn adjustment(&self, axis: usize) -> Option<Adjustment> {
        self.0.adjustments.borrow()[axis]
            .as_ref()
            .map(|(adjustment, _)| adjustment.clone())
    }

    pub fn hadjustment(&self) -> Option<Adjustment> {
        self.adjustment(0)
    }

    pub fn vadjustment(&self) -> Option<Adjustment> {
        self.adjustment(1)
    }

    /// Places owned children at cells an owner computed with its own layout; line_length
    /// is the number of children per line used by cursor navigation.
    pub(crate) fn allocate_explicit(
        &self,
        allocation: GdkRectangle,
        cells: &[(FlowBoxChild, GdkRectangle)],
        line_length: usize,
    ) -> Result<(), FlowBoxError> {
        self.widget().ensure_live()?;
        if cells.iter().any(|(child, _)| !self.contains(child)) {
            return Err(FlowBoxError::ForeignChild);
        }
        self.widget()
            .set_allocation_unchecked(allocation)
            .map_err(FlowBoxError::Allocation)?;
        self.0.line_length.set(line_length);
        for (child, rect) in cells {
            child
                .widget()
                .set_allocation_unchecked(*rect)
                .map_err(FlowBoxError::Allocation)?;
        }
        Ok(())
    }

    pub fn connect_child_activated(&self, callback: impl Fn(&FlowBoxChild) + 'static) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_selected_children_changed(
        &self,
        callback: impl Fn(&FlowBox) + 'static,
    ) -> HandlerId {
        self.0.selection.connect(callback)
    }

    pub fn connect_select_all(&self, callback: impl Fn(&FlowBox) + 'static) -> HandlerId {
        self.0.select_all.connect(callback)
    }

    pub fn connect_unselect_all(&self, callback: impl Fn(&FlowBox) + 'static) -> HandlerId {
        self.0.unselect_all.connect(callback)
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&FlowBoxPropertyChange) + 'static,
    ) -> HandlerId {
        self.0.property.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.activated.disconnect(handler)
            || self.0.selection.disconnect(handler)
            || self.0.select_all.disconnect(handler)
            || self.0.unselect_all.disconnect(handler)
            || self.0.property.disconnect(handler)
            || self
                .0
                .actions
                .iter()
                .chain(&self.0.actions_after)
                .any(|s| s.disconnect(handler))
    }
}
const NO_REQUEST: WidgetAxisSize = WidgetAxisSize {
    minimum: 0,
    natural: 0,
};
const FAILED_REQUEST: WidgetAxisSize = WidgetAxisSize {
    minimum: -1,
    natural: -1,
};

fn opposite_axis(axis: WidgetLayoutAxis) -> WidgetLayoutAxis {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    }
}

struct FlowChildWidgetClass(Weak<ChildInner>);

impl FlowChildWidgetClass {
    fn request_mode(&self) -> WidgetRequestMode {
        let flow = self
            .0
            .upgrade()
            .and_then(|inner| FlowBoxChild(inner).flow_box());
        match flow.map(|flow| flow.orientation()) {
            Some(BoxOrientation::Vertical) => WidgetRequestMode::WidthForHeight,
            _ => WidgetRequestMode::HeightForWidth,
        }
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(body) = self
            .0
            .upgrade()
            .and_then(|inner| FlowBoxChild(inner).child())
        else {
            return NO_REQUEST;
        };
        let widget = body.widget_state();
        if !widget.is_visible() {
            return NO_REQUEST;
        }
        let contextual = matches!(
            (axis, self.request_mode()),
            (
                WidgetLayoutAxis::Vertical,
                WidgetRequestMode::HeightForWidth
            ) | (
                WidgetLayoutAxis::Horizontal,
                WidgetRequestMode::WidthForHeight
            )
        );
        let result = (|| {
            let context = match (contextual, for_size < 0) {
                (true, true) => widget.preferred_axis(opposite_axis(axis), -1)?.natural,
                (true, false) => for_size,
                (false, _) => -1,
            };
            widget.preferred_axis(axis, context)
        })();
        result.unwrap_or(FAILED_REQUEST)
    }
}

impl WidgetClass for FlowChildWidgetClass {
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let child = self
            .0
            .upgrade()
            .map(FlowBoxChild)
            .ok_or(WidgetError::HierarchyUnavailable)?;
        child.focus_default(request.direction).map_err(widget_error)
    }

    fn get_request_mode(&self, _: &WidgetState) -> WidgetRequestMode {
        self.request_mode()
    }

    fn get_preferred_width(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(&self, _: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn get_preferred_width_for_height(&self, _: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let body = self
            .0
            .upgrade()
            .and_then(|inner| FlowBoxChild(inner).child());
        if let Some(body) = body.map(|body| body.widget_state()) {
            if body.is_visible() && body.is_child_visible() {
                body.size_allocate_with_baseline(allocation, baseline)?;
            }
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_container_children(draw)
    }
}

struct FlowWidgetClass(Weak<FlowInner>);

struct FlowGeometry {
    cells: Vec<(FlowBoxChild, GdkRectangle)>,
    main: i64,
    cross: i64,
    line_length: usize,
}

#[derive(Clone, Copy, Default)]
struct FlowRequest {
    minimum: i64,
    natural: i64,
}

impl FlowRequest {
    fn max(self, other: Self) -> Self {
        Self {
            minimum: self.minimum.max(other.minimum),
            natural: self.natural.max(other.natural),
        }
    }
}

/// A visible child and its unconstrained request along the flow orientation.
struct FlowItem {
    child: FlowBoxChild,
    main: FlowRequest,
}

fn flow_request(size: WidgetAxisSize) -> Result<FlowRequest, WidgetClassError> {
    if size.minimum < 0 || size.natural < size.minimum {
        return Err(WidgetClassError::InvalidRequest);
    }
    Ok(FlowRequest {
        minimum: i64::from(size.minimum),
        natural: i64::from(size.natural),
    })
}

fn to_i32(value: i64) -> Result<i32, WidgetClassError> {
    i32::try_from(value).map_err(|_| WidgetClassError::InvalidRequest)
}

fn flow_distribute(available: i64, sizes: &mut [FlowRequest]) -> Result<i64, WidgetClassError> {
    let invalid = |_| WidgetClassError::InvalidRequest;
    let minimum = sizes.iter().map(|size| size.minimum).sum::<i64>();
    let extra = u32::try_from((available - minimum).max(0)).map_err(invalid)?;
    let mut requests = sizes
        .iter()
        .map(|size| {
            let minimum = u32::try_from(size.minimum).map_err(invalid)?;
            let natural = u32::try_from(size.natural).map_err(invalid)?;
            crate::layout::RequestedSize::new(minimum, natural)
                .map_err(|_| WidgetClassError::InvalidRequest)
        })
        .collect::<Result<Vec<_>, _>>()?;
    let leftover = crate::layout::distribute_natural_allocation(extra, &mut requests)
        .map_err(|_| WidgetClassError::InvalidRequest)?;
    for (size, request) in sizes.iter_mut().zip(requests) {
        size.minimum = i64::from(request.minimum());
    }
    Ok(i64::from(leftover))
}

fn flow_offset(align: WidgetAlignment, extra: i64) -> i64 {
    match align {
        WidgetAlignment::Center => extra / 2,
        WidgetAlignment::End => extra,
        _ => 0,
    }
}

// Fill alignment spreads the leftover over the tracks, one extra pixel to the earliest ones.
fn fill_tracks(tracks: &mut [FlowRequest], extra: i64) {
    let count = tracks.len() as i64;
    for (index, track) in tracks.iter_mut().enumerate() {
        track.minimum += extra / count + i64::from((index as i64) < extra % count);
    }
}

impl FlowBox {
    fn layout_items(&self) -> Result<Vec<FlowItem>, WidgetClassError> {
        let axis = if self.orientation() == BoxOrientation::Horizontal {
            WidgetLayoutAxis::Horizontal
        } else {
            WidgetLayoutAxis::Vertical
        };
        self.children()
            .into_iter()
            .filter(cursor_visible)
            .map(|child| {
                let main = flow_request(child.widget().preferred_axis(axis, -1)?)?;
                Ok(FlowItem { child, main })
            })
            .collect()
    }

    fn main_request(&self, items: &[FlowItem]) -> Result<FlowRequest, WidgetClassError> {
        let spacing = i64::from(if self.orientation() == BoxOrientation::Horizontal {
            self.column_spacing()
        } else {
            self.row_spacing()
        });
        let low = self.min_children_per_line().max(1) as usize;
        let high = self
            .max_children_per_line()
            .max(self.min_children_per_line())
            .max(1) as usize;
        let maximum = items.iter().fold(FlowRequest::default(), |maximum, item| {
            maximum.max(item.main)
        });
        let span = |size: i64, count: usize| {
            i64::try_from(
                i128::from(size) * count as i128 + i128::from(spacing) * (count as i128 - 1),
            )
            .map_err(|_| WidgetClassError::InvalidRequest)
        };
        if self.homogeneous() {
            return Ok(FlowRequest {
                minimum: span(maximum.minimum, low)?,
                natural: span(maximum.natural, high)?,
            });
        }
        if low == 1 {
            return Ok(maximum);
        }
        let sum_tracks = |count: usize| {
            let tracks = Self::aligned_tracks(items, count, false);
            let gaps = spacing * (count as i64 - 1);
            FlowRequest {
                minimum: tracks.iter().map(|size| size.minimum).sum::<i64>() + gaps,
                natural: tracks.iter().map(|size| size.natural).sum::<i64>() + gaps,
            }
        };
        let mut size = sum_tracks(low);
        if high > low {
            size.natural = sum_tracks(high).natural;
        }
        Ok(size)
    }

    fn aligned_tracks(items: &[FlowItem], count: usize, trailing: bool) -> Vec<FlowRequest> {
        let mut tracks = vec![FlowRequest::default(); count];
        let extra = items.len() % count;
        for (index, item) in items.iter().enumerate() {
            let mut position = index % count;
            if trailing && extra > 0 && index >= items.len() - extra {
                position += count - extra;
            }
            tracks[position] = tracks[position].max(item.main);
        }
        tracks
    }

    fn flow_layout(
        &self,
        items: &[FlowItem],
        extent: i32,
        cross_extent: Option<i32>,
    ) -> Result<(FlowGeometry, FlowRequest), WidgetClassError> {
        let horizontal = self.orientation() == BoxOrientation::Horizontal;
        let (spacing, cross_spacing, main_align, cross_align) = if horizontal {
            (
                i64::from(self.column_spacing()),
                i64::from(self.row_spacing()),
                self.widget().horizontal_alignment(),
                self.widget().vertical_alignment(),
            )
        } else {
            (
                i64::from(self.row_spacing()),
                i64::from(self.column_spacing()),
                self.widget().vertical_alignment(),
                self.widget().horizontal_alignment(),
            )
        };
        let natural = items
            .iter()
            .map(|item| item.main.natural)
            .max()
            .unwrap_or(0);
        if natural <= 0 {
            let empty = FlowGeometry {
                cells: Vec::new(),
                main: 0,
                cross: 0,
                line_length: 0,
            };
            return Ok((empty, FlowRequest::default()));
        }
        let homogeneous = self.homogeneous();
        let available = i64::from(extent).max(0);
        let mut count = available / (natural + spacing);
        if count * spacing + (count + 1) * natural <= available {
            count += 1;
        }
        let count = count
            .max(i64::from(self.min_children_per_line().max(1)))
            .min(i64::from(self.max_children_per_line()));
        let mut count = usize::try_from(count).map_err(|_| WidgetClassError::InvalidRequest)?;
        if count == 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        let trailing = main_align == WidgetAlignment::End;
        let mut tracks = Self::aligned_tracks(items, count, trailing);
        if !homogeneous {
            let maximum_line = self.max_children_per_line() as usize;
            let mut line_natural =
                tracks.iter().map(|size| size.natural).sum::<i64>() + spacing * (count as i64 - 1);
            while line_natural < available && count < maximum_line {
                let candidate = Self::aligned_tracks(items, count + 1, trailing);
                line_natural =
                    candidate.iter().map(|size| size.natural).sum::<i64>() + spacing * count as i64;
                if line_natural > available {
                    break;
                }
                count += 1;
                tracks = candidate;
            }
        }
        let lines = items.len().div_ceil(count);
        let main_space = available - spacing * (count as i64 - 1);
        let mut extra;
        if homogeneous {
            let mut size = main_space / count as i64;
            if main_align != WidgetAlignment::Fill {
                size = size.min(natural);
            }
            if size < 0 {
                return Err(WidgetClassError::InvalidRequest);
            }
            tracks.fill(FlowRequest {
                minimum: size,
                natural: size,
            });
            extra = main_space - size * count as i64;
        } else {
            // The pinned vertical contextual request subtracts column spacing here.
            let request_spacing = if cross_extent.is_none() && !horizontal {
                cross_spacing
            } else {
                spacing
            };
            extra = flow_distribute(
                available - request_spacing * (count as i64 - 1),
                &mut tracks,
            )?;
        }
        let cross_axis = if horizontal {
            WidgetLayoutAxis::Vertical
        } else {
            WidgetLayoutAxis::Horizontal
        };
        let mut line_sizes = vec![FlowRequest::default(); lines];
        if homogeneous {
            let mut maximum = FlowRequest::default();
            for item in items {
                let request = item
                    .child
                    .widget()
                    .preferred_axis(cross_axis, to_i32(tracks[0].minimum)?)?;
                maximum = maximum.max(flow_request(request)?);
            }
            line_sizes.fill(maximum);
        } else {
            for (index, item) in items.iter().enumerate() {
                let position = index % count;
                // Source contextual requests add at most one leftover pixel per early child.
                let width = tracks[position].minimum
                    + i64::from(main_align == WidgetAlignment::Fill && (position as i64) < extra);
                let request = item
                    .child
                    .widget()
                    .preferred_axis(cross_axis, to_i32(width)?)?;
                let line = &mut line_sizes[index / count];
                *line = line.max(flow_request(request)?);
            }
        }
        let mut measurement = FlowRequest::default();
        let mut visible_lines = 0;
        for line in line_sizes.iter().filter(|line| line.natural > 0) {
            if visible_lines > 0 {
                measurement.minimum += cross_spacing;
                measurement.natural += cross_spacing;
            }
            measurement.minimum += line.minimum;
            measurement.natural += line.natural;
            visible_lines += 1;
        }
        let line_gaps = cross_spacing * (lines as i64 - 1);
        if homogeneous {
            measurement.minimum = line_sizes[0].minimum * lines as i64 + line_gaps;
            measurement.natural = line_sizes[0].natural * lines as i64 + line_gaps;
        }
        let cross_available = cross_extent.map_or(measurement.natural, i64::from);
        let mut cross_extra;
        if homogeneous {
            let mut size = (cross_available - line_gaps) / lines as i64;
            if cross_align != WidgetAlignment::Fill {
                size = size.min(line_sizes[0].natural);
            }
            if size < 0 {
                return Err(WidgetClassError::InvalidRequest);
            }
            line_sizes.fill(FlowRequest {
                minimum: size,
                natural: size,
            });
            cross_extra = cross_available - line_gaps - size * lines as i64;
        } else {
            let gaps = cross_spacing * (visible_lines as i64 - 1).max(0);
            cross_extra = flow_distribute(cross_available - gaps, &mut line_sizes)?;
        }
        let main_offset = flow_offset(main_align, extra);
        let cross_offset = flow_offset(cross_align, cross_extra);
        if main_align == WidgetAlignment::Fill {
            fill_tracks(&mut tracks, extra);
            extra = 0;
        }
        if cross_align == WidgetAlignment::Fill && !homogeneous {
            fill_tracks(&mut line_sizes, cross_extra);
            cross_extra = 0;
        }
        let main = tracks.iter().map(|size| size.minimum).sum::<i64>()
            + spacing * (count as i64 - 1)
            + extra;
        let cross =
            line_sizes.iter().map(|size| size.minimum).sum::<i64>() + line_gaps + cross_extra;
        let rtl =
            self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        let full_width = if horizontal {
            available
        } else {
            cross_available
        };
        let mut cells = Vec::with_capacity(items.len());
        let mut line_offset = cross_offset;
        for (line, children) in items.chunks(count).enumerate() {
            let leading = if trailing && children.len() < count {
                count - children.len()
            } else {
                0
            };
            let mut item_offset = main_offset
                + tracks
                    .iter()
                    .take(leading)
                    .map(|size| size.minimum + spacing)
                    .sum::<i64>();
            for (column, item) in children.iter().enumerate() {
                let along = tracks[leading + column].minimum;
                let across = line_sizes[line].minimum;
                let (mut x, y, width, height) = if horizontal {
                    (item_offset, line_offset, along, across)
                } else {
                    (line_offset, item_offset, across, along)
                };
                if rtl {
                    x = full_width - x - width;
                }
                let rectangle = GdkRectangle {
                    x: to_i32(x)?,
                    y: to_i32(y)?,
                    width: to_i32(width)?,
                    height: to_i32(height)?,
                };
                cells.push((item.child.clone(), rectangle));
                item_offset += along + spacing;
            }
            line_offset += line_sizes[line].minimum + cross_spacing;
        }
        Ok((
            FlowGeometry {
                cells,
                main,
                cross,
                line_length: count,
            },
            measurement,
        ))
    }
}

impl FlowWidgetClass {
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let Some(flow) = self.0.upgrade().map(FlowBox) else {
            return NO_REQUEST;
        };
        let class = flow.0.class.clone();
        if let Some(request) = class.measure(&flow, axis, for_size) {
            return request;
        }
        let result = (|| {
            let items = flow.layout_items()?;
            let main_request = flow.main_request(&items)?;
            let main = (axis == WidgetLayoutAxis::Horizontal)
                == (flow.orientation() == BoxOrientation::Horizontal);
            let request = if main {
                main_request
            } else {
                let extent = to_i32(i64::from(for_size).max(main_request.minimum))?;
                flow.flow_layout(&items, extent, None)?.1
            };
            Ok::<_, WidgetClassError>(WidgetAxisSize {
                minimum: to_i32(request.minimum)?,
                natural: to_i32(request.natural)?,
            })
        })();
        result.unwrap_or(FAILED_REQUEST)
    }
}

// gtk_flow_box_realize: the box draws and receives input on its own child window at its
// allocation; unrealize tears the children down before the window is destroyed.
impl FlowBox {
    async fn create_native_window(
        &self,
        parent: &crate::gdk_window::GdkWindow,
    ) -> Result<crate::gdk_window::GdkWindow, WidgetNativeError> {
        let widget = self.widget();
        let events = widget.get_events().union(FLOW_BOX_NATIVE_EVENTS);
        if widget.get_visual().await? != parent.get_visual().await? {
            return Err(crate::gdk_window::GdkWindowError::UnsupportedVisual.into());
        }
        let created = parent
            .native_display()
            .create_child_logical(parent, widget.allocation(), events, false)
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
            .map_err(crate::gdk_window::GdkWindowError::Worker)??;
        self.0
            .native_window
            .replace(Some(FlowNativeWindow(window.clone())));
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
        let Some(window) = self
            .0
            .native_window
            .borrow()
            .as_ref()
            .map(|native| native.0.clone())
        else {
            return Ok(());
        };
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
            .map_err(crate::gdk_window::GdkWindowError::Worker)?
    }

    async fn unrealize_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let request = self.widget().unrealize_default().await?;
        self.0.native_window.take();
        Ok(request)
    }
}

impl WidgetClass for FlowWidgetClass {
    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.map_container_default())
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.0
            .upgrade()
            .map(FlowBox)
            .ok_or(WidgetNativeError::StaleOperation)?
            .realize_native()
    }

    fn unrealize<'a>(
        &'a self,
        _widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            self.0
                .upgrade()
                .map(FlowBox)
                .ok_or(WidgetNativeError::StaleOperation)?
                .unrealize_native()
                .await
        })
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let flow = self
            .0
            .upgrade()
            .map(FlowBox)
            .ok_or(WidgetError::HierarchyUnavailable)?;
        let class = flow.0.class.clone();
        class.focus(&flow, request.direction).map_err(widget_error)
    }

    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(flow) = self.0.upgrade().map(FlowBox) else {
            return Ok(false);
        };
        let class = flow.0.class.clone();
        if let Some(handled) = class.draw(&flow, draw) {
            return Ok(handled);
        }
        crate::container::draw_css_box(&draw.widget, &draw.context, draw.widget.allocation())?;
        crate::container::draw_container_children(draw)
    }

    fn get_request_mode(&self, _: &WidgetState) -> WidgetRequestMode {
        if self
            .0
            .upgrade()
            .is_some_and(|inner| inner.orientation.get() == BoxOrientation::Vertical)
        {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        }
    }

    fn get_preferred_width(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, -1)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, -1)
    }

    fn get_preferred_height_for_width(&self, _: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    fn get_preferred_width_for_height(&self, _: &WidgetState, height: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal, height)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let Some(flow) = self.0.upgrade().map(FlowBox) else {
            return Ok(());
        };
        if widget.get_realized() {
            flow.configure_native()
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        let class = flow.0.class.clone();
        if class.size_allocate(&flow, allocation) {
            return Ok(());
        }
        let horizontal = flow.orientation() == BoxOrientation::Horizontal;
        let (extent, cross) = if horizontal {
            (allocation.width, allocation.height)
        } else {
            (allocation.height, allocation.width)
        };
        let items = flow.layout_items()?;
        let (geometry, _) = flow.flow_layout(&items, extent, Some(cross))?;
        let (width, height) = if horizontal {
            (geometry.main, geometry.cross)
        } else {
            (geometry.cross, geometry.main)
        };
        if geometry.line_length > 0 {
            flow.0.line_length.set(geometry.line_length);
        }
        for (adjustment, extent, page) in [
            (flow.hadjustment(), width, allocation.width),
            (flow.vadjustment(), height, allocation.height),
        ] {
            if let Some(adjustment) = adjustment {
                let upper = extent.max(i64::from(page)) as f64;
                let page = f64::from(page);
                adjustment
                    .configure(adjustment.snapshot().value, 0.0, upper, 1.0, page, page)
                    .map_err(|_| WidgetClassError::InvalidRequest)?;
            }
        }
        let scroll = |adjustment: Option<Adjustment>| {
            adjustment.map_or(0, |adjustment| adjustment.snapshot().value.floor() as i64)
        };
        // Children of the own window are placed relative to it.
        let (left, top) = if widget.get_has_window() {
            (0, 0)
        } else {
            (i64::from(allocation.x), i64::from(allocation.y))
        };
        let x = left - scroll(flow.hadjustment());
        let y = top - scroll(flow.vadjustment());
        // GtkFlowBox allocates each child without a propagated baseline; the child
        // forwards that sentinel to its real body rather than inventing a row baseline.
        for (child, mut rectangle) in geometry.cells {
            rectangle.x = to_i32(x + i64::from(rectangle.x))?;
            rectangle.y = to_i32(y + i64::from(rectangle.y))?;
            child.widget().size_allocate_with_baseline(rectangle, -1)?;
        }
        Ok(())
    }
}
