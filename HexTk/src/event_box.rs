//! Module: hex_toolkit.event_box
//! Purpose: Own an event-catching bin, explicit window policy and local hit picking.
//! Created: 2026-10-06
//! Architecture: One OwnedWidget child is claimed through the shared container parent
//! protocol. A weak WidgetClass forwards child measurement, allocation and drawing and owns
//! the X11 output/input-only windows across realize, map, unmap and unrealize.
//! Windowed painting and complete themed CSS remain separate from native resource ownership.
//! Source provenance: GTK 3.24.52 gtkeventbox.c/gtkbin.c, Peter Mattis, Spencer Kimball,
//! Josh MacDonald and GTK contributors, LGPL-2.0-or-later. Independently written Rust.

use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetError, WidgetNativeClassFuture,
    WidgetNativeError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{
    NO_WIDGET_BASELINE, WidgetAxisSize, WidgetBaselines, WidgetLayoutAxis, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WidgetChildRemovalError, WidgetObject};
use crate::x11::X11Request;
use std::cell::RefCell;
use std::fmt;
use std::rc::{Rc, Weak};

const EVENT_BOX_NATIVE_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::BUTTON_MOTION
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::EXPOSURE)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY);
const NO_BASELINES: WidgetBaselines = WidgetBaselines {
    minimum: NO_WIDGET_BASELINE,
    natural: NO_WIDGET_BASELINE,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EventBoxChangeKind {
    Added,
    Removed,
    VisibleWindow,
    AboveChild,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventBoxChange {
    pub kind: EventBoxChangeKind,
}

#[derive(Debug)]
pub enum EventBoxError {
    Widget(WidgetError),
    Parent(WidgetParentError),
    Native(WidgetNativeError),
    Occupied,
    MissingChild,
    /// The provider returned an inconsistent request or baseline pair.
    InvalidRequest,
    /// The EventBox or its child changed while the provider ran (also transiently).
    Stale(crate::widget_object::WidgetAncestryError),
}

/// One forwarded child request: the signed counterpart constraint (-1 unconstrained), the
/// child's request and its explicit baseline pair (-1 each when absent).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct EventBoxRequest {
    pub axis: WidgetLayoutAxis,
    pub for_size: i32,
    pub size: WidgetAxisSize,
    pub baselines: WidgetBaselines,
}

impl From<WidgetNativeError> for EventBoxError {
    fn from(error: WidgetNativeError) -> Self {
        Self::Native(error)
    }
}

impl From<WidgetError> for EventBoxError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetParentError> for EventBoxError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

impl fmt::Display for EventBoxError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "event box rejected: {self:?}")
    }
}

impl std::error::Error for EventBoxError {}

/// Local hit target; coordinates are in the selected dispatch space.
#[derive(Clone)]
pub enum EventBoxHit {
    EventBox { object: EventBox, x: i32, y: i32 },
    Child { object: OwnedWidget, x: i32, y: i32 },
}

struct Child {
    object: OwnedWidget,
    handler: HandlerId,
}

struct State {
    child: Option<Child>,
    visible_window: bool,
    above_child: bool,
}

// Output window exists only for a visible-window policy; the input-only event window exists
// when the policy is input-only or above-child. Policy is fixed at realization.
struct NativeWindows {
    output: Option<GdkWindow>,
    event: Option<GdkWindow>,
    above: bool,
}

impl Drop for NativeWindows {
    fn drop(&mut self) {
        for window in [self.event.take(), self.output.take()]
            .into_iter()
            .flatten()
        {
            let _ = window.destroy_queued();
        }
    }
}

struct Inner {
    widget: WidgetState,
    owner: OwnerId,
    state: RefCell<State>,
    base_handler: RefCell<Option<HandlerId>>,
    changed: Signal<EventBoxChange>,
    class_error: RefCell<Option<WidgetClassError>>,
    native: RefCell<Option<NativeWindows>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.get_mut().take() {
            self.widget.disconnect_changed(handler);
        }
        if let Some(child) = self.state.get_mut().child.take() {
            let widget = child.object.widget_state();
            widget.disconnect_changed(child.handler);
            widget.release_container_parent(self.owner);
            widget.destroy();
        }
    }
}

struct EventBoxWidgetClass(Weak<Inner>);

impl EventBoxWidgetClass {
    fn owner(&self) -> Result<EventBox, WidgetNativeError> {
        self.0
            .upgrade()
            .map(|inner| EventBox { inner })
            .ok_or(WidgetNativeError::StaleOperation)
    }

    // A visible child forwards its request; an empty or hidden bin requests nothing.
    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> (WidgetAxisSize, WidgetBaselines) {
        let Some(inner) = self.0.upgrade() else {
            return (
                WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                },
                NO_BASELINES,
            );
        };
        let owner = EventBox { inner };
        let Some(child) = owner.child().map(|child| child.widget_state()) else {
            return (
                WidgetAxisSize {
                    minimum: 0,
                    natural: 0,
                },
                NO_BASELINES,
            );
        };
        if !child.is_visible() {
            return (
                WidgetAxisSize {
                    minimum: 0,
                    natural: 0,
                },
                NO_BASELINES,
            );
        }
        let result = if axis == WidgetLayoutAxis::Vertical {
            child.preferred_height_and_baseline_for_width(for_size)
        } else {
            child
                .preferred_axis(axis, for_size)
                .map(|size| (size, NO_BASELINES))
        };
        result.unwrap_or_else(|error| {
            owner.inner.class_error.replace(Some(error));
            (
                WidgetAxisSize {
                    minimum: -1,
                    natural: -1,
                },
                NO_BASELINES,
            )
        })
    }
}

impl WidgetClass for EventBoxWidgetClass {
    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.owner()?.realize_native()
    }

    fn map<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.map_native().await })
    }

    fn unmap<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.unmap_native().await })
    }

    fn unrealize<'a>(&'a self, _widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move { self.owner()?.unrealize_native().await })
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        let Some(inner) = self.0.upgrade() else {
            return WidgetRequestMode::ConstantSize;
        };
        let owner = EventBox { inner };
        let Some(child) = owner.child() else {
            return WidgetRequestMode::ConstantSize;
        };
        child.widget_state().request_mode().unwrap_or_else(|error| {
            owner.inner.class_error.replace(Some(error));
            WidgetRequestMode::ConstantSize
        })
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

    // Visible-window children start at the window origin; input-only keeps parent coordinates.
    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        let owner = self.0.upgrade().ok_or(WidgetClassError::StaleOperation)?;
        let owner = EventBox { inner: owner };
        widget.set_allocation(rectangle)?;
        if widget.get_realized() {
            owner
                .configure_native(rectangle)
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
        }
        if let Some(child) = owner.child() {
            let mut child_rectangle = rectangle;
            if owner.visible_window() {
                child_rectangle.x = 0;
                child_rectangle.y = 0;
            }
            child
                .widget_state()
                .size_allocate_with_baseline(child_rectangle, baseline)?;
        }
        Ok(())
    }

    // Visible-window content paints through its own native window, not this frame pass.
    fn draw(&self, draw: &crate::widget::WidgetDraw) -> bool {
        let Some(inner) = self.0.upgrade() else {
            return false;
        };
        let owner = EventBox { inner };
        if owner.visible_window() {
            return false;
        }
        if let Some(child) = owner.child().map(|child| child.widget_state()) {
            if child.is_drawable() {
                if let Err(error) = child.draw(&draw.context) {
                    owner.inner.class_error.replace(Some(error.into()));
                }
            }
        }
        false
    }
}

/// Shared concrete event-catching bin; no native resource is created implicitly.
#[derive(Clone)]
pub struct EventBox {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakEventBox {
    inner: Weak<Inner>,
}

impl WeakEventBox {
    pub fn upgrade(&self) -> Option<EventBox> {
        self.inner.upgrade().map(|inner| EventBox { inner })
    }
}

impl Default for EventBox {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for EventBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn remove_child(&self, child: &OwnedWidget) -> Result<(), WidgetChildRemovalError> {
        self.remove(child).map_err(|error| match error {
            EventBoxError::MissingChild => WidgetChildRemovalError::NotChild,
            error => WidgetChildRemovalError::class(error),
        })
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.child().into_iter().collect())
    }
}

impl EventBox {
    /// Hidden/sensitive bin with a visible-window policy and below-child event policy.
    /// Construction creates no native window or event subscription.
    pub fn new() -> Self {
        let event_box = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(EventBoxWidgetClass(weak.clone())),
                    "GtkEventBox",
                    "widget",
                ),
                owner: OwnerId::new(),
                state: RefCell::new(State {
                    child: None,
                    visible_window: true,
                    above_child: false,
                }),
                base_handler: RefCell::new(None),
                changed: Signal::new(),
                class_error: RefCell::new(None),
                native: RefCell::new(None),
            }),
        };
        let widget = event_box.widget();
        widget
            .set_has_window(true)
            .expect("fresh event box window policy");
        let body_source = event_box.downgrade();
        widget
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = event_box.downgrade();
        let handler = widget
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                    let _ = owner.detach(true);
                }
            })
            .expect("new event box state is live");
        event_box.inner.base_handler.replace(Some(handler));
        event_box
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn take_class_error(&self) -> Option<WidgetClassError> {
        self.inner.class_error.borrow_mut().take()
    }

    pub fn downgrade(&self) -> WeakEventBox {
        WeakEventBox {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn child(&self) -> Option<OwnedWidget> {
        let state = self.inner.state.borrow();
        state.child.as_ref().map(|child| child.object.clone())
    }

    pub fn visible_window(&self) -> bool {
        self.inner.state.borrow().visible_window
    }

    pub fn above_child(&self) -> bool {
        self.inner.state.borrow().above_child
    }

    /// Occupied slots reject; cycles and foreign parents reject before any change.
    pub fn add(&self, object: &OwnedWidget) -> Result<(), EventBoxError> {
        if self.inner.state.borrow().child.is_some() {
            return Err(EventBoxError::Occupied);
        }
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.widget()))?;
        widget.claim_container_parent(self.inner.owner, &self.widget())?;
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(owner)) = (change, weak.upgrade()) {
                let _ = owner.detach(false);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        self.inner.state.borrow_mut().child = Some(Child {
            object: object.clone(),
            handler,
        });
        transition.publish_now()?;
        self.emit(EventBoxChangeKind::Added);
        Ok(())
    }

    /// Detach without destroying.
    pub fn remove(&self, object: &OwnedWidget) -> Result<(), EventBoxError> {
        let is_child = self.child().is_some_and(|child| {
            child
                .widget_state()
                .shares_state_with(&object.widget_state())
        });
        if !is_child {
            return Err(EventBoxError::MissingChild);
        }
        self.detach(false)
    }

    /// Releases the child; destroy is the box's own destruction, which (as GtkContainer's
    /// destroy) destroys the child without an unparent transition through the dead box.
    fn detach(&self, destroy: bool) -> Result<(), EventBoxError> {
        let Some(widget) = self.child().map(|child| child.widget_state()) else {
            return Ok(());
        };
        let transition = if widget.is_destroyed() || destroy {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        let Some(child) = self.inner.state.borrow_mut().child.take() else {
            return Ok(());
        };
        widget.disconnect_changed(child.handler);
        widget.release_container_parent(self.inner.owner);
        if let Some(transition) = transition {
            transition.publish_now()?;
        }
        if widget.is_visible() && !self.widget().is_destroyed() {
            self.widget().queue_resize()?;
        }
        if destroy {
            widget.destroy();
        }
        self.emit(EventBoxChangeKind::Removed);
        Ok(())
    }

    fn emit(&self, kind: EventBoxChangeKind) {
        self.inner.changed.emit(&EventBoxChange { kind });
    }

    /// gtk_event_box_set_visible_window: a realized box is rebuilt (hide, unrealize, realize,
    /// show) on its native work context; a visible box queues a resize, then notifies.
    pub fn set_visible_window(&self, visible: bool) -> Result<(), EventBoxError> {
        self.set_policy(EventBoxChangeKind::VisibleWindow, visible)
    }

    /// gtk_event_box_set_above_child: a realized box restacks its input window (windowless) or
    /// is rebuilt (windowed) on its native work context; a visible box resizes, then notifies.
    pub fn set_above_child(&self, above: bool) -> Result<(), EventBoxError> {
        self.set_policy(EventBoxChangeKind::AboveChild, above)
    }

    /// set_visible_window with the realized rebuild awaited before the resize and notification.
    pub async fn set_visible_window_async(&self, visible: bool) -> Result<(), EventBoxError> {
        self.set_policy_async(EventBoxChangeKind::VisibleWindow, visible)
            .await
    }

    /// set_above_child with the realized restack or rebuild awaited before notification.
    pub async fn set_above_child_async(&self, above: bool) -> Result<(), EventBoxError> {
        self.set_policy_async(EventBoxChangeKind::AboveChild, above)
            .await
    }

    fn set_policy(&self, kind: EventBoxChangeKind, value: bool) -> Result<(), EventBoxError> {
        if !self.commit_policy(kind, value)? {
            return Ok(());
        }
        let widget = self.widget();
        if widget.get_realized() {
            if let Some(context) = widget.native_work_context()? {
                let weak = self.downgrade();
                context.spawn_local(async move {
                    if let Some(owner) = weak.upgrade() {
                        // The setter has returned; a failed rebuild has no caller to reach.
                        let _ = owner.apply_realized_policy(kind).await;
                    }
                });
            }
        }
        self.finish_policy(kind)
    }

    async fn set_policy_async(
        &self,
        kind: EventBoxChangeKind,
        value: bool,
    ) -> Result<(), EventBoxError> {
        if !self.commit_policy(kind, value)? {
            return Ok(());
        }
        self.apply_realized_policy(kind).await?;
        self.finish_policy(kind)
    }

    // Commits a changed policy; an unrealized box mirrors visible-window into has-window.
    fn commit_policy(&self, kind: EventBoxChangeKind, value: bool) -> Result<bool, EventBoxError> {
        let widget = self.widget();
        widget.ensure_live()?;
        let changed = {
            let mut state = self.inner.state.borrow_mut();
            let slot = if kind == EventBoxChangeKind::VisibleWindow {
                &mut state.visible_window
            } else {
                &mut state.above_child
            };
            std::mem::replace(slot, value) != value
        };
        if changed && kind == EventBoxChangeKind::VisibleWindow && !widget.get_realized() {
            widget.set_has_window(value)?;
        }
        Ok(changed)
    }

    async fn apply_realized_policy(&self, kind: EventBoxChangeKind) -> Result<(), EventBoxError> {
        let widget = self.widget();
        if !widget.get_realized() {
            return Ok(());
        }
        if kind == EventBoxChangeKind::AboveChild && !widget.get_has_window() {
            let (_, event, _) = self.native_parts()?;
            if let Some(event) = event {
                let restacked = if self.above_child() {
                    event.raise().await
                } else {
                    event.lower().await
                };
                restacked.map_err(WidgetNativeError::Native)?;
            }
            if let Some(windows) = self.inner.native.borrow_mut().as_mut() {
                windows.above = self.above_child();
            }
            return Ok(());
        }
        let visible = widget.is_visible();
        if visible {
            widget.hide()?;
        }
        widget.unrealize().await?;
        widget.realize()?;
        if visible {
            widget.show()?;
        }
        Ok(())
    }

    fn finish_policy(&self, kind: EventBoxChangeKind) -> Result<(), EventBoxError> {
        let widget = self.widget();
        if widget.is_visible() {
            widget.queue_resize()?;
        }
        widget.notify_property(if kind == EventBoxChangeKind::VisibleWindow {
            "visible-window"
        } else {
            "above-child"
        });
        self.emit(kind);
        Ok(())
    }

    /// Explicit class request: a visible child's request comes from one provider call outside
    /// borrows (empty or hidden: zero, no call); a change during the call refuses the result.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
        provider: impl FnOnce(
            &OwnedWidget,
            WidgetLayoutAxis,
            i32,
        ) -> Result<(WidgetAxisSize, WidgetBaselines), EventBoxError>,
    ) -> Result<EventBoxRequest, EventBoxError> {
        self.widget().ensure_live()?;
        if for_size < crate::widget_layout::UNSET_WIDGET_SIZE_REQUEST {
            return Err(EventBoxError::InvalidRequest);
        }
        let zero = EventBoxRequest {
            axis,
            for_size,
            size: WidgetAxisSize {
                minimum: 0,
                natural: 0,
            },
            baselines: NO_BASELINES,
        };
        let Some(child) = self.child() else {
            return Ok(zero);
        };
        let state = child.widget_state();
        if !state.is_visible() {
            return Ok(zero);
        }
        let capture = crate::widget_object::WidgetCapture::new(&self.widget(), [&state], ())
            .map_err(EventBoxError::Stale)?;
        let weak = self.downgrade();
        capture.connect_source(|latch| {
            let handler = self.connect_changed(move |_| latch());
            Box::new(move || {
                if let Some(owner) = weak.upgrade() {
                    owner.disconnect_changed(handler);
                }
            })
        });
        let (size, baselines) = provider(&child, axis, for_size)?;
        capture
            .check(&self.widget())
            .map_err(EventBoxError::Stale)?;
        let baseline_valid = |baseline: i32, extent: i32| {
            baseline == NO_WIDGET_BASELINE || (0..=extent).contains(&baseline)
        };
        if size.minimum < 0
            || size.natural < size.minimum
            || !baseline_valid(baselines.minimum, size.minimum)
            || !baseline_valid(baselines.natural, size.natural)
            || (axis == WidgetLayoutAxis::Horizontal && baselines != NO_BASELINES)
        {
            return Err(EventBoxError::InvalidRequest);
        }
        Ok(EventBoxRequest {
            axis,
            for_size,
            size,
            baselines,
        })
    }

    pub fn connect_changed(&self, callback: impl Fn(&EventBoxChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Picks at (x, y) in parent coordinates; child_hit reports direct-child picking. Above-child
    /// prefers the bin, below-child delegates to an eligible child.
    pub fn pick(&self, x: i32, y: i32, child_hit: bool) -> Option<EventBoxHit> {
        let widget = self.widget();
        let bounds = widget.allocation();
        if !widget.is_effectively_visible()
            || !widget.is_effectively_sensitive()
            || x < bounds.x
            || y < bounds.y
            || x - bounds.x >= bounds.width
            || y - bounds.y >= bounds.height
        {
            return None;
        }
        let child = self.child().filter(|child| {
            let state = child.widget_state();
            state.is_effectively_visible() && state.is_effectively_sensitive()
        });
        if let (false, true, Some(object)) = (self.above_child(), child_hit, child) {
            let (x, y) = if self.visible_window() {
                (x - bounds.x, y - bounds.y)
            } else {
                (x, y)
            };
            return Some(EventBoxHit::Child { object, x, y });
        }
        Some(EventBoxHit::EventBox {
            object: self.clone(),
            x: x - bounds.x,
            y: y - bounds.y,
        })
    }

    fn native_parts(
        &self,
    ) -> Result<(Option<GdkWindow>, Option<GdkWindow>, bool), WidgetNativeError> {
        let native = self.inner.native.borrow();
        let windows = native.as_ref().ok_or(WidgetNativeError::MissingWindow)?;
        Ok((windows.output.clone(), windows.event.clone(), windows.above))
    }

    async fn create_native_windows(
        &self,
        parent: &GdkWindow,
    ) -> Result<NativeWindows, WidgetNativeError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        let (visible, above) = (self.visible_window(), self.above_child());
        // As gdk_window_new, interests the core protocol cannot carry (touch, smooth scroll)
        // stay in the logical mask; XI2 selects the ones the server supports.
        let events = widget.get_events().union(EVENT_BOX_NATIVE_EVENTS);
        let backend = parent.native_display();
        let mut windows = NativeWindows {
            output: None,
            event: None,
            above,
        };
        if visible {
            if widget.get_visual().await? != parent.get_visual().await? {
                return Err(GdkWindowError::UnsupportedVisual.into());
            }
            let created = backend
                .create_child_logical(parent, allocation, events, false)
                .await?;
            windows.output = Some(created.window);
        }
        if !visible || above {
            let target = windows.output.clone().unwrap_or_else(|| parent.clone());
            let mut geometry = allocation;
            if visible {
                geometry.x = 0;
                geometry.y = 0;
            }
            let created = backend
                .create_child_logical(&target, geometry, events, true)
                .await?;
            windows.event = Some(created.window);
        }
        Ok(windows)
    }

    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        widget.ensure_live()?;
        if widget.get_realized() || self.inner.native.borrow().is_some() {
            return Err(WidgetNativeError::AlreadyRealized);
        }
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        widget.set_has_window(self.visible_window())?;
        let windows = parent
            .native_display()
            .worker()
            .wait_native(self.create_native_windows(&parent))
            .map_err(GdkWindowError::Worker)??;
        let output = windows.output.clone();
        let event = windows.event.clone();
        self.inner.native.replace(Some(windows));
        let result = (|| -> Result<(), WidgetNativeError> {
            widget.set_realized(true)?;
            widget.set_window(Some(output.clone().unwrap_or(parent)))?;
            for window in output.iter().chain(event.iter()) {
                widget.register_window(window.clone())?;
            }
            Ok(())
        })();
        if result.is_err() {
            for window in output.iter().chain(event.iter()) {
                if widget.owns_registered_window(window) {
                    let _ = widget.unregister_window(window);
                }
            }
            drop(self.inner.native.take());
            let _ = widget.set_window(None);
            let _ = widget.set_realized(false);
        }
        result
    }

    // A realized EventBox below a raster toplevel has no windows to move.
    fn configure_native(&self, geometry: GdkRectangle) -> Result<(), WidgetNativeError> {
        let (output, event, _) = match self.native_parts() {
            Err(WidgetNativeError::MissingWindow) if self.widget().in_raster_toplevel() => {
                return Ok(());
            }
            parts => parts?,
        };
        let Some(any) = output.as_ref().or(event.as_ref()) else {
            return Ok(());
        };
        let (width, height) = (f64::from(geometry.width), f64::from(geometry.height));
        let move_resize = async {
            if let Some(output) = &output {
                let (x, y) = (f64::from(geometry.x), f64::from(geometry.y));
                output.move_resize(x, y, width, height).await?;
            }
            if let Some(event) = &event {
                let (x, y) = if output.is_some() {
                    (0.0, 0.0)
                } else {
                    (f64::from(geometry.x), f64::from(geometry.y))
                };
                event.move_resize(x, y, width, height).await?;
            }
            Ok(())
        };
        any.native_display()
            .worker()
            .wait_native(move_resize)
            .map_err(GdkWindowError::Worker)?
    }

    // GTK order: a below-child input window shows first, then children, the output window
    // and finally an above-child input window.
    async fn map_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (output, event, above) = self.native_parts()?;
        if let (false, Some(event)) = (above, &event) {
            event.show().await?;
        }
        self.widget().set_mapped(true)?;
        let mut first = None;
        if let Some(child) = self.child().map(|child| child.widget_state()) {
            if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                first = child.map().await?;
            }
        }
        if let Some(output) = &output {
            output.show().await?;
        }
        if let (true, Some(event)) = (above, &event) {
            event.show().await?;
        }
        Ok(first)
    }

    async fn unmap_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (output, event, _) = self.native_parts()?;
        let mut first = None;
        if let Some(event) = &event {
            first = Some(event.hide().await?);
        }
        self.widget().set_mapped(false)?;
        if let Some(output) = &output {
            first = first.or(Some(output.hide().await?));
        }
        if let Some(child) = self.child() {
            first = first.or(child.widget_state().unmap().await?);
        }
        Ok(first)
    }

    async fn unrealize_native(&self) -> Result<Option<X11Request>, WidgetNativeError> {
        let (_, event, _) = self.native_parts()?;
        let widget = self.widget();
        let mut first = None;
        if let Some(event) = event {
            if widget.owns_registered_window(&event) {
                widget.unregister_window(&event)?;
            }
            first = event.destroy().await?;
            if let Some(windows) = self.inner.native.borrow_mut().as_mut() {
                windows.event = None;
            }
        }
        first = first.or(widget.unrealize_default().await?);
        drop(self.inner.native.take());
        Ok(first)
    }
}
