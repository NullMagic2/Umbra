//! Module: hex_toolkit.fixed
//! Purpose: Own fixed-position concrete children and their minimum-size allocation.
//! Created: 2026-10-06
//! Architecture: Concrete WidgetClass requests, allocations, native lifecycle and drawing consume
//! the actual child bodies; LayoutCanvas adds GtkLayout's outer and bin windows, virtual extents
//! and adjustments. GTK3.24.52 gtkfixed.c, gtklayout.c, gtkcontainer.c and gtksizerequest.c (GTK
//! contributors, LGPL-2.0-or-later) inform this independent translation. Async admission forwards
//! actual realize/map classes. Literal coordinates never mirror.

use crate::adjustment::{Adjustment, AdjustmentError};
use crate::gdk_event::GdkEventMask;
use crate::gdk_window::{GdkWindow, GdkWindowError};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::identity::OwnerId;
use crate::signal::HandlerId;
use crate::widget::{
    WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError, WidgetNativeClassFuture,
    WidgetNativeError, WidgetParentError, WidgetState,
};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis};
use crate::widget_object::{OwnedWidget, WidgetChildRemovalError, WidgetObject};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

const BORDER_EDGES: i32 = 2;

/// Owner-scoped admission identity; movement preserves identity and order.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct FixedChildId {
    owner: OwnerId,
    sequence: u64,
}

#[derive(Debug)]
pub enum FixedError {
    Widget(WidgetError),
    Class(WidgetClassError),
    Parent(WidgetParentError),
    ForeignChild,
    /// Admission was removed or never issued.
    MissingChild,
    /// More children than MAX_FIXED_GEOMETRY_CHILDREN for one geometry capture.
    TooManyChildren,
    /// A provider returned a negative request.
    InvalidRequest,
    /// The Fixed, a child or the ancestry changed while the providers ran.
    Stale(crate::widget_object::WidgetAncestryError),
}

/// Children one geometry capture admits.
pub const MAX_FIXED_GEOMETRY_CHILDREN: usize = 4096;

/// Provider query for one visible child's minimum request.
#[derive(Clone)]
pub struct FixedGeometryQuery {
    pub id: FixedChildId,
    pub widget: WidgetState,
}

/// One visible child placed at border plus its literal position, sized by its minimum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FixedChildGeometry {
    pub id: FixedChildId,
    pub rectangle: GdkRectangle,
}

/// Owned child geometry relative to the Fixed origin, with the provider calls it took (one per
/// visible child: repeated queries of a child reuse its first answer).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FixedGeometry {
    pub children: Vec<FixedChildGeometry>,
    pub provider_calls: usize,
}

impl fmt::Display for FixedError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "fixed layout rejected: {self:?}")
    }
}

impl std::error::Error for FixedError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Class(error) => Some(error),
            Self::Widget(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for FixedError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetClassError> for FixedError {
    fn from(error: WidgetClassError) -> Self {
        Self::Class(error)
    }
}

impl From<WidgetParentError> for FixedError {
    fn from(error: WidgetParentError) -> Self {
        Self::Parent(error)
    }
}

struct FixedChild {
    id: FixedChildId,
    object: OwnedWidget,
    widget: WidgetState,
    x: i32,
    y: i32,
    handler: HandlerId,
}

struct Inner {
    owner: OwnerId,
    widget: WidgetState,
    children: RefCell<Vec<FixedChild>>,
    next_child: Cell<u64>,
    border_width: Cell<u16>,
    class_error: RefCell<Option<FixedError>>,
    base_handler: Cell<Option<HandlerId>>,
    canvas: RefCell<Weak<LayoutCanvasInner>>,
    /// Advances on every child admission, move, removal and border change.
    revision: Cell<u64>,
}

impl Inner {
    fn children_mut(&self) -> std::cell::RefMut<'_, Vec<FixedChild>> {
        self.revision.set(self.revision.get().wrapping_add(1));
        self.children.borrow_mut()
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
        for child in self.children.get_mut().drain(..) {
            child.widget.disconnect_changed(child.handler);
            child.widget.release_container_parent(self.owner);
        }
    }
}

struct FixedWidgetClass(Weak<Inner>);

impl FixedWidgetClass {
    fn owner(&self) -> Option<Fixed> {
        self.0.upgrade().map(|inner| Fixed { inner })
    }

    fn canvas(&self) -> Option<LayoutCanvas> {
        let inner = self.0.upgrade()?;
        let canvas = inner.canvas.borrow().upgrade()?;
        Some(LayoutCanvas(canvas))
    }

    fn measure(&self, axis: WidgetLayoutAxis) -> WidgetAxisSize {
        let Some(owner) = self.owner() else {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        };
        owner.measure_widgets(axis).unwrap_or_else(|error| {
            owner.retain_class_error(error);
            WidgetAxisSize {
                minimum: -1,
                natural: -1,
            }
        })
    }
}

impl WidgetClass for FixedWidgetClass {
    // GtkLayout requests nothing; its virtual extent is scrolled through adjustments.
    fn get_preferred_width(&self, _: &WidgetState) -> WidgetAxisSize {
        if self.canvas().is_some() {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        }
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _: &WidgetState) -> WidgetAxisSize {
        if self.canvas().is_some() {
            return WidgetAxisSize {
                minimum: 0,
                natural: 0,
            };
        }
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        if let Some(canvas) = self.canvas() {
            return canvas.realize_native();
        }
        if widget.get_has_window() {
            crate::container::realize_own_window(widget, GdkEventMask::EXPOSURE)?;
            return Ok(());
        }
        widget.realize_default()
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            match self.canvas() {
                Some(canvas) => canvas.map_native().await,
                None => widget.map_container_default().await,
            }
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn unrealize<'a>(&'a self, widget: &'a WidgetState) -> WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            if let Some(canvas) = self.canvas() {
                canvas.unrealize_bin().await?;
            }
            widget.unrealize_default().await
        })
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        rectangle: GdkRectangle,
        _: i32,
    ) -> Result<(), WidgetClassError> {
        if let Some(canvas) = self.canvas() {
            return canvas.allocate_class(rectangle);
        }
        let owner = self.owner().ok_or(WidgetClassError::StaleOperation)?;
        widget.size_allocate_default(rectangle)?;
        owner.allocate_widgets(rectangle).map_err(|error| {
            owner.retain_class_error(error);
            WidgetClassError::StaleOperation
        })
    }

    fn raster_child_window_origin(
        &self,
        _widget: &WidgetState,
        _child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        let Some(canvas) = self.canvas() else {
            return Some(crate::widget::WidgetWindowOrigin::default());
        };
        let [x, y] = canvas.bin_position().ok()?;
        Some(crate::widget::WidgetWindowOrigin { x, y })
    }

    fn draw_checked(&self, event: &WidgetDraw) -> Result<bool, WidgetClassError> {
        if self.canvas().is_some() {
            return crate::container::draw_container_children(event);
        }
        if let Some(owner) = self.owner() {
            for widget in owner.child_widgets() {
                if widget.is_effectively_visible() {
                    if let Err(error) = widget.draw(&event.context) {
                        owner.retain_class_error(error.into());
                    }
                }
            }
        }
        Ok(false)
    }
}

/// Concrete owning windowless Fixed body; removal or last-owner drop detaches without destroying
/// children, owner destruction also destroys child states. Use WeakFixed in own closures.
#[derive(Clone)]
pub struct Fixed {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakFixed {
    inner: Weak<Inner>,
}

impl WeakFixed {
    pub fn upgrade(&self) -> Option<Fixed> {
        self.inner.upgrade().map(|inner| Fixed { inner })
    }
}

impl Default for Fixed {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for Fixed {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn remove_child(&self, child: &OwnedWidget) -> Result<(), WidgetChildRemovalError> {
        let id = self
            .child_id(child)
            .ok_or(WidgetChildRemovalError::NotChild)?;
        self.remove(id)
            .map(drop)
            .map_err(WidgetChildRemovalError::class)
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(self.children())
    }
}

impl Fixed {
    /// Create hidden, sensitive and empty, with zero border.
    pub fn new() -> Self {
        let fixed = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                owner: OwnerId::new(),
                widget: WidgetState::with_builtin_class(
                    Rc::new(FixedWidgetClass(weak.clone())),
                    "GtkFixed",
                    "widget",
                ),
                children: RefCell::new(Vec::new()),
                next_child: Cell::new(0),
                border_width: Cell::new(0),
                class_error: RefCell::new(None),
                base_handler: Cell::new(None),
                canvas: RefCell::new(Weak::new()),
                revision: Cell::new(0),
            }),
        };
        let body_source = fixed.downgrade();
        fixed
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh concrete body capture");
        let weak = fixed.downgrade();
        let handler = fixed
            .widget()
            .connect_changed(move |change| {
                if let (Some(fixed), WidgetChange::Destroyed) = (weak.upgrade(), change) {
                    fixed.destroy_children();
                }
            })
            .expect("new fixed base is live");
        fixed.inner.base_handler.set(Some(handler));
        fixed
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakFixed {
        WeakFixed {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn border_width(&self) -> u16 {
        self.inner.border_width.get()
    }

    pub fn set_border_width(&self, border_width: u16) -> Result<(), FixedError> {
        self.widget().ensure_live()?;
        if self.inner.border_width.replace(border_width) != border_width {
            let revision = &self.inner.revision;
            revision.set(revision.get().wrapping_add(1));
            self.widget().notify_property("border-width");
            self.widget().queue_resize()?;
        }
        Ok(())
    }

    /// Advances on every admission, move, removal and border change.
    pub fn revision(&self) -> u64 {
        self.inner.revision.get()
    }

    /// GTK Fixed allocation as owned geometry (border + position, provider minimum), kept with
    /// the weak Fixed revision and ancestry; a change while providers run refuses it.
    pub fn capture_geometry(
        &self,
        mut provider: impl FnMut(&FixedGeometryQuery) -> Result<(i32, i32), FixedError>,
    ) -> Result<crate::widget_object::WidgetCapture<FixedGeometry>, FixedError> {
        self.widget().ensure_live()?;
        let placed = self.placed_children_with_ids();
        if placed.len() > MAX_FIXED_GEOMETRY_CHILDREN {
            return Err(FixedError::TooManyChildren);
        }
        let widgets: Vec<WidgetState> = placed.iter().map(|(_, w, _, _)| w.clone()).collect();
        let weak = self.downgrade();
        let capture = crate::widget_object::WidgetCapture::new(&self.widget(), &widgets, ())
            .map_err(FixedError::Stale)?
            .with_revision(move || weak.upgrade().map(|fixed| fixed.revision()));
        let border = i32::from(self.border_width());
        let mut cache: Vec<(FixedChildId, (i32, i32))> = Vec::new();
        let mut children = Vec::new();
        for (id, widget, x, y) in placed {
            if !widget.is_visible() {
                continue;
            }
            let request = match cache.iter().find(|(known, _)| *known == id) {
                Some((_, request)) => *request,
                None => {
                    let request = provider(&FixedGeometryQuery { id, widget })?;
                    cache.push((id, request));
                    request
                }
            };
            if request.0 < 0 || request.1 < 0 {
                return Err(FixedError::InvalidRequest);
            }
            children.push(FixedChildGeometry {
                id,
                rectangle: GdkRectangle {
                    x: border.saturating_add(x),
                    y: border.saturating_add(y),
                    width: request.0,
                    height: request.1,
                },
            });
        }
        capture.check(&self.widget()).map_err(FixedError::Stale)?;
        let geometry = FixedGeometry {
            children,
            provider_calls: cache.len(),
        };
        Ok(capture.with_value(geometry))
    }

    fn placed_children_with_ids(&self) -> Vec<(FixedChildId, WidgetState, i32, i32)> {
        let children = self.inner.children.borrow();
        children
            .iter()
            .map(|child| (child.id, child.widget.clone(), child.x, child.y))
            .collect()
    }

    /// Children in admission order.
    pub fn children(&self) -> Vec<OwnedWidget> {
        let children = self.inner.children.borrow();
        children.iter().map(|child| child.object.clone()).collect()
    }

    pub fn child_id(&self, object: &OwnedWidget) -> Option<FixedChildId> {
        let widget = object.widget_state();
        let children = self.inner.children.borrow();
        children
            .iter()
            .find(|child| child.widget.shares_state_with(&widget))
            .map(|child| child.id)
    }

    /// Literal signed coordinates of an admission.
    pub fn child_position(&self, id: FixedChildId) -> Result<(i32, i32), FixedError> {
        let children = self.inner.children.borrow();
        let child = &children[self.index(&children, id)?];
        Ok((child.x, child.y))
    }

    pub fn take_class_error(&self) -> Option<FixedError> {
        self.inner.class_error.borrow_mut().take()
    }

    fn retain_class_error(&self, error: FixedError) {
        self.inner.class_error.replace(Some(error));
    }

    fn child_widgets(&self) -> Vec<WidgetState> {
        let children = self.inner.children.borrow();
        children.iter().map(|child| child.widget.clone()).collect()
    }

    fn placed_children(&self) -> Vec<(WidgetState, i32, i32)> {
        let children = self.inner.children.borrow();
        children
            .iter()
            .map(|child| (child.widget.clone(), child.x, child.y))
            .collect()
    }

    fn index(&self, children: &[FixedChild], id: FixedChildId) -> Result<usize, FixedError> {
        if id.owner != self.inner.owner {
            return Err(FixedError::ForeignChild);
        }
        children
            .iter()
            .position(|child| child.id == id)
            .ok_or(FixedError::MissingChild)
    }

    // Each axis takes max(position + child request) over visible children, plus both borders.
    fn measure_widgets(&self, axis: WidgetLayoutAxis) -> Result<WidgetAxisSize, FixedError> {
        let mut size = WidgetAxisSize {
            minimum: 0,
            natural: 0,
        };
        for (widget, x, y) in self.placed_children() {
            if !widget.is_visible() {
                continue;
            }
            let (request, position) = match axis {
                WidgetLayoutAxis::Horizontal => (widget.get_preferred_width()?, x),
                WidgetLayoutAxis::Vertical => (widget.get_preferred_height()?, y),
            };
            size.minimum = size.minimum.max(position.saturating_add(request.minimum));
            size.natural = size.natural.max(position.saturating_add(request.natural));
        }
        let border = i32::from(self.border_width()) * BORDER_EDGES;
        size.minimum = size.minimum.saturating_add(border);
        size.natural = size.natural.saturating_add(border);
        Ok(size)
    }

    // Children get their minimum size at border + literal position, relative to the own window
    // when the Fixed has one, else inside the allocation.
    fn allocate_widgets(&self, allocation: GdkRectangle) -> Result<(), FixedError> {
        let border = i32::from(self.border_width());
        let (origin_x, origin_y) = if self.widget().get_has_window() {
            (0, 0)
        } else {
            (allocation.x, allocation.y)
        };
        for (widget, x, y) in self.placed_children() {
            if !widget.is_visible() {
                continue;
            }
            let request = widget.get_child_requisition()?;
            widget.size_allocate(GdkRectangle {
                x: origin_x.saturating_add(border).saturating_add(x),
                y: origin_y.saturating_add(border).saturating_add(y),
                width: request.width,
                height: request.height,
            })?;
        }
        Ok(())
    }

    /// Append ownership at signed coordinates; no auto-show or child-visible override occurs.
    /// Under a realized or mapped Fixed the child is realized and mapped before this returns.
    pub fn put(&self, object: &OwnedWidget, x: i32, y: i32) -> Result<FixedChildId, FixedError> {
        let (id, published) = self.attach(object, x, y)?;
        if published? {
            object.widget_state().finish_parent_native()?;
        }
        Ok(id)
    }

    fn child_layout_window(&self) -> Option<GdkWindow> {
        let canvas = self.inner.canvas.borrow().upgrade()?;
        LayoutCanvas(canvas).get_bin_window()
    }

    /// Like put, then realizes and maps the child under a realized or mapped Fixed.
    pub async fn put_async(
        &self,
        object: &OwnedWidget,
        x: i32,
        y: i32,
    ) -> Result<FixedChildId, FixedError> {
        let (id, published) = self.attach(object, x, y)?;
        if published? {
            object.widget_state().complete_parent_native().await?;
        }
        Ok(id)
    }

    fn attach(
        &self,
        object: &OwnedWidget,
        x: i32,
        y: i32,
    ) -> Result<(FixedChildId, Result<bool, WidgetParentError>), FixedError> {
        self.widget().ensure_live()?;
        let widget = object.widget_state();
        let transition = widget.prepare_parent_transition(Some(&self.inner.widget))?;
        widget.claim_container_parent(self.inner.owner, &self.inner.widget)?;
        let sequence = self.inner.next_child.get() + 1;
        self.inner.next_child.set(sequence);
        let id = FixedChildId {
            owner: self.inner.owner,
            sequence,
        };
        let weak = self.downgrade();
        let handler = widget.connect_changed(move |change| {
            if let (Some(fixed), WidgetChange::Destroyed) = (weak.upgrade(), change) {
                let _ = fixed.remove(id);
            }
        });
        let handler = match handler {
            Ok(handler) => handler,
            Err(error) => {
                widget.release_container_parent(self.inner.owner);
                return Err(error.into());
            }
        };
        // GtkLayout appends, then parents children of a realized layout in its bin window.
        if let Some(bin) = self.child_layout_window() {
            if let Err(error) = widget.set_parent_window(Some(bin)) {
                widget.disconnect_changed(handler);
                widget.release_container_parent(self.inner.owner);
                return Err(FixedError::Class(WidgetClassError::Native(Box::new(error))));
            }
        }
        self.inner.children_mut().push(FixedChild {
            id,
            object: object.clone(),
            widget,
            x,
            y,
            handler,
        });
        Ok((id, transition.publish()))
    }

    /// Default GtkContainer-style addition at zero/zero.
    pub fn add(&self, object: &OwnedWidget) -> Result<FixedChildId, FixedError> {
        self.put(object, 0, 0)
    }

    /// Move without reordering; a visible child of a visible Fixed queues a resize even when
    /// coordinates match.
    pub fn move_child(&self, id: FixedChildId, x: i32, y: i32) -> Result<(), FixedError> {
        self.move_child_with_policy(id, x, y, false)
    }

    // Fixed notifies changed coordinates and queues itself; Layout notifies both coordinates
    // even when equal and queues the child instead.
    fn move_child_with_policy(
        &self,
        id: FixedChildId,
        x: i32,
        y: i32,
        layout: bool,
    ) -> Result<(), FixedError> {
        self.widget().ensure_live()?;
        let (widget, x_changed, y_changed) = {
            let mut children = self.inner.children_mut();
            let index = self.index(&children, id)?;
            let child = &mut children[index];
            let changed = (child.x != x, child.y != y);
            child.x = x;
            child.y = y;
            (child.widget.clone(), changed.0, changed.1)
        };
        widget.freeze_child_notify();
        let mut notified = Ok(());
        if x_changed || layout {
            notified = widget.child_notify("x");
        }
        if notified.is_ok() && (y_changed || layout) {
            notified = widget.child_notify("y");
        }
        let thawed = widget.thaw_child_notify();
        notified?;
        thawed?;
        if widget.is_visible() && self.widget().is_visible() {
            if layout {
                widget.queue_resize()?;
            } else {
                self.widget().queue_resize()?;
            }
        }
        Ok(())
    }

    /// Detach and return the actual body without destroying it; the remaining order is kept.
    pub fn remove(&self, id: FixedChildId) -> Result<OwnedWidget, FixedError> {
        let widget = {
            let children = self.inner.children.borrow();
            children[self.index(&children, id)?].widget.clone()
        };
        let transition = if widget.is_destroyed() {
            None
        } else {
            Some(widget.prepare_parent_transition(None)?)
        };
        let child = {
            let mut children = self.inner.children_mut();
            let index = self.index(&children, id)?;
            children.remove(index)
        };
        child.widget.release_container_parent(self.inner.owner);
        child.widget.disconnect_changed(child.handler);
        let published = transition.map(|transition| transition.publish());
        if child.widget.is_visible() && self.widget().is_visible() {
            self.widget().queue_resize()?;
        }
        if let Some(published) = published {
            published?;
        }
        Ok(child.object)
    }

    fn destroy_children(&self) {
        let children = std::mem::take(&mut *self.inner.children_mut());
        for child in &children {
            child.widget.release_container_parent(self.inner.owner);
            child.widget.disconnect_changed(child.handler);
        }
        for child in &children {
            child.widget.destroy();
        }
    }
}

pub const DEFAULT_LAYOUT_CANVAS_EXTENT: u32 = 100;
const LAYOUT_STEP_FRACTION: f64 = 0.1;
const LAYOUT_PAGE_FRACTION: f64 = 0.9;
const LAYOUT_CANVAS_SIZE_DETAILS: [&str; 2] = ["width", "height"];

#[derive(Debug)]
pub enum LayoutCanvasError {
    Fixed(FixedError),
    Adjustment(AdjustmentError),
    Native(WidgetNativeError),
    /// The viewport does not fit a GDK rectangle.
    InvalidViewport,
}

impl fmt::Display for LayoutCanvasError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "layout canvas: {self:?}")
    }
}

impl std::error::Error for LayoutCanvasError {}

impl From<FixedError> for LayoutCanvasError {
    fn from(value: FixedError) -> Self {
        Self::Fixed(value)
    }
}

impl From<AdjustmentError> for LayoutCanvasError {
    fn from(value: AdjustmentError) -> Self {
        Self::Adjustment(value)
    }
}

impl From<WidgetNativeError> for LayoutCanvasError {
    fn from(value: WidgetNativeError) -> Self {
        Self::Native(value)
    }
}

impl From<WidgetError> for LayoutCanvasError {
    fn from(value: WidgetError) -> Self {
        Self::Fixed(value.into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LayoutCanvasProperty {
    Width,
    Height,
}

impl LayoutCanvasProperty {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Width => "width",
            Self::Height => "height",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LayoutCanvasPropertyNotification {
    pub property: LayoutCanvasProperty,
    pub value: u32,
}

struct LayoutCanvasState {
    width: u32,
    height: u32,
    viewport: Option<PixelRect>,
    bin_window: Option<GdkWindow>,
    horizontal: Adjustment,
    vertical: Adjustment,
}

struct LayoutCanvasInner {
    fixed: Fixed,
    state: RefCell<LayoutCanvasState>,
    adjustment_handlers: [Cell<Option<HandlerId>>; 2],
    scroll_error: RefCell<Option<WidgetNativeError>>,
    scroll_policies: crate::viewport::ScrollablePolicies,
}

impl Drop for LayoutCanvasInner {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        for (axis, adjustment) in [&state.horizontal, &state.vertical].into_iter().enumerate() {
            if let Some(handler) = self.adjustment_handlers[axis].take() {
                adjustment.disconnect_value_changed(handler);
            }
        }
    }
}

// Layout owns virtual extents independent of its children; the viewport uses them for Adjustment
// bounds and fractional offsets survive in child origins.
#[derive(Clone)]
pub struct LayoutCanvas(Rc<LayoutCanvasInner>);

#[derive(Clone)]
pub struct LayoutCanvasChild {
    pub id: FixedChildId,
    pub object: OwnedWidget,
    pub x: f64,
    pub y: f64,
    pub clip: PixelRect,
}

impl WidgetObject for LayoutCanvas {
    fn widget_state(&self) -> WidgetState {
        self.0.fixed.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.0.fixed.show_all_children()
    }

    fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        Some(self)
    }
}

impl crate::viewport::Scrollable for LayoutCanvas {
    fn scroll_adjustment(&self, axis: crate::widget_layout::WidgetLayoutAxis) -> Adjustment {
        self.adjustment(axis == crate::widget_layout::WidgetLayoutAxis::Horizontal)
    }

    fn set_scroll_adjustment(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let horizontal = axis == crate::widget_layout::WidgetLayoutAxis::Horizontal;
        Ok(self.replace_adjustment(adjustment, horizontal)?)
    }

    fn scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
    ) -> crate::viewport::ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }
}

// GtkScrollable hscroll-policy/vscroll-policy; ScrolledWindow sizes the layout by them.
impl LayoutCanvas {
    pub fn get_scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
    ) -> crate::viewport::ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }

    pub fn set_scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        policy: crate::viewport::ViewportScrollPolicy,
    ) -> Result<(), LayoutCanvasError> {
        Ok(self.0.scroll_policies.set(&self.widget(), axis, policy)?)
    }
}

impl LayoutCanvas {
    pub fn new(
        horizontal: Option<Adjustment>,
        vertical: Option<Adjustment>,
    ) -> Result<Self, LayoutCanvasError> {
        let adjustment = |given: Option<Adjustment>| match given {
            Some(value) => Ok(value),
            None => Adjustment::new(
                0.0,
                0.0,
                f64::from(DEFAULT_LAYOUT_CANVAS_EXTENT),
                0.0,
                0.0,
                0.0,
            ),
        };
        let fixed = Fixed::new();
        fixed.widget().set_constructed_type("GtkLayout", "widget");
        fixed.widget().set_has_window(true)?;
        let owner = Self(Rc::new(LayoutCanvasInner {
            fixed,
            state: RefCell::new(LayoutCanvasState {
                width: DEFAULT_LAYOUT_CANVAS_EXTENT,
                height: DEFAULT_LAYOUT_CANVAS_EXTENT,
                viewport: None,
                bin_window: None,
                horizontal: adjustment(horizontal)?,
                vertical: adjustment(vertical)?,
            }),
            adjustment_handlers: [Cell::new(None), Cell::new(None)],
            scroll_error: RefCell::new(None),
            scroll_policies: crate::viewport::ScrollablePolicies::default(),
        }));
        *owner.0.fixed.inner.canvas.borrow_mut() = Rc::downgrade(&owner.0);
        owner.observe_adjustment(true);
        owner.observe_adjustment(false);
        owner.configure_adjustments()?;
        Ok(owner)
    }

    fn bin_geometry(&self) -> Result<GdkRectangle, WidgetNativeError> {
        let (width, height) = self.get_size();
        let allocation = self.widget().allocation();
        let offset = |value: f64| {
            let value = (-value).trunc();
            if value.is_finite() && value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX) {
                Ok(value as i32)
            } else {
                Err(WidgetNativeError::Native(GdkWindowError::CoordinateRange))
            }
        };
        let extent = |virtual_extent: u32, page: i32| {
            i32::try_from(virtual_extent)
                .unwrap_or(i32::MAX)
                .max(page.max(0))
        };
        Ok(GdkRectangle {
            x: offset(self.get_hadjustment().get_value())?,
            y: offset(self.get_vadjustment().get_value())?,
            width: extent(width, allocation.width),
            height: extent(height, allocation.height),
        })
    }

    // GTK realize: the outer window at the allocation, then the shown bin window scrolled by the
    // adjustments over the virtual extent; children are parented in the bin window.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let outer = crate::container::realize_own_window(&widget, GdkEventMask::VISIBILITY_NOTIFY)?;
        let created = self.bin_geometry().and_then(|geometry| {
            crate::container::create_widget_child_window(
                &widget,
                &outer,
                geometry,
                GdkEventMask::EXPOSURE.union(GdkEventMask::SCROLL),
                false,
            )
        });
        let bin = match created {
            Ok(bin) => bin,
            Err(error) => {
                let _ = widget.unregister_window(&outer);
                let _ = widget.set_window(None);
                let _ = widget.set_realized(false);
                let _ = crate::container::wait_window(&outer, outer.destroy());
                return Err(error);
            }
        };
        self.0.state.borrow_mut().bin_window = Some(bin.clone());
        crate::container::wait_window(&bin, bin.show())?;
        for child in self.0.fixed.child_widgets() {
            if !child.get_realized() {
                child.set_parent_window(Some(bin.clone()))?;
            }
        }
        Ok(())
    }

    // GTK map: visible children first, then the outer window; the bin window shows at realize.
    async fn map_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let widget = self.widget();
        let outer = widget
            .get_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        widget.set_mapped(true)?;
        let mut first = None;
        for child in self.0.fixed.child_widgets() {
            if child.is_visible() && child.is_child_visible() && !child.get_mapped() {
                first = first.or(child.map().await?);
            }
        }
        outer.show().await?;
        Ok(first)
    }

    async fn unrealize_bin(&self) -> Result<(), WidgetNativeError> {
        let bin = self.0.state.borrow_mut().bin_window.take();
        if let Some(bin) = bin {
            crate::container::destroy_widget_child_window(&self.widget(), &bin).await?;
        }
        Ok(())
    }

    // GTK allocation: children at their literal bin coordinates and requisition, then the
    // realized outer window moves and the bin window grows to the page, then both adjustments.
    fn allocate_class(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        let widget = self.widget();
        widget.set_allocation(allocation)?;
        for (child, x, y) in self.0.fixed.placed_children() {
            if !child.is_visible() {
                continue;
            }
            let request = child.get_child_requisition()?;
            child.size_allocate(GdkRectangle {
                x,
                y,
                width: request.width,
                height: request.height,
            })?;
        }
        let native = |error: WidgetNativeError| WidgetClassError::Native(Box::new(error));
        // Below a raster toplevel the canvas is realized windowless: there is nothing to move.
        let raster = widget.get_window().is_none() && widget.in_raster_toplevel();
        if widget.get_realized() && !raster {
            let outer = widget
                .get_window()
                .ok_or_else(|| native(WidgetNativeError::MissingWindow))?;
            crate::container::wait_window(
                &outer,
                outer.move_resize(
                    f64::from(allocation.x),
                    f64::from(allocation.y),
                    f64::from(allocation.width),
                    f64::from(allocation.height),
                ),
            )
            .map_err(native)?;
            let (width, height) = self.get_size();
            if self.get_bin_window().is_some() {
                outer
                    .native_display()
                    .worker()
                    .wait_native(self.resize_bin(width, height))
                    .map_err(|error| {
                        native(WidgetNativeError::Native(GdkWindowError::Worker(error)))
                    })?
                    .map_err(native)?;
            }
        }
        self.configure_adjustments().map_err(|error| {
            WidgetClassError::Drawing(Box::new(LayoutCanvasError::Adjustment(error)))
        })
    }

    pub fn widget(&self) -> WidgetState {
        self.0.fixed.widget()
    }

    pub fn get_size(&self) -> (u32, u32) {
        let state = self.0.state.borrow();
        (state.width, state.height)
    }

    pub fn get_hadjustment(&self) -> Adjustment {
        self.0.state.borrow().horizontal.clone()
    }

    pub fn get_vadjustment(&self) -> Adjustment {
        self.0.state.borrow().vertical.clone()
    }

    fn adjustment(&self, horizontal: bool) -> Adjustment {
        if horizontal {
            self.get_hadjustment()
        } else {
            self.get_vadjustment()
        }
    }

    pub fn get_bin_window(&self) -> Option<GdkWindow> {
        if self.widget().is_destroyed() || !self.widget().get_realized() {
            return None;
        }
        self.0
            .state
            .borrow()
            .bin_window
            .clone()
            .filter(|window| !window.is_destroyed())
    }

    /// Adopt a live bin window whose native parent is the realized widget window.
    pub async fn adopt_bin_window(
        &self,
        window: Option<GdkWindow>,
    ) -> Result<(), LayoutCanvasError> {
        self.widget().ensure_live()?;
        if let Some(window) = &window {
            let outer = self
                .widget()
                .get_window()
                .ok_or(WidgetNativeError::MissingWindow)?;
            let parent = window
                .get_native_parent()
                .await
                .map_err(WidgetNativeError::Native)?;
            if !self.widget().get_realized()
                || window.is_destroyed()
                || window.get_display() != outer.get_display()
                || !parent.is_some_and(|parent| parent.shares_object_with(&outer))
            {
                return Err(WidgetNativeError::WrongWindow.into());
            }
        }
        self.0.state.borrow_mut().bin_window = window;
        Ok(())
    }

    pub fn get_property(&self, property: LayoutCanvasProperty) -> u32 {
        let (width, height) = self.get_size();
        match property {
            LayoutCanvasProperty::Width => width,
            LayoutCanvasProperty::Height => height,
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&LayoutCanvasPropertyNotification) + 'static,
    ) -> HandlerId {
        let weak = Rc::downgrade(&self.0);
        self.widget()
            .connect_notify_details(&LAYOUT_CANVAS_SIZE_DETAILS, move |event| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let property = match event.name {
                    "width" => LayoutCanvasProperty::Width,
                    "height" => LayoutCanvasProperty::Height,
                    _ => return,
                };
                let value = LayoutCanvas(inner).get_property(property);
                callback(&LayoutCanvasPropertyNotification { property, value });
            })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.widget().disconnect_notify(handler)
    }

    pub async fn set_property(
        &self,
        property: LayoutCanvasProperty,
        value: u32,
    ) -> Result<(), LayoutCanvasError> {
        let (width, height) = self.get_size();
        match property {
            LayoutCanvasProperty::Width => self.set_size_async(value, height).await,
            LayoutCanvasProperty::Height => self.set_size_async(width, value).await,
        }
    }

    fn commit_size(&self, width: u32, height: u32) {
        let widget = self.widget();
        let _freeze = widget.freeze_property_notify();
        let (width_changed, height_changed) = {
            let mut state = self.0.state.borrow_mut();
            let changed = (state.width != width, state.height != height);
            state.width = width;
            state.height = height;
            changed
        };
        if width_changed {
            widget.notify_property("width");
        }
        if height_changed {
            widget.notify_property("height");
        }
    }

    /// Commit extents, resize the realized bin window by waiting on its native worker without
    /// running an application loop, then reconfigure both adjustments.
    pub fn set_size(&self, width: u32, height: u32) -> Result<(), LayoutCanvasError> {
        // Terminal destroy: a destroyed layout keeps its extent and notifies nothing.
        self.widget().ensure_live()?;
        self.commit_size(width, height);
        let native = if self.widget().get_realized() {
            match self.get_bin_window() {
                Some(bin) => bin
                    .native_display()
                    .worker()
                    .wait_native(self.resize_bin(width, height))
                    .map_err(|error| WidgetNativeError::Native(GdkWindowError::Worker(error)))
                    .and_then(|result| result),
                None => Err(WidgetNativeError::MissingWindow),
            }
        } else {
            Ok(())
        };
        self.configure_adjustments()?;
        Ok(native?)
    }

    pub async fn set_size_async(&self, width: u32, height: u32) -> Result<(), LayoutCanvasError> {
        self.widget().ensure_live()?;
        self.commit_size(width, height);
        let native = if self.widget().get_realized() {
            self.resize_bin(width, height).await
        } else {
            Ok(())
        };
        self.configure_adjustments()?;
        Ok(native?)
    }

    // The bin window covers the virtual extent and at least the allocated page.
    async fn resize_bin(&self, width: u32, height: u32) -> Result<(), WidgetNativeError> {
        let bin = self
            .get_bin_window()
            .ok_or(WidgetNativeError::MissingWindow)?;
        let allocation = self.widget().allocation();
        bin.resize(
            f64::from(width.max(allocation.width.max(0) as u32)),
            f64::from(height.max(allocation.height.max(0) as u32)),
        )
        .await?;
        Ok(())
    }

    pub fn set_hadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), LayoutCanvasError> {
        self.replace_adjustment(adjustment, true)
    }

    pub fn set_vadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), LayoutCanvasError> {
        self.replace_adjustment(adjustment, false)
    }

    fn replace_adjustment(
        &self,
        adjustment: Option<Adjustment>,
        horizontal: bool,
    ) -> Result<(), LayoutCanvasError> {
        self.widget().ensure_live()?;
        let adjustment = match adjustment {
            Some(value) => value,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0)?,
        };
        if self.adjustment(horizontal).same_owner(&adjustment) {
            return Ok(());
        }
        let old = {
            let mut state = self.0.state.borrow_mut();
            let slot = if horizontal {
                &mut state.horizontal
            } else {
                &mut state.vertical
            };
            std::mem::replace(slot, adjustment)
        };
        if let Some(handler) = self.0.adjustment_handlers[usize::from(!horizontal)].take() {
            old.disconnect_value_changed(handler);
        }
        self.observe_adjustment(horizontal);
        self.configure_adjustment(horizontal)?;
        self.widget().notify_property(if horizontal {
            "hadjustment"
        } else {
            "vadjustment"
        });
        Ok(())
    }

    // The second axis is configured after first-axis callbacks have run.
    fn configure_adjustments(&self) -> Result<(), AdjustmentError> {
        self.configure_adjustment(true)?;
        self.configure_adjustment(false)
    }

    fn configure_adjustment(&self, horizontal: bool) -> Result<(), AdjustmentError> {
        let adjustment = self.adjustment(horizontal);
        let (extent, page) = {
            let state = self.0.state.borrow();
            let allocation = self.widget().allocation();
            if horizontal {
                (state.width, allocation.width.max(0) as u32)
            } else {
                (state.height, allocation.height.max(0) as u32)
            }
        };
        let old_value = adjustment.get_value();
        let upper = f64::from(extent.max(page));
        let page = f64::from(page);
        let freeze = adjustment.freeze_notifications();
        use crate::adjustment::AdjustmentProperty as P;
        for (property, value) in [
            (P::Lower, 0.0),
            (P::Upper, upper),
            (P::PageSize, page),
            (P::StepIncrement, page * LAYOUT_STEP_FRACTION),
            (P::PageIncrement, page * LAYOUT_PAGE_FRACTION),
        ] {
            adjustment.set_numeric_property(property, value)?;
        }
        freeze.finish();
        let value = old_value.max(0.0).min(upper - page);
        if value != old_value {
            adjustment.set_value(value)?;
        }
        Ok(())
    }

    fn observe_adjustment(&self, horizontal: bool) {
        let adjustment = self.adjustment(horizontal);
        let weak = Rc::downgrade(&self.0);
        let observed = adjustment.downgrade();
        let handler = adjustment.connect_value_changed(move |_| {
            let (Some(inner), Some(observed)) = (weak.upgrade(), observed.upgrade()) else {
                return;
            };
            let owner = LayoutCanvas(inner);
            if owner.adjustment(horizontal).same_owner(&observed) {
                if let Err(error) = owner.scroll_bin() {
                    owner.0.scroll_error.replace(Some(error));
                }
            }
        });
        self.0.adjustment_handlers[usize::from(!horizontal)].set(Some(handler));
    }

    /// Last failure moving the bin window after an adjustment value change.
    pub fn take_scroll_error(&self) -> Option<WidgetNativeError> {
        self.0.scroll_error.borrow_mut().take()
    }

    // gtk_layout_adjustment_changed: the bin window sits at the negated, truncated values.
    fn bin_position(&self) -> Result<[i32; 2], WidgetNativeError> {
        let mut position = [0; 2];
        let values = [
            -self.get_hadjustment().get_value(),
            -self.get_vadjustment().get_value(),
        ];
        for (index, value) in values.into_iter().enumerate() {
            let value = value.trunc();
            if !value.is_finite() || value < f64::from(i32::MIN) || value > f64::from(i32::MAX) {
                return Err(GdkWindowError::CoordinateRange.into());
            }
            position[index] = value as i32;
        }
        Ok(position)
    }

    // Below a raster toplevel there is no bin window; translation reads bin_position instead.
    fn scroll_bin(&self) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        if widget.is_destroyed() || !widget.get_realized() {
            return Ok(());
        }
        let position = self.bin_position()?;
        let Some(bin) = self.get_bin_window() else {
            if widget.get_window().is_none() && widget.in_raster_toplevel() {
                return Ok(());
            }
            return Err(WidgetNativeError::MissingWindow);
        };
        bin.native_display()
            .worker()
            .wait_native(bin.move_window(f64::from(position[0]), f64::from(position[1])))
            .map_err(GdkWindowError::Worker)??;
        Ok(())
    }

    pub fn put(&self, object: &OwnedWidget, x: i32, y: i32) -> Result<FixedChildId, FixedError> {
        self.0.fixed.put(object, x, y)
    }

    pub async fn put_async(
        &self,
        object: &OwnedWidget,
        x: i32,
        y: i32,
    ) -> Result<FixedChildId, FixedError> {
        self.0.fixed.put_async(object, x, y).await
    }

    pub fn move_child(&self, id: FixedChildId, x: i32, y: i32) -> Result<(), FixedError> {
        self.0.fixed.move_child_with_policy(id, x, y, true)
    }

    pub fn remove(&self, id: FixedChildId) -> Result<OwnedWidget, FixedError> {
        self.0.fixed.remove(id)
    }

    pub fn allocate_viewport(
        &self,
        viewport: PixelRect,
    ) -> Result<Vec<LayoutCanvasChild>, LayoutCanvasError> {
        let narrow =
            |value: i64| i32::try_from(value).map_err(|_| LayoutCanvasError::InvalidViewport);
        let rectangle = GdkRectangle {
            x: narrow(viewport.x())?,
            y: narrow(viewport.y())?,
            width: narrow(i64::from(viewport.width()))?,
            height: narrow(i64::from(viewport.height()))?,
        };
        self.widget()
            .set_allocation_unchecked(rectangle)
            .map_err(FixedError::Class)?;
        self.0.state.borrow_mut().viewport = Some(viewport);
        self.configure_adjustments()?;
        Ok(self.children_in_viewport())
    }

    /// Visible children placed in the last allocated viewport, offset by the adjustment values.
    pub fn children_in_viewport(&self) -> Vec<LayoutCanvasChild> {
        let state = self.0.state.borrow();
        let Some(clip) = state.viewport else {
            return Vec::new();
        };
        let (x, y) = (state.horizontal.get_value(), state.vertical.get_value());
        let children = self.0.fixed.inner.children.borrow();
        children
            .iter()
            .filter(|child| child.widget.is_visible() && !child.widget.is_destroyed())
            .map(|child| LayoutCanvasChild {
                id: child.id,
                object: child.object.clone(),
                x: clip.x() as f64 + f64::from(child.x) - x,
                y: clip.y() as f64 + f64::from(child.y) - y,
                clip,
            })
            .collect()
    }
}
