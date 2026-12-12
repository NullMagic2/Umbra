//! Module: hex_toolkit::widget::signals
//! Purpose: WidgetState event dispatch, notify/child-notify, properties, actions and accels.
//! Created: 2026-10-05
//! Architecture: Signal handlers stored in WidgetInner are connected through connect_live and
//! emitted here; key bindings and accelerators route into the same dispatch paths.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

// Automatic notification resolves the actual parent declaration and owns its
// canonical name. Direct class dispatch accepts caller-resolved names.
#[derive(Clone)]
pub struct WidgetChildNotification {
    pub widget: WidgetState,
    pub property: Rc<str>,
}

#[derive(Clone)]
pub enum WidgetPropertyValue {
    Window(Option<crate::gdk_window::GdkWindow>),
    Events(crate::gdk_event::GdkEventMask),
    Float(f64),
    Bool(bool),
    Integer(i32),
    Alignment(WidgetAlignment),
    Name(Option<Rc<str>>),
    Widget(Option<WidgetState>),
    Style(Option<crate::legacy_style::LegacyStyle>),
}

#[derive(Clone)]
pub struct WidgetPropertyNotification {
    pub name: &'static str,
    pub value: WidgetPropertyValue,
}

#[derive(Clone)]
pub struct WidgetNotifyEvent {
    pub widget: WidgetState,
    pub name: &'static str,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum WidgetNotifyDelivery {
    Running,
    Restart,
    Stopped,
}

#[derive(Clone, Copy)]
enum WidgetNotifyFilter {
    Any,
    Detail(&'static str),
    Details(&'static [&'static str]),
    Base,
}

impl WidgetNotifyFilter {
    fn matches(self, name: &str) -> bool {
        match self {
            Self::Any => true,
            Self::Detail(detail) => detail == name,
            Self::Details(details) => details.contains(&name),
            Self::Base => widget_base_property_name(name),
        }
    }
}

struct WidgetNotifyHandler {
    filter: WidgetNotifyFilter,
    after: bool,
}

#[derive(Default)]
pub(super) struct WidgetNotifications {
    signal: Signal<WidgetNotifyEvent>,
    class: RefCell<Option<Rc<dyn Fn(&WidgetNotifyEvent)>>>,
    ever_observed: Cell<bool>,
    handlers: RefCell<BTreeMap<HandlerId, WidgetNotifyHandler>>,
    freeze_depth: Cell<usize>,
    pending: RefCell<Vec<&'static str>>,
    active: RefCell<BTreeMap<&'static str, Rc<Cell<WidgetNotifyDelivery>>>>,
}

/// One balanced level of the object's notification freeze; base and subclass details share its
/// deduplicated LIFO queue and values are read at delivery. Dropping it thaws.
pub struct WidgetNotifyFreeze(WidgetState);

impl WidgetNotifyFreeze {
    pub fn finish(self) {}
}

impl Drop for WidgetNotifyFreeze {
    fn drop(&mut self) {
        self.0.thaw_notify();
    }
}

fn widget_base_property_name(name: &str) -> bool {
    matches!(
        name,
        "events"
            | "scale-factor"
            | "window"
            | "app-paintable"
            | "composite-child"
            | "double-buffered"
            | "opacity"
            | "visible"
            | "sensitive"
            | "focus-on-click"
            | "can-default"
            | "receives-default"
            | "can-focus"
            | "no-show-all"
            | "has-focus"
            | "is-focus"
            | "has-default"
            | "name"
            | "has-tooltip"
            | "tooltip-text"
            | "tooltip-markup"
            | "parent"
            | "halign"
            | "valign"
            | "margin-left"
            | "margin-right"
            | "margin-top"
            | "margin-bottom"
            | "margin-start"
            | "margin-end"
            | "margin"
            | "width-request"
            | "height-request"
            | "hexpand"
            | "vexpand"
            | "hexpand-set"
            | "vexpand-set"
            | "expand"
            | "style"
    )
}

#[derive(Debug)]
pub enum WidgetPropertyError {
    UnknownProperty,
    ReadOnly,
    WrongValue,
    Widget(WidgetError),
    Layout(WidgetLayoutError),
    /// Writing parent ran the new parent's container add policy, which refused the child.
    ChildAddition(Box<crate::widget_object::WidgetChildAdditionError>),
}

impl From<WidgetError> for WidgetPropertyError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<WidgetLayoutError> for WidgetPropertyError {
    fn from(error: WidgetLayoutError) -> Self {
        Self::Layout(error)
    }
}

// Frozen notifications retain the declaring specification, not a parent admission: reparenting
// keeps a queued source notification; distinct declarations stay distinct.
enum ChildPropertyDeclaration {
    Builtin(crate::widget_path::WidgetPathType),
    Installed(crate::container::ContainerPropertySpec),
}

pub(super) struct PendingChildNotification {
    pub(super) property: Rc<str>,
    declaration: ChildPropertyDeclaration,
}

impl PendingChildNotification {
    fn same_specification(&self, other: &Self) -> bool {
        self.property == other.property
            && match (&self.declaration, &other.declaration) {
                (
                    ChildPropertyDeclaration::Builtin(left),
                    ChildPropertyDeclaration::Builtin(right),
                ) => left == right,
                (
                    ChildPropertyDeclaration::Installed(left),
                    ChildPropertyDeclaration::Installed(right),
                ) => left.installation() == right.installation(),
                _ => false,
            }
    }
}

pub(super) struct ChildNotifyEmission {
    restart: Cell<bool>,
}

/// A RUN_FIRST grab notification announces a logical toolkit grab transition, independent of native
/// grabs. Query event_is_shadowed for the ending policy after callbacks.
pub struct WidgetGrabNotifyRequest {
    pub widget: WidgetState,
    pub was_shadowed: bool,
    pub shadowed: bool,
    pub device: Option<crate::gdk_device::GdkDevice>,
    stopped: Rc<Cell<bool>>,
}

impl WidgetGrabNotifyRequest {
    pub fn stop_emission(&self) {
        self.stopped.set(true);
    }
}

#[derive(Default)]
pub(super) struct WidgetGrabNotifications {
    normal: Signal<WidgetGrabNotifyRequest>,
    after: Signal<WidgetGrabNotifyRequest>,
    active: RefCell<Vec<Rc<Cell<bool>>>>,
}

impl WidgetState {
    /// Connects to one of this widget's signals; a destroyed widget refuses new handlers.
    pub(super) fn connect_live<T, R>(
        &self,
        signal: &Signal<T, R>,
        callback: impl Fn(&T) -> R + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(signal.connect(callback))
    }

    fn attached_button(&self) -> Option<Button> {
        self.inner
            .styling
            .button
            .borrow()
            .as_ref()
            .and_then(WeakButton::upgrade)
    }

    pub fn connect_grab_notify(
        &self,
        after: bool,
        callback: impl Fn(&WidgetGrabNotifyRequest) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        let signals = &self.inner.grab_notifications;
        self.connect_live(
            if after {
                &signals.after
            } else {
                &signals.normal
            },
            callback,
        )
    }

    pub fn disconnect_grab_notify(&self, handler: HandlerId) -> bool {
        self.inner.grab_notifications.normal.disconnect(handler)
            || self.inner.grab_notifications.after.disconnect(handler)
    }

    pub fn stop_grab_notify(&self) -> bool {
        let stopped = self
            .inner
            .grab_notifications
            .active
            .borrow()
            .last()
            .cloned();
        stopped.map(|stopped| stopped.set(true)).is_some()
    }

    pub fn emit_grab_notify(&self, was_shadowed: bool) -> Result<(), WidgetError> {
        self.ensure_live()?;
        self.dispatch_grab_notify(was_shadowed, !was_shadowed, None, &|| true);
        Ok(())
    }

    fn dispatch_grab_notify(
        &self,
        was_shadowed: bool,
        shadowed: bool,
        device: Option<&crate::gdk_device::GdkDevice>,
        source_current: &dyn Fn() -> bool,
    ) {
        let signals = &self.inner.grab_notifications;
        let stopped = Rc::new(Cell::new(false));
        signals.active.borrow_mut().push(stopped.clone());
        let request = WidgetGrabNotifyRequest {
            widget: self.clone(),
            was_shadowed,
            shadowed,
            device: device.cloned(),
            stopped,
        };
        let normal_ids = signals.normal.snapshot_ids();
        let after_ids = signals.after.snapshot_ids();
        let interrupted = || request.stopped.get() || self.is_destroyed() || !source_current();
        if !interrupted() {
            self.inner.class.grab_notify(self, was_shadowed);
            for (signal, ids) in [(&signals.normal, normal_ids), (&signals.after, after_ids)] {
                if interrupted() {
                    break;
                }
                signal.emit_in(&request, &ids, |_, ()| false, interrupted);
            }
        }
        signals.active.borrow_mut().pop();
    }

    /// Notifies every widget under self whose shadowing by the old or new grab changes,
    /// children before parents like GTK's container recursion.
    pub(crate) fn notify_grab_subtree(
        &self,
        old: Option<&WidgetState>,
        new: Option<&WidgetState>,
        device: Option<&crate::gdk_device::GdkDevice>,
        crossings: &mut crate::event_controller::PolicyCrossingState,
        source_current: impl Fn() -> bool,
    ) -> Result<(), WidgetError> {
        if old.is_none_or(|old| self.shares_state_with(old))
            && new.is_none_or(|new| self.shares_state_with(new))
        {
            return Ok(());
        }
        // Per node: whether it lies inside the old and the new grab widget.
        let mut inside: Vec<(bool, bool)> = Vec::new();
        let nodes = self.subtree_filtered(|widget, parent| {
            let parent = parent.map_or((false, false), |parent| inside[parent]);
            let state = (
                parent.0 || old.is_some_and(|old| widget.shares_state_with(old)),
                parent.1 || new.is_some_and(|new| widget.shares_state_with(new)),
            );
            inside.push(state);
            Ok((old.is_some() && !state.0) || (new.is_some() && !state.1))
        })?;
        let mut order = Vec::with_capacity(nodes.len());
        let mut stack: Vec<usize> = Vec::new();
        for (index, node) in nodes.iter().enumerate() {
            while let Some(&top) = stack.last() {
                if Some(top) == node.parent {
                    break;
                }
                order.push(top);
                stack.pop();
            }
            stack.push(index);
        }
        order.extend(stack.into_iter().rev());
        for index in order {
            if !source_current() {
                break;
            }
            let widget = &nodes[index].widget;
            let was = old.is_some() && !inside[index].0;
            let now = new.is_some() && !inside[index].1;
            if was == now {
                continue;
            }
            let current = || source_current() && !widget.is_destroyed();
            if let Err(error) =
                crossings.notify_widget(widget, old, new, device, was, now, &current)
            {
                crossings.note_failure(error);
            }
            if current() {
                widget.dispatch_grab_notify(was, now, device, &current);
            }
        }
        Ok(())
    }
}

impl WidgetState {
    pub fn connect_event(
        &self,
        callback: impl Fn(&WidgetEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.generic_event, callback)
    }

    pub fn connect_specific_event(
        &self,
        kind: WidgetEventKind,
        callback: impl Fn(&WidgetEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        let signal = self
            .inner
            .specific_events
            .borrow_mut()
            .entry(kind)
            .or_default()
            .clone();
        self.connect_live(&signal, callback)
    }

    /// An after-phase handler of one event signal: it runs after the class handler, only while
    /// no earlier handler or the class handler reported the event handled.
    pub fn connect_specific_event_after(
        &self,
        kind: WidgetEventKind,
        callback: impl Fn(&WidgetEvent) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        let signal = self
            .inner
            .specific_events
            .borrow_mut()
            .entry(kind)
            .or_default()
            .clone();
        Ok(signal.connect_after(callback))
    }

    pub fn connect_event_after(
        &self,
        callback: impl Fn(&WidgetEvent) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.after_event, callback)
    }

    pub fn disconnect_event(&self, handler: HandlerId) -> bool {
        let signals: Vec<_> = self
            .inner
            .specific_events
            .borrow()
            .values()
            .cloned()
            .collect();
        self.inner.generic_event.disconnect(handler)
            || self.inner.after_event.disconnect(handler)
            || signals.into_iter().any(|signal| signal.disconnect(handler))
    }

    fn event_kind(event: &GdkEvent) -> Option<WidgetEventKind> {
        use GdkEventType as T;
        use WidgetEventKind as K;
        Some(match event.get_event_type() {
            T::ButtonPress | T::DoubleButtonPress | T::TripleButtonPress => K::ButtonPress,
            T::ButtonRelease => K::ButtonRelease,
            T::MotionNotify => K::Motion,
            T::Scroll => K::Scroll,
            T::TouchBegin | T::TouchUpdate | T::TouchEnd | T::TouchCancel => K::Touch,
            T::Delete => K::Delete,
            T::Destroy => K::Destroy,
            T::KeyPress => K::KeyPress,
            T::KeyRelease => K::KeyRelease,
            T::EnterNotify => K::Enter,
            T::LeaveNotify => K::Leave,
            T::FocusChange => {
                if matches!(event.payload(), GdkEventPayload::Focus { in_: true }) {
                    K::FocusIn
                } else {
                    K::FocusOut
                }
            }
            T::Configure => K::Configure,
            T::Map => K::Map,
            T::Unmap => K::Unmap,
            T::WindowState => K::WindowState,
            T::PropertyNotify => K::Property,
            T::SelectionClear => K::SelectionClear,
            T::SelectionRequest => K::SelectionRequest,
            T::SelectionNotify => K::SelectionNotify,
            T::ProximityIn => K::ProximityIn,
            T::ProximityOut => K::ProximityOut,
            T::VisibilityNotify => K::Visibility,
            T::GrabBroken => K::GrabBroken,
            T::Damage => K::Damage,
            _ => return None,
        })
    }

    fn dispatch_specific_event(&self, event: &WidgetEvent, kind: WidgetEventKind) -> bool {
        let signal = self.inner.specific_events.borrow().get(&kind).cloned();
        if signal
            .as_ref()
            .is_some_and(|signal| signal.emit_phase_handled(event, false))
        {
            return true;
        }
        // A destroyed widget consumes every event but focus changes.
        if self.is_destroyed()
            && !matches!(kind, WidgetEventKind::FocusIn | WidgetEventKind::FocusOut)
        {
            return true;
        }
        let class = &self.inner.class;
        let handled = match kind {
            WidgetEventKind::ButtonPress => class.button_press_event(event),
            WidgetEventKind::ButtonRelease => class.button_release_event(event),
            WidgetEventKind::Motion => class.motion_notify_event(event),
            WidgetEventKind::Scroll => class.scroll_event(event),
            WidgetEventKind::Touch => class.touch_event(event),
            WidgetEventKind::Delete => class.delete_event(event),
            WidgetEventKind::Destroy => class.destroy_event(event),
            WidgetEventKind::KeyPress => class.key_press_event(event),
            WidgetEventKind::KeyRelease => class.key_release_event(event),
            WidgetEventKind::Enter => class.enter_notify_event(event),
            WidgetEventKind::Leave => class.leave_notify_event(event),
            WidgetEventKind::FocusIn => class.focus_in_event(event),
            WidgetEventKind::FocusOut => class.focus_out_event(event),
            WidgetEventKind::Configure => class.configure_event(event),
            WidgetEventKind::Map => class.map_event(event),
            WidgetEventKind::Unmap => class.unmap_event(event),
            WidgetEventKind::WindowState => class.window_state_event(event),
            WidgetEventKind::Property => class.property_notify_event(event),
            WidgetEventKind::SelectionClear => class.selection_clear_event(event),
            WidgetEventKind::SelectionRequest => class.selection_request_event(event),
            WidgetEventKind::SelectionNotify => class.selection_notify_event(event),
            WidgetEventKind::ProximityIn => class.proximity_in_event(event),
            WidgetEventKind::ProximityOut => class.proximity_out_event(event),
            WidgetEventKind::Visibility => class.visibility_notify_event(event),
            WidgetEventKind::GrabBroken => class.grab_broken_event(event),
            WidgetEventKind::Damage => class.damage_event(event),
        };
        handled || signal.is_some_and(|signal| signal.emit_phase_handled(event, true))
    }

    /// Dispatches with run-last handled classes and an event-after phase; returns handled, which
    /// includes refused, unsupported and destroying deliveries. Target discovery is the caller's.
    pub fn emit_event(&self, event: &GdkEvent, target: bool) -> bool {
        self.dispatch_event(event, target, false)
    }

    /// gtk_widget_event: realized-for-event widgets only, no expose, unviewable first halves
    /// consumed; unrealized by the event signal ends handled without event-after.
    pub fn event(&self, event: &GdkEvent) -> bool {
        if !self.realized_for_event(event)
            || event.get_event_type() == GdkEventType::Expose
            || !self.event_window_still_viewable(event)
        {
            return true;
        }
        let target = self.resolved_event_window(event).is_some_and(|window| {
            window
                .get_user_data()
                .and_then(|data| data.downcast::<WeakWidgetState>().ok())
                .and_then(|owner| owner.upgrade())
                .is_some_and(|owner| owner.shares_state_with(self))
        });
        self.dispatch_event(event, target, true)
    }

    fn realized_for_event(&self, event: &GdkEvent) -> bool {
        event.get_event_type() == GdkEventType::FocusChange || self.get_realized()
    }

    fn resolved_event_window(&self, event: &GdkEvent) -> Option<crate::gdk_window::GdkWindow> {
        if let Some(window) = event.get_native_window_owner() {
            return Some(window);
        }
        let identity = event.get_window()?;
        let id = u32::try_from(identity.native_id()).ok()?;
        let window = self
            .get_window()?
            .native_display()
            .lookup_native_window(id)?;
        (window.get_display() == *identity.display()).then_some(window)
    }

    // GTK checks viewability once, at the last moment, for the first half of paired events.
    fn event_window_still_viewable(&self, event: &GdkEvent) -> bool {
        use GdkEventType as T;
        if !matches!(
            event.get_event_type(),
            T::Expose
                | T::MotionNotify
                | T::ButtonPress
                | T::DoubleButtonPress
                | T::TripleButtonPress
                | T::KeyPress
                | T::EnterNotify
                | T::ProximityIn
                | T::Scroll
        ) {
            return true;
        }
        // event_window_is_still_viewable only tests an event that carries a window.
        if event.get_native_window_owner().is_none() && event.get_window().is_none() {
            return true;
        }
        self.resolved_event_window(event)
            .is_some_and(|window| window.is_logically_viewable().unwrap_or(false))
    }

    fn dispatch_event(&self, event: &GdkEvent, target: bool, realized_only: bool) -> bool {
        let retained_focus = event.get_event_type() == GdkEventType::FocusChange;
        let admission = if retained_focus {
            self.check_ancestry_with_retained(false, false, true)
        } else {
            self.ensure_ancestry_live()
        };
        if admission.is_err() || event.get_event_type() == GdkEventType::Expose {
            return true;
        }
        let event = WidgetEvent {
            widget: self.clone(),
            event: event.clone(),
            target,
        };
        let live = || retained_focus || !self.is_destroyed();
        // GTK skips event-after and ends the delivery handled once a handler unrealizes a
        // widget that was realized for the event; explicit emission also covers unrealized ones.
        let realized_only = realized_only || self.realized_for_event(&event.event);
        let mut handled =
            target && self.dispatch_event_controllers(&event.event, PropagationPhase::Target);
        if !live() {
            return true;
        }
        let generic = self.inner.generic_event.emit_handled(&event).is_some();
        handled |= generic;
        if !generic && live() {
            handled |= self.inner.class.event(&event);
        }
        let unrealized = || realized_only && !self.realized_for_event(&event.event);
        handled |= unrealized();
        if live() && !handled {
            if let Some(kind) = Self::event_kind(&event.event) {
                if let GdkEventPayload::Focus { in_ } = event.event.payload() {
                    self.notify_keyboard_tooltip_focus(*in_);
                }
                handled = self.dispatch_specific_event(&event, kind);
            } else if matches!(
                event.event.get_event_type(),
                GdkEventType::TouchpadSwipe | GdkEventType::TouchpadPinch
            ) {
                handled = self.dispatch_event_controllers(&event.event, PropagationPhase::Bubble);
            }
        }
        if !live() || unrealized() {
            return true;
        }
        self.inner.after_event.emit(&event);
        handled
    }

    pub(crate) fn attach_event_controller(
        &self,
        controller: crate::event_controller::EventController,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if !controller
            .get_widget()
            .is_some_and(|widget| widget.shares_state_with(self))
        {
            return Err(WidgetError::ParentMismatch);
        }
        let mut controllers = self.inner.controllers.borrow_mut();
        if !controllers
            .iter()
            .any(|registered| registered.same_controller(&controller))
        {
            // _gtk_widget_add_controller prepends, so the newest controller runs first.
            controllers.insert(0, controller);
        }
        Ok(())
    }

    pub(crate) fn detach_event_controller(
        &self,
        controller: &crate::event_controller::EventController,
    ) -> bool {
        let retired = {
            let mut controllers = self.inner.controllers.borrow_mut();
            controllers
                .iter()
                .position(|current| current.same_controller(controller))
                .map(|index| controllers.remove(index))
        };
        retired.is_some()
    }

    pub(crate) fn event_controllers(&self) -> Vec<crate::event_controller::EventController> {
        self.inner.controllers.borrow().clone()
    }

    /// Returns whether a controller handled the event in this phase.
    pub fn dispatch_event_controllers(
        &self,
        event: &crate::gdk_event::GdkEvent,
        phase: crate::event_controller::PropagationPhase,
    ) -> bool {
        crate::event_controller::dispatch_widget(self, event, phase)
    }
}

impl WidgetState {
    pub fn connect_child_notify(
        &self,
        callback: impl Fn(&WidgetChildNotification) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_child_notify_detailed(None, callback)
    }

    pub fn connect_child_notify_detailed(
        &self,
        property: Option<&str>,
        callback: impl Fn(&WidgetChildNotification) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        let property = property.map(Rc::<str>::from);
        self.connect_live(&self.inner.child_notifications, move |notification| {
            if property
                .as_deref()
                .is_none_or(|property| property == notification.property.as_ref())
            {
                callback(notification);
            }
        })
    }

    pub fn disconnect_child_notify(&self, handler: HandlerId) -> bool {
        self.inner.child_notifications.disconnect(handler)
    }

    pub fn freeze_child_notify(&self) {
        let depth = &self.inner.child_notify_freezes;
        depth.set(depth.get() + 1);
    }

    pub fn child_notify(&self, property: &str) -> Result<(), WidgetError> {
        let Some(parent) = self.checked_container_parent()? else {
            return Ok(());
        };
        let Some(resolved) = parent.resolve_child_property_name(property)? else {
            return Ok(());
        };
        if self.inner.child_notify_freezes.get() > 0 {
            let mut pending = self.inner.child_notify_pending.borrow_mut();
            if !pending
                .iter()
                .any(|entry| entry.same_specification(&resolved))
            {
                pending.insert(0, resolved);
            }
            return Ok(());
        }
        self.dispatch_child_properties_changed(&[resolved.property])
    }

    // The parent owns lookup: Container class specifications take precedence, then builtin
    // declarations by nominal ancestry, never the implementation Box.
    fn resolve_child_property_name(
        &self,
        name: &str,
    ) -> Result<Option<PendingChildNotification>, WidgetError> {
        let (qualifier, name) = name
            .split_once("::")
            .map_or((None, name), |(qualifier, name)| (Some(qualifier), name));
        let canonical = crate::container::container_property_name(name)
            .map_err(|_| WidgetError::HierarchyUnavailable)?;
        let actual = self.style_class();
        let mut class = Some(actual.clone());
        if let Some(qualifier) = qualifier {
            while let Some(current) = class.as_ref().filter(|c| c.0.type_.name() != qualifier) {
                class = current.0.parent.clone();
            }
            if class.is_none() {
                return Err(WidgetError::HierarchyUnavailable);
            }
        }
        let component = qualifier
            .is_none_or(|name| name == actual.0.type_.name())
            .then(|| self.tagged_container())
            .flatten();
        if let Some(component) = component {
            if let Some(specification) = component
                .class_metadata()
                .find_child_property(&canonical)
                .map_err(|_| WidgetError::HierarchyUnavailable)?
            {
                if !specification.flags().readable {
                    return Ok(None);
                }
                return Ok(Some(PendingChildNotification {
                    property: Rc::from(specification.name()),
                    declaration: ChildPropertyDeclaration::Installed(specification),
                }));
            }
        }
        while let Some(current) = class {
            if current.0.type_.is_builtin_named(current.0.type_.name())
                && builtin_widget_child_properties(current.0.type_.name())
                    .contains(&canonical.as_str())
            {
                return Ok(Some(PendingChildNotification {
                    property: Rc::from(canonical),
                    declaration: ChildPropertyDeclaration::Builtin(current.0.type_.clone()),
                }));
            }
            class = current.0.parent.clone();
        }
        // GTK warns about a child property the container class lacks and emits nothing.
        Ok(None)
    }

    pub fn thaw_child_notify(&self) -> Result<(), WidgetError> {
        let depth = self.inner.child_notify_freezes.get();
        if depth == 0 {
            return Err(WidgetError::HierarchyUnavailable);
        }
        self.inner.child_notify_freezes.set(depth - 1);
        if depth > 1 {
            return Ok(());
        }
        let pending = self.inner.child_notify_pending.take();
        let properties: Vec<_> = pending.into_iter().map(|entry| entry.property).collect();
        self.dispatch_child_properties_changed(&properties)
    }

    pub fn dispatch_child_properties_changed(
        &self,
        properties: &[Rc<str>],
    ) -> Result<(), WidgetError> {
        self.inner
            .class
            .dispatch_child_properties_changed(self, properties)
    }

    /// Emits each detail while the widget keeps the parent it had when dispatch began.
    pub fn dispatch_child_notifications_default(
        &self,
        properties: &[Rc<str>],
    ) -> Result<(), WidgetError> {
        let parent = self.checked_container_parent()?;
        for property in properties {
            let current = self.checked_container_parent()?;
            let same_parent = match (&parent, &current) {
                (None, None) => true,
                (Some(parent), Some(current)) => parent.shares_state_with(current),
                _ => false,
            };
            if !same_parent {
                break;
            }
            self.emit_child_notification(property.clone());
        }
        Ok(())
    }

    // GTK's detailed child-notify is RUN_FIRST | NO_RECURSE. A request for
    // the active detail restarts it after the current callback, not inside it.
    fn emit_child_notification(&self, property: Rc<str>) {
        let emissions = &self.inner.child_notify_emissions;
        if let Some(active) = emissions.borrow().get(&property) {
            active.restart.set(true);
            return;
        }
        let emission = Rc::new(ChildNotifyEmission {
            restart: Cell::new(true),
        });
        emissions
            .borrow_mut()
            .insert(property.clone(), emission.clone());
        let notification = WidgetChildNotification {
            widget: self.clone(),
            property: property.clone(),
        };
        let signal = &self.inner.child_notifications;
        while emission.restart.replace(false) {
            let handlers = signal.snapshot_ids();
            self.inner.class.child_notify(&notification);
            if !emission.restart.get() {
                signal.emit_in(
                    &notification,
                    &handlers,
                    |_, ()| false,
                    || emission.restart.get(),
                );
            }
        }
        let mut emissions = emissions.borrow_mut();
        if emissions
            .get(&property)
            .is_some_and(|known| Rc::ptr_eq(known, &emission))
        {
            emissions.remove(&property);
        }
    }

    pub(super) fn forward_property_change(&self, change: &WidgetChange) {
        match change {
            WidgetChange::Sensitive(_) => self.notify_property("sensitive"),
            WidgetChange::FocusOnClick(_) => self.notify_property("focus-on-click"),
            WidgetChange::CanDefault(_) => self.notify_property("can-default"),
            WidgetChange::ReceivesDefault(_) => self.notify_property("receives-default"),
            WidgetChange::Layout(value) => {
                let (previous, current) = (value.previous, value.current);
                let notify = |name: &'static str, changed: bool| {
                    if changed {
                        self.notify_property(name);
                    }
                };
                let policy = self.inner.layout_notification_policy.get().unwrap_or(
                    LayoutNotificationPolicy {
                        direction: self.direction(),
                        margin_order: MarginNotificationOrder::Physical,
                    },
                );
                let direction = policy.direction;
                let (before, after) = (previous.margins, current.margins);
                let start = before.start(direction) != after.start(direction);
                let end = before.end(direction) != after.end(direction);
                notify("halign", previous.horizontal != current.horizontal);
                notify("valign", previous.vertical != current.vertical);
                // The logical margin that was set leads the physical ones; the other one trails.
                let order = policy.margin_order;
                if matches!(order, MarginNotificationOrder::Start) {
                    notify("margin-start", start);
                } else if matches!(order, MarginNotificationOrder::End) {
                    notify("margin-end", end);
                }
                notify("margin-left", before.left != after.left);
                notify("margin-right", before.right != after.right);
                notify("margin-top", before.top != after.top);
                notify("margin-bottom", before.bottom != after.bottom);
                if !matches!(order, MarginNotificationOrder::Start) {
                    notify("margin-start", start);
                }
                if !matches!(order, MarginNotificationOrder::End) {
                    notify("margin-end", end);
                }
                let before_size = previous.size_request.as_signed();
                let after_size = current.size_request.as_signed();
                notify("width-request", before_size.0 != after_size.0);
                notify("height-request", before_size.1 != after_size.1);
                for (requested, explicit, before, after) in [
                    (
                        "hexpand",
                        "hexpand-set",
                        previous.horizontal_expansion,
                        current.horizontal_expansion,
                    ),
                    (
                        "vexpand",
                        "vexpand-set",
                        previous.vertical_expansion,
                        current.vertical_expansion,
                    ),
                ] {
                    notify(requested, before.requested != after.requested);
                    notify(explicit, before.explicitly_set != after.explicitly_set);
                }
                // gtk_widget_set_expand: "expand" follows hexpand && vexpand.
                let both = |layout: crate::widget_layout::WidgetLayoutProperties| {
                    layout.horizontal_expansion.requested && layout.vertical_expansion.requested
                };
                notify("expand", both(previous) != both(current));
            }
            WidgetChange::Visible(_) | WidgetChange::Destroyed | WidgetChange::ChildVisible(_) => {}
        }
    }

    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&WidgetPropertyNotification) + 'static,
    ) -> HandlerId {
        self.connect_notify_filtered(WidgetNotifyFilter::Base, false, move |event| {
            if let Some(value) = event.widget.property(event.name) {
                callback(&WidgetPropertyNotification {
                    name: event.name,
                    value,
                });
            }
        })
    }

    pub fn disconnect_property_notify(&self, handler: HandlerId) -> bool {
        self.disconnect_notify(handler)
    }

    // Bodies sharing another widget's layout class keep their own notify class closure, run before
    // blockable observers under the same freeze and dedup authority.
    pub(crate) fn set_notify_class(
        &self,
        callback: Option<Rc<dyn Fn(&WidgetNotifyEvent)>>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        drop(self.inner.notifications.class.replace(callback));
        self.inner.notifications.ever_observed.set(true);
        Ok(())
    }

    pub fn connect_notify(
        &self,
        detail: Option<&'static str>,
        callback: impl Fn(&WidgetNotifyEvent) + 'static,
    ) -> HandlerId {
        let filter = detail.map_or(WidgetNotifyFilter::Any, WidgetNotifyFilter::Detail);
        self.connect_notify_filtered(filter, false, callback)
    }

    pub fn connect_notify_after(
        &self,
        detail: Option<&'static str>,
        callback: impl Fn(&WidgetNotifyEvent) + 'static,
    ) -> HandlerId {
        let filter = detail.map_or(WidgetNotifyFilter::Any, WidgetNotifyFilter::Detail);
        self.connect_notify_filtered(filter, true, callback)
    }

    pub(crate) fn connect_notify_details(
        &self,
        details: &'static [&'static str],
        callback: impl Fn(&WidgetNotifyEvent) + 'static,
    ) -> HandlerId {
        self.connect_notify_filtered(WidgetNotifyFilter::Details(details), false, callback)
    }

    fn connect_notify_filtered(
        &self,
        filter: WidgetNotifyFilter,
        after: bool,
        callback: impl Fn(&WidgetNotifyEvent) + 'static,
    ) -> HandlerId {
        let notifications = &self.inner.notifications;
        let handler = notifications.signal.connect(callback);
        notifications
            .handlers
            .borrow_mut()
            .insert(handler, WidgetNotifyHandler { filter, after });
        notifications.ever_observed.set(true);
        handler
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.inner
            .notifications
            .handlers
            .borrow_mut()
            .remove(&handler);
        self.inner.notifications.signal.disconnect(handler)
    }

    pub(super) fn disconnect_all_notify(&self) {
        self.inner.notifications.handlers.borrow_mut().clear();
        self.inner.notifications.signal.disconnect_all();
    }

    pub fn set_notify_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner
            .notifications
            .signal
            .set_blocked(handler, blocked)
    }

    pub fn stop_notify(&self, name: &str) -> bool {
        let active = self.inner.notifications.active.borrow();
        let Some(state) = active.get(name) else {
            return false;
        };
        state.set(WidgetNotifyDelivery::Stopped);
        true
    }

    pub fn freeze_notify(&self) -> WidgetNotifyFreeze {
        let depth = &self.inner.notifications.freeze_depth;
        depth.set(depth.get() + 1);
        WidgetNotifyFreeze(self.clone())
    }

    pub(crate) fn freeze_property_notify(&self) -> Option<WidgetNotifyFreeze> {
        self.inner
            .notifications
            .ever_observed
            .get()
            .then(|| self.freeze_notify())
    }

    pub(crate) fn notify_property(&self, name: &'static str) {
        let notifications = &self.inner.notifications;
        if !notifications.ever_observed.get() {
            return;
        }
        if notifications.freeze_depth.get() == 0 {
            self.dispatch_notify(name);
            return;
        }
        let mut pending = notifications.pending.borrow_mut();
        if !pending.contains(&name) {
            pending.insert(0, name);
        }
    }

    fn thaw_notify(&self) {
        let notifications = &self.inner.notifications;
        let depth = notifications.freeze_depth.get() - 1;
        notifications.freeze_depth.set(depth);
        if depth != 0 {
            return;
        }
        // This batch was detached by the last thaw. A new freeze in a callback
        // affects new requests, never the already detached original suffix.
        let pending = notifications.pending.take();
        for name in pending {
            self.dispatch_notify(name);
        }
    }

    // Notify is NO_RECURSE: a nested request for the active detail restarts it after the current
    // handler, and stop_notify ends it.
    fn dispatch_notify(&self, name: &'static str) {
        let notifications = &self.inner.notifications;
        if let Some(state) = notifications.active.borrow().get(name) {
            state.set(WidgetNotifyDelivery::Restart);
            return;
        }
        let state = Rc::new(Cell::new(WidgetNotifyDelivery::Restart));
        notifications
            .active
            .borrow_mut()
            .insert(name, state.clone());
        let event = WidgetNotifyEvent {
            widget: self.clone(),
            name,
        };
        let running = || state.get() == WidgetNotifyDelivery::Running;
        while state.get() == WidgetNotifyDelivery::Restart {
            state.set(WidgetNotifyDelivery::Running);
            let handlers = notifications.signal.snapshot_ids();
            let class = notifications.class.borrow().clone();
            if let Some(class) = class {
                class(&event);
            }
            for after in [false, true] {
                if !running() {
                    break;
                }
                let ids: Vec<_> = {
                    let filters = notifications.handlers.borrow();
                    handlers
                        .iter()
                        .copied()
                        .filter(|id| {
                            filters.get(id).is_some_and(|handler| {
                                handler.after == after && handler.filter.matches(name)
                            })
                        })
                        .collect()
                };
                notifications
                    .signal
                    .emit_in(&event, &ids, |_, ()| false, || !running());
            }
        }
        let mut active = notifications.active.borrow_mut();
        if active
            .get(name)
            .is_some_and(|current| Rc::ptr_eq(current, &state))
        {
            active.remove(name);
        }
    }

    pub fn property(&self, name: &str) -> Option<WidgetPropertyValue> {
        use WidgetPropertyValue as V;
        Some(match name {
            "events" => V::Events(self.inner.input_policy.events.get()),
            "window" => V::Window(self.get_window()),
            "scale-factor" => V::Integer(self.get_integer_scale_factor().ok()?),
            "app-paintable" => V::Bool(self.get_app_paintable()),
            "composite-child" => V::Bool(self.composite_child()),
            "double-buffered" => V::Bool(self.get_double_buffered()),
            "opacity" => V::Float(self.get_opacity()),
            "visible" => V::Bool(self.is_visible()),
            "sensitive" => V::Bool(self.is_sensitive()),
            "focus-on-click" => V::Bool(self.focus_on_click()),
            "can-default" => V::Bool(self.can_default()),
            "receives-default" => V::Bool(self.receives_default()),
            "can-focus" => V::Bool(self.can_focus()),
            "no-show-all" => V::Bool(self.no_show_all()),
            "has-focus" => V::Bool(self.has_focus()),
            "is-focus" => V::Bool(self.is_focus()),
            "has-default" => V::Bool(self.has_default()),
            // The property reads the set name only; gtk_widget_get_name falls back to the type.
            "name" => V::Name(Some(self.name().unwrap_or_else(|| Rc::from("")))),
            "has-tooltip" => V::Bool(self.get_has_tooltip()),
            "tooltip-text" => V::Name(self.get_tooltip_text().map(Rc::from)),
            "tooltip-markup" => V::Name(self.get_tooltip_markup().map(Rc::from)),
            "parent" => V::Widget(self.container_parent()),
            "halign" => V::Alignment(self.horizontal_alignment()),
            "valign" => V::Alignment(self.vertical_alignment_with_baseline()),
            "margin-left" => V::Integer(i32::from(self.margin_left())),
            "margin-right" => V::Integer(i32::from(self.margin_right())),
            "margin-top" => V::Integer(i32::from(self.margin_top())),
            "margin-bottom" => V::Integer(i32::from(self.margin_bottom())),
            "margin-start" => V::Integer(i32::from(self.margin_start())),
            "margin-end" => V::Integer(i32::from(self.margin_end())),
            "margin" => {
                let value = self.layout_properties().margins;
                V::Integer(i32::from(
                    value.left.max(value.right).max(value.top).max(value.bottom),
                ))
            }
            "width-request" => V::Integer(self.size_request().as_signed().0),
            "height-request" => V::Integer(self.size_request().as_signed().1),
            "hexpand" => V::Bool(self.horizontal_expand()),
            "vexpand" => V::Bool(self.vertical_expand()),
            "hexpand-set" => V::Bool(self.horizontal_expand_set()),
            "vexpand-set" => V::Bool(self.vertical_expand_set()),
            "expand" => V::Bool(self.horizontal_expand() && self.vertical_expand()),
            "style" => V::Style(self.get_style().ok()),
            _ => return None,
        })
    }

    pub fn set_property(
        &self,
        name: &str,
        value: WidgetPropertyValue,
    ) -> Result<(), WidgetPropertyError> {
        let _freeze = self.freeze_property_notify();
        self.set_property_unfrozen(name, &value)
    }

    pub(super) fn set_property_unfrozen(
        &self,
        name: &str,
        value: &WidgetPropertyValue,
    ) -> Result<(), WidgetPropertyError> {
        use WidgetPropertyValue as V;
        // These four stay writable on a destroyed widget.
        let retained = match (name, value) {
            ("focus-on-click", V::Bool(value)) => {
                self.set_focus_on_click(*value)?;
                true
            }
            ("app-paintable", V::Bool(value)) => {
                self.set_app_paintable(*value)?;
                true
            }
            ("double-buffered", V::Bool(value)) => {
                self.set_double_buffered(*value)?;
                true
            }
            ("can-focus", V::Bool(value)) => {
                self.set_can_focus(*value)?;
                true
            }
            ("focus-on-click" | "app-paintable" | "double-buffered" | "can-focus", _) => {
                return Err(WidgetPropertyError::WrongValue);
            }
            _ => false,
        };
        if retained {
            return Ok(());
        }
        self.ensure_live()?;
        match (name, value) {
            // gtk_widget_set_property applies events only to an unrealized widget with a window.
            ("events", V::Events(_)) if self.get_realized() || !self.get_has_window() => {}
            ("events", V::Events(value)) => {
                self.set_events(*value).map_err(|error| match error {
                    WidgetNativeError::Widget(error) => WidgetPropertyError::Widget(error),
                    _ => WidgetPropertyError::WrongValue,
                })?;
            }
            ("opacity", V::Float(value)) => self.set_opacity(*value)?,
            ("visible", V::Bool(value)) => self.set_visible(*value)?,
            ("sensitive", V::Bool(value)) => self.set_sensitive(*value)?,
            ("can-default", V::Bool(value)) => self.set_can_default(*value)?,
            ("receives-default", V::Bool(value)) => self.set_receives_default(*value)?,
            ("no-show-all", V::Bool(value)) => self.set_no_show_all(*value)?,
            ("has-tooltip", V::Bool(value)) => {
                self.set_has_tooltip(*value)?;
            }
            ("tooltip-text", V::Name(value)) => {
                self.set_tooltip_text(value.as_deref())?;
            }
            ("tooltip-markup", V::Name(value)) => {
                self.set_tooltip_markup(value.as_deref())?;
            }
            ("name", V::Name(value)) => self.set_name(value.as_deref())?,
            ("halign", V::Alignment(value)) => {
                self.set_alignment(WidgetLayoutAxis::Horizontal, *value)?;
            }
            ("valign", V::Alignment(value)) => {
                self.set_alignment(WidgetLayoutAxis::Vertical, *value)?;
            }
            ("width-request", V::Integer(value)) => {
                self.set_size_request(*value, self.size_request().as_signed().1)?;
            }
            ("height-request", V::Integer(value)) => {
                self.set_size_request(self.size_request().as_signed().0, *value)?;
            }
            (
                "margin" | "margin-left" | "margin-right" | "margin-top" | "margin-bottom"
                | "margin-start" | "margin-end",
                V::Integer(value),
            ) => {
                let value = i16::try_from(*value).map_err(|_| WidgetPropertyError::WrongValue)?;
                match name {
                    // GTK's margin setter runs the start, end, top and bottom setters in turn.
                    "margin" => {
                        self.set_margin_start(value)?;
                        self.set_margin_end(value)?;
                        self.set_margin_top(value)?;
                        self.set_margin_bottom(value)?;
                    }
                    "margin-left" => {
                        self.set_margin_left(value)?;
                    }
                    "margin-right" => {
                        self.set_margin_right(value)?;
                    }
                    "margin-top" => {
                        self.set_margin_top(value)?;
                    }
                    "margin-bottom" => {
                        self.set_margin_bottom(value)?;
                    }
                    "margin-start" => {
                        self.set_margin_start(value)?;
                    }
                    _ => {
                        self.set_margin_end(value)?;
                    }
                }
            }
            ("hexpand", V::Bool(value)) => {
                self.set_expand(WidgetLayoutAxis::Horizontal, *value)?;
            }
            ("vexpand", V::Bool(value)) => {
                self.set_expand(WidgetLayoutAxis::Vertical, *value)?;
            }
            ("hexpand-set", V::Bool(value)) => {
                self.set_expand_override(WidgetLayoutAxis::Horizontal, *value)?;
            }
            ("vexpand-set", V::Bool(value)) => {
                self.set_expand_override(WidgetLayoutAxis::Vertical, *value)?;
            }
            ("expand", V::Bool(value)) => {
                self.update_layout(|properties| {
                    properties.horizontal_expansion = WidgetExpansion {
                        requested: *value,
                        explicitly_set: true,
                    };
                    properties.vertical_expansion = properties.horizontal_expansion;
                })?;
            }
            ("has-focus" | "is-focus", V::Bool(value)) => {
                if *value {
                    self.grab_focus()?;
                }
            }
            ("has-default", V::Bool(value)) => {
                if *value {
                    self.grab_default()?;
                }
            }
            ("parent", V::Widget(Some(parent))) => self.add_to_container(parent)?,
            // gtk_widget_set_style ignores the value; GObject still notifies the property.
            ("style", V::Style(value)) => self
                .set_style(value.as_ref())
                .map_err(|_| WidgetPropertyError::Widget(WidgetError::Destroyed))?,
            ("composite-child" | "scale-factor", _) => {
                return Err(WidgetPropertyError::ReadOnly);
            }
            (name, _) if self.property(name).is_some() => {
                return Err(WidgetPropertyError::WrongValue);
            }
            _ => return Err(WidgetPropertyError::UnknownProperty),
        }
        match name {
            "margin" => self.notify_property("margin"),
            "expand" => self.notify_property("expand"),
            "style" => self.notify_property("style"),
            // is-focus has no explicit notify flag: GObject notifies every write of it.
            "is-focus" => self.notify_property("is-focus"),
            _ => {}
        }
        Ok(())
    }

    // Writing parent is gtk_container_add on the new parent's concrete class body.
    fn add_to_container(&self, parent: &WidgetState) -> Result<(), WidgetPropertyError> {
        let child = self.capture_owning_body()?;
        let container = parent
            .capture_container_body()?
            .ok_or(WidgetError::HierarchyUnavailable)?;
        container
            .add_child(&child)
            .map_err(|error| WidgetPropertyError::ChildAddition(Box::new(error)))
    }

    /// Ordinary show/hide/destroy/grab-focus handlers: after the RUN_FIRST show and hide class
    /// closures, before the destroy cleanup closure.
    pub fn connect_lifecycle(
        &self,
        callback: impl Fn(&WidgetLifecycle) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.lifecycle.connect(false, callback))
    }

    /// Handlers connected after: they run once every ordinary handler has returned.
    pub fn connect_lifecycle_after(
        &self,
        callback: impl Fn(&WidgetLifecycle) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.lifecycle.connect(true, callback))
    }

    pub fn disconnect_lifecycle(&self, handler: HandlerId) -> bool {
        self.inner.lifecycle.disconnect(handler)
    }

    pub fn set_lifecycle_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.inner.lifecycle.set_blocked(handler, blocked)
    }

    /// g_signal_stop_emission for the innermost running lifecycle emission.
    pub fn stop_lifecycle(&self) -> bool {
        self.inner.lifecycle.stop()
    }

    // Handler membership is captured before delivery; a live emission ends when the widget is
    // destroyed by a handler, while the destroy emission itself always runs to completion.
    pub(super) fn emit_lifecycle(&self, kind: WidgetLifecycleKind, live_only: bool) {
        let event = WidgetLifecycle {
            widget: self.clone(),
            kind,
        };
        let emission = self.inner.lifecycle.begin();
        let interrupted = || live_only && self.is_destroyed();
        emission.emit(false, &event, interrupted);
        emission.emit(true, &event, interrupted);
    }
}

#[derive(Clone, Default)]
enum WidgetActionParent {
    #[default]
    Hierarchy,
    Detached,
    Anchor(WeakWidgetState),
}

#[derive(Default)]
pub(super) struct WidgetActionBinding {
    name: Option<String>,
    target: Option<crate::action::WidgetActionTarget>,
    generation: Option<OwnerId>,
    helper: Option<crate::action::WidgetActionHelper>,
    helper_creating: bool,
    presentation: Option<Rc<crate::action::WidgetActionPresentation>>,
    synchronization_error: Option<Rc<crate::action::WidgetActionSyncError>>,
    parent: WidgetActionParent,
    button_routing: bool,
    related: Option<Rc<crate::action::WidgetRelatedAction>>,
    activation_guard: Option<Rc<dyn Fn() -> bool>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetActionChange {
    Name,
    Target,
    Groups,
}

impl WidgetState {
    pub fn insert_action_group(
        &self,
        prefix: &str,
        group: Option<crate::action::WidgetActionGroup>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if prefix.is_empty()
            || !prefix
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let retired = match group {
            Some(group) => self
                .inner
                .action_groups
                .borrow_mut()
                .insert(prefix.to_owned(), group),
            None => self.inner.action_groups.borrow_mut().remove(prefix),
        };
        drop(retired);
        self.notify_action_groups_changed();
        Ok(())
    }

    pub(crate) fn notify_action_groups_changed(&self) {
        self.inner
            .action_binding_changed
            .emit(&WidgetActionChange::Groups);
    }

    fn application_actions(&self) -> Result<Option<crate::action::WidgetActionGroup>, WidgetError> {
        Ok(self
            .containing_window()?
            .and_then(|window| window.get_application())
            .map(|application| application.action_group()))
    }

    pub fn get_action_group(
        &self,
        prefix: &str,
    ) -> Result<Option<crate::action::WidgetActionGroup>, WidgetError> {
        // A destroyed widget has no parent left: GTK reads its own groups only.
        if self.is_destroyed() {
            return Ok(self.inner.action_groups.borrow().get(prefix).cloned());
        }
        let mut widget = self.clone();
        loop {
            widget.ensure_live()?;
            if let Some(group) = widget.inner.action_groups.borrow().get(prefix).cloned() {
                return Ok(Some(group));
            }
            match widget.action_parent()? {
                Some(parent) => widget = parent,
                None if prefix == "app" => return widget.application_actions(),
                None => return Ok(None),
            }
        }
    }

    pub fn list_action_prefixes(&self) -> Result<Vec<String>, WidgetError> {
        if self.is_destroyed() {
            return Ok(self.inner.action_groups.borrow().keys().cloned().collect());
        }
        let ancestors = self.action_ancestors()?;
        let mut prefixes = std::collections::BTreeSet::new();
        for widget in &ancestors {
            prefixes.extend(widget.inner.action_groups.borrow().keys().cloned());
        }
        if let Some(root) = ancestors.last() {
            if root.application_actions()?.is_some() {
                prefixes.insert("app".to_owned());
            }
        }
        Ok(prefixes.into_iter().collect())
    }

    pub fn get_action_name(&self) -> Option<String> {
        self.inner.action_binding.borrow().name.clone()
    }

    pub fn get_action_target_value(&self) -> Option<crate::action::WidgetActionTarget> {
        self.inner.action_binding.borrow().target.clone()
    }

    pub fn set_action_name(&self, name: Option<&str>) -> Result<(), WidgetError> {
        // Terminal destroy: a destroyed actionable keeps its last action name and target.
        self.ensure_live()?;
        if self.related_action_present() {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let helper = self.action_helper_for_mutation();
        if self.inner.action_binding.borrow().button_routing {
            if let Some(button) = self.attached_button() {
                button.configure_action_clicked(name.is_some());
            }
        }
        {
            let mut binding = self.inner.action_binding.borrow_mut();
            if binding.name.as_deref() == name {
                return Ok(());
            }
            binding.name = name.map(str::to_owned);
            binding.generation = Some(OwnerId::new());
        }
        if let Some(helper) = helper {
            helper.synchronize(crate::action::WidgetActionSyncKind::Name);
        }
        self.inner
            .action_binding_changed
            .emit(&WidgetActionChange::Name);
        self.notify_property("action-name");
        Ok(())
    }

    pub fn set_action_target_value(
        &self,
        target: Option<crate::action::WidgetActionTarget>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let unchanged = match (&self.inner.action_binding.borrow().target, &target) {
            (None, None) => true,
            (Some(current), Some(next)) if Rc::ptr_eq(current, next) => true,
            (Some(current), Some(next)) => match (
                current.downcast_ref::<crate::variant::VariantValue>(),
                next.downcast_ref::<crate::variant::VariantValue>(),
            ) {
                (Some(current), Some(next)) => current.equivalent(next),
                _ => false,
            },
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let helper = self.action_helper_for_mutation();
        let retired = {
            let mut binding = self.inner.action_binding.borrow_mut();
            binding.generation = Some(OwnerId::new());
            std::mem::replace(&mut binding.target, target)
        };
        drop(retired);
        let notify_target = self.get_action_name().is_some();
        if let Some(helper) = helper {
            helper.synchronize(crate::action::WidgetActionSyncKind::Target);
        }
        self.inner
            .action_binding_changed
            .emit(&WidgetActionChange::Target);
        if notify_target {
            self.notify_property("action-target");
        }
        Ok(())
    }

    pub fn set_action_target<T: 'static>(&self, target: T) -> Result<(), WidgetError> {
        self.set_action_target_value(Some(Rc::new(target)))
    }

    pub(super) fn bound_action_enabled(&self) -> bool {
        let Some(name) = self.get_action_name() else {
            return true;
        };
        if self.inner.action_binding.borrow().helper.is_some() {
            return true;
        }
        let Some((prefix, action)) = name.split_once('.') else {
            return false;
        };
        self.get_action_group(prefix)
            .ok()
            .flatten()
            .is_some_and(|group| group.enabled(action))
    }

    pub fn activate_bound_action(&self) -> Result<bool, crate::action::ActionError> {
        use crate::action::ActionError;
        self.ensure_live().map_err(ActionError::Widget)?;
        let (helper, guard) = {
            let binding = self.inner.action_binding.borrow();
            (binding.helper.clone(), binding.activation_guard.clone())
        };
        if helper.is_some_and(|helper| helper.reporting() || !helper.snapshot().can_activate)
            || guard.is_some_and(|guard| !guard())
        {
            return Ok(false);
        }
        let Some(name) = self.get_action_name() else {
            return Ok(false);
        };
        let (prefix, action) = name.split_once('.').ok_or(ActionError::InvalidName)?;
        let Some(group) = self.get_action_group(prefix).map_err(ActionError::Widget)? else {
            return Ok(false);
        };
        let target = self.get_action_target_value();
        group.activate(action, target.as_deref())
    }

    pub(crate) fn set_button_action_routing(&self, enabled: bool) {
        self.inner.action_binding.borrow_mut().button_routing = enabled;
        if !enabled {
            if let Some(button) = self.attached_button() {
                button.configure_action_clicked(false);
            }
        }
    }

    pub(crate) fn install_related_action(&self, action: Rc<crate::action::WidgetRelatedAction>) {
        let old = self
            .inner
            .action_binding
            .borrow_mut()
            .related
            .replace(action);
        drop(old);
    }

    fn related_action_present(&self) -> bool {
        let source = self.inner.action_binding.borrow().related.clone();
        source.is_some_and(|source| source.present())
    }

    pub(super) fn activate_related_action(&self) {
        let source = self.inner.action_binding.borrow().related.clone();
        if let Some(source) = source {
            source.activate();
        }
    }

    pub(crate) fn set_action_activation_guard(&self, guard: Rc<dyn Fn() -> bool>) {
        let old = self
            .inner
            .action_binding
            .borrow_mut()
            .activation_guard
            .replace(guard);
        drop(old);
    }

    pub(crate) fn action_presentation(
        &self,
    ) -> Option<Rc<crate::action::WidgetActionPresentation>> {
        self.inner.action_binding.borrow().presentation.clone()
    }

    fn action_parent(&self) -> Result<Option<WidgetState>, WidgetError> {
        let parent = self.inner.action_binding.borrow().parent.clone();
        match parent {
            WidgetActionParent::Hierarchy => self.checked_container_parent(),
            WidgetActionParent::Detached => Ok(None),
            WidgetActionParent::Anchor(anchor) => anchor
                .upgrade()
                .map(Some)
                .ok_or(WidgetError::HierarchyUnavailable),
        }
    }

    // Menus inherit actions from their attachment, independently of native or
    // container ownership. Their weak anchor never creates a new owning parent.
    pub(crate) fn validate_action_parent(
        &self,
        parent: Option<&WidgetState>,
    ) -> Result<(), WidgetError> {
        let mut current = parent.cloned();
        while let Some(widget) = current {
            if widget.shares_state_with(self) {
                return Err(WidgetError::ParentCycle);
            }
            current = widget.action_parent()?;
        }
        Ok(())
    }

    pub(crate) fn set_action_parent(
        &self,
        parent: Option<&WidgetState>,
    ) -> Result<(), WidgetError> {
        self.validate_action_parent(parent)?;
        {
            let mut binding = self.inner.action_binding.borrow_mut();
            binding.parent = parent
                .map(|parent| WidgetActionParent::Anchor(parent.downgrade()))
                .unwrap_or(WidgetActionParent::Detached);
            binding.generation = Some(OwnerId::new());
        }
        self.notify_action_groups_changed();
        Ok(())
    }

    pub(crate) fn action_ancestors(&self) -> Result<Vec<WidgetState>, WidgetError> {
        let mut widgets = Vec::new();
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            current = widget.action_parent()?;
            widgets.push(widget);
        }
        Ok(widgets)
    }

    pub fn install_action_presentation(
        &self,
        presentation: Option<Rc<crate::action::WidgetActionPresentation>>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let (helper, old) = {
            let mut binding = self.inner.action_binding.borrow_mut();
            binding.generation = Some(OwnerId::new());
            let old = std::mem::replace(&mut binding.presentation, presentation);
            (binding.helper.clone(), old)
        };
        drop(old);
        if let Some(helper) = helper {
            helper.synchronize(crate::action::WidgetActionSyncKind::Presentation);
        }
        Ok(())
    }

    pub(crate) fn is_reporting_action(&self) -> bool {
        self.inner
            .action_binding
            .borrow()
            .helper
            .as_ref()
            .is_some_and(|helper| helper.reporting())
    }

    pub fn action_binding_snapshot(&self) -> Option<crate::action::WidgetActionBindingSnapshot> {
        self.inner
            .action_binding
            .borrow()
            .helper
            .as_ref()
            .map(|helper| helper.snapshot())
    }

    /// The error that prevented this widget from creating its action helper, if any.
    pub fn action_synchronization_error(&self) -> Option<Rc<crate::action::WidgetActionSyncError>> {
        self.inner
            .action_binding
            .borrow()
            .synchronization_error
            .clone()
    }

    fn action_helper_for_mutation(&self) -> Option<crate::action::WidgetActionHelper> {
        if self.is_destroyed() {
            return None;
        }
        {
            let mut binding = self.inner.action_binding.borrow_mut();
            if let Some(helper) = &binding.helper {
                return Some(helper.clone());
            }
            if binding.helper_creating {
                return None;
            }
            binding.helper_creating = true;
        }
        let created = crate::action::WidgetActionHelper::new(self);
        let mut binding = self.inner.action_binding.borrow_mut();
        binding.helper_creating = false;
        match created {
            Ok(helper) => {
                binding.helper = Some(helper.clone());
                binding.synchronization_error = None;
                Some(helper)
            }
            Err(error) => {
                binding.synchronization_error = Some(Rc::new(error));
                None
            }
        }
    }

    pub fn connect_action_binding_changed(
        &self,
        callback: impl Fn(&WidgetActionChange) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.action_binding_changed, callback)
    }

    pub fn disconnect_action_binding_changed(&self, id: HandlerId) -> bool {
        self.inner.action_binding_changed.disconnect(id)
    }
}

pub(super) struct WidgetBindingSource {
    registry: crate::accelerator::BindingRegistry,
    target: Rc<dyn crate::accelerator::BindingTarget>,
    keymap: Option<crate::gdk_keymap::GdkKeymap>,
}

impl WidgetBindingSource {
    fn bind<'a>(
        &'a self,
        widget: &'a WidgetState,
        keymap: Option<&'a crate::gdk_keymap::GdkKeymap>,
    ) -> WidgetBindingTarget<'a> {
        WidgetBindingTarget {
            widget,
            target: self.target.as_ref(),
            keymap,
        }
    }
}

// Style-context binding sets and the class chain join the target's own sets only when a native
// keymap resolves the activation.
struct WidgetBindingTarget<'a> {
    widget: &'a WidgetState,
    target: &'a dyn crate::accelerator::BindingTarget,
    keymap: Option<&'a crate::gdk_keymap::GdkKeymap>,
}

impl crate::accelerator::BindingTarget for WidgetBindingTarget<'_> {
    fn emit_binding_action(
        &self,
        signal: &crate::accelerator::BindingSignal,
    ) -> Result<bool, crate::accelerator::BindingError> {
        self.widget
            .ensure_live()
            .map_err(|_| crate::accelerator::BindingError::Destroyed)?;
        if let Some(keymap) = self.keymap {
            self.widget.check_keymap_display(keymap)?;
        }
        self.target.emit_binding_action(signal)
    }

    fn binding_sets(&self) -> Vec<String> {
        self.target.binding_sets()
    }

    fn binding_sets_result(&self) -> Result<Vec<String>, crate::accelerator::BindingError> {
        use crate::accelerator::BindingError;
        self.widget
            .ensure_live()
            .map_err(|_| BindingError::Destroyed)?;
        if self.keymap.is_none() {
            return self.target.binding_sets_result();
        }
        let context = self
            .widget
            .get_style_context()
            .map_err(|_| BindingError::StyleUnavailable)?;
        let state =
            crate::widget_path::WidgetPathState::from_bits(self.widget.get_state_flags().bits())
                .map_err(|_| BindingError::StyleUnavailable)?;
        let mut names = context
            .get_key_bindings(state)
            .map_err(|_| BindingError::StyleUnavailable)?;
        names.extend(self.target.binding_sets_result()?);
        let mut class = Some(self.widget.style_class().0.type_.clone());
        while let Some(current) = class {
            names.push(current.name().to_owned());
            class = current.parent();
        }
        Ok(names)
    }
}

impl WidgetState {
    pub fn set_key_bindings(
        &self,
        source: Option<(
            crate::accelerator::BindingRegistry,
            Rc<dyn crate::accelerator::BindingTarget>,
        )>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let source = source.map(|(registry, target)| {
            Rc::new(WidgetBindingSource {
                registry,
                target,
                keymap: None,
            })
        });
        drop(self.inner.navigation.bindings.replace(source));
        Ok(())
    }

    // Native dispatch owns an explicit prepared map or a bound screen's prepared map; strict
    // bindings_activate refuses a missing map, activate_key_bindings keeps the logical-only path.
    pub fn set_native_key_bindings(
        &self,
        registry: crate::accelerator::BindingRegistry,
        target: Rc<dyn crate::accelerator::BindingTarget>,
        keymap: &crate::gdk_keymap::GdkKeymap,
    ) -> Result<(), crate::accelerator::BindingError> {
        use crate::accelerator::BindingError;
        self.ensure_live().map_err(|_| BindingError::Destroyed)?;
        keymap
            .mapping_revision()
            .map_err(|_| BindingError::StaleKeymap)?;
        self.check_keymap_display(keymap)?;
        let source = Rc::new(WidgetBindingSource {
            registry,
            target,
            keymap: Some(keymap.clone()),
        });
        drop(self.inner.navigation.bindings.replace(Some(source)));
        Ok(())
    }

    fn check_keymap_display(
        &self,
        keymap: &crate::gdk_keymap::GdkKeymap,
    ) -> Result<(), crate::accelerator::BindingError> {
        match self.get_display() {
            Ok(display) if display != keymap.get_display() => {
                Err(crate::accelerator::BindingError::DisplayMismatch)
            }
            Ok(_) | Err(WidgetNativeError::MissingWindow) => Ok(()),
            Err(_) => Err(crate::accelerator::BindingError::DisplayMismatch),
        }
    }

    // The installed bindings with their explicit keymap or the bound screen's prepared one.
    fn key_binding_source(
        &self,
    ) -> Result<
        Option<(
            Rc<WidgetBindingSource>,
            Option<crate::gdk_keymap::GdkKeymap>,
        )>,
        crate::accelerator::BindingError,
    > {
        use crate::accelerator::BindingError;
        self.ensure_live().map_err(|_| BindingError::Destroyed)?;
        let Some(source) = self.inner.navigation.bindings.borrow().clone() else {
            return Ok(None);
        };
        let keymap = match &source.keymap {
            Some(keymap) => Some(keymap.clone()),
            None => match self
                .bound_native_screen()
                .map_err(|_| BindingError::StaleKeymap)?
            {
                Some(screen) => screen
                    .get_prepared_keymap()
                    .map_err(|_| BindingError::StaleKeymap)?,
                None => None,
            },
        };
        if let Some(keymap) = &keymap {
            self.check_keymap_display(keymap)?;
        }
        Ok(Some((source, keymap)))
    }

    pub fn bindings_activate(
        &self,
        keyval: u32,
        modifiers: u32,
    ) -> Result<bool, crate::accelerator::BindingError> {
        let Some((source, keymap)) = self.key_binding_source()? else {
            return Ok(false);
        };
        let keymap = keymap.ok_or(crate::accelerator::BindingError::MissingKeymap)?;
        let target = source.bind(self, Some(&keymap));
        source
            .registry
            .activate_with_keymap(&target, &keymap, keyval, modifiers)
    }

    pub fn bindings_activate_event(
        &self,
        event: &GdkEvent,
    ) -> Result<bool, crate::accelerator::BindingError> {
        if !matches!(
            event.get_event_type(),
            GdkEventType::KeyPress | GdkEventType::KeyRelease
        ) {
            return Ok(false);
        }
        let Some((source, keymap)) = self.key_binding_source()? else {
            return Ok(false);
        };
        let keymap = keymap.ok_or(crate::accelerator::BindingError::MissingKeymap)?;
        let target = source.bind(self, Some(&keymap));
        source
            .registry
            .activate_event_with_keymap(&target, &keymap, event)
    }

    pub fn activate_key_bindings(
        &self,
        event: &GdkEvent,
    ) -> Result<bool, crate::accelerator::BindingError> {
        let Some((source, keymap)) = self.key_binding_source()? else {
            return Ok(false);
        };
        let target = source.bind(self, keymap.as_ref());
        match &keymap {
            Some(keymap) => source
                .registry
                .activate_event_with_keymap(&target, keymap, event),
            None => source.registry.activate_event(&target, event),
        }
    }

    pub fn take_binding_error(&self) -> Option<crate::accelerator::BindingError> {
        self.inner.navigation.binding_error.borrow_mut().take()
    }

    pub(crate) fn button_event_default(&self, event: &WidgetEvent) -> bool {
        let handled = self.dispatch_event_controllers(&event.event, PropagationPhase::Bubble);
        if handled || self.is_destroyed() {
            return handled;
        }
        self.attached_button()
            .is_some_and(|button| button.handle_input(&event.event))
    }

    pub(super) fn button_grab_notify_default(&self, was_shadowed: bool) {
        let Some(button) = self.attached_button() else {
            return;
        };
        let keyboard = button
            .inner
            .activation_grab
            .borrow()
            .as_ref()
            .map(|grab| grab.device.clone());
        let shadowed = match &keyboard {
            Some(device) => self.event_is_shadowed(Some(device)).unwrap_or(true),
            None => false,
        };
        if button.interaction().activation_deadline.is_some() && shadowed {
            button.finish_activation(false);
        }
        if !was_shadowed && !self.is_destroyed() {
            button.inner.pointer_owned.set(false);
            let mut state = button.interaction();
            state.pressed = false;
            button.interaction_changed(state);
        }
    }

    pub(crate) fn key_event_default(&self, event: &WidgetEvent) -> bool {
        let kind = event.event.get_event_type();
        if self.dispatch_event_controllers(&event.event, PropagationPhase::Bubble) {
            return true;
        }
        if self.is_destroyed() {
            return false;
        }
        if kind == GdkEventType::KeyRelease {
            let activating = self
                .attached_button()
                .filter(|button| button.interaction().activation_deadline.is_some());
            if let Some(button) = activating {
                button.finish_activation(true);
                return true;
            }
        }
        match self.activate_key_bindings(&event.event) {
            Ok(true) => return true,
            Ok(false) => {}
            Err(error) => *self.inner.navigation.binding_error.borrow_mut() = Some(error),
        }
        if self.is_destroyed() {
            return false;
        }
        let help_key = event
            .event
            .get_keyval()
            .is_some_and(|key| matches!(key, WIDGET_HELP_F1_KEYVAL | WIDGET_HELP_KP_F1_KEYVAL));
        if kind == GdkEventType::KeyPress && help_key {
            use crate::accelerator::{
                ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT,
                ACCEL_SUPER,
            };
            let modifiers = event.event.get_state().unwrap_or(0)
                & (ACCEL_SHIFT
                    | ACCEL_CONTROL
                    | ACCEL_ALT
                    | ACCEL_MOD4
                    | ACCEL_SUPER
                    | ACCEL_HYPER
                    | ACCEL_META);
            let kind = match modifiers {
                ACCEL_CONTROL => Some(WidgetHelpType::Tooltip),
                ACCEL_SHIFT => Some(WidgetHelpType::WhatsThis),
                _ => None,
            };
            if let Some(kind) = kind {
                match self.show_help(kind) {
                    Ok(true) => return true,
                    Ok(false) => {}
                    Err(error) => *self.inner.navigation.tooltip_error.borrow_mut() = Some(error),
                }
            }
        }
        if self.is_destroyed() {
            return false;
        }
        self.attached_button()
            .is_some_and(|button| button.handle_input(&event.event))
    }

    pub(super) fn touch_event_default(&self, event: &WidgetEvent) -> bool {
        let GdkEventPayload::Touch {
            pointer,
            emulating_pointer,
            ..
        } = event.event.payload()
        else {
            return false;
        };
        if !emulating_pointer {
            return self.dispatch_event_controllers(&event.event, PropagationPhase::Bubble);
        }
        let kind = event.event.get_event_type();
        let mut handled = false;
        // A begin touch emits both motion and button signals; the button result is final.
        let mut synthesize = |kind, payload, signal| {
            handled = match event.event.pointer_synthesis(kind, payload) {
                Ok(synthetic) => {
                    let synthetic = WidgetEvent {
                        widget: self.clone(),
                        event: synthetic,
                        target: false,
                    };
                    self.dispatch_specific_event(&synthetic, signal)
                }
                Err(_) => true,
            };
        };
        if matches!(kind, GdkEventType::TouchBegin | GdkEventType::TouchUpdate) {
            let mut motion = pointer.clone();
            if kind == GdkEventType::TouchUpdate {
                motion.state |= crate::gdk_event::GDK_BUTTON1_MASK;
            }
            synthesize(
                GdkEventType::MotionNotify,
                GdkEventPayload::Motion {
                    pointer: motion,
                    is_hint: false,
                },
                WidgetEventKind::Motion,
            );
        }
        if matches!(kind, GdkEventType::TouchBegin | GdkEventType::TouchEnd) && !self.is_destroyed()
        {
            const POINTER_PRIMARY_BUTTON: u32 = 1;
            let mut pointer = pointer.clone();
            if kind == GdkEventType::TouchEnd {
                pointer.state |= crate::gdk_event::GDK_BUTTON1_MASK;
            }
            let (kind, signal) = if kind == GdkEventType::TouchBegin {
                (GdkEventType::ButtonPress, WidgetEventKind::ButtonPress)
            } else {
                (GdkEventType::ButtonRelease, WidgetEventKind::ButtonRelease)
            };
            synthesize(
                kind,
                GdkEventPayload::Button {
                    pointer,
                    button: POINTER_PRIMARY_BUTTON,
                },
                signal,
            );
        }
        handled
    }
}

#[derive(Debug)]
pub enum WidgetAcceleratorError {
    Map(crate::accelerator::AcceleratorMapError),
    Widget(WidgetError),
    Group(crate::accelerator::AcceleratorError),
    UnsupportedAction,
}

impl From<WidgetError> for WidgetAcceleratorError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::accelerator::AcceleratorError> for WidgetAcceleratorError {
    fn from(error: crate::accelerator::AcceleratorError) -> Self {
        Self::Group(error)
    }
}

// The epoch identifies the installed path, so a retired path's closure stays inert.
struct WidgetAcceleratorPath {
    epoch: OwnerId,
    path: String,
    group: crate::accelerator::AcceleratorGroup,
    closure: crate::accelerator::AcceleratorClosure,
}

#[derive(Clone, Copy)]
pub(crate) enum WidgetAccelPathPhase {
    Query,
    Activate,
}

pub(crate) type WidgetAccelPathCallback = dyn Fn(WidgetAccelPathPhase) -> Result<bool, WidgetError>;

#[derive(Default)]
pub(super) struct WidgetAccelerators {
    path: RefCell<Option<WidgetAcceleratorPath>>,
    actions: RefCell<BTreeMap<String, Rc<WidgetActivationCallback>>>,
    closures: RefCell<Vec<crate::accelerator::AcceleratorClosure>>,
    changed: Signal<WidgetState>,
}

impl Drop for WidgetAccelerators {
    fn drop(&mut self) {
        for closure in std::mem::take(self.closures.get_mut()) {
            if let Some(group) = closure.group() {
                group.disconnect_silently(&closure);
            }
        }
    }
}

impl WidgetState {
    fn supports_accelerator_action(&self, signal: &str) -> bool {
        if self
            .inner
            .navigation
            .accelerators
            .actions
            .borrow()
            .contains_key(signal)
        {
            return true;
        }
        match signal {
            "clicked" => self.attached_button().is_some(),
            name => self
                .activation_signal_name()
                .is_ok_and(|declared| declared == Some(name)),
        }
    }

    fn emit_accelerator_action(&self, signal: &str) -> Result<bool, WidgetError> {
        if !self.can_activate_accel(signal)? || self.is_destroyed() {
            return Ok(false);
        }
        let explicit = self
            .inner
            .navigation
            .accelerators
            .actions
            .borrow()
            .get(signal)
            .cloned();
        if let Some(callback) = explicit {
            callback()?;
            return Ok(true);
        }
        if self.activation_signal_name()? == Some(signal) {
            return self.activate();
        }
        match (signal, self.attached_button()) {
            ("clicked", Some(button)) => {
                button.clicked()?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Register an explicitly typed, zero-argument action for accelerator emission.
    /// Captures should retain weak widget references to avoid ownership cycles.
    pub fn set_accelerator_action(
        &self,
        name: &str,
        callback: Option<Rc<WidgetActivationCallback>>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if name.is_empty()
            || name == "activate"
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(WidgetError::HierarchyUnavailable);
        }
        let mut actions = self.inner.navigation.accelerators.actions.borrow_mut();
        let retired = match callback {
            Some(callback) => actions.insert(name.to_owned(), callback),
            None => actions.remove(name),
        };
        drop(actions);
        drop(retired);
        Ok(())
    }

    /// Built-in zero-argument actions are typed Rust dispatches. Group attachment
    /// to a Window remains explicit; arbitrary unregistered signal names reject.
    pub fn add_accelerator(
        &self,
        signal: &str,
        group: &crate::accelerator::AcceleratorGroup,
        key: crate::accelerator::AcceleratorKey,
        flags: crate::accelerator::AcceleratorFlags,
    ) -> Result<(), WidgetAcceleratorError> {
        self.ensure_live()?;
        if !self.supports_accelerator_action(signal) {
            return Err(WidgetAcceleratorError::UnsupportedAction);
        }
        let flags = crate::accelerator::AcceleratorFlags::from_bits(
            flags.bits() | crate::accelerator::AcceleratorFlags::LOCKED.bits(),
        )?;
        let accelerators = &self.inner.navigation.accelerators;
        let weak = self.downgrade();
        let signal = signal.to_owned();
        let closure = crate::accelerator::AcceleratorClosure::new(move |_| {
            weak.upgrade()
                .filter(|widget| !widget.is_destroyed())
                .is_some_and(|widget| widget.emit_accelerator_action(&signal).unwrap_or(false))
        });
        {
            let mut closures = accelerators.closures.borrow_mut();
            closures.retain(|closure| closure.group().is_some());
            closures.push(closure.clone());
        }
        if let Err(error) = group.connect(key, flags, &closure) {
            accelerators
                .closures
                .borrow_mut()
                .retain(|known| known.id() != closure.id());
            return Err(error.into());
        }
        accelerators.changed.emit(self);
        Ok(())
    }

    pub fn get_accel_path(&self) -> Option<String> {
        self.inner
            .navigation
            .accelerators
            .path
            .borrow()
            .as_ref()
            .map(|path| path.path.clone())
    }

    pub fn set_accel_path(
        &self,
        map: &crate::accelerator::AcceleratorMap,
        path: Option<&str>,
        group: Option<&crate::accelerator::AcceleratorGroup>,
    ) -> Result<(), WidgetAcceleratorError> {
        self.set_accel_path_for_action(map, path, group, None)
    }

    pub(crate) fn set_accel_path_for_action(
        &self,
        map: &crate::accelerator::AcceleratorMap,
        path: Option<&str>,
        group: Option<&crate::accelerator::AcceleratorGroup>,
        callback: Option<Rc<WidgetAccelPathCallback>>,
    ) -> Result<(), WidgetAcceleratorError> {
        self.ensure_live()?;
        let activation_signal = self
            .activation_signal_name()?
            .ok_or(WidgetAcceleratorError::UnsupportedAction)?;
        let accelerators = &self.inner.navigation.accelerators;
        let incoming = match path {
            None => None,
            Some(path) => {
                if !crate::accelerator::accelerator_path_valid(path) {
                    return Err(WidgetAcceleratorError::Map(
                        crate::accelerator::AcceleratorMapError::InvalidPath,
                    ));
                }
                let group = group.ok_or(WidgetError::HierarchyUnavailable)?.clone();
                accelerators
                    .closures
                    .borrow_mut()
                    .retain(|closure| closure.group().is_some());
                let key = crate::accelerator::AcceleratorKey {
                    keyval: 0,
                    modifiers: 0,
                };
                map.add_entry(path, key)
                    .map_err(WidgetAcceleratorError::Map)?;
                let epoch = OwnerId::new();
                let weak = self.downgrade();
                let closure = crate::accelerator::AcceleratorClosure::new(move |_| {
                    weak.upgrade().is_some_and(|widget| {
                        widget.activate_accel_path(epoch, activation_signal, callback.as_deref())
                    })
                });
                Some(WidgetAcceleratorPath {
                    epoch,
                    path: path.to_owned(),
                    group,
                    closure,
                })
            }
        };
        let connect = incoming
            .as_ref()
            .map(|path| (path.path.clone(), path.group.clone(), path.closure.clone()));
        if let Some(retired) = accelerators.path.replace(incoming) {
            accelerators
                .closures
                .borrow_mut()
                .retain(|known| known.id() != retired.closure.id());
            retired.group.disconnect(Some(&retired.closure));
        }
        if let Some((path, group, closure)) = connect {
            accelerators.closures.borrow_mut().push(closure.clone());
            group
                .connect_by_path(map, &path, &closure)
                .map_err(WidgetAcceleratorError::Map)?;
        }
        accelerators.changed.emit(self);
        Ok(())
    }

    // Accelerator activation of the accel path installed under epoch.
    fn activate_accel_path(
        &self,
        epoch: OwnerId,
        signal: &'static str,
        callback: Option<&WidgetAccelPathCallback>,
    ) -> bool {
        let installed = || {
            !self.is_destroyed()
                && self
                    .inner
                    .navigation
                    .accelerators
                    .path
                    .borrow()
                    .as_ref()
                    .is_some_and(|path| path.epoch == epoch)
        };
        if !installed() {
            return false;
        }
        let allowed = match callback {
            Some(callback) => self.query_can_activate_accel(signal, |_| {
                Ok(callback(WidgetAccelPathPhase::Query).unwrap_or(false))
            }),
            None => self.can_activate_accel(signal),
        };
        if !allowed.unwrap_or(false)
            || !installed()
            || !self
                .activation_signal_name()
                .is_ok_and(|current| current == Some(signal))
        {
            return false;
        }
        let activated = match callback {
            Some(callback) => callback(WidgetAccelPathPhase::Activate),
            None => self.activate(),
        };
        activated.unwrap_or(false)
    }

    pub fn list_accel_closures(&self) -> Vec<crate::accelerator::AcceleratorClosure> {
        self.inner
            .navigation
            .accelerators
            .closures
            .borrow()
            .iter()
            .filter(|closure| closure.group().is_some())
            .cloned()
            .collect()
    }

    pub fn remove_accelerator(
        &self,
        group: &crate::accelerator::AcceleratorGroup,
        key: crate::accelerator::AcceleratorKey,
    ) -> Result<bool, WidgetError> {
        self.ensure_live()?;
        let entries = group.query(key);
        let Some(closure) = self.list_accel_closures().into_iter().find(|closure| {
            entries
                .iter()
                .any(|entry| entry.closure.id() == closure.id())
        }) else {
            return Ok(false);
        };
        let removed = group.disconnect(Some(&closure));
        if !self.is_destroyed() {
            self.inner.navigation.accelerators.changed.emit(self);
        }
        Ok(removed)
    }

    pub(super) fn clear_accelerators(&self) {
        let accelerators = &self.inner.navigation.accelerators;
        drop(accelerators.path.replace(None));
        let closures = accelerators.closures.take();
        for closure in closures {
            if let Some(group) = closure.group() {
                group.disconnect(Some(&closure));
            }
        }
    }

    pub fn connect_accel_closures_changed(
        &self,
        callback: impl Fn(&WidgetState) + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.connect_live(&self.inner.navigation.accelerators.changed, callback)
    }

    pub fn disconnect_accel_closures_changed(&self, handler: HandlerId) -> bool {
        self.inner
            .navigation
            .accelerators
            .changed
            .disconnect(handler)
    }
}

impl WidgetState {
    pub(crate) fn event_native_window(
        &self,
    ) -> Result<Option<crate::gdk_window::GdkWindow>, WidgetNativeError> {
        self.native_or_parent_window()
    }

    pub(crate) fn bind_event_coordinates(
        &self,
        coordinates: &crate::event_controller::EventCoordinates,
    ) -> Result<(), crate::event_controller::ControllerError> {
        self.ensure_live()?;
        if self
            .event_coordinates()?
            .is_some_and(|current| !current.same_domain(coordinates))
        {
            return Err(crate::event_controller::ControllerError::InvalidEvent);
        }
        *self.inner.event_coordinates.borrow_mut() = Some(coordinates.downgrade());
        Ok(())
    }

    pub(crate) fn event_coordinates(
        &self,
    ) -> Result<
        Option<crate::event_controller::EventCoordinates>,
        crate::event_controller::ControllerError,
    > {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            let bound = widget.inner.event_coordinates.borrow().clone();
            if let Some(coordinates) = bound.and_then(|bound| bound.upgrade()) {
                return Ok(Some(coordinates));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(None)
    }
}

// Native selection request and notify events for the widget's window, as GDK delivers them.
impl WidgetState {
    /// gtk_main_do_event delivery of a native SelectionRequest or SelectionNotify: the atoms are
    /// named, then the GDK selection event runs through the event signals and class default.
    pub(super) async fn deliver_selection_event(
        &self,
        display: &crate::gdk_desktop::GdkNativeDisplay,
        kind: GdkEventType,
        selection: u32,
        target: u32,
        property: Option<u32>,
        time: u32,
        requestor: u32,
    ) -> Result<bool, WidgetSelectionError> {
        let _body = self
            .capture_owning_body()
            .map_err(WidgetSelectionError::Widget)?;
        let window = self.get_window().ok_or(WidgetSelectionError::Stale)?;
        let worker = display.worker();
        let mut atoms = crate::gdk_values::GdkAtomTable::new();
        let selection = selection_event_atom(&worker, &mut atoms, selection).await?;
        let target = selection_event_atom(&worker, &mut atoms, target).await?;
        let property = match property {
            Some(id) => Some(selection_event_atom(&worker, &mut atoms, id).await?),
            None => None,
        };
        let requestor =
            crate::gdk_device::GdkDeviceWindow::new(&display.identity(), u64::from(requestor))
                .map_err(|error| {
                    WidgetSelectionError::Native(Box::new(WidgetNativeError::Native(
                        crate::gdk_window::GdkWindowError::Device(error),
                    )))
                })?;
        let event_window = WidgetSelectionContext::event_window(display, &window).await?;
        let mut event = GdkEvent::new(kind);
        event
            .set_window(Some(event_window))
            .map_err(WidgetSelectionError::Event)?;
        event
            .set_payload(GdkEventPayload::Selection {
                selection: Some(selection),
                target: Some(target),
                property,
                time,
                requestor: Some(requestor),
            })
            .map_err(WidgetSelectionError::Event)?;
        Ok(self.emit_event(&event, true))
    }

    /// _gtk_selection_request: a request for a selection this widget owns in one of its selection
    /// contexts is answered on the widget runtime; other requests stay unhandled.
    pub fn selection_request_event_default(&self, event: &WidgetEvent) -> bool {
        let GdkEventPayload::Selection {
            selection: Some(selection),
            target: Some(target),
            property,
            time,
            requestor: Some(requestor),
        } = event.event.payload()
        else {
            return false;
        };
        let Some(window) = self.get_window() else {
            return false;
        };
        let Some(display) = window.native_display().native_desktop() else {
            return false;
        };
        let context = self
            .inner
            .selection
            .contexts
            .borrow()
            .iter()
            .find(|context| {
                context
                    .selection_owner(&display.identity(), selection)
                    .and_then(|owner| owner.widget)
                    .is_some_and(|owner| owner.shares_state_with(self))
            })
            .cloned();
        let (Some(context), Ok(requestor_window)) = (context, u32::try_from(requestor.native_id()))
        else {
            return false;
        };
        let Some(runtime) = self.current_event_runtime().ok().flatten() else {
            return false;
        };
        let widget = self.clone();
        let names = (selection.clone(), target.clone(), property.clone());
        let time = *time;
        runtime.context().spawn_local(async move {
            let worker = display.worker();
            let (selection, target, property) = names;
            let request = async {
                let property = match property {
                    Some(property) => Some(intern_id(&worker, property.as_str()).await?),
                    None => None,
                };
                Ok::<_, WidgetSelectionError>(crate::x11::X11SelectionRequestEvent {
                    time_ms: time,
                    owner_window: window.native_window().id(),
                    requestor_window,
                    selection: intern_id(&worker, selection.as_str()).await?,
                    target: intern_id(&worker, target.as_str()).await?,
                    property,
                })
            };
            if let Ok(request) = request.await {
                let _ = context.serve_request(&widget, &display, request).await;
            }
        });
        true
    }

    /// _gtk_selection_notify: the reply to this widget's pending retrieval of the same selection
    /// is read from the GDK_SELECTION property, including INCR transfers; others stay unhandled.
    pub fn selection_notify_event_default(&self, event: &WidgetEvent) -> bool {
        let GdkEventPayload::Selection {
            selection: Some(selection),
            target: Some(target),
            property,
            time,
            requestor: Some(requestor),
        } = event.event.payload()
        else {
            return false;
        };
        let pending = self.pending_retrieval_selection();
        if pending.is_none_or(|pending| pending.name() != selection.as_str()) {
            return false;
        }
        let Some(display) = self
            .get_window()
            .and_then(|window| window.native_display().native_desktop())
        else {
            return false;
        };
        let (Some(runtime), Ok(requestor_window)) = (
            self.current_event_runtime().ok().flatten(),
            u32::try_from(requestor.native_id()),
        ) else {
            return false;
        };
        let widget = self.clone();
        let names = (selection.clone(), target.clone(), property.is_some());
        let time = *time;
        runtime.context().spawn_local(async move {
            let worker = display.worker();
            let (selection, target, answered) = names;
            let atoms = async {
                let property =
                    super::dnd::selection_intern(&worker, super::dnd::SELECTION_PROPERTY).await?;
                let incr =
                    super::dnd::selection_intern(&worker, super::dnd::SELECTION_INCR).await?;
                let reply = crate::x11::X11SelectionNotifyEvent {
                    time_ms: time,
                    requestor_window,
                    selection: intern_id(&worker, selection.as_str()).await?,
                    target: intern_id(&worker, target.as_str()).await?,
                    property: answered.then_some(property.id()),
                };
                Ok::<_, WidgetSelectionError>((reply, property, incr))
            };
            if let Ok((reply, property, incr)) = atoms.await {
                widget
                    .receive_selection_notify(&display, reply, property, incr)
                    .await;
            }
        });
        true
    }
}

async fn selection_event_atom(
    worker: &crate::x11_worker::X11Worker,
    atoms: &mut crate::gdk_values::GdkAtomTable,
    id: u32,
) -> Result<crate::gdk_values::GdkAtom, WidgetSelectionError> {
    let name = super::dnd::selection_atom_name(worker, id).await?;
    atoms
        .intern(name.name(), false)
        .map_err(|_| WidgetSelectionError::InvalidSelection)
}

async fn intern_id(
    worker: &crate::x11_worker::X11Worker,
    name: &str,
) -> Result<u32, WidgetSelectionError> {
    Ok(super::dnd::selection_intern(worker, name).await?.id())
}
