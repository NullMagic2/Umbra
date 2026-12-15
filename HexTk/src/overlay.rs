//! Module: hex_toolkit.overlay
//! Purpose: Own stacked concrete children with provider-driven placement and local picking.
//! Created: 2026-10-06
//! Architecture: OwnedWidget claims hold the main child and overlays. The WidgetClass measures the
//! main child, gives every realized overlay its own native child window, places overlays through
//! get-child-position and edge style classes, and draws children. Explicit caller measurement and
//! position providers still produce immutable geometry. GTK3.24.52 gtkoverlay.c, gtkbin.c and
//! gtksizerequest.c (GTK contributors, LGPL-2.0-or-later) inform this independent translation.

use crate::gdk_window::GdkWindow;
use crate::geometry::GdkRectangle;
use crate::geometry::{GeometryError, PixelRect};
use crate::identity::OwnerId;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetNativeClassFuture,
    WidgetNativeError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{
    WidgetAlignment, WidgetAxisAllocation, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection,
    WidgetLayoutError, WidgetLayoutProperties, WidgetRequestMode,
};
use crate::widget_object::{OwnedWidget, WeakOwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

const BORDER_EDGES: i32 = 2;
/// GTK edge style classes, in OverlayEdges field order.
const OVERLAY_EDGE_CLASSES: [&str; 4] = ["left", "right", "top", "bottom"];

/// Owned slot role; the main child always precedes overlays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayChildRole {
    Main,
    Overlay,
}

/// Owner-scoped, nonreused admission; reordering preserves identity.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct OverlayChildId {
    owner: OwnerId,
    sequence: u64,
}

/// One admitted child and its local pass-through policy.
#[derive(Clone)]
pub struct OverlayChildSnapshot {
    pub id: OverlayChildId,
    pub object: OwnedWidget,
    pub widget: WidgetState,
    pub role: OverlayChildRole,
    /// Skip this overlay in local hit selection; always false for main.
    pub pass_through: bool,
    handler: HandlerId,
    /// Native child window of a realized overlay; never present for main.
    window: Option<GdkWindow>,
}

#[derive(Clone)]
pub struct OverlaySnapshot {
    /// Main first, then overlays from bottom to top.
    pub children: Vec<OverlayChildSnapshot>,
    pub border_width: u16,
    /// Explicit owner direction; child capabilities resolve overlay alignment.
    pub direction: WidgetLayoutDirection,
}

impl OverlaySnapshot {
    pub fn main(&self) -> Option<&OverlayChildSnapshot> {
        self.children
            .first()
            .filter(|child| child.role == OverlayChildRole::Main)
    }

    pub fn overlays(&self) -> &[OverlayChildSnapshot] {
        &self.children[usize::from(self.main().is_some())..]
    }
}

/// Committed changes, with final overlay indices.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OverlayChangeKind {
    Added(OverlayChildId),
    Removed(OverlayChildId),
    Reordered {
        id: OverlayChildId,
        /// Previous overlay-only index.
        old_index: usize,
        /// Resulting overlay-only index.
        new_index: usize,
    },
    /// Local pass-through policy changed.
    PassThrough(OverlayChildId),
    BorderWidth,
    Direction,
    Destroyed,
}

#[derive(Debug)]
pub enum OverlayError {
    Widget(WidgetError),
    Parent(WidgetParentError),
    ForeignChild,
    /// Admission was removed or never issued.
    MissingChild,
    MainOccupied,
    /// Constrained size is outside the supported preferred-request domain.
    InvalidConstraint,
    InvalidPosition,
    /// Every admitted child must have exactly one mode/direction capability.
    InvalidCapabilities,
    /// Signed GTK coordinate/extent arithmetic cannot be represented.
    ArithmeticOverflow,
    WidgetLayout(WidgetLayoutError),
    Request(LayoutError),
    Geometry(GeometryError),
    /// Application provider rejected a query without a partial geometry result.
    ProviderRejected(String),
    Class(WidgetClassError),
    Native(WidgetNativeError),
}

impl fmt::Display for OverlayError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "overlay layout rejected: {self:?}")
    }
}

impl std::error::Error for OverlayError {}

impl From<WidgetError> for OverlayError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetClassError> for OverlayError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<WidgetNativeError> for OverlayError {
    fn from(error: WidgetNativeError) -> Self {
        Self::Native(error)
    }
}

impl From<WidgetParentError> for OverlayError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

impl From<WidgetLayoutError> for OverlayError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::WidgetLayout(error)
    }
}

impl From<LayoutError> for OverlayError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

impl From<GeometryError> for OverlayError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    state: RefCell<OverlaySnapshot>,
    next_child: Cell<u64>,
    changed: Signal<OverlayChangeKind>,
    position: HandledSignal<OverlayPositionRequest>,
    base_handler: Cell<Option<HandlerId>>,
    class_error: RefCell<Option<OverlayError>>,
    /// Last get-child-position origin of each overlay window, the raster stand-in for
    /// gdk_window_get_position of the child windows a native overlay moves.
    placements: RefCell<Vec<(OverlayChildId, crate::widget::WidgetWindowOrigin)>>,
    /// Cached `(width, height, quantized_radii)` for each overlay child's X11 bounding shape.
    shaped_bounds: RefCell<Vec<(OverlayChildId, u32, u32, [u32; 4])>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        for child in &self.state.get_mut().children {
            child.widget.disconnect_changed(child.handler);
            child.widget.release_container_parent(self.owner);
        }
    }
}

/// Concrete owning windowless stacked body; removal or last-owner drop detaches children, explicit
/// owner destruction destroys them. Use WeakOverlay in its own signal closures to avoid cycles.
#[derive(Clone)]
pub struct Overlay {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakOverlay {
    inner: Weak<Inner>,
}

impl WeakOverlay {
    pub fn upgrade(&self) -> Option<Overlay> {
        self.inner.upgrade().map(|inner| Overlay { inner })
    }
}

impl Default for Overlay {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Overlay {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    /// gtk_container_add on a GtkOverlay sets the main child (GtkBin add).
    fn add_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildAdditionError> {
        self.add(child)
            .map(drop)
            .map_err(crate::widget_object::WidgetChildAdditionError::class)
    }

    /// gtk_container_remove of the main child or an overlay.
    fn remove_child(
        &self,
        child: &OwnedWidget,
    ) -> Result<(), crate::widget_object::WidgetChildRemovalError> {
        use crate::widget_object::WidgetChildRemovalError;
        let target = child.widget_state();
        let id = self
            .inner
            .state
            .borrow()
            .children
            .iter()
            .find(|entry| entry.widget.shares_state_with(&target))
            .map(|entry| entry.id)
            .ok_or(WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map(drop)
            .map_err(WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let state = self.inner.state.borrow();
        crate::widget_object::collect_show_all_children(
            state.children.iter().map(|child| &child.object),
        )
    }
}

fn shown(child: &OverlayChildSnapshot) -> bool {
    child.widget.is_visible() && !child.widget.is_destroyed()
}

impl Overlay {
    /// Create hidden, sensitive and empty, with zero border.
    pub fn new() -> Self {
        let overlay = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(
                    Rc::new(OverlayWidgetClass(weak.clone())),
                    "GtkOverlay",
                    "overlay",
                ),
                state: RefCell::new(OverlaySnapshot {
                    children: Vec::new(),
                    border_width: 0,
                    direction: WidgetLayoutDirection::LeftToRight,
                }),
                next_child: Cell::new(0),
                changed: Signal::new(),
                position: HandledSignal::new(),
                base_handler: Cell::new(None),
                class_error: RefCell::new(None),
                placements: RefCell::new(Vec::new()),
                shaped_bounds: RefCell::new(Vec::new()),
            }),
        };
        let body = overlay.downgrade();
        overlay
            .widget()
            .set_owned_body_capture(move || body.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = overlay.downgrade();
        let handler = overlay
            .widget()
            .connect_changed(move |change| {
                if let (WidgetChange::Destroyed, Some(overlay)) = (change, weak.upgrade()) {
                    overlay.destroy_children();
                }
            })
            .expect("new overlay base is live");
        overlay.inner.base_handler.set(Some(handler));
        overlay
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakOverlay {
        WeakOverlay {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> OverlaySnapshot {
        self.inner.state.borrow().clone()
    }

    pub fn border_width(&self) -> u16 {
        self.inner.state.borrow().border_width
    }

    pub fn direction(&self) -> WidgetLayoutDirection {
        self.inner.state.borrow().direction
    }

    fn live(&self) -> Result<(), OverlayError> {
        Ok(self.widget().ensure_live()?)
    }

    fn index(&self, state: &OverlaySnapshot, id: OverlayChildId) -> Result<usize, OverlayError> {
        if id.owner != self.inner.owner {
            return Err(OverlayError::ForeignChild);
        }
        let position = state.children.iter().position(|child| child.id == id);
        position.ok_or(OverlayError::MissingChild)
    }

    /// Admit the optional main child. An occupied slot rejects without detaching it.
    pub fn add(&self, object: &OwnedWidget) -> Result<OverlayChildId, OverlayError> {
        self.admit(object, OverlayChildRole::Main)
    }

    /// Append an overlay above existing overlays; pass-through defaults to false.
    pub fn add_overlay(&self, object: &OwnedWidget) -> Result<OverlayChildId, OverlayError> {
        self.admit(object, OverlayChildRole::Overlay)
    }

    fn admit(
        &self,
        object: &OwnedWidget,
        role: OverlayChildRole,
    ) -> Result<OverlayChildId, OverlayError> {
        self.live()?;
        if role == OverlayChildRole::Main && self.inner.state.borrow().main().is_some() {
            return Err(OverlayError::MainOccupied);
        }
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.inner.widget))?;
        widget.claim_container_parent(self.inner.owner, &self.inner.widget)?;
        let sequence = self.inner.next_child.get() + 1;
        self.inner.next_child.set(sequence);
        let id = OverlayChildId {
            owner: self.inner.owner,
            sequence,
        };
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(overlay)) = (change, weak.upgrade()) {
                let _ = overlay.remove(id);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        // GTK gives an overlay added to a realized Overlay its child window before parenting.
        let window = if role == OverlayChildRole::Overlay && self.widget().get_realized() {
            match self.create_child_window(&widget, false) {
                Ok(window) => Some(window),
                Err(error) => {
                    widget.disconnect_changed(handler);
                    widget.release_container_parent(self.inner.owner);
                    return Err(error.into());
                }
            }
        } else {
            None
        };
        let child = OverlayChildSnapshot {
            id,
            object: object.clone(),
            widget,
            role,
            pass_through: false,
            handler,
            window,
        };
        let index = {
            let mut state = self.inner.state.borrow_mut();
            if role == OverlayChildRole::Main {
                state.children.insert(0, child);
                0
            } else {
                state.children.push(child);
                state.children.len() - 1
            }
        };
        transition.publish_now()?;
        self.widget().queue_resize()?;
        if role == OverlayChildRole::Overlay {
            self.notify_indices(index)?;
        }
        self.inner.changed.emit(&OverlayChangeKind::Added(id));
        Ok(id)
    }

    // GTK notifies the index child property of every overlay from start upward.
    fn notify_indices(&self, start: usize) -> Result<(), OverlayError> {
        let widgets: Vec<_> = {
            let state = self.inner.state.borrow();
            let children = state.children.get(start..).unwrap_or_default();
            children.iter().map(|child| child.widget.clone()).collect()
        };
        for widget in widgets {
            widget.child_notify("index")?;
        }
        Ok(())
    }

    /// Main is -1; overlays use their current bottom-to-top index.
    pub fn child_index(&self, id: OverlayChildId) -> Result<i32, OverlayError> {
        let state = self.inner.state.borrow();
        let index = self.index(&state, id)?;
        if state.children[index].role == OverlayChildRole::Main {
            Ok(-1)
        } else {
            Ok((index - usize::from(state.main().is_some())) as i32)
        }
    }

    /// Preserves GTK3.24.52 pre-removal target-link behavior: moving forward to an existing
    /// index inserts before that child; out-of-range indices append. Main requests are ignored.
    pub fn reorder_overlay(
        &self,
        id: OverlayChildId,
        requested_index: i32,
    ) -> Result<(), OverlayError> {
        self.live()?;
        let (old_index, new_index, clamped, widget) = {
            let mut state = self.inner.state.borrow_mut();
            let index = self.index(&state, id)?;
            if state.children[index].role == OverlayChildRole::Main {
                return Ok(());
            }
            let offset = usize::from(state.main().is_some());
            let old_index = index - offset;
            let length = state.children.len() - offset;
            let target = usize::try_from(requested_index).unwrap_or(length);
            let clamped = target.min(length - 1);
            if clamped == old_index {
                return Ok(());
            }
            let new_index = if target >= length {
                length - 1
            } else {
                target - usize::from(old_index < target)
            };
            let moved = state.children.remove(index);
            let widget = moved.widget.clone();
            state.children.insert(offset + new_index, moved);
            (old_index, new_index, clamped, widget)
        };
        // GTK notifies index over the old and clamped requested positions, even past the move.
        let offset = usize::from(self.inner.state.borrow().main().is_some());
        let (first, last) = (old_index.min(clamped), old_index.max(clamped));
        let widgets: Vec<_> = {
            let state = self.inner.state.borrow();
            let moved = state.children.get(offset + first..=offset + last);
            moved
                .unwrap_or_default()
                .iter()
                .map(|child| child.widget.clone())
                .collect()
        };
        for child in widgets {
            child.child_notify("index")?;
        }
        if widget.is_visible() && self.widget().is_visible() {
            self.widget().queue_resize()?;
        }
        self.inner.changed.emit(&OverlayChangeKind::Reordered {
            id,
            old_index,
            new_index,
        });
        Ok(())
    }

    /// Stored pass-through; the main slot always returns false.
    pub fn overlay_pass_through(&self, id: OverlayChildId) -> Result<bool, OverlayError> {
        let state = self.inner.state.borrow();
        Ok(state.children[self.index(&state, id)?].pass_through)
    }

    /// Pass-through child property: the overlay window passes input through, picking skips it,
    /// then pass-through is child-notified. Main-slot writes and equal values are no-ops.
    pub fn set_overlay_pass_through(
        &self,
        id: OverlayChildId,
        pass_through: bool,
    ) -> Result<(), OverlayError> {
        self.live()?;
        let (widget, window) = {
            let mut state = self.inner.state.borrow_mut();
            let index = self.index(&state, id)?;
            let child = &mut state.children[index];
            if child.role == OverlayChildRole::Main {
                return Ok(());
            }
            // gtk_overlay_set_overlay_pass_through child-notifies even an unchanged value.
            if child.pass_through == pass_through {
                let widget = child.widget.clone();
                drop(state);
                widget.child_notify("pass-through")?;
                return Ok(());
            }
            child.pass_through = pass_through;
            (child.widget.clone(), child.window.clone())
        };
        if let Some(window) = window {
            crate::container::wait_window(&window, window.set_pass_through(pass_through))?;
        }
        widget.child_notify("pass-through")?;
        self.inner.changed.emit(&OverlayChangeKind::PassThrough(id));
        Ok(())
    }

    /// Detach and return the body without destroying it; removing a visible main child queues
    /// a resize even if the owner is hidden.
    pub fn remove(&self, id: OverlayChildId) -> Result<OwnedWidget, OverlayError> {
        self.live()?;
        let widget = {
            let state = self.inner.state.borrow();
            state.children[self.index(&state, id)?].widget.clone()
        };
        let was_visible = widget.is_visible();
        let transition = if widget.is_destroyed() {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        let (index, child) = {
            let mut state = self.inner.state.borrow_mut();
            let index = self.index(&state, id)?;
            (index, state.children.remove(index))
        };
        child.widget.release_container_parent(self.inner.owner);
        child.widget.disconnect_changed(child.handler);
        self.inner
            .placements
            .borrow_mut()
            .retain(|(known, _)| *known != id);
        if let Some(transition) = transition {
            transition.publish_now()?;
        }
        if let Some(window) = &child.window {
            let widget = self.widget();
            let retire = crate::container::destroy_widget_child_window(&widget, window);
            window
                .native_display()
                .worker()
                .wait_native(retire)
                .map_err(|error| {
                    WidgetNativeError::Native(crate::gdk_window::GdkWindowError::Worker(error))
                })??;
            if !child.widget.is_destroyed() && !child.widget.get_realized() {
                child.widget.set_parent_window(None)?;
            }
        }
        let main = child.role == OverlayChildRole::Main;
        if was_visible && (main || self.widget().is_visible()) {
            self.widget().queue_resize()?;
        }
        if !main {
            self.notify_indices(index)?;
        }
        self.inner.changed.emit(&OverlayChangeKind::Removed(id));
        Ok(child.object)
    }

    pub fn set_border_width(&self, border_width: u16) -> Result<(), OverlayError> {
        self.live()?;
        let old = std::mem::replace(
            &mut self.inner.state.borrow_mut().border_width,
            border_width,
        );
        if old != border_width {
            self.widget().notify_property("border-width");
            self.widget().queue_resize()?;
            self.inner.changed.emit(&OverlayChangeKind::BorderWidth);
        }
        Ok(())
    }

    /// Set owner direction; each child capability supplies its own resolved direction.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) -> Result<(), OverlayError> {
        self.live()?;
        let old = std::mem::replace(&mut self.inner.state.borrow_mut().direction, direction);
        if old != direction {
            self.widget().queue_resize()?;
            self.inner.changed.emit(&OverlayChangeKind::Direction);
        }
        Ok(())
    }

    fn destroy_children(&self) {
        // Dispose drops every get-child-position handler, those pending in a running emission too.
        self.inner.position.disconnect_all();
        let children = std::mem::take(&mut self.inner.state.borrow_mut().children);
        for child in &children {
            child.widget.release_container_parent(self.inner.owner);
            child.widget.disconnect_changed(child.handler);
        }
        for child in &children {
            child.widget.destroy();
        }
        self.inner.changed.emit(&OverlayChangeKind::Destroyed);
    }

    pub fn connect_changed(&self, callback: impl Fn(&OverlayChangeKind) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }
}

struct OverlayWidgetClass(Weak<Inner>);

impl OverlayWidgetClass {
    fn overlay(&self) -> Option<Overlay> {
        self.0.upgrade().map(|inner| Overlay { inner })
    }

    fn run<T>(&self, fallback: T, step: impl FnOnce(&Overlay) -> Result<T, OverlayError>) -> T {
        let Some(overlay) = self.overlay() else {
            return fallback;
        };
        step(&overlay).unwrap_or_else(|error| {
            overlay.inner.class_error.replace(Some(error));
            fallback
        })
    }

    fn measure(&self, axis: WidgetLayoutAxis, for_size: i32) -> WidgetAxisSize {
        let failed = WidgetAxisSize {
            minimum: -1,
            natural: -1,
        };
        self.run(failed, |overlay| overlay.class_measure(axis, for_size))
    }
}

impl WidgetClass for OverlayWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }

    fn raster_child_window_origin(
        &self,
        _widget: &WidgetState,
        child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        let overlay = self.overlay()?;
        let id = overlay
            .inner
            .state
            .borrow()
            .children
            .iter()
            .find(|entry| {
                entry.role == OverlayChildRole::Overlay && entry.widget.shares_state_with(child)
            })
            .map(|entry| entry.id);
        let placed = id.and_then(|id| {
            let placements = overlay.inner.placements.borrow();
            placements
                .iter()
                .find(|(known, _)| *known == id)
                .map(|(_, origin)| *origin)
        });
        Some(placed.unwrap_or_default())
    }

    fn get_request_mode(&self, _widget: &WidgetState) -> WidgetRequestMode {
        self.run(WidgetRequestMode::ConstantSize, Overlay::class_request_mode)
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

    fn get_preferred_height_for_width(&self, _widget: &WidgetState, width: i32) -> WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical, width)
    }

    // Container realization, then one native child window per overlay.
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        widget.realize_default()?;
        match self.overlay() {
            Some(overlay) => overlay.realize_child_windows(),
            None => Ok(()),
        }
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.map_container_default().await?;
            if let Some(overlay) = self.overlay() {
                for (child, window) in overlay.child_windows() {
                    if child.is_visible() && child.is_child_visible() {
                        window.show().await?;
                    }
                }
            }
            Ok::<_, WidgetNativeError>(first)
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            if let Some(overlay) = self.overlay() {
                for (_, window) in overlay.child_windows() {
                    if window.is_visible().await? {
                        window.hide().await?;
                    }
                }
            }
            widget.unmap_container_default().await
        })
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            let first = widget.unrealize_default().await?;
            if let Some(overlay) = self.overlay() {
                overlay.retire_child_windows().await?;
            }
            Ok::<_, WidgetNativeError>(first)
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.set_allocation(allocation)?;
        let overlay = self.overlay().ok_or(WidgetClassError::StaleOperation)?;
        overlay.allocate_class(allocation).map_err(|error| {
            overlay.inner.class_error.replace(Some(error));
            WidgetClassError::InvalidRequest
        })
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        crate::container::draw_container_children(draw)
    }
}

impl Overlay {
    /// Latest failure of a measurement or allocation class callback.
    pub fn take_class_error(&self) -> Option<OverlayError> {
        self.inner.class_error.borrow_mut().take()
    }

    // Inherited GtkContainer majority over all children, hidden ones included.
    fn class_request_mode(&self) -> Result<WidgetRequestMode, OverlayError> {
        let (mut horizontal, mut vertical) = (0, 0);
        for child in self.snapshot().children {
            match child.widget.request_mode()? {
                WidgetRequestMode::HeightForWidth => horizontal += 1,
                WidgetRequestMode::WidthForHeight => vertical += 1,
                WidgetRequestMode::ConstantSize => {}
            }
        }
        Ok(if horizontal == 0 && vertical == 0 {
            WidgetRequestMode::ConstantSize
        } else if vertical > horizontal {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        })
    }

    // GtkBin request: the visible main child plus both borders; overlays never contribute.
    fn class_measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, OverlayError> {
        let border = i32::from(self.border_width()) * BORDER_EDGES;
        let main = self.snapshot().main().filter(|child| shown(child)).cloned();
        let Some(main) = main else {
            return Ok(WidgetAxisSize {
                minimum: border,
                natural: border,
            });
        };
        let for_size = if for_size < 0 {
            -1
        } else {
            (for_size - border).max(0)
        };
        let size = main.widget.preferred_axis(axis, for_size)?;
        let add = |value: i32| {
            value
                .checked_add(border)
                .ok_or(OverlayError::ArithmeticOverflow)
        };
        Ok(WidgetAxisSize {
            minimum: add(size.minimum)?,
            natural: add(size.natural)?,
        })
    }

    fn child_windows(&self) -> Vec<(WidgetState, GdkWindow)> {
        let state = self.inner.state.borrow();
        let children = state.children.iter();
        children
            .filter_map(|child| Some((child.widget.clone(), child.window.clone()?)))
            .collect()
    }

    // An overlay window is an InputOutput child of the Overlay window at the child allocation,
    // selecting the Overlay's events; the child is parented in it.
    fn create_child_window(
        &self,
        child: &WidgetState,
        pass_through: bool,
    ) -> Result<GdkWindow, WidgetNativeError> {
        let widget = self.widget();
        let parent = widget
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let window = crate::container::create_widget_child_window(
            &widget,
            &parent,
            child.allocation(),
            crate::gdk_event::GdkEventMask::EXPOSURE,
            false,
        )?;
        let configured =
            crate::container::wait_window(&window, window.set_pass_through(pass_through))
                .and_then(|()| child.set_parent_window(Some(window.clone())));
        if let Err(error) = configured {
            let _ = crate::container::wait_window(&window, window.destroy());
            return Err(error);
        }
        Ok(window)
    }

    fn realize_child_windows(&self) -> Result<(), WidgetNativeError> {
        let pending: Vec<_> = {
            let state = self.inner.state.borrow();
            let overlays = state.overlays().iter();
            overlays
                .filter(|child| child.window.is_none())
                .map(|child| (child.id, child.widget.clone(), child.pass_through))
                .collect()
        };
        for (id, child, pass_through) in pending {
            let window = self.create_child_window(&child, pass_through)?;
            let mut state = self.inner.state.borrow_mut();
            if let Some(entry) = state.children.iter_mut().find(|entry| entry.id == id) {
                entry.window = Some(window);
            }
        }
        Ok(())
    }

    async fn retire_child_windows(&self) -> Result<(), WidgetNativeError> {
        let retired: Vec<_> = {
            let mut state = self.inner.state.borrow_mut();
            let children = state.children.iter_mut();
            children
                .filter_map(|child| Some((child.widget.clone(), child.window.take()?)))
                .collect()
        };
        let widget = self.widget();
        for (child, window) in retired {
            crate::container::destroy_widget_child_window(&widget, &window).await?;
            if !child.is_destroyed() && !child.get_realized() {
                child.set_parent_window(None)?;
            }
        }
        Ok(())
    }

    // Main takes the whole allocation; each overlay's window is shown (raised in list order) or
    // hidden, moved to its get-child-position place, and the child allocated at its origin.
    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), OverlayError> {
        let snapshot = self.snapshot();
        if let Some(main) = snapshot.main().filter(|child| child.widget.is_visible()) {
            main.widget.size_allocate(allocation)?;
        }
        let reference = self.main_reference(&snapshot)?;
        let mapped = self.widget().get_mapped();
        let overlay_count = snapshot.overlays().len();
        for child in snapshot.overlays() {
            if let (true, Some(window)) = (mapped, &child.window) {
                if child.widget.is_visible() {
                    if overlay_count > 1 || !window.is_logically_mapped() {
                        crate::container::wait_window(window, window.show())?;
                    }
                } else if window.is_logically_mapped() {
                    crate::container::wait_window(window, window.hide())?;
                    // Virtual Wayland children share the parent's pixels.
                    // Unmapping one does not generate an X11 expose below it.
                    if window.native_display().worker().is_wayland() {
                        if let Some(main) = snapshot.main() {
                            main.widget.queue_draw()?;
                        }
                    }
                }
            }
            if !child.widget.is_visible() {
                continue;
            }
            let rectangle = self.class_child_position(child, allocation, reference)?;
            let mut placed = GdkRectangle {
                x: narrow(rectangle.x())?,
                y: narrow(rectangle.y())?,
                width: narrow(i64::from(rectangle.width()))?,
                height: narrow(i64::from(rectangle.height()))?,
            };
            self.update_edge_classes(child, placed, allocation)?;
            if !self.widget().get_has_window() {
                placed.x = placed.x.saturating_add(allocation.x);
                placed.y = placed.y.saturating_add(allocation.y);
            }
            {
                let origin = crate::widget::WidgetWindowOrigin {
                    x: placed.x,
                    y: placed.y,
                };
                let mut placements = self.inner.placements.borrow_mut();
                placements.retain(|(id, _)| *id != child.id);
                placements.push((child.id, origin));
            }
            if let Some(window) = &child.window {
                crate::container::wait_window(
                    window,
                    window.move_resize(
                        f64::from(placed.x),
                        f64::from(placed.y),
                        f64::from(placed.width),
                        f64::from(placed.height),
                    ),
                )?;
                self.sync_overlay_corner_shape(child, window, placed);
            }
            child.widget.size_allocate(GdkRectangle {
                x: 0,
                y: 0,
                width: placed.width,
                height: placed.height,
            })?;
        }
        Ok(())
    }

    /// Clip an overlay child's native X11 subwindow to its CSS `border-radius` so corners
    /// outside rounded floating overlays reveal underlying widgets cleanly instead of opaque
    /// rectangular patches.
    fn sync_overlay_corner_shape(
        &self,
        child: &OverlayChildSnapshot,
        window: &GdkWindow,
        placed: GdkRectangle,
    ) {
        let width = placed.width.max(0) as u32;
        let height = placed.height.max(0) as u32;
        let radii = child
            .widget
            .get_style_context()
            .ok()
            .and_then(|ctx| ctx.capture().ok())
            .map(|snap| {
                let css = snap.computed();
                let (w, h) = (f64::from(width), f64::from(height));
                let resolve = |corner: crate::css::CssCornerRadius| {
                    corner.x.resolve(w).min(corner.y.resolve(h)).max(0.0)
                };
                [
                    resolve(css.border_radii.top_left),
                    resolve(css.border_radii.top_right),
                    resolve(css.border_radii.bottom_right),
                    resolve(css.border_radii.bottom_left),
                ]
            })
            .unwrap_or([0.0; 4]);
        let key = radii.map(|r| (r.clamp(0.0, 4096.0) * 16.0).round() as u32);
        let has_radius = key.iter().any(|&v| v > 0);
        let mut cache = self.inner.shaped_bounds.borrow_mut();
        let previous = cache.iter().find(|(id, _, _, _)| *id == child.id).copied();
        if previous == Some((child.id, width, height, key)) {
            return;
        }
        if !has_radius && previous.is_none() {
            return;
        }
        if window
            .queue_rounded_bounding_shape(width, height, radii)
            .is_ok()
        {
            cache.retain(|(id, _, _, _)| *id != child.id);
            if has_radius {
                cache.push((child.id, width, height, key));
            }
        }
    }

    // GTK main allocation: a ScrolledWindow main child exposes its content child's area,
    // otherwise the whole Overlay; coordinates are Overlay-local.
    fn main_reference(&self, snapshot: &OverlaySnapshot) -> Result<PixelRect, OverlayError> {
        let allocation = self.widget().allocation();
        let whole = PixelRect::new(
            0,
            0,
            allocation.width.max(0) as u32,
            allocation.height.max(0) as u32,
        )?;
        let Some(main) = snapshot.main() else {
            return Ok(whole);
        };
        let scrolled = main
            .object
            .downcast_ref::<crate::scrolled_window::ScrolledWindow>()
            .and_then(crate::scrolled_window::ScrolledWindow::child);
        let Some(content) = scrolled.map(|child| child.widget_state()) else {
            return Ok(whole);
        };
        let (x, y) = content
            .translate_coordinates(&main.widget, 0, 0)?
            .unwrap_or((0, 0));
        Ok(PixelRect::new(
            i64::from(x),
            i64::from(y),
            content.allocated_width().max(0) as u32,
            content.allocated_height().max(0) as u32,
        )?)
    }

    fn class_child_position(
        &self,
        child: &OverlayChildSnapshot,
        allocation: GdkRectangle,
        reference: PixelRect,
    ) -> Result<PixelRect, OverlayError> {
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            allocation.width.max(0) as u32,
            allocation.height.max(0) as u32,
        )?;
        let layout = child.widget.layout_properties();
        let direction = child.widget.direction();
        let query = OverlayPositionQuery {
            id: child.id,
            object: child.object.downgrade(),
            bounds,
            reference,
            layout,
            direction,
        };
        self.get_child_position(&query, || {
            let (minimum, natural) = child.widget.get_preferred_size()?;
            let extent = |value: i32| value.max(0) as u32;
            default_position(
                reference,
                (extent(minimum.width), extent(minimum.height)),
                (extent(natural.width), extent(natural.height)),
                layout,
                direction,
            )
        })
    }

    // GTK left/right/top/bottom classes mark overlays touching an Overlay edge with their
    // start or end alignment.
    fn update_edge_classes(
        &self,
        child: &OverlayChildSnapshot,
        placed: GdkRectangle,
        allocation: GdkRectangle,
    ) -> Result<(), OverlayError> {
        let local = PixelRect::new(
            i64::from(placed.x),
            i64::from(placed.y),
            placed.width.max(0) as u32,
            placed.height.max(0) as u32,
        )?;
        let owner = PixelRect::new(
            0,
            0,
            allocation.width.max(0) as u32,
            allocation.height.max(0) as u32,
        )?;
        let edges = edge_flags(
            local,
            owner,
            child.widget.layout_properties(),
            child.widget.direction(),
        );
        let context = child
            .widget
            .get_style_context()
            .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
        let wanted = [edges.left, edges.right, edges.top, edges.bottom];
        for (class, wanted) in OVERLAY_EDGE_CLASSES.into_iter().zip(wanted) {
            if wanted && !context.has_class(class) {
                context
                    .add_class(class)
                    .map_err(|error| WidgetClassError::Style(Box::new(error.into())))?;
            } else if !wanted && context.has_class(class) {
                context.remove_class(class);
            }
        }
        Ok(())
    }
}

/// One explicit mode/direction capability per admission, including hidden children.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayChildCapability {
    pub id: OverlayChildId,
    pub mode: WidgetRequestMode,
    /// Caller-resolved child direction.
    pub direction: WidgetLayoutDirection,
}

/// Preferred-size query: return the child's full effective request (adjustments included,
/// never applied twice by Overlay); Some is the counterpart size.
#[derive(Clone)]
pub struct OverlayMeasureQuery {
    pub id: OverlayChildId,
    pub object: WeakOwnedWidget,
    pub axis: WidgetLayoutAxis,
    pub for_size: Option<u32>,
    pub mode: WidgetRequestMode,
    pub layout: WidgetLayoutProperties,
    /// Resolved child direction.
    pub direction: WidgetLayoutDirection,
}

/// Owner-local, margin-inclusive placement query for one overlay.
#[derive(Clone)]
pub struct OverlayPositionQuery {
    pub id: OverlayChildId,
    pub object: WeakOwnedWidget,
    pub bounds: PixelRect,
    pub reference: PixelRect,
    pub layout: WidgetLayoutProperties,
    /// Resolved child direction.
    pub direction: WidgetLayoutDirection,
}

struct OverlayPositionRequest {
    query: OverlayPositionQuery,
    result: RefCell<Option<Result<PixelRect, OverlayError>>>,
}

impl Overlay {
    /// A handler returning Some rectangle or an error decides the placement and stops delivery.
    pub fn connect_get_child_position(
        &self,
        callback: impl Fn(&OverlayPositionQuery) -> Result<Option<PixelRect>, OverlayError> + 'static,
    ) -> HandlerId {
        self.inner.position.connect(move |request| {
            let result = match callback(&request.query) {
                Ok(None) => return false,
                Ok(Some(rectangle)) => check_rectangle(rectangle).map(|()| rectangle),
                Err(error) => Err(error),
            };
            request.result.replace(Some(result));
            true
        })
    }

    pub fn disconnect_get_child_position(&self, handler: HandlerId) -> bool {
        self.inner.position.disconnect(handler)
    }

    /// GTK get-child-position: handlers run first; when none decides, default places the child.
    pub fn get_child_position(
        &self,
        query: &OverlayPositionQuery,
        default: impl FnOnce() -> Result<PixelRect, OverlayError>,
    ) -> Result<PixelRect, OverlayError> {
        self.live()?;
        {
            let state = self.inner.state.borrow();
            if state.children[self.index(&state, query.id)?].role != OverlayChildRole::Overlay {
                return Err(OverlayError::ForeignChild);
            }
        }
        let request = OverlayPositionRequest {
            query: query.clone(),
            result: RefCell::new(None),
        };
        let rectangle = match self.inner.position.emit_handled(&request) {
            Some(_) => request
                .result
                .take()
                .ok_or(OverlayError::InvalidPosition)??,
            None => default()?,
        };
        check_rectangle(rectangle)?;
        Ok(rectangle)
    }

    /// Inherited GtkContainer majority: HFW wins a nonzero tie, including hidden children.
    pub fn request_mode(
        &self,
        capabilities: &[OverlayChildCapability],
    ) -> Result<WidgetRequestMode, OverlayError> {
        Ok(Operation::new(self, capabilities)?.mode())
    }

    /// Main-child-only preferred sizing with GtkBin border, counterpart adjustment and owner
    /// base properties; class/CSS measurement comes from the child provider.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        capabilities: &[OverlayChildCapability],
        mut provider: impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
    ) -> Result<WidgetAxisSize, OverlayError> {
        Operation::new(self, capabilities)?.request(axis, for_size, &mut provider)
    }

    /// Prepare dispatch/clip rectangles. The optional owner-local reference (default: owner
    /// bounds) must fit the owner; position providers returning None use combined sizing.
    pub fn allocate(
        &self,
        parent_bounds: PixelRect,
        reference: Option<PixelRect>,
        capabilities: &[OverlayChildCapability],
        mut measure: impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
        mut position: impl FnMut(&OverlayPositionQuery) -> Result<Option<PixelRect>, OverlayError>,
    ) -> Result<OverlayGeometry, OverlayError> {
        check_rectangle(parent_bounds)?;
        if let Some(reference) = reference {
            check_rectangle(reference)?;
        }
        let mut operation = Operation::new(self, capabilities)?;
        let mode = operation.mode();
        let (horizontal, vertical) = if mode == WidgetRequestMode::HeightForWidth {
            let horizontal = operation.request(WidgetLayoutAxis::Horizontal, None, &mut measure)?;
            let width = Some(parent_bounds.width());
            let vertical = operation.request(WidgetLayoutAxis::Vertical, width, &mut measure)?;
            (horizontal, vertical)
        } else {
            let vertical = operation.request(WidgetLayoutAxis::Vertical, None, &mut measure)?;
            let height = Some(parent_bounds.height());
            let horizontal =
                operation.request(WidgetLayoutAxis::Horizontal, height, &mut measure)?;
            (horizontal, vertical)
        };
        let bounds = operation.adjust_bounds(parent_bounds, horizontal, vertical)?;
        let local_bounds = PixelRect::new(0, 0, bounds.width(), bounds.height())?;
        let reference = reference.unwrap_or(local_bounds);
        if reference.x() < 0
            || reference.y() < 0
            || reference.right() > i64::from(bounds.width())
            || reference.bottom() > i64::from(bounds.height())
        {
            return Err(OverlayError::InvalidPosition);
        }
        let reference_global = reference.translated(bounds.x(), bounds.y())?;
        check_rectangle(reference_global)?;
        let mut children = Vec::new();
        for child in operation.snapshot.children.clone() {
            if !shown(&child) {
                continue;
            }
            let drawable = child.widget.is_effectively_visible();
            if child.role == OverlayChildRole::Main {
                children.push(OverlayChildAllocation {
                    id: child.id,
                    role: child.role,
                    dispatch: bounds,
                    clip: bounds,
                    local: local_bounds,
                    edges: OverlayEdges::default(),
                    drawable,
                    pass_through: false,
                });
                continue;
            }
            let capability = operation.capability(child.id)?;
            let layout = child.widget.layout_properties();
            let query = OverlayPositionQuery {
                id: child.id,
                object: child.object.downgrade(),
                bounds,
                reference,
                layout,
                direction: capability.direction,
            };
            let rectangle = self.get_child_position(&query, || match position(&query)? {
                Some(rectangle) => check_rectangle(rectangle).map(|()| rectangle),
                None => {
                    let (minimum, natural) = operation.preferred(&child, &mut measure)?;
                    default_position(reference, minimum, natural, layout, capability.direction)
                }
            })?;
            let dispatch = rectangle.translated(bounds.x(), bounds.y())?;
            check_rectangle(dispatch)?;
            let margins = layout.margins();
            let left = i64::from(margins.start(capability.direction));
            let right = i64::from(margins.end(capability.direction));
            let top = i64::from(margins.top);
            let bottom = i64::from(margins.bottom);
            let width = i64::from(rectangle.width()) - left - right;
            let height = i64::from(rectangle.height()) - top - bottom;
            if width < 0 || height < 0 {
                return Err(OverlayError::InvalidPosition);
            }
            let (width, height) = (narrow(width)? as u32, narrow(height)? as u32);
            let clip = PixelRect::new(dispatch.x() + left, dispatch.y() + top, width, height)?;
            let local = PixelRect::new(-left, -top, rectangle.width(), rectangle.height())?;
            check_rectangle(clip)?;
            check_rectangle(local)?;
            children.push(OverlayChildAllocation {
                id: child.id,
                role: child.role,
                dispatch,
                clip,
                local,
                edges: edge_flags(clip, reference_global, layout, capability.direction),
                drawable,
                pass_through: child.pass_through,
            });
        }
        Ok(OverlayGeometry {
            bounds,
            reference,
            children,
            request_mode: mode,
            drawable: self.widget().is_effectively_visible(),
        })
    }

    /// Pick the topmost eligible overlay (skipping pass-through), then main; half-open margin-inset
    /// clips govern overlays. Local routing only, not GDK window/descendant dispatch.
    pub fn pick(
        &self,
        geometry: &OverlayGeometry,
        x: i64,
        y: i64,
    ) -> Result<Option<OverlayHit>, OverlayError> {
        self.widget().ensure_interactive()?;
        let state = self.inner.state.borrow();
        for allocation in geometry.children.iter().rev() {
            if allocation.pass_through || !allocation.drawable || !contains(allocation.clip, x, y) {
                continue;
            }
            let Some(child) = state
                .children
                .iter()
                .find(|child| child.id == allocation.id)
            else {
                continue;
            };
            if child.widget.ensure_interactive().is_err() {
                continue;
            }
            let offset = |value: i64, origin: i64| {
                value
                    .checked_sub(origin)
                    .ok_or(OverlayError::ArithmeticOverflow)
            };
            return Ok(Some(OverlayHit {
                id: child.id,
                role: child.role,
                object: child.object.clone(),
                x: offset(x, allocation.dispatch.x())?,
                y: offset(y, allocation.dispatch.y())?,
            }));
        }
        Ok(None)
    }
}

/// Source-derived edge attachment intent, without mutating CSS classes. Start/End
/// apply only after direction resolution; Fill/Center produce no edge flag.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OverlayEdges {
    pub left: bool,
    pub right: bool,
    pub top: bool,
    pub bottom: bool,
}

/// Child geometry, bottom-to-top: dispatch is parent-local and margin-inclusive, clip is the
/// margin-inset window equivalent. Custom placements may escape owner bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OverlayChildAllocation {
    pub id: OverlayChildId,
    pub role: OverlayChildRole,
    pub dispatch: PixelRect,
    pub clip: PixelRect,
    /// Native-window-equivalent child dispatch rectangle.
    pub local: PixelRect,
    pub edges: OverlayEdges,
    pub drawable: bool,
    /// Local input pass-through policy.
    pub pass_through: bool,
}

/// Plain geometry without live widget handles.
#[derive(Clone, Debug)]
pub struct OverlayGeometry {
    /// Owner bounds after shared base adjustment/fallback/one-pixel floor.
    pub bounds: PixelRect,
    pub reference: PixelRect,
    /// Main first, then visible overlay dispatch rectangles.
    pub children: Vec<OverlayChildAllocation>,
    pub request_mode: WidgetRequestMode,
    pub drawable: bool,
}

/// Admission picked at a local point; coordinates are relative to the margin-inclusive dispatch.
#[derive(Clone)]
pub struct OverlayHit {
    pub id: OverlayChildId,
    pub role: OverlayChildRole,
    pub object: OwnedWidget,
    pub x: i64,
    pub y: i64,
}

fn narrow(value: i64) -> Result<i32, OverlayError> {
    i32::try_from(value).map_err(|_| OverlayError::ArithmeticOverflow)
}

fn check_rectangle(rectangle: PixelRect) -> Result<(), OverlayError> {
    if rectangle.width() > MAX_PIXEL_COUNT || rectangle.height() > MAX_PIXEL_COUNT {
        return Err(OverlayError::ArithmeticOverflow);
    }
    narrow(rectangle.x())?;
    narrow(rectangle.y())?;
    narrow(rectangle.right())?;
    narrow(rectangle.bottom())?;
    Ok(())
}

fn effective_alignment(
    alignment: WidgetAlignment,
    direction: WidgetLayoutDirection,
) -> WidgetAlignment {
    match (alignment, direction) {
        (WidgetAlignment::Start, WidgetLayoutDirection::RightToLeft) => WidgetAlignment::End,
        (WidgetAlignment::End, WidgetLayoutDirection::RightToLeft) => WidgetAlignment::Start,
        _ => alignment,
    }
}

fn default_position(
    reference: PixelRect,
    minimum: (u32, u32),
    natural: (u32, u32),
    layout: WidgetLayoutProperties,
    direction: WidgetLayoutDirection,
) -> Result<PixelRect, OverlayError> {
    let axis = |origin: i64,
                available: u32,
                minimum: u32,
                natural: u32,
                alignment|
     -> Result<(i64, u32), OverlayError> {
        let mut size = minimum.max(available.min(natural));
        let offset = match alignment {
            WidgetAlignment::Start => 0,
            WidgetAlignment::Fill => {
                size = size.max(available);
                0
            }
            WidgetAlignment::Center => i64::from(available / 2) - i64::from(size / 2),
            WidgetAlignment::End => i64::from(available) - i64::from(size),
            WidgetAlignment::Baseline => return Err(OverlayError::InvalidPosition),
        };
        Ok((origin + offset, size))
    };
    let horizontal = effective_alignment(layout.horizontal_alignment(), direction);
    let (x, width) = axis(
        reference.x(),
        reference.width(),
        minimum.0,
        natural.0,
        horizontal,
    )?;
    let (y, height) = axis(
        reference.y(),
        reference.height(),
        minimum.1,
        natural.1,
        layout.vertical_alignment(),
    )?;
    let result = PixelRect::new(x, y, width, height)?;
    check_rectangle(result)?;
    Ok(result)
}

fn edge_flags(
    rectangle: PixelRect,
    reference: PixelRect,
    layout: WidgetLayoutProperties,
    direction: WidgetLayoutDirection,
) -> OverlayEdges {
    let horizontal = effective_alignment(layout.horizontal_alignment(), direction);
    let vertical = layout.vertical_alignment();
    OverlayEdges {
        left: horizontal == WidgetAlignment::Start && rectangle.x() == reference.x(),
        right: horizontal == WidgetAlignment::End && rectangle.right() == reference.right(),
        top: vertical == WidgetAlignment::Start && rectangle.y() == reference.y(),
        bottom: vertical == WidgetAlignment::End && rectangle.bottom() == reference.bottom(),
    }
}

type MeasureCacheEntry = (OverlayChildId, WidgetLayoutAxis, Option<u32>, RequestedSize);

// One layout pass over the current children; repeated provider queries hit the cache.
struct Operation {
    snapshot: OverlaySnapshot,
    owner_layout: WidgetLayoutProperties,
    capabilities: Vec<OverlayChildCapability>,
    cache: Vec<MeasureCacheEntry>,
}

impl Operation {
    fn new(
        overlay: &Overlay,
        capabilities: &[OverlayChildCapability],
    ) -> Result<Self, OverlayError> {
        overlay.live()?;
        let snapshot = overlay.snapshot();
        let mut owned = capabilities.to_vec();
        owned.sort_unstable_by_key(|capability| capability.id);
        let mut ids: Vec<_> = snapshot.children.iter().map(|child| child.id).collect();
        ids.sort_unstable();
        if owned.len() != ids.len()
            || owned
                .iter()
                .zip(ids)
                .any(|(capability, id)| capability.id != id)
        {
            return Err(OverlayError::InvalidCapabilities);
        }
        Ok(Self {
            snapshot,
            owner_layout: overlay.widget().layout_properties(),
            capabilities: owned,
            cache: Vec::new(),
        })
    }

    fn mode(&self) -> WidgetRequestMode {
        let count = |mode| {
            let capabilities = self.capabilities.iter();
            capabilities
                .filter(|capability| capability.mode == mode)
                .count()
        };
        let horizontal = count(WidgetRequestMode::HeightForWidth);
        let vertical = count(WidgetRequestMode::WidthForHeight);
        if horizontal == 0 && vertical == 0 {
            WidgetRequestMode::ConstantSize
        } else if vertical > horizontal {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        }
    }

    fn capability(&self, id: OverlayChildId) -> Result<OverlayChildCapability, OverlayError> {
        let index = self
            .capabilities
            .binary_search_by_key(&id, |capability| capability.id)
            .map_err(|_| OverlayError::InvalidCapabilities)?;
        Ok(self.capabilities[index])
    }

    fn query(
        &mut self,
        child: &OverlayChildSnapshot,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
    ) -> Result<RequestedSize, OverlayError> {
        let cached = self.cache.iter().find(|(id, cached_axis, size, _)| {
            *id == child.id && *cached_axis == axis && *size == for_size
        });
        if let Some((.., request)) = cached {
            return Ok(*request);
        }
        let capability = self.capability(child.id)?;
        let request = provider(&OverlayMeasureQuery {
            id: child.id,
            object: child.object.downgrade(),
            axis,
            for_size,
            mode: capability.mode,
            layout: child.widget.layout_properties(),
            direction: capability.direction,
        })?;
        self.cache.push((child.id, axis, for_size, request));
        Ok(request)
    }

    fn raw_request(
        &mut self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
    ) -> Result<WidgetAxisSize, OverlayError> {
        let Some(child) = self.snapshot.main().filter(|child| shown(child)).cloned() else {
            return Ok(WidgetAxisSize {
                minimum: 0,
                natural: 0,
            });
        };
        let border = u32::from(self.snapshot.border_width) * BORDER_EDGES as u32;
        let for_size = for_size
            .map(|size| {
                size.checked_sub(border)
                    .ok_or(OverlayError::InvalidConstraint)
            })
            .transpose()?;
        let request = self.query(&child, axis, for_size, provider)?;
        Ok(WidgetAxisSize {
            minimum: narrow(i64::from(request.minimum()))?,
            natural: narrow(i64::from(request.natural()))?,
        })
    }

    // GtkBin request: main child request plus border, then the owner's base adjustment.
    fn request(
        &mut self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
    ) -> Result<WidgetAxisSize, OverlayError> {
        let adjusted = if let Some(for_size) = for_size {
            let other = match axis {
                WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
                WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
            };
            let request = self.raw_request(other, None, provider)?;
            let request = self.adjust_request(other, request)?;
            let adjusted = self.owner_layout.adjust_size_allocation(
                other,
                self.snapshot.direction,
                WidgetAxisAllocation {
                    request,
                    position: 0,
                    size: narrow(i64::from(for_size))?,
                },
            )?;
            let size = adjusted.size.max(adjusted.request.minimum);
            Some(u32::try_from(size).map_err(|_| OverlayError::InvalidConstraint)?)
        } else {
            None
        };
        let request = self.raw_request(axis, adjusted, provider)?;
        self.adjust_request(axis, request)
    }

    fn preferred(
        &mut self,
        child: &OverlayChildSnapshot,
        provider: &mut impl FnMut(&OverlayMeasureQuery) -> Result<RequestedSize, OverlayError>,
    ) -> Result<((u32, u32), (u32, u32)), OverlayError> {
        let (first, second) = match self.capability(child.id)?.mode {
            WidgetRequestMode::HeightForWidth => {
                (WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical)
            }
            _ => (WidgetLayoutAxis::Vertical, WidgetLayoutAxis::Horizontal),
        };
        let base = self.query(child, first, None, provider)?;
        let minimum = self.query(child, second, Some(base.minimum()), provider)?;
        let natural = self.query(child, second, Some(base.natural()), provider)?;
        let (minimum, natural) = (minimum.minimum(), natural.natural());
        Ok(if first == WidgetLayoutAxis::Horizontal {
            ((base.minimum(), minimum), (base.natural(), natural))
        } else {
            ((minimum, base.minimum()), (natural, base.natural()))
        })
    }

    fn adjust_request(
        &self,
        axis: WidgetLayoutAxis,
        mut request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, OverlayError> {
        let border = i32::from(self.snapshot.border_width) * BORDER_EDGES;
        let add = |value: i32| {
            value
                .checked_add(border)
                .ok_or(OverlayError::ArithmeticOverflow)
        };
        request.minimum = add(request.minimum)?;
        request.natural = add(request.natural)?;
        Ok(self.owner_layout.adjust_size_request(axis, request)?)
    }

    // Base allocation adjustment; a result outside the parent falls back to the parent bounds.
    fn adjust_bounds(
        &self,
        parent: PixelRect,
        horizontal: WidgetAxisSize,
        vertical: WidgetAxisSize,
    ) -> Result<PixelRect, OverlayError> {
        let axis = |position: i64,
                    size: u32,
                    request: WidgetAxisSize,
                    axis|
         -> Result<WidgetAxisAllocation, OverlayError> {
            Ok(self.owner_layout.adjust_size_allocation(
                axis,
                self.snapshot.direction,
                WidgetAxisAllocation {
                    request,
                    position: narrow(position)?,
                    size: narrow(i64::from(size))?,
                },
            )?)
        };
        let horizontal = axis(
            parent.x(),
            parent.width(),
            horizontal,
            WidgetLayoutAxis::Horizontal,
        )?;
        let vertical = axis(
            parent.y(),
            parent.height(),
            vertical,
            WidgetLayoutAxis::Vertical,
        )?;
        let x = i64::from(horizontal.position);
        let y = i64::from(vertical.position);
        let inside = x >= parent.x()
            && y >= parent.y()
            && x + i64::from(horizontal.size) <= parent.right()
            && y + i64::from(vertical.size) <= parent.bottom();
        let result = if inside {
            PixelRect::new(
                x,
                y,
                horizontal.size.max(1) as u32,
                vertical.size.max(1) as u32,
            )?
        } else {
            PixelRect::new(
                parent.x(),
                parent.y(),
                parent.width().max(1),
                parent.height().max(1),
            )?
        };
        check_rectangle(result)?;
        Ok(result)
    }
}

fn contains(rectangle: PixelRect, x: i64, y: i64) -> bool {
    x >= rectangle.x() && y >= rectangle.y() && x < rectangle.right() && y < rectangle.bottom()
}
