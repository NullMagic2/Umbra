//! Module: hex_toolkit.paned_measure
//! Purpose: Orchestrate source-derived contextual split-pane requests and commits.
//! Created: 2026-10-05
//! Architecture: Paned owns children/history and PanedLayout geometry. Caller providers measure
//! child content and the styled handle; this module applies base request adjustment, GTK's
//! constraint propagation and commits allocation through Paned.
//! Source provenance: GTK 3.24.52 gtkpaned.c, gtksizerequest.c, gtkcontainer.c
//! and gtkwidget.c, GTK team, LGPL-2.0-or-later; independent Rust translation.
//! Native CSS/font measurement, clipping, native windows and dragging are outside this module.

use crate::geometry::PixelRect;
use crate::layout::{LayoutError, MAX_PIXEL_COUNT, RequestedSize};
use crate::paned::{
    Paned, PanedChildId, PanedError, PanedMeasuredChild, PanedSlot, PanedSnapshot, WeakPaned,
};
use crate::paned_layout::{
    PANED_CHILD_SLOTS, PanedAllocation, PanedChildPolicy, PanedLayoutError, compute_paned_position,
};
use crate::widget_layout::{
    UNSET_WIDGET_SIZE_REQUEST, WidgetAxisAllocation, WidgetAxisSize, WidgetLayoutAxis,
    WidgetLayoutDirection, WidgetLayoutError, WidgetRequestMode,
};
use std::cell::Cell;
use std::fmt;
use std::rc::Rc;

/// Provider calls one measure or allocate operation may make; the per-operation cache keeps
/// real two-pane passes far below it.
pub const MAX_PANED_PROVIDER_CALLS: usize = 18;

/// Measurement mode and resolved direction for one child admission.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedChildMeasureSpec {
    pub id: PanedChildId,
    pub mode: WidgetRequestMode,
    /// Direction used by base allocation/alignment adjustment.
    pub direction: WidgetLayoutDirection,
}

/// Provider subject; handles have no child state or base margin policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PanedMeasureTarget {
    Child {
        id: PanedChildId,
        slot: PanedSlot,
    },
    /// Supply an already styled handle request in the queried axis.
    Handle,
}

/// Query at the content/handle provider boundary; Paned ignores child baselines.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PanedMeasureQuery {
    pub target: PanedMeasureTarget,
    pub axis: WidgetLayoutAxis,
    /// Child mode; None for a handle, whose query is always unconstrained.
    pub mode: Option<WidgetRequestMode>,
    /// Content constraint after counterpart margins/alignment; None is unconstrained.
    pub for_size: Option<u32>,
    pub wide_handle: bool,
}

#[derive(Debug)]
pub enum PanedMeasureError {
    Paned(PanedError),
    Layout(PanedLayoutError),
    WidgetLayout(WidgetLayoutError),
    /// An aggregate or base-adjusted request cannot form a valid RequestedSize.
    Request(LayoutError),
    DuplicateChild,
    /// An admitted child has no measurement spec.
    MissingChild,
    /// A spec names no admitted child.
    UnknownChild,
    /// GTK's preferred-size helper requires constraints of at least minus one.
    InvalidSplitConstraint {
        slot: PanedSlot,
        constraint: i32,
    },
    ArithmeticOverflow,
    /// Provider-owned content/styling could not produce a supported measurement.
    CallbackRejected(String),
    /// The operation would exceed MAX_PANED_PROVIDER_CALLS provider calls.
    CallLimit,
    /// The Paned was dropped.
    Expired,
    /// The Paned, a child or explicitly invalidated content changed during a guarded operation,
    /// even if the change was reverted; its result is not returned or committed.
    Obsolete,
}

impl fmt::Display for PanedMeasureError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "paned measurement error: {self:?}")
    }
}

impl std::error::Error for PanedMeasureError {}

impl From<PanedError> for PanedMeasureError {
    fn from(error: PanedError) -> Self {
        Self::Paned(error)
    }
}

impl From<PanedLayoutError> for PanedMeasureError {
    fn from(error: PanedLayoutError) -> Self {
        Self::Layout(error)
    }
}

impl From<WidgetLayoutError> for PanedMeasureError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::WidgetLayout(error)
    }
}

impl From<LayoutError> for PanedMeasureError {
    fn from(error: LayoutError) -> Self {
        Self::Request(error)
    }
}

/// Pane measurement context: one spec per admitted child, including hidden children.
pub struct PanedMeasureContext {
    paned: WeakPaned,
    specs: Vec<PanedChildMeasureSpec>,
    mode: WidgetRequestMode,
    direction: WidgetLayoutDirection,
    content_revision: Rc<Cell<u64>>,
    last_calls: Cell<usize>,
}

impl PanedMeasureContext {
    /// GTK container voting counts all admitted modes; height-for-width wins ties.
    pub fn new(
        paned: &Paned,
        specs: &[PanedChildMeasureSpec],
        direction: WidgetLayoutDirection,
    ) -> Result<Self, PanedMeasureError> {
        let duplicate = |(index, spec): (usize, &PanedChildMeasureSpec)| {
            specs[..index].iter().any(|other| other.id == spec.id)
        };
        if specs.iter().enumerate().any(duplicate) {
            return Err(PanedMeasureError::DuplicateChild);
        }
        let snapshot = paned.snapshot();
        let admitted: Vec<_> = snapshot.children.iter().flatten().map(|c| c.id).collect();
        if specs.iter().any(|spec| !admitted.contains(&spec.id)) {
            return Err(PanedMeasureError::UnknownChild);
        }
        if admitted
            .iter()
            .any(|id| !specs.iter().any(|spec| spec.id == *id))
        {
            return Err(PanedMeasureError::MissingChild);
        }
        let count = |mode| specs.iter().filter(|spec| spec.mode == mode).count();
        let hfw = count(WidgetRequestMode::HeightForWidth);
        let wfh = count(WidgetRequestMode::WidthForHeight);
        let mode = if hfw == 0 && wfh == 0 {
            WidgetRequestMode::ConstantSize
        } else if wfh > hfw {
            WidgetRequestMode::WidthForHeight
        } else {
            WidgetRequestMode::HeightForWidth
        };
        Ok(Self {
            paned: paned.downgrade(),
            specs: specs.to_vec(),
            mode,
            direction,
            content_revision: Rc::new(Cell::new(0)),
            last_calls: Cell::new(0),
        })
    }

    /// Provider calls made by the most recent operation of this context.
    pub fn provider_calls(&self) -> usize {
        self.last_calls.get()
    }

    /// Explicit content or style invalidation the Paned cannot observe itself; a guarded
    /// operation running now returns Obsolete.
    pub fn invalidate(&self) {
        let revision = &self.content_revision;
        revision.set(revision.get().wrapping_add(1));
    }

    /// measure, refused as Obsolete when the Paned, a child or invalidated content changes
    /// while its providers run.
    pub fn measure_current(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
    ) -> Result<RequestedSize, PanedMeasureError> {
        let watch = self.watch()?;
        let request = self.measure(axis, for_size, provider)?;
        watch.admit(self)?;
        Ok(request)
    }

    /// allocate, committing only when nothing changed while its providers ran.
    pub fn allocate_current(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
    ) -> Result<PanedAllocation, PanedMeasureError> {
        let watch = self.watch()?;
        self.allocate_checked(bounds, provider, Some(&watch))
    }

    fn watch(&self) -> Result<OperationWatch, PanedMeasureError> {
        let paned = self.paned()?;
        let mut latch = crate::widget_object::WidgetChangeLatch::new();
        latch.watch(&paned.widget());
        for child in paned.snapshot().children.iter().flatten() {
            latch.watch(&child.widget);
        }
        let flag = latch.flag();
        let handler = paned.connect_changed(move |_| flag.set(true));
        Ok(OperationWatch {
            paned: paned.downgrade(),
            handler,
            latch,
            revision: self.content_revision.get(),
        })
    }

    fn paned(&self) -> Result<Paned, PanedMeasureError> {
        self.paned.upgrade().ok_or(PanedMeasureError::Expired)
    }

    pub const fn request_mode(&self) -> WidgetRequestMode {
        self.mode
    }

    /// Ports GTK's main/opposite orientation helper including the handle-axis quirk: main requests
    /// sum natural sizes and nonshrinkable minima plus the handle; cross requests take maxima.
    pub fn measure(
        &self,
        axis: WidgetLayoutAxis,
        for_size: Option<u32>,
        provider: &mut impl FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
    ) -> Result<RequestedSize, PanedMeasureError> {
        validate_extent(for_size)?;
        let mut operation = Operation::new(self, provider)?;
        let orientation = operation.snapshot.orientation;
        let (mut minimum, mut natural) = (0u32, 0u32);
        if axis == orientation {
            for index in 0..PANED_CHILD_SLOTS {
                if !operation.participates(index) {
                    continue;
                }
                let request = operation.child(index, axis, for_size)?;
                if !operation.policy(index)?.shrink {
                    minimum = add_request(minimum, request.minimum())?;
                }
                natural = add_request(natural, request.natural())?;
            }
            if operation.both_visible() {
                let handle = operation.handle(orientation)?;
                minimum = add_request(minimum, handle)?;
                natural = add_request(natural, handle)?;
            }
        } else {
            let mut constraints = [for_size; PANED_CHILD_SLOTS];
            if let Some(size) = for_size.filter(|_| operation.both_visible()) {
                // GTK queries the handle in the cross axis here, not the split orientation.
                let handle = operation.handle(axis)?;
                let first = operation.child(0, orientation, None)?.minimum();
                let second = operation.child(1, orientation, None)?.minimum();
                let available = narrow(i64::from(size) - i64::from(handle))?;
                let divider = compute_paned_position(
                    available,
                    first as i32,
                    second as i32,
                    operation.policy(0)?,
                    operation.policy(1)?,
                    operation.snapshot.history,
                )?;
                let rest = i64::from(size) - i64::from(divider.position) - i64::from(handle);
                let raw = [divider.position, narrow(rest)?];
                for (index, constraint) in constraints.iter_mut().enumerate() {
                    *constraint = query_constraint(slot(index), raw[index])?;
                }
            }
            for (index, constraint) in constraints.into_iter().enumerate() {
                if !operation.participates(index) {
                    continue;
                }
                let request = operation.child(index, axis, constraint)?;
                minimum = minimum.max(request.minimum());
                natural = natural.max(request.natural());
            }
        }
        Ok(RequestedSize::new(minimum, natural)?)
    }

    /// Measures split-axis requests for the parent's cross extent, then commits them through
    /// Paned::allocate.
    pub fn allocate(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
    ) -> Result<PanedAllocation, PanedMeasureError> {
        self.allocate_checked(bounds, provider, None)
    }

    fn allocate_checked(
        &self,
        bounds: PixelRect,
        provider: &mut impl FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
        watch: Option<&OperationWatch>,
    ) -> Result<PanedAllocation, PanedMeasureError> {
        validate_extent(Some(bounds.width()))?;
        validate_extent(Some(bounds.height()))?;
        let mut operation = Operation::new(self, provider)?;
        let orientation = operation.snapshot.orientation;
        let both = operation.both_visible();
        let handle_size = if both {
            operation.handle(orientation)?
        } else {
            0
        };
        let cross_extent = match orientation {
            WidgetLayoutAxis::Horizontal => bounds.height(),
            WidgetLayoutAxis::Vertical => bounds.width(),
        };
        let zero = RequestedSize::new(0, 0)?;
        let mut measured = Vec::new();
        for index in 0..PANED_CHILD_SLOTS {
            let Some(id) = operation.snapshot.children[index].as_ref().map(|c| c.id) else {
                continue;
            };
            // The static layout reads main minima with two children and nothing with one.
            let (mut width, mut height) = (zero, zero);
            if both {
                let request = operation.child(index, orientation, Some(cross_extent))?;
                match orientation {
                    WidgetLayoutAxis::Horizontal => width = request,
                    WidgetLayoutAxis::Vertical => height = request,
                }
            }
            measured.push(PanedMeasuredChild { id, width, height });
        }
        if let Some(watch) = watch {
            watch.admit(self)?;
        }
        let paned = operation.paned.clone();
        drop(operation);
        Ok(paned.allocate(&measured, handle_size, bounds, self.direction)?)
    }
}

// Observers of one guarded operation; they disconnect when it ends.
struct OperationWatch {
    paned: WeakPaned,
    handler: crate::signal::HandlerId,
    latch: crate::widget_object::WidgetChangeLatch,
    revision: u64,
}

impl OperationWatch {
    fn admit(&self, context: &PanedMeasureContext) -> Result<(), PanedMeasureError> {
        if self.latch.is_latched() || context.content_revision.get() != self.revision {
            return Err(PanedMeasureError::Obsolete);
        }
        Ok(())
    }
}

impl Drop for OperationWatch {
    fn drop(&mut self) {
        if let Some(paned) = self.paned.upgrade() {
            paned.disconnect_changed(self.handler);
        }
    }
}

type CacheKey = (PanedMeasureTarget, WidgetLayoutAxis, Option<u32>);

// One measurement pass over the current pane state; repeated queries hit the cache.
struct Operation<'a, F> {
    context: &'a PanedMeasureContext,
    paned: Paned,
    snapshot: PanedSnapshot,
    provider: &'a mut F,
    cache: Vec<(CacheKey, RequestedSize)>,
    calls: usize,
}

impl<F> Drop for Operation<'_, F> {
    fn drop(&mut self) {
        self.context.last_calls.set(self.calls);
    }
}

impl<'a, F> Operation<'a, F>
where
    F: FnMut(&PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError>,
{
    fn new(
        context: &'a PanedMeasureContext,
        provider: &'a mut F,
    ) -> Result<Self, PanedMeasureError> {
        context.last_calls.set(0);
        let paned = context.paned()?;
        Ok(Self {
            context,
            snapshot: paned.snapshot(),
            paned,
            provider,
            cache: Vec::new(),
            calls: 0,
        })
    }

    // Every provider call passes this bound first; the query is owned by the call.
    fn call(&mut self, query: PanedMeasureQuery) -> Result<RequestedSize, PanedMeasureError> {
        if self.calls == MAX_PANED_PROVIDER_CALLS {
            return Err(PanedMeasureError::CallLimit);
        }
        self.calls += 1;
        (self.provider)(&query)
    }

    fn participates(&self, index: usize) -> bool {
        self.snapshot.children[index]
            .as_ref()
            .is_some_and(|child| child.widget.is_visible() && !child.widget.is_destroyed())
    }

    fn both_visible(&self) -> bool {
        self.participates(0) && self.participates(1)
    }

    fn policy(&self, index: usize) -> Result<PanedChildPolicy, PanedMeasureError> {
        let child = self.snapshot.children[index].as_ref();
        Ok(child.ok_or(PanedMeasureError::MissingChild)?.policy)
    }

    fn cached(&self, key: CacheKey) -> Option<RequestedSize> {
        let entry = self.cache.iter().find(|(entry, _)| *entry == key);
        entry.map(|(_, request)| *request)
    }

    // Natural handle extent for one axis.
    fn handle(&mut self, axis: WidgetLayoutAxis) -> Result<u32, PanedMeasureError> {
        let key = (PanedMeasureTarget::Handle, axis, None);
        if let Some(request) = self.cached(key) {
            return Ok(request.natural());
        }
        let request = self.call(PanedMeasureQuery {
            target: PanedMeasureTarget::Handle,
            axis,
            mode: None,
            for_size: None,
            wide_handle: self.snapshot.wide_handle,
        })?;
        self.cache.push((key, request));
        Ok(request.natural())
    }

    // Base-adjusted child request; a constraint first passes through the counterpart axis
    // allocation adjustment, as gtk_widget_get_preferred_size_for_size does.
    fn child(
        &mut self,
        index: usize,
        axis: WidgetLayoutAxis,
        constraint: Option<u32>,
    ) -> Result<RequestedSize, PanedMeasureError> {
        let child = self.snapshot.children[index].as_ref();
        let child = child.ok_or(PanedMeasureError::MissingChild)?;
        let (id, properties) = (child.id, child.widget.layout_properties());
        let spec = *self
            .context
            .specs
            .iter()
            .find(|spec| spec.id == id)
            .ok_or(PanedMeasureError::MissingChild)?;
        let target = PanedMeasureTarget::Child {
            id,
            slot: slot(index),
        };
        let constraint = constraint.filter(|_| spec.mode != WidgetRequestMode::ConstantSize);
        let key = (target, axis, constraint);
        if let Some(request) = self.cached(key) {
            return Ok(request);
        }
        let for_size = match constraint {
            None => None,
            Some(extent) => {
                let opposite = opposite_axis(axis);
                let request = self.child(index, opposite, None)?;
                let request = WidgetAxisSize {
                    minimum: request.minimum() as i32,
                    natural: request.natural() as i32,
                };
                let allocation = properties.adjust_size_allocation(
                    opposite,
                    spec.direction,
                    WidgetAxisAllocation {
                        request,
                        position: 0,
                        size: extent as i32,
                    },
                )?;
                Some(to_u32(allocation.size.max(allocation.request.minimum))?)
            }
        };
        let raw = self.call(PanedMeasureQuery {
            target,
            axis,
            mode: Some(spec.mode),
            for_size,
            wide_handle: self.snapshot.wide_handle,
        })?;
        let raw = WidgetAxisSize {
            minimum: raw.minimum() as i32,
            natural: raw.natural() as i32,
        };
        let adjusted = properties.adjust_size_request(axis, raw)?;
        // An adjustment that would shrink or invert the content request keeps the raw request.
        let adjusted = if adjusted.minimum < raw.minimum
            || adjusted.natural < raw.natural
            || adjusted.minimum > adjusted.natural
        {
            raw
        } else {
            adjusted
        };
        let request = RequestedSize::new(to_u32(adjusted.minimum)?, to_u32(adjusted.natural)?)?;
        self.cache.push((key, request));
        Ok(request)
    }
}

fn slot(index: usize) -> PanedSlot {
    if index == 0 {
        PanedSlot::First
    } else {
        PanedSlot::Second
    }
}

fn opposite_axis(axis: WidgetLayoutAxis) -> WidgetLayoutAxis {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    }
}

fn query_constraint(slot: PanedSlot, raw: i32) -> Result<Option<u32>, PanedMeasureError> {
    if raw < UNSET_WIDGET_SIZE_REQUEST {
        return Err(PanedMeasureError::InvalidSplitConstraint {
            slot,
            constraint: raw,
        });
    }
    Ok(u32::try_from(raw).ok())
}

fn narrow(value: i64) -> Result<i32, PanedMeasureError> {
    i32::try_from(value).map_err(|_| PanedMeasureError::ArithmeticOverflow)
}

fn to_u32(value: i32) -> Result<u32, PanedMeasureError> {
    u32::try_from(value).map_err(|_| PanedMeasureError::ArithmeticOverflow)
}

fn add_request(first: u32, second: u32) -> Result<u32, PanedMeasureError> {
    let sum = first.checked_add(second);
    sum.filter(|sum| *sum <= MAX_PIXEL_COUNT)
        .ok_or(PanedMeasureError::ArithmeticOverflow)
}

fn validate_extent(extent: Option<u32>) -> Result<(), PanedMeasureError> {
    if extent.is_some_and(|value| value > MAX_PIXEL_COUNT) {
        return Err(PanedMeasureError::ArithmeticOverflow);
    }
    Ok(())
}
