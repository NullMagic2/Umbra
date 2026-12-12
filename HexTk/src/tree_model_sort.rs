//! Module: hex_toolkit::tree_model_sort
//! Purpose: Own a typed hierarchical sibling-sort proxy and immutable path mappings.
//! Created: 2026-10-06
//! Architecture: TreeModel owns values and permanent row generations; this proxy retains that
//! source, observes it weakly, publishes complete historical maps and translates child changes
//! into per-row signals for its lazily built levels. Comparators run outside borrows.
//! Provenance: GTK 3.24.52 gtktreemodelsort.c/.h, Jonathan Blandford/Red Hat and
//! GTK authors, LGPL-2.0-or-later; independently translated sibling sorting, child signal
//! handlers and child/proxy conversion semantics.

use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::tree_model::{
    TreeChange, TreeChangeKind, TreeLevelCache, TreeModel, TreeModelError, TreeRowHandle,
    TreeRowSignal, TreeRowSnapshot,
};
use crate::tree_path::{TreePath, TreePathError};
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::rc::{Rc, Weak};

/// Direction applied separately at every sibling level, never across parents.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TreeSortOrder {
    #[default]
    Ascending,
    Descending,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeSortSelection {
    Default,
    Explicit,
}

type Compare<T> = Rc<dyn Fn(&TreeRowSnapshot<T>, &TreeRowSnapshot<T>) -> Ordering>;

/// Comparators receive source rows, must be a strict weak ordering and may reenter toolkit
/// APIs. Changing source data during a refresh makes it fail; ties keep source order.
pub enum TreeSortPolicy<T> {
    SourceOrder(TreeSortOrder),
    Compared {
        order: TreeSortOrder,
        compare: Compare<T>,
    },
}

impl<T> Clone for TreeSortPolicy<T> {
    fn clone(&self) -> Self {
        match self {
            Self::SourceOrder(order) => Self::SourceOrder(*order),
            Self::Compared { order, compare } => Self::Compared {
                order: *order,
                compare: compare.clone(),
            },
        }
    }
}

impl<T> Default for TreeSortPolicy<T> {
    fn default() -> Self {
        Self::SourceOrder(TreeSortOrder::Ascending)
    }
}

impl<T> TreeSortPolicy<T> {
    pub fn compared(
        order: TreeSortOrder,
        compare: impl Fn(&TreeRowSnapshot<T>, &TreeRowSnapshot<T>) -> Ordering + 'static,
    ) -> Self {
        Self::Compared {
            order,
            compare: Rc::new(compare),
        }
    }

    pub fn order(&self) -> TreeSortOrder {
        match self {
            Self::SourceOrder(order) | Self::Compared { order, .. } => *order,
        }
    }

    fn with_order(&self, order: TreeSortOrder) -> Self {
        match self {
            Self::SourceOrder(_) => Self::SourceOrder(order),
            Self::Compared { compare, .. } => Self::Compared {
                order,
                compare: compare.clone(),
            },
        }
    }

    fn same_policy(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::SourceOrder(a), Self::SourceOrder(b)) => a == b,
            (
                Self::Compared {
                    order: a,
                    compare: left,
                },
                Self::Compared {
                    order: b,
                    compare: right,
                },
            ) => a == b && Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    fn sort(&self, rows: &mut [TreeRowSnapshot<T>]) {
        match self {
            Self::SourceOrder(TreeSortOrder::Ascending) => {}
            Self::SourceOrder(TreeSortOrder::Descending) => rows.reverse(),
            Self::Compared { order, compare } => rows.sort_by(|left, right| {
                let ordering = compare(left, right);
                if *order == TreeSortOrder::Descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            }),
        }
    }
}

/// Stable proxy identity wrapping its source generation. Sorting preserves it;
/// removal invalidates it permanently, and another proxy cannot consume it.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TreeSortRowHandle {
    owner: OwnerId,
    source: TreeRowHandle,
}

/// Row with both positional namespaces; later sorting, source edits and removal do not
/// rewrite retained rows.
pub struct TreeSortRowSnapshot<T> {
    pub handle: TreeSortRowHandle,
    pub path: Rc<TreePath>,
    pub source: TreeRowSnapshot<T>,
    pub parent: Option<TreeSortRowHandle>,
}

impl<T> Clone for TreeSortRowSnapshot<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            path: self.path.clone(),
            source: self.source.clone(),
            parent: self.parent,
        }
    }
}

/// Complete sorted image in proxy preorder, rebuilt on every source or policy change; the
/// proxy's level cache decides which of those changes are announced as row signals.
pub struct TreeSortSnapshot<T> {
    owner: OwnerId,
    source_revision: u64,
    rows: Vec<TreeSortRowSnapshot<T>>,
    indices: BTreeMap<TreeRowHandle, usize>,
    levels: BTreeMap<Option<TreeRowHandle>, Vec<TreeRowHandle>>,
}

impl<T> TreeSortSnapshot<T> {
    pub fn rows(&self) -> &[TreeSortRowSnapshot<T>] {
        &self.rows
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    fn index(&self, handle: TreeSortRowHandle) -> Result<usize, TreeSortError> {
        if handle.owner != self.owner {
            return Err(TreeSortError::ForeignHandle);
        }
        self.indices
            .get(&handle.source)
            .copied()
            .ok_or(TreeSortError::StaleHandle)
    }

    pub fn get(&self, handle: TreeSortRowHandle) -> Result<TreeSortRowSnapshot<T>, TreeSortError> {
        Ok(self.rows[self.index(handle)?].clone())
    }

    pub fn resolve_path(&self, path: &TreePath) -> Result<TreeSortRowHandle, TreeSortError> {
        let mut parent = None;
        for index in path.indices() {
            let level = self.levels.get(&parent).ok_or(TreeSortError::InvalidPath)?;
            let index = usize::try_from(*index).map_err(|_| TreeSortError::InvalidPath)?;
            parent = Some(*level.get(index).ok_or(TreeSortError::InvalidPath)?);
        }
        Ok(TreeSortRowHandle {
            owner: self.owner,
            source: parent.ok_or(TreeSortError::InvalidPath)?,
        })
    }

    /// Immediate children; None selects root siblings.
    pub fn children(
        &self,
        parent: Option<TreeSortRowHandle>,
    ) -> Result<Vec<TreeSortRowSnapshot<T>>, TreeSortError> {
        let source = parent
            .map(|handle| self.index(handle).map(|_| handle.source))
            .transpose()?;
        let handles = self.levels.get(&source).ok_or(TreeSortError::StaleHandle)?;
        Ok(handles
            .iter()
            .map(|handle| self.rows[self.indices[handle]].clone())
            .collect())
    }
}

/// A failed refresh preserves the last image; source-driven failures make live queries
/// fail until a successful refresh.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeSortError {
    ForeignHandle,
    /// Source generation is absent from the current image.
    StaleHandle,
    InvalidPath,
    /// A refresh is already running.
    Busy,
    /// The source changed while an image was produced.
    ObsoleteSnapshot,
    /// The installed image no longer matches the source.
    Dirty,
    /// unref_node without a matching ref_node.
    NotReferenced,
    Source(TreeModelError),
    Path(TreePathError),
    /// A write to a construct-only property ("model").
    ConstructOnly,
    UnknownProperty,
}

/// GtkTreeModelSort's one property, construct-only "model".
pub enum TreeSortPropertyValue<T> {
    Model(TreeModel<T>),
}

impl From<TreeModelError> for TreeSortError {
    fn from(error: TreeModelError) -> Self {
        Self::Source(error)
    }
}

impl From<TreePathError> for TreeSortError {
    fn from(error: TreePathError) -> Self {
        Self::Path(error)
    }
}

/// One complete committed replacement; recursive callbacks can already have installed a
/// newer image when delivery returns.
pub struct TreeSortChange<T> {
    /// Whether this commit installs a different comparator policy.
    pub policy_changed: bool,
    pub before: Rc<TreeSortSnapshot<T>>,
    pub after: Rc<TreeSortSnapshot<T>>,
}

struct State<T> {
    dirty: bool,
    busy: bool,
    policy: TreeSortPolicy<T>,
    default_policy: TreeSortPolicy<T>,
    selection: TreeSortSelection,
    image: Rc<TreeSortSnapshot<T>>,
}

struct Inner<T> {
    owner: OwnerId,
    source: TreeModel<T>,
    source_handler: Cell<Option<HandlerId>>,
    state: RefCell<State<T>>,
    levels: RefCell<TreeLevelCache>,
    changed: Signal<TreeSortChange<T>>,
    row_signals: Signal<TreeRowSignal<TreeSortRowHandle>>,
    notify: Signal<&'static str>,
}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        if let Some(handler) = self.source_handler.take() {
            self.source.disconnect_changed(handler);
        }
    }
}

/// Sorted hierarchy with GTK's lazily built levels; child signals become row signals for built
/// levels only. It retains the source strongly, its forwarding callback the proxy weakly.
pub struct TreeModelSort<T> {
    inner: Rc<Inner<T>>,
}

impl<T> Clone for TreeModelSort<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

pub struct WeakTreeModelSort<T> {
    inner: Weak<Inner<T>>,
}

impl<T> Clone for WeakTreeModelSort<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> WeakTreeModelSort<T> {
    pub fn upgrade(&self) -> Option<TreeModelSort<T>> {
        self.inner.upgrade().map(|inner| TreeModelSort { inner })
    }
}

// Built comparator levels start from their previous order with the moved row last, so equal
// rows keep their places and a changed or new row lands after its equals, as in GTK.
fn build<T>(
    inner: &Inner<T>,
    policy: &TreeSortPolicy<T>,
    previous: &TreeSortSnapshot<T>,
    moved: Option<TreeRowHandle>,
) -> Result<TreeSortSnapshot<T>, TreeSortError> {
    let source = &inner.source;
    let built = inner.levels.borrow().built();
    let source_revision = source.revision();
    let mut pending = vec![None];
    let mut nodes = BTreeMap::new();
    let mut levels = BTreeMap::new();
    while let Some(parent) = pending.pop() {
        let mut children = source.children(parent)?;
        for row in &children {
            pending.push(Some(row.handle));
            nodes.insert(row.handle, row.clone());
        }
        let ranked = matches!(policy, TreeSortPolicy::Compared { .. }) && built.contains(&parent);
        if let Some(old) = previous.levels.get(&parent).filter(|_| ranked) {
            let rank: BTreeMap<TreeRowHandle, usize> = old
                .iter()
                .enumerate()
                .map(|(index, row)| (*row, index))
                .collect();
            children.sort_by_key(|row| match rank.get(&row.handle) {
                Some(index) if Some(row.handle) != moved => *index,
                _ => usize::MAX,
            });
        }
        policy.sort(&mut children);
        if source.revision() != source_revision {
            return Err(TreeSortError::ObsoleteSnapshot);
        }
        levels.insert(
            parent,
            children.iter().map(|row| row.handle).collect::<Vec<_>>(),
        );
    }
    let proxy = |source| TreeSortRowHandle {
        owner: inner.owner,
        source,
    };
    let mut rows = Vec::with_capacity(nodes.len());
    let mut indices = BTreeMap::new();
    let mut traversal: Vec<(TreeRowHandle, Vec<i32>)> = Vec::new();
    for (index, handle) in levels[&None].iter().enumerate().rev() {
        traversal.push((*handle, vec![index as i32]));
    }
    while let Some((handle, path)) = traversal.pop() {
        let source_row = &nodes[&handle];
        for (index, child) in levels[&Some(handle)].iter().enumerate().rev() {
            let mut child_path = path.clone();
            child_path.push(index as i32);
            traversal.push((*child, child_path));
        }
        indices.insert(handle, rows.len());
        rows.push(TreeSortRowSnapshot {
            handle: proxy(handle),
            path: Rc::new(TreePath::from_indices(&path)?),
            source: source_row.clone(),
            parent: source_row.parent.map(proxy),
        });
    }
    Ok(TreeSortSnapshot {
        owner: inner.owner,
        source_revision,
        rows,
        indices,
        levels,
    })
}

// New-to-old positions of one level between two images; None when the level is absent.
fn level_order<T>(
    before: &TreeSortSnapshot<T>,
    after: &TreeSortSnapshot<T>,
    level: Option<TreeRowHandle>,
) -> Option<Vec<usize>> {
    let old = before.levels.get(&level)?;
    after
        .levels
        .get(&level)?
        .iter()
        .map(|row| old.iter().position(|known| known == row))
        .collect()
}

fn is_identity(order: &[usize]) -> bool {
    order.iter().enumerate().all(|(new, old)| new == *old)
}

impl<T: 'static> TreeModelSort<T> {
    /// gtk_tree_model_sort_new_with_model: GTK's unsorted state (default column, no default
    /// function, so source order), source observed weakly; no level is built before access.
    pub fn new(source: TreeModel<T>) -> Result<Self, TreeSortError> {
        let owner = OwnerId::new();
        let image = Rc::new(TreeSortSnapshot {
            owner,
            source_revision: source.revision(),
            rows: Vec::new(),
            indices: BTreeMap::new(),
            levels: BTreeMap::new(),
        });
        let model = Self {
            inner: Rc::new(Inner {
                owner,
                source,
                source_handler: Cell::new(None),
                state: RefCell::new(State {
                    dirty: true,
                    busy: false,
                    policy: TreeSortPolicy::default(),
                    default_policy: TreeSortPolicy::default(),
                    selection: TreeSortSelection::Default,
                    image,
                }),
                levels: RefCell::new(TreeLevelCache::default()),
                changed: Signal::new(),
                row_signals: Signal::new(),
                notify: Signal::new(),
            }),
        };
        let weak = model.downgrade();
        let handler = model.inner.source.connect_changed(move |change| {
            if let Some(model) = weak.upgrade() {
                model.source_changed(change);
            }
        });
        model.inner.source_handler.set(Some(handler));
        model.refresh()?;
        Ok(model)
    }

    pub fn new_with_model(source: TreeModel<T>) -> Result<Self, TreeSortError> {
        Self::new(source)
    }

    pub fn source(&self) -> TreeModel<T> {
        self.inner.source.clone()
    }

    pub fn property(&self, name: &str) -> Result<TreeSortPropertyValue<T>, TreeSortError> {
        match name {
            "model" => Ok(TreeSortPropertyValue::Model(self.inner.source.clone())),
            _ => Err(TreeSortError::UnknownProperty),
        }
    }

    /// g_object_set refuses the construct-only "model" after construction: the source stays
    /// and nothing is notified.
    pub fn set_property(
        &self,
        name: &str,
        _value: TreeSortPropertyValue<T>,
    ) -> Result<(), TreeSortError> {
        match name {
            "model" => Err(TreeSortError::ConstructOnly),
            _ => Err(TreeSortError::UnknownProperty),
        }
    }

    /// Property notifications by name; the only property is construct-only, so GTK emits none
    /// after construction.
    pub fn connect_notify(&self, callback: impl Fn(&&'static str) + 'static) -> HandlerId {
        self.inner.notify.connect(callback)
    }

    pub fn disconnect_notify(&self, handler: HandlerId) -> bool {
        self.inner.notify.disconnect(handler)
    }

    pub fn downgrade(&self) -> WeakTreeModelSort<T> {
        WeakTreeModelSort {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn same_proxy(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn policy(&self) -> TreeSortPolicy<T> {
        self.inner.state.borrow().policy.clone()
    }

    pub fn default_policy(&self) -> TreeSortPolicy<T> {
        self.inner.state.borrow().default_policy.clone()
    }

    pub fn selection(&self) -> TreeSortSelection {
        self.inner.state.borrow().selection
    }

    /// Last installed image, even when it no longer matches the source.
    pub fn historical_snapshot(&self) -> Rc<TreeSortSnapshot<T>> {
        self.inner.state.borrow().image.clone()
    }

    /// Current complete map; stale mappings fail rather than returning false paths.
    pub fn snapshot(&self) -> Result<Rc<TreeSortSnapshot<T>>, TreeSortError> {
        let state = self.inner.state.borrow();
        if state.dirty || state.image.source_revision != self.inner.source.revision() {
            return Err(TreeSortError::Dirty);
        }
        Ok(state.image.clone())
    }

    // Child signal handlers of gtk_tree_model_sort; a failed refresh leaves the proxy dirty
    // until the next successful one and emits nothing.
    fn source_changed(&self, change: &TreeChange<T>) {
        {
            let mut state = self.inner.state.borrow_mut();
            state.dirty = true;
            if state.busy {
                return;
            }
        }
        let moved = match &change.kind {
            TreeChangeKind::Updated { after, .. } => Some(after.handle),
            _ => None,
        };
        let Ok(Some(commit)) = self.rebuild(None, None, moved) else {
            return;
        };
        self.translate(change, &commit.before, &commit.after);
        self.inner.changed.emit(&commit);
    }

    // Row signals for one child change, using old paths for removed rows and new paths else.
    fn translate(
        &self,
        change: &TreeChange<T>,
        before: &TreeSortSnapshot<T>,
        after: &TreeSortSnapshot<T>,
    ) {
        match &change.kind {
            TreeChangeKind::Inserted(row) => self.row_inserted(row, after),
            TreeChangeKind::Removed { rows, .. } => self.row_deleted(rows, before),
            TreeChangeKind::Updated { after: row, .. } => {
                if !self.is_built(row.parent) {
                    return;
                }
                if let Some(order) = level_order(before, after, row.parent) {
                    if !is_identity(&order) {
                        self.emit_reordered(after, row.parent, order);
                    }
                }
                self.emit_row(after, row.handle, |path, row| TreeRowSignal::RowChanged {
                    path,
                    row,
                });
            }
            TreeChangeKind::Reordered { parent, .. } => {
                let unsorted = matches!(self.policy(), TreeSortPolicy::SourceOrder(_));
                if !self.is_built(*parent) {
                    return;
                }
                if let Some(order) = level_order(before, after, *parent) {
                    if !order.is_empty() && (unsorted || !is_identity(&order)) {
                        self.emit_reordered(after, *parent, order);
                    }
                }
            }
        }
        if let Some(parent) = &change.parent_child_toggled {
            if self.is_built(parent.parent) {
                self.emit_row(after, parent.handle, |path, row| {
                    TreeRowSignal::RowHasChildToggled { path, row }
                });
            }
        }
    }

    // gtk_tree_model_sort_row_inserted: an unbuilt top level is built with the new row in it;
    // an unreferenced child level is freed instead of updated.
    fn row_inserted(&self, row: &TreeRowSnapshot<T>, after: &TreeSortSnapshot<T>) {
        if !self.is_built(None) {
            self.inner.levels.borrow_mut().build(None);
        } else if row.parent.is_some()
            && self.is_built(row.parent)
            && self.inner.levels.borrow().level_refs(row.parent) == 0
        {
            self.free_level(row.parent);
            return;
        }
        if self.is_built(row.parent) {
            self.emit_row(after, row.handle, |path, row| TreeRowSignal::RowInserted {
                path,
                row,
            });
        }
    }

    // gtk_tree_model_sort_row_deleted at the removed row's old proxy path.
    fn row_deleted(&self, rows: &[TreeRowSnapshot<T>], before: &TreeSortSnapshot<T>) {
        let Some(removed) = rows.first() else {
            return;
        };
        let built = self.is_built(removed.parent);
        {
            let mut levels = self.inner.levels.borrow_mut();
            for row in rows {
                levels.forget(row.parent, row.handle);
            }
        }
        let path = before
            .indices
            .get(&removed.handle)
            .map(|index| before.rows[*index].path.as_ref().clone());
        if let Some(path) = path.filter(|_| built) {
            self.inner
                .row_signals
                .emit(&TreeRowSignal::RowDeleted { path });
        }
    }

    fn free_level(&self, level: Option<TreeRowHandle>) {
        let Some(parent) = level else {
            return;
        };
        let subtree = self.inner.source.subtree(parent).unwrap_or_default();
        let mut levels = self.inner.levels.borrow_mut();
        for row in subtree.iter().skip(1) {
            levels.forget(row.parent, row.handle);
        }
        levels.free(level);
    }

    fn is_built(&self, level: Option<TreeRowHandle>) -> bool {
        self.inner.levels.borrow().is_built(level)
    }

    // A child level is built together with every level above it.
    fn build_level(&self, level: Option<TreeRowHandle>) -> Result<(), TreeSortError> {
        if self.is_built(level) {
            return Ok(());
        }
        if let Some(row) = level {
            self.build_level(self.inner.source.parent(row)?)?;
        }
        self.inner.levels.borrow_mut().build(level);
        Ok(())
    }

    fn emit_row(
        &self,
        image: &TreeSortSnapshot<T>,
        source: TreeRowHandle,
        signal: impl Fn(TreePath, TreeSortRowHandle) -> TreeRowSignal<TreeSortRowHandle>,
    ) {
        if let Some(index) = image.indices.get(&source) {
            let row = &image.rows[*index];
            let signal = signal(row.path.as_ref().clone(), row.handle);
            self.inner.row_signals.emit(&signal);
        }
    }

    fn emit_reordered(
        &self,
        image: &TreeSortSnapshot<T>,
        level: Option<TreeRowHandle>,
        old_positions: Vec<usize>,
    ) {
        let (path, parent) = match level.and_then(|row| image.indices.get(&row)) {
            Some(index) => (
                image.rows[*index].path.as_ref().clone(),
                Some(image.rows[*index].handle),
            ),
            None if level.is_none() => (TreePath::new(), None),
            None => return,
        };
        self.inner.row_signals.emit(&TreeRowSignal::RowsReordered {
            path,
            parent,
            old_positions,
        });
    }

    // gtk_tree_model_sort_sort_level over every built level, parents first; with all set even
    // unchanged levels announce rows-reordered, as a sort column change does in GTK.
    fn emit_level_reorders(&self, change: &TreeSortChange<T>, all: bool) {
        let after = &change.after;
        let levels =
            std::iter::once(None).chain(after.rows.iter().map(|row| Some(row.source.handle)));
        for level in levels {
            if !self.is_built(level) {
                continue;
            }
            let Some(order) = level_order(&change.before, after, level) else {
                continue;
            };
            if !order.is_empty() && (all || !is_identity(&order)) {
                self.emit_reordered(after, level, order);
            }
        }
    }

    // Rebuild without a policy change; changed built levels announce their new order.
    pub fn refresh(&self) -> Result<(), TreeSortError> {
        if let Some(change) = self.rebuild(None, None, None)? {
            self.emit_level_reorders(&change, false);
            self.inner.changed.emit(&change);
        }
        Ok(())
    }

    fn resort(
        &self,
        candidate: Option<TreeSortPolicy<T>>,
        selection: Option<TreeSortSelection>,
    ) -> Result<(), TreeSortError> {
        if let Some(change) = self.rebuild(candidate, selection, None)? {
            self.emit_level_reorders(&change, true);
            self.inner.changed.emit(&change);
        }
        Ok(())
    }

    /// Install a policy only after its complete image is produced; the same policy is a no-op
    /// and a failed candidate never replaces the previous comparator.
    pub fn set_policy(&self, policy: TreeSortPolicy<T>) -> Result<(), TreeSortError> {
        self.resort(Some(policy), Some(TreeSortSelection::Explicit))
    }

    /// Restore ascending source sibling order. This intentionally differs from
    /// GTK's separate default-column and frozen unsorted-column state machine.
    pub fn reset(&self) -> Result<(), TreeSortError> {
        self.set_policy(TreeSortPolicy::default())
    }

    /// Default comparison is separate from the explicit active policy. Replacing
    /// it only rebuilds the image when the default selection is active.
    pub fn set_default_policy(&self, policy: TreeSortPolicy<T>) -> Result<(), TreeSortError> {
        self.replace_default(policy, false)
    }

    pub fn use_default_policy(&self, order: TreeSortOrder) -> Result<(), TreeSortError> {
        let policy = self.inner.state.borrow().default_policy.with_order(order);
        self.resort(Some(policy), Some(TreeSortSelection::Default))
    }

    /// Preserves the pinned source's asymmetry: an already-default selection reorders now, an
    /// explicit one keeps its image and compares by source order on the next refresh or change.
    pub fn reset_default_sort_func(&self) -> Result<(), TreeSortError> {
        let order = self.inner.state.borrow().policy.order();
        self.replace_default(TreeSortPolicy::SourceOrder(order), true)
    }

    fn replace_default(
        &self,
        policy: TreeSortPolicy<T>,
        select_default: bool,
    ) -> Result<(), TreeSortError> {
        let (active, retired) = {
            let mut state = self.inner.state.borrow_mut();
            if state.busy {
                return Err(TreeSortError::Busy);
            }
            let active = state.selection == TreeSortSelection::Default;
            let order = state.policy.order();
            let retired_default = std::mem::replace(&mut state.default_policy, policy.clone());
            let retired_active = (active || select_default)
                .then(|| std::mem::replace(&mut state.policy, policy.with_order(order)));
            if select_default {
                state.selection = TreeSortSelection::Default;
            }
            state.dirty |= active;
            (active, (retired_default, retired_active))
        };
        drop(retired);
        if active {
            self.resort(None, None)
        } else {
            Ok(())
        }
    }

    // Returns the committed replacement, or None when the same policy needs no new image.
    fn rebuild(
        &self,
        candidate: Option<TreeSortPolicy<T>>,
        selection: Option<TreeSortSelection>,
        moved: Option<TreeRowHandle>,
    ) -> Result<Option<TreeSortChange<T>>, TreeSortError> {
        let (policy, policy_changed, previous) = {
            let mut state = self.inner.state.borrow_mut();
            if state.busy {
                return Err(TreeSortError::Busy);
            }
            let policy_changed = candidate
                .as_ref()
                .is_some_and(|policy| !state.policy.same_policy(policy))
                || selection.is_some_and(|selection| selection != state.selection);
            if candidate.is_some()
                && !policy_changed
                && !state.dirty
                && state.image.source_revision == self.inner.source.revision()
            {
                return Ok(None);
            }
            state.busy = true;
            let policy = candidate.clone().unwrap_or_else(|| state.policy.clone());
            (policy, policy_changed, state.image.clone())
        };
        let built = build(&self.inner, &policy, &previous, moved);
        let mut state = self.inner.state.borrow_mut();
        state.busy = false;
        let image = Rc::new(built?);
        let before = std::mem::replace(&mut state.image, image.clone());
        let old_policy = candidate.map(|policy| std::mem::replace(&mut state.policy, policy));
        if let Some(selection) = selection {
            state.selection = selection;
        }
        state.dirty = false;
        drop(state);
        drop(old_policy);
        Ok(Some(TreeSortChange {
            policy_changed,
            before,
            after: image,
        }))
    }

    /// Current row; like any GTK iterator it builds the levels above it.
    pub fn get(&self, handle: TreeSortRowHandle) -> Result<TreeSortRowSnapshot<T>, TreeSortError> {
        let row = self.snapshot()?.get(handle)?;
        self.build_level(row.source.parent)?;
        Ok(row)
    }

    /// Validity check that builds nothing, as gtk_tree_model_sort_iter_is_valid.
    pub fn iter_is_valid(&self, handle: TreeSortRowHandle) -> bool {
        self.snapshot()
            .is_ok_and(|snapshot| snapshot.get(handle).is_ok())
    }

    /// Current immediate siblings in proxy order; the queried level is built.
    pub fn children(
        &self,
        parent: Option<TreeSortRowHandle>,
    ) -> Result<Vec<TreeSortRowSnapshot<T>>, TreeSortError> {
        let snapshot = self.snapshot()?;
        if let Some(parent) = parent {
            self.get(parent)?;
        }
        self.build_level(parent.map(|parent| parent.source))?;
        snapshot.children(parent)
    }

    pub fn resolve_path(&self, path: &TreePath) -> Result<TreeSortRowHandle, TreeSortError> {
        let handle = self.snapshot()?.resolve_path(path)?;
        self.get(handle)?;
        Ok(handle)
    }

    /// Current proxy path for one stable row generation.
    pub fn path(&self, handle: TreeSortRowHandle) -> Result<TreePath, TreeSortError> {
        Ok(self.get(handle)?.path.as_ref().clone())
    }

    /// Convert a live source handle, rejecting foreign or permanently removed rows.
    pub fn from_source_handle(
        &self,
        source: TreeRowHandle,
    ) -> Result<TreeSortRowHandle, TreeSortError> {
        self.inner.source.validate(source)?;
        let handle = TreeSortRowHandle {
            owner: self.inner.owner,
            source,
        };
        self.get(handle)?;
        Ok(handle)
    }

    /// Convert a live proxy handle back to the identical source generation.
    pub fn to_source_handle(
        &self,
        handle: TreeSortRowHandle,
    ) -> Result<TreeRowHandle, TreeSortError> {
        self.get(handle)?;
        Ok(handle.source)
    }

    pub fn convert_child_path_to_path(&self, path: &TreePath) -> Result<TreePath, TreeSortError> {
        self.path(self.from_source_handle(self.inner.source.resolve_path(path)?)?)
    }

    pub fn convert_path_to_child_path(&self, path: &TreePath) -> Result<TreePath, TreeSortError> {
        Ok(self
            .get(self.resolve_path(path)?)?
            .source
            .path
            .as_ref()
            .clone())
    }

    /// External reference, as a view takes on every row it shows; referenced levels survive
    /// clear_cache and receive inserted rows.
    pub fn ref_node(&self, handle: TreeSortRowHandle) -> Result<(), TreeSortError> {
        let row = self.get(handle)?;
        self.inner
            .levels
            .borrow_mut()
            .reference(row.source.parent, handle.source);
        Ok(())
    }

    pub fn unref_node(&self, handle: TreeSortRowHandle) -> Result<(), TreeSortError> {
        let row = self.get(handle)?;
        if self
            .inner
            .levels
            .borrow_mut()
            .unreference(row.source.parent, handle.source)
        {
            Ok(())
        } else {
            Err(TreeSortError::NotReferenced)
        }
    }

    /// gtk_tree_model_sort_clear_cache: frees every unreferenced child level; no signals.
    /// Handles stay valid and later lookups rebuild the levels they need.
    pub fn clear_cache(&self) {
        self.inner
            .levels
            .borrow_mut()
            .release(&self.inner.source, |_, _| false);
    }

    /// Observe committed images. Weak captures avoid ownership cycles.
    pub fn connect_changed(&self, callback: impl Fn(&TreeSortChange<T>) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// GtkTreeModel row signals translated from the child model and from re-sorting.
    pub fn connect_row_signal(
        &self,
        callback: impl Fn(&TreeRowSignal<TreeSortRowHandle>) + 'static,
    ) -> HandlerId {
        self.inner.row_signals.connect(callback)
    }

    pub fn disconnect_row_signal(&self, handler: HandlerId) -> bool {
        self.inner.row_signals.disconnect(handler)
    }
}
