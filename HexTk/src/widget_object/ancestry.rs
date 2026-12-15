//! Module: hex_toolkit::widget_object::ancestry
//! Purpose: Guard captured widget geometry and policy against stale owners and ancestry.
//! Created: 2026-12-02
//! Architecture: A capture keeps the widget and its complete container ancestry weakly and
//! connects a parent-set observer to every member, so a reparent latches the guard even when it
//! is later reverted. Widgets embed one guard in their captures and refuse stale ones; the guard
//! runs no user callback and holds no borrow across one. Dropping it disconnects the observers.

use crate::signal::HandlerId;
use crate::widget::{WeakWidgetState, WidgetError, WidgetParentLifecycleKind, WidgetState};
use std::cell::Cell;
use std::rc::Rc;

/// Deepest container ancestry a guard captures; deeper hierarchies refuse the capture.
pub const MAX_GUARDED_ANCESTRY: usize = 256;

/// Why a guarded capture can no longer be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetAncestryError {
    /// The capture belongs to another widget.
    Foreign,
    /// The widget or an ancestor was dropped or destroyed.
    Expired,
    /// A captured member changed its parent, even if the change was later reverted.
    Reparented,
    /// The owner's own captured source changed since the capture.
    Stale,
    /// The ancestry is deeper than MAX_GUARDED_ANCESTRY.
    TooDeep,
}

impl std::fmt::Display for WidgetAncestryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "guarded widget capture: {self:?}")
    }
}

impl std::error::Error for WidgetAncestryError {}

struct GuardObserver {
    member: WeakWidgetState,
    handler: HandlerId,
}

/// Weak widget plus complete ancestry with a shared change latch. Clones share the latch and
/// the observers, which disconnect when the last clone drops.
#[derive(Clone)]
pub struct WidgetAncestryGuard {
    chain: Rc<[WeakWidgetState]>,
    latch: Rc<Cell<bool>>,
    _observers: Rc<GuardObservers>,
}

struct GuardObservers(Vec<GuardObserver>);

impl Drop for GuardObservers {
    fn drop(&mut self) {
        for observer in &self.0 {
            if let Some(member) = observer.member.upgrade() {
                member.disconnect_parent_lifecycle(
                    WidgetParentLifecycleKind::ParentSet,
                    observer.handler,
                );
            }
        }
    }
}

impl std::fmt::Debug for WidgetAncestryGuard {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WidgetAncestryGuard")
            .field("depth", &self.chain.len())
            .field("latched", &self.latch.get())
            .finish()
    }
}

impl WidgetAncestryGuard {
    /// Capture a live widget and every container ancestor up to its root.
    pub fn capture(widget: &WidgetState) -> Result<Self, WidgetAncestryError> {
        let mut chain = Vec::new();
        let mut current = Some(widget.clone());
        while let Some(member) = current {
            if member.is_destroyed() {
                return Err(WidgetAncestryError::Expired);
            }
            if chain.len() == MAX_GUARDED_ANCESTRY {
                return Err(WidgetAncestryError::TooDeep);
            }
            current = member.container_parent();
            chain.push(member);
        }
        let latch = Rc::new(Cell::new(false));
        let mut observers = Vec::with_capacity(chain.len());
        for member in &chain {
            let flag = latch.clone();
            let handler = member
                .connect_parent_lifecycle(WidgetParentLifecycleKind::ParentSet, false, move |_| {
                    flag.set(true)
                })
                .map_err(|_: WidgetError| WidgetAncestryError::Expired)?;
            observers.push(GuardObserver {
                member: member.downgrade(),
                handler,
            });
        }
        Ok(Self {
            chain: chain.iter().map(WidgetState::downgrade).collect(),
            latch,
            _observers: Rc::new(GuardObservers(observers)),
        })
    }

    /// Captured depth, the widget itself included.
    pub fn depth(&self) -> usize {
        self.chain.len()
    }

    /// The guarded widget while it is alive.
    pub fn widget(&self) -> Option<WidgetState> {
        self.chain.first().and_then(WeakWidgetState::upgrade)
    }

    /// Refuse use for another widget, after destruction or after any captured reparent; the
    /// live ancestry must still be exactly the captured one.
    pub fn check(&self, widget: &WidgetState) -> Result<(), WidgetAncestryError> {
        let owner = self.widget().ok_or(WidgetAncestryError::Expired)?;
        if !owner.shares_state_with(widget) {
            return Err(WidgetAncestryError::Foreign);
        }
        self.check_current()
    }

    /// The same checks without naming the widget.
    pub fn check_current(&self) -> Result<(), WidgetAncestryError> {
        let expired = self
            .chain
            .iter()
            .any(|member| member.upgrade().is_none_or(|member| member.is_destroyed()));
        if expired {
            return Err(WidgetAncestryError::Expired);
        }
        if self.latch.get() {
            return Err(WidgetAncestryError::Reparented);
        }
        let mut expected = self.chain.iter();
        let mut current = self.widget();
        while let Some(member) = current {
            let captured = expected
                .next()
                .and_then(WeakWidgetState::upgrade)
                .ok_or(WidgetAncestryError::Reparented)?;
            if !captured.shares_state_with(&member) {
                return Err(WidgetAncestryError::Reparented);
            }
            if member.is_destroyed() {
                return Err(WidgetAncestryError::Expired);
            }
            current = member.container_parent();
        }
        match expected.next() {
            None => Ok(()),
            Some(_) => Err(WidgetAncestryError::Reparented),
        }
    }

    /// True once any captured member changed its parent.
    pub fn is_latched(&self) -> bool {
        self.latch.get()
    }
}

/// Operation-scoped dirty latch over watched widgets (changes, destruction, reparenting,
/// no-show-all), Label presentation and flag() sources; observers disconnect on drop.
pub(crate) struct WidgetChangeLatch {
    flag: Rc<Cell<bool>>,
    observers: Vec<LatchObserver>,
}

enum LatchObserver {
    Widget {
        member: WeakWidgetState,
        changed: HandlerId,
        parent: HandlerId,
        no_show_all: HandlerId,
    },
    Label {
        label: crate::widget::WeakLabel,
        changed: HandlerId,
    },
}

impl WidgetChangeLatch {
    pub(crate) fn new() -> Self {
        Self {
            flag: Rc::new(Cell::new(false)),
            observers: Vec::new(),
        }
    }

    /// Watch one widget; a destroyed one latches immediately.
    pub(crate) fn watch(&mut self, widget: &WidgetState) {
        let setter = |flag: &Rc<Cell<bool>>| {
            let flag = flag.clone();
            move || flag.set(true)
        };
        let latch = setter(&self.flag);
        let Ok(changed) = widget.connect_changed(move |_| latch()) else {
            self.flag.set(true);
            return;
        };
        let latch = setter(&self.flag);
        let parent = widget
            .connect_parent_lifecycle(WidgetParentLifecycleKind::ParentSet, false, move |_| {
                latch()
            })
            .expect("a live widget admits observers");
        let latch = setter(&self.flag);
        let no_show_all = widget
            .connect_no_show_all_changed(move |_| latch())
            .expect("a live widget admits observers");
        self.observers.push(LatchObserver::Widget {
            member: widget.downgrade(),
            changed,
            parent,
            no_show_all,
        });
    }

    /// Watch a widget and every container ancestor.
    pub(crate) fn watch_ancestry(&mut self, widget: &WidgetState) {
        let mut current = Some(widget.clone());
        let mut depth = 0;
        while let Some(member) = current {
            if depth == MAX_GUARDED_ANCESTRY {
                self.flag.set(true);
                return;
            }
            self.watch(&member);
            current = member.container_parent();
            depth += 1;
        }
    }

    /// Watch a Label's widget and its committed text and presentation changes.
    pub(crate) fn watch_label(&mut self, label: &crate::widget::Label) {
        self.watch(&label.widget());
        let flag = self.flag.clone();
        let changed = label.connect_changed(move |_| flag.set(true));
        self.observers.push(LatchObserver::Label {
            label: label.downgrade(),
            changed,
        });
    }

    pub(crate) fn flag(&self) -> Rc<Cell<bool>> {
        self.flag.clone()
    }

    pub(crate) fn is_latched(&self) -> bool {
        self.flag.get()
    }
}

impl Drop for WidgetChangeLatch {
    fn drop(&mut self) {
        for observer in &self.observers {
            match observer {
                LatchObserver::Widget {
                    member,
                    changed,
                    parent,
                    no_show_all,
                } => {
                    if let Some(member) = member.upgrade() {
                        member.disconnect_changed(*changed);
                        member.disconnect_parent_lifecycle(
                            WidgetParentLifecycleKind::ParentSet,
                            *parent,
                        );
                        member.disconnect_no_show_all_changed(*no_show_all);
                    }
                }
                LatchObserver::Label { label, changed } => {
                    if let Some(label) = label.upgrade() {
                        label.disconnect_changed(*changed);
                    }
                }
            }
        }
    }
}

/// A value captured from one widget with its guarded ancestry and a shared dirty latch (widget,
/// children, class source); use refuses other widgets, any later change, reparent or death.
pub struct WidgetCapture<T> {
    value: T,
    guard: WidgetAncestryGuard,
    latch: Rc<CaptureLatch>,
    revision: Option<(Rc<RevisionProbe>, u64)>,
}

// Reads the owning class's current revision; None once the owner is gone.
type RevisionProbe = dyn Fn() -> Option<u64>;

impl<T: Clone> Clone for WidgetCapture<T> {
    fn clone(&self) -> Self {
        Self {
            value: self.value.clone(),
            guard: self.guard.clone(),
            latch: self.latch.clone(),
            revision: self.revision.clone(),
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for WidgetCapture<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WidgetCapture")
            .field("value", &self.value)
            .field("stale", &self.latch.latch.is_latched())
            .finish()
    }
}

type CaptureCleanup = Box<dyn FnOnce()>;

struct CaptureLatch {
    latch: WidgetChangeLatch,
    cleanups: std::cell::RefCell<Vec<CaptureCleanup>>,
}

impl Drop for CaptureLatch {
    fn drop(&mut self) {
        for cleanup in self.cleanups.get_mut().drain(..) {
            cleanup();
        }
    }
}

impl<T> WidgetCapture<T> {
    /// Capture with observers on the owner widget and the given children.
    pub(crate) fn new<'a>(
        owner: &WidgetState,
        children: impl IntoIterator<Item = &'a WidgetState>,
        value: T,
    ) -> Result<Self, WidgetAncestryError> {
        let guard = WidgetAncestryGuard::capture(owner)?;
        let mut latch = WidgetChangeLatch::new();
        latch.watch(owner);
        for child in children {
            latch.watch(child);
        }
        Ok(Self {
            value,
            guard,
            latch: Rc::new(CaptureLatch {
                latch,
                cleanups: std::cell::RefCell::new(Vec::new()),
            }),
            revision: None,
        })
    }

    /// Also require the owning class's revision to equal its value now.
    pub(crate) fn with_revision(mut self, probe: impl Fn() -> Option<u64> + 'static) -> Self {
        let current = probe();
        match current {
            Some(revision) => self.revision = Some((Rc::new(probe), revision)),
            None => self.invalidate(),
        }
        self
    }

    /// Replace the captured value, keeping the guard, latch and revision.
    pub(crate) fn with_value<U>(self, value: U) -> WidgetCapture<U> {
        WidgetCapture {
            value,
            guard: self.guard,
            latch: self.latch,
            revision: self.revision,
        }
    }

    /// The captured owner revision, when the class supplies one.
    pub fn revision(&self) -> Option<u64> {
        self.revision.as_ref().map(|(_, revision)| *revision)
    }

    /// Connect the owning class's change source: connect receives the latch setter and returns
    /// the disconnect to run when the last clone drops.
    pub(crate) fn connect_source(&self, connect: impl FnOnce(Box<dyn Fn()>) -> CaptureCleanup) {
        let flag = self.latch.latch.flag();
        let cleanup = connect(Box::new(move || flag.set(true)));
        self.latch.cleanups.borrow_mut().push(cleanup);
    }

    /// Mark the capture stale from inside the owning class.
    pub(crate) fn invalidate(&self) {
        self.latch.latch.flag().set(true);
    }

    /// The captured value, whatever has happened since; it stays owned by the capture.
    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn into_value(self) -> T {
        self.value
    }

    pub fn is_stale(&self) -> bool {
        let revised = self
            .revision
            .as_ref()
            .is_some_and(|(probe, revision)| probe() != Some(*revision));
        self.latch.latch.is_latched() || revised
    }

    /// Admit use for this exact widget while nothing changed since the capture.
    pub fn check(&self, widget: &WidgetState) -> Result<(), WidgetAncestryError> {
        self.guard.check(widget)?;
        if self.is_stale() {
            return Err(WidgetAncestryError::Stale);
        }
        Ok(())
    }

    /// The value, admitted by check.
    pub fn current(&self, widget: &WidgetState) -> Result<&T, WidgetAncestryError> {
        self.check(widget)?;
        Ok(&self.value)
    }
}
