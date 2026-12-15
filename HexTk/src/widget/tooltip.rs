//! Module: hex_toolkit::widget::tooltip
//! Purpose: WidgetState tooltips, the display tooltip service, help and accessibility.
//! Created: 2026-10-05
//! Architecture: Tooltip state and the display tooltip service (hover, browse and keyboard
//! modes, popup placement) attach to WidgetInner; the EventRuntime forwards dispatched events.
//! Accessible objects are created lazily through the accessibility module.
//! GTK3.24.52 gtkwidget, gtklabel, gtkbutton and gtkmnemonichash semantics derive
//! from GTK contributors, LGPL-2.0-or-later. Notification ordering follows GLib
//! 2.84 gobject/gsignal, LGPL-2.1-or-later; no legacy implementation is bundled.

use super::*;

#[derive(Default)]
pub(super) struct WidgetTooltipState {
    pub(super) enabled: bool,
    pub(super) markup: Option<String>,
    literal_text: Option<String>,
    pub(super) window: Option<crate::window::Window>,
    service: Option<WidgetTooltipService>,
}

#[derive(Clone)]
pub struct WidgetTooltipQuery {
    pub widget: WidgetState,
    pub x: i32,
    pub y: i32,
    pub keyboard: bool,
    pub tooltip: crate::tooltip::Tooltip,
}

#[derive(Debug)]
pub enum WidgetTooltipError {
    Widget(WidgetError),
    Content(crate::tooltip::TooltipError),
    Cause(Box<dyn std::error::Error>),
    MissingService,
    Source(String),
    /// The widget, display or service binding does not match the request.
    Stale,
}

impl std::fmt::Display for WidgetTooltipError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "widget tooltip: {self:?}")
    }
}

impl WidgetTooltipError {
    pub(crate) fn from_source(error: impl std::error::Error + 'static) -> Self {
        Self::Cause(Box::new(error))
    }
}

impl std::error::Error for WidgetTooltipError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Content(error) => Some(error),
            Self::Cause(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl From<WidgetError> for WidgetTooltipError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

fn source_error(error: impl std::fmt::Display) -> WidgetTooltipError {
    WidgetTooltipError::Source(error.to_string())
}

impl WidgetState {
    pub fn get_has_tooltip(&self) -> bool {
        self.inner.tooltip.borrow().enabled
    }

    pub fn set_has_tooltip(&self, enabled: bool) -> Result<(), WidgetError> {
        let previous = std::mem::replace(&mut self.inner.tooltip.borrow_mut().enabled, enabled);
        if previous != enabled {
            self.select_tooltip_events(enabled);
            self.notify_property("has-tooltip");
        }
        Ok(())
    }

    // gtk_widget_real_set_has_tooltip: enabling selects pointer motion and leave events, through
    // add_events for a windowed widget or directly on a realized shared window.
    fn select_tooltip_events(&self, enabled: bool) {
        use crate::gdk_event::GdkEventMask;
        if !enabled || self.is_destroyed() {
            return;
        }
        let mask = GdkEventMask::LEAVE_NOTIFY.union(GdkEventMask::POINTER_MOTION);
        let has_window = self.get_has_window();
        if has_window {
            let events = &self.inner.input_policy.events;
            events.set(events.get().union(mask));
            self.notify_property("events");
        }
        if !self.get_realized() {
            return;
        }
        let Ok(Some(context)) = self.native_work_context() else {
            return;
        };
        let weak = self.downgrade();
        context.spawn_local(async move {
            let Some(widget) = weak.upgrade() else {
                return;
            };
            if has_window {
                let _ = widget.synchronize_native_input().await;
            } else if let Some(window) = widget.get_window() {
                let _ = window.merge_event_mask(mask).await;
            }
        });
    }

    pub fn get_tooltip_text(&self) -> Option<String> {
        let state = self.inner.tooltip.borrow();
        if let Some(literal) = &state.literal_text {
            return Some(literal.clone());
        }
        state.markup.as_deref().and_then(|markup| {
            crate::text_markup::TextMarkup::parse_for_text(markup)
                .ok()
                .map(crate::text_markup::TextMarkup::into_text)
        })
    }

    pub fn get_tooltip_markup(&self) -> Option<String> {
        self.inner.tooltip.borrow().markup.clone()
    }

    pub fn set_tooltip_text(&self, text: Option<&str>) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let literal = text.filter(|text| !text.is_empty()).map(str::to_owned);
        let markup = literal.as_deref().map(crate::text_markup::escape_text);
        let literal = literal.map(|text| text.replace("\r\n", "\n").replace('\r', "\n"));
        self.set_tooltip_content(markup, literal, "tooltip-text");
        if self.is_visible() {
            self.queue_tooltip_query();
        }
        Ok(())
    }

    pub fn set_tooltip_markup(&self, markup: Option<&str>) -> Result<(), WidgetError> {
        self.ensure_live()?;
        let markup = markup
            .filter(|markup| !markup.is_empty())
            .map(str::to_owned);
        self.set_tooltip_content(markup, None, "tooltip-markup");
        if self.is_visible() {
            self.queue_tooltip_query();
        }
        Ok(())
    }

    fn set_tooltip_content(
        &self,
        markup: Option<String>,
        literal: Option<String>,
        property: &'static str,
    ) {
        // GTK sets the content through g_object_set: has-tooltip queues inside set_property and
        // the content property after it, so the content notification is emitted first.
        let _freeze = self.freeze_property_notify();
        let (enabled, enabled_changed) = {
            let mut state = self.inner.tooltip.borrow_mut();
            let enabled = markup.is_some() || state.window.is_some();
            let changed = state.enabled != enabled;
            state.markup = markup;
            state.literal_text = literal;
            state.enabled = enabled;
            (enabled, changed)
        };
        if enabled_changed {
            self.select_tooltip_events(enabled);
            self.notify_property("has-tooltip");
        }
        self.notify_property(property);
    }

    pub fn get_tooltip_window(&self) -> Option<crate::window::Window> {
        self.inner
            .tooltip
            .borrow()
            .window
            .clone()
            .filter(|window| !window.widget().is_destroyed())
    }

    pub fn set_tooltip_window(
        &self,
        window: Option<&crate::window::Window>,
    ) -> Result<(), WidgetError> {
        self.ensure_live()?;
        if let Some(window) = window {
            window.widget().ensure_live()?;
            if window.widget().shares_state_with(self) {
                return Err(WidgetError::ParentCycle);
            }
        }
        let (retired, enabled, changed) = {
            let mut state = self.inner.tooltip.borrow_mut();
            let enabled = window.is_some() || state.markup.is_some();
            let changed = state.enabled != enabled;
            state.enabled = enabled;
            let retired = std::mem::replace(&mut state.window, window.cloned());
            (retired, enabled, changed)
        };
        drop(retired);
        if changed {
            self.select_tooltip_events(enabled);
            self.notify_property("has-tooltip");
        }
        if enabled && self.is_visible() {
            self.queue_tooltip_query();
        }
        Ok(())
    }

    // A direct query of a visible widget with a tooltip; a pointer query also needs the point
    // inside the tip area the handler set.
    pub fn query_tooltip(
        &self,
        x: i32,
        y: i32,
        keyboard: bool,
        tooltip: &crate::tooltip::Tooltip,
    ) -> Result<bool, WidgetTooltipError> {
        self.ensure_ancestry_live()?;
        if !self.is_effectively_visible() || !self.get_has_tooltip() {
            return Ok(false);
        }
        let accepted = self.emit_query_tooltip(x, y, keyboard, tooltip)?;
        Ok(accepted && (keyboard || tooltip.contains_pointer(x, y)))
    }

    // gtk_widget_query_tooltip: handlers run before the class handler until one handles it.
    pub(super) fn emit_query_tooltip(
        &self,
        x: i32,
        y: i32,
        keyboard: bool,
        tooltip: &crate::tooltip::Tooltip,
    ) -> Result<bool, WidgetTooltipError> {
        self.ensure_ancestry_live()?;
        let query = WidgetTooltipQuery {
            widget: self.clone(),
            x,
            y,
            keyboard,
            tooltip: tooltip.clone(),
        };
        Ok(self.inner.query_tooltip.emit_handled(&query).is_some()
            || self.inner.class.query_tooltip(&query)?)
    }

    pub fn query_tooltip_default(
        &self,
        query: &WidgetTooltipQuery,
    ) -> Result<bool, WidgetTooltipError> {
        self.ensure_live()?;
        let Some(markup) = self.get_tooltip_markup() else {
            return Ok(false);
        };
        let literal = self.inner.tooltip.borrow().literal_text.clone();
        match literal {
            Some(literal) => query.tooltip.set_text(Some(&literal)),
            None => query.tooltip.set_markup(Some(&markup)),
        }
        .map_err(WidgetTooltipError::Content)?;
        Ok(true)
    }

    pub fn connect_query_tooltip(
        &self,
        callback: impl Fn(&WidgetTooltipQuery) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.query_tooltip.connect(callback))
    }

    pub fn disconnect_query_tooltip(&self, id: HandlerId) -> bool {
        self.inner.query_tooltip.disconnect(id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetHelpType {
    Tooltip,
    WhatsThis,
}

#[derive(Clone)]
pub struct WidgetHelpRequest {
    pub widget: WidgetState,
    pub kind: WidgetHelpType,
}

type WidgetTooltipPosition = dyn Fn(&WidgetState) -> Result<Option<(i32, i32)>, WidgetTooltipError>;

/// gtktooltip.c delays in milliseconds: the first hover, a hover while browse mode is on, and
/// the time after a hide before browse mode ends.
pub const TOOLTIP_HOVER_TIMEOUT_MS: u64 = 500;
pub const TOOLTIP_BROWSE_TIMEOUT_MS: u64 = 60;
pub const TOOLTIP_BROWSE_DISABLE_TIMEOUT_MS: u64 = 500;

// gtk_tooltip_position policy in logical pixels: the anchor padding, the cursor allowance above
// which padding grows, the farthest horizontal pointer offset and the tallest pointer anchor.
const TOOLTIP_ANCHOR_PADDING: i32 = 4;
const TOOLTIP_CURSOR_ALLOWANCE: i32 = 32;
const TOOLTIP_MAX_POINTER_DISTANCE: i32 = 32;
const TOOLTIP_MAX_ICON_SIZE: i32 = 48;
const TOOLTIP_ICON_PADDING: i32 = 8;
const TOOLTIP_ENABLE_SETTING: &str = "gtk-enable-tooltips";
const TOOLTIP_CURSOR_SIZE_SETTING: &str = "gtk-cursor-theme-size";
const TOOLTIP_BACKGROUND_CLASS: &str = "background";

// A visible tooltip follows its anchor's allocation, backing scale and toplevel position.
// Callbacks retain only weak owners; hiding or replacing the tooltip disconnects all watches.
struct TooltipAnchorWatch {
    widget: WeakWidgetState,
    scale: HandlerId,
    allocation: HandlerId,
    parent: crate::gdk_window::GdkWindow,
    configure: HandlerId,
    lifecycle: HandlerId,
    popup: crate::window::WeakWindow,
    popup_lifecycle: HandlerId,
    screen: Option<crate::gdk_desktop::GdkNativeScreen>,
    monitors: Option<HandlerId>,
}

impl Drop for TooltipAnchorWatch {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_scale_changed(self.scale);
            widget.disconnect_size_allocate(self.allocation);
            widget.disconnect_changed(self.lifecycle);
        }
        self.parent.disconnect_event(self.configure);
        if let Some(window) = self.popup.upgrade() {
            window.widget().disconnect_changed(self.popup_lifecycle);
        }
        if let (Some(screen), Some(handler)) = (&self.screen, self.monitors) {
            screen.disconnect(handler);
        }
    }
}

struct TooltipServiceInner {
    display: crate::gdk_desktop::GdkDisplay,
    runtime: crate::context::WeakEventRuntime,
    position: Box<WidgetTooltipPosition>,
    tooltip: crate::tooltip::Tooltip,
    window: crate::window::Window,
    native_popup: RefCell<Option<crate::window::WindowNativePopup>>,
    active: Cell<bool>,
    keyboard_mode: Cell<bool>,
    keyboard_widget: RefCell<Option<WeakWidgetState>>,
    tooltip_widget: RefCell<Option<WeakWidgetState>>,
    current_window: RefCell<Option<crate::window::WeakWindow>>,
    browse_mode: Cell<bool>,
    popup_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    browse_timer: RefCell<Option<crate::context::RuntimeTimer>>,
    query_queued: Cell<bool>,
    placement: RefCell<Option<crate::context::TaskId>>,
    placement_generation: Cell<crate::identity::OwnerId>,
    // A placement creating its popup window is never canceled: dropping the creation destroys
    // the half-created window. Newer placements wait in `deferred` until the creation ends.
    creating: Cell<bool>,
    deferred: RefCell<Option<DeferredPlacement>>,
    anchor_watch: RefCell<Option<TooltipAnchorWatch>>,
    error: RefCell<Option<WidgetTooltipError>>,
}

// A placement requested while a popup creation is in flight, held weakly with its generation.
struct DeferredPlacement {
    widget: WeakWidgetState,
    window: crate::window::WeakWindow,
    device: Option<crate::gdk_device::GdkDevice>,
    generation: crate::identity::OwnerId,
}

// Clears the creating flag however the creation ends, including a dropped placement task.
struct PopupCreation(std::rc::Weak<TooltipServiceInner>);

impl Drop for PopupCreation {
    fn drop(&mut self) {
        if let Some(inner) = self.0.upgrade() {
            inner.creating.set(false);
        }
    }
}

/// The display's current tooltip (GtkTooltip) with its popup window, timers and keyboard mode;
/// the EventRuntime forwards events and widgets find it through their ancestry binding.
#[derive(Clone)]
pub struct WidgetTooltipService(Rc<TooltipServiceInner>);

impl WidgetTooltipService {
    /// The position provider returns the focus device's pointer in the widget's window, or None
    /// when no device drives the focus change.
    pub fn new(
        display: &crate::gdk_desktop::GdkDisplay,
        runtime: &crate::context::EventRuntime,
        position: impl Fn(&WidgetState) -> Result<Option<(i32, i32)>, WidgetTooltipError> + 'static,
    ) -> Result<Self, WidgetTooltipError> {
        Self::with_environment(display, runtime, position, None)
    }

    pub(crate) fn with_environment(
        display: &crate::gdk_desktop::GdkDisplay,
        runtime: &crate::context::EventRuntime,
        position: impl Fn(&WidgetState) -> Result<Option<(i32, i32)>, WidgetTooltipError> + 'static,
        environment: Option<&crate::window_group::WindowEnvironment>,
    ) -> Result<Self, WidgetTooltipError> {
        if display.is_closed() {
            return Err(WidgetTooltipError::Stale);
        }
        let tooltip = crate::tooltip::Tooltip::new();
        let window = crate::window::Window::with_type_environment(
            crate::window::WindowType::Popup,
            &environment
                .map(|scope| scope.detached_popup_environment())
                .unwrap_or_default(),
        )
        .map_err(source_error)?;
        window
            .set_child(Some(&OwnedWidget::new(tooltip.clone())))
            .map_err(source_error)?;
        tooltip_window_style(&window)?;
        tooltip.widget().show()?;
        Ok(Self(Rc::new(TooltipServiceInner {
            display: display.clone(),
            runtime: runtime.downgrade(),
            position: Box::new(position),
            tooltip,
            window,
            native_popup: RefCell::new(None),
            active: Cell::new(false),
            keyboard_mode: Cell::new(false),
            keyboard_widget: RefCell::new(None),
            tooltip_widget: RefCell::new(None),
            current_window: RefCell::new(None),
            browse_mode: Cell::new(false),
            popup_timer: RefCell::new(None),
            browse_timer: RefCell::new(None),
            query_queued: Cell::new(false),
            placement: RefCell::new(None),
            placement_generation: Cell::new(crate::identity::OwnerId::new()),
            creating: Cell::new(false),
            deferred: RefCell::new(None),
            anchor_watch: RefCell::new(None),
            error: RefCell::new(None),
        })))
    }

    /// A position provider that knows no focus device: keyboard-mode focus queries show nothing.
    pub fn no_focus_position(
        _widget: &WidgetState,
    ) -> Result<Option<(i32, i32)>, WidgetTooltipError> {
        Ok(None)
    }

    /// gtk_init's provider (_gtk_tooltip_focus_in): the current event's device (a keyboard's
    /// paired pointer) in the widget's window; None outside an event or without a window.
    pub fn focus_device_position(
        widget: &WidgetState,
    ) -> Result<Option<(i32, i32)>, WidgetTooltipError> {
        let Some(runtime) = widget.current_event_runtime()? else {
            return Ok(None);
        };
        let device = runtime.get_current_event_device().and_then(|device| {
            if device.get_source() == crate::gdk_device::GdkInputSource::Keyboard {
                device.get_associated_device()
            } else {
                Some(device)
            }
        });
        let (Some(device), Some(window)) = (device, widget.get_window()) else {
            return Ok(None);
        };
        let position = window
            .native_display()
            .worker()
            .wait_native(window.get_device_position(&device))
            .map_err(WidgetTooltipError::from_source)?
            .map_err(WidgetTooltipError::from_source)?;
        Ok(Some((position.x, position.y)))
    }

    pub fn display(&self) -> &crate::gdk_desktop::GdkDisplay {
        &self.0.display
    }

    pub fn tooltip(&self) -> crate::tooltip::Tooltip {
        self.0.tooltip.clone()
    }

    pub fn tooltip_window(&self) -> crate::window::Window {
        self.0.window.clone()
    }

    pub fn keyboard_mode_enabled(&self) -> bool {
        self.0.keyboard_mode.get() && !self.0.display.is_closed()
    }

    pub fn browse_mode_enabled(&self) -> bool {
        self.0.browse_mode.get()
    }

    /// The widget whose tooltip is visible, if any.
    pub fn tooltip_widget(&self) -> Option<WidgetState> {
        let widget = self.0.tooltip_widget.borrow().clone();
        widget.and_then(|widget| widget.upgrade())
    }

    pub fn current_window(&self) -> Option<crate::window::Window> {
        let window = self.0.current_window.borrow().clone();
        window
            .and_then(|window| window.upgrade())
            .filter(|window| !window.widget().is_destroyed())
    }

    /// GTK_TOOLTIP_VISIBLE: a current window exists and is visible.
    pub fn is_visible(&self) -> bool {
        self.current_window()
            .is_some_and(|window| window.widget().is_visible())
    }

    pub fn take_error(&self) -> Option<WidgetTooltipError> {
        self.0.error.borrow_mut().take()
    }

    fn record(&self, result: Result<(), WidgetTooltipError>) {
        if let Err(error) = result {
            drop(self.0.error.replace(Some(error)));
        }
    }

    fn runtime(&self) -> Result<crate::context::EventRuntime, WidgetTooltipError> {
        self.0.runtime.upgrade().ok_or(WidgetTooltipError::Stale)
    }

    // The widget must share the service's open display and resolve this service from its ancestry.
    fn check_widget(&self, widget: &WidgetState) -> Result<(), WidgetTooltipError> {
        widget.ensure_ancestry_live()?;
        let display = widget.get_display().map_err(source_error)?;
        let bound = widget
            .tooltip_service()?
            .is_some_and(|service| Rc::ptr_eq(&service.0, &self.0));
        if self.0.display.is_closed() || display != self.0.display || !bound {
            return Err(WidgetTooltipError::Stale);
        }
        Ok(())
    }

    /// _gtk_tooltip_handle_event after dispatch: presses and scrolls hide; motion and crossings
    /// requery and restart the delay, or hide when the pointer left the widget or tip area.
    pub fn handle_event(&self, event: &crate::gdk_event::GdkEvent) {
        use crate::gdk_event::GdkEventType as T;
        let kind = event.get_event_type();
        let relevant = matches!(
            kind,
            T::EnterNotify
                | T::LeaveNotify
                | T::ButtonPress
                | T::DoubleButtonPress
                | T::TripleButtonPress
                | T::KeyPress
                | T::DragEnter
                | T::GrabBroken
                | T::MotionNotify
                | T::TouchUpdate
                | T::Scroll
        );
        if !relevant || !self.tooltips_enabled(event) {
            return;
        }
        let found = self.find_topmost_widget(event);
        if self.0.keyboard_mode.get() {
            let widget = self.0.keyboard_widget.borrow().clone();
            let Some(widget) = widget.and_then(|widget| widget.upgrade()) else {
                return;
            };
            let (x, y) = found.as_ref().map_or((0, 0), |(_, x, y)| (*x, *y));
            match self.run_requery(&widget, x, y) {
                Ok(Some(_)) => self.start_delay(),
                Ok(None) => self.hide_tooltip(),
                Err(error) => self.record(Err(error)),
            }
            return;
        }
        let Some((widget, x, y)) = found else {
            if self.0.active.get() {
                self.hide_tooltip();
            }
            return;
        };
        match kind {
            T::ButtonPress
            | T::DoubleButtonPress
            | T::TripleButtonPress
            | T::KeyPress
            | T::DragEnter
            | T::GrabBroken
            | T::Scroll => self.hide_tooltip(),
            T::MotionNotify | T::EnterNotify | T::LeaveNotify if self.0.active.get() => {
                let tip_area = self.0.tooltip.tip_area();
                let (supplier, x, y) = match self.run_requery_at(&widget, x, y) {
                    Ok(result) => result,
                    Err(error) => {
                        self.record(Err(error));
                        return;
                    }
                };
                // A leave notify overrides the query result, as in GTK.
                let mut hide = kind == T::LeaveNotify;
                if self.is_visible() {
                    let current = self.tooltip_widget();
                    hide |= match (supplier.as_ref(), current.as_ref()) {
                        (Some(supplier), Some(current)) => !supplier.shares_state_with(current),
                        (None, None) => false,
                        _ => true,
                    };
                }
                if let Some(area) = tip_area {
                    hide |= !rectangle_contains(&area, x, y);
                }
                if hide {
                    self.hide_tooltip();
                } else {
                    self.start_delay();
                }
            }
            T::MotionNotify | T::EnterNotify | T::LeaveNotify => {
                self.0.active.set(true);
                self.start_delay();
            }
            _ => {}
        }
    }

    // tooltips_enabled: a source device that is not a touchscreen, and the screen setting.
    fn tooltips_enabled(&self, event: &crate::gdk_event::GdkEvent) -> bool {
        let Some(device) = event.get_source_device() else {
            return false;
        };
        if device.get_source() == crate::gdk_device::GdkInputSource::Touchscreen
            || device.get_display() != self.0.display
        {
            return false;
        }
        self.runtime()
            .ok()
            .and_then(|runtime| runtime.get_event_widget(event))
            .is_none_or(|widget| widget.setting_boolean(TOOLTIP_ENABLE_SETTING, true))
    }

    // find_topmost_widget_coords_from_event: the event window's widget, descended through
    // drawable children containing the point; coordinates are relative to its allocation.
    fn find_topmost_widget(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Option<(WidgetState, i32, i32)> {
        let runtime = self.runtime().ok()?;
        let event_widget = runtime.get_event_widget(event)?;
        let point = runtime
            .event_coordinates()
            .point(event, &event_widget)
            .ok()?;
        let (mut widget, mut x, mut y) = (event_widget, point.x as i32, point.y as i32);
        while let Some((child, child_x, child_y)) = child_at(&widget, x, y) {
            (widget, x, y) = (child, child_x, child_y);
        }
        let allocation = widget.allocation();
        (x >= 0 && x < allocation.width && y >= 0 && y < allocation.height)
            .then_some((widget, x, y))
    }

    // gtk_tooltip_run_requery: reset the shared Tooltip, then query the widget and each ancestor
    // with translated coordinates until one handles it; an unreset custom widget is cleared.
    fn run_requery_at(
        &self,
        origin: &WidgetState,
        mut x: i32,
        mut y: i32,
    ) -> Result<(Option<WidgetState>, i32, i32), WidgetTooltipError> {
        let tooltip = &self.0.tooltip;
        tooltip.reset().map_err(WidgetTooltipError::Content)?;
        let keyboard = self.0.keyboard_mode.get();
        let mut current = Some(origin.clone());
        let mut supplier = None;
        while let Some(widget) = current {
            if widget.get_has_tooltip() && widget.emit_query_tooltip(x, y, keyboard, tooltip)? {
                supplier = Some(widget);
                break;
            }
            let parent = widget.checked_container_parent()?;
            if let Some(parent) = &parent {
                if let Some(position) = widget.translate_coordinates(parent, x, y)? {
                    (x, y) = position;
                }
            }
            current = parent;
        }
        if !tooltip.custom_was_reset() {
            tooltip
                .set_custom(None)
                .map_err(WidgetTooltipError::Content)?;
        }
        Ok((supplier, x, y))
    }

    fn run_requery(
        &self,
        origin: &WidgetState,
        x: i32,
        y: i32,
    ) -> Result<Option<WidgetState>, WidgetTooltipError> {
        Ok(self.run_requery_at(origin, x, y)?.0)
    }

    // gtk_tooltip_start_delay: a hidden tooltip pops up after the hover or browse delay.
    fn start_delay(&self) {
        if self.is_visible() {
            return;
        }
        drop(self.0.popup_timer.take());
        let delay = if self.0.browse_mode.get() {
            TOOLTIP_BROWSE_TIMEOUT_MS
        } else {
            TOOLTIP_HOVER_TIMEOUT_MS
        };
        let weak = Rc::downgrade(&self.0);
        let timer = self.timeout(delay, move || {
            if let Some(inner) = weak.upgrade() {
                let service = WidgetTooltipService(inner);
                drop(service.0.popup_timer.take());
                let result = service.show_tooltip();
                service.record(result);
            }
        });
        match timer {
            Ok(timer) => drop(self.0.popup_timer.replace(Some(timer))),
            Err(error) => self.record(Err(error)),
        }
    }

    fn timeout(
        &self,
        milliseconds: u64,
        callback: impl FnMut() + 'static,
    ) -> Result<crate::context::RuntimeTimer, WidgetTooltipError> {
        self.runtime()?
            .timing_service()
            .and_then(|service| service.upgrade())
            .ok_or(WidgetTooltipError::MissingService)?
            .timeout(milliseconds, callback)
            .map_err(WidgetTooltipError::from_source)
    }

    // gtk_tooltip_show_tooltip: keyboard mode queries the keyboard widget at (-1, -1); pointer
    // mode finds the widget under the pointer. Placement and mapping run on the runtime context.
    fn show_tooltip(&self) -> Result<(), WidgetTooltipError> {
        let (origin, x, y, device) = if self.0.keyboard_mode.get() {
            let widget = self.0.keyboard_widget.borrow().clone();
            match widget.and_then(|widget| widget.upgrade()) {
                Some(widget) => (widget, -1, -1, None),
                None => return Ok(()),
            }
        } else {
            let Some(event) = self.pointer_motion_event()? else {
                return Ok(());
            };
            let device = event.get_source_device();
            match self.find_topmost_widget(&event) {
                Some((widget, x, y)) => (widget, x, y, device),
                None => return Ok(()),
            }
        };
        let Some(supplier) = self.run_requery(&origin, x, y)? else {
            return Ok(());
        };
        let window = match self.current_window() {
            Some(window) => window,
            None => {
                let window = supplier
                    .get_tooltip_window()
                    .unwrap_or_else(|| self.0.window.clone());
                self.0.current_window.replace(Some(window.downgrade()));
                window
            }
        };
        self.0.tooltip_widget.replace(Some(supplier.downgrade()));
        self.0.browse_mode.set(true);
        drop(self.0.browse_timer.take());
        self.watch_anchor(&supplier, &window, device.as_ref())?;
        self.schedule_placement(supplier, window, device)
    }

    fn watch_anchor(
        &self,
        widget: &WidgetState,
        window: &crate::window::Window,
        device: Option<&crate::gdk_device::GdkDevice>,
    ) -> Result<(), WidgetTooltipError> {
        drop(self.0.anchor_watch.take());
        let parent = widget
            .get_toplevel()?
            .get_window()
            .ok_or(WidgetTooltipError::Stale)?;
        let weak = Rc::downgrade(&self.0);
        let anchor = widget.downgrade();
        let popup = window.downgrade();
        let device = device.cloned();
        let reposition = Rc::new(move || {
            let (Some(inner), Some(widget), Some(window)) =
                (weak.upgrade(), anchor.upgrade(), popup.upgrade())
            else {
                return;
            };
            let service = WidgetTooltipService(inner);
            if window.widget().is_destroyed()
                || !widget.is_effectively_visible()
                || !service
                    .tooltip_widget()
                    .is_some_and(|current| current.shares_state_with(&widget))
                || !service
                    .current_window()
                    .is_some_and(|current| current.widget().shares_state_with(&window.widget()))
            {
                return;
            }
            service.record(service.schedule_placement(widget, window, device.clone()));
        });
        let callback = reposition.clone();
        let allocation = widget.connect_size_allocate(move |_| callback())?;
        let callback = reposition.clone();
        let scale = widget.connect_scale_changed(move |_| callback());
        let callback = reposition.clone();
        let previous = Cell::new(None);
        let source = parent.native_window().id();
        let configure = parent.connect_event(move |event| {
            if let crate::x11::X11EventKind::Configure {
                window, geometry, ..
            } = event.kind
            {
                if window == source && previous.replace(Some(geometry)) != Some(geometry) {
                    callback();
                }
            }
        });
        let screen = widget
            .bound_native_screen()
            .map_err(WidgetTooltipError::from_source)?;
        let monitors = screen
            .as_ref()
            .map(|screen| screen.connect_monitors_changed(move |_| reposition()));
        let weak = Rc::downgrade(&self.0);
        let retire = Rc::new(move || {
            if let Some(inner) = weak.upgrade() {
                WidgetTooltipService(inner).hide_tooltip();
            }
        });
        let callback = retire.clone();
        let lifecycle = widget.connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed)
                || matches!(change, WidgetChange::Visible(change) | WidgetChange::ChildVisible(change) if !change.current)
            {
                callback();
            }
        })?;
        let popup_lifecycle = window.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Destroyed)
                || matches!(change, WidgetChange::Visible(change) if !change.current)
            {
                retire();
            }
        })?;
        self.0.anchor_watch.replace(Some(TooltipAnchorWatch {
            widget: widget.downgrade(),
            scale,
            allocation,
            parent,
            configure,
            lifecycle,
            popup: window.downgrade(),
            popup_lifecycle,
            screen,
            monitors,
        }));
        Ok(())
    }

    // A synthesized motion event at the default pointer's current window and position.
    fn pointer_motion_event(
        &self,
    ) -> Result<Option<crate::gdk_event::GdkEvent>, WidgetTooltipError> {
        use crate::gdk_event::{GdkEvent, GdkEventPayload, GdkEventType, GdkEventWindow};
        let Some(device) = self
            .0
            .display
            .native_display()
            .and_then(|display| display.get_default_seat())
            .and_then(|seat| seat.get_pointer())
        else {
            return Ok(None);
        };
        let Some(crate::gdk_device::GdkDeviceWindowAt { window, x, y, .. }) = device
            .get_window_at_position()
            .map_err(WidgetTooltipError::from_source)?
        else {
            return Ok(None);
        };
        let (screen, _, _) = device
            .get_position()
            .map_err(WidgetTooltipError::from_source)?;
        let mut event = GdkEvent::new(GdkEventType::MotionNotify);
        let pointer = crate::gdk_event::GdkPointerEvent {
            position: crate::gdk_event::GdkEventPoint {
                x: f64::from(x),
                y: f64::from(y),
            },
            device: Some(device.clone()),
            ..Default::default()
        };
        let window = GdkEventWindow::new(window, screen, None, None, 0)
            .map_err(WidgetTooltipError::from_source)?;
        event
            .set_payload(GdkEventPayload::Motion {
                pointer,
                is_hint: false,
            })
            .map_err(WidgetTooltipError::from_source)?;
        event
            .set_window(Some(window))
            .map_err(WidgetTooltipError::from_source)?;
        event
            .set_source_device(&device)
            .map_err(WidgetTooltipError::from_source)?;
        Ok(Some(event))
    }

    fn schedule_placement(
        &self,
        widget: WidgetState,
        window: crate::window::Window,
        device: Option<crate::gdk_device::GdkDevice>,
    ) -> Result<(), WidgetTooltipError> {
        let context = self.runtime()?.context();
        let generation = crate::identity::OwnerId::new();
        self.0.placement_generation.set(generation);
        if self.0.creating.get() {
            let deferred = DeferredPlacement {
                widget: widget.downgrade(),
                window: window.downgrade(),
                device,
                generation,
            };
            drop(self.0.deferred.replace(Some(deferred)));
            return Ok(());
        }
        self.spawn_placement(&context, widget, window, device, generation);
        Ok(())
    }

    // The previous placement is taken out of its cell before it is canceled: dropping its task
    // can run widget teardown that re-enters the service.
    fn spawn_placement(
        &self,
        context: &crate::context::MainContext,
        widget: WidgetState,
        window: crate::window::Window,
        device: Option<crate::gdk_device::GdkDevice>,
        generation: crate::identity::OwnerId,
    ) {
        let previous = self.0.placement.take();
        if let Some(previous) = previous {
            context.cancel(previous);
        }
        let weak = Rc::downgrade(&self.0);
        let id = context.spawn_local(async move {
            if let Some(inner) = weak.upgrade() {
                let service = WidgetTooltipService(inner);
                let result = service
                    .place(&widget, &window, device.as_ref(), generation)
                    .await;
                service.record(result);
            }
        });
        self.0.placement.replace(Some(id));
    }

    // After a popup creation ends, a placement deferred behind it starts if it is still the
    // current one. Returns whether the finished placement was superseded.
    fn resume_deferred(&self) -> bool {
        let Some(next) = self.0.deferred.take() else {
            return false;
        };
        if next.generation != self.0.placement_generation.get() {
            return true;
        }
        let (Some(widget), Some(window)) = (next.widget.upgrade(), next.window.upgrade()) else {
            return true;
        };
        match self.runtime() {
            Ok(runtime) => {
                let context = runtime.context();
                self.spawn_placement(&context, widget, window, next.device, next.generation);
            }
            Err(error) => self.record(Err(error)),
        }
        true
    }

    // gtk_tooltip_position: the widget's toplevel bounds plus padding anchor the window below,
    // flipping vertically and sliding horizontally; pointer tooltips stay near the pointer.
    async fn place(
        &self,
        widget: &WidgetState,
        window: &crate::window::Window,
        device: Option<&crate::gdk_device::GdkDevice>,
        generation: crate::identity::OwnerId,
    ) -> Result<(), WidgetTooltipError> {
        use crate::gdk_window::{GdkAnchorHints, GdkGravity, GdkWindowTypeHint};
        let native =
            |error: crate::gdk_window::GdkWindowError| WidgetTooltipError::from_source(error);
        let current = || {
            self.0.placement_generation.get() == generation
                && !widget.is_destroyed()
                && !window.widget().is_destroyed()
        };
        if !current() {
            return Ok(());
        }
        let toplevel = widget.get_toplevel()?;
        if window.widget().shares_state_with(&self.0.window.widget()) {
            // The service-owned popup is outside the anchor's widget tree. Carry over its
            // text services before measuring; custom tooltip windows retain their own policy.
            window
                .widget()
                .set_label_render_services(toplevel.effective_label_render_services()?)?;
            window
                .widget()
                .set_font_map(toplevel.get_font_map().as_ref())?;
            window
                .widget()
                .set_font_options(toplevel.get_font_options().as_ref())?;
        }
        let parent = toplevel.get_window().ok_or(WidgetTooltipError::Stale)?;
        let popup = match window.widget().get_window() {
            Some(popup) => popup,
            None => {
                self.0.creating.set(true);
                let creation = PopupCreation(Rc::downgrade(&self.0));
                let created = self.create_popup(window, &parent).await;
                drop(creation);
                if self.resume_deferred() {
                    return Ok(());
                }
                let popup = created?;
                if !current() {
                    return Ok(());
                }
                popup
            }
        };
        if window.widget().shares_state_with(&self.0.window.widget()) {
            popup
                .set_type_hint(GdkWindowTypeHint::Tooltip)
                .await
                .map_err(native)?;
        }
        let (x, y) = widget
            .translate_coordinates(&toplevel, 0, 0)?
            .ok_or(WidgetTooltipError::Stale)?;
        let cursor_size = cursor_size(widget, &parent);
        let padding = match device {
            Some(_) => TOOLTIP_ANCHOR_PADDING.max(cursor_size - TOOLTIP_CURSOR_ALLOWANCE),
            None => TOOLTIP_ANCHOR_PADDING,
        };
        let mut anchor = crate::geometry::GdkRectangle {
            x: x - padding,
            y: y - padding,
            width: widget.allocated_width() + padding * 2,
            height: widget.allocated_height() + padding * 2,
        };
        let mut dx = 0;
        if let Some(device) = device {
            let pointer = parent.get_device_position(device).await.map_err(native)?;
            if anchor.height > TOOLTIP_MAX_ICON_SIZE + TOOLTIP_ICON_PADDING {
                anchor = crate::geometry::GdkRectangle {
                    x: pointer.x - TOOLTIP_ANCHOR_PADDING,
                    y: pointer.y - TOOLTIP_ANCHOR_PADDING,
                    width: cursor_size,
                    height: cursor_size,
                };
            } else {
                let distance = pointer.x - (anchor.x + anchor.width / 2);
                if distance > TOOLTIP_MAX_POINTER_DISTANCE {
                    dx = distance - TOOLTIP_MAX_POINTER_DISTANCE;
                } else if distance < -TOOLTIP_MAX_POINTER_DISTANCE {
                    dx = distance + TOOLTIP_MAX_POINTER_DISTANCE;
                }
            }
        }
        popup
            .set_transient_for(Some(&parent))
            .await
            .map_err(native)?;
        // The query may have changed the content since the popup was created; GTK's toplevel
        // resize follows the new request, so place the window at that size.
        let (_, natural) = window
            .widget()
            .get_preferred_size()
            .map_err(WidgetTooltipError::from_source)?;
        popup
            .resize(
                f64::from(natural.width.max(1)),
                f64::from(natural.height.max(1)),
            )
            .await
            .map_err(native)?;
        let hints = GdkAnchorHints::FLIP_Y.union(GdkAnchorHints::SLIDE_X);
        popup
            .move_to_rect(anchor, GdkGravity::South, GdkGravity::North, hints, dx, 0)
            .await
            .map_err(native)?;
        let geometry = popup.get_geometry().await.map_err(native)?;
        let scale = popup.get_scale_factor();
        let extent = |physical: u16| {
            scale
                .unscale_edge(i64::from(physical))
                .ok()
                .and_then(|logical| i32::try_from(logical).ok())
                .ok_or(WidgetTooltipError::Stale)
        };
        let allocation = crate::geometry::GdkRectangle {
            x: 0,
            y: 0,
            width: extent(geometry.native.geometry.width)?,
            height: extent(geometry.native.geometry.height)?,
        };
        if !current() {
            return Ok(());
        }
        window
            .widget()
            .size_allocate_with_baseline(allocation, crate::widget_layout::NO_WIDGET_BASELINE)
            .map_err(WidgetTooltipError::from_source)?;
        window.widget().show()?;
        if !current() {
            return Ok(());
        }
        window
            .widget()
            .map()
            .await
            .map_err(WidgetTooltipError::from_source)?;
        Ok(())
    }

    // An unrealized tooltip window, including a caller's custom window, is adopted as an
    // override-redirect popup on the anchor's native screen at its natural size.
    async fn create_popup(
        &self,
        window: &crate::window::Window,
        parent: &crate::gdk_window::GdkWindow,
    ) -> Result<crate::gdk_window::GdkWindow, WidgetTooltipError> {
        let (_, natural) = window
            .widget()
            .get_preferred_size()
            .map_err(WidgetTooltipError::from_source)?;
        let scale = parent.get_scale_factor();
        let physical = |logical: i32| {
            scale
                .snap_edge(i64::from(logical.max(1)))
                .ok()
                .and_then(|edge| u16::try_from(edge.max(1)).ok())
                .ok_or(WidgetTooltipError::Stale)
        };
        let geometry = crate::x11::X11WindowGeometry {
            x: 0,
            y: 0,
            width: physical(natural.width)?,
            height: physical(natural.height)?,
        };
        let popup = crate::window::WindowNative::create_popup(
            window,
            parent,
            geometry,
            crate::x11::X11EventMask::DEFAULT,
        )
        .await
        .map_err(WidgetTooltipError::from_source)?;
        let native = popup.adapter().native_window();
        // Binding a WindowNative only adopts the X window. Runtime registration also drives
        // its frame clock and dispatches expose/layout/paint; without it the popup stays black.
        self.runtime()?
            .register_owned_native_window(&native, &window.widget())
            .await
            .map_err(WidgetTooltipError::from_source)?;
        drop(self.0.native_popup.replace(Some(popup)));
        Ok(native)
    }

    /// gtk_tooltip_hide_tooltip: cancels a pending popup; a visible tooltip loses its widget,
    /// pointer mode schedules the end of browse mode and the current window is hidden.
    pub fn hide(&self) {
        self.hide_tooltip();
    }

    fn hide_tooltip(&self) {
        self.0
            .placement_generation
            .set(crate::identity::OwnerId::new());
        drop(self.0.anchor_watch.take());
        drop(self.0.deferred.take());
        let placement = self.0.placement.take();
        // A creating placement runs on and stops at its generation check.
        if let Some(id) = placement.filter(|_| !self.0.creating.get()) {
            if let Some(runtime) = self.0.runtime.upgrade() {
                runtime.context().cancel(id);
            }
        }
        drop(self.0.popup_timer.take());
        self.0.tooltip_widget.replace(None);
        let window = self.0.current_window.replace(None);
        if window.is_none() {
            return;
        }
        if self.0.keyboard_mode.get() {
            drop(self.0.browse_timer.take());
        } else if self.0.browse_timer.borrow().is_none() {
            let weak = Rc::downgrade(&self.0);
            let timer = self.timeout(TOOLTIP_BROWSE_DISABLE_TIMEOUT_MS, move || {
                if let Some(inner) = weak.upgrade() {
                    inner.browse_mode.set(false);
                    drop(inner.browse_timer.take());
                }
            });
            match timer {
                Ok(timer) => drop(self.0.browse_timer.replace(Some(timer))),
                Err(error) => self.record(Err(error)),
            }
        }
        if let Some(window) = window
            .and_then(|window| window.upgrade())
            .filter(|window| !window.widget().is_destroyed())
        {
            self.record(window.widget().hide().map_err(WidgetTooltipError::from));
            if let Ok(runtime) = self.runtime() {
                runtime.context().spawn_local(async move {
                    let _ = window.widget().unmap().await;
                });
            }
        }
    }

    /// _gtk_tooltip_hide: hides a visible tooltip supplied by this widget.
    pub(super) fn hide_for_widget(&self, widget: &WidgetState) {
        if self
            .tooltip_widget()
            .is_some_and(|current| current.shares_state_with(widget))
        {
            self.hide_tooltip();
        }
    }

    /// gtk_tooltip_trigger_tooltip_query: handles a motion event synthesized at the pointer's
    /// current window and position, as if the pointer moved.
    pub fn trigger_tooltip_query(&self) -> Result<(), WidgetTooltipError> {
        if self.0.display.is_closed() {
            return Err(WidgetTooltipError::Stale);
        }
        if let Some(event) = self.pointer_motion_event()? {
            self.handle_event(&event);
        }
        Ok(())
    }

    // gtk_widget_queue_tooltip_query: one idle trigger per pending display query.
    pub(super) fn queue_tooltip_query(&self) {
        if self.0.query_queued.replace(true) {
            return;
        }
        let Ok(runtime) = self.runtime() else {
            self.0.query_queued.set(false);
            return;
        };
        let weak = Rc::downgrade(&self.0);
        runtime.context().post(move || {
            if let Some(inner) = weak.upgrade() {
                inner.query_queued.set(false);
                let service = WidgetTooltipService(inner);
                let result = service.trigger_tooltip_query();
                service.record(result);
            }
        });
    }

    /// _gtk_tooltip_toggle_keyboard_mode: entering keyboard mode targets the widget and runs the
    /// focus-in query; leaving it drops the keyboard widget and hides the tooltip.
    pub fn toggle(&self, widget: &WidgetState) -> Result<(), WidgetTooltipError> {
        self.check_widget(widget)?;
        self.0.keyboard_mode.set(!self.0.keyboard_mode.get());
        if self.0.keyboard_mode.get() {
            self.0.keyboard_widget.replace(Some(widget.downgrade()));
            self.focus_in(widget)
        } else {
            self.0.keyboard_widget.replace(None);
            self.hide_tooltip();
            Ok(())
        }
    }

    /// _gtk_tooltip_focus_out: in keyboard mode drops the keyboard widget and hides.
    pub fn focus_out(&self, _widget: &WidgetState) {
        if !self.0.keyboard_mode.get() {
            return;
        }
        self.0.keyboard_widget.replace(None);
        self.hide_tooltip();
    }

    /// _gtk_tooltip_focus_in: in keyboard mode with a focus device, the focused widget becomes
    /// the keyboard widget; a query at the device position shows the tooltip or hides it.
    pub fn focus_in(&self, widget: &WidgetState) -> Result<(), WidgetTooltipError> {
        if !self.keyboard_mode_enabled() {
            return Ok(());
        }
        self.check_widget(widget)?;
        let Some((x, y)) = (self.0.position)(widget)? else {
            return Ok(());
        };
        self.0.keyboard_widget.replace(Some(widget.downgrade()));
        let Some(supplier) = self.run_requery(widget, x, y)? else {
            self.hide_tooltip();
            return Ok(());
        };
        if self.current_window().is_none() {
            let window = supplier
                .get_tooltip_window()
                .unwrap_or_else(|| self.0.window.clone());
            self.0.current_window.replace(Some(window.downgrade()));
        }
        self.show_tooltip()
    }
}

impl Drop for TooltipServiceInner {
    fn drop(&mut self) {
        if let Some(id) = self.placement.get_mut().take() {
            if let Some(runtime) = self.runtime.upgrade() {
                runtime.context().cancel(id);
            }
        }
    }
}

// The configured cursor theme size, else the display's default cursor size.
fn cursor_size(widget: &WidgetState, window: &crate::gdk_window::GdkWindow) -> i32 {
    let configured = widget.setting_integer(TOOLTIP_CURSOR_SIZE_SETTING, 0);
    if configured > 0 {
        return i32::try_from(configured).unwrap_or(i32::MAX);
    }
    window
        .native_display()
        .native_desktop()
        .and_then(|display| display.get_default_cursor_size().ok())
        .and_then(|(width, _)| i32::try_from(width).ok())
        .unwrap_or(TOOLTIP_CURSOR_ALLOWANCE)
}

// GtkTooltipWindow: a popup window with the tooltip type hint, CSS name and background class.
fn tooltip_window_style(window: &crate::window::Window) -> Result<(), WidgetTooltipError> {
    window
        .widget()
        .set_constructed_type("GtkTooltipWindow", "tooltip");
    let context = window.widget().get_style_context().map_err(source_error)?;
    context
        .add_class(TOOLTIP_BACKGROUND_CLASS)
        .map_err(source_error)
}

fn rectangle_contains(area: &crate::geometry::GdkRectangle, x: i32, y: i32) -> bool {
    x >= area.x
        && y >= area.y
        && i64::from(x) < i64::from(area.x) + i64::from(area.width)
        && i64::from(y) < i64::from(area.y) + i64::from(area.height)
}

// child_location_foreach: the first drawable child, in forall order, whose allocation contains
// the point; coordinates move into that child's allocation.
fn child_at(widget: &WidgetState, x: i32, y: i32) -> Option<(WidgetState, i32, i32)> {
    let children = widget.capture_owning_body().ok()?.all_children().ok()?;
    children.iter().find_map(|child| {
        let child = child.widget_state();
        if !child.is_drawable() {
            return None;
        }
        let (child_x, child_y) = widget.translate_coordinates(&child, x, y).ok()??;
        let allocation = child.allocation();
        (child_x >= 0 && child_x < allocation.width && child_y >= 0 && child_y < allocation.height)
            .then_some((child, child_x, child_y))
    })
}

impl WidgetState {
    pub fn bind_tooltip_service(
        &self,
        service: Option<&WidgetTooltipService>,
    ) -> Result<(), WidgetTooltipError> {
        self.ensure_live()?;
        if let Some(service) = service {
            if service.0.display.is_closed()
                || self.get_display().map_err(source_error)? != service.0.display
            {
                return Err(WidgetTooltipError::Stale);
            }
        }
        let retired = std::mem::replace(
            &mut self.inner.tooltip.borrow_mut().service,
            service.cloned(),
        );
        if let Some(retired) = retired
            .filter(|retired| service.is_none_or(|service| !Rc::ptr_eq(&retired.0, &service.0)))
        {
            retired.hide_for_widget(self);
        }
        Ok(())
    }

    // A service bound in the ancestry, else the current tooltip of the widget's display that
    // the toplevel's event runtime created (GTK keeps one per display).
    pub(super) fn tooltip_service(
        &self,
    ) -> Result<Option<WidgetTooltipService>, WidgetTooltipError> {
        let mut current = Some(self.clone());
        while let Some(widget) = current {
            widget.ensure_live()?;
            if let Some(service) = widget.inner.tooltip.borrow().service.clone() {
                return Ok(Some(service));
            }
            current = widget.checked_container_parent()?;
        }
        Ok(self.display_tooltip_service())
    }

    // The dispatching runtime, else the one the widget's window was realized with.
    fn tooltip_runtime(&self) -> Option<crate::context::EventRuntime> {
        match self.current_event_runtime() {
            Ok(Some(runtime)) => Some(runtime),
            _ => self.containing_window().ok()??.decoration_runtime(),
        }
    }

    fn display_tooltip_service(&self) -> Option<WidgetTooltipService> {
        let runtime = self.tooltip_runtime()?;
        let display = self.get_display().ok()?;
        runtime
            .tooltip_service()
            .filter(|service| service.0.display == display)
            .or_else(|| runtime.display_tooltip_service(&display))
    }

    /// gtk_widget_trigger_tooltip_query on the display tooltip service bound in the ancestry.
    pub fn trigger_tooltip_query(&self) -> Result<(), WidgetTooltipError> {
        self.ensure_live()?;
        self.tooltip_service()?
            .ok_or(WidgetTooltipError::MissingService)?
            .trigger_tooltip_query()
    }

    // A widget without a bound service has no display tooltip to query.
    fn queue_tooltip_query(&self) {
        if let Ok(Some(service)) = self.tooltip_service() {
            service.queue_tooltip_query();
        }
    }

    pub fn show_help(&self, kind: WidgetHelpType) -> Result<bool, WidgetTooltipError> {
        self.ensure_live()?;
        let request = WidgetHelpRequest {
            widget: self.clone(),
            kind,
        };
        Ok(self
            .inner
            .navigation
            .show_help
            .emit_handled(&request)
            .is_some()
            || self.inner.class.show_help(&request)?
            || self
                .inner
                .navigation
                .show_help_after
                .emit_handled(&request)
                .is_some())
    }

    /// gtk_widget_real_show_help: Ctrl+F1 toggles keyboard mode on the display's tooltip, which
    /// _gtk_tooltip_toggle_keyboard_mode creates when gtk_init's tooltips have none yet.
    pub fn show_help_default(&self, kind: WidgetHelpType) -> Result<bool, WidgetTooltipError> {
        self.ensure_live()?;
        if kind == WidgetHelpType::WhatsThis {
            return Ok(false);
        }
        let service = match self.tooltip_service()? {
            Some(service) => service,
            None => self
                .tooltip_runtime()
                .zip(self.get_display().ok())
                .and_then(|(runtime, display)| {
                    let environment = self
                        .containing_window()
                        .ok()
                        .flatten()
                        .map(|w| w.environment());
                    runtime.create_display_tooltip_service(&display, environment.as_ref())
                })
                .ok_or(WidgetTooltipError::MissingService)?,
        };
        service.toggle(self)?;
        Ok(true)
    }

    pub fn connect_show_help(
        &self,
        callback: impl Fn(&WidgetHelpRequest) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.navigation.show_help.connect(callback))
    }

    pub fn connect_show_help_after(
        &self,
        callback: impl Fn(&WidgetHelpRequest) -> bool + 'static,
    ) -> Result<HandlerId, WidgetError> {
        self.ensure_live()?;
        Ok(self.inner.navigation.show_help_after.connect(callback))
    }

    pub fn disconnect_show_help(&self, id: HandlerId) -> bool {
        self.inner.navigation.show_help.disconnect(id)
            || self.inner.navigation.show_help_after.disconnect(id)
    }

    pub fn take_tooltip_error(&self) -> Option<WidgetTooltipError> {
        self.inner.navigation.tooltip_error.borrow_mut().take()
    }
}

#[derive(Debug)]
pub enum WidgetAccessibleError {
    Widget(WidgetError),
    Accessible(crate::accessibility::CellAccessibleError),
    InvalidSubtype,
    /// The widget's accessible object is already being created.
    Creating,
}

impl std::fmt::Display for WidgetAccessibleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "widget accessibility: {self:?}")
    }
}

impl std::error::Error for WidgetAccessibleError {}

impl From<WidgetError> for WidgetAccessibleError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<crate::accessibility::CellAccessibleError> for WidgetAccessibleError {
    fn from(error: crate::accessibility::CellAccessibleError) -> Self {
        Self::Accessible(error)
    }
}

impl WidgetState {
    pub fn peek_accessible(&self) -> Option<crate::accessibility::Accessible> {
        self.inner.styling.accessible.borrow().clone()
    }

    pub fn get_accessible(
        &self,
    ) -> Result<crate::accessibility::Accessible, WidgetAccessibleError> {
        self.inner.class.get_accessible(self)
    }

    // Publish before initialize so recursive lookups see the same object; destruction does not
    // invalidate a retained widget or its cache.
    pub fn get_accessible_default(
        &self,
    ) -> Result<crate::accessibility::Accessible, WidgetAccessibleError> {
        if let Some(accessible) = self.peek_accessible() {
            return Ok(accessible);
        }
        if self.inner.styling.creating_accessible.replace(true) {
            return Err(WidgetAccessibleError::Creating);
        }
        let _creating = WidgetStyleCreation(&self.inner.styling.creating_accessible);
        let metadata = self.style_class();
        let type_ = metadata.0.accessible_type.borrow().clone();
        let accessible = type_.create()?;
        accessible.set_widget(Some(self))?;
        accessible.connect_widget_destroyed()?;
        let role = metadata.0.accessible_role.get();
        if role != crate::accessibility::AccessibleRole::INVALID {
            accessible.set_role(role);
        }
        self.inner
            .styling
            .accessible
            .replace(Some(accessible.clone()));
        accessible.initialize(self)?;
        let role = metadata.0.accessible_role.get();
        if role != crate::accessibility::AccessibleRole::INVALID {
            accessible.set_role(role);
        }
        Ok(accessible)
    }
}
