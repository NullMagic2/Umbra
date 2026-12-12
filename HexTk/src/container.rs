//! Module: hex_toolkit.container
//! Purpose: Dispatch owning container classes, child properties and focus policies.
//! Created: 2026-10-27
//! Architecture: The default class delegates exclusive admissions and layout to a real WidgetBox;
//! typed hooks and notifications stay on the caller thread. Derived Flow bodies reuse this
//! component for focus; native drawing shares ancestor offsets and internal child traversal.
//! Reference: GTK3.24.52 gtkcontainer.c, GTK contributors, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::column_store::{ColumnType, ColumnValue};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetChange, WidgetError, WidgetFocusDirection, WidgetState};
use crate::widget_box::{
    WidgetBox, WidgetBoxAllocation, WidgetBoxChildId, WidgetBoxChildRequest, WidgetBoxError,
    WidgetBoxPack,
};
use crate::widget_layout::{
    WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetLayoutError,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

const CONTAINER_NOTIFY_DETAILS: [&str; 2] = ["border-width", "resize-mode"];
pub(crate) const CONTAINER_BORDER_EDGES: u32 = 2;

#[derive(Debug)]
pub enum ContainerDrawFailure {
    Container(Box<ContainerError>),
    Source(Box<crate::widget::WidgetClassError>),
    Widget(WidgetError),
    Native(Box<crate::gdk_window::GdkWindowError>),
    Geometry(crate::geometry::GeometryError),
    MissingWindow,
    ScaleMismatch,
    CoordinateRange,
    Stale,
}

impl fmt::Display for ContainerDrawFailure {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(output, "container draw: {self:?}")
    }
}

impl std::error::Error for ContainerDrawFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Container(error) => Some(error.as_ref()),
            Self::Source(error) => Some(error.as_ref()),
            Self::Widget(error) => Some(error),
            Self::Native(error) => Some(error.as_ref()),
            Self::Geometry(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum ContainerError {
    Widget(WidgetError),
    Ownership(WidgetBoxError),
    NotChild,
    InvalidProperty,
    DuplicateChildProperty,
    Arithmetic,
    Obsolete,
    Style(Box<crate::widget::WidgetStyleError>),
    PathTypeMismatch,
    Layout(String),
    Class(Box<crate::widget::WidgetClassError>),
}

impl fmt::Display for ContainerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "container: {self:?}")
    }
}

impl std::error::Error for ContainerError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Class(error) => Some(error.as_ref()),
            Self::Ownership(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for ContainerError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetBoxError> for ContainerError {
    fn from(error: WidgetBoxError) -> Self {
        Self::Ownership(error)
    }
}

fn class_error(error: crate::widget::WidgetClassError) -> ContainerError {
    ContainerError::Class(Box::new(error))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContainerResizeMode {
    Parent,
    Queue,
    Immediate,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ContainerResizeQueue {
    Parent,
    Queued,
    Handled,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContainerChildType {
    Widget,
    None,
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum ContainerChildProperty {
    Expand,
    Fill,
    Padding,
    PackType,
    Position,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContainerChildValue {
    Boolean(bool),
    Padding(u16),
    PackType(WidgetBoxPack),
    Position(i32),
}

#[derive(Clone)]
pub struct ContainerChildNotification {
    pub child: OwnedWidget,
    pub property: ContainerChildProperty,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ContainerProperty {
    BorderWidth,
    ResizeMode,
    Child,
}

#[derive(Clone)]
pub enum ContainerValue {
    BorderWidth(u16),
    ResizeMode(ContainerResizeMode),
    Child(OwnedWidget),
}

#[derive(Clone)]
pub struct ContainerPropertyNotification {
    pub property: ContainerProperty,
    pub value: ContainerValue,
}

#[derive(Clone)]
pub enum ContainerEvent {
    Added(OwnedWidget),
    Removed(OwnedWidget),
    CheckResize,
    FocusChild(Option<OwnedWidget>),
}

pub trait ContainerClass {
    fn get_path_for_child(
        &self,
        container: &Container,
        child: &WidgetState,
    ) -> Result<crate::widget_path::WidgetPath, ContainerError> {
        container.get_path_for_child_default(child)
    }

    fn add(&self, container: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        container.add_default(child)
    }

    fn remove(&self, container: &Container, child: &OwnedWidget) -> Result<(), ContainerError> {
        container.remove_default(child)
    }

    fn forall(
        &self,
        container: &Container,
        include_internals: bool,
    ) -> Result<Vec<OwnedWidget>, ContainerError> {
        container.children_default_with_policy(include_internals)
    }

    fn composite_name(
        &self,
        container: &Container,
        child: &WidgetState,
    ) -> Result<Option<String>, ContainerError> {
        container.child_default_composite_name(child)
    }

    fn child_type(&self, _container: &Container) -> ContainerChildType {
        ContainerChildType::Widget
    }

    fn get_child_property(
        &self,
        container: &Container,
        child: &OwnedWidget,
        property: ContainerChildProperty,
    ) -> Result<ContainerChildValue, ContainerError> {
        container.child_property_default(child, property)
    }

    fn set_child_property(
        &self,
        container: &Container,
        child: &OwnedWidget,
        property: ContainerChildProperty,
        value: ContainerChildValue,
    ) -> Result<(), ContainerError> {
        container.set_child_property_default(child, property, value)
    }

    fn set_focus_child(
        &self,
        container: &Container,
        child: Option<&OwnedWidget>,
    ) -> Result<(), ContainerError> {
        container.set_focus_child_default(child)
    }

    fn check_resize(&self, container: &Container) -> Result<(), ContainerError> {
        container.check_resize_default()
    }
}

struct DefaultContainerClass;

impl ContainerClass for DefaultContainerClass {}

/// One container signal: its after handlers and the stop flags of active emissions.
#[derive(Default)]
struct Emission {
    stops: RefCell<Vec<Rc<Cell<bool>>>>,
    after: Signal<ContainerEvent>,
}

struct EmissionGuard<'a>(&'a RefCell<Vec<Rc<Cell<bool>>>>);

impl Drop for EmissionGuard<'_> {
    fn drop(&mut self) {
        self.0.borrow_mut().pop();
    }
}

impl Emission {
    fn stop(&self) -> bool {
        self.stops
            .borrow()
            .last()
            .map(|stopped| stopped.set(true))
            .is_some()
    }

    // Membership is fixed at entry; RUN_FIRST runs the class before ordinary handlers,
    // RUN_LAST after them. A stop request skips the rest of this emission only.
    fn run(
        &self,
        ordinary: &Signal<ContainerEvent>,
        event: &ContainerEvent,
        run_first: bool,
        class: impl FnOnce() -> Result<(), ContainerError>,
    ) -> Result<(), ContainerError> {
        let stopped = Rc::new(Cell::new(false));
        self.stops.borrow_mut().push(stopped.clone());
        let _guard = EmissionGuard(&self.stops);
        let ordinary_ids = ordinary.snapshot_ids();
        let after_ids = self.after.snapshot_ids();
        let mut class = Some(class);
        let mut result = Ok(());
        let mut call_class = |result: &mut Result<(), ContainerError>| {
            if let Some(class) = class.take() {
                *result = class();
            }
        };
        if run_first {
            call_class(&mut result);
        }
        if !stopped.get() {
            ordinary.emit_in(event, &ordinary_ids, |_, ()| false, || stopped.get());
        }
        if !stopped.get() {
            call_class(&mut result);
        }
        if !stopped.get() {
            self.after
                .emit_in(event, &after_ids, |_, ()| false, || stopped.get());
        }
        result
    }
}

struct ContainerInner {
    body: WidgetBox,
    metadata: ContainerClassMetadata,
    class: Rc<dyn ContainerClass>,
    concrete_owner_source: RefCell<Option<Weak<dyn Any>>>,
    internal_children: RefCell<Vec<crate::widget::WeakWidgetState>>,
    border_width: Cell<u16>,
    resize_mode: Cell<ContainerResizeMode>,
    resize_mode_set: Cell<bool>,
    resize_queued: Cell<bool>,
    reallocate_redraws: Cell<bool>,
    focus_child: RefCell<Option<OwnedWidget>>,
    focus_chain: RefCell<Option<Vec<WeakOwnedWidget>>>,
    horizontal: RefCell<Option<Adjustment>>,
    vertical: RefCell<Option<Adjustment>>,
    changed: Signal<ContainerEvent>,
    add: Emission,
    remove: Emission,
    resize: Emission,
    focus: Emission,
    child_notify: Signal<ContainerChildNotification>,
}

/// GtkBox's position of a widget it does not hold.
const STRANGER_POSITION: i32 = -1;

/// The zeroed value GtkBox reads for a widget it does not hold.
fn stranger_child_value(property: ContainerChildProperty) -> ContainerChildValue {
    match property {
        ContainerChildProperty::Expand | ContainerChildProperty::Fill => {
            ContainerChildValue::Boolean(false)
        }
        ContainerChildProperty::Padding => ContainerChildValue::Padding(0),
        ContainerChildProperty::PackType => ContainerChildValue::PackType(WidgetBoxPack::Start),
        ContainerChildProperty::Position => ContainerChildValue::Position(STRANGER_POSITION),
    }
}

/// The GtkBox child property name of a typed child property.
fn child_property_name(property: ContainerChildProperty) -> &'static str {
    match property {
        ContainerChildProperty::Expand => "expand",
        ContainerChildProperty::Fill => "fill",
        ContainerChildProperty::Padding => "padding",
        ContainerChildProperty::PackType => "pack-type",
        ContainerChildProperty::Position => "position",
    }
}

impl ContainerInner {
    fn retire_handlers(&self) {
        self.changed.disconnect_all();
        for emission in [&self.add, &self.remove, &self.resize, &self.focus] {
            emission.after.disconnect_all();
        }
        self.child_notify.disconnect_all();
    }
}

/// A container component; handles returned for derived widgets also keep their concrete owner.
#[derive(Clone)]
pub struct Container {
    inner: Rc<ContainerInner>,
    body: WidgetBox,
    // Held only to keep the derived widget alive while this handle exists.
    _concrete_owner: Option<Rc<dyn Any>>,
}

#[derive(Clone)]
pub struct WeakContainer(Weak<ContainerInner>);

impl WeakContainer {
    pub fn upgrade(&self) -> Option<Container> {
        let inner = self.0.upgrade()?;
        let source = inner.concrete_owner_source.borrow().clone();
        let concrete_owner = match source {
            Some(source) => Some(source.upgrade()?),
            None => None,
        };
        Some(Container {
            body: inner.body.clone(),
            inner,
            _concrete_owner: concrete_owner,
        })
    }
}

impl WidgetObject for Container {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        self.remove(child)
            .map_err(crate::widget_object::WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.capture_children(false)
            .map_err(|_| WidgetError::HierarchyUnavailable)
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.capture_children(true)
            .map_err(|_| WidgetError::HierarchyUnavailable)
    }
}

impl Default for Container {
    fn default() -> Self {
        Self::new(BoxOrientation::Vertical)
    }
}

/// Halves an extent to find the center GTK's focus sort compares.
const FOCUS_CENTER_DIVISOR: i32 = 2;

// get_allocation_coords: the child's allocation size at its origin in container coordinates.
fn focus_coordinates(
    container: &WidgetState,
    widget: &WidgetState,
) -> Result<Option<GdkRectangle>, ContainerError> {
    let Some((x, y)) = widget.translate_coordinates(container, 0, 0)? else {
        return Ok(None);
    };
    Ok(Some(GdkRectangle {
        x,
        y,
        ..widget.allocation()
    }))
}

fn focus_center(rectangle: GdkRectangle) -> (i64, i64) {
    (
        i64::from(rectangle.x) + i64::from(rectangle.width / FOCUS_CENTER_DIVISOR),
        i64::from(rectangle.y) + i64::from(rectangle.height / FOCUS_CENTER_DIVISOR),
    )
}

fn is_tab(direction: WidgetFocusDirection) -> bool {
    matches!(
        direction,
        WidgetFocusDirection::TabForward | WidgetFocusDirection::TabBackward
    )
}

/// Every child of a widget's owning body in forall order, internal children included.
pub(crate) fn all_focus_children(widget: &WidgetState) -> Result<Vec<WidgetState>, ContainerError> {
    let Some(body) = widget.capture_owned_body()? else {
        return Ok(Vec::new());
    };
    Ok(body
        .all_children()?
        .iter()
        .map(OwnedWidget::widget_state)
        .collect())
}

/// gtk_container_focus: a focusable container takes the focus (FALSE once it has it), else the
/// chain (kept for Tab) or all children, sorted by direction, is walked from the focus child.
pub(crate) fn container_focus(
    widget: &WidgetState,
    children: Vec<WidgetState>,
    direction: WidgetFocusDirection,
) -> Result<bool, ContainerError> {
    if widget.can_focus() {
        if widget.has_focus() {
            return Ok(false);
        }
        widget.grab_focus()?;
        return Ok(true);
    }
    let sorted = match widget.get_focus_chain() {
        Some(mut chain) if is_tab(direction) => {
            if direction == WidgetFocusDirection::TabBackward {
                chain.reverse();
            }
            chain
        }
        Some(chain) => focus_sort(widget, chain, direction)?,
        None => {
            // gtk_container_get_all_children prepends, reversing the forall order.
            let mut children = children;
            children.reverse();
            focus_sort(widget, children, direction)?
        }
    };
    focus_move(widget, &sorted, direction)
}

/// gtk_container_focus_move: resume at the remembered focus child, then try every later
/// drawable descendant until one accepts the focus.
pub(crate) fn focus_move(
    container: &WidgetState,
    children: &[WidgetState],
    direction: WidgetFocusDirection,
) -> Result<bool, ContainerError> {
    let mut waiting = container.get_focus_child();
    for child in children {
        if child.is_destroyed() {
            continue;
        }
        if let Some(current) = &waiting {
            if !current.shares_state_with(child) {
                continue;
            }
            waiting = None;
        } else if !child.is_drawable() || !child.is_ancestor(container)? {
            continue;
        }
        if child.child_focus(direction)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// _gtk_container_focus_sort: realized children (prepended) by row then column (mirrored in RTL),
/// or those beside the old focus area by distance from it, the window focus or the edge.
pub(crate) fn focus_sort(
    container: &WidgetState,
    children: Vec<WidgetState>,
    direction: WidgetFocusDirection,
) -> Result<Vec<WidgetState>, ContainerError> {
    use WidgetFocusDirection as Direction;
    let mut children: Vec<WidgetState> = children
        .into_iter()
        .filter(WidgetState::get_realized)
        .collect();
    children.reverse();
    if is_tab(direction) {
        let rtl = container.direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft;
        children.sort_by(|a, b| {
            let (ax, ay) = focus_center(a.allocation());
            let (bx, by) = focus_center(b.allocation());
            ay.cmp(&by)
                .then_with(|| if rtl { bx.cmp(&ax) } else { ax.cmp(&bx) })
        });
        if direction == Direction::TabBackward {
            children.reverse();
        }
        return Ok(children);
    }
    let reverse = matches!(direction, Direction::Up | Direction::Left);
    let vertical = matches!(direction, Direction::Up | Direction::Down);
    let old = find_old_focus(container, &children);
    let old_rectangle = match &old {
        Some(old) => focus_coordinates(container, old)?,
        None => None,
    };
    let center = if let Some(old_rectangle) = old_rectangle {
        let (left, top) = (i64::from(old_rectangle.x), i64::from(old_rectangle.y));
        let right = left + i64::from(old_rectangle.width);
        let bottom = top + i64::from(old_rectangle.height);
        let mut kept = Vec::new();
        for child in children.drain(..) {
            let is_old = old
                .as_ref()
                .is_some_and(|old| old.shares_state_with(&child));
            let keep = is_old
                || focus_coordinates(container, &child)?.is_some_and(|area| {
                    let (x, y) = (i64::from(area.x), i64::from(area.y));
                    let r = x + i64::from(area.width);
                    let b = y + i64::from(area.height);
                    match direction {
                        Direction::Up => r > left && x < right && y <= top,
                        Direction::Down => r > left && x < right && b >= bottom,
                        Direction::Left => b > top && y < bottom && x <= left,
                        _ => b > top && y < bottom && r >= right,
                    }
                });
            if keep {
                kept.push(child);
            }
        }
        children = kept;
        focus_center(old_rectangle)
    } else {
        let focus = container
            .containing_window()?
            .and_then(|window| window.get_focus());
        let coordinates = match &focus {
            Some(focus) => focus_coordinates(container, &focus.widget_state())?,
            None => None,
        };
        let allocation = container.allocation();
        let has_window = container.get_has_window();
        let fallback = GdkRectangle {
            x: if has_window { 0 } else { allocation.x },
            y: if has_window { 0 } else { allocation.y },
            ..allocation
        };
        let (x, y) = focus_center(coordinates.unwrap_or(fallback));
        let edge =
            |start: i32, size: i32| i64::from(start) + if reverse { i64::from(size) } else { 0 };
        if vertical {
            (x, edge(fallback.y, fallback.height))
        } else {
            (edge(fallback.x, fallback.width), y)
        }
    };
    let mut keyed = Vec::with_capacity(children.len());
    for child in children {
        let rectangle = focus_coordinates(container, &child)?.unwrap_or(child.allocation());
        keyed.push((focus_center(rectangle), child));
    }
    keyed.sort_by(|((ax, ay), _), ((bx, by), _)| {
        let (primary, secondary) = if vertical {
            (
                ay.cmp(by),
                (ax - center.0).abs().cmp(&(bx - center.0).abs()),
            )
        } else {
            (
                ax.cmp(bx),
                (ay - center.1).abs().cmp(&(by - center.1).abs()),
            )
        };
        primary.then_with(|| {
            if reverse {
                secondary.reverse()
            } else {
                secondary
            }
        })
    });
    if reverse {
        keyed.reverse();
    }
    Ok(keyed.into_iter().map(|(_, child)| child).collect())
}

// The old focus is the child whose remembered focus chain leads back to the container.
fn find_old_focus(container: &WidgetState, children: &[WidgetState]) -> Option<WidgetState> {
    'children: for child in children {
        let mut current = child.clone();
        while !current.shares_state_with(container) {
            let Some(parent) = current.container_parent() else {
                continue 'children;
            };
            let remembered = parent.get_focus_child();
            if !remembered.is_some_and(|focus| focus.shares_state_with(&current)) {
                continue 'children;
            }
            current = parent;
        }
        return Some(child.clone());
    }
    None
}

/// GtkContainer set-focus-child: the focus adjustments show the deepest remembered focus child
/// below the new focus child, vertically first; unrealized widgets are not revealed.
pub(crate) fn reveal_focus_child(
    child: &WidgetState,
    horizontal: Option<Adjustment>,
    vertical: Option<Adjustment>,
) -> Result<(), ContainerError> {
    if horizontal.is_none() && vertical.is_none() {
        return Ok(());
    }
    let mut deepest = child.clone();
    while let Some(next) = deepest.get_focus_child() {
        deepest = next;
    }
    if !deepest.get_realized() || !child.get_realized() {
        return Ok(());
    }
    let Some((x, y)) = deepest.translate_coordinates(child, 0, 0)? else {
        return Ok(());
    };
    let allocation = child.allocation();
    let size = deepest.allocation();
    let left = f64::from(x) + f64::from(allocation.x);
    let top = f64::from(y) + f64::from(allocation.y);
    let layout =
        |error: crate::adjustment::AdjustmentError| ContainerError::Layout(error.to_string());
    if let Some(vertical) = vertical {
        vertical
            .clamp_page(top, top + f64::from(size.height))
            .map_err(layout)?;
    }
    if let Some(horizontal) = horizontal {
        horizontal
            .clamp_page(left, left + f64::from(size.width))
            .map_err(layout)?;
    }
    Ok(())
}

fn same_focus_child(left: Option<&OwnedWidget>, right: Option<&OwnedWidget>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => left.widget_state().shares_state_with(&right.widget_state()),
        _ => false,
    }
}

impl Container {
    pub fn new(orientation: BoxOrientation) -> Self {
        Self::with_class(orientation, Rc::new(DefaultContainerClass))
    }

    pub fn with_class(orientation: BoxOrientation, class: Rc<dyn ContainerClass>) -> Self {
        Self::with_class_metadata(
            orientation,
            class,
            ContainerClassMetadata::new(None, None, None),
        )
    }

    pub fn with_class_metadata(
        orientation: BoxOrientation,
        class: Rc<dyn ContainerClass>,
        metadata: ContainerClassMetadata,
    ) -> Self {
        let container = Self::with_body_component(WidgetBox::new(orientation, 0), class, metadata);
        let style = container.widget().style_class();
        let accessible_type =
            crate::accessibility::ContainerAccessible::derive_type(&style.accessible_type());
        style
            .set_accessible_type(&accessible_type)
            .expect("fresh container accessible class");
        let body_source = container.downgrade();
        container
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh custom container body capture");
        container
    }

    // Derived containers retain the same body and inventory; this installs only the Container
    // component, while class/body capture remains the source of virtual traversal.
    pub(crate) fn component_for_body_with_metadata<T: 'static>(
        body: &WidgetBox,
        class: Rc<dyn ContainerClass>,
        owner: Weak<T>,
        metadata: ContainerClassMetadata,
    ) -> Result<Self, ContainerError> {
        if let Some(component) = body.widget().tagged_container() {
            return if component.class_metadata().identity() == metadata.identity() {
                Ok(component)
            } else {
                Err(ContainerError::InvalidProperty)
            };
        }
        let component = Self::with_body_component(body.clone(), class, metadata);
        *component.inner.concrete_owner_source.borrow_mut() = Some(owner);
        Ok(component)
    }

    fn with_body_component(
        body: WidgetBox,
        class: Rc<dyn ContainerClass>,
        metadata: ContainerClassMetadata,
    ) -> Self {
        metadata.0.frozen.set(true);
        let resize_mode = if body.widget().is_toplevel() {
            ContainerResizeMode::Queue
        } else {
            ContainerResizeMode::Parent
        };
        let container = Self {
            body: body.clone(),
            inner: Rc::new(ContainerInner {
                body,
                metadata,
                class,
                concrete_owner_source: RefCell::new(None),
                internal_children: RefCell::new(Vec::new()),
                border_width: Cell::new(0),
                resize_mode: Cell::new(resize_mode),
                resize_mode_set: Cell::new(false),
                resize_queued: Cell::new(false),
                reallocate_redraws: Cell::new(false),
                focus_child: RefCell::new(None),
                focus_chain: RefCell::new(None),
                horizontal: RefCell::new(None),
                vertical: RefCell::new(None),
                changed: Signal::new(),
                add: Emission::default(),
                remove: Emission::default(),
                resize: Emission::default(),
                focus: Emission::default(),
                child_notify: Signal::new(),
            }),
            _concrete_owner: None,
        };
        container.widget().tag_container(container.downgrade());
        // Dispose (g_signal_handlers_destroy) retires every container signal handler once the
        // destroy delivery, including the removal of the children, has run.
        let weak = Rc::downgrade(&container.inner);
        container.widget().connect_retained_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                inner.retire_handlers();
            }
        });
        container
    }

    pub(crate) fn with_concrete_owner<T: 'static>(&self, owner: Rc<T>) -> Self {
        Self {
            _concrete_owner: Some(owner),
            ..self.clone()
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.body.widget()
    }

    pub fn downgrade(&self) -> WeakContainer {
        WeakContainer(Rc::downgrade(&self.inner))
    }

    pub fn set_reallocate_redraws(&self, enabled: bool) {
        self.inner.reallocate_redraws.set(enabled);
    }

    pub(crate) fn reallocate_redraws(&self) -> bool {
        self.inner.reallocate_redraws.get()
    }

    /// Returns a newly owned path from the class hook; it must describe the child's type.
    pub fn get_path_for_child(
        &self,
        child: &WidgetState,
    ) -> Result<crate::widget_path::WidgetPath, ContainerError> {
        self.ensure_widget_child(child)?;
        let path = self.inner.class.get_path_for_child(self, child)?;
        if path.get_object_type() != Some(child.style_path_type()) {
            return Err(ContainerError::PathTypeMismatch);
        }
        Ok(path.copy())
    }

    pub fn get_path_for_child_default(
        &self,
        child: &WidgetState,
    ) -> Result<crate::widget_path::WidgetPath, ContainerError> {
        self.ensure_widget_child(child)?;
        let style_error = |error| ContainerError::Style(Box::new(error));
        let path = self.widget().get_path().map_err(style_error)?.copy();
        child.append_style_path_node(&path).map_err(style_error)?;
        Ok(path)
    }

    fn ensure_widget_child(&self, child: &WidgetState) -> Result<(), ContainerError> {
        if child
            .container_parent()
            .is_some_and(|parent| parent.shares_state_with(&self.widget()))
        {
            Ok(())
        } else {
            Err(ContainerError::NotChild)
        }
    }

    fn ensure_child(&self, child: &OwnedWidget) -> Result<(), ContainerError> {
        self.ensure_widget_child(&child.widget_state())
    }

    /// A live widget this live container does not hold: GtkBox answers its child properties
    /// with zeroed values and ignores writes to them, without a warning.
    fn is_stranger(&self, child: &OwnedWidget) -> bool {
        !self.widget().is_destroyed()
            && !child.widget_state().is_destroyed()
            && self.ensure_child(child).is_err()
    }

    /// gtk_container_child_set_property on a stranger: the write changes nothing, yet the
    /// frozen notify queue still emits child-notify on that widget, newest first.
    fn notify_stranger(
        &self,
        child: &OwnedWidget,
        properties: impl IntoIterator<Item = ContainerChildProperty>,
    ) -> Result<(), ContainerError> {
        let mut names: Vec<Rc<str>> = Vec::new();
        for property in properties {
            let name: Rc<str> = Rc::from(child_property_name(property));
            if !names.contains(&name) {
                names.insert(0, name);
            }
        }
        child
            .widget_state()
            .dispatch_child_properties_changed(&names)
            .map_err(ContainerError::Widget)?;
        Err(ContainerError::NotChild)
    }

    pub fn add(&self, child: &OwnedWidget) -> Result<(), ContainerError> {
        if child.widget_state().has_container_parent() {
            return Err(ContainerError::NotChild);
        }
        self.change_child(child, true)
    }

    pub fn add_default(&self, child: &OwnedWidget) -> Result<(), ContainerError> {
        self.body.add(child.clone())?;
        Ok(())
    }

    /// gtk_container_remove: a widget this container does not parent is refused before the
    /// remove signal is emitted (GTK's g_return_if_fail).
    pub fn remove(&self, child: &OwnedWidget) -> Result<(), ContainerError> {
        self.ensure_child(child)?;
        self.change_child(child, false)
    }

    // Signals still run when the class refuses; a cached parent Accessible hears afterwards,
    // even when the emission was stopped.
    fn change_child(&self, child: &OwnedWidget, added: bool) -> Result<(), ContainerError> {
        let (emission, event) = if added {
            (&self.inner.add, ContainerEvent::Added(child.clone()))
        } else {
            (&self.inner.remove, ContainerEvent::Removed(child.clone()))
        };
        let result = emission.run(&self.inner.changed, &event, true, || {
            if added {
                self.inner.class.add(self, child)
            } else {
                self.inner.class.remove(self, child)
            }
        });
        if let Some(accessible) = self.widget().peek_accessible() {
            let _ = if added {
                accessible.container_child_added(self, child)
            } else {
                accessible.container_child_removed(self, child)
            };
        }
        result
    }

    pub fn stop_remove_emission(&self) -> bool {
        self.inner.remove.stop()
    }

    pub fn stop_add_emission(&self) -> bool {
        self.inner.add.stop()
    }

    pub fn stop_check_resize_emission(&self) -> bool {
        self.inner.resize.stop()
    }

    pub fn stop_focus_child_emission(&self) -> bool {
        self.inner.focus.stop()
    }

    fn connect_child_callback(
        signal: &Signal<ContainerEvent>,
        added: bool,
        callback: impl Fn(&OwnedWidget) + 'static,
    ) -> HandlerId {
        signal.connect(move |event| match event {
            ContainerEvent::Added(child) if added => callback(child),
            ContainerEvent::Removed(child) if !added => callback(child),
            _ => {}
        })
    }

    pub fn connect_add(&self, callback: impl Fn(&OwnedWidget) + 'static) -> HandlerId {
        Self::connect_child_callback(&self.inner.changed, true, callback)
    }

    pub fn connect_add_after(&self, callback: impl Fn(&OwnedWidget) + 'static) -> HandlerId {
        Self::connect_child_callback(&self.inner.add.after, true, callback)
    }

    pub fn connect_remove(&self, callback: impl Fn(&OwnedWidget) + 'static) -> HandlerId {
        Self::connect_child_callback(&self.inner.changed, false, callback)
    }

    pub fn connect_remove_after(&self, callback: impl Fn(&OwnedWidget) + 'static) -> HandlerId {
        Self::connect_child_callback(&self.inner.remove.after, false, callback)
    }

    fn connect_resize_callback(
        signal: &Signal<ContainerEvent>,
        callback: impl Fn() + 'static,
    ) -> HandlerId {
        signal.connect(move |event| {
            if matches!(event, ContainerEvent::CheckResize) {
                callback();
            }
        })
    }

    pub fn connect_check_resize(&self, callback: impl Fn() + 'static) -> HandlerId {
        Self::connect_resize_callback(&self.inner.changed, callback)
    }

    pub fn connect_check_resize_after(&self, callback: impl Fn() + 'static) -> HandlerId {
        Self::connect_resize_callback(&self.inner.resize.after, callback)
    }

    fn connect_focus_callback(
        signal: &Signal<ContainerEvent>,
        callback: impl Fn(Option<&OwnedWidget>) + 'static,
    ) -> HandlerId {
        signal.connect(move |event| {
            if let ContainerEvent::FocusChild(child) = event {
                callback(child.as_ref());
            }
        })
    }

    pub fn connect_focus_child(
        &self,
        callback: impl Fn(Option<&OwnedWidget>) + 'static,
    ) -> HandlerId {
        Self::connect_focus_callback(&self.inner.changed, callback)
    }

    pub fn connect_focus_child_after(
        &self,
        callback: impl Fn(Option<&OwnedWidget>) + 'static,
    ) -> HandlerId {
        Self::connect_focus_callback(&self.inner.focus.after, callback)
    }

    fn disconnect_in(&self, emission: &Emission, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler) || emission.after.disconnect(handler)
    }

    fn block_in(&self, emission: &Emission, handler: HandlerId, blocked: bool) -> bool {
        self.inner.changed.set_blocked(handler, blocked)
            || emission.after.set_blocked(handler, blocked)
    }

    pub fn disconnect_add(&self, handler: HandlerId) -> bool {
        self.disconnect_in(&self.inner.add, handler)
    }

    pub fn set_add_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.block_in(&self.inner.add, handler, blocked)
    }

    pub fn disconnect_remove(&self, handler: HandlerId) -> bool {
        self.disconnect_in(&self.inner.remove, handler)
    }

    pub fn set_remove_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.block_in(&self.inner.remove, handler, blocked)
    }

    pub fn disconnect_check_resize(&self, handler: HandlerId) -> bool {
        self.disconnect_in(&self.inner.resize, handler)
    }

    pub fn set_check_resize_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.block_in(&self.inner.resize, handler, blocked)
    }

    pub fn disconnect_focus_child(&self, handler: HandlerId) -> bool {
        self.disconnect_in(&self.inner.focus, handler)
    }

    pub fn set_focus_child_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.block_in(&self.inner.focus, handler, blocked)
    }

    pub fn connect_event(&self, callback: impl Fn(&ContainerEvent) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_event(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    pub fn remove_default(&self, child: &OwnedWidget) -> Result<(), ContainerError> {
        let id = self.child_id(child)?;
        self.body.remove(id)?;
        Ok(())
    }

    fn child_id(&self, child: &OwnedWidget) -> Result<WidgetBoxChildId, ContainerError> {
        self.ensure_child(child)?;
        self.body
            .snapshot()
            .children
            .iter()
            .find(|entry| entry.widget.shares_state_with(&child.widget_state()))
            .map(|entry| entry.id)
            .ok_or(ContainerError::NotChild)
    }

    pub fn child_type(&self) -> ContainerChildType {
        self.inner.class.child_type(self)
    }

    pub fn set_internal_child(
        &self,
        child: &WidgetState,
        internal: bool,
    ) -> Result<(), ContainerError> {
        self.ensure_widget_child(child)?;
        let mut children = self.inner.internal_children.borrow_mut();
        children.retain(|weak| {
            weak.upgrade()
                .is_some_and(|w| self.is_internal_candidate(&w))
        });
        let index = children.iter().position(|weak| {
            weak.upgrade()
                .is_some_and(|widget| widget.shares_state_with(child))
        });
        match (index, internal) {
            (None, true) => children.push(child.downgrade()),
            (Some(index), false) => {
                children.remove(index);
            }
            _ => {}
        }
        Ok(())
    }

    fn is_internal_candidate(&self, widget: &WidgetState) -> bool {
        widget
            .container_parent()
            .is_some_and(|parent| parent.shares_state_with(&self.widget()))
    }

    fn is_internal(&self, child: &WidgetState) -> bool {
        self.inner.internal_children.borrow().iter().any(|weak| {
            weak.upgrade().is_some_and(|widget| {
                self.is_internal_candidate(&widget) && widget.shares_state_with(child)
            })
        })
    }

    pub fn child_composite_name(
        &self,
        child: &WidgetState,
    ) -> Result<Option<String>, ContainerError> {
        self.ensure_widget_child(child)?;
        if !child.composite_child() {
            return Ok(None);
        }
        if let Some(name) = child.explicit_composite_name() {
            return Ok(Some(name.to_string()));
        }
        let value = self.inner.class.composite_name(self, child)?;
        if value.as_ref().is_some_and(|value| value.contains('\0')) {
            return Err(ContainerError::InvalidProperty);
        }
        Ok(value)
    }

    pub fn child_default_composite_name(
        &self,
        child: &WidgetState,
    ) -> Result<Option<String>, ContainerError> {
        self.ensure_widget_child(child)?;
        let index = self
            .capture_children(true)?
            .iter()
            .position(|entry| entry.widget_state().shares_state_with(child))
            .map_or(0, |index| index + 1);
        let type_name = child.style_class().get_type_name();
        Ok(Some(format!("{type_name}-{index}")))
    }

    fn children_default_with_policy(
        &self,
        include_internals: bool,
    ) -> Result<Vec<OwnedWidget>, ContainerError> {
        let mut children = self.children_default();
        if !include_internals {
            children.retain(|child| !self.is_internal(&child.widget_state()));
        }
        Ok(children)
    }

    pub fn children_default(&self) -> Vec<OwnedWidget> {
        let children = self.body.snapshot().children;
        children.into_iter().map(|entry| entry.object).collect()
    }

    pub fn children(&self) -> Result<Vec<OwnedWidget>, ContainerError> {
        self.capture_children(false)
    }

    fn capture_children(
        &self,
        include_internals: bool,
    ) -> Result<Vec<OwnedWidget>, ContainerError> {
        let children = self.inner.class.forall(self, include_internals)?;
        for child in &children {
            self.ensure_child(child)?;
        }
        Ok(children)
    }

    pub fn foreach(&self, callback: impl FnMut(&OwnedWidget)) -> Result<usize, ContainerError> {
        self.visit(false, callback)
    }

    pub fn forall(&self, callback: impl FnMut(&OwnedWidget)) -> Result<usize, ContainerError> {
        self.visit(true, callback)
    }

    fn visit(
        &self,
        include_internals: bool,
        callback: impl FnMut(&OwnedWidget),
    ) -> Result<usize, ContainerError> {
        let children = self.capture_children(include_internals)?;
        children.iter().for_each(callback);
        Ok(children.len())
    }

    pub fn child_property(
        &self,
        child: &OwnedWidget,
        property: ContainerChildProperty,
    ) -> Result<ContainerChildValue, ContainerError> {
        if self.is_stranger(child) {
            return Ok(stranger_child_value(property));
        }
        self.ensure_child(child)?;
        self.inner.class.get_child_property(self, child, property)
    }

    pub fn child_property_default(
        &self,
        child: &OwnedWidget,
        property: ContainerChildProperty,
    ) -> Result<ContainerChildValue, ContainerError> {
        let id = self.child_id(child)?;
        let snapshot = self.body.snapshot();
        let index = snapshot
            .children
            .iter()
            .position(|entry| entry.id == id)
            .ok_or(ContainerError::NotChild)?;
        let packing = snapshot.children[index].packing;
        Ok(match property {
            ContainerChildProperty::Expand => ContainerChildValue::Boolean(packing.expand),
            ContainerChildProperty::Fill => ContainerChildValue::Boolean(packing.fill),
            ContainerChildProperty::Padding => ContainerChildValue::Padding(packing.padding),
            ContainerChildProperty::PackType => ContainerChildValue::PackType(packing.pack),
            ContainerChildProperty::Position => ContainerChildValue::Position(index as i32),
        })
    }

    pub fn set_child_property(
        &self,
        child: &OwnedWidget,
        property: ContainerChildProperty,
        value: ContainerChildValue,
    ) -> Result<(), ContainerError> {
        if self.is_stranger(child) {
            return self.notify_stranger(child, [property]);
        }
        self.ensure_child(child)?;
        // gtk_container_child_set_property queues child-notify for the written property even
        // when the value is unchanged; the freeze merges it with the class's own notification.
        let widget = child.widget_state();
        widget.freeze_child_notify();
        let result = self
            .inner
            .class
            .set_child_property(self, child, property, value)
            .and_then(|()| self.notify_child(child, property));
        let thawed = widget.thaw_child_notify().map_err(ContainerError::Widget);
        result.and(thawed)
    }

    pub fn set_child_property_default(
        &self,
        child: &OwnedWidget,
        property: ContainerChildProperty,
        value: ContainerChildValue,
    ) -> Result<(), ContainerError> {
        use ContainerChildProperty as Property;
        use ContainerChildValue as Value;
        let id = self.child_id(child)?;
        let mut packing = self.body.query_child_packing(id)?;
        match (property, value) {
            (Property::Expand, Value::Boolean(value)) => packing.expand = value,
            (Property::Fill, Value::Boolean(value)) => packing.fill = value,
            (Property::Padding, Value::Padding(value)) => packing.padding = value,
            (Property::PackType, Value::PackType(value)) => packing.pack = value,
            (Property::Position, Value::Position(value)) => {
                self.body.reorder_child(id, value)?;
                return Ok(());
            }
            _ => return Err(ContainerError::InvalidProperty),
        }
        self.body.set_child_packing(id, packing)?;
        Ok(())
    }

    pub fn child_get(
        &self,
        child: &OwnedWidget,
        properties: impl IntoIterator<Item = ContainerChildProperty>,
    ) -> Result<Vec<ContainerChildValue>, ContainerError> {
        properties
            .into_iter()
            .map(|property| self.child_property(child, property))
            .collect()
    }

    /// Like a frozen child notify queue: the committed prefix is notified, newest first, even
    /// when a later property fails.
    pub fn child_set(
        &self,
        child: &OwnedWidget,
        properties: impl IntoIterator<Item = (ContainerChildProperty, ContainerChildValue)>,
    ) -> Result<(), ContainerError> {
        if self.is_stranger(child) {
            return self.notify_stranger(child, properties.into_iter().map(|(name, _)| name));
        }
        self.ensure_child(child)?;
        let mut notified = Vec::new();
        let mut failure = Ok(());
        for (property, value) in properties {
            failure = self.ensure_child(child).and_then(|()| {
                self.inner
                    .class
                    .set_child_property(self, child, property, value)
            });
            if failure.is_err() {
                break;
            }
            if !notified.contains(&property) {
                notified.push(property);
            }
        }
        for property in notified.into_iter().rev() {
            self.inner.child_notify.emit(&ContainerChildNotification {
                child: child.clone(),
                property,
            });
        }
        failure
    }

    pub fn add_with_properties(
        &self,
        child: &OwnedWidget,
        properties: impl IntoIterator<Item = (ContainerChildProperty, ContainerChildValue)>,
    ) -> Result<(), ContainerError> {
        self.add(child)?;
        self.child_set(child, properties)
    }

    pub fn notify_child(
        &self,
        child: &OwnedWidget,
        property: ContainerChildProperty,
    ) -> Result<(), ContainerError> {
        self.ensure_child(child)?;
        self.inner.child_notify.emit(&ContainerChildNotification {
            child: child.clone(),
            property,
        });
        // gtk_container_child_notify emits child-notify on the child itself.
        child
            .widget_state()
            .child_notify(child_property_name(property))
            .map_err(ContainerError::Widget)
    }

    pub fn connect_child_notify(
        &self,
        callback: impl Fn(&ContainerChildNotification) + 'static,
    ) -> HandlerId {
        self.inner.child_notify.connect(callback)
    }

    pub fn disconnect_child_notify(&self, handler: HandlerId) -> bool {
        self.inner.child_notify.disconnect(handler)
    }

    pub fn border_width(&self) -> u16 {
        self.inner.border_width.get()
    }

    pub fn set_border_width(&self, value: u16) -> Result<(), ContainerError> {
        self.set_border_width_raw(u32::from(value))
    }

    // The direct guint input is compared before GTK's unsigned-short narrowing; notify precedes the
    // realized-only resize tail, and property assignment restricts input to 0..65535.
    pub fn set_border_width_raw(&self, value: u32) -> Result<(), ContainerError> {
        if u32::from(self.inner.border_width.get()) == value {
            return Ok(());
        }
        self.inner.border_width.set(value as u16);
        let _ = self.widget().notify_property("border-width");
        if self.widget().get_realized() {
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    pub fn resize_mode(&self) -> ContainerResizeMode {
        self.inner.resize_mode.get()
    }

    pub fn set_resize_mode(&self, value: ContainerResizeMode) -> Result<(), ContainerError> {
        self.inner.resize_mode_set.set(true);
        self.change_resize_mode(value)
    }

    // A class default cannot override even an equal explicit caller assignment.
    pub fn set_default_resize_mode(
        &self,
        value: ContainerResizeMode,
    ) -> Result<(), ContainerError> {
        if self.inner.resize_mode_set.get() {
            return Ok(());
        }
        self.change_resize_mode(value)
    }

    pub fn resize_mode_is_explicit(&self) -> bool {
        self.inner.resize_mode_set.get()
    }

    fn change_resize_mode(&self, value: ContainerResizeMode) -> Result<(), ContainerError> {
        let value = if self.widget().is_toplevel() && value == ContainerResizeMode::Parent {
            ContainerResizeMode::Queue
        } else {
            value
        };
        if self.inner.resize_mode.get() == value {
            return Ok(());
        }
        self.inner.resize_mode.set(value);
        self.widget().queue_resize()?;
        let _ = self.widget().notify_property("resize-mode");
        Ok(())
    }

    pub(crate) fn queue_resize_handler(
        &self,
        newly_requested: bool,
    ) -> Result<ContainerResizeQueue, ContainerError> {
        let widget = self.widget();
        match self.resize_mode() {
            ContainerResizeMode::Parent => Ok(ContainerResizeQueue::Parent),
            _ if !newly_requested
                || !widget.is_visible()
                || !(widget.is_toplevel() || widget.get_realized()) =>
            {
                Ok(ContainerResizeQueue::Handled)
            }
            ContainerResizeMode::Immediate => {
                self.check_resize()?;
                Ok(ContainerResizeQueue::Handled)
            }
            ContainerResizeMode::Queue if widget.needs_allocate() => {
                self.inner.resize_queued.set(true);
                Ok(ContainerResizeQueue::Queued)
            }
            ContainerResizeMode::Queue => Ok(ContainerResizeQueue::Handled),
        }
    }

    pub(crate) fn resize_frame_pending(&self) -> bool {
        self.inner.resize_queued.get()
            || (self.resize_mode() == ContainerResizeMode::Queue && self.widget().needs_allocate())
    }

    pub(crate) fn dispatch_resize_frame(&self) -> Result<(), ContainerError> {
        self.inner.resize_queued.set(false);
        if self.widget().needs_allocate() {
            self.check_resize()?;
        }
        Ok(())
    }

    /// Notifications raised by the assignment are delivered when the freeze ends.
    pub fn set_property(
        &self,
        property: ContainerProperty,
        value: ContainerValue,
    ) -> Result<(), ContainerError> {
        let _freeze = self.widget().freeze_property_notify();
        match (property, value) {
            (ContainerProperty::BorderWidth, ContainerValue::BorderWidth(value)) => {
                self.set_border_width(value)
            }
            (ContainerProperty::ResizeMode, ContainerValue::ResizeMode(value)) => {
                self.set_resize_mode(value)
            }
            (ContainerProperty::Child, ContainerValue::Child(child)) => self.add(&child),
            _ => Err(ContainerError::InvalidProperty),
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ContainerPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = self.downgrade();
        self.widget()
            .connect_notify_details(&CONTAINER_NOTIFY_DETAILS, move |event| {
                let Some(owner) = weak.upgrade() else { return };
                let (property, value) = match event.name {
                    "border-width" => (
                        ContainerProperty::BorderWidth,
                        ContainerValue::BorderWidth(owner.border_width()),
                    ),
                    "resize-mode" => (
                        ContainerProperty::ResizeMode,
                        ContainerValue::ResizeMode(owner.resize_mode()),
                    ),
                    _ => return,
                };
                callback(&ContainerPropertyNotification { property, value });
            })
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    /// GTK RUN_LAST ordering: ordinary handlers, class closure, then after handlers.
    pub fn check_resize(&self) -> Result<(), ContainerError> {
        let event = ContainerEvent::CheckResize;
        self.inner
            .resize
            .run(&self.inner.changed, &event, false, || {
                self.inner.class.check_resize(self)
            })
    }

    pub fn check_resize_default(&self) -> Result<(), ContainerError> {
        let widget = self.widget();
        if !widget.own_allocation_needed() {
            return widget.ensure_allocate().map_err(class_error);
        }
        let (minimum, _) = widget.get_preferred_size().map_err(class_error)?;
        let (allocation, baseline) = widget.allocated_size();
        let baseline = if minimum.width > allocation.width || minimum.height > allocation.height {
            if self.resize_mode() == ContainerResizeMode::Parent {
                widget.queue_resize()?;
                return Ok(());
            }
            crate::widget_layout::NO_WIDGET_BASELINE
        } else {
            baseline
        };
        widget
            .size_allocate_with_baseline(allocation, baseline)
            .map(drop)
            .map_err(class_error)
    }

    pub fn resize_children(&self) -> Result<(), ContainerError> {
        let widget = self.widget();
        let (allocation, baseline) = widget.allocated_size();
        widget
            .size_allocate_with_baseline(allocation, baseline)
            .map(drop)
            .map_err(class_error)
    }

    /// Takes caller-resolved requests including widget policies; each child allocation goes through
    /// its WidgetClass after the Box layout commit. No frame scheduling or painting.
    pub fn allocate(
        &self,
        requests: &[WidgetBoxChildRequest],
        bounds: PixelRect,
        baseline: Option<i32>,
    ) -> Result<WidgetBoxAllocation, ContainerError> {
        let border = u32::from(self.border_width());
        let padding = border * CONTAINER_BORDER_EDGES;
        if bounds.width() < padding || bounds.height() < padding {
            return Err(ContainerError::Arithmetic);
        }
        let children = self.body.snapshot().children;
        let allocation = self
            .body
            .capture_layout()?
            .allocate(requests, bounds, border, baseline)?;
        let coordinate = |value: i64| i32::try_from(value).map_err(|_| ContainerError::Arithmetic);
        let size = |value: u32| i32::try_from(value).map_err(|_| ContainerError::Arithmetic);
        for entry in &allocation.children {
            let child = children
                .iter()
                .find(|child| child.id == entry.id)
                .ok_or(ContainerError::Obsolete)?;
            let rectangle = GdkRectangle {
                x: coordinate(entry.content.x())?,
                y: coordinate(entry.content.y())?,
                width: size(entry.content.width())?,
                height: size(entry.content.height())?,
            };
            let baseline = entry
                .baseline
                .unwrap_or(crate::widget_layout::NO_WIDGET_BASELINE);
            child
                .widget
                .size_allocate_with_baseline(rectangle, baseline)
                .map_err(|error: crate::widget::WidgetClassError| {
                    ContainerError::Layout(error.to_string())
                })?;
        }
        Ok(allocation)
    }

    pub fn focus_child(&self) -> Option<OwnedWidget> {
        self.inner.focus_child.borrow().clone()
    }

    /// GTK RUN_FIRST ordering: class closure, ordinary handlers, then after handlers.
    pub fn set_focus_child(&self, child: Option<&OwnedWidget>) -> Result<(), ContainerError> {
        let event = ContainerEvent::FocusChild(child.cloned());
        self.inner.focus.run(&self.inner.changed, &event, true, || {
            self.inner.class.set_focus_child(self, child)
        })
    }

    // An equal base identity keeps the original record; a new child is revealed through the
    // focus adjustments.
    pub fn set_focus_child_default(
        &self,
        child: Option<&OwnedWidget>,
    ) -> Result<(), ContainerError> {
        if !same_focus_child(self.focus_child().as_ref(), child) {
            let previous = self.inner.focus_child.replace(child.cloned());
            drop(previous);
        }
        match child {
            Some(child) => reveal_focus_child(
                &child.widget_state(),
                self.focus_hadjustment(),
                self.focus_vadjustment(),
            ),
            None => Ok(()),
        }
    }

    pub(crate) fn retire_focus_adjustments(&self) {
        if self.widget().is_destroyed() {
            self.inner.horizontal.take();
            self.inner.vertical.take();
        }
    }

    pub fn focus_hadjustment(&self) -> Option<Adjustment> {
        self.inner.horizontal.borrow().clone()
    }

    pub fn focus_vadjustment(&self) -> Option<Adjustment> {
        self.inner.vertical.borrow().clone()
    }

    pub fn set_focus_hadjustment(&self, adjustment: Option<Adjustment>) {
        let previous = self.inner.horizontal.replace(adjustment);
        drop(previous);
    }

    pub fn set_focus_vadjustment(&self, adjustment: Option<Adjustment>) {
        let previous = self.inner.vertical.replace(adjustment);
        drop(previous);
    }

    pub fn set_focus_chain(&self, chain: &[OwnedWidget]) {
        let chain = chain.iter().map(OwnedWidget::downgrade).collect();
        let previous = self.inner.focus_chain.replace(Some(chain));
        drop(previous);
    }

    pub fn focus_chain(&self) -> Option<Vec<OwnedWidget>> {
        self.inner.focus_chain.borrow().as_ref().map(|chain| {
            chain
                .iter()
                .filter_map(WeakOwnedWidget::upgrade)
                .filter(|child| !child.widget_state().is_destroyed())
                .collect()
        })
    }

    pub fn unset_focus_chain(&self) {
        let previous = self.inner.focus_chain.take();
        drop(previous);
    }

    /// gtk_container_focus over this component's children, internals included, in class order.
    pub fn focus(&self, direction: WidgetFocusDirection) -> Result<bool, ContainerError> {
        let children = self.capture_children(true)?;
        let children = children.iter().map(OwnedWidget::widget_state).collect();
        container_focus(&self.widget(), children, direction)
    }

    pub fn focus_next(&self, forward: bool) -> Result<bool, ContainerError> {
        self.focus(if forward {
            WidgetFocusDirection::TabForward
        } else {
            WidgetFocusDirection::TabBackward
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ContainerPropertyFlags {
    pub readable: bool,
    pub writable: bool,
    pub construct: bool,
    pub construct_only: bool,
}

impl ContainerPropertyFlags {
    pub const READ_WRITE: Self = Self {
        readable: true,
        writable: true,
        construct: false,
        construct_only: false,
    };
}

struct ContainerPropertySpecInner {
    name: String,
    value_type: ColumnType,
    default_value: ColumnValue,
    flags: ContainerPropertyFlags,
    installation: Cell<Option<(OwnerId, u32)>>,
}

/// Shared nominal child-property specification; an installation claims it once, and copied handles
/// keep the original owner and nonzero ID.
#[derive(Clone)]
pub struct ContainerPropertySpec(Rc<ContainerPropertySpecInner>);

impl ContainerPropertySpec {
    pub fn new(
        name: &str,
        value_type: ColumnType,
        default_value: ColumnValue,
        flags: ContainerPropertyFlags,
    ) -> Result<Self, ContainerError> {
        let name = container_property_name(name)?;
        if !value_type.accepts(&default_value) {
            return Err(ContainerError::InvalidProperty);
        }
        Ok(Self(Rc::new(ContainerPropertySpecInner {
            name,
            value_type,
            default_value,
            flags,
            installation: Cell::new(None),
        })))
    }

    pub fn name(&self) -> &str {
        &self.0.name
    }

    pub fn value_type(&self) -> &ColumnType {
        &self.0.value_type
    }

    pub fn flags(&self) -> ContainerPropertyFlags {
        self.0.flags
    }

    pub(crate) fn installation(&self) -> Option<(OwnerId, u32)> {
        self.0.installation.get()
    }

    pub fn default_value(&self) -> ColumnValue {
        self.0.default_value.clone()
    }
}

pub type ContainerNamedChildGetter = Rc<
    dyn Fn(
        &Container,
        &OwnedWidget,
        u32,
        &ContainerPropertySpec,
    ) -> Result<ColumnValue, ContainerError>,
>;
pub type ContainerNamedChildSetter = Rc<
    dyn Fn(
        &Container,
        &OwnedWidget,
        u32,
        &ContainerPropertySpec,
        &ColumnValue,
    ) -> Result<(), ContainerError>,
>;

struct ContainerClassMetadataInner {
    identity: OwnerId,
    parent: Option<ContainerClassMetadata>,
    getter: Option<ContainerNamedChildGetter>,
    setter: Option<ContainerNamedChildSetter>,
    properties: RefCell<BTreeMap<String, ContainerPropertySpec>>,
    frozen: Cell<bool>,
    handle_border_width: Cell<bool>,
}

/// Class-local registry with immutable parent links and owner-qualified read/write callbacks
/// consumed by real child get/set; metadata itself never supplies per-child value storage.
#[derive(Clone)]
pub struct ContainerClassMetadata(Rc<ContainerClassMetadataInner>);

impl ContainerClassMetadata {
    pub fn new(
        parent: Option<&Self>,
        getter: Option<ContainerNamedChildGetter>,
        setter: Option<ContainerNamedChildSetter>,
    ) -> Self {
        if let Some(parent) = parent {
            parent.0.frozen.set(true);
        }
        Self(Rc::new(ContainerClassMetadataInner {
            identity: OwnerId::new(),
            parent: parent.cloned(),
            getter: getter.or_else(|| parent.and_then(|parent| parent.0.getter.clone())),
            setter: setter.or_else(|| parent.and_then(|parent| parent.0.setter.clone())),
            properties: RefCell::new(BTreeMap::new()),
            frozen: Cell::new(false),
            handle_border_width: Cell::new(
                parent.is_some_and(|parent| parent.0.handle_border_width.get()),
            ),
        }))
    }

    pub(crate) fn identity(&self) -> OwnerId {
        self.0.identity
    }

    fn ancestry(&self) -> impl Iterator<Item = Self> {
        std::iter::successors(Some(self.clone()), |class| class.0.parent.clone())
    }

    pub fn install_child_property(
        &self,
        id: u32,
        specification: &ContainerPropertySpec,
    ) -> Result<(), ContainerError> {
        let flags = specification.flags();
        if self.0.frozen.get()
            || id == 0
            || specification.installation().is_some()
            || flags.construct
            || flags.construct_only
            || flags.readable && self.0.getter.is_none()
            || flags.writable && self.0.setter.is_none()
        {
            return Err(ContainerError::InvalidProperty);
        }
        let mut properties = self.0.properties.borrow_mut();
        if properties.contains_key(specification.name()) {
            return Err(ContainerError::DuplicateChildProperty);
        }
        specification
            .0
            .installation
            .set(Some((self.0.identity, id)));
        properties.insert(specification.name().to_owned(), specification.clone());
        Ok(())
    }

    /// Index zero must be absent and duplicates are skipped. A failure keeps the installed prefix,
    /// matching the source class operation.
    pub fn install_child_properties(
        &self,
        specifications: &[Option<ContainerPropertySpec>],
    ) -> Result<(), ContainerError> {
        if specifications.len() <= 1 || specifications[0].is_some() {
            return Err(ContainerError::InvalidProperty);
        }
        for (id, specification) in specifications.iter().enumerate().skip(1) {
            let specification = specification
                .as_ref()
                .ok_or(ContainerError::InvalidProperty)?;
            match self.install_child_property(id as u32, specification) {
                Ok(()) | Err(ContainerError::DuplicateChildProperty) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    pub fn find_child_property(
        &self,
        name: &str,
    ) -> Result<Option<ContainerPropertySpec>, ContainerError> {
        let name = container_property_name(name)?;
        Ok(self
            .ancestry()
            .find_map(|class| class.0.properties.borrow().get(&name).cloned()))
    }

    pub fn list_child_properties(&self) -> Vec<ContainerPropertySpec> {
        let mut properties = BTreeMap::new();
        for class in self.ancestry() {
            for (name, specification) in class.0.properties.borrow().iter() {
                properties
                    .entry(name.clone())
                    .or_insert_with(|| specification.clone());
            }
        }
        properties.into_values().collect()
    }

    fn property_owner(
        &self,
        specification: &ContainerPropertySpec,
    ) -> Result<(Self, u32), ContainerError> {
        let (owner, id) = specification
            .installation()
            .ok_or(ContainerError::InvalidProperty)?;
        self.ancestry()
            .find(|class| class.identity() == owner)
            .map(|class| (class, id))
            .ok_or(ContainerError::InvalidProperty)
    }

    pub fn handle_border_width(&self) -> Result<(), ContainerError> {
        if self.0.frozen.get() {
            return Err(ContainerError::InvalidProperty);
        }
        self.0.handle_border_width.set(true);
        Ok(())
    }
}

/// GParamSpec naming: a leading ASCII letter, then letters, digits, '-' or '_' (canonical '-').
pub(crate) fn container_property_name(name: &str) -> Result<String, ContainerError> {
    let mut bytes = name.bytes();
    if !bytes.next().is_some_and(|byte| byte.is_ascii_alphabetic())
        || !bytes.all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return Err(ContainerError::InvalidProperty);
    }
    Ok(name.replace('_', "-"))
}

impl Container {
    pub fn class_metadata(&self) -> ContainerClassMetadata {
        self.inner.metadata.clone()
    }

    fn named_child_spec(
        &self,
        child: &OwnedWidget,
        name: &str,
    ) -> Result<(ContainerPropertySpec, ContainerClassMetadata, u32), ContainerError> {
        self.ensure_child(child)?;
        let specification = self
            .inner
            .metadata
            .find_child_property(name)?
            .ok_or(ContainerError::InvalidProperty)?;
        let (owner, id) = self.inner.metadata.property_owner(&specification)?;
        Ok((specification, owner, id))
    }

    pub fn named_child_property(
        &self,
        child: &OwnedWidget,
        name: &str,
    ) -> Result<ColumnValue, ContainerError> {
        let (specification, owner, id) = self.named_child_spec(child, name)?;
        let getter = owner.0.getter.as_ref();
        let getter = getter
            .filter(|_| specification.flags().readable)
            .ok_or(ContainerError::InvalidProperty)?;
        let value = getter(self, child, id, &specification)?;
        if !specification.value_type().accepts(&value) {
            return Err(ContainerError::InvalidProperty);
        }
        Ok(value)
    }

    pub fn set_named_child_property(
        &self,
        child: &OwnedWidget,
        name: &str,
        value: ColumnValue,
    ) -> Result<(), ContainerError> {
        let (specification, owner, id) = self.named_child_spec(child, name)?;
        if !specification.flags().writable || !specification.value_type().accepts(&value) {
            return Err(ContainerError::InvalidProperty);
        }
        let setter = owner
            .0
            .setter
            .as_ref()
            .ok_or(ContainerError::InvalidProperty)?;
        setter(self, child, id, &specification, &value)?;
        child
            .widget_state()
            .child_notify(specification.name())
            .map(drop)
            .map_err(ContainerError::Widget)
    }

    pub(crate) fn automatic_border_width(&self) -> u16 {
        if self.inner.metadata.0.handle_border_width.get() {
            self.border_width()
        } else {
            0
        }
    }
}

fn layout_add(value: i32, delta: i32) -> Result<i32, WidgetLayoutError> {
    value
        .checked_add(delta)
        .ok_or(WidgetLayoutError::ArithmeticOverflow)
}

// Automatic container border adjustments precede the shared Widget rules. The Widget default
// hooks use these phases, so every container without its own border handling honors it.
pub(crate) fn adjust_container_size_request(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    request: WidgetAxisSize,
) -> Result<WidgetAxisSize, WidgetLayoutError> {
    let padding = i32::from(widget.layout_container_border_width()) * CONTAINER_BORDER_EDGES as i32;
    let request = WidgetAxisSize {
        minimum: layout_add(request.minimum, padding)?,
        natural: layout_add(request.natural, padding)?,
    };
    widget
        .layout_properties()
        .adjust_size_request(axis, request)
}

pub(crate) fn adjust_container_size_allocation(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    allocation: WidgetAxisAllocation,
) -> Result<WidgetAxisAllocation, WidgetLayoutError> {
    let border = i32::from(widget.layout_container_border_width());
    let padding = border * CONTAINER_BORDER_EDGES as i32;
    let allocation = WidgetAxisAllocation {
        request: WidgetAxisSize {
            minimum: layout_add(allocation.request.minimum, -padding)?,
            natural: layout_add(allocation.request.natural, -padding)?,
        },
        position: layout_add(allocation.position, border)?,
        size: layout_add(allocation.size, -padding)?,
    };
    widget
        .layout_properties()
        .adjust_size_allocation(axis, widget.direction(), allocation)
}

/// A child's cached gtk_widget_get_preferred_* request (class adjust included) minus its own
/// margins, for parents applying margins; size-group members answer their group request.
pub(crate) fn bordered_content_axis(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    for_size: i32,
) -> Result<WidgetAxisSize, crate::widget::WidgetClassError> {
    if let Some(grouped) = grouped_content(widget, axis, for_size)? {
        return Ok(grouped);
    }
    let request = widget.preferred_axis(axis, outer_constraint(widget, axis, for_size))?;
    Ok(without_margins(widget, axis, request))
}

pub(crate) fn bordered_content_height_and_baseline(
    widget: &WidgetState,
    width: i32,
) -> Result<(WidgetAxisSize, WidgetBaselines), crate::widget::WidgetClassError> {
    // Grouped requests carry no baseline.
    if let Some(grouped) = grouped_content(widget, WidgetLayoutAxis::Vertical, width)? {
        let none = WidgetBaselines {
            minimum: crate::widget_layout::NO_WIDGET_BASELINE,
            natural: crate::widget_layout::NO_WIDGET_BASELINE,
        };
        return Ok((grouped, none));
    }
    let vertical = WidgetLayoutAxis::Vertical;
    let (request, baselines) = widget
        .preferred_height_and_baseline_for_width(outer_constraint(widget, vertical, width))?;
    let top = i32::from(widget.layout_properties().margins().top);
    let shift = |baseline: i32| {
        if baseline >= 0 {
            (baseline - top).max(0)
        } else {
            baseline
        }
    };
    let baselines = WidgetBaselines {
        minimum: shift(baselines.minimum),
        natural: shift(baselines.natural),
    };
    Ok((without_margins(widget, vertical, request), baselines))
}

// A content constraint of the other axis grows by that axis' margins: the cached request takes
// the margin-inclusive extent and removes the margins itself.
fn outer_constraint(widget: &WidgetState, axis: WidgetLayoutAxis, for_size: i32) -> i32 {
    let other = match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    };
    if for_size < 0 {
        for_size
    } else {
        for_size
            .saturating_add(axis_margin_sum(widget, other))
            .max(0)
    }
}

fn without_margins(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    request: WidgetAxisSize,
) -> WidgetAxisSize {
    let margins = axis_margin_sum(widget, axis);
    WidgetAxisSize {
        minimum: request.minimum.saturating_sub(margins).max(0),
        natural: request.natural.saturating_sub(margins).max(0),
    }
}

fn axis_margin_sum(widget: &WidgetState, axis: WidgetLayoutAxis) -> i32 {
    let margins = widget.layout_properties().margins();
    match axis {
        WidgetLayoutAxis::Horizontal => i32::from(margins.left) + i32::from(margins.right),
        WidgetLayoutAxis::Vertical => i32::from(margins.top) + i32::from(margins.bottom),
    }
}

// The caller's constraint is a content extent of the other axis; the group request takes the
// margin-inclusive one, and the parent adds this widget's own margins back afterwards.
fn grouped_content(
    widget: &WidgetState,
    axis: WidgetLayoutAxis,
    for_size: i32,
) -> Result<Option<WidgetAxisSize>, crate::widget::WidgetClassError> {
    let constraint = outer_constraint(widget, axis, for_size);
    let Some(grouped) = widget.grouped_request(axis, constraint)? else {
        return Ok(None);
    };
    Ok(Some(without_margins(widget, axis, grouped)))
}

pub(crate) fn adjust_container_baseline_request(
    widget: &WidgetState,
    baselines: WidgetBaselines,
) -> Result<WidgetBaselines, WidgetLayoutError> {
    let border = i32::from(widget.layout_container_border_width());
    let baselines = WidgetBaselines {
        minimum: layout_add(baselines.minimum, border)?,
        natural: layout_add(baselines.natural, border)?,
    };
    widget
        .layout_properties()
        .adjust_baseline_request(baselines)
}

pub(crate) fn adjust_container_baseline_allocation(
    widget: &WidgetState,
    baseline: i32,
) -> Result<i32, WidgetLayoutError> {
    let baseline = if baseline >= 0 {
        layout_add(baseline, -i32::from(widget.layout_container_border_width()))?
    } else {
        baseline
    };
    widget
        .layout_properties()
        .adjust_baseline_allocation(baseline)
}

impl Container {
    /// None selects explicit Widget drawing; a supplied native window filters propagation to the
    /// window containing the child. Coordinates stay logical; native reads precede draw callbacks.
    pub fn propagate_draw(
        &self,
        child: &OwnedWidget,
        context: &crate::widget::WidgetDrawContext,
        drawing_window: Option<&crate::gdk_window::GdkWindow>,
    ) -> Result<(), ContainerDrawFailure> {
        self.ensure_child(child)
            .map_err(|error| ContainerDrawFailure::Container(Box::new(error)))?;
        propagate_child_draw(&self.widget(), child, context, drawing_window)
    }
}

/// gtk_container_propagate_draw for a concrete bin that claims its child directly (HandleBox):
/// the frame's own window selects the child, as Container::propagate_draw does.
pub(crate) fn propagate_bin_draw(
    parent: &WidgetState,
    child: &OwnedWidget,
    context: &crate::widget::WidgetDrawContext,
) -> Result<(), ContainerDrawFailure> {
    propagate_child_draw(parent, child, context, None)
}

fn native_failure(error: crate::gdk_window::GdkWindowError) -> ContainerDrawFailure {
    ContainerDrawFailure::Native(Box::new(error))
}

fn worker_failure(error: crate::x11_worker::X11WorkerError) -> ContainerDrawFailure {
    native_failure(crate::gdk_window::GdkWindowError::Worker(error))
}

fn propagate_child_draw(
    parent: &WidgetState,
    child: &OwnedWidget,
    context: &crate::widget::WidgetDrawContext,
    drawing_window: Option<&crate::gdk_window::GdkWindow>,
) -> Result<(), ContainerDrawFailure> {
    let frame_window = context
        .target_window()
        .map_err(ContainerDrawFailure::Widget)?;
    if let (Some(frame), Some(selected)) = (&frame_window, drawing_window) {
        if !same_container_draw_window(frame, selected) {
            return Err(ContainerDrawFailure::Stale);
        }
    }
    let drawing_window = frame_window.as_ref().or(drawing_window);
    let widget = child.widget_state();
    if !widget.is_drawable() {
        return Ok(());
    }
    if !widget
        .container_parent()
        .is_some_and(|now| now.shares_state_with(parent))
    {
        return Err(ContainerDrawFailure::Widget(WidgetError::ParentMismatch));
    }
    if drawing_window.is_none() && parent.get_window().is_none() {
        return draw_raster_child(&widget, context);
    }
    let parent_window = parent
        .get_window()
        .ok_or(ContainerDrawFailure::MissingWindow)?;
    let child_window = widget
        .get_window()
        .ok_or(ContainerDrawFailure::MissingWindow)?;
    let scale = parent_window.get_scale_factor();
    if child_window.get_scale_factor() != scale {
        return Err(ContainerDrawFailure::ScaleMismatch);
    }
    let has_window = widget.get_has_window();
    // Windowless children share the parent's coordinates. No native ancestry
    // query is needed, but draws for a different native target still skip them.
    let observed = if !has_window && parent_window.shares_object_with(&child_window) {
        if drawing_window.is_some_and(|target| !same_container_draw_window(target, &child_window)) {
            return Ok(());
        }
        Some(([0, 0], true))
    } else {
        parent_window
            .native_display()
            .worker()
            .wait_native(container_native_draw_offset(
                &parent_window,
                &child_window,
                has_window,
                drawing_window,
            ))
            .map_err(worker_failure)??
    };
    let Some((offset, common_window)) = observed else {
        return Ok(());
    };
    let parent_allocation = parent.allocation();
    let child_allocation = widget.allocation();
    let mut canvas = if common_window && !parent.get_has_window() {
        (0, 0)
    } else {
        (
            i64::from(parent_allocation.x),
            i64::from(parent_allocation.y),
        )
    };
    if has_window {
        canvas.0 -= i64::from(child_allocation.x);
        canvas.1 -= i64::from(child_allocation.y);
    }
    // Keep the native displacement in device pixels: rounding it back to
    // logical integers would shift windows at fractional output ratios.
    let translated = context
        .translated_native(offset[0], offset[1], scale)
        .and_then(|context| context.translated(canvas.0, canvas.1))
        .map_err(ContainerDrawFailure::Geometry)?;
    draw_raster_child(&widget, &translated)
}

fn draw_raster_child(
    widget: &WidgetState,
    context: &crate::widget::WidgetDrawContext,
) -> Result<(), ContainerDrawFailure> {
    let clip = widget.clip();
    let extent =
        |value: i32| u32::try_from(value).map_err(|_| ContainerDrawFailure::CoordinateRange);
    let clip = PixelRect::new(
        i64::from(clip.x),
        i64::from(clip.y),
        extent(clip.width)?,
        extent(clip.height)?,
    )
    .map_err(ContainerDrawFailure::Geometry)?;
    let Some(clip) = context.clip.intersection(clip) else {
        return Ok(());
    };
    let mut clipped = context.clone();
    clipped.clip = clip;
    widget
        .draw_checked(&clipped)
        .map_err(|error| ContainerDrawFailure::Source(Box::new(error)))?;
    Ok(())
}

// Draws the internal-inclusive children with windowless children above native windows, and
// native children in their server stacking order; a raster tree draws them in forall order.
pub(crate) fn draw_container_children(
    draw: &crate::widget::WidgetDraw,
) -> Result<bool, crate::widget::WidgetClassError> {
    let result = (|| -> Result<(), ContainerDrawFailure> {
        let owner = draw
            .widget
            .capture_owning_body()
            .map_err(ContainerDrawFailure::Widget)?;
        let children = owner.all_children().map_err(ContainerDrawFailure::Widget)?;
        if !children
            .iter()
            .any(|child| child.widget_state().is_drawable())
        {
            return Ok(());
        }
        let drawing_window = draw
            .context
            .target_window()
            .map_err(ContainerDrawFailure::Widget)?;
        let Some(window) = draw.widget.get_window() else {
            if drawing_window.is_some() {
                return Err(ContainerDrawFailure::MissingWindow);
            }
            for child in &children {
                let widget = child.widget_state();
                if widget.is_drawable() {
                    draw_raster_child(&widget, &draw.context)?;
                }
            }
            return Ok(());
        };
        let mut order = Vec::with_capacity(children.len());
        let mut stacked = false;
        for child in children {
            let widget = child.widget_state();
            if !widget.is_drawable() {
                continue;
            }
            let native = widget
                .get_window()
                .ok_or(ContainerDrawFailure::MissingWindow)?;
            let depth = if same_container_draw_window(&native, &window) {
                i32::MAX
            } else {
                stacked = true;
                let siblings = window
                    .native_display()
                    .worker()
                    .wait_native(async {
                        let parent = native.get_parent().await?;
                        match parent.and_then(|parent| parent.as_window()) {
                            Some(parent) => parent.get_children().await,
                            None => Ok(Vec::new()),
                        }
                    })
                    .map_err(worker_failure)?
                    .map_err(native_failure)?;
                siblings
                    .iter()
                    .position(|other| same_container_draw_window(other, &native))
                    .map_or(-1, |index| index as i32)
            };
            order.push((child, depth));
        }
        if stacked {
            order.sort_by(|left, right| right.1.cmp(&left.1));
        }
        for (child, _) in order {
            propagate_child_draw(&draw.widget, &child, &draw.context, drawing_window.as_ref())?;
        }
        Ok(())
    })();
    result
        .map(|()| false)
        .map_err(|error| crate::widget::WidgetClassError::ContainerDraw(Box::new(error)))
}

fn same_container_draw_window(
    left: &crate::gdk_window::GdkWindow,
    right: &crate::gdk_window::GdkWindow,
) -> bool {
    left.native_window() == right.native_window()
        && left.get_display() == right.get_display()
        && left
            .native_display()
            .worker()
            .shares_connection_with(&right.native_display().worker())
}

// Returns the child-to-parent native offset in device pixels and whether the parent window was
// reached, or None when the child lives outside the selected drawing window.
async fn container_native_draw_offset(
    parent: &crate::gdk_window::GdkWindow,
    child: &crate::gdk_window::GdkWindow,
    child_has_window: bool,
    drawing_window: Option<&crate::gdk_window::GdkWindow>,
) -> Result<Option<([i64; 2], bool)>, ContainerDrawFailure> {
    let in_window = if child_has_window {
        child.get_parent().await.map_err(native_failure)?
    } else {
        Some(crate::gdk_window::GdkWindowParent::Window(child.clone()))
    };
    let in_window = in_window.ok_or(ContainerDrawFailure::MissingWindow)?;
    if drawing_window.is_some_and(|window| {
        in_window.native_id() != window.native_window().id()
            || in_window.get_display() != window.get_display()
    }) {
        return Ok(None);
    }
    let offset = child
        .drawing_offset_to(parent)
        .await
        .map_err(native_failure)?;
    Ok(Some((offset.unwrap_or([0, 0]), offset.is_some())))
}

fn class_drawing(error: impl std::error::Error + 'static) -> crate::widget::WidgetClassError {
    crate::widget::WidgetClassError::Drawing(Box::new(error))
}

fn widget_css_style(
    widget: &WidgetState,
) -> Result<crate::css::CssComputedStyle, crate::widget::WidgetClassError> {
    let style_error = |error: crate::widget::WidgetStyleError| {
        crate::widget::WidgetClassError::Style(Box::new(error))
    };
    let context = widget.get_style_context().map_err(style_error)?;
    let capture = context
        .capture()
        .map_err(|error| style_error(error.into()))?;
    Ok(capture.computed())
}

// GTK gadgets round CSS lengths below one pixel up and larger lengths down.
fn css_length(value: f64) -> Result<i32, crate::widget::WidgetClassError> {
    if !value.is_finite() || value < 0.0 || value > f64::from(i32::MAX) {
        return Err(crate::widget::WidgetClassError::InvalidRequest);
    }
    Ok(if value < 1.0 {
        value.ceil()
    } else {
        value.floor()
    } as i32)
}

/// GTK3 CSS gadget box of a widget's own node: margin, border and padding per edge plus the CSS
/// minimum content sizes, which gadgets add around measured content and remove on allocation.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct CssBoxExtents {
    pub(crate) left: i32,
    pub(crate) right: i32,
    pub(crate) top: i32,
    pub(crate) bottom: i32,
    pub(crate) min_width: i32,
    pub(crate) min_height: i32,
}

impl CssBoxExtents {
    pub(crate) fn of(widget: &WidgetState) -> Result<Self, crate::widget::WidgetClassError> {
        Self::of_style(&widget_css_style(widget)?)
    }

    /// Extents of any computed node style, such as a widget's private sub-node.
    pub(crate) fn of_style(
        style: &crate::css::CssComputedStyle,
    ) -> Result<Self, crate::widget::WidgetClassError> {
        let length = |value: u32| {
            i32::try_from(value).map_err(|_| crate::widget::WidgetClassError::InvalidRequest)
        };
        let edge = |margin: i32, border: f64, padding: u32| {
            margin
                .checked_add(css_length(border)?)
                .and_then(|sum| sum.checked_add(length(padding).ok()?))
                .ok_or(crate::widget::WidgetClassError::InvalidRequest)
        };
        let (margin, padding, border) = (style.margin, style.padding, style.border_widths);
        Ok(Self {
            left: edge(margin.left, border.left, padding.left)?,
            right: edge(margin.right, border.right, padding.right)?,
            top: edge(margin.top, border.top, padding.top)?,
            bottom: edge(margin.bottom, border.bottom, padding.bottom)?,
            min_width: length(style.minimum_width)?,
            min_height: length(style.minimum_height)?,
        })
    }

    fn extra(&self, axis: WidgetLayoutAxis) -> i32 {
        match axis {
            WidgetLayoutAxis::Horizontal => self.left.saturating_add(self.right),
            WidgetLayoutAxis::Vertical => self.top.saturating_add(self.bottom),
        }
    }

    /// Content constraint for a for-size given on axis; -1 stays unconstrained.
    pub(crate) fn content_constraint(&self, axis: WidgetLayoutAxis, for_size: i32) -> i32 {
        if for_size < 0 {
            for_size
        } else {
            (for_size - self.extra(axis)).max(0)
        }
    }

    /// Outer request: content raised to the CSS minimum, plus the box extents.
    pub(crate) fn request(
        &self,
        axis: WidgetLayoutAxis,
        content: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, crate::widget::WidgetClassError> {
        let minimum = match axis {
            WidgetLayoutAxis::Horizontal => self.min_width,
            WidgetLayoutAxis::Vertical => self.min_height,
        };
        let outer = |value: i32| {
            value
                .max(minimum)
                .checked_add(self.extra(axis))
                .ok_or(crate::widget::WidgetClassError::InvalidRequest)
        };
        Ok(WidgetAxisSize {
            minimum: outer(content.minimum)?,
            natural: outer(content.natural)?,
        })
    }

    /// Outer baseline of a content baseline; -1 stays unset.
    pub(crate) fn outer_baseline(&self, baseline: i32) -> i32 {
        if baseline < 0 {
            baseline
        } else {
            baseline.saturating_add(self.top)
        }
    }

    /// Content baseline of an allocated outer baseline; -1 stays unset.
    pub(crate) fn content_baseline(&self, baseline: i32) -> i32 {
        if baseline < 0 {
            baseline
        } else {
            (baseline - self.top).max(0)
        }
    }

    /// Content rectangle of an allocation; extents larger than the allocation leave zero size.
    pub(crate) fn content_box(&self, allocation: GdkRectangle) -> GdkRectangle {
        GdkRectangle {
            x: allocation.x.saturating_add(self.left),
            y: allocation.y.saturating_add(self.top),
            width: (allocation.width - self.extra(WidgetLayoutAxis::Horizontal)).max(0),
            height: (allocation.height - self.extra(WidgetLayoutAxis::Vertical)).max(0),
        }
    }
}

/// Paints a node's CSS background, gradient and uniform border inside its margin box, as gadgets
/// do before content; transparent boxes paint nothing, nonuniform borders refuse.
pub(crate) fn draw_css_box(
    widget: &WidgetState,
    context: &crate::widget::WidgetDrawContext,
    allocation: GdkRectangle,
) -> Result<(), crate::widget::WidgetClassError> {
    draw_css_style_box(widget_css_style(widget)?, context, allocation)
}

/// draw_css_box for any computed node style, such as a widget's private sub-node.
pub(crate) fn draw_css_style_box(
    style: crate::css::CssComputedStyle,
    context: &crate::widget::WidgetDrawContext,
    allocation: GdkRectangle,
) -> Result<(), crate::widget::WidgetClassError> {
    use crate::vector_path::FlattenOptions;
    use crate::vector_render::{VectorClipRect, VectorPaint, VectorPaintFill};
    let margin = style.margin;
    let width = i64::from(allocation.width) - i64::from(margin.left) - i64::from(margin.right);
    let height = i64::from(allocation.height) - i64::from(margin.top) - i64::from(margin.bottom);
    let border_visible = style.border_width != 0 && style.border.alpha() > 0.0;
    if width <= 0
        || height <= 0
        || (style.background.alpha() <= 0.0 && style.background_image.is_none() && !border_visible)
    {
        return Ok(());
    }
    let (width, height) = (width as u32, height as u32);
    let bounds = PixelRect::new(
        i64::from(allocation.x) + i64::from(margin.left),
        i64::from(allocation.y) + i64::from(margin.top),
        width,
        height,
    )
    .map_err(class_drawing)?;
    if bounds.intersection(context.clip).is_none() {
        return Ok(());
    }
    style.check_uniform_border_paint().map_err(class_drawing)?;
    if !style.border_radii.is_right_angled() {
        let fills = crate::scale::ScalePainter::rounded_fills(
            &style,
            bounds,
            context.clip,
            style.border_width,
        )
        .map_err(class_drawing)?;
        return context.paint_vector_paints(&fills).map_err(class_drawing);
    }
    if !border_visible && context.paint_opaque_background(bounds, &style)? {
        return Ok(());
    }
    let clip = VectorClipRect::from_rect(bounds).map_err(class_drawing)?;
    let mut paints = style
        .background_fills(bounds, Some(clip))
        .map_err(class_drawing)?;
    let mut add = |rect: PixelRect, paint: VectorPaint| {
        if rect.is_empty() {
            return Ok(());
        }
        let fill =
            crate::widget_paint::rectangle_fill(rect, style.background, FlattenOptions::default())
                .map_err(class_drawing)?;
        let mut fill = VectorPaintFill::from(fill);
        fill.paint = paint;
        paints.push(fill.with_clip(clip));
        Ok::<(), crate::widget::WidgetClassError>(())
    };
    let border = style
        .border_width
        .min(width / CONTAINER_BORDER_EDGES)
        .min(height / CONTAINER_BORDER_EDGES);
    if border_visible && border != 0 {
        let (x, y) = (bounds.x(), bounds.y());
        let (inner_y, inner_height) = (
            y + i64::from(border),
            height - border * CONTAINER_BORDER_EDGES,
        );
        let strips = [
            PixelRect::new(x, y, width, border),
            PixelRect::new(x, bounds.bottom() - i64::from(border), width, border),
            PixelRect::new(x, inner_y, border, inner_height),
            PixelRect::new(
                bounds.right() - i64::from(border),
                inner_y,
                border,
                inner_height,
            ),
        ];
        for strip in strips {
            add(
                strip.map_err(class_drawing)?,
                VectorPaint::Solid(style.border),
            )?;
        }
    }
    context.paint_vector_paints(&paints).map_err(class_drawing)
}

// GTK renders dotted outlines as square dots and dashed outlines as dashes three widths long.
const CSS_DASH_WIDTHS: f64 = 3.0;

/// gtk_render_focus for a gadget: the node's CSS outline around its border box, grown by the
/// outline offset; dashed and dotted outlines become dash and gap runs along each edge.
pub(crate) fn draw_css_outline(
    style: &crate::css::CssComputedStyle,
    context: &crate::widget::WidgetDrawContext,
    allocation: GdkRectangle,
) -> Result<(), crate::widget::WidgetClassError> {
    use crate::css::CssBorderStyle;
    use crate::vector_path::FlattenOptions;
    use crate::vector_render::VectorClippedFill;
    let outline = style.outline;
    if outline.width <= 0.0
        || !outline.width.is_finite()
        || !outline.offset.is_finite()
        || matches!(outline.style, CssBorderStyle::None | CssBorderStyle::Hidden)
        || outline.color.alpha() <= 0.0
    {
        return Ok(());
    }
    let margin = style.margin;
    let grow = outline.offset + outline.width;
    let left = f64::from(allocation.x) + f64::from(margin.left) - grow;
    let top = f64::from(allocation.y) + f64::from(margin.top) - grow;
    let right =
        f64::from(allocation.x) + f64::from(allocation.width) - f64::from(margin.right) + grow;
    let bottom =
        f64::from(allocation.y) + f64::from(allocation.height) - f64::from(margin.bottom) + grow;
    let width = outline.width;
    if right - left <= 2.0 * width || bottom - top <= 2.0 * width {
        return Ok(());
    }
    let dash = match outline.style {
        CssBorderStyle::Dotted => Some(width),
        CssBorderStyle::Dashed => Some(width * CSS_DASH_WIDTHS),
        _ => None,
    };
    // Each edge is a run from start to end along one axis at a fixed cross position.
    let edges = [
        (true, left, right, top),
        (true, left, right, bottom - width),
        (false, top + width, bottom - width, left),
        (false, top + width, bottom - width, right - width),
    ];
    let mut fills = Vec::new();
    for (horizontal, start, end, cross) in edges {
        let step = dash.unwrap_or(end - start);
        let mut position = start;
        while position < end {
            let length = step.min(end - position);
            let (x, y, w, h) = if horizontal {
                (position, cross, length, width)
            } else {
                (cross, position, width, length)
            };
            let rect = PixelRect::new(
                x.round() as i64,
                y.round() as i64,
                w.round().max(1.0) as u32,
                h.round().max(1.0) as u32,
            )
            .map_err(class_drawing)?;
            let fill =
                crate::widget_paint::rectangle_fill(rect, outline.color, FlattenOptions::default())
                    .map_err(class_drawing)?;
            fills.push(VectorClippedFill { fill, clip: None });
            position += step * if dash.is_some() { 2.0 } else { 1.0 };
        }
    }
    context.paint_vector_fills(&fills).map_err(class_drawing)
}

/// Creates a native child of parent for widget at logical geometry, selecting the widget's
/// events plus extra, and registers it so its events reach the widget.
pub(crate) fn create_widget_child_window(
    widget: &WidgetState,
    parent: &crate::gdk_window::GdkWindow,
    geometry: GdkRectangle,
    extra: crate::gdk_event::GdkEventMask,
    input_only: bool,
) -> Result<crate::gdk_window::GdkWindow, crate::widget::WidgetNativeError> {
    use crate::gdk_window::GdkWindowError;
    let events = widget.get_events().union(extra);
    let backend = parent.native_display();
    let created = backend
        .worker()
        .wait_native(backend.create_child_logical(parent, geometry, events, input_only))
        .map_err(GdkWindowError::Worker)??;
    widget.register_window(created.window.clone())?;
    Ok(created.window)
}

/// Realizes a windowed widget: its own InputOutput child of the parent window at its allocation
/// becomes the widget window, as GTK windowed realize implementations create it.
pub(crate) fn realize_own_window(
    widget: &WidgetState,
    extra: crate::gdk_event::GdkEventMask,
) -> Result<crate::gdk_window::GdkWindow, crate::widget::WidgetNativeError> {
    use crate::widget::WidgetNativeError;
    widget.ensure_live()?;
    if widget.get_realized() {
        return Err(WidgetNativeError::AlreadyRealized);
    }
    if !widget.get_has_window() {
        return Err(WidgetNativeError::WrongWindow);
    }
    let parent = widget
        .get_parent_window()?
        .ok_or(WidgetNativeError::MissingWindow)?;
    let window = create_widget_child_window(widget, &parent, widget.allocation(), extra, false)?;
    let committed = widget
        .set_realized(true)
        .and_then(|()| widget.set_window(Some(window.clone())));
    if let Err(error) = committed {
        let _ = widget.unregister_window(&window);
        let _ = widget.set_window(None);
        let _ = widget.set_realized(false);
        return Err(error);
    }
    Ok(window)
}

/// Unregisters and destroys a secondary native window a widget created.
pub(crate) async fn destroy_widget_child_window(
    widget: &WidgetState,
    window: &crate::gdk_window::GdkWindow,
) -> Result<Option<crate::x11::X11Request>, crate::widget::WidgetNativeError> {
    if widget.owns_registered_window(window) {
        widget.unregister_window(window)?;
    }
    Ok(window.destroy().await?)
}

/// Waits for one native window operation on its display worker.
pub(crate) fn wait_window<T>(
    window: &crate::gdk_window::GdkWindow,
    operation: impl std::future::Future<Output = Result<T, crate::gdk_window::GdkWindowError>>,
) -> Result<T, crate::widget::WidgetNativeError> {
    Ok(window
        .native_display()
        .worker()
        .wait_native(operation)
        .map_err(crate::gdk_window::GdkWindowError::Worker)??)
}

/// Delivers the synthetic configure event GTK windowed widgets send after resizing their
/// window: the widget allocation on its window, through the widget event signals.
pub(crate) fn send_configure(
    widget: &WidgetState,
    window: &crate::gdk_window::GdkWindow,
) -> Result<bool, crate::widget::WidgetNativeError> {
    let event = crate::gdk_event::GdkEvent::native_configure(window, widget.allocation())?;
    Ok(widget.emit_event(&event, true))
}
