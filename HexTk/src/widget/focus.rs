//! Module: hex_toolkit::widget::focus
//! Purpose: WidgetState focus, default, keyboard navigation, activation and mnemonics.
//! Created: 2026-10-05
//! Architecture: Navigation signals live in WidgetInner; focus and default selection go
//! through the containing Window, and mnemonic targets connect to the label module.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

/// The GTK type whose focus class handler is gtk_container_focus.
const CONTAINER_TYPE_NAME: &str = "GtkContainer";

fn unavailable<E>(_: E) -> WidgetError {
    WidgetError::HierarchyUnavailable
}

fn container_error(error: crate::container::ContainerError) -> WidgetError {
    match error {
        crate::container::ContainerError::Widget(error) => error,
        _ => WidgetError::HierarchyUnavailable,
    }
}

fn activation_error(error: crate::widget_object::WidgetActivationError) -> WidgetError {
    match error {
        crate::widget_object::WidgetActivationError::Widget(error) => error,
        _ => WidgetError::HierarchyUnavailable,
    }
}

// Delivers a boolean signal to a captured membership; true from a handler stops delivery.
fn emit_handled_in<T>(
    signal: &Signal<T, bool>,
    value: &T,
    ids: &[HandlerId],
    interrupted: impl FnMut() -> bool,
) -> bool {
    let mut handled = false;
    signal.emit_in(
        value,
        ids,
        |_, result| {
            handled = result;
            result
        },
        interrupted,
    );
    handled
}

#[derive(Clone)]
pub(super) struct WidgetMnemonicMember {
    id: OwnerId,
    target: WeakWidgetState,
}

#[derive(Clone, Copy)]
pub(super) struct WidgetMnemonicAdmission {
    key: u32,
    id: OwnerId,
}

impl WidgetState {
    pub(crate) fn attached_label(&self) -> Option<Label> {
        self.inner
            .label_body
            .borrow()
            .clone()
            .and_then(|label| label.upgrade())
    }

    pub(crate) fn synchronize_mnemonic_subtree(&self) -> Result<(), WidgetError> {
        for node in self.subtree()? {
            if let Some(label) = node.widget.attached_label() {
                label.synchronize_mnemonic_registration()?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_label_mnemonics_visible(
        &self,
        visible: bool,
        source_current: &dyn Fn() -> bool,
    ) -> Result<(), WidgetError> {
        for node in self.subtree()? {
            if !source_current() {
                return Err(WidgetError::HierarchyUnavailable);
            }
            if let Some(label) = node.widget.attached_label() {
                label.set_mnemonics_visible(visible)?;
            }
        }
        Ok(())
    }
}

impl WidgetState {
    /// Refuses activation when self or a concrete ancestor is destroyed, concealed, hidden or
    /// insensitive (nearest first); broken ancestry is an error. No callbacks.
    pub fn ensure_interactive(&self) -> Result<(), WidgetError> {
        self.check_ancestry(true, true)
    }

    pub fn focus_on_click(&self) -> bool {
        self.inner.focus_on_click.get()
    }

    /// Changed-only notification retains its committed boolean under reentry. Neither grabs focus
    /// nor changes layout; input consumers decide whether the widget takes focus.
    pub fn set_focus_on_click(&self, focus_on_click: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.inner.focus_on_click.replace(focus_on_click);
        if previous != focus_on_click {
            self.inner
                .changed
                .emit(&WidgetChange::FocusOnClick(PropertyChange {
                    previous,
                    current: focus_on_click,
                }));
        }
        Ok(())
    }

    /// This filtered observer shares the base changed registry. Weak self-captures
    /// avoid cycles; its handle may also be disconnected with disconnect_changed.
    pub fn connect_focus_on_click_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_changed(move |change| {
            if let WidgetChange::FocusOnClick(change) = change {
                callback(change);
            }
        })
    }

    pub fn disconnect_focus_on_click_changed(&self, id: HandlerId) -> bool {
        self.disconnect_changed(id)
    }

    pub fn can_default(&self) -> bool {
        self.inner.can_default.get()
    }

    pub fn receives_default(&self) -> bool {
        self.inner.receives_default.get()
    }

    /// These selectors commit before changed-only callbacks. Permission does not remove a selected
    /// default (Window resolves precedence); neither implies focus or native state.
    pub fn set_can_default(&self, allowed: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.inner.can_default.replace(allowed);
        if previous != allowed {
            self.queue_resize()?;
            self.inner
                .changed
                .emit(&WidgetChange::CanDefault(PropertyChange {
                    previous,
                    current: allowed,
                }));
        }
        Ok(())
    }

    pub fn set_receives_default(&self, receives: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let previous = self.inner.receives_default.replace(receives);
        if previous != receives {
            self.inner
                .changed
                .emit(&WidgetChange::ReceivesDefault(PropertyChange {
                    previous,
                    current: receives,
                }));
        }
        Ok(())
    }

    pub fn connect_can_default_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_changed(move |change| {
            if let WidgetChange::CanDefault(change) = change {
                callback(change);
            }
        })
    }

    pub fn disconnect_can_default_changed(&self, id: HandlerId) -> bool {
        self.disconnect_changed(id)
    }

    pub fn connect_receives_default_changed(
        &self,
        callback: impl Fn(&PropertyChange<bool>) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_changed(move |change| {
            if let WidgetChange::ReceivesDefault(change) = change {
                callback(change);
            }
        })
    }

    pub fn disconnect_receives_default_changed(&self, id: HandlerId) -> bool {
        self.disconnect_changed(id)
    }
}

impl WidgetState {
    pub fn can_focus(&self) -> bool {
        self.inner.can_focus.get()
    }

    /// A change queues a resize and notifies can-focus; a resize failure is returned after it.
    pub fn set_can_focus(&self, value: bool) -> Result<(), WidgetError> {
        if self.inner.can_focus.replace(value) == value {
            return Ok(());
        }
        let resized = self.queue_resize();
        self.notify_property("can-focus");
        resized
    }

    pub(crate) fn notify_focus_selection(&self) {
        self.notify_property("is-focus");
    }

    pub(super) fn notify_keyboard_tooltip_focus(&self, in_: bool) {
        let result = self.tooltip_service().and_then(|service| match service {
            Some(service) if in_ => service.focus_in(self),
            Some(service) => {
                service.focus_out(self);
                Ok(())
            }
            None => Ok(()),
        });
        if let Err(error) = result {
            drop(self.inner.navigation.tooltip_error.replace(Some(error)));
        }
    }

    // Window callers cannot act on a style failure; the default flag is committed first.
    pub(crate) fn set_default_state(&self, value: bool) {
        self.inner.has_default.set(value);
        let context = match self.retained_style_context() {
            Some(context) => Some(context),
            None => match self.ensure_ancestry_live() {
                Ok(()) => self.get_style_context().ok(),
                Err(WidgetError::Destroyed) => self.retained_default_style_context().ok(),
                Err(_) => None,
            },
        };
        if let Some(context) = context {
            if value {
                let _ = context.add_class(WIDGET_DEFAULT_STYLE_CLASS);
            } else {
                context.remove_class(WIDGET_DEFAULT_STYLE_CLASS);
            }
        }
    }

    pub fn has_focus(&self) -> bool {
        self.inner.has_focus.get()
    }

    pub fn has_visible_focus(&self) -> Result<bool, WidgetError> {
        if !self.has_focus() {
            return Ok(false);
        }
        self.ensure_live()?;
        Ok(self
            .containing_window()?
            .is_none_or(|window| window.get_focus_visible()))
    }

    /// Returns whether the focus event was handled; a non-focus event is refused as handled.
    pub fn send_focus_change(&self, event: &GdkEvent, target: bool) -> bool {
        self.send_focus_change_with_target(event, &|| target)
    }

    pub(crate) fn send_window_focus_change(&self, event: &GdkEvent) -> bool {
        self.send_focus_change_with_target(event, &|| {
            event
                .get_native_window_owner()
                .and_then(|window| window.get_user_data())
                .and_then(|data| {
                    data.downcast_ref::<WeakWidgetState>()
                        .and_then(WeakWidgetState::upgrade)
                })
                .is_some_and(|owner| owner.shares_state_with(self))
        })
    }

    fn send_focus_change_with_target(&self, event: &GdkEvent, target: &dyn Fn() -> bool) -> bool {
        let (GdkEventType::FocusChange, GdkEventPayload::Focus { in_ }) =
            (event.get_event_type(), event.payload())
        else {
            // gtk_widget_send_focus_change refuses any other event type with FALSE.
            return false;
        };
        let previous = self.get_state_flags();
        self.inner.has_focus.set(*in_);
        let flags = self.inner.frame.flags.get().bits();
        let focused = WidgetStateFlags::FOCUSED.bits();
        self.inner.frame.flags.set(WidgetStateFlags(if *in_ {
            flags | focused
        } else {
            flags & !focused
        }));
        let handled = self
            .publish_state_flags_with_retained(previous, true)
            .is_err()
            || self.emit_event(event, target());
        self.notify_property("has-focus");
        handled
    }

    pub fn is_focus(&self) -> bool {
        self.containing_window()
            .ok()
            .flatten()
            .and_then(|window| window.get_focus())
            .is_some_and(|object| object.widget_state().shares_state_with(self))
    }

    pub fn has_default(&self) -> bool {
        self.inner.has_default.get()
    }

    /// Run-last grab-focus: ordinary handlers, the class unless stopped, then after handlers.
    pub fn grab_focus(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !self.is_effectively_sensitive() {
            return Ok(false);
        }
        let normal_ids = self.inner.grab_focus.snapshot_ids();
        let after_ids = self.inner.grab_focus_after.snapshot_ids();
        let stopped = Rc::new(Cell::new(false));
        self.inner
            .grab_focus_active
            .borrow_mut()
            .push(stopped.clone());
        let interrupted = || stopped.get();
        self.inner
            .grab_focus
            .emit_in(self, &normal_ids, |_, ()| false, interrupted);
        let result = if stopped.get() {
            Ok(false)
        } else {
            self.inner.class.grab_focus(self)
        };
        if !stopped.get() {
            self.inner
                .grab_focus_after
                .emit_in(self, &after_ids, |_, ()| false, interrupted);
        }
        self.inner.grab_focus_active.borrow_mut().pop();
        if !self.is_destroyed() {
            self.emit_lifecycle(WidgetLifecycleKind::GrabFocus, true);
        }
        self.notify_property("has-focus");
        result
    }

    pub fn connect_grab_focus(
        &self,
        after: bool,
        callback: impl Fn(&WidgetState) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        let signal = if after {
            &self.inner.grab_focus_after
        } else {
            &self.inner.grab_focus
        };
        self.connect_live(signal, callback)
    }

    pub fn disconnect_grab_focus(&self, id: HandlerId) -> bool {
        self.inner.grab_focus.disconnect(id) || self.inner.grab_focus_after.disconnect(id)
    }

    pub fn set_grab_focus_handler_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.inner.grab_focus.set_blocked(id, blocked)
            || self.inner.grab_focus_after.set_blocked(id, blocked)
    }

    pub fn stop_grab_focus(&self) -> bool {
        let active = self.inner.grab_focus_active.borrow().last().cloned();
        active.map(|active| active.set(true)).is_some()
    }

    // This widget first, then each container parent up to the root.
    fn focus_ancestry(&self) -> Result<Vec<WidgetState>, WidgetError> {
        let mut path = Vec::new();
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            current = widget.checked_container_parent()?;
            path.push(widget);
        }
        Ok(path)
    }

    // Records child as this container's remembered focus child: the Paned or Container slot, or
    // the widget's own slot, which reveals the child through the focus adjustments.
    fn set_remembered_focus_child(&self, child: Option<&WidgetState>) -> Result<(), WidgetError> {
        if let Some(pane) = self.paned_style_owner() {
            return pane.set_focus_child(child).map_err(unavailable);
        }
        let Some(container) = self.tagged_container() else {
            let navigation = &self.inner.navigation;
            let previous = navigation
                .focus_child
                .replace(child.map(WidgetState::downgrade));
            drop(previous);
            let Some(child) = child else {
                return Ok(());
            };
            let (horizontal, vertical) = {
                let adjustments = navigation.focus_adjustments.borrow();
                (adjustments.horizontal.clone(), adjustments.vertical.clone())
            };
            return crate::container::reveal_focus_child(child, horizontal, vertical)
                .map_err(container_error);
        };
        let object = match child {
            None => None,
            Some(child) => {
                let body = self
                    .capture_owned_body()?
                    .ok_or(WidgetError::HierarchyUnavailable)?;
                let children = body.all_children().map_err(unavailable)?;
                let object = children
                    .iter()
                    .find(|object| object.widget_state().shares_state_with(child))
                    .cloned();
                Some(object.ok_or(WidgetError::HierarchyUnavailable)?)
            }
        };
        container
            .set_focus_child(object.as_ref())
            .map_err(unavailable)
    }

    /// Default grab-focus: remembers the focus chain in every ancestor, then selects this widget
    /// in its Window. Unrooted hierarchies only update the remembered chain.
    pub fn grab_focus_default(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !self.can_focus() {
            return Ok(false);
        }
        let path = self.focus_ancestry()?;
        let window = self.containing_window()?;
        if let Some(window) = &window {
            if let Some(previous) = window.get_focus() {
                let previous_widget = previous.widget_state();
                if previous_widget.shares_state_with(self) {
                    if !self.has_focus() {
                        window
                            .set_focus_from_widget(Some(&previous))
                            .map_err(unavailable)?;
                    }
                    return Ok(self.is_focus());
                }
                // Clear the old chain up to and including the common ancestor.
                let previous_path = previous_widget.focus_ancestry()?;
                let common = previous_path
                    .iter()
                    .position(|old| path.iter().any(|new| new.shares_state_with(old)))
                    .ok_or(WidgetError::HierarchyUnavailable)?;
                for widget in &previous_path[1..=common] {
                    widget.set_remembered_focus_child(None)?;
                }
            }
        } else if let [_, .., root] = path.as_slice() {
            for node in root.subtree()?.iter().skip(1) {
                node.widget.set_remembered_focus_child(None)?;
            }
        }
        for pair in path.windows(2) {
            pair[1].set_remembered_focus_child(Some(&pair[0]))?;
        }
        let Some(window) = window else {
            return Ok(false);
        };
        let Some(object) = window.find_owned_widget(self).map_err(unavailable)? else {
            return Ok(false);
        };
        window
            .set_focus_from_widget(Some(&object))
            .map_err(unavailable)?;
        Ok(self.is_focus())
    }

    /// The boolean reads the final highlight flag; a focused receives-default
    /// widget can leave it false even when this widget was successfully selected.
    pub fn grab_default(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !self.can_default() {
            return Ok(false);
        }
        let Some(window) = self.containing_window()? else {
            return Ok(false);
        };
        let object = self.capture_owning_body()?;
        window
            .set_default_widget(Some(&object))
            .map_err(|error| match error {
                crate::window::WindowError::Widget(error) => error,
                _ => WidgetError::HierarchyUnavailable,
            })?;
        Ok(self.has_default())
    }
}

impl WidgetState {
    pub fn add_mnemonic_label(&self, label: &Label) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        label.widget().ensure_live()?;
        // GTK keeps a plain list: adding a label twice lists it twice.
        let mut labels = self.inner.mnemonic_labels.borrow_mut();
        labels.retain(|label| label.inner.strong_count() != 0);
        labels.push(label.downgrade());
        Ok(true)
    }

    /// Removes one listing of the label (g_slist_remove); false when it is not listed.
    pub fn remove_mnemonic_label(&self, label: &Label) -> bool {
        let mut labels = self.inner.mnemonic_labels.borrow_mut();
        labels.retain(|candidate| candidate.inner.strong_count() != 0);
        let position = labels.iter().position(|candidate| {
            candidate
                .upgrade()
                .is_some_and(|candidate| candidate.widget().shares_state_with(label.widget()))
        });
        position.map(|position| labels.remove(position)).is_some()
    }

    pub fn list_mnemonic_labels(&self) -> Vec<Label> {
        self.inner
            .mnemonic_labels
            .borrow()
            .iter()
            .filter_map(WeakLabel::upgrade)
            .collect()
    }
}

pub type WidgetActivationCallback = dyn Fn() -> Result<bool, WidgetError>;

impl WidgetState {
    /// Overrides the base activation channel; clearing leaves the body's declared class action
    /// available.
    pub fn set_activation_callback(
        &self,
        callback: Option<Rc<WidgetActivationCallback>>,
    ) -> Result<(), WidgetError> {
        self.replace_activation_callback(callback, false)
    }

    pub(crate) fn set_class_activation_callback(
        &self,
        callback: Option<Rc<WidgetActivationCallback>>,
    ) -> Result<(), WidgetError> {
        self.replace_activation_callback(callback, true)
    }

    fn replace_activation_callback(
        &self,
        callback: Option<Rc<WidgetActivationCallback>>,
        class: bool,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.inner.activation_is_class.set(class);
        drop(self.inner.activation.replace(callback));
        Ok(())
    }

    /// Emits the declared activation channel and returns whether one accepted it: an application
    /// callback wins, then the body's class signal, then a class-installed callback's own answer.
    pub fn activate(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        let callback = self.inner.activation.borrow().clone();
        if let Some(callback) = callback
            .as_ref()
            .filter(|_| !self.inner.activation_is_class.get())
        {
            callback()?;
            return Ok(true);
        }
        if let Some(body) = self.capture_container_body()? {
            if body.emit_activation().map_err(activation_error)?.is_some() {
                return Ok(true);
            }
        }
        callback.map_or(Ok(false), |callback| callback())
    }

    pub fn has_activation_signal(&self) -> Result<bool, WidgetError> {
        self.activation_signal_name().map(|signal| signal.is_some())
    }

    pub(super) fn activation_signal_name(&self) -> Result<Option<&'static str>, WidgetError> {
        let callback = self.inner.activation.borrow().is_some();
        let signal = match self.capture_container_body()? {
            Some(body) => body.activation_signal().map_err(activation_error)?,
            None => None,
        };
        Ok(signal.or(callback.then_some("activate")))
    }

    /// gtk_widget_mnemonic_activate: an insensitive widget reports the mnemonic as handled
    /// without emitting mnemonic-activate.
    pub fn mnemonic_activate(&self, group_cycling: bool) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        // gtk_widget_mnemonic_activate checks sensitivity only, not visibility.
        if !self.is_effectively_sensitive() {
            return Ok(true);
        }
        if self
            .inner
            .mnemonic_action
            .emit_handled(&group_cycling)
            .is_some()
        {
            return Ok(true);
        }
        self.ensure_live()?;
        self.inner.class.mnemonic_activate(self, group_cycling)
    }

    pub fn mnemonic_activate_default(&self, group_cycling: bool) -> Result<bool, WidgetError> {
        if let Some(label) = self.attached_label() {
            if let Some(target) = label.get_mnemonic_widget() {
                return target.mnemonic_activate(group_cycling);
            }
            let mut current = self.checked_container_parent()?;
            if current
                .as_ref()
                .is_some_and(|parent| parent.has_style_type("GtkNotebook"))
            {
                return Ok(false);
            }
            while let Some(parent) = current {
                parent.ensure_live()?;
                let next = parent.checked_container_parent()?;
                if parent.can_focus()
                    || !group_cycling && parent.has_activation_signal()?
                    || next
                        .as_ref()
                        .is_some_and(|next| next.has_style_type("GtkNotebook"))
                    || parent.has_style_type("GtkMenuItem")
                {
                    return parent.mnemonic_activate(group_cycling);
                }
                current = next;
            }
            self.request_error_bell().map_err(unavailable)?;
            return Ok(false);
        }
        // gtk_widget_real_mnemonic_activate activates unless cycling, else focuses a focusable
        // widget, else rings the bell; it reports the mnemonic handled in every case.
        if !group_cycling && self.has_activation_signal()? {
            self.activate()?;
        } else if self.can_focus() {
            self.grab_focus()?;
        } else if let Err(error) = self.request_error_bell() {
            *self.inner.navigation.bell_error.borrow_mut() = Some(error);
        }
        Ok(true)
    }

    pub fn connect_mnemonic_activate(
        &self,
        callback: impl Fn(&bool) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.mnemonic_action, callback)
    }

    pub fn disconnect_mnemonic_activate(&self, id: HandlerId) -> bool {
        self.inner.mnemonic_action.disconnect(id)
    }

    pub fn add_mnemonic_target(&self, key: u32, target: &WidgetState) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        target.ensure_live()?;
        let key = crate::keysym::lower_keyval(key);
        let present = self
            .inner
            .mnemonic_targets
            .borrow()
            .get(&key)
            .is_some_and(|group| {
                group
                    .iter()
                    .any(|member| member.target.inner.as_ptr() == Rc::as_ptr(&target.inner))
            });
        if present {
            return Ok(false);
        }
        self.admit_mnemonic_target(key, target)?;
        Ok(true)
    }

    pub(super) fn admit_mnemonic_target(
        &self,
        key: u32,
        target: &WidgetState,
    ) -> Result<WidgetMnemonicAdmission, WidgetError> {
        self.ensure_live()?;
        target.ensure_live()?;
        let key = crate::keysym::lower_keyval(key);
        let mut targets = self.inner.mnemonic_targets.borrow_mut();
        targets.retain(|_, group| {
            group.retain(|member| member.target.inner.strong_count() != 0);
            !group.is_empty()
        });
        let id = OwnerId::new();
        targets.entry(key).or_default().push(WidgetMnemonicMember {
            id,
            target: target.downgrade(),
        });
        Ok(WidgetMnemonicAdmission { key, id })
    }

    pub(super) fn retire_mnemonic_admission(&self, admission: WidgetMnemonicAdmission) -> bool {
        self.remove_mnemonic_members(admission.key, |member| member.id == admission.id)
    }

    pub fn remove_mnemonic_target(&self, key: u32, target: &WidgetState) -> bool {
        let key = crate::keysym::lower_keyval(key);
        self.remove_mnemonic_members(key, |member| {
            member.target.inner.as_ptr() == Rc::as_ptr(&target.inner)
        })
    }

    fn remove_mnemonic_members(
        &self,
        key: u32,
        remove: impl Fn(&WidgetMnemonicMember) -> bool,
    ) -> bool {
        let mut targets = self.inner.mnemonic_targets.borrow_mut();
        let Some(group) = targets.get_mut(&key) else {
            return false;
        };
        let before = group.len();
        group.retain(|member| !remove(member));
        let removed = group.len() != before;
        if group.is_empty() {
            targets.remove(&key);
        }
        removed
    }

    fn mnemonic_members(&self, key: u32) -> Vec<WidgetMnemonicMember> {
        self.inner
            .mnemonic_targets
            .borrow()
            .get(&crate::keysym::lower_keyval(key))
            .cloned()
            .unwrap_or_default()
    }

    pub(crate) fn has_mnemonic_target(&self, key: u32) -> bool {
        self.mnemonic_members(key).into_iter().any(|member| {
            member
                .target
                .upgrade()
                .is_some_and(|target| !target.is_destroyed())
        })
    }

    pub(crate) fn mnemonic_key_snapshot(&self) -> Result<Vec<u32>, WidgetError> {
        self.ensure_live()?;
        let mut keys: Vec<u32> = self
            .inner
            .mnemonic_targets
            .borrow()
            .keys()
            .copied()
            .collect();
        keys.retain(|key| self.has_mnemonic_target(*key));
        Ok(keys)
    }

    pub fn activate_mnemonic_target(&self, key: u32) -> Result<bool, WidgetError> {
        self.ensure_interactive()?;
        let key = crate::keysym::lower_keyval(key);
        let members = self.mnemonic_members(key);
        let mut candidates: Vec<WidgetState> = Vec::new();
        for member in &members {
            let Some(target) = member.target.upgrade() else {
                continue;
            };
            if target.ensure_interactive().is_err() || !target.get_mapped() {
                continue;
            }
            let Some(native) = target.get_window() else {
                continue;
            };
            if !native.is_logically_viewable().map_err(unavailable)? {
                continue;
            }
            if !candidates.iter().any(|old| old.shares_state_with(&target)) {
                candidates.push(target);
            }
        }
        let Some(chosen) = candidates.first() else {
            return Ok(false);
        };
        // Rotate before invoking foreign code. Admission identities prevent an
        // old snapshot from rotating a callback's replacement registration.
        {
            let mut targets = self.inner.mnemonic_targets.borrow_mut();
            let Some(group) = targets.get_mut(&key) else {
                return Ok(false);
            };
            let matches = |member: &WidgetMnemonicMember| {
                member.target.inner.as_ptr() == Rc::as_ptr(&chosen.inner)
                    && members.iter().any(|old| old.id == member.id)
            };
            if !group.iter().any(matches) {
                return Ok(false);
            }
            let (rotated, kept): (Vec<_>, Vec<_>) =
                std::mem::take(group).into_iter().partition(matches);
            *group = kept;
            group.extend(rotated);
        }
        chosen.mnemonic_activate(candidates.len() > 1)
    }
}

impl WidgetState {
    pub(super) fn prepare_mnemonic_label_link(&self) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.inner
            .mnemonic_labels
            .borrow_mut()
            .retain(|label| label.inner.strong_count() != 0);
        self.inner
            .mnemonic_target_watchers
            .borrow_mut()
            .retain(|label| label.inner.strong_count() != 0);
        Ok(())
    }

    pub(super) fn unlink_mnemonic_label(&self, identity: *const LabelInner) {
        self.inner
            .mnemonic_labels
            .borrow_mut()
            .retain(|label| label.inner.as_ptr() != identity);
        self.inner
            .mnemonic_target_watchers
            .borrow_mut()
            .retain(|label| label.inner.as_ptr() != identity);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetFocusDirection {
    TabForward,
    TabBackward,
    Up,
    Down,
    Left,
    Right,
}

impl From<crate::input::FocusDirection> for WidgetFocusDirection {
    fn from(direction: crate::input::FocusDirection) -> Self {
        match direction {
            crate::input::FocusDirection::Forward => Self::TabForward,
            crate::input::FocusDirection::Backward => Self::TabBackward,
        }
    }
}

#[derive(Clone)]
pub struct WidgetFocusRequest {
    pub widget: WidgetState,
    pub direction: WidgetFocusDirection,
}

#[derive(Clone)]
pub struct WidgetAccelRequest {
    pub widget: WidgetState,
    pub signal: String,
    stopped: Rc<Cell<bool>>,
}

impl WidgetAccelRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

struct WidgetEventRuntimeBinding {
    identity: OwnerId,
    source: crate::context::WeakEventRuntime,
}

// The hierarchy root publishes only the weak runtime currently dispatching into it; nested scopes
// restore the prior binding and event storage stays in EventRuntime.
pub(crate) struct WidgetEventRuntimeScope {
    root: WidgetState,
    identity: OwnerId,
    previous: Option<WidgetEventRuntimeBinding>,
}

impl Drop for WidgetEventRuntimeScope {
    fn drop(&mut self) {
        let mut current = self.root.inner.navigation.event_runtime.borrow_mut();
        if current
            .as_ref()
            .is_some_and(|binding| binding.identity == self.identity)
        {
            *current = self.previous.take();
        }
    }
}

/// GtkContainer focus adjustments of a container without a Container component.
#[derive(Default)]
struct WidgetFocusAdjustments {
    horizontal: Option<crate::adjustment::Adjustment>,
    vertical: Option<crate::adjustment::Adjustment>,
}

#[derive(Default)]
pub(super) struct WidgetNavigation {
    pub(super) default_input_group: RefCell<Option<crate::window_group::WeakWindowGroup>>,
    pub(super) native_context: RefCell<Option<crate::context::WeakMainContext>>,
    pub(super) ordinary_grab: Cell<Option<OwnerId>>,
    pub(super) bodies: RefCell<Vec<crate::widget_object::WeakOwnedWidget>>,
    pub(super) body_capture:
        RefCell<Option<Rc<dyn Fn() -> Option<crate::widget_object::OwnedWidget>>>>,
    event_runtime: RefCell<Option<WidgetEventRuntimeBinding>>,
    focus_child: RefCell<Option<WeakWidgetState>>,
    focus_chain: RefCell<Option<Vec<WeakWidgetState>>>,
    focus_adjustments: RefCell<WidgetFocusAdjustments>,
    pub(super) focus: Signal<WidgetFocusRequest, bool>,
    pub(super) move_focus: Signal<WidgetFocusRequest>,
    pub(super) keynav_failed: Signal<WidgetFocusRequest, bool>,
    keynav_failed_after: Signal<WidgetFocusRequest, bool>,
    pub(super) popup_menu: Signal<WidgetState, bool>,
    pub(super) show_help: Signal<WidgetHelpRequest, bool>,
    pub(super) show_help_after: Signal<WidgetHelpRequest, bool>,
    pub(super) tooltip_error: RefCell<Option<WidgetTooltipError>>,
    pub(super) can_activate_accel: Signal<WidgetAccelRequest, bool>,
    can_activate_accel_after: Signal<WidgetAccelRequest, bool>,
    pub(super) settings: RefCell<Option<WidgetSettingsBinding>>,
    pub(super) settings_changed: Signal<Option<crate::settings::Settings>>,
    pub(super) bindings: RefCell<Option<Rc<WidgetBindingSource>>>,
    pub(super) binding_error: RefCell<Option<crate::accelerator::BindingError>>,
    pub(super) accelerators: WidgetAccelerators,
    pub(super) bell: RefCell<Option<Rc<WidgetBellBinding>>>,
    pub(super) bell_error: RefCell<Option<WidgetBellError>>,
}

impl WidgetState {
    /// Clears a Window focus or default that lies inside this widget before it is unparented.
    pub(super) fn clear_window_focus_and_default(&self) -> Result<(), WidgetError> {
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(());
        };
        let Some(window) = self.containing_window()? else {
            return Ok(());
        };
        let inside = |target: WidgetState| -> Result<bool, WidgetError> {
            Ok(target.shares_state_with(self) || target.is_ancestor(self)?)
        };
        let container = parent.tagged_container();
        let pane = parent.paned_style_owner();
        let selected = container
            .as_ref()
            .and_then(|container| container.focus_child())
            .is_some_and(|object| object.widget_state().shares_state_with(self))
            || pane
                .as_ref()
                .and_then(|pane| pane.focus_child())
                .is_some_and(|widget| widget.shares_state_with(self));
        // Bodies without a remembered-child slot still have the real Window
        // descendant selection; clearing it cannot select a new child.
        if selected || (container.is_none() && pane.is_none()) {
            if let Some(focused) = window.get_focus() {
                if inside(focused.widget_state())? {
                    window.set_focus(None).map_err(unavailable)?;
                }
            }
        }
        if !self.has_style_type("GtkPopover") {
            if let Some(default) = window.get_default_widget() {
                if inside(default.widget_state())? {
                    window.set_default_widget(None).map_err(unavailable)?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn prepare_unparent_focus(&self) -> Result<(), WidgetError> {
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(());
        };
        self.clear_window_focus_and_default()?;
        if let Some(pane) = parent.paned_style_owner() {
            if pane
                .focus_child()
                .is_some_and(|focused| focused.shares_state_with(self))
            {
                pane.set_focus_child(None).map_err(unavailable)?;
            }
        }
        if let Some(container) = parent.tagged_container() {
            if container
                .focus_child()
                .is_some_and(|child| child.widget_state().shares_state_with(self))
            {
                container.set_focus_child(None).map_err(unavailable)?;
            }
        }
        let own_slot = &parent.inner.navigation.focus_child;
        let remembered = own_slot
            .borrow()
            .as_ref()
            .and_then(WeakWidgetState::upgrade);
        if remembered.is_some_and(|child| child.shares_state_with(self)) {
            let previous = own_slot.take();
            drop(previous);
        }
        Ok(())
    }

    // The public Window clear path resets remembered ancestors before its own
    // focus signal. Positive Window selection remains the existing local API.
    pub(crate) fn clear_window_focus_ancestors(
        &self,
        window: &crate::window::Window,
    ) -> Result<(), WidgetError> {
        let in_window = self
            .containing_window()?
            .is_some_and(|actual| actual.widget().shares_state_with(&window.widget()));
        if !in_window
            || !window
                .get_focus()
                .is_some_and(|focus| focus.widget_state().shares_state_with(self))
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        for ancestor in self.focus_ancestry()?.iter().skip(1) {
            ancestor.set_remembered_focus_child(None)?;
        }
        Ok(())
    }

    fn event_runtime_root(&self) -> Result<Self, WidgetError> {
        let mut current = self.clone();
        loop {
            current.ensure_live()?;
            match current.checked_container_parent()? {
                Some(parent) => current = parent,
                None => return Ok(current),
            }
        }
    }

    pub(crate) fn scope_event_runtime(
        &self,
        source: &crate::context::EventRuntime,
    ) -> Result<WidgetEventRuntimeScope, WidgetError> {
        let root = self.event_runtime_root()?;
        let identity = OwnerId::new();
        let previous =
            root.inner
                .navigation
                .event_runtime
                .replace(Some(WidgetEventRuntimeBinding {
                    identity,
                    source: source.downgrade(),
                }));
        Ok(WidgetEventRuntimeScope {
            root,
            identity,
            previous,
        })
    }

    /// The runtime timing this widget's timeouts (GTK's default context, in or out of events):
    /// the dispatching runtime, else the one the widget's window was realized with.
    pub(crate) fn timer_event_runtime(
        &self,
    ) -> Result<Option<crate::context::EventRuntime>, WidgetError> {
        if let Some(runtime) = self.current_event_runtime()? {
            return Ok(Some(runtime));
        }
        Ok(self
            .containing_window()?
            .and_then(|window| window.decoration_runtime()))
    }

    // Resolve the current actual hierarchy, never a copied event or a process
    // default. Reparented/expired roots do not silently inherit a foreign source.
    pub(crate) fn current_event_runtime(
        &self,
    ) -> Result<Option<crate::context::EventRuntime>, WidgetError> {
        let root = self.event_runtime_root()?;
        let source = root
            .inner
            .navigation
            .event_runtime
            .borrow()
            .as_ref()
            .map(|binding| binding.source.clone());
        Ok(source.and_then(|source| source.upgrade()))
    }
}

impl WidgetState {
    // Dispose (g_signal_handlers_destroy) retires every user handler of the navigation,
    // mnemonic, direction and child-notify signals, also those of an emission in progress.
    pub(super) fn retire_navigation_handlers(&self) {
        let navigation = &self.inner.navigation;
        navigation.focus.disconnect_all();
        navigation.move_focus.disconnect_all();
        navigation.keynav_failed.disconnect_all();
        navigation.keynav_failed_after.disconnect_all();
        navigation.popup_menu.disconnect_all();
        navigation.show_help.disconnect_all();
        navigation.show_help_after.disconnect_all();
        navigation.can_activate_accel.disconnect_all();
        navigation.can_activate_accel_after.disconnect_all();
        self.inner.mnemonic_action.disconnect_all();
        self.inner.direction_changed.disconnect_all();
        self.inner.child_notifications.disconnect_all();
    }

    pub fn child_focus(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if !self.is_effectively_visible() || !self.is_effectively_sensitive() {
            return Ok(false);
        }
        // gtk_widget_child_focus: child widgets must set can-focus, containers need not.
        if !self.can_focus() && !self.has_style_type(CONTAINER_TYPE_NAME) {
            return Ok(false);
        }
        let request = WidgetFocusRequest {
            widget: self.clone(),
            direction,
        };
        if self.inner.navigation.focus.emit_handled(&request).is_some() {
            return Ok(true);
        }
        if self.is_destroyed() {
            return Ok(false);
        }
        self.inner.class.focus(&request)
    }

    /// The class focus handler of GTK's type: gtk_container_focus for a GtkContainer subtype,
    /// gtk_widget_real_focus otherwise.
    pub fn focus_class_default(
        &self,
        direction: WidgetFocusDirection,
    ) -> Result<bool, WidgetError> {
        if self.has_style_type(CONTAINER_TYPE_NAME) {
            self.container_focus_default(direction)
        } else {
            self.focus_default()
        }
    }

    /// gtk_container_focus over every child of this widget's body, internal children included.
    pub fn container_focus_default(
        &self,
        direction: WidgetFocusDirection,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        let children = crate::container::all_focus_children(self).map_err(container_error)?;
        crate::container::container_focus(self, children, direction).map_err(container_error)
    }

    /// gtk_container_get_focus_child: the child on the remembered focus path, kept by a Container
    /// component, a Paned, or the widget's own slot.
    pub fn get_focus_child(&self) -> Option<WidgetState> {
        if let Some(container) = self.tagged_container() {
            return container.focus_child().map(|child| child.widget_state());
        }
        if let Some(pane) = self.paned_style_owner() {
            return pane.focus_child();
        }
        let remembered = self.inner.navigation.focus_child.borrow().clone();
        remembered
            .and_then(|child| child.upgrade())
            .filter(|child| !child.is_destroyed())
    }

    /// gtk_container_set_focus_chain: an explicit traversal order, kept for Tab directions and
    /// sorted by geometry for arrows. Chain members must have owning bodies.
    pub fn set_focus_chain(&self, chain: &[WidgetState]) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if let Some(container) = self.tagged_container() {
            let mut objects = Vec::with_capacity(chain.len());
            for widget in chain {
                let body = widget.capture_owned_body()?;
                objects.push(body.ok_or(WidgetError::HierarchyUnavailable)?);
            }
            container.set_focus_chain(&objects);
            return Ok(());
        }
        let chain = chain.iter().map(WidgetState::downgrade).collect();
        let previous = self.inner.navigation.focus_chain.replace(Some(chain));
        drop(previous);
        Ok(())
    }

    /// The live members of the explicit focus chain, or None when no chain is set.
    pub fn get_focus_chain(&self) -> Option<Vec<WidgetState>> {
        if let Some(container) = self.tagged_container() {
            let chain = container.focus_chain()?;
            return Some(chain.iter().map(|child| child.widget_state()).collect());
        }
        let chain = self.inner.navigation.focus_chain.borrow();
        chain.as_ref().map(|chain| {
            chain
                .iter()
                .filter_map(WeakWidgetState::upgrade)
                .filter(|child| !child.is_destroyed())
                .collect()
        })
    }

    pub fn unset_focus_chain(&self) {
        if let Some(container) = self.tagged_container() {
            container.unset_focus_chain();
            return;
        }
        let previous = self.inner.navigation.focus_chain.take();
        drop(previous);
    }

    /// gtk_container_set_focus_hadjustment: later focus children scroll it to stay visible.
    pub fn set_focus_hadjustment(&self, adjustment: Option<crate::adjustment::Adjustment>) {
        match self.tagged_container() {
            Some(container) => container.set_focus_hadjustment(adjustment),
            None => {
                let mut adjustments = self.inner.navigation.focus_adjustments.borrow_mut();
                let previous = std::mem::replace(&mut adjustments.horizontal, adjustment);
                drop(adjustments);
                drop(previous);
            }
        }
    }

    /// gtk_container_set_focus_vadjustment: later focus children scroll it to stay visible.
    pub fn set_focus_vadjustment(&self, adjustment: Option<crate::adjustment::Adjustment>) {
        match self.tagged_container() {
            Some(container) => container.set_focus_vadjustment(adjustment),
            None => {
                let mut adjustments = self.inner.navigation.focus_adjustments.borrow_mut();
                let previous = std::mem::replace(&mut adjustments.vertical, adjustment);
                drop(adjustments);
                drop(previous);
            }
        }
    }

    pub fn get_focus_hadjustment(&self) -> Option<crate::adjustment::Adjustment> {
        match self.tagged_container() {
            Some(container) => container.focus_hadjustment(),
            None => self
                .inner
                .navigation
                .focus_adjustments
                .borrow()
                .horizontal
                .clone(),
        }
    }

    pub fn get_focus_vadjustment(&self) -> Option<crate::adjustment::Adjustment> {
        match self.tagged_container() {
            Some(container) => container.focus_vadjustment(),
            None => self
                .inner
                .navigation
                .focus_adjustments
                .borrow()
                .vertical
                .clone(),
        }
    }

    pub fn focus_default(&self) -> Result<bool, WidgetError> {
        if !self.can_focus() || self.is_focus() {
            return Ok(false);
        }
        self.grab_focus()?;
        Ok(true)
    }

    pub fn move_focus(&self, direction: WidgetFocusDirection) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let request = WidgetFocusRequest {
            widget: self.clone(),
            direction,
        };
        self.inner.navigation.move_focus.emit(&request);
        if !self.is_destroyed() {
            self.inner.class.move_focus(&request)?;
        }
        Ok(())
    }

    pub(crate) fn move_focus_default(
        &self,
        direction: WidgetFocusDirection,
    ) -> Result<(), WidgetError> {
        let toplevel = self.get_toplevel()?;
        if !self.shares_state_with(&toplevel) && toplevel.is_toplevel() {
            toplevel.move_focus(direction)?;
        }
        Ok(())
    }

    // Retained objects still dispatch; capture both phases before any callback.
    pub fn keynav_failed(&self, direction: WidgetFocusDirection) -> Result<bool, WidgetError> {
        let navigation = &self.inner.navigation;
        let request = WidgetFocusRequest {
            widget: self.clone(),
            direction,
        };
        let normal = navigation.keynav_failed.snapshot_ids();
        let after = navigation.keynav_failed_after.snapshot_ids();
        Ok(
            emit_handled_in(&navigation.keynav_failed, &request, &normal, || false)
                || self.inner.class.keynav_failed(&request)?
                || emit_handled_in(&navigation.keynav_failed_after, &request, &after, || false),
        )
    }

    pub fn popup_menu(&self) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        if self
            .inner
            .navigation
            .popup_menu
            .emit_handled(self)
            .is_some()
        {
            return Ok(true);
        }
        if self.is_destroyed() {
            return Ok(false);
        }
        self.inner.class.popup_menu(self)
    }

    pub fn can_activate_accel(&self, signal: &str) -> Result<bool, WidgetError> {
        self.query_can_activate_accel(signal, |request| {
            self.inner.class.can_activate_accel(request)
        })
    }

    pub fn can_activate_accel_default(&self) -> Result<bool, WidgetError> {
        if !self.is_effectively_sensitive() || !self.is_drawable() {
            return Ok(false);
        }
        let Some(window) = self.get_window() else {
            return Ok(false);
        };
        window.is_logically_viewable().map_err(unavailable)
    }

    /// Run-last can-activate-accel: ordinary handlers, then query (the class), then after
    /// handlers, until one allows activation or a handler stops the emission.
    pub(super) fn query_can_activate_accel(
        &self,
        signal: &str,
        query: impl FnOnce(&WidgetAccelRequest) -> Result<bool, WidgetError>,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        // Retain the owning body while handlers run.
        let _body = self.capture_owned_body()?;
        let navigation = &self.inner.navigation;
        let stopped = Rc::new(Cell::new(false));
        let request = WidgetAccelRequest {
            widget: self.clone(),
            signal: signal.to_owned(),
            stopped: stopped.clone(),
        };
        let ordinary = navigation.can_activate_accel.snapshot_ids();
        let after = navigation.can_activate_accel_after.snapshot_ids();
        let interrupted = || stopped.get() || self.is_destroyed();
        if emit_handled_in(
            &navigation.can_activate_accel,
            &request,
            &ordinary,
            interrupted,
        ) {
            return Ok(true);
        }
        if interrupted() {
            return Ok(false);
        }
        if query(&request)? {
            return Ok(true);
        }
        if interrupted() {
            return Ok(false);
        }
        Ok(emit_handled_in(
            &navigation.can_activate_accel_after,
            &request,
            &after,
            interrupted,
        ))
    }

    pub fn connect_focus(
        &self,
        callback: impl Fn(&WidgetFocusRequest) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.focus, callback)
    }

    pub fn connect_move_focus(
        &self,
        callback: impl Fn(&WidgetFocusRequest) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.move_focus, callback)
    }

    pub fn connect_keynav_failed(
        &self,
        callback: impl Fn(&WidgetFocusRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.navigation.keynav_failed.connect(callback)
    }

    pub fn connect_keynav_failed_after(
        &self,
        callback: impl Fn(&WidgetFocusRequest) -> bool + 'static,
    ) -> HandlerId {
        self.inner.navigation.keynav_failed_after.connect(callback)
    }

    pub fn set_keynav_failed_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        let navigation = &self.inner.navigation;
        navigation.keynav_failed.set_blocked(handler, blocked)
            || navigation.keynav_failed_after.set_blocked(handler, blocked)
    }

    pub fn connect_popup_menu(
        &self,
        callback: impl Fn(&WidgetState) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.popup_menu, callback)
    }

    pub fn connect_can_activate_accel(
        &self,
        callback: impl Fn(&WidgetAccelRequest) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.can_activate_accel, callback)
    }

    pub fn connect_can_activate_accel_after(
        &self,
        callback: impl Fn(&WidgetAccelRequest) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.can_activate_accel_after, callback)
    }

    pub fn set_can_activate_accel_handler_blocked(
        &self,
        handler: HandlerId,
        blocked: bool,
    ) -> bool {
        let navigation = &self.inner.navigation;
        navigation.can_activate_accel.set_blocked(handler, blocked)
            || navigation
                .can_activate_accel_after
                .set_blocked(handler, blocked)
    }

    pub fn disconnect_navigation(&self, id: HandlerId) -> bool {
        let navigation = &self.inner.navigation;
        navigation.focus.disconnect(id)
            || navigation.move_focus.disconnect(id)
            || navigation.keynav_failed.disconnect(id)
            || navigation.keynav_failed_after.disconnect(id)
            || navigation.popup_menu.disconnect(id)
            || navigation.can_activate_accel.disconnect(id)
            || navigation.can_activate_accel_after.disconnect(id)
    }
}
