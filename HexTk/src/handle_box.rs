//! Module: hex_toolkit.handle_box
//! Purpose: Own a detachable bin with GTK's drag handle, floating toolbar window and snapping.
//! Created: 2026-10-27
//! Architecture: A windowed WidgetClass measures, allocates, realizes and draws as gtkhandlebox.c:
//! the child lives in a bin GdkWindow that is reparented between the widget window and a
//! floating toolbar toplevel while its logical parent stays the HandleBox. The bin selects the
//! handle's button events; a drag grabs the pointer on a root InputOnly window (GtkInvisible's
//! role), registered with the event runtime with the bin and float, and snaps back to the dock.
//! Provenance: GTK 3.24.52 gtkhandlebox.c, GTK contributors, LGPL-2.0-or-later.

use crate::frame::FrameShadowType;
use crate::gdk_device::{GdkDevice, GdkDeviceGrabRequest, GdkDeviceWindow, GdkGrabStatus};
use crate::gdk_event::{GdkEventMask, GdkEventType};
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, LogicalRect, PixelRect};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetDrawContext, WidgetError,
    WidgetEvent, WidgetNativeClassFuture, WidgetNativeError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutDirection, WidgetRequestMode};
use crate::widget_object::{
    OwnedWidget, WidgetChildAdditionError, WidgetChildRemovalError, WidgetObject,
};
use crate::x11::X11Request;
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

/// DRAG_HANDLE_SIZE: the handle strip's thickness in pixels.
pub const HANDLE_BOX_HANDLE_SIZE: i32 = 10;
/// TOLERANCE: how close the float's snap edge must come to the dock to reattach.
pub const HANDLE_BOX_SNAP_TOLERANCE: i32 = 5;
/// CHILDLESS_SIZE: the extra request of an empty attached box on each axis.
const HANDLE_BOX_CHILDLESS_SIZE: i32 = 25;
const PRIMARY_POINTER_BUTTON: u32 = 1;
const DOCK_STYLE_CLASS: &str = "dock";
/// The X cursor-font index of GDK_FLEUR, shown while dragging.
const FLEUR_CURSOR: i32 = 52;
const GDK_CURRENT_TIME: u32 = 0;
/// GtkInvisible's InputOnly window geometry: off screen and ten pixels square.
const GRAB_WINDOW_ORIGIN: i32 = -100;
const GRAB_WINDOW_SIZE: i32 = 10;
const HANDLE_BOX_DRAG_EVENTS: GdkEventMask = GdkEventMask::BUTTON1_MOTION
    .union(GdkEventMask::POINTER_MOTION_HINT)
    .union(GdkEventMask::BUTTON_RELEASE);
/// gtk_handle_box_realize's bin window mask over the widget's events: the handle's presses.
const HANDLE_BOX_BIN_EVENTS: GdkEventMask = GdkEventMask::EXPOSURE
    .union(GdkEventMask::BUTTON1_MOTION)
    .union(GdkEventMask::POINTER_MOTION_HINT)
    .union(GdkEventMask::BUTTON_PRESS)
    .union(GdkEventMask::BUTTON_RELEASE);
/// gtk_handle_box_realize's float window mask over the widget's events.
const HANDLE_BOX_FLOAT_EVENTS: GdkEventMask = GdkEventMask::KEY_PRESS
    .union(GdkEventMask::ENTER_NOTIFY)
    .union(GdkEventMask::LEAVE_NOTIFY)
    .union(GdkEventMask::FOCUS_CHANGE)
    .union(GdkEventMask::STRUCTURE);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandleBoxPosition {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandleBoxProperty {
    ChildDetached,
    HandlePosition,
    ShadowType,
    SnapEdge,
    SnapEdgeSet,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HandleBoxValue {
    Boolean(bool),
    Position(HandleBoxPosition),
    Shadow(FrameShadowType),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HandleBoxNotification {
    pub property: HandleBoxProperty,
    pub value: HandleBoxValue,
}

/// Run-first class dispatch precedes ordinary signal observers.
#[derive(Clone)]
pub struct HandleBoxChildEvent {
    pub child: OwnedWidget,
}

#[derive(Debug)]
pub enum HandleBoxError {
    Widget(WidgetError),
    Parent(WidgetParentError),
    Native(WidgetNativeError),
    Class(WidgetClassError),
    Grab(crate::gdk_device::GdkDeviceError),
    Runtime(crate::context::EventRuntimeError),
    Occupied,
    MissingChild,
    ReadOnlyProperty,
    WrongProperty,
}

impl std::fmt::Display for HandleBoxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "HandleBox: {self:?}")
    }
}

impl std::error::Error for HandleBoxError {}

impl From<WidgetError> for HandleBoxError {
    fn from(value: WidgetError) -> Self {
        Self::Widget(value)
    }
}

impl From<WidgetParentError> for HandleBoxError {
    fn from(value: WidgetParentError) -> Self {
        Self::Parent(value)
    }
}

impl From<WidgetNativeError> for HandleBoxError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(value)
    }
}

impl From<GdkWindowError> for HandleBoxError {
    fn from(value: GdkWindowError) -> Self {
        Self::Native(value.into())
    }
}

impl From<WidgetClassError> for HandleBoxError {
    fn from(value: WidgetClassError) -> Self {
        Self::Class(value)
    }
}

pub trait HandleBoxClass {
    fn child_attached(&self, _owner: &HandleBox, _event: &HandleBoxChildEvent) {}

    fn child_detached(&self, _owner: &HandleBox, _event: &HandleBoxChildEvent) {}
}

struct DefaultHandleBoxClass;

impl HandleBoxClass for DefaultHandleBoxClass {}

/// GtkHandleBoxPrivate. Root coordinates: orig is the press point, float_allocation the bin origin
/// relative to it plus bin size, attach_allocation the widget window (-1, -1, 0, 0 if unviewable).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct HandleBoxState {
    handle_position: HandleBoxPosition,
    shadow_type: FrameShadowType,
    snap_edge: Option<HandleBoxPosition>,
    child_detached: bool,
    float_window_mapped: bool,
    in_drag: bool,
    shrink_on_detach: bool,
    orig: (i32, i32),
    float_allocation: GdkRectangle,
    attach_allocation: GdkRectangle,
    bin_size: (i32, i32),
    float_size: (i32, i32),
}

const EMPTY_RECTANGLE: GdkRectangle = GdkRectangle {
    x: 0,
    y: 0,
    width: 0,
    height: 0,
};

struct Child {
    object: OwnedWidget,
    handler: HandlerId,
}

/// Realized native windows: the bin inside the widget window or the float, the floating toolbar
/// toplevel and the root InputOnly grab window. Dropping them destroys what is still live.
struct HandleBoxWindows {
    bin: GdkWindow,
    float: GdkWindow,
    grab: GdkWindow,
    events: Option<crate::context::WeakEventRuntime>,
}

impl Drop for HandleBoxWindows {
    fn drop(&mut self) {
        if let Some(events) = self.events.take().and_then(|events| events.upgrade()) {
            for window in [&self.bin, &self.float, &self.grab] {
                if let Ok(device) = device_window(window) {
                    events.unregister_window(&device);
                }
            }
        }
        for window in [&self.grab, &self.float, &self.bin] {
            if !window.is_destroyed() {
                let _ = window.destroy_queued();
            }
        }
    }
}

// Windows created during a failed realization are destroyed again.
struct PendingWindows(Vec<GdkWindow>);

impl Drop for PendingWindows {
    fn drop(&mut self) {
        for window in self.0.drain(..).rev() {
            let _ = window.destroy_queued();
        }
    }
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    state: Cell<HandleBoxState>,
    child: RefCell<Option<Child>>,
    native: RefCell<Option<HandleBoxWindows>>,
    grab_device: RefCell<Option<GdkDevice>>,
    base_handler: Cell<Option<HandlerId>>,
    class: Rc<dyn HandleBoxClass>,
    class_error: RefCell<Option<HandleBoxError>>,
    attached: Signal<HandleBoxChildEvent>,
    detached: Signal<HandleBoxChildEvent>,
    notify: Signal<HandleBoxNotification>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(child) = self.child.get_mut().take() {
            let widget = child.object.widget_state();
            widget.disconnect_changed(child.handler);
            widget.release_container_parent(self.owner);
            widget.destroy();
        }
    }
}

#[derive(Clone)]
pub struct HandleBox(Rc<Inner>);

#[derive(Clone)]
pub struct WeakHandleBox(Weak<Inner>);

impl WeakHandleBox {
    pub fn upgrade(&self) -> Option<HandleBox> {
        self.0.upgrade().map(HandleBox)
    }
}

impl WidgetObject for HandleBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn add_child(&self, child: &OwnedWidget) -> Result<(), WidgetChildAdditionError> {
        self.add(child).map_err(WidgetChildAdditionError::class)
    }

    fn remove_child(&self, child: &OwnedWidget) -> Result<(), WidgetChildRemovalError> {
        self.remove(child).map_err(|error| match error {
            HandleBoxError::MissingChild => WidgetChildRemovalError::NotChild,
            error => WidgetChildRemovalError::class(error),
        })
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.child().into_iter().collect())
    }
}

struct HandleBoxWidgetClass(Weak<Inner>);

impl HandleBoxWidgetClass {
    fn owner(&self) -> Option<HandleBox> {
        self.0.upgrade().map(HandleBox)
    }

    fn native_owner(&self) -> Result<HandleBox, WidgetNativeError> {
        self.owner().ok_or(WidgetNativeError::StaleOperation)
    }

    // Requests are constant: minimum and natural are the GtkRequisition on each axis.
    fn measure(&self, horizontal: bool) -> WidgetAxisSize {
        let Some(owner) = self.owner() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        match owner.size_request() {
            Ok((width, height)) => {
                let size = if horizontal { width } else { height };
                WidgetAxisSize {
                    minimum: size,
                    natural: size,
                }
            }
            Err(error) => {
                owner.store_error(error);
                WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                }
            }
        }
    }
}

impl WidgetClass for HandleBoxWidgetClass {
    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.native_owner()?.realize_native()
    }

    fn map<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.map_native().await })
    }

    fn unmap<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.unmap_native().await })
    }

    fn unrealize<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.native_owner()?.unrealize_native().await })
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(true)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> WidgetAxisSize {
        self.measure(false)
    }

    fn get_preferred_width_for_height(&self, _widget: &WidgetState, _: i32) -> WidgetAxisSize {
        self.measure(true)
    }

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, _: i32) -> WidgetAxisSize {
        self.measure(false)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        if !widget.shares_state_with(&owner.widget()) {
            return Err(WidgetClassError::InvalidRequest);
        }
        owner.size_allocate_class(allocation)
    }

    fn draw(&self, draw: &WidgetDraw) -> bool {
        if let Some(owner) = self.owner() {
            if let Err(error) = owner.draw_class(&draw.context) {
                owner.store_error(error.into());
            }
        }
        false
    }

    fn button_press_event(&self, event: &WidgetEvent) -> bool {
        let Some(owner) = self.owner() else {
            return false;
        };
        match owner.button_press(event) {
            Ok(true) => true,
            Ok(false) => event.widget.button_event_default(event),
            Err(error) => {
                owner.store_error(error);
                true
            }
        }
    }

    fn button_release_event(&self, event: &WidgetEvent) -> bool {
        let Some(owner) = self.owner() else {
            return false;
        };
        let is_primary = event.event.get_button() == Some(PRIMARY_POINTER_BUTTON);
        if owner.0.state.get().in_drag && is_primary {
            owner.end_drag(event.event.get_time());
            return true;
        }
        event.widget.button_event_default(event)
    }

    fn motion_notify_event(&self, event: &WidgetEvent) -> bool {
        let Some(owner) = self.owner() else {
            return false;
        };
        match owner.drag_motion() {
            Ok(true) => true,
            Ok(false) => event.widget.button_event_default(event),
            Err(error) => {
                owner.store_error(error);
                true
            }
        }
    }

    // A WM delete on the float window reattaches the child instead of closing anything.
    fn delete_event(&self, event: &WidgetEvent) -> bool {
        let Some(owner) = self.owner() else {
            return false;
        };
        let float = owner.float_window();
        let is_float = match (float, event.event.get_window()) {
            (Some(float), Some(window)) => device_window(&float).is_ok_and(|float| float == window),
            _ => false,
        };
        if !is_float {
            return false;
        }
        if let Err(error) = owner.reattach() {
            owner.store_error(error);
        }
        true
    }
}

impl HandleBox {
    pub fn new() -> Result<Self, HandleBoxError> {
        Self::with_class(Rc::new(DefaultHandleBoxClass))
    }

    /// gtk_handle_box_init: a windowed bin with the dock style class, an out shadow, the handle
    /// on the left, no explicit snap edge and shrink-on-detach; no native window exists yet.
    pub fn with_class(class: Rc<dyn HandleBoxClass>) -> Result<Self, HandleBoxError> {
        let owner = Self(Rc::new_cyclic(|weak| Inner {
            widget: WidgetState::with_builtin_class(
                Rc::new(HandleBoxWidgetClass(weak.clone())),
                "GtkHandleBox",
                "widget",
            ),
            owner: OwnerId::new(),
            state: Cell::new(HandleBoxState {
                handle_position: HandleBoxPosition::Left,
                shadow_type: FrameShadowType::Out,
                snap_edge: None,
                child_detached: false,
                float_window_mapped: false,
                in_drag: false,
                shrink_on_detach: true,
                orig: (0, 0),
                float_allocation: EMPTY_RECTANGLE,
                attach_allocation: EMPTY_RECTANGLE,
                bin_size: (0, 0),
                float_size: (0, 0),
            }),
            child: RefCell::new(None),
            native: RefCell::new(None),
            grab_device: RefCell::new(None),
            base_handler: Cell::new(None),
            class,
            class_error: RefCell::new(None),
            attached: Signal::new(),
            detached: Signal::new(),
            notify: Signal::new(),
        }));
        let widget = owner.widget();
        widget.set_has_window(true)?;
        widget
            .get_style_context()
            .map_err(|_| WidgetError::HierarchyUnavailable)?
            .add_class(DOCK_STYLE_CLASS)
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let body = owner.downgrade();
        widget.set_owned_body_capture(move || body.upgrade().map(OwnedWidget::new))?;
        let weak = owner.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                owner.end_drag(GDK_CURRENT_TIME);
                if let Err(error) = owner.detach_child(true) {
                    owner.store_error(error);
                }
            }
        })?;
        owner.0.base_handler.set(Some(handler));
        Ok(owner)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn downgrade(&self) -> WeakHandleBox {
        WeakHandleBox(Rc::downgrade(&self.0))
    }

    /// The last error from a class handler (measure, allocate, draw or event).
    pub fn take_class_error(&self) -> Option<HandleBoxError> {
        self.0.class_error.borrow_mut().take()
    }

    fn store_error(&self, error: HandleBoxError) {
        self.0.class_error.replace(Some(error));
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        self.0
            .child
            .borrow()
            .as_ref()
            .map(|child| child.object.clone())
    }

    /// The bin window holding the child, while realized.
    pub fn bin_window(&self) -> Option<GdkWindow> {
        self.0
            .native
            .borrow()
            .as_ref()
            .map(|native| native.bin.clone())
    }

    /// The floating toolbar toplevel the bin moves into when detached, while realized.
    pub fn float_window(&self) -> Option<GdkWindow> {
        self.0
            .native
            .borrow()
            .as_ref()
            .map(|native| native.float.clone())
    }

    pub fn get_child_detached(&self) -> bool {
        self.0.state.get().child_detached
    }

    pub fn get_handle_position(&self) -> HandleBoxPosition {
        self.0.state.get().handle_position
    }

    pub fn get_shadow_type(&self) -> FrameShadowType {
        self.0.state.get().shadow_type
    }

    pub fn get_snap_edge(&self) -> Option<HandleBoxPosition> {
        self.0.state.get().snap_edge
    }

    pub fn get_property(&self, property: HandleBoxProperty) -> HandleBoxValue {
        state_value(property, self.0.state.get())
    }

    pub fn set_property(
        &self,
        property: HandleBoxProperty,
        value: HandleBoxValue,
    ) -> Result<(), HandleBoxError> {
        if property == HandleBoxProperty::ChildDetached {
            return Err(HandleBoxError::ReadOnlyProperty);
        }
        self.widget().ensure_live()?;
        // GtkHandleBox's properties lack G_PARAM_EXPLICIT_NOTIFY: g_object_set notifies the
        // written name even when nothing changed, merged with the setter's notifications.
        let freeze = self.widget().freeze_notify();
        let result = self.write_property(property, value);
        if result.is_ok() {
            self.widget().notify_property(property_name(property));
        }
        freeze.finish();
        result
    }

    fn write_property(
        &self,
        property: HandleBoxProperty,
        value: HandleBoxValue,
    ) -> Result<(), HandleBoxError> {
        match (property, value) {
            (HandleBoxProperty::ChildDetached, _) => Err(HandleBoxError::ReadOnlyProperty),
            (HandleBoxProperty::HandlePosition, HandleBoxValue::Position(value)) => {
                self.set_handle_position(value)
            }
            (HandleBoxProperty::ShadowType, HandleBoxValue::Shadow(value)) => {
                self.set_shadow_type(value)
            }
            (HandleBoxProperty::SnapEdge, HandleBoxValue::Position(value)) => {
                self.set_snap_edge(Some(value));
                Ok(())
            }
            (HandleBoxProperty::SnapEdgeSet, HandleBoxValue::Boolean(false)) => {
                self.set_snap_edge(None);
                Ok(())
            }
            (HandleBoxProperty::SnapEdgeSet, HandleBoxValue::Boolean(true)) => Ok(()),
            _ => Err(HandleBoxError::WrongProperty),
        }
    }

    // Stores the state edit; returns false when nothing changed.
    fn update(&self, edit: impl FnOnce(&mut HandleBoxState)) -> bool {
        // Terminal destroy: a destroyed handle box keeps its policy and notifies nothing.
        if self.widget().is_destroyed() {
            return false;
        }
        let before = self.0.state.get();
        let mut state = before;
        edit(&mut state);
        self.0.state.set(state);
        state != before
    }

    pub fn set_handle_position(&self, position: HandleBoxPosition) -> Result<(), HandleBoxError> {
        if !self.update(|state| state.handle_position = position) {
            return Ok(());
        }
        self.notify_properties(&[HandleBoxProperty::HandlePosition]);
        Ok(self.widget().queue_resize()?)
    }

    pub fn set_shadow_type(&self, shadow: FrameShadowType) -> Result<(), HandleBoxError> {
        if !self.update(|state| state.shadow_type = shadow) {
            return Ok(());
        }
        self.notify_properties(&[HandleBoxProperty::ShadowType]);
        Ok(self.widget().queue_resize()?)
    }

    /// gtk_handle_box_set_snap_edge: None returns to the edge derived from the handle position;
    /// snap-edge then snap-edge-set notify inside one freeze.
    pub fn set_snap_edge(&self, edge: Option<HandleBoxPosition>) {
        if self.update(|state| state.snap_edge = edge) {
            let freeze = self.widget().freeze_notify();
            self.notify_properties(&[HandleBoxProperty::SnapEdge, HandleBoxProperty::SnapEdgeSet]);
            freeze.finish();
        }
    }

    fn notify_properties(&self, properties: &[HandleBoxProperty]) {
        for property in properties {
            self.widget().notify_property(property_name(*property));
            let value = self.get_property(*property);
            self.0.notify.emit(&HandleBoxNotification {
                property: *property,
                value,
            });
        }
    }

    /// gtk_handle_box_add: the child's parent window becomes the bin window, then GtkBin adds
    /// it; an occupied box or an already parented child is refused.
    pub fn add(&self, object: &OwnedWidget) -> Result<(), HandleBoxError> {
        self.widget().ensure_live()?;
        if self.0.child.borrow().is_some() {
            return Err(HandleBoxError::Occupied);
        }
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.widget()))?;
        widget.claim_container_parent(self.0.owner, &self.widget())?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                if let Err(error) = owner.detach_child(false) {
                    owner.store_error(error);
                }
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.0.owner);
                return Err(error.into());
            }
        };
        self.0.child.replace(Some(Child {
            object: object.clone(),
            handler,
        }));
        if let Some(bin) = self.bin_window() {
            widget.set_parent_window(Some(bin))?;
        }
        transition.publish_now()?;
        Ok(self.widget().queue_resize()?)
    }

    /// gtk_handle_box_remove: GtkBin removes the child, then the box reattaches.
    pub fn remove(&self, object: &OwnedWidget) -> Result<(), HandleBoxError> {
        let is_child = self.child().is_some_and(|child| {
            child
                .widget_state()
                .shares_state_with(&object.widget_state())
        });
        if !is_child {
            return Err(HandleBoxError::MissingChild);
        }
        self.detach_child(false)?;
        self.reattach()
    }

    /// Replaces the child through remove and add; None only removes it.
    pub fn set_child(&self, child: Option<OwnedWidget>) -> Result<(), HandleBoxError> {
        if let Some(old) = self.child() {
            let same = child
                .as_ref()
                .is_some_and(|new| old.widget_state().shares_state_with(&new.widget_state()));
            if same {
                return Ok(());
            }
            self.remove(&old)?;
        }
        match child {
            Some(child) => self.add(&child),
            None => Ok(()),
        }
    }

    fn detach_child(&self, destroy: bool) -> Result<(), HandleBoxError> {
        let Some(widget) = self.child().map(|child| child.widget_state()) else {
            return Ok(());
        };
        let transition = if widget.is_destroyed() || destroy {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        let Some(child) = self.0.child.borrow_mut().take() else {
            return Ok(());
        };
        widget.disconnect_changed(child.handler);
        widget.release_container_parent(self.0.owner);
        if !widget.is_destroyed() && self.bin_window().is_some() {
            widget.set_parent_window(None)?;
        }
        if let Some(transition) = transition {
            transition.publish_now()?;
        }
        if widget.is_visible() && !self.widget().is_destroyed() {
            self.widget().queue_resize()?;
        }
        if destroy {
            widget.destroy();
        }
        Ok(())
    }

    pub fn connect_child_attached(
        &self,
        callback: impl Fn(&HandleBoxChildEvent) + 'static,
    ) -> HandlerId {
        self.0.attached.connect(callback)
    }

    pub fn connect_child_detached(
        &self,
        callback: impl Fn(&HandleBoxChildEvent) + 'static,
    ) -> HandlerId {
        self.0.detached.connect(callback)
    }

    pub fn connect_notify(&self, callback: impl Fn(&HandleBoxNotification) + 'static) -> HandlerId {
        self.0.notify.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.attached.disconnect(handler)
            || self.0.detached.disconnect(handler)
            || self.0.notify.disconnect(handler)
    }

    // The class handler runs first, then child-attached or child-detached observers.
    fn emit_child_signal(&self, detached: bool) {
        let Some(child) = self.child() else {
            return;
        };
        let event = HandleBoxChildEvent { child };
        if detached {
            self.0.class.child_detached(self, &event);
            self.0.detached.emit(&event);
        } else {
            self.0.class.child_attached(self, &event);
            self.0.attached.emit(&event);
        }
    }

    /// effective_handle_position: left and right swap in right-to-left direction.
    pub fn effective_handle_position(&self) -> HandleBoxPosition {
        mirror(self.get_handle_position(), self.widget().direction())
    }

    /// The snap edge a drag uses: the explicit edge, else top for side handles and left for
    /// top or bottom handles; left and right swap in right-to-left direction.
    pub fn effective_snap_edge(&self) -> HandleBoxPosition {
        let edge = self
            .get_snap_edge()
            .unwrap_or_else(|| match self.effective_handle_position() {
                HandleBoxPosition::Left | HandleBoxPosition::Right => HandleBoxPosition::Top,
                HandleBoxPosition::Top | HandleBoxPosition::Bottom => HandleBoxPosition::Left,
            });
        mirror(edge, self.widget().direction())
    }

    // The child's requisition, requested even while the child is hidden.
    fn child_requisition(&self) -> Result<(i32, i32), HandleBoxError> {
        match self.child() {
            Some(child) => {
                let (minimum, _) = child.widget_state().get_preferred_size()?;
                Ok((minimum.width, minimum.height))
            }
            None => Ok((0, 0)),
        }
    }

    fn border_width(&self) -> i32 {
        i32::from(self.widget().container_border_width())
    }

    /// gtk_handle_box_size_request: the handle thickness plus, attached, the border and the
    /// child (or CHILDLESS_SIZE); detached and shrinking, only the CSS padding along the handle.
    fn size_request(&self) -> Result<(i32, i32), HandleBoxError> {
        let state = self.0.state.get();
        let side = matches!(
            self.effective_handle_position(),
            HandleBoxPosition::Left | HandleBoxPosition::Right
        );
        let (mut width, mut height) = if side {
            (HANDLE_BOX_HANDLE_SIZE, 0)
        } else {
            (0, HANDLE_BOX_HANDLE_SIZE)
        };
        let child = self.child_requisition()?;
        if state.child_detached {
            if !state.shrink_on_detach {
                if side {
                    height += child.1;
                } else {
                    width += child.0;
                }
            } else {
                let padding = widget_style(&self.widget())?.computed().padding;
                let extent = |value: u32| {
                    i32::try_from(value).map_err(|_| HandleBoxError::Class(invalid_request()))
                };
                if side {
                    height += extent(padding.top)?;
                } else {
                    width += extent(padding.left)?;
                }
            }
        } else {
            let border = self.border_width();
            width += border * 2;
            height += border * 2;
            if self.child().is_some() {
                width += child.0;
                height += child.1;
            } else {
                width += HANDLE_BOX_CHILDLESS_SIZE;
                height += HANDLE_BOX_CHILDLESS_SIZE;
            }
        }
        Ok((width, height))
    }

    /// gtk_handle_box_size_allocate: a visible child sits past border and handle; detached it gets
    /// its requisition and float and bin take the float size, attached it fills the rest.
    fn size_allocate_class(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        widget.set_allocation(allocation)?;
        let handle = self.effective_handle_position();
        let native = self.native_parts();
        if let (Some(window), Some(_)) = (widget.get_window(), &native) {
            let moved = window.move_resize(
                f64::from(allocation.x),
                f64::from(allocation.y),
                f64::from(allocation.width),
                f64::from(allocation.height),
            );
            wait(&window, moved).map_err(class_native)?;
        }
        let Some(child) = self
            .child()
            .map(|child| child.widget_state())
            .filter(|child| child.is_visible())
        else {
            return Ok(());
        };
        let border = self.border_width();
        let side = matches!(handle, HandleBoxPosition::Left | HandleBoxPosition::Right);
        let mut area = GdkRectangle {
            x: border,
            y: border,
            width: 0,
            height: 0,
        };
        match handle {
            HandleBoxPosition::Left => area.x += HANDLE_BOX_HANDLE_SIZE,
            HandleBoxPosition::Top => area.y += HANDLE_BOX_HANDLE_SIZE,
            _ => {}
        }
        let state = self.0.state.get();
        if state.child_detached {
            let (minimum, _) = child.get_preferred_size()?;
            area.width = minimum.width;
            area.height = minimum.height;
            let mut float_width = area.width + 2 * border;
            let mut float_height = area.height + 2 * border;
            if side {
                float_width += HANDLE_BOX_HANDLE_SIZE;
            } else {
                float_height += HANDLE_BOX_HANDLE_SIZE;
            }
            if let Some((bin, float, _)) = &native {
                let (width, height) = (f64::from(float_width), f64::from(float_height));
                wait(float, async {
                    float.resize(width, height).await?;
                    bin.move_resize(0.0, 0.0, width, height).await
                })
                .map_err(class_native)?;
                self.update(|state| {
                    state.float_size = (float_width, float_height);
                    state.bin_size = (float_width, float_height);
                });
            }
        } else {
            area.width = (allocation.width - 2 * border).max(1);
            area.height = (allocation.height - 2 * border).max(1);
            if side {
                area.width -= HANDLE_BOX_HANDLE_SIZE;
            } else {
                area.height -= HANDLE_BOX_HANDLE_SIZE;
            }
            if let Some((bin, _, _)) = &native {
                let (width, height) = (f64::from(allocation.width), f64::from(allocation.height));
                wait(bin, bin.move_resize(0.0, 0.0, width, height)).map_err(class_native)?;
                self.update(|state| state.bin_size = (allocation.width, allocation.height));
            }
        }
        // gtk_widget_size_allocate clamps a negative child size to zero.
        area.width = area.width.max(0);
        area.height = area.height.max(0);
        child.size_allocate(area)?;
        Ok(())
    }

    fn native_parts(&self) -> Option<(GdkWindow, GdkWindow, GdkWindow)> {
        self.0.native.borrow().as_ref().map(|native| {
            (
                native.bin.clone(),
                native.float.clone(),
                native.grab.clone(),
            )
        })
    }

    /// gtk_handle_box_draw: the widget window (or drawing all windows) shows the ghost while
    /// detached; the bin paints background, frame and handle, then the visible child.
    fn draw_class(&self, context: &WidgetDrawContext) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        let target = context.target_window()?;
        let on_window = match (&target, widget.get_window()) {
            (None, _) => true,
            (Some(target), Some(window)) => target.native_window() == window.native_window(),
            (Some(_), None) => false,
        };
        if on_window {
            if self.get_child_detached() {
                self.draw_ghost(context)?;
            }
            return Ok(());
        }
        let on_bin = match (&target, self.bin_window()) {
            (Some(target), Some(bin)) => target.native_window() == bin.native_window(),
            _ => false,
        };
        if on_bin {
            self.paint_bin(context)?;
        }
        Ok(())
    }

    // gtk_handle_box_draw_ghost: background and frame of the handle strip and a line through
    // the space the child left.
    fn draw_ghost(&self, context: &WidgetDrawContext) -> Result<(), WidgetClassError> {
        let allocation = self.widget().allocation();
        let (width, height) = (allocation.width, allocation.height);
        let handle = self.effective_handle_position();
        let strip = match handle {
            HandleBoxPosition::Left | HandleBoxPosition::Right => GdkRectangle {
                x: if handle == HandleBoxPosition::Left {
                    0
                } else {
                    width - HANDLE_BOX_HANDLE_SIZE
                },
                y: 0,
                width: HANDLE_BOX_HANDLE_SIZE,
                height,
            },
            HandleBoxPosition::Top | HandleBoxPosition::Bottom => GdkRectangle {
                x: 0,
                y: if handle == HandleBoxPosition::Top {
                    0
                } else {
                    height - HANDLE_BOX_HANDLE_SIZE
                },
                width,
                height: HANDLE_BOX_HANDLE_SIZE,
            },
        };
        let capture = widget_style(&self.widget())?;
        let style = capture.computed();
        render_background_frame(style.clone(), context, offset(strip, allocation))?;
        let line = match handle {
            HandleBoxPosition::Left => [(HANDLE_BOX_HANDLE_SIZE, height / 2), (width, height / 2)],
            HandleBoxPosition::Right => [
                (0, height / 2),
                (width - HANDLE_BOX_HANDLE_SIZE, height / 2),
            ],
            HandleBoxPosition::Top => [(width / 2, HANDLE_BOX_HANDLE_SIZE), (width / 2, height)],
            HandleBoxPosition::Bottom => {
                [(width / 2, 0), (width / 2, height - HANDLE_BOX_HANDLE_SIZE)]
            }
        };
        render_line(style, context, allocation, line)
    }

    // gtk_handle_box_paint: background and frame over the bin, the handle in its strip, then the
    // visible child through the container draw.
    fn paint_bin(&self, context: &WidgetDrawContext) -> Result<(), WidgetClassError> {
        let allocation = self.widget().allocation();
        let (width, height) = self.0.state.get().bin_size;
        let capture = widget_style(&self.widget())?;
        let style = capture.computed();
        let whole = GdkRectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        render_background_frame(style, context, offset(whole, allocation))?;
        let strip = match self.effective_handle_position() {
            HandleBoxPosition::Left => GdkRectangle {
                width: HANDLE_BOX_HANDLE_SIZE,
                ..whole
            },
            HandleBoxPosition::Right => GdkRectangle {
                x: width - HANDLE_BOX_HANDLE_SIZE,
                width: HANDLE_BOX_HANDLE_SIZE,
                ..whole
            },
            HandleBoxPosition::Top => GdkRectangle {
                height: HANDLE_BOX_HANDLE_SIZE,
                ..whole
            },
            HandleBoxPosition::Bottom => GdkRectangle {
                y: height - HANDLE_BOX_HANDLE_SIZE,
                height: HANDLE_BOX_HANDLE_SIZE,
                ..whole
            },
        };
        render_handle(&capture, context, offset(strip, allocation))?;
        let Some(child) = self
            .child()
            .filter(|child| child.widget_state().is_visible())
        else {
            return Ok(());
        };
        crate::container::propagate_bin_draw(&self.widget(), &child, context)
            .map_err(|error| WidgetClassError::ContainerDraw(Box::new(error)))
    }

    /// gtk_handle_box_realize: widget window, bin inside it, an undecorated toolbar toplevel at
    /// the request size and the root InputOnly grab window; the child draws in the bin.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_realized() || self.0.native.borrow().is_some() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let (requisition, _) = widget
            .get_preferred_size()
            .map_err(|error| WidgetNativeError::Class(Box::new(error)))?;
        let (window, mut native) = parent
            .native_display()
            .worker()
            .wait_native(self.create_windows(&parent, requisition))
            .map_err(GdkWindowError::Worker)??;
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.set_realized(true)?;
            widget.set_window(Some(window.clone()))?;
            for created in [&window, &native.bin, &native.float, &native.grab] {
                widget.register_window(created.clone())?;
            }
            if let Some(child) = self.child() {
                child
                    .widget_state()
                    .set_parent_window(Some(native.bin.clone()))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            for created in [&window, &native.bin, &native.float, &native.grab] {
                if widget.owns_registered_window(created) {
                    let _ = widget.unregister_window(created);
                }
            }
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
            let _ = window.destroy_queued();
            return Err(error);
        }
        native.events = self.register_event_windows(&native);
        let allocation = widget.allocation();
        self.update(|state| {
            state.bin_size = (allocation.width, allocation.height);
            state.float_size = (requisition.width, requisition.height);
        });
        self.0.native.replace(Some(native));
        Ok(())
    }

    async fn create_windows(
        &self,
        parent: &GdkWindow,
        requisition: crate::widget_layout::Requisition,
    ) -> Result<(GdkWindow, HandleBoxWindows), WidgetNativeError> {
        use crate::gdk_window::{
            GdkNativeWindowType, GdkWindowAttr, GdkWindowParent, GdkWindowTypeHint,
            GdkWindowWindowClass,
        };
        let widget = self.widget();
        let backend = parent.native_display();
        let desktop = backend
            .native_desktop()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let screen = widget.native_screen_for_widget(&desktop).await?;
        let events = widget.get_events();
        let mut pending = PendingWindows(Vec::new());
        let allocation = widget.allocation();
        let window = backend
            .create_child_logical(
                parent,
                allocation,
                events.union(GdkEventMask::EXPOSURE),
                false,
            )
            .await?
            .window;
        pending.0.push(window.clone());
        let bin_geometry = GdkRectangle {
            x: 0,
            y: 0,
            ..allocation
        };
        let bin_events = events.union(HANDLE_BOX_BIN_EVENTS);
        let bin = backend
            .create_child_logical(&window, bin_geometry, bin_events, false)
            .await?
            .window;
        pending.0.push(bin.clone());
        let visual = parent.get_visual().await?;
        let float_visual = screen
            .list_visuals()
            .iter()
            .find(|candidate| candidate.native_description() == visual)
            .cloned();
        let root = GdkWindowParent::Root(screen);
        let float = GdkWindow::new(
            &backend,
            Some(&root),
            &GdkWindowAttr {
                event_mask: events.union(HANDLE_BOX_FLOAT_EVENTS),
                x: Some(0),
                y: Some(0),
                width: requisition.width,
                height: requisition.height,
                visual: float_visual,
                window_type: GdkNativeWindowType::Toplevel,
                type_hint: Some(GdkWindowTypeHint::Toolbar),
                ..GdkWindowAttr::default()
            },
        )
        .await?;
        pending.0.push(float.clone());
        float.set_decorations(0).await?;
        // GDK filters grabbed events with the grab's mask; this window exists only for the
        // drag grab, so it selects the same events (button-1 motion with hints, release).
        let grab = GdkWindow::new(
            &backend,
            Some(&root),
            &GdkWindowAttr {
                event_mask: widget.get_events().union(HANDLE_BOX_DRAG_EVENTS),
                x: Some(GRAB_WINDOW_ORIGIN),
                y: Some(GRAB_WINDOW_ORIGIN),
                width: GRAB_WINDOW_SIZE,
                height: GRAB_WINDOW_SIZE,
                wclass: GdkWindowWindowClass::InputOnly,
                window_type: GdkNativeWindowType::Temporary,
                override_redirect: Some(true),
                ..GdkWindowAttr::default()
            },
        )
        .await?;
        pending.0.push(grab.clone());
        grab.show().await?;
        pending.0.clear();
        Ok((
            window,
            HandleBoxWindows {
                bin,
                float,
                grab,
                events: None,
            },
        ))
    }

    // The bin, float and grab windows are learned by the toplevel's event runtime as windows
    // owned by this widget, so their events reach it as GTK's user data does.
    fn register_event_windows(
        &self,
        native: &HandleBoxWindows,
    ) -> Option<crate::context::WeakEventRuntime> {
        let widget = self.widget();
        let runtime = widget.services_event_runtime()?;
        let registered = native.float.native_display().worker().wait_native(async {
            for window in [&native.bin, &native.float, &native.grab] {
                runtime
                    .register_owned_native_window(window, &widget)
                    .await?;
            }
            Ok(())
        });
        let failure = match registered {
            Ok(Ok(())) => return Some(runtime.downgrade()),
            Ok(Err(error)) => HandleBoxError::Runtime(error),
            Err(error) => HandleBoxError::Native(GdkWindowError::Worker(error).into()),
        };
        self.store_error(failure);
        for window in [&native.bin, &native.float] {
            if let Ok(window) = device_window(window) {
                runtime.unregister_window(&window);
            }
        }
        None
    }

    /// gtk_handle_box_map: the visible child maps, a detached float shows, then the bin and the
    /// widget window.
    async fn map_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (bin, float, _) = self
            .native_parts()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = self
            .widget()
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        self.widget().set_mapped(true)?;
        let mut first = None;
        if let Some(child) = self.child().map(|child| child.widget_state()) {
            if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                first = child.map().await?;
            }
        }
        let state = self.0.state.get();
        if state.child_detached && !state.float_window_mapped {
            float.show().await?;
            self.update(|state| state.float_window_mapped = true);
        }
        bin.show().await?;
        window.show().await?;
        Ok(first)
    }

    /// gtk_handle_box_unmap: the widget window hides, a mapped float hides, then the children
    /// unmap.
    async fn unmap_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (_, float, _) = self
            .native_parts()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = self
            .widget()
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        self.widget().set_mapped(false)?;
        let first = window.hide().await?;
        if self.0.state.get().float_window_mapped {
            float.hide().await?;
            self.update(|state| state.float_window_mapped = false);
        }
        if let Some(child) = self.child() {
            child.widget_state().unmap().await?;
        }
        Ok(Some(first))
    }

    /// gtk_handle_box_unrealize: a running drag ends, the child unrealizes, the bin, float and
    /// grab windows are destroyed, then the widget window.
    async fn unrealize_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let widget = self.widget();
        if widget.get_mapped() {
            return Err(WidgetNativeError::AlreadyMapped);
        }
        self.end_drag(GDK_CURRENT_TIME);
        let mut first = None;
        if let Some(child) = self.child().map(|child| child.widget_state()) {
            first = child.unrealize().await?;
            child.set_parent_window(None)?;
        }
        let native = self.0.native.borrow_mut().take();
        if let Some(native) = native {
            for window in [&native.grab, &native.float, &native.bin] {
                if widget.owns_registered_window(window) {
                    widget.unregister_window(window)?;
                }
                first = first.or(window.destroy().await?);
            }
            drop(native);
        }
        self.update(|state| state.float_window_mapped = false);
        first = first.or(widget.unrealize_default().await?);
        Ok(first)
    }

    /// gtk_handle_box_reattach: a detached box hides the float and moves the bin back into the
    /// widget window, emitting child-attached when realized; a drag ends and a resize queues.
    fn reattach(&self) -> Result<(), HandleBoxError> {
        if self.get_child_detached() {
            self.update(|state| state.child_detached = false);
            if self.widget().get_realized() {
                self.dock_bin()?;
                self.emit_child_signal(false);
            }
            self.update(|state| state.float_window_mapped = false);
        }
        if self.0.state.get().in_drag {
            self.end_drag(GDK_CURRENT_TIME);
        }
        Ok(self.widget().queue_resize()?)
    }

    // Hides the float and reparents the bin to the widget window origin.
    fn dock_bin(&self) -> Result<(), HandleBoxError> {
        let (Some((bin, float, _)), Some(window)) =
            (self.native_parts(), self.widget().get_window())
        else {
            return Ok(());
        };
        wait(&window, async {
            float.hide().await?;
            bin.reparent(&window, 0.0, 0.0).await
        })?;
        self.update(|state| state.float_window_mapped = false);
        Ok(())
    }

    /// gtk_handle_box_button_press: a primary press or double press inside the bin's handle
    /// strip; a press starts a drag with a fleur pointer grab, a double press reattaches.
    fn button_press(&self, event: &WidgetEvent) -> Result<bool, HandleBoxError> {
        let kind = event.event.get_event_type();
        if event.event.get_button() != Some(PRIMARY_POINTER_BUTTON)
            || !matches!(
                kind,
                GdkEventType::ButtonPress | GdkEventType::DoubleButtonPress
            )
        {
            return Ok(false);
        }
        let (Some((bin, _, grab)), Some(root)) =
            (self.native_parts(), event.event.get_root_coords())
        else {
            return Ok(false);
        };
        let origin = wait(&bin, bin.get_origin())?;
        let (bin_width, bin_height) = self.0.state.get().bin_size;
        let (x, y) = (root.x - origin.x, root.y - origin.y);
        if x < 0.0 || y < 0.0 || x >= f64::from(bin_width) || y >= f64::from(bin_height) {
            return Ok(false);
        }
        let Some(child) = self.child() else {
            return Ok(true);
        };
        let child = child.widget_state().allocation();
        let border = f64::from(2 * self.border_width());
        let handle = f64::from(HANDLE_BOX_HANDLE_SIZE);
        let in_handle = match self.effective_handle_position() {
            HandleBoxPosition::Left => x < handle,
            HandleBoxPosition::Top => y < handle,
            HandleBoxPosition::Right => x > border + f64::from(child.width),
            HandleBoxPosition::Bottom => y > border + f64::from(child.height),
        };
        if !in_handle {
            return Ok(false);
        }
        if kind == GdkEventType::DoubleButtonPress {
            if self.get_child_detached() {
                self.reattach()?;
            }
            return Ok(true);
        }
        self.begin_drag(event, &grab, (root.x, root.y), (origin.x, origin.y))?;
        Ok(true)
    }

    // Records the drag geometry, then grabs the pointer on the grab window with GTK's drag
    // events and the fleur cursor; a refused grab cancels the drag.
    fn begin_drag(
        &self,
        event: &WidgetEvent,
        grab: &GdkWindow,
        root: (f64, f64),
        bin_origin: (f64, f64),
    ) -> Result<(), HandleBoxError> {
        let (bin_width, bin_height) = self.0.state.get().bin_size;
        let window = self
            .widget()
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let attach = wait(&window, async {
            if !window.is_viewable().await? {
                return Ok::<_, GdkWindowError>(GdkRectangle {
                    x: -1,
                    y: -1,
                    width: 0,
                    height: 0,
                });
            }
            let origin = window.get_origin().await?;
            let geometry = window.get_geometry().await?;
            Ok(GdkRectangle {
                x: origin.x as i32,
                y: origin.y as i32,
                width: geometry.width as i32,
                height: geometry.height as i32,
            })
        })?;
        let (root_x, root_y) = (root.0 as i32, root.1 as i32);
        self.update(|state| {
            state.orig = (root_x, root_y);
            state.float_allocation = GdkRectangle {
                x: bin_origin.0 as i32 - root_x,
                y: bin_origin.1 as i32 - root_y,
                width: bin_width,
                height: bin_height,
            };
            state.attach_allocation = attach;
            state.in_drag = true;
        });
        let Some(device) = event.event.get_device() else {
            self.update(|state| state.in_drag = false);
            return Ok(());
        };
        let display = self.widget().get_display()?;
        let theme = crate::gdk_desktop::GdkCursorTheme::default();
        let cursor = crate::gdk_desktop::GdkCursorType::from_raw(FLEUR_CURSOR)
            .ok()
            .and_then(|kind| {
                crate::gdk_desktop::GdkCursor::new_for_display(&display, kind, &theme).ok()
            });
        let request = GdkDeviceGrabRequest {
            window: device_window(grab)?,
            ownership: crate::gdk_device::GdkGrabOwnership::Window,
            owner_events: false,
            event_mask: HANDLE_BOX_DRAG_EVENTS.bits(),
            cursor,
            time: event.event.get_time(),
        };
        let granted = device.grab(&request).map_err(HandleBoxError::Grab)?;
        if granted != GdkGrabStatus::Success {
            self.update(|state| state.in_drag = false);
            return Ok(());
        }
        self.0.grab_device.replace(Some(device.clone()));
        crate::window_group::device_grab_add(&OwnedWidget::new(self.clone()), &device, true)
            .map_err(|_| HandleBoxError::Widget(WidgetError::HierarchyUnavailable))?;
        Ok(())
    }

    /// gtk_handle_box_end_drag: drops the toolkit grab and the device grab at time.
    fn end_drag(&self, time: u32) {
        self.update(|state| state.in_drag = false);
        let device = self.0.grab_device.borrow_mut().take();
        if let Some(device) = device {
            let _ = crate::window_group::device_grab_remove(&self.widget(), &device);
            let _ = device.ungrab(time);
        }
    }

    /// gtk_handle_box_motion: the float follows the pointer; within TOLERANCE of the dock's snap
    /// edge and overlapping it, it reattaches, else it floats (detaching at the requisition).
    fn drag_motion(&self) -> Result<bool, HandleBoxError> {
        let state = self.0.state.get();
        if !state.in_drag {
            return Ok(false);
        }
        let handle = self.effective_handle_position();
        // gdk_window_get_device_position on the root-level grab window re-enables the grab's
        // motion hints (else no motion follows); a pointer on another screen keeps the press.
        let device = self.0.grab_device.borrow().clone();
        let grab = self
            .0
            .native
            .borrow()
            .as_ref()
            .map(|native| native.grab.clone());
        let pointer = match (device, grab) {
            (Some(device), Some(grab)) => wait(&grab, grab.get_device_position_double(&device))
                .ok()
                .map(|position| position.pointer)
                .filter(|pointer| pointer.same_screen)
                .map(|pointer| (pointer.root_x.round() as i32, pointer.root_y.round() as i32)),
            _ => None,
        };
        let (mut new_x, mut new_y) = pointer.unwrap_or(state.orig);
        new_x += state.float_allocation.x;
        new_y += state.float_allocation.y;
        let attach = state.attach_allocation;
        let float = state.float_allocation;
        let tolerance = HANDLE_BOX_SNAP_TOLERANCE;
        let snap_edge = self.effective_snap_edge();
        let mut snapped = match snap_edge {
            HandleBoxPosition::Top => (attach.y - new_y).abs() < tolerance,
            HandleBoxPosition::Bottom => {
                (attach.y + attach.height - new_y - float.height).abs() < tolerance
            }
            HandleBoxPosition::Left => (attach.x - new_x).abs() < tolerance,
            HandleBoxPosition::Right => {
                (attach.x + attach.width - new_x - float.width).abs() < tolerance
            }
        };
        if snapped {
            let (attach_1, attach_2, float_1, float_2) = match snap_edge {
                HandleBoxPosition::Top | HandleBoxPosition::Bottom => (
                    attach.x,
                    attach.x + attach.width,
                    new_x,
                    new_x + float.width,
                ),
                HandleBoxPosition::Left | HandleBoxPosition::Right => (
                    attach.y,
                    attach.y + attach.height,
                    new_y,
                    new_y + float.height,
                ),
            };
            snapped = (attach_1 - tolerance < float_1 && attach_2 + tolerance > float_2)
                || (float_1 - tolerance < attach_1 && float_2 + tolerance > attach_2);
        }
        if snapped {
            if state.child_detached {
                self.update(|state| state.child_detached = false);
                self.dock_bin()?;
                self.emit_child_signal(false);
                self.widget().queue_resize()?;
            }
            return Ok(true);
        }
        let Some((bin, float_window, _)) = self.native_parts() else {
            return Ok(true);
        };
        let (width, height) = state.float_size;
        match handle {
            HandleBoxPosition::Left => new_y += (float.height - height) / 2,
            HandleBoxPosition::Right => {
                new_x += float.width - width;
                new_y += (float.height - height) / 2;
            }
            HandleBoxPosition::Top => new_x += (float.width - width) / 2,
            HandleBoxPosition::Bottom => {
                new_x += (float.width - width) / 2;
                new_y += float.height - height;
            }
        }
        if state.child_detached {
            wait(&float_window, async {
                float_window
                    .move_window(f64::from(new_x), f64::from(new_y))
                    .await?;
                float_window.raise().await
            })?;
            return Ok(true);
        }
        let (child_width, child_height) = self.child_requisition()?;
        let border = self.border_width();
        let mut width = child_width + 2 * border;
        let mut height = child_height + 2 * border;
        if matches!(handle, HandleBoxPosition::Left | HandleBoxPosition::Right) {
            width += HANDLE_BOX_HANDLE_SIZE;
        } else {
            height += HANDLE_BOX_HANDLE_SIZE;
        }
        self.update(|state| {
            state.child_detached = true;
            state.float_size = (width, height);
        });
        let hints = crate::gdk_window::GdkGeometryHints {
            program_position: true,
            ..Default::default()
        };
        wait(&float_window, async {
            float_window
                .move_resize(
                    f64::from(new_x),
                    f64::from(new_y),
                    f64::from(width),
                    f64::from(height),
                )
                .await?;
            bin.reparent(&float_window, 0.0, 0.0).await?;
            float_window.set_geometry_hints(hints).await?;
            float_window.show().await
        })?;
        self.update(|state| state.float_window_mapped = true);
        self.emit_child_signal(true);
        self.widget().queue_resize()?;
        Ok(true)
    }
}

// Runs a native operation on the window's display worker, blocking like Xlib.
fn wait<T>(
    window: &GdkWindow,
    future: impl std::future::Future<Output = Result<T, GdkWindowError>>,
) -> Result<T, WidgetNativeError> {
    window
        .native_display()
        .worker()
        .wait_native(future)
        .map_err(GdkWindowError::Worker)?
        .map_err(WidgetNativeError::from)
}

fn device_window(window: &GdkWindow) -> Result<GdkDeviceWindow, HandleBoxError> {
    GdkDeviceWindow::new(
        &window.get_display(),
        u64::from(window.native_window().id()),
    )
    .map_err(HandleBoxError::Grab)
}

fn invalid_request() -> WidgetClassError {
    WidgetClassError::InvalidRequest
}

fn class_native(error: WidgetNativeError) -> WidgetClassError {
    WidgetClassError::Native(Box::new(error))
}

fn widget_style(
    widget: &WidgetState,
) -> Result<crate::style_context::StyleCapture, WidgetClassError> {
    widget
        .get_style_context()
        .map_err(|error| WidgetClassError::Style(Box::new(error)))?
        .capture()
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
}

// Bin-window coordinates map to the widget's drawing coordinates at its allocation origin.
fn offset(rectangle: GdkRectangle, allocation: GdkRectangle) -> GdkRectangle {
    GdkRectangle {
        x: rectangle.x.saturating_add(allocation.x),
        y: rectangle.y.saturating_add(allocation.y),
        ..rectangle
    }
}

// gtk_render_background and gtk_render_frame on a box: CSS margins are not applied.
fn render_background_frame(
    mut style: crate::css::CssComputedStyle,
    context: &WidgetDrawContext,
    rectangle: GdkRectangle,
) -> Result<(), WidgetClassError> {
    style.margin = crate::css::CssInsets::default();
    crate::container::draw_css_style_box(style, context, rectangle)
}

// gtk_render_handle: background, frame and the builtin handle icon over the strip.
fn render_handle(
    capture: &crate::style_context::StyleCapture,
    context: &WidgetDrawContext,
    rectangle: GdkRectangle,
) -> Result<(), WidgetClassError> {
    render_background_frame(capture.computed(), context, rectangle)?;
    if rectangle.width <= 0 || rectangle.height <= 0 {
        return Ok(());
    }
    let request = crate::legacy_style::CssIconPaintRequest {
        bounds: LogicalRect {
            x: f64::from(rectangle.x),
            y: f64::from(rectangle.y),
            width: f64::from(rectangle.width),
            height: f64::from(rectangle.height),
        },
        clip: None,
        device_scale: context.device_scale(),
        flatten: crate::vector_path::FlattenOptions::default(),
        image_resources: None,
        image_decode_options: crate::png::PngDecodeOptions {
            unmarked_profile: Some(crate::color::RgbProfile::Srgb),
            ..crate::png::PngDecodeOptions::default()
        },
    };
    let paint = request
        .paint_handle_icon(capture)
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
    context
        .paint_vector_paints(&paint.clipped_fills)
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))
}

// gtk_render_line: a one-pixel square-capped stroke in the CSS color between two pixel
// centres, which covers both end pixels of an axis-aligned line.
fn render_line(
    style: crate::css::CssComputedStyle,
    context: &WidgetDrawContext,
    allocation: GdkRectangle,
    [(x0, y0), (x1, y1)]: [(i32, i32); 2],
) -> Result<(), WidgetClassError> {
    let left = i64::from(x0.min(x1)) + i64::from(allocation.x);
    let top = i64::from(y0.min(y1)) + i64::from(allocation.y);
    let width = x0.abs_diff(x1) + 1;
    let height = y0.abs_diff(y1) + 1;
    let rectangle = PixelRect::new(left, top, width, height)
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
    let color = style
        .color
        .convert(crate::color::RgbProfile::Srgb)
        .color
        .to_pixel();
    context.fill(rectangle, color)?;
    Ok(())
}

fn mirror(position: HandleBoxPosition, direction: WidgetLayoutDirection) -> HandleBoxPosition {
    match (position, direction) {
        (HandleBoxPosition::Left, WidgetLayoutDirection::RightToLeft) => HandleBoxPosition::Right,
        (HandleBoxPosition::Right, WidgetLayoutDirection::RightToLeft) => HandleBoxPosition::Left,
        _ => position,
    }
}

fn property_name(property: HandleBoxProperty) -> &'static str {
    match property {
        HandleBoxProperty::ChildDetached => "child-detached",
        HandleBoxProperty::HandlePosition => "handle-position",
        HandleBoxProperty::ShadowType => "shadow-type",
        HandleBoxProperty::SnapEdge => "snap-edge",
        HandleBoxProperty::SnapEdgeSet => "snap-edge-set",
    }
}

fn state_value(property: HandleBoxProperty, state: HandleBoxState) -> HandleBoxValue {
    match property {
        HandleBoxProperty::ChildDetached => HandleBoxValue::Boolean(state.child_detached),
        HandleBoxProperty::HandlePosition => HandleBoxValue::Position(state.handle_position),
        HandleBoxProperty::ShadowType => HandleBoxValue::Shadow(state.shadow_type),
        HandleBoxProperty::SnapEdge => {
            HandleBoxValue::Position(state.snap_edge.unwrap_or(HandleBoxPosition::Top))
        }
        HandleBoxProperty::SnapEdgeSet => HandleBoxValue::Boolean(state.snap_edge.is_some()),
    }
}
