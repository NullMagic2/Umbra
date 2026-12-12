//! Module: hex_toolkit::search_entry
//! Purpose: Compose actual Entry editing with caller-clock search debounce and actions.
//! Created: 2026-10-07
//! Architecture: A weak inherited text observer schedules a deadline on the Entry's runtime timer
//! and in the caller clock; Entry input/painting use the same concrete body. GTK 3.24.52
//! gtksearchentry.c (GTK Team, LGPL-2.0-or-later) supplies the 150 ms, empty-immediate and
//! run-last policies, icons and style class; no C code is retained.

use crate::entry::{Entry, EntryError, EntryIconPosition};
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::signal::{HandlerId, Signal};
use crate::widget::{WidgetError, WidgetState};
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

/// Source search debounce in caller-supplied monotonic nanoseconds.
pub const SEARCH_ENTRY_DELAY_NS: u64 = 150_000_000;
/// The same debounce on the Entry's runtime timer.
const SEARCH_ENTRY_DELAY_MS: u64 = 150;
const SEARCH_FIND_ICON: &str = "edit-find-symbolic";
const SEARCH_CLEAR_ICON: &str = "edit-clear-symbolic";
const SEARCH_STYLE_CLASS: &str = "search";
const SEARCH_MATCH_KEYVAL: u32 = b'g' as u32;
pub(crate) const SEARCH_STOP_KEYVAL: u32 = 0xff1b;
const SEARCH_NAVIGATION_KEYS: [&str; 20] = [
    "Tab",
    "KP_Tab",
    "Up",
    "KP_Up",
    "Down",
    "KP_Down",
    "Left",
    "KP_Left",
    "Right",
    "KP_Right",
    "Home",
    "KP_Home",
    "End",
    "KP_End",
    "Page_Up",
    "KP_Page_Up",
    "Page_Down",
    "KP_Page_Down",
    "space",
    "Menu",
];

/// One pending debounce opportunity in the constructor's caller clock.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SearchEntryDeadline {
    pub scheduled_ns: u64,
    pub due_ns: u64,
}

/// Why search-changed is being delivered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchEntryChangeReason {
    /// Current text was empty when the inherited text callback ran.
    EmptyText,
    Deadline(SearchEntryDeadline),
}

/// Caller-resolved search keybinding action. No native modifier translation is inferred.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchEntryActionKind {
    NextMatch,
    PreviousMatch,
    StopSearch,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchEntryError {
    Widget(WidgetError),
    Entry(EntryError),
    /// Caller time precedes the last accepted scheduling/advance timestamp.
    ClockBackwards,
    MissingEventForwarder,
    EventRealizationFailed,
    EventNotRealized,
}

impl fmt::Display for SearchEntryError {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(out, "search entry refusal: {self:?}")
    }
}

impl std::error::Error for SearchEntryError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error),
            Self::Entry(error) => Some(error),
            _ => None,
        }
    }
}

impl From<WidgetError> for SearchEntryError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<EntryError> for SearchEntryError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

/// Class closures run after ordinary observers; overrides chain stop_search_default for the
/// inherited stop intent.
pub trait SearchEntryClass {
    fn search_changed(&self, _entry: &SearchEntry, _reason: &SearchEntryChangeReason) {}

    fn next_match(&self, _entry: &SearchEntry) {}

    fn previous_match(&self, _entry: &SearchEntry) {}

    fn stop_search(&self, entry: &SearchEntry) {
        entry.stop_search_default();
    }
}

struct DefaultSearchClass;

impl SearchEntryClass for DefaultSearchClass {}

type SearchEventCallback = dyn Fn(&Entry, &GdkEvent) -> Result<bool, SearchEntryError>;

// The adapter receives the real Entry and original event and owns no keymap, focus or realization
// authority; it returns whether the dispatch handled the event.
#[derive(Clone)]
pub struct SearchEventForwarder(Rc<SearchEventCallback>);

impl SearchEventForwarder {
    pub fn new(
        callback: impl Fn(&Entry, &GdkEvent) -> Result<bool, SearchEntryError> + 'static,
    ) -> Self {
        Self(Rc::new(callback))
    }

    pub fn widget_events() -> Self {
        Self::new(|entry, event| Ok(entry.widget().emit_event(event, true)))
    }
}

/// Text activity observed while one event was forwarded to an Entry.
pub(crate) struct SearchEventOutcome {
    pub(crate) dispatched: bool,
    pub(crate) text_notified: bool,
    pub(crate) final_text_changed: bool,
    pub(crate) preedit_changed: bool,
}

pub(crate) fn search_event_excluded(event: &GdkEvent) -> bool {
    if !matches!(
        event.get_event_type(),
        GdkEventType::KeyPress | GdkEventType::KeyRelease
    ) {
        return true;
    }
    let Some(key) = event.get_keyval() else {
        return true;
    };
    event.get_state().unwrap_or(0)
        & (crate::accelerator::ACCEL_CONTROL | crate::accelerator::ACCEL_ALT)
        != 0
        || SEARCH_NAVIGATION_KEYS
            .iter()
            .any(|name| key == crate::keysym::keyval_from_name(name))
}

pub(crate) fn forward_search_event(
    entry: &Entry,
    event: &GdkEvent,
    forwarder: &SearchEventForwarder,
) -> Result<SearchEventOutcome, SearchEntryError> {
    let before_text = entry.editable().text();
    let text_notified = Rc::new(Cell::new(false));
    let preedit_changed = Rc::new(Cell::new(false));
    let flag = text_notified.clone();
    let text_handler = entry.connect_property_notify(move |event| {
        if event.property == crate::entry::EntryProperty::Text {
            flag.set(true);
        }
    });
    let flag = preedit_changed.clone();
    let preedit_handler = entry.connect_preedit_changed(move |_| flag.set(true));
    let dispatched = (forwarder.0)(entry, event);
    entry.disconnect_property_notify(text_handler);
    entry.disconnect_preedit_changed(preedit_handler);
    Ok(SearchEventOutcome {
        dispatched: dispatched?,
        text_notified: text_notified.get(),
        final_text_changed: before_text != entry.editable().text(),
        preedit_changed: preedit_changed.get(),
    })
}

pub(crate) fn realize_search_entry(entry: &Entry) -> Result<(), SearchEntryError> {
    let widget = entry.widget();
    if !widget.get_realized() {
        // gtk_widget_realize refuses a widget outside a toplevel before it changes anything.
        if !widget.get_toplevel().is_ok_and(|root| root.is_toplevel()) {
            return Err(SearchEntryError::EventRealizationFailed);
        }
        widget
            .realize()
            .map_err(|_| SearchEntryError::EventRealizationFailed)?;
    }
    if !widget.get_realized() {
        return Err(SearchEntryError::EventNotRealized);
    }
    Ok(())
}

struct State {
    pending: Option<SearchEntryDeadline>,
    last_time_ns: Option<u64>,
}

struct Inner {
    entry: Entry,
    clock: Box<dyn Fn() -> u64>,
    class: RefCell<Option<Rc<dyn SearchEntryClass>>>,
    state: RefCell<State>,
    changed: Signal<SearchEntryChangeReason>,
    next_match: Signal<SearchEntryActionKind>,
    previous_match: Signal<SearchEntryActionKind>,
    stop_search: Signal<SearchEntryActionKind>,
    text_handler: Cell<Option<HandlerId>>,
    activate_handler: Cell<Option<HandlerId>>,
    icon_handler: Cell<Option<HandlerId>>,
    timer: RefCell<Option<crate::context::RuntimeTimer>>,
    event_forwarder: RefCell<Option<SearchEventForwarder>>,
    // Set by stop_search_default while an event is being forwarded.
    event_stopped: Cell<bool>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(handler) = self.text_handler.take() {
            self.entry.editable().disconnect_text_changed(handler);
        }
        if let Some(handler) = self.activate_handler.take() {
            self.entry.disconnect_activate(handler);
        }
        if let Some(handler) = self.icon_handler.take() {
            self.entry.disconnect_icon_handler(handler);
        }
    }
}

/// Concrete Entry composition; Clone shares the inherited body and timers, and exposed Entry clones
/// may outlive this wrapper. Final drop disconnects weak forwarding only.
#[derive(Clone)]
pub struct SearchEntry {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakSearchEntry {
    inner: Weak<Inner>,
}

impl WeakSearchEntry {
    pub fn upgrade(&self) -> Option<SearchEntry> {
        self.inner.upgrade().map(|inner| SearchEntry { inner })
    }
}

impl SearchEntry {
    /// Creates an empty inherited Entry (lazy buffer, as GtkEntry) with a monotonic nanosecond
    /// clock, called on the owning thread outside state borrows. No timer at construction.
    pub fn new(clock: impl Fn() -> u64 + 'static) -> Result<Self, SearchEntryError> {
        let search = Self {
            inner: Rc::new(Inner {
                entry: Entry::new_lazy()?,
                clock: Box::new(clock),
                class: RefCell::new(None),
                state: RefCell::new(State {
                    pending: None,
                    last_time_ns: None,
                }),
                changed: Signal::new(),
                next_match: Signal::new(),
                previous_match: Signal::new(),
                stop_search: Signal::new(),
                text_handler: Cell::new(None),
                activate_handler: Cell::new(None),
                icon_handler: Cell::new(None),
                timer: RefCell::new(None),
                event_forwarder: RefCell::new(Some(SearchEventForwarder::widget_events())),
                event_stopped: Cell::new(false),
            }),
        };
        search
            .widget()
            .set_constructed_type("GtkSearchEntry", "entry");
        search.entry().bind_search_owner(&search)?;
        let weak = search.downgrade();
        let handler = search.entry().editable().connect_text_changed(move |_| {
            if let Some(search) = weak.upgrade() {
                search.observe_text();
            }
        });
        search.inner.text_handler.set(Some(handler));
        let weak = search.downgrade();
        let handler = search.entry().connect_activate(move |_| {
            if let Some(search) = weak.upgrade() {
                search.flush_pending();
            }
        });
        search.inner.activate_handler.set(Some(handler));
        let weak = search.downgrade();
        let handler = search.entry().connect_icon_button(move |event| {
            let release = !event.pressed && event.position == EntryIconPosition::Secondary;
            if let (true, Some(search)) = (release, weak.upgrade()) {
                let result = search.entry().set_text("");
                search.entry().record_error(result);
            }
        });
        search.inner.icon_handler.set(Some(handler));
        // GObject dispose disconnects every handler: the search signals die with the entry.
        let weak = search.downgrade();
        search.widget().connect_changed(move |change| {
            if let (crate::widget::WidgetChange::Destroyed, Some(search)) = (change, weak.upgrade())
            {
                let inner = &search.inner;
                inner.changed.disconnect_all();
                inner.next_match.disconnect_all();
                inner.previous_match.disconnect_all();
                inner.stop_search.disconnect_all();
            }
        })?;
        let weak = search.downgrade();
        search.widget().set_owned_body_capture(move || {
            weak.upgrade().map(crate::widget_object::OwnedWidget::new)
        })?;
        search.install_icons()?;
        Ok(search)
    }

    /// Actual inherited Entry for current editing, input registration and painting.
    pub fn entry(&self) -> &Entry {
        &self.inner.entry
    }

    pub fn widget(&self) -> WidgetState {
        self.entry().widget()
    }

    pub fn downgrade(&self) -> WeakSearchEntry {
        WeakSearchEntry {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn set_event_forwarder(&self, forwarder: Option<SearchEventForwarder>) {
        self.inner.event_forwarder.replace(forwarder);
    }

    /// Forward a key event to the Entry; it is handled when it changed text or preedit and no
    /// stop action ran during dispatch.
    pub fn handle_event(&self, event: &GdkEvent) -> Result<bool, SearchEntryError> {
        self.live()?;
        realize_search_entry(self.entry())?;
        if search_event_excluded(event) {
            return Ok(false);
        }
        let forwarder = self
            .inner
            .event_forwarder
            .borrow()
            .clone()
            .ok_or(SearchEntryError::MissingEventForwarder)?;
        let outer = self.inner.event_stopped.replace(false);
        let outcome = forward_search_event(self.entry(), event, &forwarder);
        let stopped = self.inner.event_stopped.get();
        self.inner.event_stopped.set(outer || stopped);
        let outcome = outcome?;
        Ok(outcome.dispatched && (outcome.text_notified || outcome.preedit_changed) && !stopped)
    }

    // Runs in the inherited Entry class phase, after normal event observers and
    // explicit binding/controller overrides. Lock/NumLock do not alter these keys.
    pub(crate) fn dispatch_binding_event(&self, event: &GdkEvent) -> bool {
        if event.get_event_type() != GdkEventType::KeyPress {
            return false;
        }
        let Some(key) = event.get_keyval() else {
            return false;
        };
        use crate::accelerator::{
            ACCEL_ALT, ACCEL_CONTROL, ACCEL_HYPER, ACCEL_META, ACCEL_MOD4, ACCEL_SHIFT, ACCEL_SUPER,
        };
        let modifiers = event.get_state().unwrap_or(0)
            & (ACCEL_SHIFT
                | ACCEL_CONTROL
                | ACCEL_ALT
                | ACCEL_MOD4
                | ACCEL_SUPER
                | ACCEL_HYPER
                | ACCEL_META);
        let kind = match (crate::keysym::lower_keyval(key), modifiers) {
            (SEARCH_STOP_KEYVAL, 0) => SearchEntryActionKind::StopSearch,
            (SEARCH_MATCH_KEYVAL, ACCEL_CONTROL) => SearchEntryActionKind::NextMatch,
            (SEARCH_MATCH_KEYVAL, modifiers) if modifiers == ACCEL_CONTROL | ACCEL_SHIFT => {
                SearchEntryActionKind::PreviousMatch
            }
            _ => return false,
        };
        let _ = self.emit_action(kind);
        true
    }

    /// Pending debounce deadline, if text changed since the last delivery.
    pub fn pending_deadline(&self) -> Option<SearchEntryDeadline> {
        self.inner.state.borrow().pending
    }

    fn live(&self) -> Result<(), SearchEntryError> {
        if self.widget().is_destroyed() {
            Err(WidgetError::Destroyed.into())
        } else {
            Ok(())
        }
    }

    fn emit_changed(&self, reason: SearchEntryChangeReason) {
        self.inner.changed.emit(&reason);
        self.call_class(|class| class.search_changed(self, &reason));
    }

    /// gtk_search_entry_init: an insensitive, inactive find icon and the search style class.
    fn install_icons(&self) -> Result<(), SearchEntryError> {
        let entry = self.entry();
        entry
            .set_icon_from_icon_name(EntryIconPosition::Primary, Some(SEARCH_FIND_ICON), None)
            .map_err(|_| SearchEntryError::Entry(EntryError::IconContent))?;
        entry.set_icon_activatable(EntryIconPosition::Primary, false);
        entry.set_icon_sensitive(EntryIconPosition::Primary, false);
        entry
            .editable_style_context()?
            .add_class(SEARCH_STYLE_CLASS)
            .map_err(|_| SearchEntryError::Entry(EntryError::Style))?;
        Ok(())
    }

    /// gtk_search_entry_activate: a pending debounce is delivered at once.
    fn flush_pending(&self) {
        drop(self.inner.timer.take());
        let pending = self.inner.state.borrow_mut().pending.take();
        if let Some(deadline) = pending {
            self.emit_changed(SearchEntryChangeReason::Deadline(deadline));
        }
    }

    // gtk_search_entry_changed: the clear icon follows nonempty text; empty text notifies at once,
    // other edits restart the debounce on the runtime timer and in the caller clock.
    fn observe_text(&self) {
        self.inner.state.borrow_mut().pending = None;
        drop(self.inner.timer.take());
        let empty = self.entry().editable().text().is_empty();
        let icon = (!empty).then_some(SEARCH_CLEAR_ICON);
        let entry = self.entry();
        let result = entry
            .set_icon_from_icon_name(EntryIconPosition::Secondary, icon, None)
            .map_err(|_| EntryError::IconContent);
        entry.record_error(result);
        entry.set_icon_activatable(EntryIconPosition::Secondary, !empty);
        entry.set_icon_sensitive(EntryIconPosition::Secondary, !empty);
        if empty {
            self.emit_changed(SearchEntryChangeReason::EmptyText);
            return;
        }
        let now_ns = (self.inner.clock)();
        let mut state = self.inner.state.borrow_mut();
        if state.last_time_ns.is_some_and(|last| now_ns < last) {
            return;
        }
        if let Some(due_ns) = now_ns.checked_add(SEARCH_ENTRY_DELAY_NS) {
            state.last_time_ns = Some(now_ns);
            state.pending = Some(SearchEntryDeadline {
                scheduled_ns: now_ns,
                due_ns,
            });
        }
        drop(state);
        let Some(service) = self.entry().timing_service() else {
            return;
        };
        let weak = self.downgrade();
        let timer = service.timeout(SEARCH_ENTRY_DELAY_MS, move || {
            if let Some(search) = weak.upgrade() {
                let pending = search.inner.state.borrow_mut().pending.take();
                if let Some(deadline) = pending {
                    search.emit_changed(SearchEntryChangeReason::Deadline(deadline));
                }
            }
        });
        if let Ok(timer) = timer {
            drop(self.inner.timer.replace(Some(timer)));
        }
    }

    /// Accepts a caller timestamp and emits at most one due notification, returning whether it
    /// did. The deadline is consumed before callbacks, so a callback-created one stays pending.
    pub fn advance(&self, now_ns: u64) -> Result<bool, SearchEntryError> {
        if self.widget().is_destroyed() {
            self.inner.state.borrow_mut().pending = None;
            return Err(WidgetError::Destroyed.into());
        }
        let due = {
            let mut state = self.inner.state.borrow_mut();
            if state.last_time_ns.is_some_and(|last| now_ns < last) {
                return Err(SearchEntryError::ClockBackwards);
            }
            state.last_time_ns = Some(now_ns);
            match state.pending {
                Some(deadline) if now_ns >= deadline.due_ns => state.pending.take(),
                _ => None,
            }
        };
        let Some(deadline) = due else {
            return Ok(false);
        };
        self.emit_changed(SearchEntryChangeReason::Deadline(deadline));
        Ok(true)
    }

    /// Secondary-clear action using Entry.set_text; hidden/concealed/disabled ancestry refuses user
    /// admission. An already empty Entry emits no invented edit notification.
    pub fn clear(&self) -> Result<(), SearchEntryError> {
        self.widget().ensure_interactive()?;
        self.entry().set_text("")?;
        Ok(())
    }

    /// Programmatic emission permits hidden/read-only live Entries; user admission is in
    /// emit_user_action. Stop's inherited closure neither clears text nor cancels timers.
    pub fn emit_action(&self, kind: SearchEntryActionKind) -> Result<(), SearchEntryError> {
        self.live()?;
        self.deliver_action(kind);
        Ok(())
    }

    pub fn emit_user_action(&self, kind: SearchEntryActionKind) -> Result<(), SearchEntryError> {
        self.widget().ensure_interactive()?;
        self.deliver_action(kind);
        Ok(())
    }

    fn deliver_action(&self, kind: SearchEntryActionKind) {
        let signal = match kind {
            SearchEntryActionKind::NextMatch => &self.inner.next_match,
            SearchEntryActionKind::PreviousMatch => &self.inner.previous_match,
            SearchEntryActionKind::StopSearch => &self.inner.stop_search,
        };
        signal.emit(&kind);
        self.call_class(|class| match kind {
            SearchEntryActionKind::NextMatch => class.next_match(self),
            SearchEntryActionKind::PreviousMatch => class.previous_match(self),
            SearchEntryActionKind::StopSearch => class.stop_search(self),
        });
    }

    pub fn set_class(&self, class: Option<Rc<dyn SearchEntryClass>>) {
        self.inner.class.replace(class);
    }

    pub fn stop_search_default(&self) {
        if !self.widget().is_destroyed() {
            self.inner.event_stopped.set(true);
        }
    }

    fn call_class(&self, body: impl FnOnce(&dyn SearchEntryClass)) {
        if self.widget().is_destroyed() {
            return;
        }
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => body(class.as_ref()),
            None => body(&DefaultSearchClass),
        }
    }

    /// Observe actual empty/deadline search notifications.
    pub fn connect_search_changed(
        &self,
        callback: impl Fn(&SearchEntryChangeReason) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn connect_search_changed_after(
        &self,
        callback: impl Fn(&SearchEntryChangeReason) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect_after(callback)
    }

    pub fn disconnect_search_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    pub fn connect_next_match(
        &self,
        callback: impl Fn(&SearchEntryActionKind) + 'static,
    ) -> HandlerId {
        self.inner.next_match.connect(callback)
    }

    pub fn disconnect_next_match(&self, handler: HandlerId) -> bool {
        self.inner.next_match.disconnect(handler)
    }

    pub fn connect_previous_match(
        &self,
        callback: impl Fn(&SearchEntryActionKind) + 'static,
    ) -> HandlerId {
        self.inner.previous_match.connect(callback)
    }

    pub fn disconnect_previous_match(&self, handler: HandlerId) -> bool {
        self.inner.previous_match.disconnect(handler)
    }

    /// Observe stop actions before their local run-last default.
    pub fn connect_stop_search(
        &self,
        callback: impl Fn(&SearchEntryActionKind) + 'static,
    ) -> HandlerId {
        self.inner.stop_search.connect(callback)
    }

    pub fn disconnect_stop_search(&self, handler: HandlerId) -> bool {
        self.inner.stop_search.disconnect(handler)
    }
}
