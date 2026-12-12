//! Module: hex_toolkit.widget_tree
//! Purpose: Own ordered widget hierarchy with checked local node identities.
//! Created: 2026-10-05
//! Architecture: An ordered local registry owns WidgetState handles; structural commits emit
//! change events outside borrows. Logical ancestry is separate from concrete parenting and
//! native routing.

use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::widget::WidgetState;
use crate::widget_object::OwnedWidget;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fmt;
use std::rc::{Rc, Weak};

/// Nonreusable registry-owned identity, independent of a widget's screen state.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct WidgetNodeId {
    owner: OwnerId,
    sequence: u64,
}

/// Structural mutation or handle failure; errors leave structure unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WidgetTreeError {
    /// The handle belongs to a different hierarchy.
    ForeignNode,
    /// The node was removed or never admitted.
    MissingNode,
    Destroyed,
    /// Reparenting to self or a descendant would create a cycle.
    Cycle,
    InvalidPosition,
}

impl fmt::Display for WidgetTreeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "widget hierarchy error: {self:?}")
    }
}

impl std::error::Error for WidgetTreeError {}

/// Owned structural snapshot carried by change events. State handles share properties,
/// not structure; the object retains subclass/model state.
#[derive(Clone)]
pub struct WidgetNodeSnapshot {
    pub id: WidgetNodeId,
    pub parent: Option<WidgetNodeId>,
    pub children: Vec<WidgetNodeId>,
    pub widget: WidgetState,
    pub object: OwnedWidget,
}

/// One committed structural transition; recursive callbacks observe own revisions.
#[derive(Clone)]
pub enum WidgetTreeChange {
    /// The node was admitted before callbacks begin.
    Inserted {
        revision: u64,
        node: WidgetNodeSnapshot,
        position: usize,
    },
    /// A node changed parent or sibling position; position is in the final list.
    Reparented {
        revision: u64,
        node: WidgetNodeSnapshot,
        previous_parent: Option<WidgetNodeId>,
        previous_position: usize,
        position: usize,
    },
    /// All listed nodes are absent before callbacks; their widget state stays owned.
    Removed {
        revision: u64,
        nodes: Vec<WidgetNodeSnapshot>,
    },
}

struct Node {
    parent: Option<WidgetNodeId>,
    children: Vec<WidgetNodeId>,
    widget: WidgetState,
    object: OwnedWidget,
}

struct State {
    owner: OwnerId,
    next_id: u64,
    revision: u64,
    roots: Vec<WidgetNodeId>,
    nodes: BTreeMap<WidgetNodeId, Node>,
}

struct Inner {
    state: RefCell<State>,
    changed: Signal<WidgetTreeChange>,
}

impl State {
    fn node(&self, id: WidgetNodeId) -> Result<&Node, WidgetTreeError> {
        if id.owner != self.owner {
            return Err(WidgetTreeError::ForeignNode);
        }
        self.nodes.get(&id).ok_or(WidgetTreeError::MissingNode)
    }

    fn live(&self, id: WidgetNodeId) -> Result<&Node, WidgetTreeError> {
        let node = self.node(id)?;
        if node.widget.is_destroyed() {
            return Err(WidgetTreeError::Destroyed);
        }
        Ok(node)
    }

    fn siblings(
        &self,
        parent: Option<WidgetNodeId>,
    ) -> Result<&Vec<WidgetNodeId>, WidgetTreeError> {
        match parent {
            Some(id) => Ok(&self.node(id)?.children),
            None => Ok(&self.roots),
        }
    }

    fn siblings_mut(&mut self, parent: Option<WidgetNodeId>) -> &mut Vec<WidgetNodeId> {
        match parent {
            Some(id) => {
                &mut self
                    .nodes
                    .get_mut(&id)
                    .expect("validated widget parent")
                    .children
            }
            None => &mut self.roots,
        }
    }

    fn position(&self, id: WidgetNodeId, parent: Option<WidgetNodeId>) -> usize {
        self.siblings(parent)
            .ok()
            .and_then(|siblings| siblings.iter().position(|entry| *entry == id))
            .expect("admitted widget has parent membership")
    }

    fn snapshot(&self, id: WidgetNodeId) -> Result<WidgetNodeSnapshot, WidgetTreeError> {
        let node = self.node(id)?;
        Ok(WidgetNodeSnapshot {
            id,
            parent: node.parent,
            children: node.children.clone(),
            widget: node.widget.clone(),
            object: node.object.clone(),
        })
    }
}

/// Shared logical hierarchy: duplicate WidgetState registrations get independent IDs;
/// removal keeps state. Destroyed nodes stay readable/removable but ineffective for input.
#[derive(Clone)]
pub struct WidgetTree {
    inner: Rc<Inner>,
}

#[derive(Clone)]
pub struct WeakWidgetTree {
    inner: Weak<Inner>,
}

impl WeakWidgetTree {
    pub fn upgrade(&self) -> Option<WidgetTree> {
        self.inner.upgrade().map(|inner| WidgetTree { inner })
    }
}

impl Default for WidgetTree {
    fn default() -> Self {
        Self::new()
    }
}

impl WidgetTree {
    pub fn new() -> Self {
        let state = State {
            owner: OwnerId::new(),
            next_id: 0,
            revision: 0,
            roots: Vec::new(),
            nodes: BTreeMap::new(),
        };
        Self {
            inner: Rc::new(Inner {
                state: RefCell::new(state),
                changed: Signal::new(),
            }),
        }
    }

    pub fn downgrade(&self) -> WeakWidgetTree {
        WeakWidgetTree {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.state.borrow().nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn revision(&self) -> u64 {
        self.inner.state.borrow().revision
    }

    pub fn roots(&self) -> Vec<WidgetNodeId> {
        self.inner.state.borrow().roots.clone()
    }

    /// Owned structural snapshot, available even for destroyed state.
    pub fn snapshot(&self, id: WidgetNodeId) -> Result<WidgetNodeSnapshot, WidgetTreeError> {
        self.inner.state.borrow().snapshot(id)
    }

    pub fn insert(
        &self,
        widget: WidgetState,
        parent: Option<WidgetNodeId>,
        position: usize,
    ) -> Result<WidgetNodeId, WidgetTreeError> {
        self.insert_object(OwnedWidget::new(widget), parent, position)
    }

    /// Admit a live concrete widget at a checked slot; rejection consumes no identity.
    /// Admission callbacks may immediately remove the returned node.
    pub fn insert_object(
        &self,
        object: OwnedWidget,
        parent: Option<WidgetNodeId>,
        position: usize,
    ) -> Result<WidgetNodeId, WidgetTreeError> {
        let widget = object.widget_state();
        if widget.is_destroyed() {
            return Err(WidgetTreeError::Destroyed);
        }
        let (id, change) = {
            let mut state = self.inner.state.borrow_mut();
            if let Some(parent) = parent {
                state.live(parent)?;
            }
            if position > state.siblings(parent)?.len() {
                return Err(WidgetTreeError::InvalidPosition);
            }
            state.next_id += 1;
            state.revision += 1;
            let id = WidgetNodeId {
                owner: state.owner,
                sequence: state.next_id,
            };
            state.nodes.insert(
                id,
                Node {
                    parent,
                    children: Vec::new(),
                    widget,
                    object,
                },
            );
            state.siblings_mut(parent).insert(position, id);
            let node = state.snapshot(id)?;
            (
                id,
                WidgetTreeChange::Inserted {
                    revision: state.revision,
                    node,
                    position,
                },
            )
        };
        self.inner.changed.emit(&change);
        Ok(id)
    }

    /// Atomically change parent and final sibling slot; moving within one list uses the
    /// post-removal count. Self/descendant destinations are rejected; a no-op emits nothing.
    pub fn reparent(
        &self,
        id: WidgetNodeId,
        parent: Option<WidgetNodeId>,
        position: usize,
    ) -> Result<(), WidgetTreeError> {
        let change = {
            let mut state = self.inner.state.borrow_mut();
            let previous_parent = state.live(id)?.parent;
            let mut ancestor = parent;
            while let Some(candidate) = ancestor {
                if candidate == id {
                    return Err(WidgetTreeError::Cycle);
                }
                ancestor = state.live(candidate)?.parent;
            }
            let previous_position = state.position(id, previous_parent);
            let count = state.siblings(parent)?.len() - usize::from(parent == previous_parent);
            if position > count {
                return Err(WidgetTreeError::InvalidPosition);
            }
            if parent == previous_parent && position == previous_position {
                return Ok(());
            }
            state
                .siblings_mut(previous_parent)
                .remove(previous_position);
            state.siblings_mut(parent).insert(position, id);
            state
                .nodes
                .get_mut(&id)
                .expect("validated widget node")
                .parent = parent;
            state.revision += 1;
            WidgetTreeChange::Reparented {
                revision: state.revision,
                node: state.snapshot(id)?,
                previous_parent,
                previous_position,
                position,
            }
        };
        self.inner.changed.emit(&change);
        Ok(())
    }

    /// Remove one subtree without destroying its WidgetState; the event lists snapshots in
    /// preorder. Removed nodes drop after observers run, outside the registry borrow.
    pub fn remove_subtree(&self, id: WidgetNodeId) -> Result<(), WidgetTreeError> {
        let (change, removed) = {
            let mut state = self.inner.state.borrow_mut();
            let parent = state.node(id)?.parent;
            let mut pending = vec![id];
            let mut snapshots = Vec::new();
            while let Some(next) = pending.pop() {
                let snapshot = state.snapshot(next)?;
                pending.extend(snapshot.children.iter().rev().copied());
                snapshots.push(snapshot);
            }
            let position = state.position(id, parent);
            state.siblings_mut(parent).remove(position);
            let removed: Vec<_> = snapshots
                .iter()
                .filter_map(|snapshot| state.nodes.remove(&snapshot.id))
                .collect();
            state.revision += 1;
            (
                WidgetTreeChange::Removed {
                    revision: state.revision,
                    nodes: snapshots,
                },
                removed,
            )
        };
        self.inner.changed.emit(&change);
        drop(removed);
        Ok(())
    }

    /// True when this node and every ancestor are public-visible, child-visible and live.
    /// Describes local state, never native mapping or occlusion.
    pub fn is_effectively_visible(&self, id: WidgetNodeId) -> Result<bool, WidgetTreeError> {
        self.effective(id, WidgetState::is_effectively_visible)
    }

    /// Whether this node and every logical/concrete ancestor are sensitive and live.
    /// Visibility is separate; input consumers typically require both results.
    pub fn is_effectively_sensitive(&self, id: WidgetNodeId) -> Result<bool, WidgetTreeError> {
        self.effective(id, WidgetState::is_effectively_sensitive)
    }

    fn effective(
        &self,
        id: WidgetNodeId,
        enabled: impl Fn(&WidgetState) -> bool,
    ) -> Result<bool, WidgetTreeError> {
        let state = self.inner.state.borrow();
        let mut candidate = Some(id);
        while let Some(id) = candidate {
            let node = state.node(id)?;
            if !enabled(&node.widget) {
                return Ok(false);
            }
            candidate = node.parent;
        }
        Ok(true)
    }

    /// Subscribe to committed structural transitions. Recursive mutations are
    /// supported; capture WeakWidgetTree to avoid retaining the emitter.
    pub fn connect_changed(&self, callback: impl Fn(&WidgetTreeChange) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }
}
