//! Module: hex_toolkit::widget::state
//! Purpose: WidgetState flags, sensitivity, visibility, opacity and child visibility.
//! Created: 2026-10-05
//! Architecture: State flags propagate through the widget tree; visibility and child visibility
//! changes map or unmap synchronously; opacity schedules native work on the owning main context.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

impl WidgetState {
    /// Read the local visibility property; this does not imply a native window.
    pub fn is_visible(&self) -> bool {
        self.inner.visible.get()
    }

    pub fn is_child_visible(&self) -> bool {
        self.inner.child_visible.get()
    }

    /// Sets child visibility without changing public visibility or requesting resize; hiding clears
    /// owned focus/default. Equal flags still reconcile effects. Toplevels are rejected.
    pub fn set_child_visible(&self, visible: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.is_toplevel() {
            return Err(WidgetError::ToplevelParent);
        }
        match self.commit_child_visible(visible) {
            Some(change) => self.emit_child_visible_change(change),
            None => self.reconcile_child_visibility(),
        }
        Ok(())
    }

    fn commit_child_visible(&self, visible: bool) -> Option<PropertyChange<bool>> {
        let previous = self.inner.child_visible.replace(visible);
        (previous != visible).then_some(PropertyChange {
            previous,
            current: visible,
        })
    }

    // Silent owner transaction followed by explicit post-borrow delivery. An
    // event remains historical if earlier observers detach/replace the child.
    pub(crate) fn commit_child_visible_for_parent(
        &self,
        owner: OwnerId,
        visible: bool,
    ) -> Result<Option<PropertyChange<bool>>, WidgetError> {
        self.ensure_live()?;
        if !self
            .inner
            .container_parent
            .borrow()
            .as_ref()
            .is_some_and(|claim| claim.owner == owner)
        {
            return Err(WidgetError::ParentMismatch);
        }
        Ok(self.commit_child_visible(visible))
    }

    pub(crate) fn emit_child_visible_change(&self, change: PropertyChange<bool>) {
        self.reconcile_child_visibility();
        self.inner.changed.emit(&WidgetChange::ChildVisible(change));
    }

    /// The live container parent; a claim whose parent was dropped is unavailable.
    pub(crate) fn checked_container_parent(&self) -> Result<Option<Self>, WidgetError> {
        let weak = self
            .inner
            .container_parent
            .borrow()
            .as_ref()
            .map(|claim| claim.parent.clone());
        match weak {
            None => Ok(None),
            Some(weak) => weak
                .upgrade()
                .map(Some)
                .ok_or(WidgetError::HierarchyUnavailable),
        }
    }

    pub(super) fn check_ancestry(
        &self,
        visibility: bool,
        sensitivity: bool,
    ) -> Result<(), WidgetError> {
        self.check_ancestry_with_retained(visibility, sensitivity, false)
    }

    pub(super) fn check_ancestry_with_retained(
        &self,
        visibility: bool,
        sensitivity: bool,
        retained: bool,
    ) -> Result<(), WidgetError> {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            if !retained {
                widget.ensure_live()?;
            }
            if visibility && (!widget.is_visible() || !widget.is_child_visible()) {
                return Err(WidgetError::Hidden);
            }
            if sensitivity
                && (!widget.is_sensitive()
                    || widget
                        .get_state_flags()
                        .contains(WidgetStateFlags::INSENSITIVE)
                    || !widget.bound_action_enabled())
            {
                return Err(WidgetError::Insensitive);
            }
            current = widget.checked_container_parent()?;
        }
        Ok(())
    }

    /// Checks live public and child visibility along the concrete parent chain; broken ancestry
    /// fails closed. Implies no native mapping.
    pub fn is_effectively_visible(&self) -> bool {
        self.check_ancestry(true, false).is_ok()
    }

    pub fn is_effectively_sensitive(&self) -> bool {
        self.check_ancestry(false, true).is_ok()
    }

    /// Read local sensitivity, without ancestor or native input policy.
    pub fn is_sensitive(&self) -> bool {
        self.inner.sensitive.get()
    }
}

impl WidgetState {
    pub fn no_show_all(&self) -> bool {
        self.inner.no_show_all.get()
    }

    /// Commit recursive-show exclusion before its separate typed notification.
    /// Unchanged values emit nothing; destruction refuses mutation.
    pub fn set_no_show_all(&self, excluded: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.inner.no_show_all.replace(excluded);
        if previous != excluded {
            self.notify_property("no-show-all");
            self.inner.no_show_all_changed.emit(&PropertyChange {
                previous,
                current: excluded,
            });
        }
        Ok(())
    }

    /// Dispatches the class after the source no-show-all gate; the default walks an available
    /// concrete body, a base-only leaf uses its show class. Committed changes survive interruption.
    pub fn show_all(&self) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.no_show_all() || self.dispatch_show_all_override()? {
            return Ok(());
        }
        self.show_all_default()
    }

    pub fn show_all_default(&self) -> Result<(), WidgetError> {
        match self.capture_owned_body()? {
            Some(body) => body.show_all_default(),
            None => self.show(),
        }
    }

    /// Returns true when the class handled show_all itself.
    pub(crate) fn dispatch_show_all_override(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        self.inner.class.show_all(self)
    }

    /// Observe actual no-show-all transitions without changing layout observers.
    /// Capture weak owners to avoid cycles through this registry.
    pub fn connect_no_show_all_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.no_show_all_changed.connect(callback))
    }

    /// Disconnect this registry's exact handler; foreign/missing IDs return false.
    pub fn disconnect_no_show_all_changed(&self, id: HandlerId) -> bool {
        self.inner.no_show_all_changed.disconnect(id)
    }

    /// Change visibility and emit only on a real transition. Destroyed is an error.
    pub(super) fn commit_visibility(&self, visible: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.inner.visible.replace(visible);
        if previous == visible {
            return Ok(());
        }
        if !self.is_toplevel() {
            self.reconcile_visibility(true);
        }
        self.inner
            .changed
            .emit(&WidgetChange::Visible(PropertyChange {
                previous,
                current: visible,
            }));
        Ok(())
    }

    pub fn set_sensitive(&self, sensitive: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.is_sensitive();
        if previous == sensitive {
            return Ok(());
        }
        let propagate = self.checked_container_parent()?.is_none_or(|parent| {
            !parent
                .get_state_flags()
                .contains(WidgetStateFlags::INSENSITIVE)
        });
        let subtree = if propagate {
            Some(self.subtree()?)
        } else {
            None
        };
        self.inner.sensitive.set(sensitive);
        let insensitive = WidgetStateFlags::INSENSITIVE.0;
        // GTK 3.24.52 keeps prelight and active: only the insensitive flag propagates.
        let outcome = match subtree {
            Some(nodes) if sensitive => self.propagate_state(&nodes, 0, insensitive),
            Some(nodes) => self.propagate_state(&nodes, insensitive, 0),
            None => Ok(()),
        };
        // The base change forwarding emits notify::sensitive, once (forward_property_change).
        if !self.is_destroyed() {
            self.inner
                .changed
                .emit(&WidgetChange::Sensitive(PropertyChange {
                    previous,
                    current: sensitive,
                }));
        }
        outcome
    }
}

impl WidgetState {
    pub fn set_visible(&self, visible: bool) -> Result<(), WidgetError> {
        self.change_visibility(visible)
    }

    fn change_visibility(&self, visible: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if self.is_visible() == visible {
            return Ok(());
        }
        // Keep the concrete owning body alive while class callbacks run.
        let _body = self
            .inner
            .navigation
            .bodies
            .borrow()
            .iter()
            .find_map(WeakOwnedWidget::upgrade);
        if visible {
            if let Some(parent) = self.checked_container_parent()? {
                parent.queue_resize()?;
                if self.expansion_affects_parent() {
                    parent.queue_compute_expand()?;
                }
            }
        } else {
            self.clear_window_focus_and_default()?;
            if self.expansion_affects_parent() {
                self.queue_compute_expand()?;
            }
        }
        // show and hide are RUN_FIRST: class closure, ordinary handlers, then after handlers.
        let kind = if visible {
            self.inner.class.show(self)?;
            WidgetLifecycleKind::Show
        } else {
            self.inner.class.hide(self)?;
            WidgetLifecycleKind::Hide
        };
        self.emit_lifecycle(kind, true);
        self.notify_property("visible");
        if self.is_destroyed() {
            return Ok(());
        }
        if !visible {
            if let Some(parent) = self.checked_container_parent()? {
                parent.queue_resize()?;
            }
            // The parent redraws the exposed area. Hiding leaves our own pixels intact.
            self.queue_layout_request(false)?;
        }
        self.synchronize_tick_clock()?;
        // A queued navigation action may run after the input event was delivered.
        if visible
            && self.inner.frame.retain_revision.get().is_some()
            && let Some(clock) = self.bound_frame_clock()?
        {
            clock
                .flush_input_frame()
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
        }
        if self.is_visible() && self.inner.styling.pending_update.get().is_some() {
            self.request_widget_phase(crate::frame_pacing::GdkFramePhase::Layout)?;
        }
        Ok(())
    }

    pub fn show(&self) -> Result<(), WidgetError> {
        self.change_visibility(true)
    }

    pub fn hide(&self) -> Result<(), WidgetError> {
        self.change_visibility(false)
    }

    pub fn hide_on_delete(&self) -> Result<bool, WidgetError> {
        self.hide()?;
        Ok(true)
    }

    /// gtk_widget_show_now: shows the widget; an unmapped toplevel then waits until it receives
    /// its map-event from the caller-driven event runtime. Destruction ends the wait with an error.
    pub async fn show_now(&self) -> Result<(), WidgetError> {
        if self.get_mapped() || !self.is_toplevel() {
            return self.show();
        }
        let wait = WidgetMapEventWait::connect(self)?;
        self.show()?;
        wait.await
    }
}

#[derive(Default)]
struct WidgetMapEventProgress {
    received: bool,
    waker: Option<std::task::Waker>,
}

// Handlers are connected before show so a synchronously delivered map-event is not lost.
struct WidgetMapEventWait {
    widget: WidgetState,
    progress: Rc<RefCell<WidgetMapEventProgress>>,
    map_handler: HandlerId,
    change_handler: HandlerId,
}

impl WidgetMapEventWait {
    fn connect(widget: &WidgetState) -> Result<Self, WidgetError> {
        let progress = Rc::new(RefCell::new(WidgetMapEventProgress::default()));
        let wake = |progress: &Rc<RefCell<WidgetMapEventProgress>>, received: bool| {
            let waker = {
                let mut progress = progress.borrow_mut();
                progress.received |= received;
                progress.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        };
        let source = progress.clone();
        let map_handler = widget.connect_specific_event(WidgetEventKind::Map, move |_| {
            wake(&source, true);
            false
        })?;
        let source = progress.clone();
        let change_handler = widget
            .connect_changed(move |change| {
                if matches!(change, WidgetChange::Destroyed) {
                    wake(&source, false);
                }
            })
            .inspect_err(|_| {
                widget.disconnect_event(map_handler);
            })?;
        Ok(Self {
            widget: widget.clone(),
            progress,
            map_handler,
            change_handler,
        })
    }
}

impl std::future::Future for WidgetMapEventWait {
    type Output = Result<(), WidgetError>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        context: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let mut progress = self.progress.borrow_mut();
        if progress.received {
            return std::task::Poll::Ready(Ok(()));
        }
        if self.widget.is_destroyed() {
            return std::task::Poll::Ready(Err(WidgetError::Destroyed));
        }
        progress.waker = Some(context.waker().clone());
        std::task::Poll::Pending
    }
}

impl Drop for WidgetMapEventWait {
    fn drop(&mut self) {
        self.widget.disconnect_event(self.map_handler);
        self.widget.disconnect_changed(self.change_handler);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WidgetStateFlags(pub(super) u32);

impl WidgetStateFlags {
    pub const NORMAL: Self = Self(0);
    pub const ACTIVE: Self = Self(1 << 0);
    pub const PRELIGHT: Self = Self(1 << 1);
    pub const SELECTED: Self = Self(1 << 2);
    pub const INSENSITIVE: Self = Self(1 << 3);
    pub const INCONSISTENT: Self = Self(1 << 4);
    pub const FOCUSED: Self = Self(1 << 5);
    pub const BACKDROP: Self = Self(1 << 6);
    pub const DIR_LTR: Self = Self(1 << 7);
    pub const DIR_RTL: Self = Self(1 << 8);
    pub const LINK: Self = Self(1 << 9);
    pub const VISITED: Self = Self(1 << 10);
    pub const CHECKED: Self = Self(1 << 11);
    pub const DROP_ACTIVE: Self = Self(1 << 12);
    const MASK: u32 = (1 << 13) - 1;

    pub fn from_bits(bits: u32) -> Result<Self, WidgetError> {
        if bits & !Self::MASK != 0 {
            return Err(WidgetError::HierarchyUnavailable);
        }
        Ok(Self(bits))
    }

    pub const fn bits(self) -> u32 {
        self.0
    }

    pub const fn contains(self, flag: Self) -> bool {
        self.0 & flag.0 == flag.0
    }
}

#[derive(Clone)]
pub struct WidgetStateFlagsChange {
    pub widget: WidgetState,
    pub previous: WidgetStateFlags,
    pub current: WidgetStateFlags,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WidgetLegacyState {
    #[default]
    Normal,
    Active,
    Prelight,
    Selected,
    Insensitive,
    Inconsistent,
    Focused,
}

pub(super) const WIDGET_PROPAGATED_STATE_MASK: u32 =
    WidgetStateFlags::INSENSITIVE.0 | WidgetStateFlags::BACKDROP.0;

/// One widget of a pre-order subtree walk; parent indexes an earlier node.
pub(super) struct WidgetSubtreeNode {
    pub(super) widget: WidgetState,
    pub(super) parent: Option<usize>,
}

impl WidgetState {
    pub fn get_app_paintable(&self) -> bool {
        self.inner.frame.app_paintable.get()
    }

    pub fn set_app_paintable(&self, value: bool) -> Result<(), WidgetError> {
        if self.inner.frame.app_paintable.replace(value) == value {
            return Ok(());
        }
        let redraw = if self.is_visible() && self.get_mapped() {
            self.queue_draw()
        } else {
            Ok(())
        };
        // The committed property still notifies if scheduling its redraw fails.
        self.notify_property("app-paintable");
        redraw
    }

    pub fn get_double_buffered(&self) -> bool {
        self.inner.frame.double_buffered.get()
    }

    pub fn set_double_buffered(&self, value: bool) -> Result<(), WidgetError> {
        if self.inner.frame.double_buffered.replace(value) != value {
            self.notify_property("double-buffered");
        }
        Ok(())
    }

    pub fn get_opacity(&self) -> f64 {
        f64::from(self.inner.frame.opacity.get()) / WIDGET_OPACITY_CHANNEL_MAX
    }

    pub fn set_opacity(&self, value: f64) -> Result<(), WidgetError> {
        self.ensure_live()?;
        // CLAMP keeps NaN and the byte conversion turns it into 0, as in gtk_widget_set_opacity.
        let value = (value.clamp(0.0, 1.0) * WIDGET_OPACITY_CHANNEL_MAX).round() as u8;
        if self.inner.frame.opacity.replace(value) == value {
            return Ok(());
        }
        let result = self.refresh_css_opacity();
        self.notify_property("opacity");
        result.map(|_| ()).map_err(|error| {
            self.inner.styling.error.replace(Some(error));
            WidgetError::HierarchyUnavailable
        })
    }

    // Requested opacity is independent of CSS; the combined byte changes only after resolving the
    // CSS number, and colors are not premultiplied separately.
    pub fn get_effective_opacity(&self) -> f64 {
        f64::from(self.inner.frame.effective_alpha.get()) / WIDGET_OPACITY_CHANNEL_MAX
    }

    pub(super) fn commit_effective_opacity(&self, css_opacity: f64) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !css_opacity.is_finite() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let alpha =
            (f64::from(self.inner.frame.opacity.get()) * css_opacity.clamp(0.0, 1.0)).round() as u8;
        let changed = self.inner.frame.effective_alpha.replace(alpha) != alpha;
        if changed && self.get_realized() {
            self.queue_native_opacity();
            self.queue_draw()?;
        }
        Ok(changed)
    }

    pub(super) fn refresh_css_opacity(&self) -> Result<bool, WidgetStyleError> {
        let style = self.get_style_context()?;
        let opacity = if style.may_use_css_opacity() {
            style.capture()?.opacity()
        } else {
            1.0
        };
        Ok(self.commit_effective_opacity(opacity)?)
    }

    pub fn set_redraw_on_allocate(&self, value: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.inner.frame.redraw_on_allocate.set(value);
        Ok(())
    }

    pub fn get_state_flags(&self) -> WidgetStateFlags {
        self.inner.frame.flags.get()
    }

    pub fn get_state(&self) -> WidgetLegacyState {
        Self::legacy_state(self.get_state_flags())
    }

    fn legacy_state(flags: WidgetStateFlags) -> WidgetLegacyState {
        for (flag, state) in [
            (
                WidgetStateFlags::INSENSITIVE,
                WidgetLegacyState::Insensitive,
            ),
            (WidgetStateFlags::ACTIVE, WidgetLegacyState::Active),
            (WidgetStateFlags::SELECTED, WidgetLegacyState::Selected),
            (WidgetStateFlags::PRELIGHT, WidgetLegacyState::Prelight),
        ] {
            if flags.contains(flag) {
                return state;
            }
        }
        WidgetLegacyState::Normal
    }

    pub fn set_state_flags(&self, flags: WidgetStateFlags, clear: bool) -> Result<(), WidgetError> {
        let current = self.get_state_flags();
        if (!clear && current.contains(flags)) || (clear && current == flags) {
            return Ok(());
        }
        let allowed =
            WidgetStateFlags::MASK & !(WidgetStateFlags::DIR_LTR.0 | WidgetStateFlags::DIR_RTL.0);
        // Clearing unsets only the flags that are set, so a local write never walks the
        // inherited ones (a destroyed widget still takes local flags, as GTK).
        self.update_state_flags(
            flags.0 & allowed,
            if clear {
                current.0 & !flags.0 & allowed
            } else {
                0
            },
        )
    }

    pub fn unset_state_flags(&self, flags: WidgetStateFlags) -> Result<(), WidgetError> {
        if self.get_state_flags().0 & flags.0 == 0 {
            return Ok(());
        }
        self.update_state_flags(0, flags.0)
    }

    fn update_state_flags(&self, set: u32, unset: u32) -> Result<(), WidgetError> {
        let current = self.get_state_flags();
        if current.contains(WidgetStateFlags::INSENSITIVE)
            && unset & WidgetStateFlags::INSENSITIVE.0 != 0
        {
            self.set_sensitive(true)?;
        } else if !current.contains(WidgetStateFlags::INSENSITIVE)
            && set & WidgetStateFlags::INSENSITIVE.0 != 0
        {
            self.set_sensitive(false)?;
        }
        let set = set & !WidgetStateFlags::INSENSITIVE.0;
        let unset = unset & !WidgetStateFlags::INSENSITIVE.0;
        if set == 0 && unset == 0 {
            return Ok(());
        }
        let inherited = WidgetStateFlags::BACKDROP.0;
        if (set | unset) & inherited == 0 {
            return self.update_local_state_flags(self.get_state_flags(), set, unset);
        }
        self.ensure_live()?;
        self.propagate_state_flags(set, unset)
    }

    // Local flags cannot change descendant flags. Retained objects therefore use
    // the same real state/class/signals without traversing retired child bodies.
    pub(super) fn update_local_state_flags(
        &self,
        previous: WidgetStateFlags,
        set: u32,
        unset: u32,
    ) -> Result<(), WidgetError> {
        self.inner.frame.flags.set(WidgetStateFlags(
            (self.inner.frame.flags.get().0 | set) & !unset,
        ));
        self.publish_state_flags_with_retained(previous, true)
    }

    pub fn set_state(&self, state: WidgetLegacyState) -> Result<(), WidgetError> {
        let flag = match state {
            WidgetLegacyState::Normal => WidgetStateFlags::NORMAL,
            WidgetLegacyState::Active => WidgetStateFlags::ACTIVE,
            WidgetLegacyState::Prelight => WidgetStateFlags::PRELIGHT,
            WidgetLegacyState::Selected => WidgetStateFlags::SELECTED,
            WidgetLegacyState::Insensitive => WidgetStateFlags::INSENSITIVE,
            WidgetLegacyState::Inconsistent => WidgetStateFlags::INCONSISTENT,
            WidgetLegacyState::Focused => WidgetStateFlags::FOCUSED,
        };
        self.ensure_live()?;
        if self.get_state() == state {
            return Ok(());
        }
        let legacy = WidgetStateFlags::ACTIVE.0
            | WidgetStateFlags::PRELIGHT.0
            | WidgetStateFlags::SELECTED.0
            | WidgetStateFlags::INSENSITIVE.0
            | WidgetStateFlags::INCONSISTENT.0
            | WidgetStateFlags::FOCUSED.0;
        self.update_state_flags(flag.0, legacy & !flag.0)
    }

    /// Pre-order walk of this widget and every descendant reachable through owning bodies.
    pub(super) fn subtree(&self) -> Result<Vec<WidgetSubtreeNode>, WidgetError> {
        self.subtree_filtered(|_, _| Ok(true))
    }

    // The filter sees each node and its parent index; false skips that node's children.
    pub(super) fn subtree_filtered(
        &self,
        mut descend: impl FnMut(&WidgetState, Option<usize>) -> Result<bool, WidgetError>,
    ) -> Result<Vec<WidgetSubtreeNode>, WidgetError> {
        let mut nodes = Vec::new();
        let mut pending = vec![(self.clone(), None)];
        while let Some((widget, parent)) = pending.pop() {
            widget.ensure_live()?;
            let index = nodes.len();
            nodes.push(WidgetSubtreeNode {
                widget: widget.clone(),
                parent,
            });
            if !descend(&widget, parent)? {
                continue;
            }
            let Some(body) = widget.capture_owned_body()? else {
                continue;
            };
            let children = body
                .all_children()
                .map_err(|_| WidgetError::HierarchyUnavailable)?;
            for child in children.iter().rev() {
                pending.push((child.widget_state(), Some(index)));
            }
        }
        Ok(nodes)
    }

    /// GtkContainer map below a windowless (offscreen) toplevel: in pre-order, shown widgets
    /// under a mapped parent map through gtk_widget_map (realizing first), others unmap.
    pub(crate) async fn sync_raster_descendants(&self) -> Result<(), super::WidgetNativeError> {
        let nodes = self.subtree()?;
        for node in nodes.iter().skip(1) {
            let widget = &node.widget;
            if widget.is_destroyed() {
                continue;
            }
            let parent_mapped = node
                .parent
                .is_some_and(|parent| nodes[parent].widget.get_mapped());
            let map = parent_mapped && widget.is_visible() && widget.is_child_visible();
            if map && !widget.get_mapped() {
                widget.map().await?;
            } else if !map && widget.get_mapped() {
                widget.unmap().await?;
            }
        }
        Ok(())
    }

    pub(super) fn propagate_state_flags(&self, set: u32, unset: u32) -> Result<(), WidgetError> {
        let nodes = self.subtree()?;
        self.propagate_state(&nodes, set, unset)
    }

    // Only source INSENSITIVE/BACKDROP masks reach descendants and local false sensitivity cannot
    // be overridden; descendants of an unchanged widget are skipped.
    fn propagate_state(
        &self,
        nodes: &[WidgetSubtreeNode],
        set: u32,
        unset: u32,
    ) -> Result<(), WidgetError> {
        let insensitive = WidgetStateFlags::INSENSITIVE;
        let mut crossings = crate::event_controller::PolicyCrossingState::new(false);
        let mut changed: Vec<bool> = Vec::with_capacity(nodes.len());
        for node in nodes {
            if node.parent.is_some_and(|parent| !changed[parent]) {
                changed.push(false);
                continue;
            }
            let widget = &node.widget;
            widget.ensure_live()?;
            let previous = widget.get_state_flags();
            let mask = if node.parent.is_some() {
                WIDGET_PROPAGATED_STATE_MASK
            } else {
                WidgetStateFlags::MASK
            };
            let mut flags = (previous.0 | (set & mask)) & !(unset & mask);
            if !widget.is_sensitive() {
                flags |= insensitive.0;
            }
            widget.inner.frame.flags.set(WidgetStateFlags(flags));
            if widget.get_state_flags().contains(insensitive) && widget.is_focus() {
                if let Some(window) = widget.containing_window()? {
                    window
                        .set_focus(None)
                        .map_err(|_| WidgetError::HierarchyUnavailable)?;
                }
            }
            let current = widget.get_state_flags();
            widget.publish_state_flags(previous)?;
            changed.push(previous != current);
            if previous == current {
                continue;
            }
            if current.contains(insensitive) {
                if let Ok(Some(group)) = widget.input_window_group() {
                    group.retire_unavailable_ordinary_grabs();
                }
            }
            if previous.contains(insensitive) != current.contains(insensitive) {
                let sensitive = !current.contains(insensitive);
                let _ = crossings.notify_sensitivity(widget, sensitive, || {
                    widget.is_effectively_sensitive() == sensitive
                });
            }
            if current.contains(insensitive) {
                for controller in widget.event_controllers() {
                    let _ = controller.reset();
                }
            }
        }
        Ok(())
    }

    fn publish_state_flags(&self, previous: WidgetStateFlags) -> Result<(), WidgetError> {
        self.publish_state_flags_with_retained(previous, false)
    }

    pub(super) fn publish_state_flags_with_retained(
        &self,
        previous: WidgetStateFlags,
        retained: bool,
    ) -> Result<(), WidgetError> {
        let current = self.get_state_flags();
        if current == previous {
            return Ok(());
        }
        // A window going inactive flags every widget in it. That alone changes no
        // pixel: where the theme styles :backdrop, the style update queues the draw.
        let backdrop_only = previous.0 ^ current.0 == WidgetStateFlags::BACKDROP.0;
        if !self.is_destroyed() && !backdrop_only {
            match self.queue_draw() {
                // Retained focus/default cleanup still delivers state signals
                // when the old root can no longer accept a frame participant.
                Err(WidgetError::Destroyed) if retained => (),
                result => result?,
            }
        }
        let context = self.inner.styling.context.borrow().clone();
        if let Some(context) = context {
            match crate::widget_path::WidgetPathState::from_bits(current.bits()) {
                Ok(flags) => context.set_state_flags(flags),
                Err(error) => {
                    *self.inner.styling.error.borrow_mut() = Some(WidgetStyleError::from(error));
                }
            }
        }
        let before = Self::legacy_state(previous);
        let after = Self::legacy_state(current);
        let legacy = PropertyChange {
            previous: before,
            current: after,
        };
        if retained || !self.is_destroyed() {
            self.inner.class.state_changed(self, before);
            self.inner.frame.state_changed.emit(&legacy);
            if retained || !self.is_destroyed() {
                self.inner.frame.state_changed_after.emit(&legacy);
            }
        }
        if self.is_destroyed() && !retained {
            return Ok(());
        }
        let event = WidgetStateFlagsChange {
            widget: self.clone(),
            previous,
            current,
        };
        self.inner.class.state_flags_changed(&event);
        self.inner.frame.flags_changed.emit(&event);
        if retained || !self.is_destroyed() {
            self.inner.frame.flags_changed_after.emit(&event);
        }
        Ok(())
    }

    pub fn connect_state_flags_changed(
        &self,
        callback: impl Fn(&WidgetStateFlagsChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.flags_changed.connect(callback))
    }

    pub fn disconnect_state_flags_changed(&self, handler: HandlerId) -> bool {
        self.inner.frame.flags_changed.disconnect(handler)
            || self.inner.frame.flags_changed_after.disconnect(handler)
    }

    pub fn connect_state_changed(
        &self,
        callback: impl Fn(&PropertyChange<WidgetLegacyState>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.state_changed.connect(callback))
    }

    pub fn connect_state_changed_after(
        &self,
        callback: impl Fn(&PropertyChange<WidgetLegacyState>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.state_changed_after.connect(callback))
    }

    pub fn connect_state_flags_changed_after(
        &self,
        callback: impl Fn(&WidgetStateFlagsChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.frame.flags_changed_after.connect(callback))
    }
}

fn cancel_native_task(task: Option<WidgetNativeTask>) -> bool {
    task.is_some_and(|task| {
        task.context
            .upgrade()
            .is_some_and(|context| context.cancel(task.id))
    })
}

// Effective alpha goes through a complete widget group or a native toplevel hint. Server
// acceptance of a hint is not compositor transparency.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WidgetOpacityRoute {
    Group,
    NativeHint,
}

#[derive(Debug)]
pub enum WidgetOpacityError {
    Widget(WidgetError),
    Style(WidgetStyleError),
    Native(WidgetNativeError),
    MissingScreen,
    /// The native screen no longer lists the window's visual.
    Stale,
}

impl std::fmt::Display for WidgetOpacityError {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "widget opacity: {self:?}")
    }
}

impl std::error::Error for WidgetOpacityError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Style(error) => Some(error),
            Self::Native(error) => Some(error),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) struct WidgetOpacityState {
    pub(super) task: RefCell<Option<WidgetNativeTask>>,
    // The route chosen for one native window and the alpha last applied through it.
    route: RefCell<
        Option<(
            crate::gdk_window::WeakGdkWindow,
            WidgetOpacityRoute,
            Option<u8>,
        )>,
    >,
    hint_owner: RefCell<Option<crate::gdk_window::WeakGdkWindow>>,
}

impl WidgetOpacityState {
    pub(super) fn retire(&self) -> bool {
        cancel_native_task(self.task.borrow_mut().take())
    }

    pub(super) fn reset(&self) {
        self.route.borrow_mut().take();
        self.retire();
    }
}

impl Drop for WidgetOpacityState {
    fn drop(&mut self) {
        cancel_native_task(self.task.get_mut().take());
    }
}

impl WidgetState {
    pub fn cancel_native_opacity(&self) -> bool {
        self.inner.frame.opacity_native.retire()
    }

    pub fn set_native_work_context(
        &self,
        context: Option<&crate::context::MainContext>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.inner
            .navigation
            .native_context
            .replace(context.map(crate::context::MainContext::downgrade));
        for node in self.subtree()? {
            node.widget.queue_native_opacity();
        }
        Ok(())
    }

    pub(crate) fn native_work_context(
        &self,
    ) -> Result<Option<crate::context::MainContext>, WidgetError> {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            if let Some(context) = widget.inner.navigation.native_context.borrow().clone() {
                return Ok(context.upgrade());
            }
            current = widget.checked_container_parent()?;
        }
        if let Some(runtime) = self.current_event_runtime()? {
            return Ok(Some(runtime.context()));
        }
        Ok(self
            .containing_window()?
            .as_ref()
            .and_then(crate::window::Window::widget_work_context))
    }

    // The cached route for the current native window of a realized toplevel, with the alpha it
    // last applied.
    fn cached_opacity_route(&self) -> Option<(WidgetOpacityRoute, Option<u8>)> {
        if self.is_destroyed() || !self.get_realized() || !self.is_toplevel() {
            return None;
        }
        let window = self.get_window()?;
        let cached = self.inner.frame.opacity_native.route.borrow();
        let (owner, route, alpha) = cached.as_ref()?;
        let owner = owner.upgrade()?;
        (!owner.is_destroyed() && window.shares_object_with(&owner)).then_some((*route, *alpha))
    }

    pub async fn synchronize_native_opacity(&self) -> Result<(), WidgetOpacityError> {
        self.refresh_css_opacity()
            .map_err(WidgetOpacityError::Style)?;
        self.apply_native_opacity().await
    }

    pub(super) fn queue_native_opacity(&self) {
        let alpha = self.inner.frame.effective_alpha.get();
        if self.is_destroyed()
            || !self.get_realized()
            || !self.is_toplevel()
            || self
                .cached_opacity_route()
                .is_some_and(|(_, applied)| applied == Some(alpha))
        {
            return;
        }
        self.inner.frame.opacity_native.retire();
        let Ok(Some(context)) = self.native_work_context() else {
            return;
        };
        let weak = self.downgrade();
        let id = context.spawn_local(async move {
            if let Some(widget) = weak.upgrade() {
                let _ = widget.apply_native_opacity().await;
            }
        });
        self.inner
            .frame
            .opacity_native
            .task
            .replace(Some(WidgetNativeTask {
                context: context.downgrade(),
                id,
            }));
    }

    // Group routing keeps the window opaque and composites the alpha; otherwise the native
    // window receives an opacity hint, which is reset when the route returns to opaque.
    async fn apply_native_opacity(&self) -> Result<(), WidgetOpacityError> {
        self.ensure_live().map_err(WidgetOpacityError::Widget)?;
        if !self.get_realized() || !self.is_toplevel() {
            return Ok(());
        }
        let alpha = self.inner.frame.effective_alpha.get();
        let window = self.get_window().ok_or(WidgetOpacityError::Widget(
            WidgetError::HierarchyUnavailable,
        ))?;
        let state = &self.inner.frame.opacity_native;
        let owns_hint = state
            .hint_owner
            .borrow()
            .as_ref()
            .is_some_and(|owner| owner.shares_state_with(&window.downgrade()));
        // An opaque window without a hint needs no route: GTK leaves it untouched, and an
        // InputOnly window (GtkInvisible) has no visual to inspect.
        if alpha == u8::MAX && !owns_hint {
            return Ok(());
        }
        let route = match self.cached_opacity_route() {
            Some((route, _)) => route,
            None => self.choose_opacity_route(&window).await?,
        };
        state.route.replace(Some((window.downgrade(), route, None)));
        let value = match route {
            WidgetOpacityRoute::Group => u8::MAX,
            WidgetOpacityRoute::NativeHint => alpha,
        };
        if value != u8::MAX || owns_hint {
            window
                .set_opacity(f64::from(value) / WIDGET_OPACITY_CHANNEL_MAX)
                .await
                .map_err(|error| WidgetOpacityError::Native(error.into()))?;
            state
                .hint_owner
                .replace((value != u8::MAX).then(|| window.downgrade()));
        }
        state
            .route
            .replace(Some((window.downgrade(), route, Some(alpha))));
        Ok(())
    }

    // An RGBA visual on the window's screen composites a widget group; other visuals need a hint.
    async fn choose_opacity_route(
        &self,
        window: &crate::gdk_window::GdkWindow,
    ) -> Result<WidgetOpacityRoute, WidgetOpacityError> {
        let native =
            |error: crate::gdk_window::GdkWindowError| WidgetOpacityError::Native(error.into());
        let native_screen = window.get_screen().await.map_err(native)?;
        let visual = window.get_visual().await.map_err(native)?;
        let screen = match self
            .bound_native_screen()
            .map_err(WidgetOpacityError::Native)?
        {
            Some(screen) => screen,
            None => window
                .native_display()
                .native_desktop()
                .and_then(|display| {
                    (0..display.get_n_screens())
                        .filter_map(|index| display.get_screen(index))
                        .find(|screen| screen.get_root_window().id() == native_screen.root)
                })
                .ok_or(WidgetOpacityError::MissingScreen)?,
        };
        if screen.get_display() != window.get_display()
            || screen.get_root_window().id() != native_screen.root
            || !screen
                .list_visuals()
                .iter()
                .any(|candidate| candidate.native_description() == visual)
        {
            return Err(WidgetOpacityError::Stale);
        }
        Ok(
            if screen
                .get_rgba_visual()
                .is_some_and(|rgba| rgba.native_description() == visual)
            {
                WidgetOpacityRoute::Group
            } else {
                WidgetOpacityRoute::NativeHint
            },
        )
    }

    pub(super) fn drawing_effective_opacity(&self, native: bool) -> Result<f64, WidgetClassError> {
        match self.cached_opacity_route().map(|(route, _)| route) {
            Some(WidgetOpacityRoute::NativeHint) => Ok(1.0),
            None if native
                && self.is_toplevel()
                && self.get_realized()
                && self.inner.frame.effective_alpha.get() != u8::MAX =>
            {
                Err(WidgetClassError::StaleOperation)
            }
            _ => Ok(self.get_effective_opacity()),
        }
    }
}

// Visibility setters map/unmap synchronously (bounded, native.rs) and cannot fail as in GTK;
// the last native failure is retained here.
#[derive(Default)]
pub(super) struct WidgetChildVisibilityState {
    error: RefCell<Option<WidgetNativeError>>,
}

impl WidgetChildVisibilityState {
    pub(super) fn retire(&self) {
        self.error.borrow_mut().take();
    }
}

impl WidgetState {
    /// The native failure of the last synchronous map or unmap run by show, hide, set_visible
    /// or set_child_visible (a timeout has already forced the subtree unrealized).
    pub fn take_visibility_error(&self) -> Option<WidgetNativeError> {
        self.inner.child_visibility.error.borrow_mut().take()
    }

    fn reconcile_child_visibility(&self) {
        self.reconcile_visibility(false);
    }

    // gtk_widget_real_show/real_hide/set_child_visible: hidden children lose focus/default; under
    // a realized parent the child maps at once iff the parent is mapped and both flags hold.
    fn reconcile_visibility(&self, visibility_changed: bool) {
        if self.is_destroyed() || self.is_toplevel() {
            return;
        }
        if !visibility_changed
            && !self.is_child_visible()
            && self.clear_window_focus_and_default().is_err()
        {
            return;
        }
        let Ok(parent) = self.checked_container_parent() else {
            return;
        };
        let target = if visibility_changed && !self.is_visible() && self.get_mapped() {
            Some(false)
        } else {
            parent
                .filter(WidgetState::get_realized)
                .map(|parent| parent.get_mapped() && self.is_child_visible() && self.is_visible())
        };
        let Some(map) = target.filter(|target| *target != self.get_mapped()) else {
            return;
        };
        if let Err(error) = self.finish_mapping(map) {
            self.inner.child_visibility.error.replace(Some(error));
        }
    }
}
