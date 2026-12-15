//! Module: hex_toolkit.drawing_area
//! Purpose: Own custom drawing callbacks and immutable clipped vector output.
//! Created: 2026-10-06
//! Architecture: A windowed WidgetClass realizes its own child window, moves it on allocation and
//! sends configure events; widget drawing runs the ordered vector handlers at the allocation.
//! Explicit caller allocation and damage still produce paints for existing CPU/Vulkan scenes.
//! GTK 3.24.52 gtkdrawingarea.c (Peter Mattis, Spencer Kimball, Josh MacDonald and
//! GTK contributors, LGPL-2.0-or-later) informs independent Rust construction,
//! inherited requests, realization, configure delivery and exposed clipping.

use crate::color::{ProfiledColor, RgbProfile};
use crate::geometry::{GeometryError, MAX_PIXEL_DIMENSION, PixelDimensions, PixelRect};
use crate::scaling::ScaleFactor;
use crate::signal::{HandlerId, Signal};
use crate::vector_path::{
    FlattenOptions, FlattenedPath, PathBuilder, PathCommand, PathError, PathFillRule, PathPoint,
};
use crate::vector_render::{
    MAX_VECTOR_FILL_JOBS, MAX_VECTOR_GPU_EDGES, MAX_VECTOR_SCENE_GRADIENT_STOPS, VectorClipRect,
    VectorClippedFill, VectorClippedPaintFill, VectorCompositing, VectorCoverage, VectorFill,
    VectorPaint, VectorPaintFill, VectorRenderError,
};
use crate::vector_stroke::{StrokeError, StrokeGeometry, StrokeOptions};
use crate::vector_transform::{LogicalVectorScene, VectorTransform, VectorTransformError};
use crate::widget::{
    WeakWidgetState, WidgetChange, WidgetClass, WidgetClassError, WidgetDraw, WidgetError,
    WidgetNativeError, WidgetState,
};
use crate::widget_layout::{
    WidgetAxisAllocation, WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection,
    WidgetLayoutError, WidgetLayoutProperties, WidgetRequestMode,
};
use crate::widget_object::WidgetObject;
use crate::widget_paint::{WidgetBackgroundPaint, WidgetPaint, WidgetPaintBatch};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::ops::Range;
use std::rc::{Rc, Weak};
use std::sync::Arc;

/// Native window policy: has-window on the base widget, changeable only while unrealized.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum DrawingAreaWindowPolicy {
    /// Source default: realization creates a child InputOutput window.
    #[default]
    ChildWindow,
    ParentWindow,
}

/// Local state. Allocation coordinates are parent logical units; drawing callbacks use
/// origin-zero logical coordinates inside bounds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrawingAreaSnapshot {
    pub window_policy: DrawingAreaWindowPolicy,
    pub direction: WidgetLayoutDirection,
    /// Latest caller allocation before shared base adjustment.
    pub requested_bounds: Option<PixelRect>,
    /// Latest accepted base-adjusted allocation; absent after layout invalidation.
    pub bounds: Option<PixelRect>,
    pub destroyed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrawingAreaChangeKind {
    WindowPolicy,
    /// Direction changed, invalidating allocation.
    Direction,
    /// Caller geometry was allocated, including identical reallocation.
    Allocation,
    Handlers,
    Redraw,
    BaseState,
    Destroyed,
}

/// Before/after state, committed before observer delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrawingAreaChange {
    pub kind: DrawingAreaChangeKind,
    pub before: DrawingAreaSnapshot,
    pub after: DrawingAreaSnapshot,
}

/// Callback rejection carries the application's code.
#[derive(Clone, Debug, PartialEq)]
pub enum DrawingAreaError {
    Widget(WidgetError),
    Layout(WidgetLayoutError),
    Geometry(GeometryError),
    Path(PathError),
    Stroke(StrokeError),
    Vector(VectorRenderError),
    Transform(VectorTransformError),
    /// Renderer fill, edge or gradient-stop capacity exceeded.
    Capacity,
    /// The output holds non-solid paints, which a solid fill list would omit.
    MixedPaintInventory,
    /// Extent or signed logical endpoint exceeds the allocation policy.
    ExtentLimit,
    NotAllocated,
    /// Capture, ancestry or visibility changed since the capture.
    ObsoleteCapture,
    CallbackRejected(u64),
    /// Widget painting of the recorded output failed.
    Paint(String),
    /// Native window policy change refused.
    Native(String),
}

impl From<WidgetError> for DrawingAreaError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetLayoutError> for DrawingAreaError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<GeometryError> for DrawingAreaError {
    fn from(error: GeometryError) -> Self {
        Self::Geometry(error)
    }
}

impl From<PathError> for DrawingAreaError {
    fn from(error: PathError) -> Self {
        Self::Path(error)
    }
}

impl From<StrokeError> for DrawingAreaError {
    fn from(error: StrokeError) -> Self {
        Self::Stroke(error)
    }
}

impl From<VectorRenderError> for DrawingAreaError {
    fn from(error: VectorRenderError) -> Self {
        Self::Vector(error)
    }
}

impl From<VectorTransformError> for DrawingAreaError {
    fn from(error: VectorTransformError) -> Self {
        Self::Transform(error)
    }
}

impl fmt::Display for DrawingAreaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "drawing area rejected: {self:?}")
    }
}

impl std::error::Error for DrawingAreaError {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DrawingAreaDrawHandlerId(u64);

/// Rust equivalent of draw's handled accumulator; output from earlier handlers
/// remains ordered. This is not a Cairo or GObject signal ABI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DrawingAreaDrawControl {
    Continue,
    /// Stop after this handler's retained output.
    Handled,
}

type DrawCallback = dyn Fn(
    &DrawingAreaDrawContext,
    &mut DrawingAreaCanvas,
) -> Result<DrawingAreaDrawControl, DrawingAreaError>;

#[derive(Clone)]
struct DrawHandler {
    id: DrawingAreaDrawHandlerId,
    callback: Rc<DrawCallback>,
}

struct DrawingAreaClass(Weak<Inner>);

impl DrawingAreaClass {
    fn area(&self) -> Option<DrawingArea> {
        self.0.upgrade().map(|inner| DrawingArea { inner })
    }
}

impl WidgetClass for DrawingAreaClass {
    // GTK realizes a child window selecting exposure events, then sends a configure event.
    fn realize(&self, widget: &WidgetState) -> Result<(), WidgetNativeError> {
        if widget.get_has_window() {
            crate::container::realize_own_window(widget, crate::gdk_event::GdkEventMask::EXPOSURE)?;
        } else {
            widget.realize_default()?;
        }
        if let Some(window) = widget.get_window() {
            crate::container::send_configure(widget, &window)?;
        }
        Ok(())
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        _baseline: i32,
    ) -> Result<(), WidgetClassError> {
        widget.size_allocate_default(allocation)?;
        if let Some(area) = self.area() {
            area.commit_class_allocation(allocation);
        }
        if widget.get_realized() {
            if let Some(window) = widget.get_window() {
                crate::container::send_configure(widget, &window)
                    .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
            }
        }
        Ok(())
    }

    fn draw_checked(&self, draw: &WidgetDraw) -> Result<bool, WidgetClassError> {
        let Some(area) = self.area() else {
            return Ok(false);
        };
        area.draw_class(draw)
            .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        Ok(false)
    }
}

struct Inner {
    widget: WidgetState,
    snapshot: Cell<DrawingAreaSnapshot>,
    next_handler: Cell<u64>,
    handlers: RefCell<Vec<DrawHandler>>,
    changed: Signal<DrawingAreaChange>,
    base_handler: Cell<Option<HandlerId>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.base_handler.take() {
            self.widget.disconnect_changed(handler);
        }
    }
}

/// Concrete shared body accepted by owning containers. Capture callback self references
/// weakly to avoid application-created ownership cycles.
#[derive(Clone)]
pub struct DrawingArea {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakDrawingArea {
    inner: Weak<Inner>,
}

impl WeakDrawingArea {
    pub fn upgrade(&self) -> Option<DrawingArea> {
        self.inner.upgrade().map(|inner| DrawingArea { inner })
    }
}

impl Default for DrawingArea {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetObject for DrawingArea {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }
}

impl DrawingArea {
    /// Hidden and sensitive with has-window set, zero core requests and no native resources or
    /// drawing callbacks.
    pub fn new() -> Self {
        let area = Self {
            inner: Rc::new_cyclic(|weak| Inner {
                widget: WidgetState::with_builtin_class(
                    Rc::new(DrawingAreaClass(weak.clone())),
                    "GtkDrawingArea",
                    "widget",
                ),
                snapshot: Cell::new(DrawingAreaSnapshot {
                    window_policy: DrawingAreaWindowPolicy::ChildWindow,
                    direction: WidgetLayoutDirection::LeftToRight,
                    requested_bounds: None,
                    bounds: None,
                    destroyed: false,
                }),
                next_handler: Cell::new(0),
                handlers: RefCell::new(Vec::new()),
                changed: Signal::new(),
                base_handler: Cell::new(None),
            }),
        };
        area.widget()
            .set_has_window(true)
            .expect("fresh unrealized drawing area");
        let body = area.downgrade();
        area.widget()
            .set_owned_body_capture(move || {
                body.upgrade().map(crate::widget_object::OwnedWidget::new)
            })
            .expect("fresh drawing area body");
        let weak = area.downgrade();
        let handler = area
            .widget()
            .connect_changed(move |change| {
                if let Some(area) = weak.upgrade() {
                    area.observe_base(change);
                }
            })
            .expect("new drawing area base is live");
        area.inner.base_handler.set(Some(handler));
        area
    }

    // Widget allocation is already base-adjusted; it becomes the drawing bounds.
    fn commit_class_allocation(&self, allocation: crate::geometry::GdkRectangle) {
        let bounds = PixelRect::new(
            i64::from(allocation.x),
            i64::from(allocation.y),
            allocation.width.max(1) as u32,
            allocation.height.max(1) as u32,
        )
        .ok();
        let before = self.snapshot();
        let after = DrawingAreaSnapshot {
            requested_bounds: bounds,
            bounds,
            ..before
        };
        self.publish(DrawingAreaChangeKind::Allocation, before, after);
    }

    // Runs the ordered handlers over the exposed part of the allocation and paints their output
    // translated to the allocation origin.
    fn draw_class(&self, draw: &WidgetDraw) -> Result<(), DrawingAreaError> {
        let Some(bounds) = self.snapshot().bounds else {
            return Ok(());
        };
        if self.inner.handlers.borrow().is_empty() {
            return Ok(());
        }
        let Some(exposed) = bounds.intersection(draw.context.clip) else {
            return Ok(());
        };
        let damage = VectorClipRect::from_rect(PixelRect::new(
            exposed.x() - bounds.x(),
            exposed.y() - bounds.y(),
            exposed.width(),
            exposed.height(),
        )?)?;
        let paint = self.capture(Some(damage))?.draw()?;
        let transform = VectorTransform::translation(bounds.x() as f64, bounds.y() as f64)?;
        let paints = paint
            .paints()
            .iter()
            .map(|fill| fill.transformed(transform))
            .collect::<Result<Vec<_>, _>>()?;
        let compositing = if paint.requires_linear_samples() {
            VectorCompositing::LinearSamples
        } else {
            VectorCompositing::QuantizedLayers
        };
        draw.context
            .paint_vector_paints_with_compositing(&paints, compositing)
            .map_err(|error| DrawingAreaError::Paint(error.to_string()))
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn downgrade(&self) -> WeakDrawingArea {
        WeakDrawingArea {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn snapshot(&self) -> DrawingAreaSnapshot {
        self.inner.snapshot.get()
    }

    /// Source inherited request mode; drawing output never changes preferred size.
    pub const fn request_mode(&self) -> WidgetRequestMode {
        WidgetRequestMode::ConstantSize
    }

    /// Inherited zero core request plus explicit shared base size/margins.
    pub fn preferred_size(
        &self,
        axis: WidgetLayoutAxis,
    ) -> Result<WidgetAxisSize, DrawingAreaError> {
        Ok(self.widget().layout_properties().adjust_size_request(
            axis,
            WidgetAxisSize {
                minimum: 0,
                natural: 0,
            },
        )?)
    }

    // Terminal destroy: after the Destroyed transition nothing changes or is delivered.
    fn publish(
        &self,
        kind: DrawingAreaChangeKind,
        before: DrawingAreaSnapshot,
        after: DrawingAreaSnapshot,
    ) {
        if before.destroyed {
            return;
        }
        self.inner.snapshot.set(after);
        self.inner.changed.emit(&DrawingAreaChange {
            kind,
            before,
            after,
        });
    }

    /// Destruction drops draw handlers; destruction and layout changes drop the allocation.
    fn observe_base(&self, change: &WidgetChange) {
        let before = self.snapshot();
        if before.destroyed {
            return;
        }
        let destroyed = matches!(change, WidgetChange::Destroyed);
        let invalidates = destroyed || matches!(change, WidgetChange::Layout(_));
        let after = DrawingAreaSnapshot {
            destroyed,
            requested_bounds: before.requested_bounds.filter(|_| !invalidates),
            bounds: before.bounds.filter(|_| !invalidates),
            ..before
        };
        if destroyed {
            let retired = self.inner.handlers.replace(Vec::new());
            drop(retired);
        }
        let kind = if destroyed {
            DrawingAreaChangeKind::Destroyed
        } else {
            DrawingAreaChangeKind::BaseState
        };
        self.publish(kind, before, after);
    }

    /// Replace the window policy through has-window; a realized widget refuses.
    pub fn set_window_policy(
        &self,
        policy: DrawingAreaWindowPolicy,
    ) -> Result<(), DrawingAreaError> {
        let before = self.snapshot();
        if before.window_policy != policy {
            self.widget()
                .set_has_window(policy == DrawingAreaWindowPolicy::ChildWindow)
                .map_err(|error| DrawingAreaError::Native(error.to_string()))?;
            let after = DrawingAreaSnapshot {
                window_policy: policy,
                ..before
            };
            self.publish(DrawingAreaChangeKind::WindowPolicy, before, after);
        }
        Ok(())
    }

    /// Replace direction and invalidate the previous base-aligned allocation.
    pub fn set_direction(&self, direction: WidgetLayoutDirection) {
        let before = self.snapshot();
        if before.direction != direction {
            let after = DrawingAreaSnapshot {
                direction,
                requested_bounds: None,
                bounds: None,
                ..before
            };
            self.publish(DrawingAreaChangeKind::Direction, before, after);
        }
    }

    /// Commits explicit geometry after base alignment, allocation fallback and the one-pixel floor;
    /// no native configure is sent. Limited to MAX_PIXEL_DIMENSION; endpoints fit i32.
    pub fn allocate(&self, requested: PixelRect) -> Result<(), DrawingAreaError> {
        check_bounds(requested)?;
        if self.snapshot().destroyed {
            return Err(WidgetError::Destroyed.into());
        }
        let before = self.snapshot();
        let properties = self.widget().layout_properties();
        let horizontal = adjusted_axis(
            properties,
            before.direction,
            WidgetLayoutAxis::Horizontal,
            requested.x(),
            requested.width(),
        )?;
        let vertical = adjusted_axis(
            properties,
            before.direction,
            WidgetLayoutAxis::Vertical,
            requested.y(),
            requested.height(),
        )?;
        let x = i64::from(horizontal.position);
        let y = i64::from(vertical.position);
        let inside = x >= requested.x()
            && y >= requested.y()
            && x + i64::from(horizontal.size) <= requested.right()
            && y + i64::from(vertical.size) <= requested.bottom();
        let bounds = if inside {
            PixelRect::new(
                x,
                y,
                horizontal.size.max(1) as u32,
                vertical.size.max(1) as u32,
            )?
        } else {
            PixelRect::new(
                requested.x(),
                requested.y(),
                requested.width().max(1),
                requested.height().max(1),
            )?
        };
        check_bounds(bounds)?;
        let after = DrawingAreaSnapshot {
            requested_bounds: Some(requested),
            bounds: Some(bounds),
            ..before
        };
        self.publish(DrawingAreaChangeKind::Allocation, before, after);
        Ok(())
    }

    /// Invalidates captures; redraw scheduling belongs to the caller.
    pub fn queue_draw(&self) {
        let before = self.snapshot();
        self.publish(DrawingAreaChangeKind::Redraw, before, before);
    }

    /// Captures freeze ordered handler membership; any change invalidates them.
    pub fn connect_draw(
        &self,
        callback: impl Fn(
            &DrawingAreaDrawContext,
            &mut DrawingAreaCanvas,
        ) -> Result<DrawingAreaDrawControl, DrawingAreaError>
        + 'static,
    ) -> DrawingAreaDrawHandlerId {
        let sequence = self.inner.next_handler.get() + 1;
        self.inner.next_handler.set(sequence);
        let id = DrawingAreaDrawHandlerId(sequence);
        // Terminal destroy: a destroyed area keeps no new handler; the callback drops here and
        // the unused identity disconnects nothing.
        if self.snapshot().destroyed {
            return id;
        }
        self.inner.handlers.borrow_mut().push(DrawHandler {
            id,
            callback: Rc::new(callback),
        });
        let before = self.snapshot();
        self.publish(DrawingAreaChangeKind::Handlers, before, before);
        id
    }

    /// Returns false for unknown handlers. Captured callbacks live until their captures drop.
    pub fn disconnect_draw(&self, handler: DrawingAreaDrawHandlerId) -> bool {
        let index = self
            .inner
            .handlers
            .borrow()
            .iter()
            .position(|entry| entry.id == handler);
        let Some(index) = index else {
            return false;
        };
        let retired = self.inner.handlers.borrow_mut().remove(index);
        let before = self.snapshot();
        self.publish(DrawingAreaChangeKind::Handlers, before, before);
        drop(retired);
        true
    }

    pub fn connect_changed(&self, callback: impl Fn(&DrawingAreaChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// Capture ancestry, handlers and local damage. None means the whole allocated body;
    /// empty or concealed captures skip drawing callbacks.
    pub fn capture(
        &self,
        damage: Option<VectorClipRect>,
    ) -> Result<DrawingAreaCapture, DrawingAreaError> {
        if self.widget().is_destroyed() {
            return Err(WidgetError::Destroyed.into());
        }
        let snapshot = self.snapshot();
        let bounds = snapshot.bounds.ok_or(DrawingAreaError::NotAllocated)?;
        let local_bounds = PixelRect::new(0, 0, bounds.width(), bounds.height())?;
        let body_clip = VectorClipRect::from_rect(local_bounds)?;
        let damage = damage.map_or(body_clip, |damage| body_clip.intersection(damage));
        let guard = CaptureGuard::new(self)?;
        let ancestors = || {
            guard
                .ancestors
                .iter()
                .filter_map(|item| item.widget.upgrade())
        };
        let context = DrawingAreaDrawContext {
            snapshot,
            local_bounds,
            damage,
            drawable: ancestors().all(|widget| widget.is_visible() && widget.is_child_visible()),
            sensitive: ancestors().all(|widget| widget.is_sensitive()),
        };
        Ok(DrawingAreaCapture {
            guard,
            handlers: self.inner.handlers.borrow().clone(),
            context,
        })
    }
}

fn check_bounds(bounds: PixelRect) -> Result<(), DrawingAreaError> {
    if bounds.width() > MAX_PIXEL_DIMENSION
        || bounds.height() > MAX_PIXEL_DIMENSION
        || [bounds.x(), bounds.y(), bounds.right(), bounds.bottom()]
            .into_iter()
            .any(|value| i32::try_from(value).is_err())
    {
        return Err(DrawingAreaError::ExtentLimit);
    }
    Ok(())
}

fn adjusted_axis(
    properties: WidgetLayoutProperties,
    direction: WidgetLayoutDirection,
    axis: WidgetLayoutAxis,
    position: i64,
    size: u32,
) -> Result<WidgetAxisAllocation, DrawingAreaError> {
    let request = properties.adjust_size_request(
        axis,
        WidgetAxisSize {
            minimum: 0,
            natural: 0,
        },
    )?;
    Ok(properties.adjust_size_allocation(
        axis,
        direction,
        WidgetAxisAllocation {
            request,
            position: i32::try_from(position).map_err(|_| DrawingAreaError::ExtentLimit)?,
            size: i32::try_from(size).map_err(|_| DrawingAreaError::ExtentLimit)?,
        },
    )?)
}

struct Ancestor {
    widget: WeakWidgetState,
    parent: Option<WeakWidgetState>,
    handler: HandlerId,
}

/// Watches the area and every ancestor; any change, destruction or reparenting makes the
/// capture obsolete.
struct CaptureGuard {
    owner: WeakDrawingArea,
    dirty: Rc<Cell<bool>>,
    owner_handler: Option<HandlerId>,
    ancestors: Vec<Ancestor>,
}

impl Drop for CaptureGuard {
    fn drop(&mut self) {
        if let (Some(owner), Some(handler)) = (self.owner.upgrade(), self.owner_handler.take()) {
            owner.disconnect_changed(handler);
        }
        for ancestor in &self.ancestors {
            if let Some(widget) = ancestor.widget.upgrade() {
                widget.disconnect_changed(ancestor.handler);
            }
        }
    }
}

impl CaptureGuard {
    fn new(owner: &DrawingArea) -> Result<Self, DrawingAreaError> {
        let dirty = Rc::new(Cell::new(false));
        let flag = dirty.clone();
        let mut guard = Self {
            owner: owner.downgrade(),
            dirty,
            owner_handler: Some(owner.connect_changed(move |_| flag.set(true))),
            ancestors: Vec::new(),
        };
        let mut current = Some(owner.widget());
        while let Some(widget) = current {
            if widget.is_destroyed() {
                return Err(DrawingAreaError::ObsoleteCapture);
            }
            let parent = widget.container_parent();
            let flag = guard.dirty.clone();
            let handler = widget.connect_changed(move |_| flag.set(true))?;
            guard.ancestors.push(Ancestor {
                widget: widget.downgrade(),
                parent: parent.as_ref().map(WidgetState::downgrade),
                handler,
            });
            current = parent;
        }
        Ok(guard)
    }

    fn check(&self) -> Result<(), DrawingAreaError> {
        let current = !self.dirty.get()
            && self
                .owner
                .upgrade()
                .is_some_and(|owner| !owner.widget().is_destroyed())
            && self.ancestors.iter().all(|ancestor| {
                let Some(widget) = ancestor.widget.upgrade() else {
                    return false;
                };
                let parent = ancestor.parent.as_ref().map(WeakWidgetState::upgrade);
                !widget.is_destroyed()
                    && match (widget.container_parent(), parent) {
                        (None, None) => true,
                        (Some(now), Some(Some(then))) => now.shares_state_with(&then),
                        _ => false,
                    }
            });
        if current {
            Ok(())
        } else {
            Err(DrawingAreaError::ObsoleteCapture)
        }
    }
}

/// Immutable callback input; insensitive widgets can still draw. No live style,
/// native window, focus or callback scheduler is inferred from this capture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DrawingAreaDrawContext {
    pub snapshot: DrawingAreaSnapshot,
    /// Origin-zero logical drawing bounds.
    pub local_bounds: PixelRect,
    /// Half-open local exposed clip intersected with the body.
    pub damage: VectorClipRect,
    pub drawable: bool,
    pub sensitive: bool,
}

/// Captured handlers with weak ancestors. A stale capture rejects instead of calling handlers
/// on changed state, which is stricter than GTK signal delivery.
pub struct DrawingAreaCapture {
    guard: CaptureGuard,
    handlers: Vec<DrawHandler>,
    context: DrawingAreaDrawContext,
}

impl DrawingAreaCapture {
    pub fn context(&self) -> DrawingAreaDrawContext {
        self.context
    }

    pub fn is_current(&self) -> bool {
        self.guard.check().is_ok()
    }

    /// Runs the captured handlers in order until one handles the draw; a handler error or a
    /// change made by a handler ends the draw with that error.
    pub fn draw(&self) -> Result<DrawingAreaPaint, DrawingAreaError> {
        self.guard.check()?;
        let mut canvas = DrawingAreaCanvas::new(self.context.damage);
        if self.context.drawable && !self.context.damage.is_empty() {
            for handler in &self.handlers {
                let control = (handler.callback)(&self.context, &mut canvas)?;
                self.guard.check()?;
                if control == DrawingAreaDrawControl::Handled {
                    break;
                }
            }
        }
        Ok(DrawingAreaPaint {
            context: self.context,
            paints: canvas.paints,
            requires_linear_samples: canvas.requires_linear_samples,
        })
    }
}

/// Solid fills of ordered paints; other paint kinds refuse rather than being omitted.
fn solid_fills(
    paints: &[VectorClippedPaintFill],
) -> Result<Vec<VectorClippedFill>, DrawingAreaError> {
    paints
        .iter()
        .map(|paint| match &paint.fill.paint {
            VectorPaint::Solid(color) => Ok(VectorClippedFill {
                fill: VectorFill {
                    path: Arc::clone(&paint.fill.path),
                    color: *color,
                    rule: paint.fill.rule,
                },
                clip: paint.clip,
            }),
            _ => Err(DrawingAreaError::MixedPaintInventory),
        })
        .collect()
}

fn paint_stops(paint: &VectorPaint) -> usize {
    match paint {
        VectorPaint::Solid(_) | VectorPaint::Image(_) => 0,
        VectorPaint::LinearGradient(gradient) => gradient.stops().len(),
        VectorPaint::RadialGradient(gradient) => gradient.stops().len(),
    }
}

/// Local paint recorder bounded by the vector renderer's fill, edge and gradient-stop limits;
/// a refused paint leaves earlier output and the clip unchanged. No renderer runs.
pub struct DrawingAreaCanvas {
    damage: VectorClipRect,
    clip: VectorClipRect,
    paints: Vec<VectorClippedPaintFill>,
    edges: usize,
    gradient_stops: usize,
    requires_linear_samples: bool,
}

impl DrawingAreaCanvas {
    fn new(damage: VectorClipRect) -> Self {
        Self {
            damage,
            clip: damage,
            paints: Vec::new(),
            edges: 0,
            gradient_stops: 0,
            requires_linear_samples: false,
        }
    }

    /// Admits the whole batch against the renderer limits, then appends it in order.
    fn record(
        &mut self,
        paints: Vec<VectorClippedPaintFill>,
    ) -> Result<Range<usize>, DrawingAreaError> {
        let edges: usize = paints
            .iter()
            .map(|paint| paint.fill.path.fill_edge_count())
            .sum();
        let stops: usize = paints
            .iter()
            .map(|paint| paint_stops(&paint.fill.paint))
            .sum();
        if self.paints.len() + paints.len() > MAX_VECTOR_FILL_JOBS
            || self.edges + edges > MAX_VECTOR_GPU_EDGES
            || self.gradient_stops + stops > MAX_VECTOR_SCENE_GRADIENT_STOPS
        {
            return Err(DrawingAreaError::Capacity);
        }
        let start = self.paints.len();
        self.paints.extend(paints);
        self.edges += edges;
        self.gradient_stops += stops;
        Ok(start..self.paints.len())
    }

    pub fn clip(&self) -> VectorClipRect {
        self.clip
    }

    /// Restrict future paints to the rectangle intersected with the original damage; earlier
    /// paints are unchanged and resetting cannot escape the exposed bounds.
    pub fn set_clip(&mut self, clip: VectorClipRect) {
        self.clip = self.damage.intersection(clip);
    }

    pub fn reset_clip(&mut self) {
        self.clip = self.damage;
    }

    /// Ordered output; consumers must preserve clips and requires_linear_samples compositing.
    pub fn paints(&self) -> &[VectorClippedPaintFill] {
        &self.paints
    }

    pub fn requires_linear_samples(&self) -> bool {
        self.requires_linear_samples
    }

    pub fn fills(&self) -> Result<Vec<VectorClippedFill>, DrawingAreaError> {
        solid_fills(&self.paints)
    }

    /// Records one solid or gradient path and returns its index in paints().
    pub fn fill_paint(&mut self, fill: VectorPaintFill) -> Result<usize, DrawingAreaError> {
        let paint = fill.with_clip(self.clip);
        self.record(vec![paint]).map(|range| range.start)
    }

    /// Appends a batch in order; each supplied clip is intersected with the current clip.
    pub fn append_paints(
        &mut self,
        paints: Vec<VectorClippedPaintFill>,
    ) -> Result<Range<usize>, DrawingAreaError> {
        let clip = self.clip;
        self.record(
            paints
                .into_iter()
                .map(|paint| paint.with_clip(clip))
                .collect(),
        )
    }

    pub fn fill_path(
        &mut self,
        path: Arc<FlattenedPath>,
        color: ProfiledColor,
        rule: PathFillRule,
    ) -> Result<(), DrawingAreaError> {
        self.fill_paint(VectorFill { path, color, rule }.into())
            .map(drop)
    }

    /// Strokes flattened contours with caller-selected width, caps, joins, dash and arc tolerance
    /// as one fill; returns its index in paints().
    pub fn stroke_path(
        &mut self,
        path: &FlattenedPath,
        options: &StrokeOptions,
        color: ProfiledColor,
    ) -> Result<usize, DrawingAreaError> {
        let stroke = StrokeGeometry::prepare(path, options)?;
        self.stroke_geometry(stroke, color)
    }

    /// Records prepared geometry as one NonZero union fill, avoiding repeated alpha blending of
    /// overlaps; empty geometry still records one empty fill.
    pub fn stroke_geometry(
        &mut self,
        stroke: StrokeGeometry,
        color: ProfiledColor,
    ) -> Result<usize, DrawingAreaError> {
        self.fill_paint(VectorFill::from_stroke(stroke, color).into())
    }

    /// Construct one bounded local rectangular path; fractional bounds are valid,
    /// and zero-area rectangles record an empty path, never a painted boundary line.
    pub fn fill_rectangle(
        &mut self,
        bounds: VectorClipRect,
        color: ProfiledColor,
    ) -> Result<(), DrawingAreaError> {
        let [left, top, right, bottom] = bounds.bounds();
        let mut builder = PathBuilder::new();
        if !bounds.is_empty() {
            for command in [
                PathCommand::Move(PathPoint::new(left, top)?),
                PathCommand::Line(PathPoint::new(right, top)?),
                PathCommand::Line(PathPoint::new(right, bottom)?),
                PathCommand::Line(PathPoint::new(left, bottom)?),
                PathCommand::Close,
            ] {
                builder.push(command)?;
            }
        }
        let flattened = builder.snapshot().flatten(FlattenOptions::default())?;
        self.fill_path(Arc::new(flattened), color, PathFillRule::NonZero)
    }

    /// Copies a widget background keeping its intrinsic clips.
    pub fn append_widget_background_paint(
        &mut self,
        paint: &WidgetBackgroundPaint,
    ) -> Result<Range<usize>, DrawingAreaError> {
        self.append_widget_mixed(paint.paints(), paint.requires_linear_samples())
    }

    /// Appends the batch as one operation; batch indices map from the returned range start.
    pub fn append_widget_paint_batch(
        &mut self,
        batch: &WidgetPaintBatch,
    ) -> Result<Range<usize>, DrawingAreaError> {
        self.append_widget_mixed(batch.paints(), batch.requires_linear_samples())
    }

    fn append_widget_mixed(
        &mut self,
        source: &[VectorClippedPaintFill],
        requires_linear_samples: bool,
    ) -> Result<Range<usize>, DrawingAreaError> {
        let range = self.append_paints(source.to_vec())?;
        self.requires_linear_samples |= requires_linear_samples;
        Ok(range)
    }

    /// Appends widget paint in local coordinates with intrinsic clips intersected with the
    /// current clip; selection fragments keep LinearSamples compositing.
    pub fn append_widget_paint(&mut self, paint: &WidgetPaint) -> Result<(), DrawingAreaError> {
        let clip = self.clip;
        let paints = paint.fills().iter().enumerate().map(|(index, fill)| {
            let intrinsic = paint.clips().and_then(|clips| clips[index]);
            VectorPaintFill::from(fill.clone())
                .with_clip(intrinsic.map_or(clip, |intrinsic| clip.intersection(intrinsic)))
        });
        self.record(paints.collect())?;
        self.requires_linear_samples |= paint.requires_linear_samples();
        Ok(())
    }
}

/// Ordered paint of one draw, independent of live widgets.
#[derive(Debug)]
pub struct DrawingAreaPaint {
    context: DrawingAreaDrawContext,
    paints: Vec<VectorClippedPaintFill>,
    requires_linear_samples: bool,
}

impl DrawingAreaPaint {
    pub fn context(&self) -> DrawingAreaDrawContext {
        self.context
    }

    /// Ordered output; consumers must preserve clips and requires_linear_samples compositing.
    pub fn paints(&self) -> &[VectorClippedPaintFill] {
        &self.paints
    }

    pub fn requires_linear_samples(&self) -> bool {
        self.requires_linear_samples
    }

    pub fn fills(&self) -> Result<Vec<VectorClippedFill>, DrawingAreaError> {
        solid_fills(&self.paints)
    }

    /// Translates local paths/clips to the captured allocation and prepares a logical scene;
    /// selection fragments need LinearSamples. No callbacks or renderer run.
    pub fn prepare_scene(
        &self,
        frame: PixelDimensions,
        background: ProfiledColor,
        scale: ScaleFactor,
        output_profile: RgbProfile,
        coverage: VectorCoverage,
    ) -> Result<LogicalVectorScene, DrawingAreaError> {
        let bounds = self
            .context
            .snapshot
            .bounds
            .ok_or(DrawingAreaError::NotAllocated)?;
        let transform = VectorTransform::translation(bounds.x() as f64, bounds.y() as f64)?;
        let fills = self
            .paints
            .iter()
            .map(|fill| fill.transformed(transform))
            .collect::<Result<Vec<_>, _>>()?;
        let scene = LogicalVectorScene::prepare_clipped_paints(
            frame,
            background,
            scale,
            output_profile,
            coverage,
            &fills,
        )?;
        Ok(if self.requires_linear_samples {
            scene.with_compositing(VectorCompositing::LinearSamples)
        } else {
            scene
        })
    }
}
