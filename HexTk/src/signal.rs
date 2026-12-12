//! Module: hex_toolkit::signal
//! Purpose: Dispatch typed, disconnectable callbacks on their owning thread.
//! Created: 2026-10-05
//! Architecture: Widgets, dialogs and models share this registry. Emission snapshots
//! handler membership and releases registry borrows before user code, so callbacks may
//! reenter. Callback panics unwind to the emitter like any other Rust panic.

use crate::identity::OwnerId;
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::rc::Rc;

/// An opaque callback identity belonging to one signal registry.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct HandlerId {
    owner: OwnerId,
    sequence: u64,
}

type Callback<T, R> = Rc<dyn Fn(&T) -> R>;

/// Sequence bit of after-phase handlers: ordered behind every ordinary handler, as GLib runs
/// handlers connected with G_CONNECT_AFTER after the others.
const AFTER_PHASE: u64 = 1 << 63;

struct Handler<T, R> {
    callback: Callback<T, R>,
    blocked: bool,
}

struct Registry<T, R> {
    owner: OwnerId,
    next_id: Cell<u64>,
    handlers: RefCell<BTreeMap<HandlerId, Handler<T, R>>>,
}

/// Shared thread-local callback registry; handlers run in connection order, new ones wait
/// for a later emission, removal/blocking is immediate. Clones share it; length counts blocked.
pub struct Signal<T, R = ()> {
    registry: Rc<Registry<T, R>>,
}

/// Boolean signal: the first handler returning true stops delivery.
pub type HandledSignal<T> = Signal<T, bool>;

impl<T, R> Clone for Signal<T, R> {
    fn clone(&self) -> Self {
        Self {
            registry: self.registry.clone(),
        }
    }
}

impl<T, R> Default for Signal<T, R> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T, R> Signal<T, R> {
    pub fn new() -> Self {
        Self {
            registry: Rc::new(Registry {
                owner: OwnerId::new(),
                next_id: Cell::new(0),
                handlers: RefCell::new(BTreeMap::new()),
            }),
        }
    }

    /// Owns the callback until disconnection or registry drop.
    pub fn connect(&self, callback: impl Fn(&T) -> R + 'static) -> HandlerId {
        self.insert(callback, 0)
    }

    /// An after-phase handler: it runs after every ordinary handler, in connection order.
    pub fn connect_after(&self, callback: impl Fn(&T) -> R + 'static) -> HandlerId {
        self.insert(callback, AFTER_PHASE)
    }

    fn insert(&self, callback: impl Fn(&T) -> R + 'static, phase: u64) -> HandlerId {
        let sequence = self.registry.next_id.get() + 1;
        self.registry.next_id.set(sequence);
        let id = HandlerId {
            owner: self.registry.owner,
            sequence: sequence | phase,
        };
        let handler = Handler {
            callback: Rc::new(callback),
            blocked: false,
        };
        self.registry.handlers.borrow_mut().insert(id, handler);
        id
    }

    /// Returns false when the identity is absent. The capture drops outside registry borrows.
    pub fn disconnect(&self, id: HandlerId) -> bool {
        let removed = self.registry.handlers.borrow_mut().remove(&id);
        removed.is_some()
    }

    pub(crate) fn disconnect_all(&self) {
        let retired = std::mem::take(&mut *self.registry.handlers.borrow_mut());
        drop(retired);
    }

    /// Returns false if the handler is absent.
    pub fn set_blocked(&self, id: HandlerId, blocked: bool) -> bool {
        self.replace_blocked(id, blocked).is_some()
    }

    pub(crate) fn replace_blocked(&self, id: HandlerId, blocked: bool) -> Option<bool> {
        let mut handlers = self.registry.handlers.borrow_mut();
        let handler = handlers.get_mut(&id)?;
        Some(std::mem::replace(&mut handler.blocked, blocked))
    }

    pub fn len(&self) -> usize {
        self.registry.handlers.borrow().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn snapshot_ids(&self) -> Vec<HandlerId> {
        self.registry.handlers.borrow().keys().copied().collect()
    }

    /// The current ordinary or after-phase members, in delivery order.
    pub(crate) fn phase_ids(&self, after: bool) -> Vec<HandlerId> {
        self.registry
            .handlers
            .borrow()
            .keys()
            .filter(|id| (id.sequence & AFTER_PHASE != 0) == after)
            .copied()
            .collect()
    }

    // Drop the registry borrow before calling user code. A previous callback
    // may have disconnected or blocked this member, even across an await.
    pub(crate) fn invoke(&self, id: HandlerId, value: &T) -> Option<R> {
        let callback = self
            .registry
            .handlers
            .borrow()
            .get(&id)
            .filter(|handler| !handler.blocked)?
            .callback
            .clone();
        Some(callback(value))
    }

    /// Delivers to the given membership snapshot, skipping handlers removed or blocked since.
    /// Stops when stop returns true for a result or interrupted returns true after a handler.
    pub(crate) fn emit_in(
        &self,
        value: &T,
        ids: &[HandlerId],
        mut stop: impl FnMut(HandlerId, R) -> bool,
        mut interrupted: impl FnMut() -> bool,
    ) {
        for &id in ids {
            let Some(result) = self.invoke(id, value) else {
                continue;
            };
            if stop(id, result) || interrupted() {
                break;
            }
        }
    }

    /// Delivers to current members until stop returns true.
    pub(crate) fn emit_until(&self, value: &T, stop: impl FnMut(HandlerId, R) -> bool) {
        self.emit_in(value, &self.snapshot_ids(), stop, || false);
    }

    /// Returns the first handler's result and stops there.
    pub(crate) fn emit_first(&self, value: &T) -> Option<R> {
        let mut result = None;
        self.emit_until(value, |_, returned| {
            result = Some(returned);
            true
        });
        result
    }
}

impl<T, R> Signal<T, Option<R>> {
    /// Returns the first Some result and stops there.
    pub(crate) fn emit_first_some(&self, value: &T) -> Option<R> {
        let mut result = None;
        self.emit_until(value, |_, returned| {
            result = returned;
            result.is_some()
        });
        result
    }
}

impl<T> Signal<T> {
    /// Delivers outside registry borrows, allowing recursive emissions.
    pub fn emit(&self, value: &T) {
        self.emit_until(value, |_, ()| false);
    }
}

impl<T> Signal<T, bool> {
    /// Returns the handler that returned true, which stopped delivery.
    pub fn emit_handled(&self, value: &T) -> Option<HandlerId> {
        let mut handled_by = None;
        self.emit_until(value, |id, handled| {
            handled_by = handled.then_some(id);
            handled
        });
        handled_by
    }

    /// Delivers every observer, ignoring their return values.
    pub fn emit_all(&self, value: &T) {
        self.emit_until(value, |_, _| false);
    }

    /// Delivers one phase until a handler returns true; reports whether one did.
    pub(crate) fn emit_phase_handled(&self, value: &T, after: bool) -> bool {
        let mut handled = false;
        self.emit_in(
            value,
            &self.phase_ids(after),
            |_, result| {
                handled = result;
                result
            },
            || false,
        );
        handled
    }
}

/// One GObject "notify" emission of an object that is not a widget: the property name.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PropertyNotify {
    pub name: &'static str,
}

/// GObject "notify" with its detail for non-widget objects: a handler connected with a detail
/// hears only that property, as "notify::name" does; one emission per changed property.
#[derive(Clone, Default)]
pub struct NotifySignal(Signal<PropertyNotify>);

impl NotifySignal {
    pub fn new() -> Self {
        Self(Signal::new())
    }

    pub fn connect(
        &self,
        detail: Option<&str>,
        callback: impl Fn(&PropertyNotify) + 'static,
    ) -> HandlerId {
        match detail.map(str::to_owned) {
            None => self.0.connect(callback),
            Some(detail) => self.0.connect(move |event| {
                if event.name == detail {
                    callback(event);
                }
            }),
        }
    }

    pub fn disconnect(&self, id: HandlerId) -> bool {
        self.0.disconnect(id)
    }

    pub fn emit(&self, name: &'static str) {
        self.0.emit(&PropertyNotify { name });
    }
}
