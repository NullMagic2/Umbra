//! Module: hex_toolkit::widget::frame
//! Purpose: WidgetState size requests, allocation, layout queueing, frame clock and drawing.
//! Created: 2026-10-05
//! Architecture: Request caches and allocation feed widget_layout; frame trees drive layout,
//! tick and paint phases through the renderer and WidgetDrawContext.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;
use crate::frame_pacing::{GdkFrameClock, GdkFramePhase};
use crate::gdk_window::{GdkWindow, GdkWindowError, GdkWindowRegion};
use crate::geometry::{GdkRectangle, GeometryError, PixelRect};
use crate::vector_transform::VectorTransform;
use crate::widget_layout::{
    NO_WIDGET_BASELINE, Requisition, WidgetAxisAllocation, WidgetAxisSize, WidgetBaselines,
    WidgetRequestMode,
};

pub(super) const WIDGET_OPACITY_CHANNEL_MAX: f64 = u8::MAX as f64;
const NO_BASELINES: WidgetBaselines = WidgetBaselines {
    minimum: NO_WIDGET_BASELINE,
    natural: NO_WIDGET_BASELINE,
};
const OVERFLOW: GeometryError = GeometryError::CoordinateOverflow;

type AxisRequest = (WidgetAxisSize, WidgetBaselines);

/// Which child windows of a widget's window share its native damage.
#[derive(Clone, Copy)]
enum WindowDamageRecursion {
    None,
    /// gtk_widget_invalidate_widget_windows: child windows of windows this widget owns.
    OwnedWindows,
    /// Queued draws: every viewable child window under the region, as client-side children
    /// repaint inside their native toplevel's paint in GDK.
    AllWindows,
}

fn pixel_rect(rectangle: &GdkRectangle) -> Result<PixelRect, GeometryError> {
    PixelRect::new(
        i64::from(rectangle.x),
        i64::from(rectangle.y),
        rectangle.width.max(0) as u32,
        rectangle.height.max(0) as u32,
    )
}

fn other_axis(axis: WidgetLayoutAxis) -> WidgetLayoutAxis {
    match axis {
        WidgetLayoutAxis::Horizontal => WidgetLayoutAxis::Vertical,
        WidgetLayoutAxis::Vertical => WidgetLayoutAxis::Horizontal,
    }
}

#[derive(Clone, Copy, Default)]
pub(super) enum MarginNotificationOrder {
    #[default]
    Physical,
    Start,
    End,
}

#[derive(Clone, Copy)]
pub(super) struct LayoutNotificationPolicy {
    pub(super) direction: crate::widget_layout::WidgetLayoutDirection,
    pub(super) margin_order: MarginNotificationOrder,
}

impl WidgetState {
    pub fn margin_start(&self) -> i16 {
        self.layout_properties().margins().start(self.direction())
    }

    pub fn margin_end(&self) -> i16 {
        self.layout_properties().margins().end(self.direction())
    }

    pub fn set_margin_start(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        let direction = self.direction();
        self.update_layout_ordered(
            |properties| properties.margins = properties.margins.with_start(direction, margin),
            MarginNotificationOrder::Start,
        )
    }

    pub fn set_margin_end(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        let direction = self.direction();
        self.update_layout_ordered(
            |properties| properties.margins = properties.margins.with_end(direction, margin),
            MarginNotificationOrder::End,
        )
    }

    pub fn set_margin_left(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| properties.margins.left = margin)
    }

    pub fn set_margin_right(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| properties.margins.right = margin)
    }

    pub fn set_margin_top(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| properties.margins.top = margin)
    }

    pub fn set_margin_bottom(&self, margin: i16) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| properties.margins.bottom = margin)
    }

    pub(super) fn bump_layout_revision(&self) {
        let revision = &self.inner.layout_revision;
        revision.set(revision.get().wrapping_add(1));
    }

    fn call_class<T>(
        &self,
        callback: impl FnOnce(&dyn WidgetClass) -> T,
    ) -> Result<T, WidgetClassError> {
        self.ensure_live()?;
        Ok(callback(self.inner.class.as_ref()))
    }

    pub fn request_mode(&self) -> Result<WidgetRequestMode, WidgetClassError> {
        if let Some(mode) = self.inner.frame.request_cache.borrow().mode {
            return Ok(mode);
        }
        let mode = self.call_class(|class| class.get_request_mode(self))?;
        self.inner.frame.request_cache.borrow_mut().mode = Some(mode);
        Ok(mode)
    }

    /// Drops the cached requests without queueing a resize: GtkPopover's tail moving to the
    /// other axis between the measurements of one placement.
    pub(crate) fn discard_request_cache(&self) {
        self.inner.frame.committed_layout.set(None);
        *self.inner.frame.request_cache.borrow_mut() = WidgetSizeRequestCache::default();
    }

    fn ensure_request_cache(&self) {
        let dirty = std::mem::replace(&mut self.inner.frame.request.borrow_mut().resize, false);
        if dirty {
            *self.inner.frame.request_cache.borrow_mut() = WidgetSizeRequestCache::default();
        }
    }

    pub fn has_baseline_support(&self) -> Result<bool, WidgetClassError> {
        self.call_class(|class| class.has_baseline_support(self))
    }

    pub fn adjust_size_request(
        &self,
        axis: WidgetLayoutAxis,
        request: WidgetAxisSize,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        Ok(self.call_class(|class| class.adjust_size_request(self, axis, request))??)
    }

    pub fn adjust_size_allocation(
        &self,
        axis: WidgetLayoutAxis,
        allocation: WidgetAxisAllocation,
    ) -> Result<WidgetAxisAllocation, WidgetClassError> {
        Ok(self.call_class(|class| class.adjust_size_allocation(self, axis, allocation))??)
    }

    pub fn adjust_baseline_request(
        &self,
        baselines: WidgetBaselines,
    ) -> Result<WidgetBaselines, WidgetClassError> {
        Ok(self.call_class(|class| class.adjust_baseline_request(self, baselines))??)
    }

    pub fn adjust_baseline_allocation(&self, baseline: i32) -> Result<i32, WidgetClassError> {
        Ok(self.call_class(|class| class.adjust_baseline_allocation(self, baseline))??)
    }

    /// Raw class measurements let container policy apply margins and baseline adjustments once;
    /// like gtk_widget_ensure_resize they consume a pending resize, so later ones reach parents.
    pub(crate) fn preferred_content_axis(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        if for_size < -1 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.ensure_request_cache();
        let raw = self.call_class(|class| match (axis, for_size) {
            (WidgetLayoutAxis::Horizontal, -1) => class.get_preferred_width(self),
            (WidgetLayoutAxis::Vertical, -1) => class.get_preferred_height(self),
            (WidgetLayoutAxis::Horizontal, height) => {
                class.get_preferred_width_for_height(self, height)
            }
            (WidgetLayoutAxis::Vertical, width) => {
                class.get_preferred_height_for_width(self, width)
            }
        })?;
        if raw.minimum < 0 || raw.natural < raw.minimum {
            return Err(WidgetClassError::InvalidRequest);
        }
        Ok(raw)
    }

    pub(crate) fn preferred_content_height_and_baseline_for_width(
        &self,
        width: i32,
    ) -> Result<AxisRequest, WidgetClassError> {
        if width < -1 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.ensure_request_cache();
        let supports_baseline = self.has_baseline_support()?;
        let (raw, baseline) = self.call_class(|class| {
            if supports_baseline {
                class.get_preferred_height_and_baseline_for_width(self, width)
            } else if width < 0 {
                (class.get_preferred_height(self), NO_BASELINES)
            } else {
                (
                    class.get_preferred_height_for_width(self, width),
                    NO_BASELINES,
                )
            }
        })?;
        if raw.minimum < 0 || raw.natural < raw.minimum {
            return Err(WidgetClassError::InvalidRequest);
        }
        Ok((raw, baseline))
    }

    fn ungrouped_request(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<AxisRequest, WidgetClassError> {
        if for_size < -1 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.validate_pending_style()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        self.ensure_request_cache();
        // A cache hit needs no fresh style capture; a measurement captures it first.
        let mut styled = false;
        if self.inner.frame.request_cache.borrow().mode.is_none() {
            self.prepare_style_for_request()
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
            styled = true;
        }
        let mode = self.request_mode()?;
        let mut constraint = if mode == WidgetRequestMode::ConstantSize {
            -1
        } else {
            for_size
        };
        let cache_key = constraint;
        let cached =
            self.inner.frame.request_cache.borrow().axes[axis_index(axis)].lookup(cache_key);
        if let Some(cached) = cached {
            return Ok((cached.size, cached.baselines));
        }
        if !styled {
            self.prepare_style_for_request()
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        if constraint >= 0 {
            let opposite = other_axis(axis);
            let request = self.preferred_axis(opposite, -1)?;
            let allocation = self.adjust_size_allocation(
                opposite,
                WidgetAxisAllocation {
                    request,
                    position: 0,
                    size: constraint,
                },
            )?;
            constraint = allocation.size.max(allocation.request.minimum);
        }
        let children = self.style_traversal();
        let (raw, baseline) = if axis == WidgetLayoutAxis::Vertical {
            self.preferred_content_height_and_baseline_for_width(constraint)?
        } else {
            (self.preferred_content_axis(axis, constraint)?, NO_BASELINES)
        };
        drop(children);
        let adjusted = self.adjust_size_request(axis, raw)?;
        // Pinned GTK ignores malformed/decreasing size adjustments rather than
        // allowing them to reduce the concrete class's original requisition.
        let size = if adjusted.minimum < raw.minimum
            || adjusted.natural < raw.natural
            || adjusted.minimum > adjusted.natural
        {
            raw
        } else {
            adjusted
        };
        let baselines = if axis == WidgetLayoutAxis::Vertical
            && self.vertical_alignment_with_baseline() == WidgetAlignment::Baseline
            && baseline.minimum != -1
            && baseline.natural != -1
        {
            // GTK adjusts any baseline pair without a -1 member, negative ones included.
            self.adjust_baseline_request(baseline)?
        } else {
            NO_BASELINES
        };
        self.inner.frame.request_cache.borrow_mut().axes[axis_index(axis)]
            .commit(cache_key, WidgetCachedRequest { size, baselines });
        Ok((size, baselines))
    }

    fn measured_request(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<AxisRequest, WidgetClassError> {
        self.ensure_live()?;
        if for_size < -1 {
            return Err(WidgetClassError::InvalidRequest);
        }
        if !self.is_visible() && !self.is_toplevel() {
            return Ok((
                WidgetAxisSize {
                    minimum: 0,
                    natural: 0,
                },
                NO_BASELINES,
            ));
        }
        self.ungrouped_request(axis, for_size)
    }

    pub(crate) fn grouped_request(
        &self,
        _axis: WidgetLayoutAxis,
        _for_size: i32,
    ) -> Result<Option<WidgetAxisSize>, WidgetClassError> {
        Ok(None)
    }

    pub fn preferred_axis(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        self.measured_request(axis, for_size)
            .map(|request| request.0)
    }

    pub fn preferred_height_and_baseline_for_width(
        &self,
        width: i32,
    ) -> Result<AxisRequest, WidgetClassError> {
        self.measured_request(WidgetLayoutAxis::Vertical, width)
    }

    pub fn get_preferred_height_and_baseline_for_width(
        &self,
        width: i32,
    ) -> Result<AxisRequest, WidgetClassError> {
        self.measured_request(WidgetLayoutAxis::Vertical, width)
    }

    pub fn get_preferred_width(&self) -> Result<WidgetAxisSize, WidgetClassError> {
        self.preferred_axis(WidgetLayoutAxis::Horizontal, -1)
    }

    pub fn get_preferred_height(&self) -> Result<WidgetAxisSize, WidgetClassError> {
        self.preferred_axis(WidgetLayoutAxis::Vertical, -1)
    }

    pub fn get_preferred_width_for_height(
        &self,
        height: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        if height < 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.preferred_axis(WidgetLayoutAxis::Horizontal, height)
    }

    pub fn get_preferred_height_for_width(
        &self,
        width: i32,
    ) -> Result<WidgetAxisSize, WidgetClassError> {
        if width < 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.preferred_axis(WidgetLayoutAxis::Vertical, width)
    }

    pub fn get_child_requisition(&self) -> Result<Requisition, WidgetClassError> {
        self.preferred_requests(false).map(|request| request.0)
    }

    pub fn get_requisition(&self) -> Result<Requisition, WidgetClassError> {
        self.get_child_requisition()
    }

    pub fn request_requisition(&self) -> Result<Requisition, WidgetClassError> {
        self.get_child_requisition()
    }

    pub fn get_preferred_size(&self) -> Result<(Requisition, Requisition), WidgetClassError> {
        self.preferred_size()
    }

    pub fn allocated_size(&self) -> (GdkRectangle, i32) {
        (
            self.inner.allocated_size.get(),
            self.inner.allocated_size_baseline.get(),
        )
    }

    pub fn connect_size_allocate(
        &self,
        callback: impl Fn(&GdkRectangle) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.allocated.connect(callback))
    }

    pub fn disconnect_size_allocate(&self, handler: HandlerId) -> bool {
        self.inner.allocated.disconnect(handler)
    }

    pub(crate) fn own_allocation_needed(&self) -> bool {
        self.inner.allocation_needed.get()
    }

    pub(crate) fn needs_allocate(&self) -> bool {
        if !self.is_visible() || !self.is_child_visible() {
            return false;
        }
        let request = self.inner.frame.request.borrow();
        self.own_allocation_needed() || request.resize || request.allocate_child
    }

    // Dirty descendants are independent of the parent's geometry; a failed child
    // allocation leaves the pending child flag set.
    pub(crate) fn ensure_allocate(&self) -> Result<(), WidgetClassError> {
        self.ensure_live()?;
        if !self.needs_allocate() {
            return Ok(());
        }
        self.ensure_request_cache();
        if self.own_allocation_needed() {
            let (allocation, baseline) = self.allocated_size();
            return self.size_allocate_with_baseline(allocation, baseline);
        }
        self.ensure_child_allocations()
    }

    fn check_resize_or_allocate(&self) -> Result<(), WidgetClassError> {
        if self.needs_allocate() && self.call_class(|class| class.check_resize(self))?? {
            return Ok(());
        }
        self.ensure_allocate()
    }

    fn ensure_child_allocations(&self) -> Result<(), WidgetClassError> {
        if !std::mem::replace(
            &mut self.inner.frame.request.borrow_mut().allocate_child,
            false,
        ) {
            return Ok(());
        }
        let result = (|| -> Result<(), WidgetClassError> {
            let owner = self.capture_owning_body()?;
            let children = owner.all_children()?;
            children
                .iter()
                .try_for_each(|child| child.widget_state().ensure_allocate())
        })();
        if result.is_err() {
            self.inner.frame.request.borrow_mut().allocate_child = true;
        }
        result
    }

    /// A failed allocation remains pending without undoing committed geometry.
    pub fn size_allocate_with_baseline(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.ensure_live()?;
        if !self.is_visible() && !self.is_toplevel() {
            return Ok(());
        }
        // GTK warns about a negative size and allocates it like an empty one (1x1).
        let allocation = GdkRectangle {
            width: allocation.width.max(0),
            height: allocation.height.max(0),
            ..allocation
        };
        let allocation_needed = self.inner.allocation_needed.replace(false);
        let result = self.commit_allocation(allocation, baseline, allocation_needed);
        if result.is_err() {
            self.inner.allocation_needed.set(true);
        }
        result
    }

    fn commit_allocation(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
        allocation_needed: bool,
    ) -> Result<(), WidgetClassError> {
        let baseline = if baseline != NO_WIDGET_BASELINE
            && (self.vertical_alignment_with_baseline() != WidgetAlignment::Baseline
                || !self.has_baseline_support()?)
        {
            NO_WIDGET_BASELINE
        } else {
            baseline
        };
        // The offered size and the adjusted allocation can differ (margins,
        // alignment). Reuse the adjustment only while both are still current.
        let frame = &self.inner.frame;
        if !allocation_needed
            && !self.inner.allocation_needed.get()
            && !frame.request.borrow().resize
            && frame.committed_layout.get() == Some(self.inner.layout_revision.get())
            && self.allocated_size() == (allocation, baseline)
        {
            return self.ensure_child_allocations();
        }
        frame.committed_layout.set(None);
        let previous_allocation = self.allocation();
        let previous_clip = self.clip();
        let previous_baseline = self.allocated_baseline();
        self.inner.allocated_size.set(allocation);
        self.inner.allocated_size_baseline.set(baseline);
        let (width_request, height_request) =
            if self.request_mode()? == WidgetRequestMode::HeightForWidth {
                let width = self.preferred_axis(WidgetLayoutAxis::Horizontal, -1)?;
                let height = self.preferred_axis(WidgetLayoutAxis::Vertical, allocation.width)?;
                (width, height)
            } else {
                let height = self.preferred_axis(WidgetLayoutAxis::Vertical, -1)?;
                let width = self.preferred_axis(WidgetLayoutAxis::Horizontal, allocation.height)?;
                (width, height)
            };
        let horizontal = self.adjust_size_allocation(
            WidgetLayoutAxis::Horizontal,
            WidgetAxisAllocation {
                request: width_request,
                position: allocation.x,
                size: allocation.width,
            },
        )?;
        let vertical = self.adjust_size_allocation(
            WidgetLayoutAxis::Vertical,
            WidgetAxisAllocation {
                request: height_request,
                position: allocation.y,
                size: allocation.height,
            },
        )?;
        let adjusted_baseline = if baseline >= 0 {
            self.adjust_baseline_allocation(baseline)?
        } else {
            baseline
        };
        let adjusted = GdkRectangle {
            x: horizontal.position,
            y: vertical.position,
            width: horizontal.size,
            height: vertical.size,
        };
        let inside = adjusted.x >= allocation.x
            && adjusted.y >= allocation.y
            && i64::from(adjusted.x) + i64::from(adjusted.width)
                <= i64::from(allocation.x) + i64::from(allocation.width)
            && i64::from(adjusted.y) + i64::from(adjusted.height)
                <= i64::from(allocation.y) + i64::from(allocation.height);
        let mut adjusted = if inside { adjusted } else { allocation };
        adjusted.width = adjusted.width.max(1);
        adjusted.height = adjusted.height.max(1);
        let allocation_changed =
            previous_allocation != adjusted || previous_baseline != adjusted_baseline;
        if !allocation_needed && !self.inner.allocation_needed.get() && !allocation_changed {
            return self.ensure_child_allocations();
        }
        self.bump_layout_revision();
        self.inner.allocated_baseline.set(adjusted_baseline);
        let children = self.style_traversal();
        self.inner
            .class
            .size_allocate(self, adjusted, adjusted_baseline)?;
        drop(children);
        if self.allocation() == adjusted {
            frame
                .committed_layout
                .set(Some(self.inner.layout_revision.get()));
        }
        self.inner.allocated.emit(&adjusted);
        self.ensure_request_cache();
        self.inner.allocation_needed.set(false);
        {
            let mut request = self.inner.frame.request.borrow_mut();
            request.allocate = false;
            request.allocate_child = false;
        }
        let current_clip = self.clip();
        let size_changed = previous_allocation.width != adjusted.width
            || previous_allocation.height != adjusted.height
            || previous_clip.width != current_clip.width
            || previous_clip.height != current_clip.height;
        let position_changed = previous_allocation.x != adjusted.x
            || previous_allocation.y != adjusted.y
            || previous_clip.x != current_clip.x
            || previous_clip.y != current_clip.y;
        if self.get_mapped() && self.inner.frame.redraw_on_allocate.get() {
            let rectangles = [previous_clip, current_clip];
            let moved = !self.get_has_window() && position_changed;
            let resized = size_changed || previous_baseline != adjusted_baseline;
            if moved {
                self.invalidate_allocation_damage(&rectangles, WindowDamageRecursion::None, false)?;
            }
            if resized {
                self.invalidate_allocation_damage(
                    &rectangles,
                    WindowDamageRecursion::OwnedWindows,
                    true,
                )?;
            }
            if moved || resized {
                self.queue_draw()?;
            }
        }
        if allocation_changed || previous_clip != current_clip {
            if let Some(parent) = self.checked_container_parent()? {
                let redraw = parent.tagged_container().is_some_and(|container| {
                    container.reallocate_redraws() && parent.get_realized()
                });
                if redraw {
                    parent.invalidate_allocation_damage(
                        &[parent.clip()],
                        WindowDamageRecursion::OwnedWindows,
                        true,
                    )?;
                    parent.queue_draw()?;
                }
            }
        }
        self.ensure_child_allocations()
    }

    // Native damage in window coordinates (allocations, clips), recursing as selected. Below a
    // raster toplevel there is no window and the callers' queue_draw repaints.
    fn invalidate_allocation_damage(
        &self,
        rectangles: &[GdkRectangle],
        recursion: WindowDamageRecursion,
        translate_own_window: bool,
    ) -> Result<(), WidgetClassError> {
        if !self.get_realized() || (self.get_window().is_none() && self.in_raster_toplevel()) {
            return Ok(());
        }
        let window = self.get_window().ok_or(WidgetError::HierarchyUnavailable)?;
        window
            .native_display()
            .worker()
            .wait_native(self.invalidate_damage(rectangles, recursion, translate_own_window))
            .map_err(GdkWindowError::Worker)
            .map_err(WidgetNativeError::Native)
            .and_then(|result| result)
            .map_err(|error| WidgetClassError::Native(Box::new(error)))
    }

    async fn invalidate_damage(
        &self,
        rectangles: &[GdkRectangle],
        recursion: WindowDamageRecursion,
        translate_own_window: bool,
    ) -> Result<(), WidgetNativeError> {
        let window = self.get_window().ok_or(WidgetNativeError::MissingWindow)?;
        let scale = window.get_scale_factor();
        let mut region = GdkWindowRegion::default();
        for rectangle in rectangles {
            if rectangle.width <= 0 || rectangle.height <= 0 {
                continue;
            }
            let physical = pixel_rect(rectangle)
                .ok()
                .and_then(|logical| scale.damage_rect(logical).ok())
                .ok_or(GdkWindowError::CoordinateRange)?;
            region.union_rectangle(physical);
        }
        if region.is_empty() {
            return Ok(());
        }
        let relative = translate_own_window && self.get_has_window() && self.has_container_parent();
        let weak = self.downgrade();
        if relative {
            let [x, y] = window.damage_position().await?;
            region = region.translated(-x, -y)?;
        }
        match recursion {
            WindowDamageRecursion::None => window.invalidate_region(&region, false).await,
            WindowDamageRecursion::AllWindows => window.invalidate_region(&region, true).await,
            WindowDamageRecursion::OwnedWindows => {
                window
                    .invalidate_maybe_recurse(&region, |child| {
                        child.get_user_data().is_some_and(|data| {
                            data.downcast_ref::<WeakWidgetState>()
                                .is_some_and(|owner| owner.inner.ptr_eq(&weak.inner))
                        })
                    })
                    .await
            }
        }?;
        Ok(())
    }

    // The base class commits its logical allocation before configuring its realized window;
    // native failure keeps that prefix. Submission does not assert presentation.
    pub fn size_allocate_default(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        self.set_allocation(allocation)?;
        if !self.get_realized() || !self.get_has_window() {
            return Ok(());
        }
        // Below a raster toplevel a windowed class is realized windowless: nothing to move.
        if self.get_window().is_none() && self.in_raster_toplevel() {
            return Ok(());
        }
        let result = (|| -> Result<(), WidgetNativeError> {
            let window = self.get_window().ok_or(WidgetNativeError::MissingWindow)?;
            window
                .native_display()
                .worker()
                .wait_native(window.move_resize(
                    f64::from(allocation.x),
                    f64::from(allocation.y),
                    f64::from(allocation.width),
                    f64::from(allocation.height),
                ))
                .map_err(|error| WidgetNativeError::Native(GdkWindowError::Worker(error)))??;
            Ok(())
        })();
        result.map_err(|error| WidgetClassError::Native(Box::new(error)))
    }

    pub fn allocation(&self) -> GdkRectangle {
        self.inner.allocation.get()
    }

    pub fn clip(&self) -> GdkRectangle {
        self.inner.clip.get()
    }

    pub fn allocated_width(&self) -> i32 {
        self.allocation().width
    }

    pub fn allocated_height(&self) -> i32 {
        self.allocation().height
    }

    pub fn allocated_baseline(&self) -> i32 {
        self.inner.allocated_baseline.get()
    }

    /// gtk_widget_set_allocation: stores any rectangle, negative sizes included, and resets the
    /// clip to it without moving windows; only visible or toplevel widgets accept it, as in GTK.
    pub fn set_allocation(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        if !self.is_visible() && !self.is_toplevel() {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.store_allocation(allocation)
    }

    // Owners that place internal children directly, outside size_allocate, store the result
    // even for currently hidden children; their computed sizes must not be negative.
    pub(crate) fn set_allocation_unchecked(
        &self,
        allocation: GdkRectangle,
    ) -> Result<(), WidgetClassError> {
        if allocation.width < 0 || allocation.height < 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.store_allocation(allocation)
    }

    fn store_allocation(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        self.ensure_live()?;
        self.bump_layout_revision();
        if self.inner.allocation.get() != allocation {
            self.invalidate_retained_drawing();
        }
        self.inner.allocation.set(allocation);
        self.inner.clip.set(allocation);
        Ok(())
    }

    // A class publishes its completed clip during allocation; ancestors resolve clips from their
    // actual children, so this commit must not rewrite an ancestor mid-allocation.
    pub(crate) fn set_allocation_clip(&self, clip: GdkRectangle) -> Result<(), WidgetClassError> {
        self.ensure_live()?;
        if clip.width < 0 || clip.height < 0 {
            return Err(WidgetClassError::InvalidRequest);
        }
        self.bump_layout_revision();
        if self.inner.clip.get() != clip {
            self.invalidate_retained_drawing();
        }
        self.inner.clip.set(clip);
        Ok(())
    }

    pub fn set_clip(&self, clip: GdkRectangle) -> Result<(), WidgetClassError> {
        // gtk_widget_set_clip returns without a change for a hidden non-toplevel widget.
        if !self.is_visible() && !self.is_toplevel() {
            return Ok(());
        }
        self.set_allocation_clip(clip)?;
        let window = self.get_window().map(|window| window.native_window());
        let mut inherited_clip = clip;
        let mut parent = self.checked_container_parent()?;
        while let Some(widget) = parent {
            if widget.get_window().map(|window| window.native_window()) != window {
                break;
            }
            let expanded = widget
                .clip()
                .union(&inherited_clip)
                .map_err(|_| WidgetClassError::InvalidRequest)?;
            if expanded == widget.clip() {
                break;
            }
            widget.bump_layout_revision();
            widget.inner.clip.set(expanded);
            inherited_clip = expanded;
            parent = widget.checked_container_parent()?;
        }
        Ok(())
    }

    pub fn intersect(
        &self,
        rectangle: &GdkRectangle,
    ) -> Result<Option<GdkRectangle>, GeometryError> {
        let allocation = self.allocation();
        let mut intersection = allocation.intersect(rectangle)?;
        if self.get_has_window() {
            if let Some(rectangle) = &mut intersection {
                rectangle.x = rectangle.x.checked_sub(allocation.x).ok_or(OVERFLOW)?;
                rectangle.y = rectangle.y.checked_sub(allocation.y).ok_or(OVERFLOW)?;
            }
        }
        Ok(intersection)
    }

    /// Allocation-space intersection stays in the parent's coordinates even for
    /// windowed widgets; unlike intersect, this operation never translates it.
    pub fn region_intersect(
        &self,
        region: &GdkWindowRegion,
    ) -> Result<GdkWindowRegion, GeometryError> {
        let allocation = self.allocation();
        if allocation.width < 0 || allocation.height < 0 {
            return Err(OVERFLOW);
        }
        Ok(region.intersection(pixel_rect(&allocation)?))
    }

    pub fn visible_through_ancestors(&self) -> bool {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if !widget.is_visible() {
                return false;
            }
            current = widget.container_parent();
        }
        true
    }

    pub fn layout_properties(&self) -> WidgetLayoutProperties {
        self.inner.layout.get()
    }

    pub fn horizontal_alignment(&self) -> WidgetAlignment {
        self.layout_properties().horizontal_alignment()
    }

    pub fn vertical_alignment(&self) -> WidgetAlignment {
        self.layout_properties().vertical_alignment()
    }

    pub fn vertical_alignment_with_baseline(&self) -> WidgetAlignment {
        self.layout_properties().vertical_alignment_with_baseline()
    }

    pub fn margin_left(&self) -> i16 {
        self.layout_properties().margins().left
    }

    pub fn margin_right(&self) -> i16 {
        self.layout_properties().margins().right
    }

    pub fn margin_top(&self) -> i16 {
        self.layout_properties().margins().top
    }

    pub fn margin_bottom(&self) -> i16 {
        self.layout_properties().margins().bottom
    }

    pub fn size_request(&self) -> WidgetSizeRequest {
        self.layout_properties().size_request()
    }

    /// Read the widget's own horizontal flag, excluding automatic child expansion.
    pub fn horizontal_expand(&self) -> bool {
        self.layout_properties()
            .expansion(WidgetLayoutAxis::Horizontal)
            .requested
    }

    pub fn horizontal_expand_set(&self) -> bool {
        self.layout_properties()
            .expansion(WidgetLayoutAxis::Horizontal)
            .explicitly_set
    }

    /// Read the widget's own vertical flag, excluding automatic child expansion.
    pub fn vertical_expand(&self) -> bool {
        self.layout_properties()
            .expansion(WidgetLayoutAxis::Vertical)
            .requested
    }

    pub fn vertical_expand_set(&self) -> bool {
        self.layout_properties()
            .expansion(WidgetLayoutAxis::Vertical)
            .explicitly_set
    }

    pub(super) fn update_layout(
        &self,
        edit: impl FnOnce(&mut WidgetLayoutProperties),
    ) -> Result<(), WidgetLayoutError> {
        self.update_layout_ordered(edit, MarginNotificationOrder::Physical)
    }

    // The notification policy stays installed while resize queueing and change observers run.
    fn update_layout_ordered(
        &self,
        edit: impl FnOnce(&mut WidgetLayoutProperties),
        margin_order: MarginNotificationOrder,
    ) -> Result<(), WidgetLayoutError> {
        self.ensure_live()?;
        let previous = self.inner.layout.get();
        let mut current = previous;
        edit(&mut current);
        if previous == current {
            return Ok(());
        }
        let policy = LayoutNotificationPolicy {
            direction: self.direction(),
            margin_order,
        };
        let previous_policy = self.inner.layout_notification_policy.replace(Some(policy));
        self.bump_layout_revision();
        self.inner.layout.set(current);
        let queued = if previous.horizontal_expansion != current.horizontal_expansion
            || previous.vertical_expansion != current.vertical_expansion
        {
            self.queue_compute_expand()
        } else {
            self.queue_resize()
        };
        if queued.is_ok() {
            self.inner
                .changed
                .emit(&WidgetChange::Layout(PropertyChange { previous, current }));
        }
        self.inner.layout_notification_policy.set(previous_policy);
        Ok(queued?)
    }

    /// Commit one stored alignment; baseline-aware interpretation is explicit.
    pub fn set_alignment(
        &self,
        axis: WidgetLayoutAxis,
        alignment: WidgetAlignment,
    ) -> Result<(), WidgetLayoutError> {
        if axis == WidgetLayoutAxis::Horizontal && alignment == WidgetAlignment::Baseline {
            return Err(WidgetLayoutError::InvalidAlignment);
        }
        self.update_layout(|properties| match axis {
            WidgetLayoutAxis::Horizontal => properties.horizontal = alignment,
            WidgetLayoutAxis::Vertical => properties.vertical = alignment,
        })
    }

    /// Commit all signed physical margins at once.
    pub fn set_margins(&self, margins: WidgetMargins) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| properties.margins = margins)
    }

    /// Set both explicit minimum dimensions; -1 unsets and zero normalizes to one.
    /// Margins are excluded from stored requests.
    pub fn set_size_request(&self, width: i32, height: i32) -> Result<(), WidgetLayoutError> {
        let request = WidgetSizeRequest::new(width, height)?;
        self.update_layout(|properties| properties.size_request = request)
    }

    /// Explicitly set one expansion flag and its override, including setting false
    /// on a default false flag. This preserves GTK's separate expand-set policy.
    pub fn set_expand(
        &self,
        axis: WidgetLayoutAxis,
        expand: bool,
    ) -> Result<(), WidgetLayoutError> {
        // gtk_widget_set_expand notifies the flag and its expand-set twin under one freeze,
        // the twin even when it was already set.
        let _freeze = self.freeze_property_notify();
        let before = self.layout_properties();
        self.update_layout(|properties| {
            let expansion = WidgetExpansion {
                requested: expand,
                explicitly_set: true,
            };
            match axis {
                WidgetLayoutAxis::Horizontal => properties.horizontal_expansion = expansion,
                WidgetLayoutAxis::Vertical => properties.vertical_expansion = expansion,
            }
        })?;
        if self.layout_properties() != before {
            self.notify_property(match axis {
                WidgetLayoutAxis::Horizontal => "hexpand-set",
                WidgetLayoutAxis::Vertical => "vexpand-set",
            });
        }
        Ok(())
    }

    /// Enable/disable the override without changing the stored expansion flag.
    /// Automatic subtree computation remains supplied by the owning container.
    pub fn set_expand_override(
        &self,
        axis: WidgetLayoutAxis,
        explicitly_set: bool,
    ) -> Result<(), WidgetLayoutError> {
        self.update_layout(|properties| match axis {
            WidgetLayoutAxis::Horizontal => {
                properties.horizontal_expansion.explicitly_set = explicitly_set
            }
            WidgetLayoutAxis::Vertical => {
                properties.vertical_expansion.explicitly_set = explicitly_set
            }
        })
    }

    fn preferred_requests(
        &self,
        with_natural: bool,
    ) -> Result<(Requisition, Option<Requisition>), WidgetClassError> {
        let (minimum, natural, _) = self.preferred_requests_with_baselines(with_natural)?;
        Ok((minimum, natural))
    }

    pub(crate) fn preferred_minimum_and_baseline(
        &self,
    ) -> Result<(Requisition, i32), WidgetClassError> {
        let (minimum, _, baselines) = self.preferred_requests_with_baselines(false)?;
        Ok((minimum, baselines.minimum))
    }

    fn preferred_requests_with_baselines(
        &self,
        with_natural: bool,
    ) -> Result<(Requisition, Option<Requisition>, WidgetBaselines), WidgetClassError> {
        self.ensure_live()?;
        let first_axis = if self.request_mode()? == WidgetRequestMode::HeightForWidth {
            WidgetLayoutAxis::Horizontal
        } else {
            WidgetLayoutAxis::Vertical
        };
        let second_axis = other_axis(first_axis);
        let (first, first_baselines) = self.measured_request(first_axis, -1)?;
        let (second_min, minimum_baselines) = self.measured_request(second_axis, first.minimum)?;
        let second_nat = if with_natural {
            Some(self.measured_request(second_axis, first.natural)?)
        } else {
            None
        };
        let requisition = |first: i32, second: i32| match first_axis {
            WidgetLayoutAxis::Horizontal => Requisition {
                width: first,
                height: second,
            },
            WidgetLayoutAxis::Vertical => Requisition {
                width: second,
                height: first,
            },
        };
        let minimum = requisition(first.minimum, second_min.minimum);
        let natural = second_nat.map(|(second, _)| requisition(first.natural, second.natural));
        let baselines = if first_axis == WidgetLayoutAxis::Horizontal {
            WidgetBaselines {
                minimum: minimum_baselines.minimum,
                natural: second_nat.map_or(NO_WIDGET_BASELINE, |(_, baselines)| baselines.natural),
            }
        } else {
            first_baselines
        };
        Ok((minimum, natural, baselines))
    }

    pub fn preferred_size(&self) -> Result<(Requisition, Requisition), WidgetClassError> {
        let (minimum, natural) = self.preferred_requests(true)?;
        Ok((minimum, natural.ok_or(WidgetClassError::InvalidRequest)?))
    }

    pub fn size_allocate(&self, allocation: GdkRectangle) -> Result<(), WidgetClassError> {
        self.size_allocate_with_baseline(allocation, NO_WIDGET_BASELINE)
    }
}

// Own allocation and pending child allocation are distinct canonical flags;
// neither flag promises executed layout.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WidgetFrameRequest {
    pub resize: bool,
    pub allocate: bool,
    pub allocate_child: bool,
    pub compute_expand: bool,
    pub damage: Vec<GdkRectangle>,
    pub whole_damage: bool,
}

#[derive(Clone)]
pub struct WidgetLayoutRequest {
    pub widget: WidgetState,
    pub request: WidgetFrameRequest,
}

// One lazy renderer per frame owner keeps the device, pipelines and upload
// buffers alive across native child paints. Reuse completed small layers so
// repeated icons and borders need no dispatch or GPU readback.
type WidgetRendererOwner = Rc<WidgetRenderer>;

#[derive(Default)]
pub(super) struct WidgetRenderer {
    layers: RefCell<
        std::collections::VecDeque<(
            crate::vector_render::VectorScene,
            crate::image::ImageSnapshot,
        )>,
    >,
}

impl WidgetRenderer {
    fn render(
        &self,
        scene: crate::vector_render::VectorScene,
    ) -> Result<crate::image::ImageSnapshot, crate::renderer::RenderError> {
        // Bound retained pixel and geometry storage to eight MiB per owner.
        const MAX_LAYERS: usize = 32;
        const MAX_LAYER_BYTES: usize = 256 * 1024;
        let cacheable = scene.storage_bytes() <= MAX_LAYER_BYTES
            && scene.dimensions().pixel_count()
                <= ((MAX_LAYER_BYTES - scene.storage_bytes())
                    / std::mem::size_of::<crate::surface::RgbaPixel>()) as u64;
        if cacheable {
            let mut layers = self.layers.borrow_mut();
            if let Some(index) = layers.iter().position(|(key, _)| *key == scene) {
                let entry = layers.remove(index).expect("matching layer");
                let image = entry.1.clone();
                layers.push_front(entry);
                return Ok(image);
            }
        }
        let surface = crate::vector_cpu::render_vector_cpu(&scene)?;
        let image = crate::image::ImageSnapshot::from_pixels(Arc::new(
            crate::image::ImagePixels::new(surface, scene.output_profile()),
        ));
        if cacheable {
            let mut layers = self.layers.borrow_mut();
            if layers.len() == MAX_LAYERS {
                layers.pop_back();
            }
            layers.push_front((scene, image.clone()));
        }
        Ok(image)
    }
}

#[derive(Clone, Copy)]
pub(super) struct WidgetDrawClip {
    bounds: [f64; 4],
}

impl WidgetDrawClip {
    fn from_rect(rectangle: PixelRect) -> Self {
        Self {
            bounds: [
                rectangle.x() as f64,
                rectangle.y() as f64,
                rectangle.right() as f64,
                rectangle.bottom() as f64,
            ],
        }
    }

    fn intersection(self, other: Self) -> Self {
        let x = self.bounds[0].max(other.bounds[0]);
        let y = self.bounds[1].max(other.bounds[1]);
        Self {
            bounds: [
                x,
                y,
                self.bounds[2].min(other.bounds[2]).max(x),
                self.bounds[3].min(other.bounds[3]).max(y),
            ],
        }
    }

    fn translated(self, x: f64, y: f64) -> Result<Self, GeometryError> {
        let bounds = [
            self.bounds[0] + x,
            self.bounds[1] + y,
            self.bounds[2] + x,
            self.bounds[3] + y,
        ];
        if bounds.iter().any(|value| {
            !value.is_finite() || value.abs() > crate::vector_path::MAX_PATH_COORDINATE
        }) {
            return Err(OVERFLOW);
        }
        Ok(Self { bounds })
    }

    fn contains(self, x: f64, y: f64) -> bool {
        x >= self.bounds[0] && y >= self.bounds[1] && x < self.bounds[2] && y < self.bounds[3]
    }

    fn mapped_bounds(self, transform: VectorTransform) -> Result<PixelRect, GeometryError> {
        let mut minimum = [f64::INFINITY; 2];
        let mut maximum = [f64::NEG_INFINITY; 2];
        for [x, y] in [
            [self.bounds[0], self.bounds[1]],
            [self.bounds[2], self.bounds[1]],
            [self.bounds[0], self.bounds[3]],
            [self.bounds[2], self.bounds[3]],
        ] {
            let point = crate::vector_path::PathPoint::new(x, y).map_err(|_| OVERFLOW)?;
            let point = transform.apply(point).map_err(|_| OVERFLOW)?;
            minimum[0] = minimum[0].min(point.x());
            minimum[1] = minimum[1].min(point.y());
            maximum[0] = maximum[0].max(point.x());
            maximum[1] = maximum[1].max(point.y());
        }
        let x = minimum[0].floor() as i64;
        let y = minimum[1].floor() as i64;
        let empty = self.bounds[0] == self.bounds[2] || self.bounds[1] == self.bounds[3];
        let extent = |maximum: f64, origin: i64| -> Result<u32, GeometryError> {
            if empty {
                return Ok(0);
            }
            u32::try_from(maximum.ceil() as i64 - origin).map_err(|_| OVERFLOW)
        };
        PixelRect::new(x, y, extent(maximum[0], x)?, extent(maximum[1], y)?)
    }
}

// Drawing authority owns a CPU surface and local clip; fills honor opacity and no RefCell
// borrow is held during draw handlers. Vector scenes render in device pixels.
#[derive(Clone)]
pub struct WidgetDrawContext {
    pub(super) target: Rc<RefCell<crate::surface::CpuSurface>>,
    pub(super) origin: [i64; 2],
    pub(super) device_offset: [i64; 2],
    pub(super) device_clip: Option<PixelRect>,
    // Disjoint damage in native scratch coordinates, shared by descendants.
    pub(super) native_damage: Option<Rc<GdkWindowRegion>>,
    pub(super) basis: Option<VectorTransform>,
    pub(super) sample_clip: Option<WidgetDrawClip>,
    pub(super) output_profile: crate::color::RgbProfile,
    pub(super) draw_all_windows: bool,
    pub(super) scale: crate::scaling::ScaleFactor,
    pub(super) renderer: WidgetRendererOwner,
    pub(super) native_frame: Option<crate::gdk_window::WeakGdkDrawingContext>,
    /// The event window of an unbuffered expose (gtk_cairo_set_event_window).
    pub(super) direct_window: Option<crate::gdk_window::WeakGdkWindow>,
    pub(super) direct_surface: bool,
    pub(super) gpu_list: Option<Rc<RefCell<crate::gpu::GpuDrawList>>>,
    pub clip: PixelRect,
    pub opacity: f64,
}

#[derive(Debug)]
pub(crate) enum WidgetVectorPaintError {
    Widget(WidgetError),
    Geometry(GeometryError),
    Transform(crate::vector_transform::VectorTransformError),
    Prepare(crate::vector_render::VectorRenderError),
    Render(crate::renderer::RenderError),
    Image(crate::image::ImageError),
}

impl std::fmt::Display for WidgetVectorPaintError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Widget(error) => error.fmt(formatter),
            Self::Geometry(error) => error.fmt(formatter),
            Self::Transform(error) => error.fmt(formatter),
            Self::Prepare(error) => error.fmt(formatter),
            Self::Render(error) => write!(formatter, "{error:?}"),
            Self::Image(error) => error.fmt(formatter),
        }
    }
}

impl std::error::Error for WidgetVectorPaintError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Geometry(error) => Some(error),
            Self::Transform(error) => Some(error),
            Self::Prepare(error) => Some(error),
            Self::Image(error) => Some(error),
            Self::Render(_) => None,
        }
    }
}

impl WidgetDrawContext {
    pub fn new(target: Rc<RefCell<crate::surface::CpuSurface>>, clip: PixelRect) -> Self {
        Self {
            target,
            origin: [0; 2],
            device_offset: [0; 2],
            device_clip: None,
            native_damage: None,
            basis: None,
            sample_clip: None,
            output_profile: crate::color::RgbProfile::Srgb,
            draw_all_windows: false,
            scale: crate::scaling::ScaleFactor::default(),
            renderer: Rc::default(),
            native_frame: None,
            direct_window: None,
            direct_surface: false,
            gpu_list: None,
            clip,
            opacity: 1.0,
        }
    }

    pub fn with_direct_surface(mut self, direct: bool) -> Self {
        self.direct_surface = direct;
        self
    }

    pub fn with_gpu_list(mut self, list: Rc<RefCell<crate::gpu::GpuDrawList>>) -> Self {
        self.gpu_list = Some(list);
        self
    }

    pub(crate) fn from_device_transform(
        target: Rc<RefCell<crate::surface::CpuSurface>>,
        device_clip: PixelRect,
        transform: VectorTransform,
        scale: crate::scaling::ScaleFactor,
        profile: crate::color::RgbProfile,
        frame: Option<crate::gdk_window::WeakGdkDrawingContext>,
    ) -> Result<Self, crate::vector_transform::VectorTransformError> {
        let logical = transform.inverse()?.pixel_bounds(device_clip)?;
        Ok(Self {
            device_clip: Some(device_clip),
            basis: Some(transform),
            scale,
            output_profile: profile,
            native_frame: frame,
            draw_all_windows: true,
            ..Self::new(target, logical)
        })
    }

    // Compose logical geometry and its local clip before the current device
    // basis. Native-frame authority and physical clip bounds remain independent.
    pub fn with_transform(
        mut self,
        transform: VectorTransform,
    ) -> Result<Self, crate::vector_transform::VectorTransformError> {
        transform.inverse()?;
        let basis = transform.then(self.basis())?;
        basis.inverse()?;
        self.basis = Some(basis);
        Ok(self)
    }

    fn basis(&self) -> VectorTransform {
        self.basis
            .unwrap_or_else(|| VectorTransform::from_scale(self.scale))
    }

    fn device_transform(
        &self,
    ) -> Result<VectorTransform, crate::vector_transform::VectorTransformError> {
        VectorTransform::translation(-(self.origin[0] as f64), -(self.origin[1] as f64))?
            .then(self.basis())?
            .then(VectorTransform::translation(
                -(self.device_offset[0] as f64),
                -(self.device_offset[1] as f64),
            )?)
    }

    fn effective_clip(&self) -> WidgetDrawClip {
        let public = WidgetDrawClip::from_rect(self.clip);
        self.sample_clip
            .map_or(public, |clip| public.intersection(clip))
    }

    pub(crate) fn with_widget_renderer(mut self, widget: &WidgetState) -> Self {
        self.renderer = widget.inner.frame.renderer.clone();
        self
    }

    /// A context bound to a native frame is usable only while that frame and its scale last.
    pub(super) fn check_current(&self) -> Result<(), WidgetError> {
        if self.native_frame.as_ref().is_some_and(|frame| {
            frame.upgrade().is_none_or(|frame| {
                !frame.is_valid() || frame.get_window().get_scale_factor() != self.scale
            })
        }) {
            return Err(WidgetError::HierarchyUnavailable);
        }
        Ok(())
    }

    fn checked_opacity(&self) -> Result<f64, WidgetError> {
        self.check_current()?;
        if !self.opacity.is_finite() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        Ok(self.opacity.clamp(0.0, 1.0))
    }

    pub fn device_scale(&self) -> crate::scaling::ScaleFactor {
        self.scale
    }

    pub fn output_profile(&self) -> crate::color::RgbProfile {
        self.output_profile
    }

    pub fn with_scale(mut self, scale: crate::scaling::ScaleFactor) -> Result<Self, WidgetError> {
        self.check_current()?;
        if self
            .native_frame
            .as_ref()
            .and_then(|frame| frame.upgrade())
            .is_some_and(|frame| frame.get_window().get_scale_factor() != scale)
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        if let (Some(basis), true) = (self.basis, scale != self.scale) {
            let old = f64::from(self.scale.numerator()) / f64::from(self.scale.denominator());
            let new = f64::from(scale.numerator()) / f64::from(scale.denominator());
            let ratio = new / old;
            let scaled = VectorTransform::scaling(ratio, ratio)
                .and_then(|scaling| basis.then(scaling))
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
            self.basis = Some(scaled);
        }
        self.scale = scale;
        Ok(self)
    }

    pub fn with_renderer(mut self, _renderer: crate::renderer::Renderer) -> Self {
        self.renderer = Rc::new(WidgetRenderer::default());
        self
    }

    pub fn target_window(&self) -> Result<Option<crate::gdk_window::GdkWindow>, WidgetError> {
        self.check_current()?;
        if self.draw_all_windows {
            return Ok(None);
        }
        Ok(self
            .native_frame
            .as_ref()
            .and_then(|frame| frame.upgrade())
            .map(|frame| frame.get_window())
            .or_else(|| {
                self.direct_window
                    .as_ref()
                    .and_then(|window| window.upgrade())
            }))
    }

    pub(crate) fn translated(&self, x: i64, y: i64) -> Result<Self, GeometryError> {
        let inverse_x = x.checked_neg().ok_or(OVERFLOW)?;
        let inverse_y = y.checked_neg().ok_or(OVERFLOW)?;
        Ok(Self {
            origin: [
                self.origin[0].checked_sub(x).ok_or(OVERFLOW)?,
                self.origin[1].checked_sub(y).ok_or(OVERFLOW)?,
            ],
            clip: self.clip.translated(inverse_x, inverse_y)?,
            sample_clip: self
                .sample_clip
                .map(|clip| clip.translated(inverse_x as f64, inverse_y as f64))
                .transpose()?,
            ..self.clone()
        })
    }

    pub(crate) fn translated_native(
        &self,
        x: i64,
        y: i64,
        native_scale: crate::scaling::ScaleFactor,
    ) -> Result<Self, GeometryError> {
        let clip = self.device_clip_rectangle(self.clip)?;
        let mut translated = self.clone();
        let dx = native_scale.physical_to_logical(x);
        let dy = native_scale.physical_to_logical(y);
        let sample_clip = self.effective_clip().translated(-dx, -dy)?;
        if self.basis.is_none() && self.scale == native_scale {
            translated.device_offset = [
                self.device_offset[0].checked_sub(x).ok_or(OVERFLOW)?,
                self.device_offset[1].checked_sub(y).ok_or(OVERFLOW)?,
            ];
        } else {
            translated.basis = Some(
                VectorTransform::translation(dx, dy)
                    .and_then(|translation| translation.then(self.basis()))
                    .map_err(|_| OVERFLOW)?,
            );
        }
        translated.device_clip = Some(clip);
        translated.sample_clip = Some(sample_clip);
        translated.clip = sample_clip.mapped_bounds(VectorTransform::IDENTITY)?;
        Ok(translated)
    }

    fn device_rectangle(&self, rectangle: PixelRect) -> Result<PixelRect, GeometryError> {
        if self.basis.is_some() {
            return self
                .device_transform()
                .and_then(|transform| transform.pixel_bounds(rectangle))
                .map_err(|_| OVERFLOW);
        }
        let local = rectangle.translated(
            self.origin[0].checked_neg().ok_or(OVERFLOW)?,
            self.origin[1].checked_neg().ok_or(OVERFLOW)?,
        )?;
        self.scale
            .snap_rect(local)
            .map_err(|_| OVERFLOW)?
            .translated(
                self.device_offset[0].checked_neg().ok_or(OVERFLOW)?,
                self.device_offset[1].checked_neg().ok_or(OVERFLOW)?,
            )
    }

    fn device_clip_rectangle(&self, rectangle: PixelRect) -> Result<PixelRect, GeometryError> {
        let clip = self
            .effective_clip()
            .intersection(WidgetDrawClip::from_rect(rectangle));
        let transform = self.device_transform().map_err(|_| OVERFLOW)?;
        let physical = clip.mapped_bounds(transform)?;
        match self.device_clip {
            Some(clip) => Ok(physical
                .intersection(clip)
                .unwrap_or(PixelRect::new(0, 0, 0, 0)?)),
            None => Ok(physical),
        }
    }

    fn logical_surface_bounds(
        &self,
        dimensions: crate::geometry::PixelDimensions,
    ) -> Result<PixelRect, GeometryError> {
        if self.basis.is_some() {
            return self
                .device_transform()
                .and_then(|transform| transform.inverse())
                .and_then(|inverse| inverse.pixel_bounds(dimensions.bounds()))
                .map_err(|_| OVERFLOW);
        }
        let bounds = dimensions
            .bounds()
            .translated(self.device_offset[0], self.device_offset[1])?;
        self.scale
            .inverse()
            .damage_rect(bounds)
            .map_err(|_| OVERFLOW)?
            .translated(self.origin[0], self.origin[1])
    }

    fn has_fractional_clip(&self) -> bool {
        self.sample_clip.is_some()
            && (self.scale.denominator() != 1
                || self
                    .effective_clip()
                    .bounds
                    .iter()
                    .any(|edge| edge.fract() != 0.0))
    }

    pub(crate) fn paint_image(
        &self,
        image: &crate::image::ImageSnapshot,
        bounds: PixelRect,
    ) -> Result<crate::image::ImageGeometry, crate::image::ImageError> {
        let opacity = self.checked_opacity()?;
        let dimensions = self.target.borrow().dimensions();
        let mut geometry = image.geometry(bounds, self.clip)?;
        let logical_bounds = self.logical_surface_bounds(dimensions)?;
        geometry.painted = geometry
            .painted
            .and_then(|rectangle| rectangle.intersection(logical_bounds));
        let (Some(logical_image), Some(logical_clip), Some(pixels)) =
            (geometry.image, geometry.painted, image.storage.pixels())
        else {
            return Ok(geometry);
        };
        if self.basis.is_some() || self.has_fractional_clip() {
            let (visited, _) = self.paint_scaled_pixels(pixels, logical_image, logical_clip)?;
            if visited == 0 {
                geometry.painted = None;
            }
            return Ok(geometry);
        }
        let physical_image = self.device_rectangle(logical_image)?;
        let physical_clip = self.device_clip_rectangle(logical_clip)?;
        if physical_image.is_empty() || physical_clip.is_empty() {
            geometry.painted = None;
            return Ok(geometry);
        }
        if let Some(gpu_list) = &self.gpu_list {
            if let Some(area) = physical_image
                .intersection(physical_clip)
                .and_then(|area| area.intersection(dimensions.bounds()))
            {
                let dims = crate::geometry::PixelDimensions::new(area.width(), area.height())?;
                let mut local =
                    crate::surface::CpuSurface::new(dims, crate::surface::RgbaPixel::TRANSPARENT)?;
                let shifted_image = physical_image.translated(-area.x(), -area.y())?;
                let shifted_clip = PixelRect::new(0, 0, area.width(), area.height())?;
                image.paint_region(
                    &mut local,
                    shifted_image,
                    shifted_clip,
                    self.output_profile,
                    opacity,
                )?;
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::ImageQuad {
                    rect: area,
                    clip: area,
                    src_w: area.width(),
                    src_h: area.height(),
                    pixels: local.pixels().to_vec(),
                });
            }
            return Ok(geometry);
        }
        image.paint_region(
            &mut self.target.borrow_mut(),
            physical_image,
            physical_clip,
            self.output_profile,
            opacity,
        )?;
        Ok(geometry)
    }

    pub(crate) fn direct_physical_target(
        &self,
        logical_bounds: PixelRect,
    ) -> Result<Option<(crate::scaling::ScaleFactor, PixelRect)>, crate::image::ImageError> {
        if self.basis.is_some()
            || self.has_fractional_clip()
            || self.checked_opacity()? != 1.0
        {
            return Ok(None);
        }
        let physical = self.device_rectangle(logical_bounds)?;
        Ok((!physical.is_empty()).then_some((self.scale, physical)))
    }

    pub(crate) fn paint_physical_image(
        &self,
        image: &crate::image::ImageSnapshot,
        logical_bounds: PixelRect,
    ) -> Result<(), crate::image::ImageError> {
        let Some(logical_clip) = logical_bounds
            .intersection(self.clip)
            .and_then(|r| {
                let dims = self.target.borrow().dimensions();
                self.logical_surface_bounds(dims).ok().and_then(|b| r.intersection(b))
            })
        else {
            return Ok(());
        };
        let physical_image = self.device_rectangle(logical_bounds)?;
        let physical_clip = self.device_clip_rectangle(logical_clip)?;
        if physical_image.is_empty() || physical_clip.is_empty() {
            return Ok(());
        }
        if let Some(gpu_list) = &self.gpu_list {
            if let Some(area) = physical_image.intersection(physical_clip) {
                let dims = crate::geometry::PixelDimensions::new(area.width(), area.height())?;
                let mut local =
                    crate::surface::CpuSurface::new(dims, crate::surface::RgbaPixel::TRANSPARENT)?;
                let shifted_image = physical_image.translated(-area.x(), -area.y())?;
                let shifted_clip = PixelRect::new(0, 0, area.width(), area.height())?;
                image.paint_region(
                    &mut local,
                    shifted_image,
                    shifted_clip,
                    self.output_profile,
                    1.0,
                )?;
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::ImageQuad {
                    rect: area,
                    clip: area,
                    src_w: area.width(),
                    src_h: area.height(),
                    pixels: local.pixels().to_vec(),
                });
            }
            return Ok(());
        }
        image.paint_region(
            &mut self.target.borrow_mut(),
            physical_image,
            physical_clip,
            self.output_profile,
            1.0,
        )?;
        Ok(())
    }

    // A transformed image/scalar operation samples source data in destination-primary linear light;
    // the destination changes only after every pixel was sampled.
    pub(crate) fn paint_scaled_pixels(
        &self,
        pixels: &crate::image::ImagePixels,
        bounds: PixelRect,
        clip: PixelRect,
    ) -> Result<(usize, usize), crate::image::ImageError> {
        if bounds.is_empty() {
            return Ok((0, 0));
        }
        let dimensions = pixels.dimensions();
        self.paint_affine_pixels(clip, |x, y| {
            pixels.sample_linear(
                (x - bounds.x() as f64) * f64::from(dimensions.width()) / bounds.width() as f64,
                (y - bounds.y() as f64) * f64::from(dimensions.height()) / bounds.height() as f64,
                self.output_profile,
            )
        })
    }

    fn paint_affine_pixels(
        &self,
        logical_bounds: PixelRect,
        sample: impl Fn(f64, f64) -> Result<crate::image::ImageLinearSample, crate::image::ImageError>,
    ) -> Result<(usize, usize), crate::image::ImageError> {
        let opacity = self.checked_opacity()?;
        let profile = self.output_profile;
        let target = self.target.borrow();
        let Some(bounds) = self
            .device_rectangle(logical_bounds)?
            .intersection(self.device_clip_rectangle(self.clip)?)
            .and_then(|bounds| bounds.intersection(target.dimensions().bounds()))
        else {
            return Ok((0, 0));
        };
        let inverse = self
            .device_transform()
            .and_then(|transform| transform.inverse())
            .map_err(|_| OVERFLOW)?;
        let clip = self.effective_clip();
        let source_clip = WidgetDrawClip::from_rect(logical_bounds);
        let offsets = crate::vector_render::VectorCoverage::FourSamples.offsets();
        let weight = opacity / offsets.len() as f64;
        let mut writes = Vec::new();
        let mut local = if self.gpu_list.is_some() {
            let dims = crate::geometry::PixelDimensions::new(bounds.width(), bounds.height())?;
            Some(crate::surface::CpuSurface::new(
                dims,
                crate::surface::RgbaPixel::TRANSPARENT,
            )?)
        } else {
            None
        };
        let mut any_gpu_pixel = false;
        let mut visited = 0usize;
        let mut gamut_clipped = 0usize;
        for y in bounds.y()..bounds.bottom() {
            for x in bounds.x()..bounds.right() {
                let mut premultiplied = [0.0; 3];
                let mut alpha = 0.0;
                let mut admitted = false;
                for &[dx, dy] in offsets {
                    let point = crate::vector_path::PathPoint::new(x as f64 + dx, y as f64 + dy)
                        .map_err(|_| OVERFLOW)?;
                    let point = inverse.apply(point).map_err(|_| OVERFLOW)?;
                    if !clip.contains(point.x(), point.y())
                        || !source_clip.contains(point.x(), point.y())
                    {
                        continue;
                    }
                    admitted = true;
                    let value = sample(point.x(), point.y())?;
                    alpha += value.alpha;
                    for (sum, value) in premultiplied.iter_mut().zip(value.premultiplied) {
                        *sum += value;
                    }
                }
                if !admitted {
                    continue;
                }
                visited += 1;
                alpha = (alpha * weight).clamp(0.0, 1.0);
                if alpha == 0.0 {
                    continue;
                }
                if let Some(local_surf) = local.as_mut() {
                    let linear =
                        std::array::from_fn(|channel| (premultiplied[channel] * weight) / alpha);
                    let result =
                        crate::color::ProfiledColor::encode_output(linear, alpha, profile);
                    local_surf.set_pixel(
                        (x - bounds.x()) as u32,
                        (y - bounds.y()) as u32,
                        result.color.to_pixel(),
                    )?;
                    any_gpu_pixel = true;
                    gamut_clipped += usize::from(result.gamut_clipped);
                    continue;
                }
                let destination = target
                    .pixel(x as u32, y as u32)
                    .ok_or(crate::surface::SurfaceError::OutOfBounds)?;
                let remaining = (f64::from(destination.alpha) / f64::from(u8::MAX)) * (1.0 - alpha);
                let result_alpha = alpha + remaining;
                let base = crate::color::ProfiledColor::linear_pixel(destination);
                let linear = std::array::from_fn(|channel| {
                    (premultiplied[channel] * weight + base[channel] * remaining) / result_alpha
                });
                let result =
                    crate::color::ProfiledColor::encode_output(linear, result_alpha, profile);
                writes.push((x as u32, y as u32, result.color.to_pixel()));
                gamut_clipped += usize::from(result.gamut_clipped);
            }
        }
        drop(target);
        if let (Some(gpu_list), Some(local_surf)) = (&self.gpu_list, local) {
            if any_gpu_pixel {
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::ImageQuad {
                    rect: bounds,
                    clip: bounds,
                    src_w: bounds.width(),
                    src_h: bounds.height(),
                    pixels: local_surf.pixels().to_vec(),
                });
            }
            return Ok((visited, gamut_clipped));
        }
        let mut target = self.target.borrow_mut();
        for (x, y, pixel) in writes {
            target.set_pixel(x, y, pixel)?;
        }
        Ok((visited, gamut_clipped))
    }

    // Vector preparation and rendering finish without borrowing the destination.
    // Only the current clipped pixels enter its profiled composite.
    // The regular scene uses four samples per pixel. For plain grayscale text, integrate
    // the outline at the final device resolution instead. Resolve the entire batch before
    // painting its background so an unsupported layer can still take the normal scene path.
    pub(crate) fn paint_gray_text(
        &self,
        background: &[crate::vector_render::VectorClippedFill],
        text: &[crate::vector_render::VectorClippedFill],
    ) -> Result<bool, WidgetVectorPaintError> {
        use crate::vector_path::{PathCoverageMask, PathFillRule, PathPoint};
        use WidgetVectorPaintError as E;
        use ab_glyph_rasterizer::{Rasterizer, point};

        // Larger paths (including solid selection rectangles) stay with the tiled renderer.
        const MAX_MASK_SIDE: f64 = 512.0;
        if text.is_empty() || self.checked_opacity().map_err(E::Widget)? != 1.0 {
            return Ok(false);
        }
        let transform = self.device_transform().map_err(E::Transform)?;
        let Some(clip) = self
            .device_clip_rectangle(self.clip)
            .map_err(E::Geometry)?
            .intersection(self.target.borrow().dimensions().bounds())
        else {
            return Ok(true);
        };
        // Native child windows carry a fractional clip even at integral scale.
        // Only the device-space clip is range-checked: a scrolled document's
        // own coordinates can lie far outside the renderer's limit.
        let [x0, y0, x1, y1] = self.effective_clip().bounds;
        let [sx, kx, ky, sy, dx, dy] = transform.coefficients();
        if kx != 0.0 || ky != 0.0 || sx < 0.0 || sy < 0.0 {
            return Ok(false);
        }
        let physical = crate::vector_render::VectorClipRect::new(
            sx * x0 + dx,
            sy * y0 + dy,
            sx * x1 + dx,
            sy * y1 + dy,
        )
        .map_err(E::Prepare)?;
        // Follow WebKit FontCascadeCoreText::drawGlyphs for axis-aligned integer
        // scales. Four horizontal phases are HexTk's choice, independent of RGB order.
        const GLYPH_PHASES: f64 = 4.0;
        // Vertical positions closer than this share one cached mask.
        const GLYPH_ROW_PHASES: f64 = 64.0;
        let [xx, xy, yx, yy, ..] = transform.coefficients();
        let quantize = xy == 0.0 && yx == 0.0 && xx.fract() == 0.0 && yy.fract() == 0.0;
        // A glyph is either a finished mask from an earlier frame or an outline
        // that still has to be rasterized (and is then remembered by its key).
        struct Pending {
            item: crate::vector_render::VectorClippedFill,
            shift: f64,
            key: Option<(GlyphMaskKey, i64, i64)>,
        }
        struct Job {
            mask: Rc<GlyphMask>,
            area: PixelRect,
            visible: PixelRect,
            clip: [f64; 4],
            color: crate::surface::RgbaPixel,
            pending: Option<Pending>,
        }
        let mut jobs: Vec<Job> = Vec::with_capacity(text.len());
        for item in text {
            if item.fill.path.coverage_mask() != PathCoverageMask::Area
                || item.fill.rule != PathFillRule::NonZero
            {
                return Ok(false);
            }
            let item_clip = match item.clip {
                Some(own) => transform
                    .apply_clip(own)
                    .map_err(E::Transform)?
                    .intersection(physical),
                None => physical,
            }
            .bounds();
            let color = item
                .fill
                .color
                .convert(self.output_profile)
                .color
                .to_pixel();
            // The same outline at the same subpixel phase always produces the
            // same coverage. Look it up before touching any geometry.
            let key = match (item.fill.path.glyph_shape, item.fill.path.glyph_origin) {
                (shape, Some(origin)) if shape != 0 && quantize => {
                    let origin = transform.apply(origin).map_err(E::Transform)?;
                    let snapped = (origin.x() * GLYPH_PHASES).round() / GLYPH_PHASES;
                    let column = snapped.floor();
                    let row = origin.y().floor();
                    let key = GlyphMaskKey {
                        shape,
                        scale: [xx.to_bits(), yy.to_bits()],
                        phase: ((snapped - column) * GLYPH_PHASES) as u8,
                        row_phase: ((origin.y() - row) * GLYPH_ROW_PHASES).round() as u8,
                    };
                    Some((key, column as i64, row as i64))
                }
                _ => None,
            };
            if let Some((key, column, row)) = key
                && let Some(mask) = GLYPH_MASKS.with(|masks| masks.borrow().get(&key).cloned())
            {
                let Some(mask) = mask else {
                    continue;
                };
                let area = PixelRect::new(
                    column + i64::from(mask.left),
                    row + i64::from(mask.top),
                    mask.width,
                    mask.height,
                )
                .map_err(E::Geometry)?;
                if let Some(visible) = area.intersection(clip) {
                    jobs.push(Job {
                        mask,
                        area,
                        visible,
                        clip: item_clip,
                        color,
                        pending: None,
                    });
                }
                continue;
            }
            let item = item
                .transformed(transform)
                .map_err(E::Transform)?
                .with_clip(physical);
            let Some(bounds) = item.fill.path.bounds() else {
                continue;
            };
            // Shift the whole outline together. Never round individual vertices,
            // advances, or the clip shared by selected and unselected text.
            let shift = item
                .fill
                .path
                .glyph_origin
                .filter(|_| quantize)
                .map_or(0.0, |p| {
                    let phase = (p.x() * GLYPH_PHASES).round() / GLYPH_PHASES - p.x();
                    // Align one long vertical stem edge without changing the stroke
                    // width. Limit movement to one phase and leave curves alone.
                    const MIN_STEM_FRACTION: f64 = 1.0 / 3.0;
                    let min_length =
                        (bounds.maximum().y() - bounds.minimum().y()) * MIN_STEM_FRACTION;
                    let nearest = item
                        .fill
                        .path
                        .fill_edges()
                        .filter(|edge| {
                            edge.start.x() == edge.end.x()
                                && (edge.end.y() - edge.start.y()).abs() >= min_length
                        })
                        .map(|edge| {
                            let x = edge.start.x() + phase;
                            x.round() - x
                        })
                        .min_by(|a, b| a.abs().total_cmp(&b.abs()));
                    let limit = 1.0 / GLYPH_PHASES;
                    phase + nearest.unwrap_or_default().clamp(-limit, limit)
                });
            let x = (bounds.minimum().x() + shift).floor();
            let y = bounds.minimum().y().floor();
            let width = (bounds.maximum().x() + shift).ceil() - x;
            let height = bounds.maximum().y().ceil() - y;
            if width > MAX_MASK_SIDE || height > MAX_MASK_SIDE {
                return Ok(false);
            }
            if width <= 0.0 || height <= 0.0 {
                if let Some((key, ..)) = key {
                    remember_glyph_mask(key, None);
                }
                continue;
            }
            let area = PixelRect::new(x as i64, y as i64, width as u32, height as u32)
                .map_err(E::Geometry)?;
            // A cached mask must hold the whole glyph, so rasterize it even
            // when this particular placement is clipped away.
            let visible = area.intersection(clip);
            if visible.is_none() && key.is_none() {
                continue;
            }
            jobs.push(Job {
                mask: Rc::new(GlyphMask::default()),
                area,
                visible: visible.unwrap_or(PixelRect::new(0, 0, 0, 0).map_err(E::Geometry)?),
                clip: item_clip,
                color,
                pending: Some(Pending { item, shift, key }),
            });
        }
        if !background.is_empty() {
            self.paint_vector_fills(background)?;
        }
        let mut raster = Rasterizer::new(0, 0);
        let mut target = if self.gpu_list.is_none() {
            Some(self.target.borrow_mut())
        } else {
            None
        };
        for mut job in jobs {
            let area = job.area;
            if let Some(Pending { item, shift, key }) = job.pending.take() {
                raster.reset(area.width() as usize, area.height() as usize);
                let local = |p: PathPoint| {
                    point(
                        (p.x() + shift - area.x() as f64) as f32,
                        (p.y() - area.y() as f64) as f32,
                    )
                };
                for edge in item.fill.path.fill_edges() {
                    raster.draw_line(local(edge.start), local(edge.end));
                }
                let mut coverage = vec![0u8; area.width() as usize * area.height() as usize];
                let stride = area.width() as usize;
                raster.for_each_pixel_2d(|col, row, value| {
                    // Preserve integrated ink across fractional positions. A contrast
                    // curve makes the same stem heavier or lighter as its phase changes.
                    coverage[row as usize * stride + col as usize] =
                        (value.clamp(0.0, 1.0) * 255.0).round() as u8;
                });
                let (left, top) = key.map_or((0, 0), |(_, column, row)| {
                    ((area.x() - column) as i32, (area.y() - row) as i32)
                });
                job.mask = Rc::new(GlyphMask {
                    id: next_glyph_mask_id(),
                    left,
                    top,
                    width: area.width(),
                    height: area.height(),
                    coverage: Rc::from(coverage),
                });
                if let Some((key, ..)) = key {
                    remember_glyph_mask(key, Some(job.mask.clone()));
                }
            }
            let visible = job.visible;
            if visible.is_empty() || job.color.alpha == 0 {
                continue;
            }
            let [left, top, right, bottom] = job.clip;
            if let Some(gpu_list) = &self.gpu_list {
                let cx0 = left.floor() as i64;
                let cy0 = top.floor() as i64;
                let cx1 = right.ceil() as i64;
                let cy1 = bottom.ceil() as i64;
                let glyph_clip = if cx1 > cx0 && cy1 > cy0 {
                    PixelRect::new(cx0, cy0, (cx1 - cx0) as u32, (cy1 - cy0) as u32)
                        .ok()
                        .and_then(|c| visible.intersection(c))
                } else {
                    None
                };
                if let Some(glyph_clip) = glyph_clip {
                    gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::GlyphQuad {
                        key: job.mask.id,
                        rect: area,
                        clip: glyph_clip,
                        color: job.color,
                        mask_w: job.mask.width,
                        mask_h: job.mask.height,
                        coverage: job.mask.coverage.clone(),
                    });
                }
                continue;
            }
            let target = target.as_mut().expect("CPU target active");
            // Most glyphs fit entirely inside the sample clip. Only glyphs
            // straddling a fractional edge need per-pixel overlap math.
            let whole = left <= visible.x() as f64
                && top <= visible.y() as f64
                && right >= visible.right() as f64
                && bottom >= visible.bottom() as f64;
            let overlap =
                |pos: f64, low: f64, high: f64| ((pos + 1.0).min(high) - pos.max(low)).max(0.0);
            let stride = job.mask.width as usize;
            let color = job.color;
            for y in visible.y()..visible.bottom() {
                let row = (y - area.y()) as usize * stride;
                let first = (visible.x() - area.x()) as usize;
                let width = visible.width() as usize;
                let coverage = &job.mask.coverage[row + first..row + first + width];
                let Some(pixels) = target.row_mut(visible.x() as u32, y as u32, width) else {
                    continue;
                };
                for (offset, (destination, &ink)) in pixels.iter_mut().zip(coverage).enumerate() {
                    if ink == 0 {
                        continue;
                    }
                    let mut alpha = u32::from(ink) * u32::from(color.alpha);
                    if !whole {
                        let x = (visible.x() + offset as i64) as f64;
                        let part = overlap(x, left, right) * overlap(y as f64, top, bottom);
                        alpha = (f64::from(alpha) * part).round() as u32;
                    }
                    // Rounded division by 255.
                    let alpha = alpha + 128;
                    let alpha = (alpha + (alpha >> 8)) >> 8;
                    if alpha != 0 {
                        let mut pixel = color;
                        pixel.alpha = alpha as u8;
                        *destination = pixel.source_over(*destination);
                    }
                }
            }
        }
        Ok(true)
    }

    pub(crate) fn paint_vector_fills(
        &self,
        fills: &[crate::vector_render::VectorClippedFill],
    ) -> Result<(), WidgetVectorPaintError> {
        self.paint_vector_fills_with_compositing(
            fills,
            crate::vector_render::VectorCompositing::QuantizedLayers,
        )
    }

    pub(crate) fn paint_vector_fills_with_compositing(
        &self,
        fills: &[crate::vector_render::VectorClippedFill],
        compositing: crate::vector_render::VectorCompositing,
    ) -> Result<(), WidgetVectorPaintError> {
        let paints: Vec<_> = fills
            .iter()
            // Transparent label backgrounds otherwise create a full vector scene
            // and an intermediate image even when the only visible ink is text.
            .filter(|fill| fill.fill.color.alpha() != 0.0)
            .map(|fill| crate::vector_render::VectorClippedPaintFill {
                fill: fill.fill.clone().into(),
                clip: fill.clip,
            })
            .collect();
        self.paint_vector_paints_with_compositing(&paints, compositing)
    }

    pub(crate) fn paint_vector_paints(
        &self,
        fills: &[crate::vector_render::VectorClippedPaintFill],
    ) -> Result<(), WidgetVectorPaintError> {
        self.paint_vector_paints_with_compositing(
            fills,
            crate::vector_render::VectorCompositing::QuantizedLayers,
        )
    }

    pub(crate) fn paint_vector_paints_with_compositing(
        &self,
        fills: &[crate::vector_render::VectorClippedPaintFill],
        compositing: crate::vector_render::VectorCompositing,
    ) -> Result<(), WidgetVectorPaintError> {
        use WidgetVectorPaintError as E;
        let opacity = self.checked_opacity().map_err(E::Widget)?;
        let dimensions = self.target.borrow().dimensions();
        let logical_bounds = self
            .logical_surface_bounds(dimensions)
            .map_err(E::Geometry)?;
        let Some(clip) = self.clip.intersection(logical_bounds) else {
            return Ok(());
        };
        if fills.is_empty() || opacity <= 0.0 {
            return Ok(());
        }
        // Fast path: when every fill in the batch is a pixel-aligned solid rectangle
        // (e.g. Entry chrome/borders/selection/carets, CheckButton boxes), fill directly
        // into the target surface instead of running the tiled 4x MSAA vector pipeline.
        if self.basis.is_none()
            && self.scale.denominator() == 1
            && opacity == 1.0
            && self
                .effective_clip()
                .bounds
                .iter()
                .all(|edge| edge.fract() == 0.0)
        {
            if let Some(rects) =
                extract_aligned_solid_rects(fills, compositing)
            {
                for (rect, pixel) in rects {
                    if !rect.is_empty() && pixel.alpha != 0 {
                        let _ = self.fill(rect, pixel).map_err(E::Widget)?;
                    }
                }
                return Ok(());
            }
        }
        let Some(physical_clip) = self
            .device_clip_rectangle(clip)
            .map_err(E::Geometry)?
            .intersection(dimensions.bounds())
            .filter(|clip| !clip.is_empty())
        else {
            return Ok(());
        };
        let local_dimensions =
            crate::geometry::PixelDimensions::new(physical_clip.width(), physical_clip.height())
                .map_err(E::Geometry)?;
        let transform = self
            .device_transform()
            .and_then(|transform| {
                transform.then(VectorTransform::translation(
                    -(physical_clip.x() as f64),
                    -(physical_clip.y() as f64),
                )?)
            })
            .map_err(E::Transform)?;
        let bounds = self
            .effective_clip()
            .intersection(WidgetDrawClip::from_rect(clip))
            .bounds;
        let paint_clip =
            crate::vector_render::VectorClipRect::new(bounds[0], bounds[1], bounds[2], bounds[3])
                .map_err(E::Prepare)?;
        let local = fills
            .iter()
            .map(|fill| {
                fill.clone()
                    .with_clip(paint_clip)
                    .transformed_affine(transform)
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(E::Transform)?;
        let scene = crate::vector_render::VectorScene::prepare_transformed_paints(
            local_dimensions,
            crate::surface::RgbaPixel::TRANSPARENT,
            self.output_profile,
            crate::vector_render::VectorCoverage::FourSamples,
            &local,
        )
        .map_err(E::Prepare)?
        .with_compositing(compositing);
        let image = self.renderer.render(scene).map_err(E::Render)?;
        let opacity = self
            .checked_opacity()
            .map_err(crate::image::ImageError::from)
            .map_err(E::Image)?;
        if let Some(gpu_list) = &self.gpu_list {
            let mut local = crate::surface::CpuSurface::new(
                local_dimensions,
                crate::surface::RgbaPixel::TRANSPARENT,
            )
            .map_err(crate::image::ImageError::from)
            .map_err(E::Image)?;
            let local_rect = PixelRect::new(0, 0, physical_clip.width(), physical_clip.height())
                .map_err(E::Geometry)?;
            image
                .paint_region(&mut local, local_rect, local_rect, self.output_profile, opacity)
                .map_err(E::Image)?;
            gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::ImageQuad {
                rect: physical_clip,
                clip: physical_clip,
                src_w: physical_clip.width(),
                src_h: physical_clip.height(),
                pixels: local.pixels().to_vec(),
            });
            return Ok(());
        }
        image
            .paint_region(
                &mut self.target.borrow_mut(),
                physical_clip,
                physical_clip,
                self.output_profile,
                opacity,
            )
            .map_err(E::Image)?;
        Ok(())
    }

    // A solid, pixel-aligned CSS box needs neither a vector scene nor
    // a texture readback. Fractional edges still use sampled coverage.
    pub(crate) fn paint_opaque_background(
        &self,
        bounds: PixelRect,
        style: &crate::css::CssComputedStyle,
    ) -> Result<bool, WidgetError> {
        if style.background_image.is_some()
            || style.background_clip != crate::css::CssBackgroundBox::Border
            || style.background.alpha() != 1.0
            || self.basis.is_some()
            || self.scale.denominator() != 1
            || self.checked_opacity()? != 1.0
            || self
                .effective_clip()
                .bounds
                .iter()
                .any(|edge| edge.fract() != 0.0)
        {
            return Ok(false);
        }
        let (Ok(rect), Ok(clip)) = (
            self.device_rectangle(bounds),
            self.device_clip_rectangle(self.clip),
        ) else {
            return Ok(false);
        };
        if let Some(area) = rect.intersection(clip) {
            let pixel = style
                .background
                .convert(self.output_profile)
                .color
                .to_pixel();
            if let Some(gpu_list) = &self.gpu_list {
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::FillRect {
                    rect: area,
                    color: pixel,
                });
            } else {
                self.target.borrow_mut().fill_rect(area, pixel);
            }
        }
        Ok(true)
    }

    /// Paints a uniform rounded box (with optional border) using the GPU SDF shader when
    /// available or the fast analytical CPU fallback otherwise.
    pub fn fill_rounded_box(
        &self,
        bounds: PixelRect,
        radius: f64,
        fill: crate::surface::RgbaPixel,
        border_width: u32,
        border: crate::surface::RgbaPixel,
    ) -> Result<bool, WidgetError> {
        let opacity = self.checked_opacity()?;
        if self.basis.is_some()
            || self.scale.denominator() != 1
            || opacity != 1.0
            || self.output_profile != crate::color::RgbProfile::Srgb
            || self
                .effective_clip()
                .bounds
                .iter()
                .any(|edge| edge.fract() != 0.0)
        {
            return Ok(false);
        }
        let (Ok(rect), Ok(clip)) = (
            self.device_rectangle(bounds),
            self.device_clip_rectangle(self.clip),
        ) else {
            return Ok(false);
        };
        let target_bounds = self.target.borrow().dimensions().bounds();
        let Some(visible) = rect
            .intersection(clip)
            .and_then(|area| area.intersection(target_bounds))
        else {
            return Ok(true);
        };
        let scale = f64::from(self.scale.numerator());
        let w = f64::from(rect.width());
        let h = f64::from(rect.height());
        let r = (radius.max(0.0) * scale).min(w * 0.5).min(h * 0.5);
        let radii = [r; 4];
        let bw = (f64::from(border_width) * scale).min(w * 0.5).min(h * 0.5);
        if fill.alpha == 0 && (bw <= 0.0 || border.alpha == 0) {
            return Ok(true);
        }
        if let Some(gpu_list) = &self.gpu_list {
            gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::RoundedBox {
                rect,
                clip: visible,
                radii: radii.map(|v| v as f32),
                fill,
                border_width: bw as f32,
                border_color: border,
            });
        } else {
            let mut target = self.target.borrow_mut();
            rasterize_rounded_box_cpu(&mut target, rect, visible, radii, fill, bw, border);
        }
        Ok(true)
    }

    /// Fast analytical rounded CSS box painter (background + uniform border).
    /// Returns `Ok(true)` when handled directly without allocating a `VectorScene`.
    pub(crate) fn paint_rounded_css_box(
        &self,
        bounds: PixelRect,
        style: &crate::css::CssComputedStyle,
    ) -> Result<bool, WidgetError> {
        if style.background_image.is_some()
            || style.background_clip != crate::css::CssBackgroundBox::Border
            || self.basis.is_some()
            || self.scale.denominator() != 1
            || self.checked_opacity()? != 1.0
            || self.output_profile != crate::color::RgbProfile::Srgb
            || self
                .effective_clip()
                .bounds
                .iter()
                .any(|edge| edge.fract() != 0.0)
        {
            return Ok(false);
        }
        let (Ok(rect), Ok(clip)) = (
            self.device_rectangle(bounds),
            self.device_clip_rectangle(self.clip),
        ) else {
            return Ok(false);
        };
        let mut target = self.target.borrow_mut();
        let Some(visible) = rect
            .intersection(clip)
            .and_then(|area| area.intersection(target.dimensions().bounds()))
        else {
            return Ok(true);
        };
        let scale = f64::from(self.scale.numerator());
        let w = f64::from(rect.width());
        let h = f64::from(rect.height());
        let resolve = |corner: crate::css::CssCornerRadius| -> (f64, f64) {
            let rx = corner.x.resolve(f64::from(bounds.width())) * scale;
            let ry = corner.y.resolve(f64::from(bounds.height())) * scale;
            (rx.max(0.0), ry.max(0.0))
        };
        let tl = resolve(style.border_radii.top_left);
        let tr = resolve(style.border_radii.top_right);
        let br = resolve(style.border_radii.bottom_right);
        let bl = resolve(style.border_radii.bottom_left);
        // Keep exact circular corners on this fast analytical path; elliptical corners fall back.
        if (tl.0 - tl.1).abs() > 1e-3
            || (tr.0 - tr.1).abs() > 1e-3
            || (br.0 - br.1).abs() > 1e-3
            || (bl.0 - bl.1).abs() > 1e-3
        {
            return Ok(false);
        }
        let mut radii = [tl.0, tr.0, br.0, bl.0];
        let mut factor = 1.0_f64;
        for (sum, span) in [
            (radii[0] + radii[1], w),
            (radii[3] + radii[2], w),
            (radii[0] + radii[3], h),
            (radii[1] + radii[2], h),
        ] {
            if sum > span && sum > 0.0 {
                factor = factor.min(span / sum);
            }
        }
        for r in &mut radii {
            *r *= factor;
        }
        let bg = style
            .background
            .convert(self.output_profile)
            .color
            .to_pixel();
        let bw = (f64::from(style.border_width) * scale)
            .min(w * 0.5)
            .min(h * 0.5);
        let border = if bw > 0.0 && style.border.alpha() > 0.0 {
            style
                .border
                .convert(self.output_profile)
                .color
                .to_pixel()
        } else {
            crate::surface::RgbaPixel::TRANSPARENT
        };
        let has_border = bw > 0.0 && border.alpha != 0;
        let has_bg = bg.alpha != 0;
        if !has_bg && !has_border {
            return Ok(true);
        }
        if let Some(gpu_list) = &self.gpu_list {
            drop(target);
            if !has_border && radii.iter().all(|&r| r <= 0.0) {
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::FillRect {
                    rect: visible,
                    color: bg,
                });
            } else {
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::RoundedBox {
                    rect,
                    clip: visible,
                    radii: radii.map(|v| v as f32),
                    fill: bg,
                    border_width: bw as f32,
                    border_color: border,
                });
            }
        } else {
            rasterize_rounded_box_cpu(&mut target, rect, visible, radii, bg, bw, border);
        }
        Ok(true)
    }

    pub fn fill(
        &self,
        rect: PixelRect,
        mut color: crate::surface::RgbaPixel,
    ) -> Result<usize, WidgetError> {
        let opacity = self.checked_opacity()?;
        // A translated native child has a sample clip even when every
        // boundary falls on a pixel edge. On GPU (or for opaque CPU fills),
        // all samples inside an integer-aligned rectangle are identical.
        let aligned = !self.has_fractional_clip()
            && (self.gpu_list.is_some() || (color.alpha == u8::MAX && opacity == 1.0));
        if self.basis.is_some() || (self.sample_clip.is_some() && !aligned) {
            let source =
                crate::color::ProfiledColor::from_pixel(color, crate::color::RgbProfile::Srgb);
            let alpha = source.alpha();
            let premultiplied = source
                .linear_in(self.output_profile)
                .map(|value| value * alpha);
            return self
                .paint_affine_pixels(rect, |_, _| {
                    Ok(crate::image::ImageLinearSample {
                        premultiplied,
                        alpha,
                    })
                })
                .map(|(visited, _)| visited)
                .map_err(|_| WidgetError::HierarchyUnavailable);
        }
        color = crate::color::ProfiledColor::from_pixel(color, crate::color::RgbProfile::Srgb)
            .convert(self.output_profile)
            .color
            .to_pixel();
        // Rectangles outside the representable device space paint nothing.
        let Some(rect) = rect.intersection(self.clip) else {
            return Ok(0);
        };
        let (Ok(rect), Ok(clip)) = (
            self.device_rectangle(rect),
            self.device_clip_rectangle(self.clip),
        ) else {
            return Ok(0);
        };
        let Some(rect) = rect.intersection(clip) else {
            return Ok(0);
        };
        color.alpha = (f64::from(color.alpha) * opacity).round() as u8;
        if let Some(gpu_list) = &self.gpu_list {
            if color.alpha != 0 {
                gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::FillRect {
                    rect,
                    color,
                });
            }
            return Ok(rect.width() as usize * rect.height() as usize);
        }
        Ok(self.target.borrow_mut().composite_rect(rect, color))
    }
}

#[derive(Clone)]
pub struct WidgetDraw {
    pub widget: WidgetState,
    pub context: WidgetDrawContext,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct WidgetTickId {
    owner: OwnerId,
    sequence: u64,
}

#[derive(Clone)]
pub struct WidgetTick {
    pub widget: WidgetState,
    pub clock: GdkFrameClock,
}

type WidgetTickCallback = Rc<dyn Fn(&WidgetTick) -> bool>;

pub(super) struct WidgetFrameBinding {
    paint: Option<WidgetNativeTask>,
    paint_deferred: bool,
    pub(super) clock: GdkFrameClock,
    handlers: Vec<HandlerId>,
    updating: bool,
    pub(super) target: Option<WidgetDrawContext>,
    pub(super) participants: BTreeMap<OwnerId, WeakWidgetState>,
}

impl Drop for WidgetFrameBinding {
    fn drop(&mut self) {
        if let Some(task) = self.paint.take() {
            task.cancel();
        }
        for handler in self.handlers.drain(..) {
            self.clock.disconnect(handler);
        }
        if self.updating {
            let _ = self.clock.end_updating();
        }
    }
}

// GTK3.24.52 request-cache policy: independent base sizes and five inclusive constraint ranges per
// axis; equal results extend a range, new ones replace slots circularly; resize clears all.
const WIDGET_CACHED_REQUEST_RANGES: usize = 5;

#[derive(Clone, Copy, Eq, PartialEq)]
struct WidgetCachedRequest {
    size: WidgetAxisSize,
    baselines: WidgetBaselines,
}

#[derive(Clone, Copy)]
struct WidgetCachedRequestRange {
    lower: i32,
    upper: i32,
    value: WidgetCachedRequest,
}

#[derive(Default)]
struct WidgetAxisRequestCache {
    base: Option<WidgetCachedRequest>,
    ranges: [Option<WidgetCachedRequestRange>; WIDGET_CACHED_REQUEST_RANGES],
    count: usize,
    last: usize,
}

impl WidgetAxisRequestCache {
    fn lookup(&self, for_size: i32) -> Option<WidgetCachedRequest> {
        if for_size < 0 {
            return self.base;
        }
        self.ranges
            .iter()
            .flatten()
            .find(|range| range.lower <= for_size && range.upper >= for_size)
            .map(|range| range.value)
    }

    fn commit(&mut self, for_size: i32, value: WidgetCachedRequest) {
        if for_size < 0 {
            self.base = Some(value);
            return;
        }
        for range in self.ranges.iter_mut().flatten() {
            if range.value == value {
                range.lower = range.lower.min(for_size);
                range.upper = range.upper.max(for_size);
                return;
            }
        }
        if self.count < WIDGET_CACHED_REQUEST_RANGES {
            self.last = self.count;
            self.count += 1;
        } else {
            self.last = (self.last + 1) % WIDGET_CACHED_REQUEST_RANGES;
        }
        self.ranges[self.last] = Some(WidgetCachedRequestRange {
            lower: for_size,
            upper: for_size,
            value,
        });
    }
}

#[derive(Default)]
struct WidgetSizeRequestCache {
    mode: Option<WidgetRequestMode>,
    axes: [WidgetAxisRequestCache; 2],
}

fn axis_index(axis: WidgetLayoutAxis) -> usize {
    match axis {
        WidgetLayoutAxis::Horizontal => 0,
        WidgetLayoutAxis::Vertical => 1,
    }
}

// One isolated drawing group, owned by the widget that requested retention.
struct RetainedLayer {
    area: PixelRect,
    transform: VectorTransform,
    profile: crate::color::RgbProfile,
    window: Option<crate::X11Window>,
    pixels: crate::surface::CpuSurface,
    handled: bool,
}

pub(super) struct WidgetFrameState {
    pub(super) retain_revision: Cell<Option<u64>>,
    retained: RefCell<Option<Box<RetainedLayer>>>,
    pub(super) renderer: WidgetRendererOwner,
    pub(super) owner: OwnerId,
    next_tick: Cell<u64>,
    pub(super) realized_clock: RefCell<Option<GdkFrameClock>>,
    pub(super) ticks: RefCell<BTreeMap<WidgetTickId, WidgetTickCallback>>,
    pub(super) request: RefCell<WidgetFrameRequest>,
    measurement_revision: Cell<u64>,
    committed_layout: Cell<Option<u64>>,
    native_pixels: Cell<Option<crate::surface::CpuSurface>>,
    request_cache: RefCell<WidgetSizeRequestCache>,
    need_compute_expand: Cell<bool>,
    computed_expand: Cell<(bool, bool)>,
    pub(super) error: Cell<Option<WidgetError>>,
    class_error: RefCell<Option<WidgetClassError>>,
    pub(super) binding: RefCell<Option<WidgetFrameBinding>>,
    pub(super) draw: Signal<WidgetDraw, bool>,
    pub(super) layout: Signal<WidgetLayoutRequest>,
    pub(super) flags: Cell<WidgetStateFlags>,
    pub(super) flags_changed: Signal<WidgetStateFlagsChange>,
    pub(super) flags_changed_after: Signal<WidgetStateFlagsChange>,
    pub(super) state_changed: Signal<PropertyChange<WidgetLegacyState>>,
    pub(super) state_changed_after: Signal<PropertyChange<WidgetLegacyState>>,
    pub(super) app_paintable: Cell<bool>,
    pub(super) double_buffered: Cell<bool>,
    pub(super) redraw_on_allocate: Cell<bool>,
    pub(super) opacity: Cell<u8>,
    pub(super) effective_alpha: Cell<u8>,
    pub(super) opacity_native: WidgetOpacityState,
}

impl Default for WidgetFrameState {
    fn default() -> Self {
        Self {
            renderer: Rc::default(),
            owner: OwnerId::new(),
            next_tick: Cell::new(0),
            realized_clock: RefCell::new(None),
            ticks: RefCell::new(BTreeMap::new()),
            request: RefCell::new(WidgetFrameRequest::default()),
            measurement_revision: Cell::new(0),
            committed_layout: Cell::new(None),
            native_pixels: Cell::new(None),
            retain_revision: Cell::new(None),
            retained: RefCell::new(None),
            request_cache: RefCell::new(WidgetSizeRequestCache::default()),
            need_compute_expand: Cell::new(false),
            computed_expand: Cell::new((false, false)),
            error: Cell::new(None),
            class_error: RefCell::new(None),
            binding: RefCell::new(None),
            draw: Signal::new(),
            layout: Signal::new(),
            flags: Cell::new(WidgetStateFlags::DIR_LTR),
            flags_changed: Signal::new(),
            flags_changed_after: Signal::new(),
            state_changed: Signal::new(),
            state_changed_after: Signal::new(),
            app_paintable: Cell::new(false),
            double_buffered: Cell::new(true),
            redraw_on_allocate: Cell::new(true),
            opacity: Cell::new(u8::MAX),
            effective_alpha: Cell::new(u8::MAX),
            opacity_native: WidgetOpacityState::default(),
        }
    }
}

impl WidgetState {
    pub fn disconnect_frame_handler(&self, id: HandlerId) -> bool {
        self.inner.frame.draw.disconnect(id)
            || self.inner.frame.layout.disconnect(id)
            || self.inner.frame.flags_changed.disconnect(id)
            || self.inner.frame.flags_changed_after.disconnect(id)
            || self.inner.frame.state_changed.disconnect(id)
            || self.inner.frame.state_changed_after.disconnect(id)
    }

    pub(crate) fn request_widget_phase(&self, phase: GdkFramePhase) -> Result<(), WidgetError> {
        let Some(owner) = self.frame_owner()? else {
            return Ok(());
        };
        let clock = owner
            .attached_frame_clock()
            .ok_or(WidgetError::HierarchyUnavailable)?;
        clock
            .request_phase(crate::frame_pacing::GdkFramePhases::phase(phase))
            .map_err(|_| WidgetError::HierarchyUnavailable)
    }

    /// Keep the last rendered group across hide/show. Use for stable pages whose
    /// contents request redraw when changed, including while the page is hidden.
    pub fn set_retain_drawing(&self, enabled: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let frame = &self.inner.frame;
        if frame.retain_revision.get().is_some() != enabled {
            frame.retain_revision.set(enabled.then_some(0));
            frame.retained.borrow_mut().take();
        }
        Ok(())
    }

    fn invalidate_retained_drawing(&self) {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            let frame = &widget.inner.frame;
            if let Some(revision) = frame.retain_revision.get() {
                // A draw handler may request another redraw before its group is done.
                frame.retain_revision.set(Some(revision.wrapping_add(1)));
                frame.retained.borrow_mut().take();
            }
            current = widget.container_parent();
        }
    }

    pub fn queue_draw(&self) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.invalidate_retained_drawing();
        {
            let mut request = self.inner.frame.request.borrow_mut();
            request.whole_damage = true;
            request.damage.clear();
        }
        self.request_widget_phase(GdkFramePhase::Paint)
    }

    pub fn queue_draw_area(
        &self,
        x: i32,
        y: i32,
        width: i32,
        height: i32,
    ) -> Result<(), WidgetError> {
        if width <= 0 || height <= 0 {
            return self.ensure_live();
        }
        self.queue_draw_region(&[GdkRectangle {
            x,
            y,
            width,
            height,
        }])
    }

    pub fn queue_draw_region(&self, rectangles: &[GdkRectangle]) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.invalidate_retained_drawing();
        let bounds = GdkRectangle {
            x: 0,
            y: 0,
            width: self.allocated_width(),
            height: self.allocated_height(),
        };
        {
            let mut request = self.inner.frame.request.borrow_mut();
            for rectangle in rectangles {
                if request.whole_damage {
                    break;
                }
                match rectangle.intersect(&bounds) {
                    Ok(Some(rectangle)) => request.damage.push(rectangle),
                    Ok(None) => {}
                    Err(_) => {
                        request.whole_damage = true;
                        request.damage.clear();
                    }
                }
            }
        }
        self.request_widget_phase(GdkFramePhase::Paint)
    }

    pub fn queue_resize(&self) -> Result<(), WidgetError> {
        if self.get_realized() {
            self.queue_draw()?;
        } else {
            self.invalidate_retained_drawing();
        }
        self.queue_layout_request(true)
    }

    pub fn queue_resize_no_redraw(&self) -> Result<(), WidgetError> {
        self.invalidate_retained_drawing();
        self.queue_layout_request(true)
    }

    pub fn queue_allocate(&self) -> Result<(), WidgetError> {
        if self.get_realized() {
            self.queue_draw()?;
        }
        self.queue_layout_request(false)
    }

    pub fn queue_compute_expand(&self) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.inner.frame.need_compute_expand.get() {
            return Ok(());
        }
        let mut widgets = Vec::new();
        let mut cursor = Some(self.clone());
        while let Some(widget) = cursor {
            cursor = widget.checked_container_parent()?;
            widgets.push(widget);
        }
        // Mark the complete ancestry before scheduling work. Dirty ancestors do
        // not terminate the walk: a higher cache can already have been consumed.
        for widget in &widgets {
            widget.inner.frame.need_compute_expand.set(true);
            widget.inner.frame.request.borrow_mut().compute_expand = true;
        }
        self.queue_resize()?;
        for widget in &widgets {
            widget.request_widget_phase(GdkFramePhase::Layout)?;
        }
        Ok(())
    }

    pub(crate) fn expansion_affects_parent(&self) -> bool {
        let computed = self.inner.frame.computed_expand.get();
        self.inner.frame.need_compute_expand.get() || computed.0 || computed.1
    }

    // Resize invalidates measurements of the widget, its size-group peers and visible ancestors;
    // a container handler may absorb the request instead of forwarding it to its parent.
    pub(super) fn queue_layout_request(&self, resize: bool) -> Result<(), WidgetError> {
        let mut pending = vec![self.clone()];
        let mut visited = Vec::<WidgetState>::new();
        while let Some(widget) = pending.pop() {
            if visited.iter().any(|known| known.shares_state_with(&widget)) {
                continue;
            }
            if resize && widget.inner.frame.request.borrow().resize {
                continue;
            }
            let newly_requested = resize || !widget.inner.frame.request.borrow().allocate_child;
            let own_allocate = resize || widget.shares_state_with(self);
            if resize {
                let revision = &widget.inner.frame.measurement_revision;
                revision.set(revision.get().wrapping_add(1));
            }
            if own_allocate {
                widget.inner.allocation_needed.set(true);
            }
            {
                let mut request = widget.inner.frame.request.borrow_mut();
                request.resize |= resize;
                request.allocate |= own_allocate;
                request.allocate_child = true;
            }
            visited.push(widget.clone());
            let resize_queue = match widget.tagged_container() {
                Some(container) => {
                    container
                        .queue_resize_handler(newly_requested)
                        .map_err(|error| {
                            widget.retain_frame_class_error(WidgetClassError::ContainerResize(
                                Box::new(error),
                            ))
                        })?
                }
                None => crate::container::ContainerResizeQueue::Parent,
            };
            if resize_queue == crate::container::ContainerResizeQueue::Parent && widget.is_visible()
            {
                if let Some(parent) = widget.checked_container_parent()? {
                    pending.push(parent);
                }
            }
            if !widget.is_destroyed()
                && resize_queue != crate::container::ContainerResizeQueue::Handled
            {
                widget.request_widget_phase(GdkFramePhase::Layout)?;
            }
        }
        Ok(())
    }

    // Concrete content invalidations can request a new measurement without
    // changing base geometry; the counter advances on every resize request.
    pub(crate) fn measurement_revision(&self) -> Option<u64> {
        Some(self.inner.frame.measurement_revision.get())
    }

    pub fn pending_frame_request(&self) -> WidgetFrameRequest {
        self.inner.frame.request.borrow().clone()
    }

    pub fn draw(&self, context: &WidgetDrawContext) -> Result<bool, WidgetError> {
        match self.draw_checked(context) {
            Ok(handled) => Ok(handled),
            Err(WidgetClassError::Widget(error)) => Err(error),
            Err(error) => {
                self.inner.native.borrow_mut().draw_error =
                    Some(WidgetNativeError::Class(Box::new(error)));
                Err(WidgetError::HierarchyUnavailable)
            }
        }
    }

    fn emit_draw(&self, context: WidgetDrawContext) -> Result<bool, WidgetClassError> {
        let event = WidgetDraw {
            widget: self.clone(),
            context,
        };
        let _children = self.style_traversal();
        let mut handled = self.inner.frame.draw.emit_handled(&event).is_some();
        if !handled && !self.is_destroyed() {
            handled = self.inner.class.draw_checked(&event)?;
        }
        self.ensure_live()?;
        Ok(handled)
    }

    // The native scratch surface isolates the frame already. Preserve private
    // layers for effects, custom drawing and externally owned targets.
    pub fn draw_checked(&self, context: &WidgetDrawContext) -> Result<bool, WidgetClassError> {
        self.ensure_live()?;
        context.check_current()?;
        if !self.is_effectively_visible() {
            return Ok(false);
        }
        let drawing = |error| WidgetClassError::Drawing(Box::new(error));
        let dimensions = context.target.borrow().dimensions();
        let device_clip = context
            .device_clip_rectangle(context.clip)
            .map_err(drawing)?;
        let clipped = device_clip.intersection(dimensions.bounds());
        let native = context.native_frame.is_some()
            || context.direct_window.is_some()
            || context.direct_surface;
        if native {
            let Some(area) = clipped else {
                return Ok(false);
            };
            if context.native_damage.as_ref().is_some_and(|region| {
                !region
                    .rectangles()
                    .iter()
                    .any(|rect| rect.intersection(area).is_some())
            }) {
                return Ok(false);
            }
        }
        // Measuring and style validation already committed the native frame's alpha.
        // A draw handler can still change a later child's style during this frame.
        if context.native_frame.is_none() || !self.style_is_validated() {
            self.refresh_css_opacity()
                .map_err(|error| WidgetClassError::Style(Box::new(error)))?;
            if !self.is_effectively_visible() {
                return Ok(false);
            }
        }
        let frame = &self.inner.frame;
        let revision = frame.retain_revision.get().filter(|_| clipped.is_some());
        if native
            && revision.is_none()
            && context.opacity == 1.0
            && self.inner.class.can_draw_directly()
            && self.drawing_effective_opacity(context.native_frame.is_some())? == 1.0
        {
            return self.emit_draw(WidgetDrawContext {
                device_clip: clipped,
                ..context.clone()
            });
        }
        // The group covers only the visible device area: its context shifts device pixels there.
        let area = clipped.unwrap_or(dimensions.bounds());
        let blit = |pixels: &crate::surface::CpuSurface,
                    bounds: PixelRect|
         -> Result<(), WidgetClassError> {
            if let Some(clip) = clipped {
                let opacity = self.drawing_effective_opacity(context.native_frame.is_some())?
                    * context.opacity.clamp(0.0, 1.0);
                let source = clip.translated(-bounds.x(), -bounds.y()).map_err(drawing)?;
                if let Some(gpu_list) = &context.gpu_list {
                    let mut out = Vec::with_capacity(clip.width() as usize * clip.height() as usize);
                    for row in 0..source.height() {
                        let y = source.y() as u32 + row;
                        for col in 0..source.width() {
                            let x = source.x() as u32 + col;
                            let mut px = pixels
                                .pixel(x, y)
                                .unwrap_or(crate::surface::RgbaPixel::TRANSPARENT);
                            if opacity < 1.0 {
                                px.alpha = (f64::from(px.alpha) * opacity).round() as u8;
                            }
                            out.push(px);
                        }
                    }
                    gpu_list.borrow_mut().push(crate::gpu::GpuDrawOp::ImageQuad {
                        rect: clip,
                        clip,
                        src_w: clip.width(),
                        src_h: clip.height(),
                        pixels: out,
                    });
                } else {
                    context
                        .target
                        .borrow_mut()
                        .blit_with_opacity(pixels, source, clip.x(), clip.y(), opacity)
                        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
                }
            }
            Ok(())
        };
        let key = if revision.is_some() {
            let transform = context.device_transform().map_err(|_| drawing(OVERFLOW))?;
            let window = context
                .target_window()?
                .map(|target| target.native_window());
            if let Some(layer) = frame.retained.borrow().as_ref()
                && layer.transform == transform
                && layer.profile == context.output_profile
                && layer.window == window
                && layer.area.intersection(area) == Some(area)
            {
                blit(&layer.pixels, layer.area)?;
                return Ok(layer.handled);
            }
            Some((transform, window))
        } else {
            None
        };
        let group_dimensions =
            crate::geometry::PixelDimensions::new(area.width(), area.height()).map_err(drawing)?;
        let group = crate::surface::CpuSurface::new(
            group_dimensions,
            crate::surface::RgbaPixel::TRANSPARENT,
        )
        .map_err(|error| WidgetClassError::Drawing(Box::new(error)))?;
        let group = Rc::new(RefCell::new(group));
        let shift = |offset: i64, origin: i64| offset.checked_add(origin).ok_or(OVERFLOW);
        let handled = self.emit_draw(WidgetDrawContext {
            target: group.clone(),
            opacity: 1.0,
            device_offset: [
                shift(context.device_offset[0], area.x()).map_err(drawing)?,
                shift(context.device_offset[1], area.y()).map_err(drawing)?,
            ],
            device_clip: context
                .device_clip
                .map(|clip| clip.translated(-area.x(), -area.y()))
                .transpose()
                .map_err(drawing)?,
            native_damage: None,
            gpu_list: None,
            ..context.clone()
        })?;
        blit(&group.borrow(), area)?;
        if let Some((transform, window)) = key
            && frame.retain_revision.get() == revision
            && let Ok(pixels) = Rc::try_unwrap(group)
        {
            frame.retained.replace(Some(Box::new(RetainedLayer {
                area,
                transform,
                profile: context.output_profile,
                window,
                pixels: pixels.into_inner(),
                handled,
            })));
        }
        Ok(handled)
    }

    pub fn take_native_draw_error(&self) -> Option<WidgetNativeError> {
        self.inner.native.borrow_mut().draw_error.take()
    }

    // Rendering uses private scratch pixels, then copies only the frame's clip; callbacks never
    // get the native surface. Returns whether a handler or the class handled the draw.
    pub(super) async fn draw_native_frame(
        &self,
        frame: &crate::gdk_window::GdkDrawingContext,
    ) -> Result<bool, WidgetNativeError> {
        if !self.get_double_buffered() {
            return Err(WidgetNativeError::UnbufferedPaintUnsupported);
        }
        self.draw_native_target(NativeDrawTarget::Frame { frame, limit: None })
            .await
    }

    async fn draw_native_target(
        &self,
        output: NativeDrawTarget<'_>,
    ) -> Result<bool, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Err(WidgetNativeError::NotRealized);
        }
        if self.is_toplevel() {
            self.synchronize_native_opacity().await?;
        }
        let widget_window = self.get_window().ok_or(WidgetNativeError::MissingWindow)?;
        let target = output.window()?;
        let offset = match target.drawing_offset_to(&widget_window).await? {
            Some(offset) => offset,
            // A registered bin reparented into a float draws untranslated.
            None if self.owns_registered_window(&target) => [0, 0],
            None => return Err(WidgetNativeError::WrongWindow),
        };
        let drawing = |error| WidgetNativeError::Drawing(Box::new(error));
        let scale = target.get_scale_factor();
        let allocation = self.allocation();
        let origin = if self.get_has_window() {
            [i64::from(allocation.x), i64::from(allocation.y)]
        } else {
            [0; 2]
        };
        let dimensions = output.dimensions().map_err(drawing)?;
        let clip = output.clip().intersection(dimensions.bounds());
        let Some(first) = clip.rectangles().first() else {
            return Ok(false);
        };
        let edges = (first.x(), first.y(), first.right(), first.bottom());
        let (x, y, right, bottom) = clip.rectangles().iter().fold(edges, |edges, rectangle| {
            (
                edges.0.min(rectangle.x()),
                edges.1.min(rectangle.y()),
                edges.2.max(rectangle.right()),
                edges.3.max(rectangle.bottom()),
            )
        });
        let bounds = u32::try_from(right - x)
            .ok()
            .zip(u32::try_from(bottom - y).ok())
            .and_then(|(width, height)| PixelRect::new(x, y, width, height).ok())
            .ok_or(GdkWindowError::CoordinateRange)?;
        let logical_clip = bounds
            .translated(offset[0], offset[1])
            .ok()
            .and_then(|bounds| scale.inverse().damage_rect(bounds).ok())
            .and_then(|bounds| bounds.translated(origin[0], origin[1]).ok())
            .ok_or(GdkWindowError::CoordinateRange)?;
        let gpu_2d = if let Some(frame) = output.frame() {
            let has_alpha = output.has_alpha().unwrap_or(true);
            target
                .begin_gpu_2d_frame(dimensions.width(), dimensions.height(), has_alpha)
                .map(|needs_full| (frame, needs_full))
        } else {
            None
        };
        let (bounds, logical_clip, native_damage) = if let Some((_, true)) = &gpu_2d {
            let full = dimensions.bounds();
            let full_logical = full
                .translated(offset[0], offset[1])
                .ok()
                .and_then(|b| scale.inverse().damage_rect(b).ok())
                .and_then(|b| b.translated(origin[0], origin[1]).ok())
                .ok_or(GdkWindowError::CoordinateRange)?;
            (full, full_logical, None)
        } else {
            (
                bounds,
                logical_clip,
                (gpu_2d.is_none() && clip.rectangles().len() > 1).then(|| Rc::new(clip.clone())),
            )
        };
        if target.get_background_pattern().is_none() {
            self.sync_window_background_from_css(&target);
        }
        let clear_bg = if target.get_background_pattern().is_some()
            || !output.has_alpha().unwrap_or(true)
        {
            Some(target.opaque_clear_pixel())
        } else {
            None
        };
        let gpu_list = gpu_2d.as_ref().map(|_| {
            let mut list = crate::gpu::GpuDrawList::new(
                dimensions.width(),
                dimensions.height(),
                bounds,
            );
            if let Some(color) = clear_bg {
                list.push(crate::gpu::GpuDrawOp::FillRect {
                    rect: bounds,
                    color,
                });
            }
            Rc::new(RefCell::new(list))
        });
        // Take ownership before callbacks. A nested paint or retained draw
        // context must never borrow or overwrite another frame's pixels.
        let cache = &self.inner.frame.native_pixels;
        let cpu_clear = clear_bg.unwrap_or(crate::surface::RgbaPixel::TRANSPARENT);
        let pixels = match cache
            .take()
            .filter(|pixels| pixels.dimensions() == dimensions)
        {
            Some(mut pixels) => {
                if gpu_list.is_none() {
                    pixels.fill_rect(bounds, cpu_clear);
                }
                pixels
            }
            None => {
                crate::surface::CpuSurface::new(dimensions, cpu_clear)
                    .map_err(GdkWindowError::Surface)?
            }
        };
        let mut target_pixels = Rc::new(RefCell::new(pixels));
        let context = WidgetDrawContext {
            origin,
            device_offset: offset,
            device_clip: Some(bounds),
            native_damage,
            scale,
            renderer: self
                .frame_owner()?
                .as_ref()
                .unwrap_or(self)
                .inner
                .frame
                .renderer
                .clone(),
            native_frame: output.frame().map(|frame| frame.downgrade()),
            direct_window: output.frame().is_none().then(|| target.downgrade()),
            gpu_list: gpu_list.clone(),
            ..WidgetDrawContext::new(target_pixels.clone(), logical_clip)
        };
        let handled = self
            .draw_checked(&context)
            .map_err(|error| WidgetNativeError::Class(Box::new(error)))?;
        drop(context);
        if let (Some((frame, _)), Some(list)) = (gpu_2d, gpu_list) {
            let list = match Rc::try_unwrap(list) {
                Ok(cell) => cell.into_inner(),
                Err(rc) => rc.borrow().clone(),
            };
            frame.set_gpu_draw_list(list);
            if let Ok(pixels) = Rc::try_unwrap(target_pixels) {
                cache.replace(Some(pixels.into_inner()));
            }
            return Ok(handled);
        }
        let replace_alpha_group = self.get_has_window()
            && target.shares_object_with(&widget_window)
            && output.has_alpha().map_err(drawing)?;
        output
            .with_surface(&clip, |target| {
                let target_bounds = target.dimensions().bounds();
                // A complete replacement can exchange buffers. Leave pixels
                // held by a draw callback intact, even after the frame ends.
                if clip.rectangles() == [target_bounds] && target.dimensions() == dimensions {
                    if let Some(pixels) = Rc::get_mut(&mut target_pixels) {
                        let pixels = pixels.get_mut();
                        if replace_alpha_group
                            || crate::surface::RgbaPixel::all_opaque(pixels.pixels())
                        {
                            std::mem::swap(target, pixels);
                            return Ok(());
                        }
                    }
                }
                let pixels = target_pixels.borrow();
                for rectangle in clip.rectangles() {
                    let Some(rectangle) = rectangle
                        .intersection(target_bounds)
                        .and_then(|rectangle| rectangle.intersection(pixels.dimensions().bounds()))
                    else {
                        continue;
                    };
                    if replace_alpha_group {
                        target.copy_rect_from(
                            &pixels,
                            (rectangle.x() as u32, rectangle.y() as u32),
                            rectangle,
                        );
                    } else {
                        target.blit(&pixels, rectangle, rectangle.x(), rectangle.y())?;
                    }
                }
                Ok(())
            })
            .map_err(drawing)?;
        if let Ok(pixels) = Rc::try_unwrap(target_pixels) {
            cache.set(Some(pixels.into_inner()));
        }
        Ok(handled)
    }

    /// gtk_widget_send_expose: draws the widget for the event region into the window's current
    /// paint, or else straight onto the window as gdk_cairo_create does; GTK returns FALSE.
    pub async fn send_expose(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, WidgetNativeError> {
        self.ensure_live()?;
        if !self.get_realized() {
            return Err(WidgetNativeError::NotRealized);
        }
        if event.get_event_type() != crate::gdk_event::GdkEventType::Expose {
            return Err(WidgetNativeError::InvalidExpose);
        }
        let identity = event.get_window().ok_or(WidgetNativeError::InvalidExpose)?;
        let id = u32::try_from(identity.native_id()).map_err(|_| WidgetNativeError::WrongWindow)?;
        let window = match event.get_native_window_owner() {
            Some(window) => window,
            None => self
                .get_window()
                .ok_or(WidgetNativeError::MissingWindow)?
                .native_display()
                .lookup_native_window(id)
                .ok_or(WidgetNativeError::WrongWindow)?,
        };
        if window.native_window().id() != id || window.get_display() != *identity.display() {
            return Err(WidgetNativeError::WrongWindow);
        }
        let crate::gdk_event::GdkEventPayload::Expose { region, .. } = event.payload() else {
            return Err(WidgetNativeError::InvalidExpose);
        };
        let scale = window.get_scale_factor();
        let mut rectangles = Vec::with_capacity(region.len());
        for rectangle in region {
            if rectangle.width < 0 || rectangle.height < 0 {
                return Err(WidgetNativeError::InvalidExpose);
            }
            let physical = pixel_rect(rectangle)
                .ok()
                .and_then(|logical| scale.damage_rect(logical).ok())
                .ok_or(GdkWindowError::CoordinateRange)?;
            rectangles.push(physical);
        }
        let region = GdkWindowRegion::new(rectangles);
        if let Some(frame) = window.current_paint() {
            let output = NativeDrawTarget::Frame {
                frame: &frame,
                limit: Some(&region),
            };
            self.draw_native_target(output).await?;
            return Ok(false);
        }
        let drawing = window.begin_direct_drawing().await?;
        let alpha = window.get_visual().await?.is_rgba_8888();
        let clip = region.intersection(drawing.dimensions().bounds());
        let output = NativeDrawTarget::Direct {
            drawing: &drawing,
            clip,
            alpha,
        };
        self.draw_native_target(output).await?;
        Ok(false)
    }

    pub fn connect_draw(
        &self,
        callback: impl Fn(&WidgetDraw) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.draw.connect(callback))
    }

    pub fn connect_layout_request(
        &self,
        callback: impl Fn(&WidgetLayoutRequest) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.layout.connect(callback))
    }

    fn take_frame_binding(&self) -> Vec<WeakWidgetState> {
        self.inner
            .frame
            .binding
            .take()
            .map(|binding| binding.participants.values().cloned().collect())
            .unwrap_or_default()
    }

    // Explicit callers may attach a clock and optional draw target; native realization also binds
    // the toplevel clock, keeping an explicit target. Rebinding preserves pending work.
    pub fn attach_frame_clock(
        &self,
        clock: &GdkFrameClock,
        target: Option<WidgetDrawContext>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.take_frame_binding();
        let handlers = [
            GdkFramePhase::Update,
            GdkFramePhase::Layout,
            GdkFramePhase::Paint,
        ]
        .into_iter()
        .map(|phase| {
            let weak = self.downgrade();
            clock.connect_phase(phase, move |clock| {
                if let Some(widget) = weak.upgrade() {
                    if let Err(error) = widget.dispatch_widget_phase(clock, phase) {
                        widget.inner.frame.error.set(Some(error));
                    }
                }
            })
        })
        .collect();
        self.inner.frame.binding.replace(Some(WidgetFrameBinding {
            paint: None,
            paint_deferred: false,
            clock: clock.clone(),
            handlers,
            updating: false,
            target,
            participants: BTreeMap::new(),
        }));
        let tree = self.capture_frame_tree()?;
        self.synchronize_bound_tick_clock()?;
        let needs_layout = tree.iter().any(|widget| {
            let request = widget.inner.frame.request.borrow();
            request.resize
                || request.allocate
                || request.allocate_child
                || request.compute_expand
                || widget.inner.styling.pending_update.get().is_some()
        });
        if needs_layout {
            self.request_widget_phase(GdkFramePhase::Layout)?;
        }
        let needs_paint = tree.iter().any(|widget| {
            let request = widget.inner.frame.request.borrow();
            request.whole_damage || !request.damage.is_empty()
        });
        if needs_paint {
            self.queue_draw()?;
        }
        for source in previous {
            if let Some(widget) = source.upgrade().filter(|widget| !widget.is_destroyed()) {
                widget.synchronize_tick_clock()?;
            }
        }
        Ok(())
    }

    pub fn detach_frame_clock(&self) {
        for source in self.take_frame_binding() {
            if let Some(widget) = source.upgrade().filter(|widget| !widget.is_destroyed()) {
                if let Err(error) = widget.synchronize_tick_clock() {
                    widget.inner.frame.error.set(Some(error));
                }
            }
        }
    }

    // Registration belongs to the retained Widget. A destroyed widget can own
    // removable callbacks without reacquiring a frame clock or presentation.
    pub fn add_tick_callback(
        &self,
        callback: impl Fn(&WidgetTick) -> bool + 'static,
    ) -> Result<WidgetTickId, WidgetError> {
        let frame = &self.inner.frame;
        let sequence = frame.next_tick.get() + 1;
        frame.next_tick.set(sequence);
        let id = WidgetTickId {
            owner: frame.owner,
            sequence,
        };
        frame.ticks.borrow_mut().insert(id, Rc::new(callback));
        if let Err(error) = self.synchronize_tick_clock() {
            let _retired = frame.ticks.borrow_mut().remove(&id);
            let _ = self.synchronize_tick_clock();
            return Err(error);
        }
        Ok(id)
    }

    pub fn remove_tick_callback(&self, id: WidgetTickId) -> bool {
        let retired = self.inner.frame.ticks.borrow_mut().remove(&id);
        let _ = self.synchronize_tick_clock();
        retired.is_some()
    }

    pub(super) fn synchronize_tick_clock(&self) -> Result<(), WidgetError> {
        if self.is_destroyed() {
            return Ok(());
        }
        let Some(owner) = self.frame_owner()? else {
            return Ok(());
        };
        if self.inner.frame.ticks.borrow().is_empty() {
            let mut binding = owner.inner.frame.binding.borrow_mut();
            let binding = binding.as_mut().ok_or(WidgetError::HierarchyUnavailable)?;
            if binding
                .participants
                .remove(&self.inner.frame.owner)
                .is_none()
            {
                return Ok(());
            }
        } else {
            owner.admit_frame_participant(self)?;
        }
        owner.synchronize_bound_tick_clock()
    }

    fn dispatch_widget_phase(
        &self,
        clock: &GdkFrameClock,
        phase: GdkFramePhase,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if !self.is_effectively_visible()
            && (phase != GdkFramePhase::Update
                || self.inner.frame.realized_clock.borrow().is_none())
        {
            return self.synchronize_bound_tick_clock();
        }
        if phase == GdkFramePhase::Update
            && self
                .inner
                .frame
                .binding
                .borrow()
                .as_ref()
                .is_some_and(|binding| binding.participants.is_empty())
        {
            return Ok(());
        }
        let tree = self.capture_frame_tree()?;
        self.synchronize_bound_tick_clock()?;
        match phase {
            GdkFramePhase::Update => self.dispatch_frame_ticks(clock, &tree),
            GdkFramePhase::Layout => {
                let _styles = WidgetFrameStyleScope::enter(&tree);
                self.validate_frame_styles(&tree)?;
                let current = self.capture_frame_tree()?;
                self.dispatch_frame_layout(&current)
            }
            GdkFramePhase::Paint => self.dispatch_frame_paint(&tree),
            _ => Ok(()),
        }
    }

    // Popup clipping needs the native bin's fractional logical offset. The public GTK integer
    // getter below deliberately truncates each window position and retains that contract.
    pub(crate) fn translate_coordinates_exact(
        &self,
        destination: &WidgetState,
        x: f64,
        y: f64,
    ) -> Result<Option<(f64, f64)>, WidgetError> {
        self.ensure_ancestry_live()?;
        destination.ensure_ancestry_live()?;
        let root = self.get_toplevel()?;
        if !x.is_finite()
            || !y.is_finite()
            || !root.shares_state_with(&destination.get_toplevel()?)
            || !self.get_realized()
            || !destination.get_realized()
        {
            return Ok(None);
        }
        let Some(common) = root.get_window() else {
            return Ok(self
                .translate_coordinates(destination, 0, 0)?
                .map(|(dx, dy)| (x + f64::from(dx), y + f64::from(dy))));
        };
        let offset = |widget: &WidgetState| -> Option<(f64, f64)> {
            let allocation = widget.allocation();
            let mut window = widget.get_window()?;
            let (mut x, mut y) = (f64::from(allocation.x), f64::from(allocation.y));
            if widget.get_has_window() && matches!(widget.checked_container_parent(), Ok(Some(_))) {
                let (wx, wy) = window.logical_position()?;
                x -= wx;
                y -= wy;
            }
            while !window.shares_object_with(&common) {
                let (wx, wy) = window.logical_position()?;
                x += wx;
                y += wy;
                window = window.logical_parent_window()?;
            }
            Some((x, y))
        };
        let (Some((sx, sy)), Some((dx, dy))) = (offset(self), offset(destination)) else {
            return Ok(None);
        };
        let point = (x + sx - dx, y + sy - dy);
        Ok((point.0.is_finite() && point.1.is_finite()).then_some(point))
    }

    /// gtk_widget_translate_coordinates: None without common ancestor, realization or window path;
    /// walks cached GdkWindow positions (bin scroll/borders), raster trees use allocations.
    pub fn translate_coordinates(
        &self,
        destination: &WidgetState,
        x: i32,
        y: i32,
    ) -> Result<Option<(i32, i32)>, WidgetError> {
        self.ensure_ancestry_live()?;
        destination.ensure_ancestry_live()?;
        let chain = |widget: &WidgetState| -> Result<Vec<WidgetState>, WidgetError> {
            let mut result = Vec::new();
            let mut current = Some(widget.clone());
            while let Some(widget) = current {
                current = widget.checked_container_parent()?;
                result.push(widget);
            }
            Ok(result)
        };
        let source = chain(self)?;
        let target = chain(destination)?;
        let Some(ancestor) = source
            .iter()
            .find(|a| target.iter().any(|b| a.shares_state_with(b)))
        else {
            return Ok(None);
        };
        if !self.get_realized() || !destination.get_realized() {
            return Ok(None);
        }
        let offsets = match (
            self.get_window(),
            destination.get_window(),
            ancestor.get_window(),
        ) {
            (Some(_), Some(_), Some(common)) => (
                self.window_chain_offset(&common),
                destination.window_chain_offset(&common),
            ),
            _ => (
                raster_allocation_offset(&source),
                raster_allocation_offset(&target),
            ),
        };
        let (Some((sx, sy)), Some((dx, dy))) = offsets else {
            return Ok(None);
        };
        Ok(i32::try_from(i64::from(x) + sx - dx)
            .ok()
            .zip(i32::try_from(i64::from(y) + sy - dy).ok()))
    }

    // Allocation origin in the common window: window relative (a windowed child subtracts its
    // window position), then each window's truncated position up to the common window, as GTK.
    fn window_chain_offset(&self, common: &GdkWindow) -> Option<(i64, i64)> {
        let allocation = self.allocation();
        let mut window = self.get_window()?;
        let (mut x, mut y) = (i64::from(allocation.x), i64::from(allocation.y));
        if self.get_has_window() && matches!(self.checked_container_parent(), Ok(Some(_))) {
            let (wx, wy) = window.logical_position()?;
            x -= wx as i64;
            y -= wy as i64;
        }
        while !window.shares_object_with(common) {
            let (wx, wy) = window.logical_position()?;
            x += wx as i64;
            y += wy as i64;
            window = window.logical_parent_window()?;
        }
        Some((x, y))
    }

    pub(super) fn frame_owner(&self) -> Result<Option<Self>, WidgetError> {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if widget.inner.frame.binding.borrow().is_some() {
                return Ok(Some(widget));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }

    pub fn bound_frame_clock(&self) -> Result<Option<GdkFrameClock>, WidgetError> {
        Ok(self
            .frame_owner()?
            .and_then(|owner| owner.attached_frame_clock()))
    }

    pub fn attached_frame_clock(&self) -> Option<GdkFrameClock> {
        self.inner
            .frame
            .binding
            .borrow()
            .as_ref()
            .map(|binding| binding.clock.clone())
    }

    pub fn take_frame_error(&self) -> Option<WidgetError> {
        self.inner.frame.error.take()
    }

    pub fn take_frame_class_error(&self) -> Option<WidgetClassError> {
        self.inner.frame.class_error.borrow_mut().take()
    }

    fn retain_frame_class_error(&self, error: WidgetClassError) -> WidgetError {
        let result = match &error {
            WidgetClassError::Widget(error) => *error,
            _ => WidgetError::HierarchyUnavailable,
        };
        self.inner.frame.class_error.replace(Some(error));
        result
    }

    fn admit_frame_participant(&self, widget: &Self) -> Result<(), WidgetError> {
        let mut binding = self.inner.frame.binding.borrow_mut();
        let binding = binding.as_mut().ok_or(WidgetError::HierarchyUnavailable)?;
        binding
            .participants
            .entry(widget.inner.frame.owner)
            .or_insert_with(|| widget.downgrade());
        Ok(())
    }

    // Only widgets with tick callbacks need tracking across clock changes.
    // Layout and paint already walk the current tree in parent-first order.
    fn capture_frame_tree(&self) -> Result<Vec<WidgetState>, WidgetError> {
        let mut nodes = Vec::new();
        let mut pending = vec![self.clone()];
        while let Some(widget) = pending.pop() {
            if !widget.shares_state_with(self) && widget.inner.frame.binding.borrow().is_some() {
                continue;
            }
            if !widget.inner.frame.ticks.borrow().is_empty() {
                self.admit_frame_participant(&widget)?;
            }
            if let Some(body) = widget.capture_owned_body()? {
                let children = body
                    .all_children()
                    .map_err(|_| WidgetError::HierarchyUnavailable)?;
                pending.extend(children.iter().rev().map(|child| child.widget_state()));
            }
            nodes.push(widget);
        }
        Ok(nodes)
    }

    pub(super) fn synchronize_bound_tick_clock(&self) -> Result<(), WidgetError> {
        let (participants, clock) = self
            .inner
            .frame
            .binding
            .borrow()
            .as_ref()
            .map(|binding| (binding.participants.clone(), binding.clock.clone()))
            .ok_or(WidgetError::HierarchyUnavailable)?;
        let mut current = BTreeMap::new();
        let mut foreign = Vec::new();
        let mut needed = false;
        for (identity, source) in participants {
            let Some(widget) = source.upgrade().filter(|widget| !widget.is_destroyed()) else {
                continue;
            };
            let has_ticks = !widget.inner.frame.ticks.borrow().is_empty();
            if !has_ticks {
                continue;
            }
            if widget
                .frame_owner()?
                .is_some_and(|owner| owner.shares_state_with(self))
            {
                needed |= widget.tick_admitted_by(self, &clock);
                current.insert(identity, source);
            } else {
                foreign.push(widget);
            }
        }
        let changed = {
            let mut binding = self.inner.frame.binding.borrow_mut();
            let binding = binding.as_mut().ok_or(WidgetError::HierarchyUnavailable)?;
            binding.participants = current;
            std::mem::replace(&mut binding.updating, needed) != needed
        };
        if changed {
            let result = if needed {
                clock.begin_updating()
            } else {
                clock.end_updating()
            };
            if result.is_err() && needed {
                if let Some(binding) = self.inner.frame.binding.borrow_mut().as_mut() {
                    binding.updating = false;
                }
            }
            result.map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        for widget in foreign {
            widget.synchronize_tick_clock()?;
        }
        Ok(())
    }

    fn validate_frame_styles(&self, tree: &[WidgetState]) -> Result<(), WidgetError> {
        let work: Vec<_> = tree
            .iter()
            .map(|widget| (widget, widget.inner.styling.pending_update.get()))
            .collect();
        if work.iter().all(|(_, epoch)| epoch.is_none()) {
            return Ok(());
        }
        // The widgets above the one being validated, outermost first: its style continues
        // from its parent's path, as in the other walks down the tree.
        let mut above: Vec<(&WidgetState, Option<crate::style_context::StyleTraversal>)> =
            Vec::new();
        let mut result = Ok(());
        for (widget, epoch) in work {
            let parent = widget.container_parent();
            while above.last().is_some_and(|(top, _)| {
                !parent
                    .as_ref()
                    .is_some_and(|parent| parent.shares_state_with(top))
            }) {
                above.pop();
            }
            if let Some(epoch) = epoch.filter(|_| widget.is_effectively_visible()) {
                result = widget.validate_style_update(Some(epoch)).map(drop);
                if result.is_err() {
                    break;
                }
            }
            above.push((widget, widget.style_traversal()));
        }
        while above.pop().is_some() {}
        result.map_err(|error| {
            self.retain_frame_class_error(WidgetClassError::Style(Box::new(error)))
        })
    }

    // Layout flags are consumed before allocation; a failed pass restores them so the next
    // frame retries. Layout requests are delivered only after the pass succeeded.
    fn dispatch_frame_layout(&self, tree: &[WidgetState]) -> Result<(), WidgetError> {
        let mut work = Vec::new();
        for widget in tree {
            let request = {
                let mut pending = widget.inner.frame.request.borrow_mut();
                WidgetFrameRequest {
                    resize: pending.resize,
                    allocate: pending.allocate,
                    allocate_child: pending.allocate_child,
                    compute_expand: std::mem::take(&mut pending.compute_expand),
                    ..WidgetFrameRequest::default()
                }
            };
            if request.resize
                || request.allocate
                || request.allocate_child
                || request.compute_expand
            {
                work.push((widget.clone(), request));
            }
        }
        if work.is_empty() {
            return Ok(());
        }
        if let Err(error) = self.run_frame_layout(tree, &work) {
            for (widget, request) in &work {
                widget.restore_frame_request(request);
            }
            return Err(error);
        }
        for (widget, request) in work {
            widget.inner.frame.layout.emit(&WidgetLayoutRequest {
                widget: widget.clone(),
                request,
            });
        }
        for widget in tree {
            if widget.is_effectively_visible()
                && widget.tagged_container().is_some_and(|container| {
                    container.resize_mode() == crate::container::ContainerResizeMode::Queue
                        && widget.needs_allocate()
                })
            {
                widget.request_widget_phase(GdkFramePhase::Layout)?;
            }
        }
        Ok(())
    }

    // The captured tree is parent-first. A clean parent does not consume a descendant's
    // independent allocation request.
    fn run_frame_layout(
        &self,
        tree: &[WidgetState],
        work: &[(WidgetState, WidgetFrameRequest)],
    ) -> Result<(), WidgetError> {
        if work.iter().any(|(_, request)| request.compute_expand) {
            for axis in [WidgetLayoutAxis::Horizontal, WidgetLayoutAxis::Vertical] {
                self.compute_expand(axis)
                    .map_err(|error| self.retain_frame_class_error(error))?;
            }
        }
        if !work
            .iter()
            .any(|(_, request)| request.resize || request.allocate || request.allocate_child)
        {
            return Ok(());
        }
        for widget in tree {
            if !widget.is_effectively_visible() {
                continue;
            }
            let result = match widget.tagged_container() {
                Some(container) if container.resize_frame_pending() => container
                    .dispatch_resize_frame()
                    .map_err(|error| WidgetClassError::ContainerResize(Box::new(error))),
                Some(container)
                    if container.resize_mode() != crate::container::ContainerResizeMode::Parent =>
                {
                    Ok(())
                }
                _ => widget.check_resize_or_allocate(),
            };
            result.map_err(|error| self.retain_frame_class_error(error))?;
        }
        Ok(())
    }

    fn restore_frame_request(&self, request: &WidgetFrameRequest) {
        if self.is_destroyed() {
            return;
        }
        if request.resize || request.allocate {
            self.inner.allocation_needed.set(true);
        }
        let mut pending = self.inner.frame.request.borrow_mut();
        pending.resize |= request.resize;
        pending.allocate |= request.allocate;
        pending.allocate_child |= request.allocate_child;
        pending.compute_expand |= request.compute_expand;
    }

    fn dispatch_frame_ticks(
        &self,
        clock: &GdkFrameClock,
        tree: &[WidgetState],
    ) -> Result<(), WidgetError> {
        let sources: Vec<_> = tree
            .iter()
            .map(|widget| {
                let ids: Vec<_> = widget
                    .inner
                    .frame
                    .ticks
                    .borrow()
                    .keys()
                    .rev()
                    .copied()
                    .collect();
                (widget, ids)
            })
            .collect();
        for (widget, ids) in sources {
            for id in ids {
                if !widget.tick_admitted_by(self, clock) {
                    break;
                }
                let callback = widget.inner.frame.ticks.borrow().get(&id).cloned();
                let Some(callback) = callback else {
                    continue;
                };
                let tick = WidgetTick {
                    widget: widget.clone(),
                    clock: clock.clone(),
                };
                if !callback(&tick) {
                    widget.remove_tick_callback(id);
                }
            }
        }
        self.synchronize_bound_tick_clock()
    }

    // Raster trees need the same coordinate conversion as native draws even
    // before realization, when translate_coordinates is unavailable.
    fn raster_damage_origin(&self, widget: &WidgetState) -> Option<(i64, i64)> {
        if self.shares_state_with(widget) {
            return Some((0, 0));
        }
        let mut chain = vec![widget.clone()];
        while !chain.last()?.shares_state_with(self) {
            let parent = chain.last()?.checked_container_parent().ok()??;
            chain.push(parent);
        }
        raster_allocation_offset(&chain)
    }

    // Damage is consumed before painting. A failed paint restores it for the next frame.
    fn dispatch_frame_paint(&self, tree: &[WidgetState]) -> Result<(), WidgetError> {
        let target = self
            .inner
            .frame
            .binding
            .borrow()
            .as_ref()
            .and_then(|binding| binding.target.clone());
        let Some(target) = target else {
            return self.dispatch_native_frame_paint(tree);
        };
        let work: Vec<_> = tree
            .iter()
            .filter_map(|widget| {
                let mut pending = widget.inner.frame.request.borrow_mut();
                let whole = std::mem::take(&mut pending.whole_damage);
                let rectangles = std::mem::take(&mut pending.damage);
                (whole || !rectangles.is_empty()).then(|| (widget.clone(), whole, rectangles))
            })
            .collect();
        if work.is_empty() {
            return Ok(());
        }
        let mut damage = GdkWindowRegion::default();
        for (widget, whole, rectangles) in &work {
            if *whole && widget.shares_state_with(self) {
                damage = GdkWindowRegion::new([target.clip]);
                break;
            }
            let Some((x, y)) = self.raster_damage_origin(widget) else {
                // A foreign drawing space cannot be mapped reliably.
                damage = GdkWindowRegion::new([target.clip]);
                break;
            };
            let mut add = |rect: GdkRectangle, dx: i64, dy: i64| {
                if let Some(clip) = pixel_rect(&rect)
                    .and_then(|r| r.translated(dx, dy))
                    .ok()
                    .and_then(|r| r.intersection(target.clip))
                {
                    damage.union_rectangle(clip);
                }
            };
            if *whole {
                let allocation = widget.allocation();
                add(
                    widget.clip(),
                    x - i64::from(allocation.x),
                    y - i64::from(allocation.y),
                );
            } else {
                for rect in rectangles {
                    add(*rect, x, y);
                }
            }
        }
        let result = damage.rectangles().iter().try_for_each(|&clip| {
            self.draw(&WidgetDrawContext {
                clip,
                ..target.clone()
            })
            .map(drop)
        });
        if result.is_err() {
            for (widget, whole, rectangles) in work {
                if widget.is_destroyed() {
                    continue;
                }
                let mut pending = widget.inner.frame.request.borrow_mut();
                if whole {
                    pending.whole_damage = true;
                    pending.damage.clear();
                } else if !pending.whole_damage {
                    pending.damage.extend(rectangles);
                }
            }
        }
        result
    }

    // gdk_window_paint_on_clock for a native frame owner: queued widget damage invalidates the
    // widgets' windows, then the owner's window tree processes updates through the widgets.
    fn dispatch_native_frame_paint(&self, tree: &[WidgetState]) -> Result<(), WidgetError> {
        let window = match self.get_window() {
            Some(window) if self.get_realized() && !self.in_raster_toplevel() => window,
            _ => return Ok(()),
        };
        // One update in flight per native root. Leave damage on the widgets
        // until this frame releases the backing surface.
        if let Some(binding) = self.inner.frame.binding.borrow_mut().as_mut()
            && binding.paint.is_some()
        {
            binding.paint_deferred = true;
            return Ok(());
        }
        let context = self.native_work_context()?;
        // One invalidation per shared window: windowless widgets damage their window's area.
        let mut groups: Vec<(WidgetState, Vec<GdkRectangle>)> = Vec::new();
        for widget in tree {
            let (whole, rectangles) = {
                let mut pending = widget.inner.frame.request.borrow_mut();
                (
                    std::mem::take(&mut pending.whole_damage),
                    std::mem::take(&mut pending.damage),
                )
            };
            if (!whole && rectangles.is_empty())
                || !widget.get_mapped()
                || widget.get_window().is_none()
            {
                continue;
            }
            let damage = if whole {
                vec![widget.clip()]
            } else {
                let allocation = widget.allocation();
                rectangles
                    .iter()
                    .map(|rectangle| GdkRectangle {
                        x: rectangle.x.saturating_add(allocation.x),
                        y: rectangle.y.saturating_add(allocation.y),
                        ..*rectangle
                    })
                    .collect()
            };
            let shared = groups.iter_mut().find(|(owner, _)| {
                !widget.get_has_window()
                    && !owner.get_has_window()
                    && owner
                        .get_window()
                        .zip(widget.get_window())
                        .is_some_and(|(left, right)| left.shares_object_with(&right))
            });
            match shared {
                Some((_, rectangles)) => rectangles.extend(damage),
                None => groups.push((widget.clone(), damage)),
            }
        }
        let worker = window.native_display().worker();
        let paint = async move {
            for (widget, damage) in groups {
                if widget.is_drawable() {
                    widget
                        .invalidate_damage(&damage, WindowDamageRecursion::AllWindows, true)
                        .await?;
                }
            }
            window
                .process_updates(true)
                .await
                .map_err(WidgetNativeError::Native)
        };
        // Manually driven clocks have no event loop to resume a suspended frame.
        let Some(context) = context else {
            return worker
                .wait_native(paint)
                .map_err(GdkWindowError::Worker)
                .map_err(WidgetNativeError::Native)
                .and_then(|result| result)
                .map_err(|error| {
                    self.retain_frame_class_error(WidgetClassError::Native(Box::new(error)))
                });
        };
        let owner = self.downgrade();
        let id = context.spawn_local(async move {
            let result = paint.await;
            let Some(owner) = owner.upgrade() else { return };
            let mut deferred = None;
            if let Some(binding) = owner.inner.frame.binding.borrow_mut().as_mut() {
                binding.paint = None;
                if std::mem::take(&mut binding.paint_deferred) {
                    deferred = Some(binding.clock.clone());
                }
            }
            // This paint already reached its deadline while the surface was busy.
            if let Some(clock) = deferred {
                let _ = clock.request_phase(crate::frame_pacing::GdkFramePhases::phase(
                    GdkFramePhase::Paint,
                ));
                let _ = clock.flush_input_frame();
            }
            if let Err(error) = result {
                let error =
                    owner.retain_frame_class_error(WidgetClassError::Native(Box::new(error)));
                owner.inner.frame.error.set(Some(error));
            }
        });
        if let Some(binding) = self.inner.frame.binding.borrow_mut().as_mut() {
            binding.paint = Some(WidgetNativeTask {
                context: context.downgrade(),
                id,
            });
        }
        Ok(())
    }

    pub fn compute_expand(&self, axis: WidgetLayoutAxis) -> Result<bool, WidgetClassError> {
        self.ensure_live()?;
        if !self.is_visible() {
            return Ok(false);
        }
        let frame = &self.inner.frame;
        // The flag clears before the class runs so a nested queue_compute_expand stays pending.
        if frame.need_compute_expand.replace(false) {
            let policy = self.layout_properties();
            let h = policy.horizontal_expansion;
            let v = policy.vertical_expansion;
            let mut result = (false, false);
            if !(h.explicitly_set && v.explicitly_set) {
                let computed = self
                    .call_class(|class| class.compute_expand(self, &mut result.0, &mut result.1))
                    .and_then(|computed| computed);
                if let Err(error) = computed {
                    frame.need_compute_expand.set(true);
                    return Err(error);
                }
            }
            // Explicit axes ignore class output; both axes share one lazy cache.
            if h.explicitly_set {
                result.0 = h.requested;
            }
            if v.explicitly_set {
                result.1 = v.requested;
            }
            frame.computed_expand.set(result);
        }
        let result = frame.computed_expand.get();
        Ok(if axis == WidgetLayoutAxis::Horizontal {
            result.0
        } else {
            result.1
        })
    }

    /// gtk_container_compute_expand: any child, internal ones included (forall), that
    /// computes an expanding axis makes that axis expand.
    pub(super) fn compute_expand_default(
        &self,
        horizontal: &mut bool,
        vertical: &mut bool,
    ) -> Result<(), WidgetClassError> {
        let Some(object) = self.owned_body() else {
            return Ok(());
        };
        let children = object
            .all_children()
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        for child in children.iter() {
            let widget = child.widget_state();
            if !*horizontal {
                *horizontal = widget.compute_expand(WidgetLayoutAxis::Horizontal)?;
            }
            if !*vertical {
                *vertical = widget.compute_expand(WidgetLayoutAxis::Vertical)?;
            }
        }
        Ok(())
    }
}

// Destination of a native widget draw: a begun paint frame, optionally limited to an expose
// region, or unbuffered drawing straight onto the window over a clip region.
enum NativeDrawTarget<'a> {
    Frame {
        frame: &'a crate::gdk_window::GdkDrawingContext,
        limit: Option<&'a GdkWindowRegion>,
    },
    Direct {
        drawing: &'a crate::gdk_window::GdkDirectDrawing,
        clip: GdkWindowRegion,
        alpha: bool,
    },
}

impl NativeDrawTarget<'_> {
    fn window(&self) -> Result<crate::gdk_window::GdkWindow, WidgetNativeError> {
        match self {
            Self::Frame { frame, .. } => Ok(frame.get_window()),
            Self::Direct { drawing, .. } => drawing
                .window()
                .ok_or(WidgetNativeError::Native(GdkWindowError::Destroyed)),
        }
    }

    fn frame(&self) -> Option<&crate::gdk_window::GdkDrawingContext> {
        match self {
            Self::Frame { frame, .. } => Some(frame),
            Self::Direct { .. } => None,
        }
    }

    fn clip(&self) -> GdkWindowRegion {
        match self {
            Self::Frame { frame, limit } => match limit {
                Some(limit) => frame.drawable_clip().intersection_region(limit),
                None => frame.drawable_clip(),
            },
            Self::Direct { clip, .. } => clip.clone(),
        }
    }

    fn dimensions(
        &self,
    ) -> Result<crate::geometry::PixelDimensions, crate::gdk_cairo::GdkRasterError> {
        match self {
            Self::Frame { frame, .. } => frame.raster_dimensions(),
            Self::Direct { drawing, .. } => Ok(drawing.dimensions()),
        }
    }

    fn has_alpha(&self) -> Result<bool, crate::gdk_cairo::GdkRasterError> {
        match self {
            Self::Frame { frame, .. } => frame.raster_has_alpha(),
            Self::Direct { alpha, .. } => Ok(*alpha),
        }
    }

    // Runs the copy over the clip region inside the frame or the direct surface; direct drawing
    // submits the touched rectangles to the server.
    fn with_surface(
        &self,
        clip: &GdkWindowRegion,
        operation: impl FnOnce(
            &mut crate::surface::CpuSurface,
        ) -> Result<(), crate::gdk_cairo::GdkRasterError>,
    ) -> Result<(), crate::gdk_cairo::GdkRasterError> {
        match self {
            Self::Frame { frame, .. } => frame.with_raster_surface(|surface, _| operation(surface)),
            Self::Direct { drawing, .. } => drawing.with_surface(clip, operation),
        }
    }
}

// Windowless walk: own allocation, then per ancestor the class origin of the window holding the
// child below it plus, for a windowed ancestor with a parent, its allocation (window position).
fn raster_allocation_offset(chain: &[WidgetState]) -> Option<(i64, i64)> {
    let first = chain.first()?.allocation();
    let mut offset = (i64::from(first.x), i64::from(first.y));
    for pair in chain.windows(2) {
        let (child, parent) = (&pair[0], &pair[1]);
        let origin = parent
            .inner
            .class
            .raster_child_window_origin(parent, child)?;
        offset.0 += i64::from(origin.x);
        offset.1 += i64::from(origin.y);
        if parent.get_has_window() && matches!(parent.checked_container_parent(), Ok(Some(_))) {
            let allocation = parent.allocation();
            offset.0 += i64::from(allocation.x);
            offset.1 += i64::from(allocation.y);
        }
    }
    Some(offset)
}


// One rasterized glyph: 8-bit coverage and its offset from the integer pen cell.
#[derive(Default)]
struct GlyphMask {
    id: u64,
    left: i32,
    top: i32,
    width: u32,
    height: u32,
    coverage: Rc<[u8]>,
}

fn next_glyph_mask_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct GlyphMaskKey {
    shape: u64,
    scale: [u64; 2],
    phase: u8,
    row_phase: u8,
}

// A page of source uses a few hundred masks. The limit only guards against
// unbounded growth across many fonts and sizes in one long session.
const GLYPH_MASK_CACHE_LIMIT: usize = 32_768;

thread_local! {
    static GLYPH_MASKS: RefCell<std::collections::HashMap<GlyphMaskKey, Option<Rc<GlyphMask>>>> =
        RefCell::default();
}

fn remember_glyph_mask(key: GlyphMaskKey, mask: Option<Rc<GlyphMask>>) {
    GLYPH_MASKS.with(|masks| {
        let mut masks = masks.borrow_mut();
        if masks.len() >= GLYPH_MASK_CACHE_LIMIT {
            masks.clear();
        }
        masks.insert(key, mask);
    });
}

fn aligned_contour_bounds(
    pts: &[crate::vector_path::PathPoint],
) -> Option<(f64, f64, f64, f64)> {
    let pts = if pts.len() == 5 && pts[0] == pts[4] {
        &pts[..4]
    } else {
        pts
    };
    if pts.len() != 4 {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for i in 0..4 {
        let a = pts[i];
        let b = pts[(i + 1) % 4];
        if a.x().fract() != 0.0 || a.y().fract() != 0.0 {
            return None;
        }
        let horiz = a.y() == b.y();
        let vert = a.x() == b.x();
        if horiz == vert {
            return None;
        }
        min_x = min_x.min(a.x());
        max_x = max_x.max(a.x());
        min_y = min_y.min(a.y());
        max_y = max_y.max(a.y());
    }
    Some((min_x, min_y, max_x, max_y))
}

fn push_clipped_aligned_rect(
    out: &mut Vec<(PixelRect, crate::surface::RgbaPixel)>,
    mut min_x: f64,
    mut min_y: f64,
    mut max_x: f64,
    mut max_y: f64,
    clip: Option<crate::vector_render::VectorClipRect>,
    pixel: crate::surface::RgbaPixel,
) -> Option<()> {
    if let Some(clip) = clip {
        let [cx0, cy0, cx1, cy1] = clip.bounds();
        if cx0.fract() != 0.0 || cy0.fract() != 0.0 || cx1.fract() != 0.0 || cy1.fract() != 0.0 {
            return None;
        }
        min_x = min_x.max(cx0);
        min_y = min_y.max(cy0);
        max_x = max_x.min(cx1);
        max_y = max_y.min(cy1);
    }
    if max_x <= min_x || max_y <= min_y {
        return Some(());
    }
    let w = u32::try_from((max_x - min_x) as i64).ok()?;
    let h = u32::try_from((max_y - min_y) as i64).ok()?;
    let rect = PixelRect::new(min_x as i64, min_y as i64, w, h).ok()?;
    out.push((rect, pixel));
    Some(())
}

fn extract_aligned_solid_rects(
    fills: &[crate::vector_render::VectorClippedPaintFill],
    compositing: crate::vector_render::VectorCompositing,
) -> Option<Vec<(PixelRect, crate::surface::RgbaPixel)>> {
    use crate::vector_path::PathFillRule;
    use crate::vector_render::{VectorCompositing, VectorPaint};
    let mut out = Vec::with_capacity(fills.len());
    for item in fills {
        let VectorPaint::Solid(color) = item.fill.paint else {
            return None;
        };
        let pixel = color
            .convert(crate::color::RgbProfile::Srgb)
            .color
            .to_pixel();
        if pixel.alpha == 0 {
            continue;
        }
        // Keep translucent LinearSamples on the linear-light vector path for exact gamma blending.
        if pixel.alpha < u8::MAX && compositing == VectorCompositing::LinearSamples {
            return None;
        }
        match item.fill.path.contours().len() {
            1 => {
                let (min_x, min_y, max_x, max_y) =
                    aligned_contour_bounds(item.fill.path.contour_points(0)?)?;
                push_clipped_aligned_rect(&mut out, min_x, min_y, max_x, max_y, item.clip, pixel)?;
            }
            2 if item.fill.rule == PathFillRule::EvenOdd => {
                let a = aligned_contour_bounds(item.fill.path.contour_points(0)?)?;
                let b = aligned_contour_bounds(item.fill.path.contour_points(1)?)?;
                let (outer, inner) = if a.0 <= b.0 && a.1 <= b.1 && a.2 >= b.2 && a.3 >= b.3 {
                    (a, b)
                } else if b.0 <= a.0 && b.1 <= a.1 && b.2 >= a.2 && b.3 >= a.3 {
                    (b, a)
                } else {
                    return None;
                };
                // Decompose rectangular even-odd border ring into 4 non-overlapping edge rects.
                push_clipped_aligned_rect(
                    &mut out, outer.0, outer.1, outer.2, inner.1, item.clip, pixel,
                )?;
                push_clipped_aligned_rect(
                    &mut out, outer.0, inner.3, outer.2, outer.3, item.clip, pixel,
                )?;
                push_clipped_aligned_rect(
                    &mut out, outer.0, inner.1, inner.0, inner.3, item.clip, pixel,
                )?;
                push_clipped_aligned_rect(
                    &mut out, inner.2, inner.1, outer.2, inner.3, item.clip, pixel,
                )?;
            }
            _ => return None,
        }
    }
    Some(out)
}

#[inline]
fn blend_pixel_over(
    dst: crate::surface::RgbaPixel,
    src: crate::surface::RgbaPixel,
    cov: f64,
) -> crate::surface::RgbaPixel {
    let a = ((f64::from(src.alpha) * cov).round() as i32).clamp(0, 255) as u32;
    if a == 0 {
        return dst;
    }
    if a == 255 {
        return crate::surface::RgbaPixel::new(src.red, src.green, src.blue, 255);
    }
    let inv = 255 - a;
    let out_a = a + (u32::from(dst.alpha) * inv + 127) / 255;
    if out_a == 0 {
        return crate::surface::RgbaPixel::TRANSPARENT;
    }
    let mix = |sc: u8, dc: u8| -> u8 {
        let num = u32::from(sc) * a + (u32::from(dc) * u32::from(dst.alpha) * inv + 127) / 255;
        ((num + out_a / 2) / out_a).min(255) as u8
    };
    crate::surface::RgbaPixel::new(
        mix(src.red, dst.red),
        mix(src.green, dst.green),
        mix(src.blue, dst.blue),
        out_a.min(255) as u8,
    )
}

fn rasterize_rounded_box_cpu(
    target: &mut crate::surface::CpuSurface,
    rect: PixelRect,
    visible: PixelRect,
    radii: [f64; 4], // [tl, tr, br, bl]
    bg: crate::surface::RgbaPixel,
    bw: f64,
    border: crate::surface::RgbaPixel,
) {
    let rx0 = rect.x();
    let ry0 = rect.y();
    let rx1 = rect.right();
    let ry1 = rect.bottom();
    let bw_i = bw.ceil() as i64;
    let top_band = radii[0].max(radii[1]).ceil().max(bw) as i64;
    let bot_band = radii[2].max(radii[3]).ceil().max(bw) as i64;

    let fill_clamped = |surface: &mut crate::surface::CpuSurface,
                        x0: i64,
                        y0: i64,
                        x1: i64,
                        y1: i64,
                        color: crate::surface::RgbaPixel| {
        if color.alpha == 0 {
            return;
        }
        let cx0 = x0.max(visible.x());
        let cy0 = y0.max(visible.y());
        let cx1 = x1.min(visible.right());
        let cy1 = y1.min(visible.bottom());
        if cx1 <= cx0 || cy1 <= cy0 {
            return;
        }
        if let Ok(area) = PixelRect::new(cx0, cy0, (cx1 - cx0) as u32, (cy1 - cy0) as u32) {
            if color.alpha == u8::MAX {
                surface.fill_rect(area, color);
            } else {
                for y in cy0..cy1 {
                    for x in cx0..cx1 {
                        if let Some(dst) = surface.pixel(x as u32, y as u32) {
                            let _ = surface.set_pixel(
                                x as u32,
                                y as u32,
                                blend_pixel_over(dst, color, 1.0),
                            );
                        }
                    }
                }
            }
        }
    };

    // Fast straight middle band (between top and bottom corner bands).
    let mid_y0 = (ry0 + top_band).min(ry1);
    let mid_y1 = (ry1 - bot_band).max(mid_y0);
    if mid_y1 > mid_y0 {
        if bw_i > 0 && border.alpha != 0 {
            fill_clamped(target, rx0, mid_y0, (rx0 + bw_i).min(rx1), mid_y1, border);
            fill_clamped(target, (rx1 - bw_i).max(rx0), mid_y0, rx1, mid_y1, border);
        }
        let ix0 = (rx0 + bw_i).min(rx1);
        let ix1 = (rx1 - bw_i).max(ix0);
        fill_clamped(target, ix0, mid_y0, ix1, mid_y1, bg);
    }

    // Top and bottom bands: flat center strips + exact analytical AA on the 4 corner squares.
    let paint_band = |surface: &mut crate::surface::CpuSurface,
                      y0: i64,
                      y1: i64,
                      left_r: f64,
                      right_r: f64,
                      is_top: bool| {
        let cy0 = y0.max(visible.y());
        let cy1 = y1.min(visible.bottom());
        if cy1 <= cy0 {
            return;
        }
        let left_w = left_r.ceil().max(bw) as i64;
        let right_w = right_r.ceil().max(bw) as i64;
        let flat_x0 = (rx0 + left_w).min(rx1);
        let flat_x1 = (rx1 - right_w).max(flat_x0);
        if flat_x1 > flat_x0 {
            if is_top {
                if bw_i > 0 && border.alpha != 0 {
                    fill_clamped(surface, flat_x0, y0, flat_x1, (y0 + bw_i).min(y1), border);
                }
                fill_clamped(surface, flat_x0, (y0 + bw_i).min(y1), flat_x1, y1, bg);
            } else {
                let by0 = (y1 - bw_i).max(y0);
                fill_clamped(surface, flat_x0, y0, flat_x1, by0, bg);
                if bw_i > 0 && border.alpha != 0 {
                    fill_clamped(surface, flat_x0, by0, flat_x1, y1, border);
                }
            }
        }
        let corner_ranges = [
            (rx0, flat_x0, left_r, true),
            (flat_x1, rx1, right_r, false),
        ];
        for (x0, x1, radius, is_left) in corner_ranges {
            let cx0 = x0.max(visible.x());
            let cx1 = x1.min(visible.right());
            if cx1 <= cx0 {
                continue;
            }
            let cx = if is_left {
                rx0 as f64 + radius
            } else {
                rx1 as f64 - radius
            };
            let cy = if is_top {
                ry0 as f64 + radius
            } else {
                ry1 as f64 - radius
            };
            let inner_r = (radius - bw).max(0.0);
            for y in cy0..cy1 {
                let py = y as f64 + 0.5;
                let dy = if is_top {
                    (cy - py).max(0.0)
                } else {
                    (py - cy).max(0.0)
                };
                for x in cx0..cx1 {
                    let px = x as f64 + 0.5;
                    let dx = if is_left {
                        (cx - px).max(0.0)
                    } else {
                        (px - cx).max(0.0)
                    };
                    let outer_cov = if radius > 0.0 && dx > 0.0 && dy > 0.0 {
                        let d = (dx * dx + dy * dy).sqrt() - radius;
                        (0.5 - d).clamp(0.0, 1.0)
                    } else {
                        1.0
                    };
                    if outer_cov <= 0.0 {
                        continue;
                    }
                    let mut dst = surface
                        .pixel(x as u32, y as u32)
                        .unwrap_or(crate::surface::RgbaPixel::TRANSPARENT);
                    if bw > 0.0 && border.alpha != 0 {
                        let inner_cov = if inner_r > 0.0 && dx > 0.0 && dy > 0.0 {
                            let d = (dx * dx + dy * dy).sqrt() - inner_r;
                            (0.5 - d).clamp(0.0, 1.0)
                        } else {
                            let edge_x = if is_left {
                                px - rx0 as f64
                            } else {
                                rx1 as f64 - px
                            };
                            let edge_y = if is_top {
                                py - ry0 as f64
                            } else {
                                ry1 as f64 - py
                            };
                            (edge_x.min(edge_y) - bw + 0.5).clamp(0.0, 1.0)
                        };
                        let bg_cov = inner_cov.min(outer_cov);
                        let border_cov = (outer_cov - bg_cov).max(0.0);
                        if bg_cov > 0.0 && bg.alpha != 0 {
                            dst = blend_pixel_over(dst, bg, bg_cov);
                        }
                        if border_cov > 0.0 {
                            dst = blend_pixel_over(dst, border, border_cov);
                        }
                    } else if bg.alpha != 0 {
                        dst = blend_pixel_over(dst, bg, outer_cov);
                    }
                    let _ = surface.set_pixel(x as u32, y as u32, dst);
                }
            }
        }
    };

    paint_band(target, ry0, mid_y0, radii[0], radii[1], true);
    paint_band(target, mid_y1, ry1, radii[3], radii[2], false);
}
