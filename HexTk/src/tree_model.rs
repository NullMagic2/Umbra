//! Module: hex_toolkit::tree_model
//! Purpose: Own typed trees, stable row identities and committed change events.
//! Created: 2026-10-06
//! Architecture: TreePath supplies positions, OwnerId scopes generation handles, and
//! Signal delivers owned historical changes outside model borrows. No GTK class dispatch.
//! Behavioral provenance: GTK 3.24.52 gtktreestore.c and gtktreemodel.c, GTK Team,
//! Jonathan Blandford/Red Hat and the GTK authors, LGPL-2.0-or-later; independent Rust
//! translation of unsorted sibling insertion, traversal, removal and ordering conventions.

use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::tree_path::{TreePath, TreePathError};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

/// Owner-scoped stable slot generation. Sibling changes retain this identity;
/// subtree removal invalidates it permanently, including after slot reuse.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TreeRowHandle {
    owner: OwnerId,
    slot: usize,
    generation: u64,
}

/// Owned row readout: path and parent describe the captured position and Rc owns
/// the immutable value without calling Clone; interior mutability of T is not observed.
#[derive(Debug)]
pub struct TreeRowSnapshot<T> {
    pub handle: TreeRowHandle,
    pub path: Rc<TreePath>,
    pub parent: Option<TreeRowHandle>,
    pub child_count: usize,
    pub value: Rc<T>,
}

impl<T> Clone for TreeRowSnapshot<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            path: self.path.clone(),
            parent: self.parent,
            child_count: self.child_count,
            value: self.value.clone(),
        }
    }
}

/// One committed tree operation; order maps use GTK's new-position-to-old-position
/// convention. Removal owns every removed row in preorder, including its old path.
#[derive(Debug)]
pub enum TreeChangeKind<T> {
    Inserted(TreeRowSnapshot<T>),
    /// Complete removed subtree and captured next sibling at the removed root level.
    Removed {
        rows: Vec<TreeRowSnapshot<T>>,
        next_sibling: Option<TreeRowHandle>,
    },
    /// Replacement; no caller Eq is required, so every accepted set emits.
    Updated {
        before: TreeRowSnapshot<T>,
        after: TreeRowSnapshot<T>,
    },
    Reordered {
        parent: Option<TreeRowHandle>,
        order: Vec<TreeRowHandle>,
        old_positions: Vec<usize>,
    },
}

impl<T> Clone for TreeChangeKind<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Inserted(row) => Self::Inserted(row.clone()),
            Self::Removed { rows, next_sibling } => Self::Removed {
                rows: rows.clone(),
                next_sibling: *next_sibling,
            },
            Self::Updated { before, after } => Self::Updated {
                before: before.clone(),
                after: after.clone(),
            },
            Self::Reordered {
                parent,
                order,
                old_positions,
            } => Self::Reordered {
                parent: *parent,
                order: order.clone(),
                old_positions: old_positions.clone(),
            },
        }
    }
}

/// Committed change; first-child insertion and last-child removal carry the
/// committed parent row in the same event (GTK row-has-child-toggled).
#[derive(Debug)]
pub struct TreeChange<T> {
    pub revision: u64,
    pub kind: TreeChangeKind<T>,
    pub parent_child_toggled: Option<TreeRowSnapshot<T>>,
}

impl<T> Clone for TreeChange<T> {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            kind: self.kind.clone(),
            parent_child_toggled: self.parent_child_toggled.clone(),
        }
    }
}

/// GtkTreeModel row signal published by a proxy model, in GTK emission order. Paths are proxy
/// paths at delivery time; old_positions maps each new position to its old position.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeRowSignal<H> {
    RowChanged {
        path: TreePath,
        row: H,
    },
    RowInserted {
        path: TreePath,
        row: H,
    },
    RowHasChildToggled {
        path: TreePath,
        row: H,
    },
    RowDeleted {
        path: TreePath,
    },
    RowsReordered {
        path: TreePath,
        parent: Option<H>,
        old_positions: Vec<usize>,
    },
}

/// Proxy level cache shared by the filter and sort models: built levels are keyed by their
/// source parent (None is the unrooted top level) and count external row references.
#[derive(Debug, Default)]
pub(crate) struct TreeLevelCache {
    levels: BTreeMap<Option<TreeRowHandle>, BTreeMap<TreeRowHandle, usize>>,
}

impl TreeLevelCache {
    pub(crate) fn is_built(&self, level: Option<TreeRowHandle>) -> bool {
        self.levels.contains_key(&level)
    }

    pub(crate) fn build(&mut self, level: Option<TreeRowHandle>) {
        self.levels.entry(level).or_default();
    }

    pub(crate) fn built(&self) -> Vec<Option<TreeRowHandle>> {
        self.levels.keys().copied().collect()
    }

    pub(crate) fn level_refs(&self, level: Option<TreeRowHandle>) -> usize {
        self.levels
            .get(&level)
            .map_or(0, |rows| rows.values().sum())
    }

    pub(crate) fn row_refs(&self, level: Option<TreeRowHandle>, row: TreeRowHandle) -> usize {
        self.levels
            .get(&level)
            .and_then(|rows| rows.get(&row))
            .copied()
            .unwrap_or(0)
    }

    pub(crate) fn reference(&mut self, level: Option<TreeRowHandle>, row: TreeRowHandle) {
        *self
            .levels
            .entry(level)
            .or_default()
            .entry(row)
            .or_default() += 1;
    }

    /// False when the row holds no reference in that level.
    pub(crate) fn unreference(&mut self, level: Option<TreeRowHandle>, row: TreeRowHandle) -> bool {
        let Some(count) = self
            .levels
            .get_mut(&level)
            .and_then(|rows| rows.get_mut(&row))
        else {
            return false;
        };
        *count -= 1;
        if *count == 0 {
            self.levels.get_mut(&level).map(|rows| rows.remove(&row));
        }
        true
    }

    /// Drops the row's references and the level of its children.
    pub(crate) fn forget(&mut self, level: Option<TreeRowHandle>, row: TreeRowHandle) {
        if let Some(rows) = self.levels.get_mut(&level) {
            rows.remove(&row);
        }
        self.levels.remove(&Some(row));
    }

    pub(crate) fn free(&mut self, level: Option<TreeRowHandle>) {
        self.levels.remove(&level);
    }

    pub(crate) fn clear(&mut self) {
        self.levels.clear();
    }

    /// Frees child levels deepest first when they hold no references, have no remaining built
    /// child level and the caller does not retain them; the top level always stays.
    pub(crate) fn release<T>(
        &mut self,
        source: &TreeModel<T>,
        retain: impl Fn(&Self, TreeRowHandle) -> bool,
    ) {
        let mut rows: Vec<(usize, TreeRowHandle)> = self
            .levels
            .keys()
            .flatten()
            .map(|row| (source.depth(*row).unwrap_or(0), *row))
            .collect();
        rows.sort_by(|left, right| right.0.cmp(&left.0));
        for (_, row) in rows {
            let has_child_level = self
                .levels
                .keys()
                .flatten()
                .any(|child| source.parent(*child).ok().flatten() == Some(row));
            if has_child_level || self.level_refs(Some(row)) > 0 || retain(self, row) {
                continue;
            }
            self.levels.remove(&Some(row));
        }
    }
}

/// Validation failures leave logical rows and revision unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeModelError {
    ForeignHandle,
    /// Removed, absent or superseded slot generation.
    StaleHandle,
    /// Position is less than the supported append sentinel, minus one.
    InvalidPosition,
    /// An indexed child does not exist.
    IndexOutOfBounds,
    /// A requested path is empty or contains a negative index.
    InvalidPath,
    /// A supplied parent does not own the supplied sibling.
    ParentMismatch,
    NotSiblings,
    /// Reorder is not a complete bijection of sibling positions.
    InvalidPermutation,
    Path(TreePathError),
}

/// Rejected insertion retains the original T for the caller.
#[derive(Debug)]
pub struct TreeInsertError<T> {
    pub error: TreeModelError,
    pub value: T,
}

/// Rejected value replacement retains the original T for the caller.
#[derive(Debug)]
pub struct TreeSetError<T> {
    pub error: TreeModelError,
    pub value: T,
}

struct Node<T> {
    value: Rc<T>,
    parent: Option<usize>,
    sibling_index: usize,
    children: Vec<usize>,
}

struct Slot<T> {
    generation: u64,
    node: Option<Node<T>>,
}

struct State<T> {
    owner: OwnerId,
    revision: u64,
    live: usize,
    slots: Vec<Slot<T>>,
    roots: Vec<usize>,
    free: Vec<usize>,
}

impl<T> State<T> {
    fn handle(&self, slot: usize) -> TreeRowHandle {
        TreeRowHandle {
            owner: self.owner,
            slot,
            generation: self.slots[slot].generation,
        }
    }

    fn locate(&self, handle: TreeRowHandle) -> Result<usize, TreeModelError> {
        if handle.owner != self.owner {
            return Err(TreeModelError::ForeignHandle);
        }
        match self.slots.get(handle.slot) {
            Some(slot) if slot.generation == handle.generation && slot.node.is_some() => {
                Ok(handle.slot)
            }
            _ => Err(TreeModelError::StaleHandle),
        }
    }

    fn node(&self, slot: usize) -> &Node<T> {
        self.slots[slot].node.as_ref().expect("live tree slot")
    }

    fn node_mut(&mut self, slot: usize) -> &mut Node<T> {
        self.slots[slot].node.as_mut().expect("live tree slot")
    }

    fn siblings(&self, parent: Option<usize>) -> &[usize] {
        match parent {
            Some(slot) => &self.node(slot).children,
            None => &self.roots,
        }
    }

    fn siblings_mut(&mut self, parent: Option<usize>) -> &mut Vec<usize> {
        match parent {
            Some(slot) => &mut self.node_mut(slot).children,
            None => &mut self.roots,
        }
    }

    fn parent_slot(&self, parent: Option<TreeRowHandle>) -> Result<Option<usize>, TreeModelError> {
        parent.map(|handle| self.locate(handle)).transpose()
    }

    fn index(&self, slot: usize) -> usize {
        self.node(slot).sibling_index
    }

    // Refresh only the changed level; paths then walk cached positions in O(depth).
    fn refresh_indices(&mut self, parent: Option<usize>) {
        for index in 0..self.siblings(parent).len() {
            let slot = self.siblings(parent)[index];
            self.node_mut(slot).sibling_index = index;
        }
    }

    fn path(&self, slot: usize) -> TreePath {
        let mut indices = Vec::new();
        let mut current = Some(slot);
        while let Some(row) = current {
            indices.push(self.index(row) as i32);
            current = self.node(row).parent;
        }
        indices.reverse();
        TreePath::from_indices(&indices).expect("sibling indices are nonnegative")
    }

    fn snapshot(&self, slot: usize) -> TreeRowSnapshot<T> {
        let node = self.node(slot);
        TreeRowSnapshot {
            handle: self.handle(slot),
            path: Rc::new(self.path(slot)),
            parent: node.parent.map(|parent| self.handle(parent)),
            child_count: node.children.len(),
            value: node.value.clone(),
        }
    }

    fn relative_insert(
        &self,
        parent: Option<TreeRowHandle>,
        sibling: Option<TreeRowHandle>,
        before: bool,
    ) -> Result<(Option<TreeRowHandle>, i32), TreeModelError> {
        let supplied_parent = self.parent_slot(parent)?;
        let Some(sibling) = sibling else {
            return Ok((parent, if before { -1 } else { 0 }));
        };
        let slot = self.locate(sibling)?;
        let actual_parent = self.node(slot).parent;
        if parent.is_some() && supplied_parent != actual_parent {
            return Err(TreeModelError::ParentMismatch);
        }
        Ok((
            actual_parent.map(|row| self.handle(row)),
            (self.index(slot) + usize::from(!before)) as i32,
        ))
    }

    fn subtree(&self, root: usize) -> Vec<usize> {
        let mut rows = Vec::new();
        let mut pending = vec![root];
        while let Some(slot) = pending.pop() {
            rows.push(slot);
            pending.extend(self.node(slot).children.iter().rev().copied());
        }
        rows
    }
}

struct Inner<T> {
    state: RefCell<State<T>>,
    changed: Signal<TreeChange<T>>,
}

/// Shared unsorted typed hierarchy: rows are never reparented (no cycles) and sibling moves
/// carry subtrees. Callbacks and T drops run outside borrows.
pub struct TreeModel<T> {
    inner: Rc<Inner<T>>,
}

impl<T> Clone for TreeModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Default for TreeModel<T> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WeakTreeModel<T> {
    inner: Weak<Inner<T>>,
}

impl<T> Clone for WeakTreeModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> WeakTreeModel<T> {
    pub fn upgrade(&self) -> Option<TreeModel<T>> {
        self.inner.upgrade().map(|inner| TreeModel { inner })
    }
}

// Ordinary references follow stable model identities; proxy references keep independent paths
// and change only via proxy notifications. Registries hold weak row records.
struct ProxyRowPath {
    path: RefCell<Option<TreePath>>,
}

#[derive(Clone, Default)]
pub struct TreeRowReferenceProxy {
    rows: Rc<RefCell<Vec<Weak<ProxyRowPath>>>>,
}

fn level_change(path: &TreePath) -> Result<(&[i32], i32), TreeModelError> {
    match path.indices().split_last() {
        Some((index, prefix)) if path.indices().iter().all(|index| *index >= 0) => {
            Ok((prefix, *index))
        }
        _ => Err(TreeModelError::InvalidPath),
    }
}

impl TreeRowReferenceProxy {
    pub fn new() -> Self {
        Self::default()
    }

    fn register(&self, path: TreePath) -> Rc<ProxyRowPath> {
        let mut rows = self.rows.borrow_mut();
        rows.retain(|row| row.strong_count() != 0);
        let row = Rc::new(ProxyRowPath {
            path: RefCell::new(Some(path)),
        });
        rows.push(Rc::downgrade(&row));
        row
    }

    // Each live reference path is rewritten in place; None invalidates the reference.
    fn update(&self, mut transform: impl FnMut(&mut Vec<i32>) -> bool) {
        let rows: Vec<_> = {
            let mut weak = self.rows.borrow_mut();
            weak.retain(|row| row.strong_count() != 0);
            weak.iter().filter_map(Weak::upgrade).collect()
        };
        for row in rows {
            let mut path = row.path.borrow_mut();
            let Some(current) = path.as_ref() else {
                continue;
            };
            let mut indices = current.indices().to_vec();
            *path = if transform(&mut indices) {
                TreePath::from_indices(&indices).ok()
            } else {
                None
            };
        }
    }

    pub fn inserted(&self, path: &TreePath) -> Result<(), TreeModelError> {
        let (prefix, index) = level_change(path)?;
        let depth = prefix.len();
        self.update(|indices| {
            if indices.len() > depth && indices[..depth] == *prefix && indices[depth] >= index {
                indices[depth] = indices[depth].saturating_add(1);
            }
            true
        });
        Ok(())
    }

    pub fn deleted(&self, path: &TreePath) -> Result<(), TreeModelError> {
        let (prefix, index) = level_change(path)?;
        let depth = prefix.len();
        self.update(|indices| {
            if indices.len() > depth && indices[..depth] == *prefix {
                if indices[depth] == index {
                    return false;
                }
                if indices[depth] > index {
                    indices[depth] -= 1;
                }
            }
            true
        });
        Ok(())
    }

    /// Apply GTK's new-position-to-old-position order beneath parent.
    pub fn reordered(&self, parent: &TreePath, new_order: &[usize]) -> Result<(), TreeModelError> {
        let mut inverse = vec![usize::MAX; new_order.len()];
        for (new, old) in new_order.iter().copied().enumerate() {
            match inverse.get_mut(old) {
                Some(slot) if *slot == usize::MAX => *slot = new,
                _ => return Err(TreeModelError::InvalidPermutation),
            }
        }
        let depth = parent.depth();
        self.update(|indices| {
            if indices.len() > depth && indices.starts_with(parent.indices()) {
                if let Some(new) = inverse.get(indices[depth] as usize) {
                    indices[depth] = *new as i32;
                }
            }
            true
        });
        Ok(())
    }
}

pub struct TreeRowReference<T> {
    model: TreeModel<T>,
    handle: TreeRowHandle,
    proxy: Option<(TreeRowReferenceProxy, Rc<ProxyRowPath>)>,
}

impl<T> TreeRowReference<T> {
    pub fn new(model: &TreeModel<T>, path: &TreePath) -> Result<Self, TreeModelError> {
        Self::from_handle(model, model.resolve_path(path)?)
    }

    pub fn from_handle(
        model: &TreeModel<T>,
        handle: TreeRowHandle,
    ) -> Result<Self, TreeModelError> {
        model.validate(handle)?;
        Ok(Self {
            model: model.clone(),
            handle,
            proxy: None,
        })
    }

    pub fn new_proxy(
        proxy: &TreeRowReferenceProxy,
        model: &TreeModel<T>,
        path: &TreePath,
    ) -> Result<Self, TreeModelError> {
        let handle = model.resolve_path(path)?;
        Ok(Self {
            model: model.clone(),
            handle,
            proxy: Some((proxy.clone(), proxy.register(path.clone()))),
        })
    }

    pub fn inserted(proxy: &TreeRowReferenceProxy, path: &TreePath) -> Result<(), TreeModelError> {
        proxy.inserted(path)
    }

    pub fn deleted(proxy: &TreeRowReferenceProxy, path: &TreePath) -> Result<(), TreeModelError> {
        proxy.deleted(path)
    }

    pub fn reordered(
        proxy: &TreeRowReferenceProxy,
        path: &TreePath,
        new_order: &[usize],
    ) -> Result<(), TreeModelError> {
        proxy.reordered(path, new_order)
    }

    pub fn handle(&self) -> TreeRowHandle {
        self.handle
    }

    pub fn model(&self) -> &TreeModel<T> {
        &self.model
    }

    pub fn valid(&self) -> bool {
        self.path().is_some()
    }

    pub fn path(&self) -> Option<TreePath> {
        match &self.proxy {
            Some((_, row)) => row.path.borrow().clone(),
            None => self.model.path(self.handle).ok(),
        }
    }

    pub fn get(&self) -> Result<TreeRowSnapshot<T>, TreeModelError> {
        if self.proxy.is_some() {
            let path = self.path().ok_or(TreeModelError::StaleHandle)?;
            return self.model.get(self.model.resolve_path(&path)?);
        }
        self.model.get(self.handle)
    }

    pub fn copy(&self) -> Option<Self> {
        if let Some((proxy, _)) = &self.proxy {
            return Self::new_proxy(proxy, &self.model, &self.path()?).ok();
        }
        Self::from_handle(&self.model, self.handle).ok()
    }
}

impl<T: 'static> TreeModel<T> {
    pub fn filter_new(
        &self,
        root: Option<&TreePath>,
    ) -> Result<
        crate::tree_model_filter::TreeModelFilter<T>,
        crate::tree_model_filter::TreeFilterError,
    > {
        let root = root.map(|path| self.resolve_path(path)).transpose()?;
        crate::tree_model_filter::TreeModelFilter::new_all(self, root)
    }
}

impl<T> TreeModel<T> {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    revision: 0,
                    live: 0,
                    slots: Vec::new(),
                    roots: Vec::new(),
                    free: Vec::new(),
                }),
                changed: Signal::new(),
            }),
        }
    }

    pub fn downgrade(&self) -> WeakTreeModel<T> {
        WeakTreeModel {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn same_model(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn len(&self) -> usize {
        self.inner.state.borrow().live
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Commit counter, advanced once per emitted change; proxies use it as an iterator stamp.
    pub fn revision(&self) -> u64 {
        self.inner.state.borrow().revision
    }

    /// Validate a stable handle, distinguishing foreign and stale ownership.
    pub fn validate(&self, handle: TreeRowHandle) -> Result<(), TreeModelError> {
        self.inner.state.borrow().locate(handle).map(|_| ())
    }

    /// Resolve a nonempty positional path against current sibling orders.
    pub fn resolve_path(&self, path: &TreePath) -> Result<TreeRowHandle, TreeModelError> {
        if path.depth() == 0 {
            return Err(TreeModelError::InvalidPath);
        }
        let state = self.inner.state.borrow();
        let mut parent = None;
        for index in path.indices() {
            let index = usize::try_from(*index).map_err(|_| TreeModelError::InvalidPath)?;
            parent = Some(
                *state
                    .siblings(parent)
                    .get(index)
                    .ok_or(TreeModelError::IndexOutOfBounds)?,
            );
        }
        Ok(state.handle(parent.expect("nonempty path")))
    }

    /// Current positional path; later sibling operations may change it.
    pub fn path(&self, handle: TreeRowHandle) -> Result<TreePath, TreeModelError> {
        let state = self.inner.state.borrow();
        Ok(state.path(state.locate(handle)?))
    }

    /// Own the current row value and positional metadata.
    pub fn get(&self, handle: TreeRowHandle) -> Result<TreeRowSnapshot<T>, TreeModelError> {
        let state = self.inner.state.borrow();
        Ok(state.snapshot(state.locate(handle)?))
    }

    /// Owned immediate children in current sibling order; None selects top-level rows.
    pub fn children(
        &self,
        parent: Option<TreeRowHandle>,
    ) -> Result<Vec<TreeRowSnapshot<T>>, TreeModelError> {
        let state = self.inner.state.borrow();
        let siblings = state.siblings(state.parent_slot(parent)?);
        Ok(siblings.iter().map(|slot| state.snapshot(*slot)).collect())
    }

    pub fn child_count(&self, parent: Option<TreeRowHandle>) -> Result<usize, TreeModelError> {
        let state = self.inner.state.borrow();
        Ok(state.siblings(state.parent_slot(parent)?).len())
    }

    /// Indexed immediate child; indices beyond the sibling count return None.
    pub fn nth_child(
        &self,
        parent: Option<TreeRowHandle>,
        index: usize,
    ) -> Result<Option<TreeRowHandle>, TreeModelError> {
        let state = self.inner.state.borrow();
        Ok(state
            .siblings(state.parent_slot(parent)?)
            .get(index)
            .map(|slot| state.handle(*slot)))
    }

    pub fn parent(&self, handle: TreeRowHandle) -> Result<Option<TreeRowHandle>, TreeModelError> {
        let state = self.inner.state.borrow();
        Ok(state
            .node(state.locate(handle)?)
            .parent
            .map(|slot| state.handle(slot)))
    }

    fn adjacent(
        &self,
        handle: TreeRowHandle,
        next: bool,
    ) -> Result<Option<TreeRowHandle>, TreeModelError> {
        let state = self.inner.state.borrow();
        let slot = state.locate(handle)?;
        let index = state.index(slot);
        let target = if next {
            index.checked_add(1)
        } else {
            index.checked_sub(1)
        };
        Ok(target
            .and_then(|index| state.siblings(state.node(slot).parent).get(index))
            .map(|slot| state.handle(*slot)))
    }

    pub fn next(&self, handle: TreeRowHandle) -> Result<Option<TreeRowHandle>, TreeModelError> {
        self.adjacent(handle, true)
    }

    pub fn previous(&self, handle: TreeRowHandle) -> Result<Option<TreeRowHandle>, TreeModelError> {
        self.adjacent(handle, false)
    }

    /// GTK row depth: zero for top-level rows, one for their children.
    pub fn depth(&self, handle: TreeRowHandle) -> Result<usize, TreeModelError> {
        Ok(self.ancestors(handle)?.len())
    }

    /// Parent-first ancestor identities, ending at the top-level ancestor; excludes the row.
    pub fn ancestors(&self, handle: TreeRowHandle) -> Result<Vec<TreeRowHandle>, TreeModelError> {
        let state = self.inner.state.borrow();
        let mut current = state.node(state.locate(handle)?).parent;
        let mut ancestors = Vec::new();
        while let Some(slot) = current {
            ancestors.push(state.handle(slot));
            current = state.node(slot).parent;
        }
        Ok(ancestors)
    }

    pub fn is_ancestor(
        &self,
        ancestor: TreeRowHandle,
        descendant: TreeRowHandle,
    ) -> Result<bool, TreeModelError> {
        self.validate(ancestor)?;
        Ok(self.ancestors(descendant)?.contains(&ancestor))
    }

    /// Owned root-first preorder of one subtree, with each captured path intact.
    pub fn subtree(
        &self,
        handle: TreeRowHandle,
    ) -> Result<Vec<TreeRowSnapshot<T>>, TreeModelError> {
        let state = self.inner.state.borrow();
        let slots = state.subtree(state.locate(handle)?);
        Ok(slots.into_iter().map(|slot| state.snapshot(slot)).collect())
    }

    // Callers commit the revision first; emission happens with no model borrow held.
    fn publish(&self, kind: TreeChangeKind<T>, parent_child_toggled: Option<TreeRowSnapshot<T>>) {
        let change = TreeChange {
            revision: self.revision(),
            kind,
            parent_child_toggled,
        };
        self.inner.changed.emit(&change);
    }

    /// Inserts a populated row; minus one and oversized positions append, other negatives reject
    /// keeping T. Observers see the committed populated row, unlike GTK's empty-row sequence.
    pub fn insert(
        &self,
        parent: Option<TreeRowHandle>,
        position: i32,
        value: T,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        let mut state = self.inner.state.borrow_mut();
        let parent = match state.parent_slot(parent) {
            Ok(parent) if position >= -1 => parent,
            Ok(_) => {
                return Err(TreeInsertError {
                    error: TreeModelError::InvalidPosition,
                    value,
                });
            }
            Err(error) => return Err(TreeInsertError { error, value }),
        };
        let count = state.siblings(parent).len();
        let index = usize::try_from(position).map_or(count, |position| position.min(count));
        let node = Node {
            value: Rc::new(value),
            parent,
            sibling_index: index,
            children: Vec::new(),
        };
        let slot = match state.free.pop() {
            Some(slot) => {
                state.slots[slot].generation += 1;
                state.slots[slot].node = Some(node);
                slot
            }
            None => {
                state.slots.push(Slot {
                    generation: 1,
                    node: Some(node),
                });
                state.slots.len() - 1
            }
        };
        state.siblings_mut(parent).insert(index, slot);
        state.refresh_indices(parent);
        state.live += 1;
        state.revision += 1;
        let row = state.snapshot(slot);
        let toggled = if count == 0 {
            parent.map(|parent| state.snapshot(parent))
        } else {
            None
        };
        drop(state);
        let handle = row.handle;
        self.publish(TreeChangeKind::Inserted(row), toggled);
        Ok(handle)
    }

    pub fn append(
        &self,
        parent: Option<TreeRowHandle>,
        value: T,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        self.insert(parent, -1, value)
    }

    pub fn prepend(
        &self,
        parent: Option<TreeRowHandle>,
        value: T,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        self.insert(parent, 0, value)
    }

    fn insert_relative(
        &self,
        parent: Option<TreeRowHandle>,
        sibling: Option<TreeRowHandle>,
        value: T,
        before: bool,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        let position = self
            .inner
            .state
            .borrow()
            .relative_insert(parent, sibling, before);
        match position {
            Ok((parent, position)) => self.insert(parent, position, value),
            Err(error) => Err(TreeInsertError { error, value }),
        }
    }

    /// Insert before a sibling, inferring its parent if omitted. No sibling appends.
    /// A supplied parent must match the sibling's exact parent.
    pub fn insert_before(
        &self,
        parent: Option<TreeRowHandle>,
        sibling: Option<TreeRowHandle>,
        value: T,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        self.insert_relative(parent, sibling, value, true)
    }

    /// Insert after a sibling, inferring its parent if omitted. No sibling prepends.
    pub fn insert_after(
        &self,
        parent: Option<TreeRowHandle>,
        sibling: Option<TreeRowHandle>,
        value: T,
    ) -> Result<TreeRowHandle, TreeInsertError<T>> {
        self.insert_relative(parent, sibling, value, false)
    }

    /// Replace a row without calling caller Eq; rejections return the original T.
    /// The old value stays owned by the emitted change and drops outside borrows.
    pub fn set(&self, handle: TreeRowHandle, value: T) -> Result<(), TreeSetError<T>> {
        let mut state = self.inner.state.borrow_mut();
        let slot = match state.locate(handle) {
            Ok(slot) => slot,
            Err(error) => return Err(TreeSetError { error, value }),
        };
        let before = state.snapshot(slot);
        state.node_mut(slot).value = Rc::new(value);
        state.revision += 1;
        let after = state.snapshot(slot);
        drop(state);
        self.publish(TreeChangeKind::Updated { before, after }, None);
        Ok(())
    }

    /// Remove an entire subtree atomically, returning the next sibling as GTK's
    /// revalidated iterator does. Removed values survive all callbacks.
    pub fn remove(&self, handle: TreeRowHandle) -> Result<Option<TreeRowHandle>, TreeModelError> {
        let mut state = self.inner.state.borrow_mut();
        let root = state.locate(handle)?;
        let parent = state.node(root).parent;
        let index = state.index(root);
        let next_sibling = state
            .siblings(parent)
            .get(index + 1)
            .map(|slot| state.handle(*slot));
        let slots = state.subtree(root);
        let rows: Vec<_> = slots.iter().map(|slot| state.snapshot(*slot)).collect();
        state.siblings_mut(parent).remove(index);
        state.refresh_indices(parent);
        let mut removed = Vec::with_capacity(slots.len());
        for slot in slots {
            removed.push(state.slots[slot].node.take());
            state.free.push(slot);
        }
        state.live -= rows.len();
        state.revision += 1;
        let toggled = match parent {
            Some(parent) if state.siblings(Some(parent)).is_empty() => Some(state.snapshot(parent)),
            _ => None,
        };
        drop(state);
        self.publish(TreeChangeKind::Removed { rows, next_sibling }, toggled);
        drop(removed);
        Ok(next_sibling)
    }

    fn reorder_slots(
        &self,
        parent: Option<usize>,
        old_positions: &[usize],
    ) -> Result<(), TreeModelError> {
        let mut state = self.inner.state.borrow_mut();
        let old = state.siblings(parent);
        if old_positions.len() != old.len() {
            return Err(TreeModelError::InvalidPermutation);
        }
        let mut seen = vec![false; old.len()];
        for position in old_positions {
            match seen.get_mut(*position) {
                Some(seen) if !*seen => *seen = true,
                _ => return Err(TreeModelError::InvalidPermutation),
            }
        }
        if old_positions
            .iter()
            .enumerate()
            .all(|(index, old)| index == *old)
        {
            return Ok(());
        }
        let order: Vec<usize> = old_positions
            .iter()
            .map(|position| old[*position])
            .collect();
        let handles = order.iter().map(|slot| state.handle(*slot)).collect();
        let parent_handle = parent.map(|slot| state.handle(slot));
        *state.siblings_mut(parent) = order;
        state.refresh_indices(parent);
        state.revision += 1;
        drop(state);
        self.publish(
            TreeChangeKind::Reordered {
                parent: parent_handle,
                order: handles,
                old_positions: old_positions.to_vec(),
            },
            None,
        );
        Ok(())
    }

    /// Validate and apply a full sibling permutation. Identity permutations, including
    /// empty levels, are deduplicated rather than emitting GTK's redundant notification.
    pub fn reorder(
        &self,
        parent: Option<TreeRowHandle>,
        old_positions: &[usize],
    ) -> Result<(), TreeModelError> {
        let parent = self.inner.state.borrow().parent_slot(parent)?;
        self.reorder_slots(parent, old_positions)
    }

    /// Swap siblings and their subtrees. Cross-parent requests reject.
    pub fn swap(&self, first: TreeRowHandle, second: TreeRowHandle) -> Result<(), TreeModelError> {
        let (parent, positions) = {
            let state = self.inner.state.borrow();
            let first = state.locate(first)?;
            let second = state.locate(second)?;
            let parent = state.node(first).parent;
            if state.node(second).parent != parent {
                return Err(TreeModelError::NotSiblings);
            }
            let mut positions: Vec<usize> = (0..state.siblings(parent).len()).collect();
            positions.swap(state.index(first), state.index(second));
            (parent, positions)
        };
        self.reorder_slots(parent, &positions)
    }

    fn move_relative(
        &self,
        handle: TreeRowHandle,
        sibling: Option<TreeRowHandle>,
        before: bool,
    ) -> Result<(), TreeModelError> {
        let (parent, positions) = {
            let state = self.inner.state.borrow();
            let slot = state.locate(handle)?;
            let parent = state.node(slot).parent;
            let count = state.siblings(parent).len();
            let from = state.index(slot);
            let mut target = match sibling {
                Some(sibling) => {
                    let sibling = state.locate(sibling)?;
                    if state.node(sibling).parent != parent {
                        return Err(TreeModelError::NotSiblings);
                    }
                    if sibling == slot {
                        return Ok(());
                    }
                    state.index(sibling) + usize::from(!before)
                }
                None if before => count,
                None => 0,
            };
            if target > from {
                target -= 1;
            }
            let mut positions: Vec<usize> = (0..count).collect();
            let moved = positions.remove(from);
            positions.insert(target, moved);
            (parent, positions)
        };
        self.reorder_slots(parent, &positions)
    }

    /// Move a subtree before a sibling; None moves to the level's end.
    pub fn move_before(
        &self,
        handle: TreeRowHandle,
        sibling: Option<TreeRowHandle>,
    ) -> Result<(), TreeModelError> {
        self.move_relative(handle, sibling, true)
    }

    /// Move a subtree after a sibling; None moves to the level's start.
    pub fn move_after(
        &self,
        handle: TreeRowHandle,
        sibling: Option<TreeRowHandle>,
    ) -> Result<(), TreeModelError> {
        self.move_relative(handle, sibling, false)
    }

    pub fn connect_changed(&self, callback: impl Fn(&TreeChange<T>) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }
}
