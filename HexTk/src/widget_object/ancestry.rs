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
            }
        }
    }
}
