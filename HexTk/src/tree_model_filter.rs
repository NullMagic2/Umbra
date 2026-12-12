//! Module: hex_toolkit::tree_model_filter
//! Purpose: Project typed source trees through explicit visibility and virtual roots.
//! Created: 2026-10-06
//! Architecture: TreeModel owns stable source rows; this proxy records each row's visibility,
//! builds GTK levels lazily with external reference counts and emits GtkTreeModel row signals
//! per row outside borrows. Column services and class dispatch read the same source.
//! Provenance: GTK 3.24.52 gtktreemodelfilter.c/.h, GTK Team, Jonathan Blandford/Red Hat and
//! Kristian Rietveld, LGPL-2.0-or-later; visible sibling paths, hidden-ancestor exclusion,
//! virtual-root child exposure, refilter and child-signal handlers.

use crate::column_store::{ColumnType, ColumnValue};
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::tree_model::{
    TreeChange, TreeChangeKind, TreeLevelCache, TreeModel, TreeModelError, TreeRowHandle,
    TreeRowSignal, TreeRowSnapshot,
};
use crate::tree_path::{TreePath, TreePathError};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::{Rc, Weak};

/// Stable source identity scoped to one filter. Hiding and showing a surviving row
/// retains this identity; removal permanently invalidates its source generation.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct TreeFilterRowHandle {
    owner: OwnerId,
    source: TreeRowHandle,
}

impl TreeFilterRowHandle {
    pub fn source_handle(self) -> TreeRowHandle {
        self.source
    }
}

/// Source row and its filtered position; source keeps the original path, parent, count
/// and value. Interior mutability inside T requires explicit refiltering.
#[derive(Debug)]
pub struct TreeFilterRowSnapshot<T> {
    pub handle: TreeFilterRowHandle,
    pub path: Rc<TreePath>,
    pub parent: Option<TreeFilterRowHandle>,
    pub child_count: usize,
    pub source: TreeRowSnapshot<T>,
}

impl<T> Clone for TreeFilterRowSnapshot<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            path: self.path.clone(),
            parent: self.parent,
            child_count: self.child_count,
            source: self.source.clone(),
        }
    }
}

/// Returned errors never install a partial projection; the last one stays historical.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeFilterError {
    Source(TreeModelError),
    Path(TreePathError),
    ForeignHandle,
    /// The row is absent from this projection, hidden or outside its virtual root.
    NotVisible,
    /// unref_node without a matching ref_node.
    NotReferenced,
    AlreadyConfigured,
    MissingColumns,
    InvalidColumn,
    WrongColumnType,
    ConstructOnly,
    UnknownProperty,
    /// A refilter or projection read from inside a visibility predicate.
    Reentrant,
    /// A predicate changed or removed the row it evaluated, or unwound; its work was rejected
    /// and only a complete refilter publishes live mappings again.
    Interrupted,
}

impl From<TreeModelError> for TreeFilterError {
    fn from(error: TreeModelError) -> Self {
        Self::Source(error)
    }
}

impl From<TreePathError> for TreeFilterError {
    fn from(error: TreePathError) -> Self {
        Self::Path(error)
    }
}

struct Projection<T> {
    owner: OwnerId,
    source_revision: u64,
    virtual_root: Option<TreeRowHandle>,
    root_missing: bool,
    rows: Vec<TreeFilterRowSnapshot<T>>,
    children: Vec<Vec<usize>>,
    roots: Vec<usize>,
    source_index: BTreeMap<TreeRowHandle, usize>,
}

/// Immutable projection, independent of later source/filter changes; copies share Rc
/// values. Mappings describe the captured state, not current existence.
pub struct TreeFilterSnapshot<T> {
    projection: Rc<Projection<T>>,
}

impl<T> Clone for TreeFilterSnapshot<T> {
    fn clone(&self) -> Self {
        Self {
            projection: self.projection.clone(),
        }
    }
}

impl<T> TreeFilterSnapshot<T> {
    pub fn virtual_root(&self) -> Option<TreeRowHandle> {
        self.projection.virtual_root
    }

    pub fn root_missing(&self) -> bool {
        self.projection.root_missing
    }

    pub fn rows(&self) -> &[TreeFilterRowSnapshot<T>] {
        &self.projection.rows
    }

    pub fn len(&self) -> usize {
        self.projection.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.projection.rows.is_empty()
    }

    fn index(&self, handle: TreeFilterRowHandle) -> Result<usize, TreeFilterError> {
        if handle.owner != self.projection.owner {
            return Err(TreeFilterError::ForeignHandle);
        }
        self.projection
            .source_index
            .get(&handle.source)
            .copied()
            .ok_or(TreeFilterError::NotVisible)
    }

    fn siblings(&self, parent: Option<TreeFilterRowHandle>) -> Result<&[usize], TreeFilterError> {
        match parent {
            Some(parent) => Ok(&self.projection.children[self.index(parent)?]),
            None => Ok(&self.projection.roots),
        }
    }

    pub fn get(
        &self,
        handle: TreeFilterRowHandle,
    ) -> Result<TreeFilterRowSnapshot<T>, TreeFilterError> {
        Ok(self.projection.rows[self.index(handle)?].clone())
    }

    pub fn path(&self, handle: TreeFilterRowHandle) -> Result<Rc<TreePath>, TreeFilterError> {
        Ok(self.projection.rows[self.index(handle)?].path.clone())
    }

    pub fn parent(
        &self,
        handle: TreeFilterRowHandle,
    ) -> Result<Option<TreeFilterRowHandle>, TreeFilterError> {
        Ok(self.projection.rows[self.index(handle)?].parent)
    }

    /// Immediate visible children, or top-level proxy rows when parent is absent.
    pub fn children(
        &self,
        parent: Option<TreeFilterRowHandle>,
    ) -> Result<Vec<TreeFilterRowSnapshot<T>>, TreeFilterError> {
        Ok(self
            .siblings(parent)?
            .iter()
            .map(|index| self.projection.rows[*index].clone())
            .collect())
    }

    pub fn child_count(
        &self,
        parent: Option<TreeFilterRowHandle>,
    ) -> Result<usize, TreeFilterError> {
        Ok(self.siblings(parent)?.len())
    }

    /// Indexed visible child, absent outside the selected level.
    pub fn nth_child(
        &self,
        parent: Option<TreeFilterRowHandle>,
        index: usize,
    ) -> Result<Option<TreeFilterRowHandle>, TreeFilterError> {
        Ok(self
            .siblings(parent)?
            .get(index)
            .map(|index| self.projection.rows[*index].handle))
    }

    /// Resolve a nonempty proxy path, returning None for an absent row.
    pub fn handle_at_path(&self, path: &TreePath) -> Option<TreeFilterRowHandle> {
        let mut level = self.projection.roots.as_slice();
        let mut last = None;
        for index in path.indices() {
            let index = *level.get(usize::try_from(*index).ok()?)?;
            last = Some(self.projection.rows[index].handle);
            level = &self.projection.children[index];
        }
        last
    }

    /// Map a captured source generation; None includes hidden, outside-root and
    /// foreign source handles. Current source validation belongs to TreeModelFilter.
    pub fn source_to_handle(&self, handle: TreeRowHandle) -> Option<TreeFilterRowHandle> {
        let index = *self.projection.source_index.get(&handle)?;
        Some(self.projection.rows[index].handle)
    }

    pub fn path_to_source_path(&self, path: &TreePath) -> Option<Rc<TreePath>> {
        let index = self.index(self.handle_at_path(path)?).ok()?;
        Some(self.projection.rows[index].source.path.clone())
    }

    /// Convert a captured source path to a proxy path without consulting the live source.
    pub fn source_path_to_path(&self, path: &TreePath) -> Option<Rc<TreePath>> {
        self.projection
            .rows
            .iter()
            .find(|row| row.source.path.as_ref() == path)
            .map(|row| row.path.clone())
    }
}

/// Before/after projection event; reentrant observers may already have superseded after.
pub struct TreeFilterChange<T> {
    pub before: TreeFilterSnapshot<T>,
    pub after: TreeFilterSnapshot<T>,
}

impl<T> Clone for TreeFilterChange<T> {
    fn clone(&self) -> Self {
        Self {
            before: self.before.clone(),
            after: self.after.clone(),
        }
    }
}

type Visible<T> = Rc<dyn Fn(&TreeRowSnapshot<T>) -> bool>;
type ColumnRead<T> = Rc<dyn Fn(&TreeRowSnapshot<T>, usize) -> Result<ColumnValue, TreeFilterError>>;
type ColumnModify<T> = Rc<
    dyn Fn(&TreeModelFilter<T>, TreeFilterRowHandle, usize) -> Result<ColumnValue, TreeFilterError>,
>;

struct ColumnSource<T> {
    types: Vec<ColumnType>,
    read: ColumnRead<T>,
}

struct ModifySource<T> {
    types: Vec<ColumnType>,
    modify: ColumnModify<T>,
}

/// GTK class overrides for the visible and modify virtual functions.
pub trait TreeModelFilterClass<T> {
    fn visible(&self, filter: &TreeModelFilter<T>, child: &TreeRowSnapshot<T>) -> bool
    where
        T: 'static,
    {
        filter.visible_default(child)
    }

    fn modify(
        &self,
        filter: &TreeModelFilter<T>,
        row: TreeFilterRowHandle,
        column: usize,
    ) -> Result<ColumnValue, TreeFilterError>
    where
        T: 'static,
    {
        filter.modify_default(row, column)
    }
}

pub enum TreeFilterPropertyValue<T> {
    ChildModel(TreeModel<T>),
    VirtualRoot(Option<Rc<TreePath>>),
}

/// Child model signal as the filter handles it; Deleted owns the removed subtree in preorder
/// with its old paths, and ChildToggled is the child row-has-child-toggled signal.
enum TreeFilterSourceEvent<T> {
    Changed(TreeRowHandle),
    Inserted(TreeRowHandle),
    ChildToggled(TreeRowHandle),
    Deleted(Vec<TreeRowSnapshot<T>>),
    Reordered {
        parent: Option<TreeRowHandle>,
        old_positions: Vec<usize>,
    },
}

// Field order is drop order: the projection and child model are released before the
// modify/visibility captures, as in the source finalizer.
struct Inner<T> {
    projection: RefCell<Rc<Projection<T>>>,
    source: TreeModel<T>,
    columns: RefCell<Option<ColumnSource<T>>>,
    modify: RefCell<Option<ModifySource<T>>>,
    visible: RefCell<Option<Visible<T>>>,
    class: RefCell<Option<Rc<dyn TreeModelFilterClass<T>>>>,
    owner: OwnerId,
    virtual_root: Option<TreeRowHandle>,
    virtual_path: RefCell<Option<Rc<TreePath>>>,
    root_missing: Cell<bool>,
    visible_column: Cell<Option<usize>>,
    visible_configured: Cell<bool>,
    modify_locked: Cell<bool>,
    evaluated: Cell<bool>,
    stale: Cell<bool>,
    visible_rows: RefCell<BTreeSet<TreeRowHandle>>,
    levels: RefCell<TreeLevelCache>,
    source_handler: Cell<Option<HandlerId>>,
    source_error: Cell<Option<TreeFilterError>>,
    predicate_depth: Cell<usize>,
    interrupted: Cell<bool>,
    changed: Signal<TreeFilterChange<T>>,
    row_signals: Signal<TreeRowSignal<TreeFilterRowHandle>>,
}

// Marks a running visibility predicate; unwinding through it interrupts the projection.
struct PredicateGuard<'a> {
    depth: &'a Cell<usize>,
    interrupted: &'a Cell<bool>,
    stale: &'a Cell<bool>,
}

impl Drop for PredicateGuard<'_> {
    fn drop(&mut self) {
        self.depth.set(self.depth.get().saturating_sub(1));
        if std::thread::panicking() {
            self.interrupted.set(true);
            self.stale.set(true);
        }
    }
}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        if let Some(handler) = self.source_handler.take() {
            self.source.disconnect_changed(handler);
        }
    }
}

/// Filtered tree with GTK's lazily built levels: each source row keeps its last evaluated
/// visibility and row signals follow GTK's built-level and reference rules.
pub struct TreeModelFilter<T> {
    inner: Rc<Inner<T>>,
}

impl<T> Clone for TreeModelFilter<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

pub struct WeakTreeModelFilter<T> {
    inner: Weak<Inner<T>>,
}

impl<T> Clone for WeakTreeModelFilter<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> WeakTreeModelFilter<T> {
    pub fn upgrade(&self) -> Option<TreeModelFilter<T>> {
        self.inner.upgrade().map(|inner| TreeModelFilter { inner })
    }
}

impl<T: 'static> TreeModelFilter<T> {
    /// Evaluate every row silently and observe later source commits; an optional virtual root
    /// must be live in this exact source. Predicates needing this filter must capture it weakly.
    pub fn new(
        source: &TreeModel<T>,
        virtual_root: Option<TreeRowHandle>,
        visible: impl Fn(&TreeRowSnapshot<T>) -> bool + 'static,
    ) -> Result<Self, TreeFilterError> {
        Self::construct(source, virtual_root, Some(Rc::new(visible)))
    }

    /// Without a predicate the first evaluation is deferred to the first query, so a
    /// visible function or column can still be installed.
    pub fn new_all(
        source: &TreeModel<T>,
        virtual_root: Option<TreeRowHandle>,
    ) -> Result<Self, TreeFilterError> {
        Self::construct(source, virtual_root, None)
    }

    fn construct(
        source: &TreeModel<T>,
        virtual_root: Option<TreeRowHandle>,
        visible: Option<Visible<T>>,
    ) -> Result<Self, TreeFilterError> {
        let virtual_path = virtual_root
            .map(|root| source.path(root).map(Rc::new))
            .transpose()?;
        let owner = OwnerId::new();
        let lazy = visible.is_none();
        let filter = Self {
            inner: Rc::new(Inner {
                projection: RefCell::new(Rc::new(Projection {
                    owner,
                    source_revision: source.revision(),
                    virtual_root,
                    root_missing: false,
                    rows: Vec::new(),
                    children: Vec::new(),
                    roots: Vec::new(),
                    source_index: BTreeMap::new(),
                })),
                source: source.clone(),
                columns: RefCell::new(None),
                modify: RefCell::new(None),
                visible: RefCell::new(visible),
                class: RefCell::new(None),
                owner,
                virtual_root,
                virtual_path: RefCell::new(virtual_path),
                root_missing: Cell::new(false),
                visible_column: Cell::new(None),
                visible_configured: Cell::new(!lazy),
                modify_locked: Cell::new(false),
                evaluated: Cell::new(false),
                stale: Cell::new(true),
                visible_rows: RefCell::new(BTreeSet::new()),
                levels: RefCell::new(TreeLevelCache::default()),
                source_handler: Cell::new(None),
                source_error: Cell::new(None),
                predicate_depth: Cell::new(0),
                interrupted: Cell::new(false),
                changed: Signal::new(),
                row_signals: Signal::new(),
            }),
        };
        let weak = filter.downgrade();
        let handler = source.connect_changed(move |change| {
            if let Some(filter) = weak.upgrade() {
                filter.observe_tree_change(change);
            }
        });
        filter.inner.source_handler.set(Some(handler));
        if !lazy {
            filter.evaluate()?;
        }
        Ok(filter)
    }

    fn observe_tree_change(&self, change: &TreeChange<T>) {
        let toggled = change.parent_child_toggled.as_ref().map(|row| row.handle);
        let event = match &change.kind {
            TreeChangeKind::Inserted(row) => TreeFilterSourceEvent::Inserted(row.handle),
            TreeChangeKind::Updated { after, .. } => TreeFilterSourceEvent::Changed(after.handle),
            TreeChangeKind::Removed { rows, .. } => TreeFilterSourceEvent::Deleted(rows.clone()),
            TreeChangeKind::Reordered {
                parent,
                old_positions,
                ..
            } => TreeFilterSourceEvent::Reordered {
                parent: *parent,
                old_positions: old_positions.clone(),
            },
        };
        self.observe_source(event);
        if let Some(parent) = toggled {
            self.observe_source(TreeFilterSourceEvent::ChildToggled(parent));
        }
    }

    /// Handle one child model signal as the GTK filter handlers do. Before the first
    /// evaluation nothing is cached, so the event is only recorded by that evaluation.
    fn observe_source(&self, event: TreeFilterSourceEvent<T>) {
        if let Some(root) = self.inner.virtual_root {
            if let Ok(path) = self.inner.source.path(root) {
                *self.inner.virtual_path.borrow_mut() = Some(Rc::new(path));
            }
        }
        if !self.inner.evaluated.get() {
            return;
        }
        let before = self.inner.projection.borrow().clone();
        let result = match event {
            TreeFilterSourceEvent::Changed(row) => self.row_changed(row),
            TreeFilterSourceEvent::Inserted(row) => self.row_inserted(row),
            TreeFilterSourceEvent::ChildToggled(row) => self.row_has_child_toggled(row),
            TreeFilterSourceEvent::Deleted(rows) => self.row_deleted(&rows),
            TreeFilterSourceEvent::Reordered {
                parent,
                old_positions,
            } => self.rows_reordered(parent, &old_positions),
        };
        if self.commit(before, result).is_err() {
            self.inner.stale.set(true);
        }
    }

    pub fn set_class(&self, class: Option<Rc<dyn TreeModelFilterClass<T>>>) {
        let retired = self.inner.class.replace(class);
        drop(retired);
    }

    /// Installation is one-shot and does not re-evaluate rows or invoke the callback; the
    /// first ordinary query or refilter consumes the policy.
    pub fn set_visible_func(
        &self,
        visible: impl Fn(&TreeRowSnapshot<T>) -> bool + 'static,
    ) -> Result<(), TreeFilterError> {
        if self.inner.visible_configured.replace(true) {
            return Err(TreeFilterError::AlreadyConfigured);
        }
        let retired = self.inner.visible.replace(Some(Rc::new(visible)));
        drop(retired);
        Ok(())
    }

    pub fn set_visible_column(&self, column: usize) -> Result<(), TreeFilterError> {
        if self.inner.visible_configured.get() {
            return Err(TreeFilterError::AlreadyConfigured);
        }
        if column > i32::MAX as usize {
            return Err(TreeFilterError::InvalidColumn);
        }
        self.inner.visible_column.set(Some(column));
        self.inner.visible_configured.set(true);
        Ok(())
    }

    pub fn bind_columns(
        &self,
        types: &[ColumnType],
        read: impl Fn(&TreeRowSnapshot<T>, usize) -> Result<ColumnValue, TreeFilterError> + 'static,
    ) -> Result<(), TreeFilterError> {
        if self.inner.columns.borrow().is_some() {
            return Err(TreeFilterError::AlreadyConfigured);
        }
        *self.inner.columns.borrow_mut() = Some(ColumnSource {
            types: types.to_vec(),
            read: Rc::new(read),
        });
        Ok(())
    }

    /// Default visibility reads the current source row: the visible function, else the
    /// boolean visible column, else true. Removed rows are hidden.
    pub fn visible_default(&self, row: &TreeRowSnapshot<T>) -> bool {
        let Ok(row) = self.inner.source.get(row.handle) else {
            return false;
        };
        let visible = self.inner.visible.borrow().clone();
        if let Some(visible) = visible {
            return visible(&row);
        }
        let Some(column) = self.inner.visible_column.get() else {
            return true;
        };
        let read = self
            .inner
            .columns
            .borrow()
            .as_ref()
            .map(|source| source.read.clone());
        read.is_some_and(|read| matches!(read(&row, column), Ok(ColumnValue::Bool(true))))
    }

    pub fn visible(&self, row: &TreeRowSnapshot<T>) -> bool {
        let class = self.inner.class.borrow().clone();
        match class {
            Some(class) => class.visible(self, row),
            None => self.visible_default(row),
        }
    }

    pub fn set_modify_func(
        &self,
        types: &[ColumnType],
        modify: impl Fn(&Self, TreeFilterRowHandle, usize) -> Result<ColumnValue, TreeFilterError>
        + 'static,
    ) -> Result<(), TreeFilterError> {
        if self.inner.modify_locked.replace(true) {
            return Err(TreeFilterError::AlreadyConfigured);
        }
        *self.inner.modify.borrow_mut() = Some(ModifySource {
            types: types.to_vec(),
            modify: Rc::new(modify),
        });
        Ok(())
    }

    /// Querying columns locks the column layout against a later modify function, as in GTK.
    pub fn get_n_columns(&self) -> Result<usize, TreeFilterError> {
        self.inner.modify_locked.set(true);
        if let Some(source) = self.inner.modify.borrow().as_ref() {
            if !source.types.is_empty() {
                return Ok(source.types.len());
            }
        }
        self.inner
            .columns
            .borrow()
            .as_ref()
            .map(|source| source.types.len())
            .ok_or(TreeFilterError::MissingColumns)
    }

    pub fn get_column_type(&self, column: usize) -> Result<ColumnType, TreeFilterError> {
        self.inner.modify_locked.set(true);
        self.column_type(column)
    }

    fn column_type(&self, column: usize) -> Result<ColumnType, TreeFilterError> {
        let types = match self.inner.modify.borrow().as_ref() {
            Some(source) => source.types.get(column).cloned(),
            None => self
                .inner
                .columns
                .borrow()
                .as_ref()
                .ok_or(TreeFilterError::MissingColumns)?
                .types
                .get(column)
                .cloned(),
        };
        types.ok_or(TreeFilterError::InvalidColumn)
    }

    fn checked_value(
        &self,
        column: usize,
        value: Result<ColumnValue, TreeFilterError>,
    ) -> Result<ColumnValue, TreeFilterError> {
        let value = value?;
        if !self.column_type(column)?.accepts(&value) {
            return Err(TreeFilterError::WrongColumnType);
        }
        Ok(value)
    }

    /// The modify function when installed, else the bound column reader on the source row.
    pub fn modify_default(
        &self,
        handle: TreeFilterRowHandle,
        column: usize,
    ) -> Result<ColumnValue, TreeFilterError> {
        self.column_type(column)?;
        let row = self.get(handle)?;
        let modify = self
            .inner
            .modify
            .borrow()
            .as_ref()
            .map(|source| source.modify.clone());
        let value = match modify {
            Some(modify) => modify(self, handle, column),
            None => {
                let read = self
                    .inner
                    .columns
                    .borrow()
                    .as_ref()
                    .map(|source| source.read.clone());
                read.ok_or(TreeFilterError::MissingColumns)?(&row.source, column)
            }
        };
        self.checked_value(column, value)
    }

    pub fn get_value(
        &self,
        handle: TreeFilterRowHandle,
        column: usize,
    ) -> Result<ColumnValue, TreeFilterError> {
        self.get(handle)?;
        self.column_type(column)?;
        let class = self.inner.class.borrow().clone();
        let value = match class {
            Some(class) => class.modify(self, handle, column),
            None => self.modify_default(handle, column),
        };
        self.checked_value(column, value)
    }

    pub fn property(&self, name: &str) -> Result<TreeFilterPropertyValue<T>, TreeFilterError> {
        match name {
            "child-model" => Ok(TreeFilterPropertyValue::ChildModel(
                self.inner.source.clone(),
            )),
            "virtual-root" => Ok(TreeFilterPropertyValue::VirtualRoot(
                self.inner.virtual_path.borrow().clone(),
            )),
            _ => Err(TreeFilterError::UnknownProperty),
        }
    }

    pub fn set_property(
        &self,
        name: &str,
        _value: TreeFilterPropertyValue<T>,
    ) -> Result<(), TreeFilterError> {
        if matches!(name, "child-model" | "virtual-root") {
            Err(TreeFilterError::ConstructOnly)
        } else {
            Err(TreeFilterError::UnknownProperty)
        }
    }

    pub fn same_filter(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.inner, &other.inner)
    }

    pub fn downgrade(&self) -> WeakTreeModelFilter<T> {
        WeakTreeModelFilter {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn source(&self) -> &TreeModel<T> {
        &self.inner.source
    }

    pub fn virtual_root(&self) -> Option<TreeRowHandle> {
        self.inner.virtual_root
    }

    /// Whether the installed projection matches the present source and row visibility.
    pub fn is_current(&self) -> bool {
        !self.inner.stale.get()
            && !self.inner.interrupted.get()
            && self.inner.projection.borrow().source_revision == self.inner.source.revision()
    }

    /// Whether rejected predicate work awaits a complete refilter.
    pub fn is_interrupted(&self) -> bool {
        self.inner.interrupted.get()
    }

    // Projection reads and refilters are refused inside a predicate and after an interruption.
    fn admit_projection(&self) -> Result<(), TreeFilterError> {
        if self.inner.predicate_depth.get() > 0 {
            return Err(TreeFilterError::Reentrant);
        }
        if self.inner.interrupted.get() {
            return Err(TreeFilterError::Interrupted);
        }
        Ok(())
    }

    // One predicate call; a change or removal of the evaluated row, or an unwind, meanwhile makes
    // its result obsolete. Mutations of other rows reach the filter through the source observer.
    fn evaluate_row(&self, row: &TreeRowSnapshot<T>) -> Result<bool, TreeFilterError> {
        self.inner
            .predicate_depth
            .set(self.inner.predicate_depth.get() + 1);
        let guard = PredicateGuard {
            depth: &self.inner.predicate_depth,
            interrupted: &self.inner.interrupted,
            stale: &self.inner.stale,
        };
        let visible = self.visible(row);
        drop(guard);
        let current = self.inner.source.get(row.handle);
        if !current.is_ok_and(|current| Rc::ptr_eq(&current.value, &row.value)) {
            self.inner.interrupted.set(true);
            self.inner.stale.set(true);
        }
        if self.inner.interrupted.get() {
            return Err(TreeFilterError::Interrupted);
        }
        Ok(visible)
    }

    pub fn last_source_error(&self) -> Option<TreeFilterError> {
        self.inner.source_error.get()
    }

    /// Last installed projection, historical once rows change.
    pub fn cached_snapshot(&self) -> TreeFilterSnapshot<T> {
        TreeFilterSnapshot {
            projection: self.inner.projection.borrow().clone(),
        }
    }

    /// Current projection without calling the predicate; the deferred first evaluation runs
    /// here. Like any GTK iterator access this builds the top level.
    pub fn snapshot(&self) -> Result<TreeFilterSnapshot<T>, TreeFilterError> {
        self.admit_projection()?;
        if !self.inner.evaluated.get() {
            self.evaluate()?;
        }
        self.build_level(self.inner.virtual_root)?;
        Ok(TreeFilterSnapshot {
            projection: self.current_projection()?,
        })
    }

    /// Current visible row, also rejecting permanently removed source generations.
    pub fn get(
        &self,
        handle: TreeFilterRowHandle,
    ) -> Result<TreeFilterRowSnapshot<T>, TreeFilterError> {
        let snapshot = self.snapshot()?;
        if handle.owner != self.inner.owner {
            return Err(TreeFilterError::ForeignHandle);
        }
        self.inner.source.validate(handle.source)?;
        let row = snapshot.get(handle)?;
        self.build_level(row.source.parent)?;
        Ok(row)
    }

    // Child queries build the queried level, as gtk_tree_model_iter_children does.
    fn level_snapshot(
        &self,
        parent: Option<TreeFilterRowHandle>,
    ) -> Result<TreeFilterSnapshot<T>, TreeFilterError> {
        let snapshot = self.snapshot()?;
        if let Some(parent) = parent {
            self.get(parent)?;
            self.build_level(Some(parent.source))?;
        }
        Ok(snapshot)
    }

    pub fn children(
        &self,
        parent: Option<TreeFilterRowHandle>,
    ) -> Result<Vec<TreeFilterRowSnapshot<T>>, TreeFilterError> {
        self.level_snapshot(parent)?.children(parent)
    }

    pub fn child_count(
        &self,
        parent: Option<TreeFilterRowHandle>,
    ) -> Result<usize, TreeFilterError> {
        self.level_snapshot(parent)?.child_count(parent)
    }

    pub fn nth_child(
        &self,
        parent: Option<TreeFilterRowHandle>,
        index: usize,
    ) -> Result<Option<TreeFilterRowHandle>, TreeFilterError> {
        self.level_snapshot(parent)?.nth_child(parent, index)
    }

    /// Resolve a current proxy path without calling the predicate, building the levels on it.
    pub fn handle_at_path(
        &self,
        path: &TreePath,
    ) -> Result<Option<TreeFilterRowHandle>, TreeFilterError> {
        let handle = self.snapshot()?.handle_at_path(path);
        if let Some(handle) = handle {
            self.get(handle)?;
        }
        Ok(handle)
    }

    /// Validate a current source row and map it if visible, building the levels above it.
    pub fn source_to_handle(
        &self,
        handle: TreeRowHandle,
    ) -> Result<Option<TreeFilterRowHandle>, TreeFilterError> {
        let snapshot = self.snapshot()?;
        self.inner.source.validate(handle)?;
        let mapped = snapshot.source_to_handle(handle);
        if let Some(mapped) = mapped {
            self.get(mapped)?;
        }
        Ok(mapped)
    }

    pub fn to_source_handle(
        &self,
        handle: TreeFilterRowHandle,
    ) -> Result<TreeRowHandle, TreeFilterError> {
        Ok(self.get(handle)?.source.handle)
    }

    /// Current source path to visible proxy path. Invalid source paths reject;
    /// hidden rows, omitted virtual root and rows outside it return None.
    pub fn source_path_to_path(
        &self,
        path: &TreePath,
    ) -> Result<Option<Rc<TreePath>>, TreeFilterError> {
        let handle = self.inner.source.resolve_path(path)?;
        match self.source_to_handle(handle)? {
            Some(handle) => Ok(Some(self.get(handle)?.path)),
            None => Ok(None),
        }
    }

    /// Current proxy path to its source path, absent for nonexistent proxy rows.
    pub fn path_to_source_path(
        &self,
        path: &TreePath,
    ) -> Result<Option<Rc<TreePath>>, TreeFilterError> {
        match self.handle_at_path(path)? {
            Some(handle) => Ok(Some(self.get(handle)?.source.path)),
            None => Ok(None),
        }
    }

    /// External reference, as a view takes on every row it shows: referenced levels receive
    /// row-inserted/row-changed and survive clear_cache. A row leaving the proxy drops its own.
    pub fn ref_node(&self, handle: TreeFilterRowHandle) -> Result<(), TreeFilterError> {
        let row = self.get(handle)?;
        self.inner
            .levels
            .borrow_mut()
            .reference(row.source.parent, handle.source);
        Ok(())
    }

    pub fn unref_node(&self, handle: TreeFilterRowHandle) -> Result<(), TreeFilterError> {
        let row = self.get(handle)?;
        if self
            .inner
            .levels
            .borrow_mut()
            .unreference(row.source.parent, handle.source)
        {
            Ok(())
        } else {
            Err(TreeFilterError::NotReferenced)
        }
    }

    /// gtk_tree_model_filter_clear_cache: frees unreferenced levels below the second level
    /// whose parent row is unreferenced; no signals. Handles stay valid; lookups rebuild levels.
    pub fn clear_cache(&self) {
        let root = self.inner.virtual_root;
        let source = &self.inner.source;
        self.inner
            .levels
            .borrow_mut()
            .release(source, |levels, row| {
                let level = source.parent(row).ok().flatten();
                Some(row) == root || level == root || levels.row_refs(level, row) > 0
            });
    }

    /// gtk_tree_model_filter_refilter: the row-changed handler for every source row in preorder;
    /// a refilter from a row-signal handler recurses, and the outer pass skips vanished rows.
    pub fn refilter(&self) -> Result<(), TreeFilterError> {
        if self.inner.predicate_depth.get() > 0 {
            return Err(TreeFilterError::Reentrant);
        }
        self.inner.interrupted.set(false);
        let before = self.inner.projection.borrow().clone();
        self.inner.evaluated.set(true);
        let result = if self.inner.root_missing.get() {
            Ok(())
        } else {
            self.refilter_level(self.inner.virtual_root)
        };
        self.commit(before, result)
    }

    fn refilter_level(&self, parent: Option<TreeRowHandle>) -> Result<(), TreeFilterError> {
        let rows: Vec<TreeRowHandle> = self
            .inner
            .source
            .children(parent)?
            .into_iter()
            .map(|row| row.handle)
            .collect();
        for row in rows {
            if self.inner.source.validate(row).is_err() {
                continue;
            }
            self.row_changed(row)?;
            self.refilter_level(Some(row))?;
        }
        Ok(())
    }

    /// Observe complete committed projections after each refilter or source change.
    /// Capture filter ownership weakly to avoid cycles.
    pub fn connect_changed(&self, callback: impl Fn(&TreeFilterChange<T>) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.inner.changed.disconnect(handler)
    }

    /// GtkTreeModel row signals in emission order; handlers may query the filter, which then
    /// reflects every row handled so far.
    pub fn connect_row_signal(
        &self,
        callback: impl Fn(&TreeRowSignal<TreeFilterRowHandle>) + 'static,
    ) -> HandlerId {
        self.inner.row_signals.connect(callback)
    }

    pub fn disconnect_row_signal(&self, handler: HandlerId) -> bool {
        self.inner.row_signals.disconnect(handler)
    }

    // Publishes the projection change of a completed pass; errors stay readable.
    fn commit(
        &self,
        before: Rc<Projection<T>>,
        result: Result<(), TreeFilterError>,
    ) -> Result<(), TreeFilterError> {
        if let Err(error) = result {
            self.inner.source_error.set(Some(error));
            return Err(error);
        }
        let after = self.current_projection()?;
        self.inner.source_error.set(None);
        if !Rc::ptr_eq(&before, &after) {
            self.inner.changed.emit(&TreeFilterChange {
                before: TreeFilterSnapshot { projection: before },
                after: TreeFilterSnapshot { projection: after },
            });
        }
        Ok(())
    }

    // Silent evaluation of every row below the virtual root, as building levels evaluates them.
    fn evaluate(&self) -> Result<(), TreeFilterError> {
        self.inner.evaluated.set(true);
        let root = self.inner.virtual_root;
        if root.is_some_and(|root| self.inner.source.validate(root).is_err()) {
            self.inner.root_missing.set(true);
            return Ok(());
        }
        let mut pending = vec![root];
        while let Some(parent) = pending.pop() {
            for row in self.inner.source.children(parent)? {
                let visible = self.evaluate_row(&row)?;
                self.set_visible(row.handle, visible);
                pending.push(Some(row.handle));
            }
        }
        Ok(())
    }

    fn current_projection(&self) -> Result<Rc<Projection<T>>, TreeFilterError> {
        if self.is_current() {
            return Ok(self.inner.projection.borrow().clone());
        }
        let projection = Rc::new(self.build_projection()?);
        *self.inner.projection.borrow_mut() = projection.clone();
        self.inner.stale.set(false);
        Ok(projection)
    }

    fn set_visible(&self, row: TreeRowHandle, visible: bool) {
        let mut rows = self.inner.visible_rows.borrow_mut();
        let changed = if visible {
            rows.insert(row)
        } else {
            rows.remove(&row)
        };
        if changed {
            self.inner.stale.set(true);
        }
    }

    fn is_visible_row(&self, row: TreeRowHandle) -> bool {
        self.inner.visible_rows.borrow().contains(&row)
    }

    fn is_built(&self, level: Option<TreeRowHandle>) -> bool {
        self.inner.levels.borrow().is_built(level)
    }

    fn level_refs(&self, level: Option<TreeRowHandle>) -> usize {
        self.inner.levels.borrow().level_refs(level)
    }

    fn row_refs(&self, level: Option<TreeRowHandle>, row: TreeRowHandle) -> usize {
        self.inner.levels.borrow().row_refs(level, row)
    }

    // A child level is built together with every level above it.
    fn build_level(&self, level: Option<TreeRowHandle>) -> Result<(), TreeFilterError> {
        if self.inner.root_missing.get() || self.is_built(level) {
            return Ok(());
        }
        if let Some(row) = level.filter(|row| Some(*row) != self.inner.virtual_root) {
            self.build_level(self.inner.source.parent(row)?)?;
        }
        self.inner.levels.borrow_mut().build(level);
        Ok(())
    }

    fn proxy_handle(&self, source: TreeRowHandle) -> TreeFilterRowHandle {
        TreeFilterRowHandle {
            owner: self.inner.owner,
            source,
        }
    }

    // Ancestors strictly below the virtual root, top first, excluding the row.
    fn ancestors_below_root(
        &self,
        row: TreeRowHandle,
    ) -> Result<Vec<TreeRowHandle>, TreeFilterError> {
        let root = self.inner.virtual_root;
        let mut ancestors = self.inner.source.ancestors(row)?;
        if let Some(root) = root {
            let position = ancestors.iter().position(|ancestor| *ancestor == root);
            ancestors.truncate(position.unwrap_or(0));
        }
        ancestors.reverse();
        Ok(ancestors)
    }

    fn under_root(&self, row: TreeRowHandle) -> bool {
        match self.inner.virtual_root {
            Some(root) => self.inner.source.is_ancestor(root, row).unwrap_or(false),
            None => self.inner.source.validate(row).is_ok(),
        }
    }

    // gtk_tree_model_filter_elt_is_visible_in_target: the row and all its proxy ancestors.
    fn in_target(&self, row: TreeRowHandle) -> bool {
        if self.inner.root_missing.get() || !self.under_root(row) {
            return false;
        }
        let Ok(ancestors) = self.ancestors_below_root(row) else {
            return false;
        };
        let rows = self.inner.visible_rows.borrow();
        rows.contains(&row) && ancestors.iter().all(|ancestor| rows.contains(ancestor))
    }

    fn visible_count(&self, level: Option<TreeRowHandle>) -> Result<usize, TreeFilterError> {
        let rows = self.inner.visible_rows.borrow();
        Ok(self
            .inner
            .source
            .children(level)?
            .iter()
            .filter(|row| rows.contains(&row.handle))
            .count())
    }

    // Visible siblings before the first count source siblings of a level.
    fn visible_before(
        &self,
        level: Option<TreeRowHandle>,
        count: usize,
    ) -> Result<i32, TreeFilterError> {
        let rows = self.inner.visible_rows.borrow();
        let before = self
            .inner
            .source
            .children(level)?
            .iter()
            .take(count)
            .filter(|row| rows.contains(&row.handle))
            .count();
        Ok(before as i32)
    }

    // Proxy path counting the visible siblings handled so far, as GTK paths do mid-signal.
    fn proxy_path(&self, row: TreeRowHandle) -> Result<TreePath, TreeFilterError> {
        let mut chain = self.ancestors_below_root(row)?;
        chain.push(row);
        let mut indices = Vec::with_capacity(chain.len());
        for row in chain {
            let level = self.inner.source.parent(row)?;
            let index = self.inner.source.path(row)?.indices().last().copied();
            let index = usize::try_from(index.unwrap_or(0)).unwrap_or(0);
            indices.push(self.visible_before(level, index)?);
        }
        Ok(TreePath::from_indices(&indices)?)
    }

    fn level_path(&self, level: Option<TreeRowHandle>) -> Result<TreePath, TreeFilterError> {
        match level.filter(|row| Some(*row) != self.inner.virtual_root) {
            Some(row) => self.proxy_path(row),
            None => Ok(TreePath::new()),
        }
    }

    fn emit(&self, signal: TreeRowSignal<TreeFilterRowHandle>) {
        self.inner.row_signals.emit(&signal);
    }

    fn emit_row(&self, row: TreeRowHandle, signal: fn(TreePath, TreeFilterRowHandle) -> RowSignal) {
        if let Ok(path) = self.proxy_path(row) {
            self.emit(signal(path, self.proxy_handle(row)));
        }
    }

    // gtk_tree_model_filter_build_level for the top level; with emit every visible row is
    // announced as it is pulled in. Returns whether the level has visible rows.
    fn build_root(&self, emit: bool) -> Result<bool, TreeFilterError> {
        let root = self.inner.virtual_root;
        self.inner.levels.borrow_mut().build(root);
        let mut any = false;
        for row in self.inner.source.children(root)? {
            let visible = self.evaluate_row(&row)?;
            self.set_visible(row.handle, visible);
            if !visible {
                continue;
            }
            any = true;
            if emit {
                self.emit_row(row.handle, inserted);
                if row.child_count > 0 {
                    self.update_children(row.handle, root)?;
                }
            }
        }
        Ok(any)
    }

    // gtk_tree_model_filter_update_children: announce a visible row whose child row has
    // children when its parent level is the top level or referenced.
    fn update_children(
        &self,
        row: TreeRowHandle,
        level: Option<TreeRowHandle>,
    ) -> Result<(), TreeFilterError> {
        if !self.is_visible_row(row) {
            return Ok(());
        }
        let parent_level_referenced =
            match level.filter(|row| Some(*row) != self.inner.virtual_root) {
                Some(parent) => self.level_refs(self.inner.source.parent(parent)?) > 0,
                None => true,
            };
        if parent_level_referenced && self.inner.source.child_count(Some(row))? > 0 {
            self.emit_row(row, toggled);
        }
        Ok(())
    }

    // gtk_tree_model_filter_emit_row_inserted_for_path for a row now marked visible.
    fn emit_row_inserted_for(&self, row: TreeRowHandle) -> Result<(), TreeFilterError> {
        let root = self.inner.virtual_root;
        let signals_emitted = !self.is_built(root) && self.build_root(true)?;
        let level = self.inner.source.parent(row)?;
        if !self.is_built(level) || !self.in_target(row) {
            return Ok(());
        }
        let top = level == root;
        if !signals_emitted && (top || self.level_refs(level) > 0) {
            self.emit_row(row, inserted);
        }
        if let Some(parent) = level.filter(|_| !top) {
            let parent_level = self.inner.source.parent(parent)?;
            if self.row_refs(parent_level, parent) > 0 && self.visible_count(level)? == 1 {
                self.emit_row(parent, toggled);
            }
        }
        if !signals_emitted && self.inner.source.child_count(Some(row))? > 0 {
            self.update_children(row, level)?;
        }
        Ok(())
    }

    // gtk_tree_model_filter_remove_elt_from_level for a live row that becomes hidden: its own
    // references and descendant levels go; row-deleted needs the top level or level references.
    fn remove_elt(
        &self,
        row: TreeRowHandle,
        level: Option<TreeRowHandle>,
    ) -> Result<(), TreeFilterError> {
        let top = level == self.inner.virtual_root;
        let path = if top || self.level_refs(level) > 0 {
            Some(self.proxy_path(row)?)
        } else {
            None
        };
        self.set_visible(row, false);
        let subtree = self.inner.source.subtree(row)?;
        {
            let mut levels = self.inner.levels.borrow_mut();
            for descendant in &subtree {
                levels.forget(descendant.parent, descendant.handle);
            }
        }
        self.finish_removal(level, path)
    }

    fn finish_removal(
        &self,
        level: Option<TreeRowHandle>,
        path: Option<TreePath>,
    ) -> Result<(), TreeFilterError> {
        let parent = level.filter(|row| Some(*row) != self.inner.virtual_root);
        let emit_child_toggled = parent.is_some_and(|parent| self.is_visible_row(parent))
            && self.visible_count(level)? == 0;
        if let Some(path) = path {
            self.emit(TreeRowSignal::RowDeleted { path });
        }
        if let Some(parent) = parent.filter(|_| emit_child_toggled) {
            if self.row_refs(self.inner.source.parent(parent)?, parent) > 0 {
                self.emit_row(parent, toggled);
            }
        }
        Ok(())
    }

    // gtk_tree_model_filter_check_ancestors: re-evaluates the ancestors through built levels.
    fn check_ancestors(&self, row: TreeRowHandle) -> Result<(), TreeFilterError> {
        if !self.is_built(self.inner.virtual_root) {
            return Ok(());
        }
        for ancestor in self.ancestors_below_root(row)? {
            let snapshot = self.inner.source.get(ancestor)?;
            let requested = self.evaluate_row(&snapshot)?;
            match (self.is_visible_row(ancestor), requested) {
                (false, false) => return Ok(()),
                (false, true) => {
                    self.set_visible(ancestor, true);
                    return self.emit_row_inserted_for(ancestor);
                }
                (true, false) => return self.remove_elt(ancestor, snapshot.parent),
                (true, true) => {}
            }
            if !self.is_built(Some(ancestor)) {
                break;
            }
        }
        Ok(())
    }

    // gtk_tree_model_filter_row_changed: the per-row step of refilter and source row-changed.
    fn row_changed(&self, row: TreeRowHandle) -> Result<(), TreeFilterError> {
        if self.inner.root_missing.get() || !self.under_root(row) {
            return Ok(());
        }
        let snapshot = self.inner.source.get(row)?;
        let requested = self.evaluate_row(&snapshot)?;
        let level = snapshot.parent;
        let current = self.is_built(level) && self.is_visible_row(row);
        match (current, requested) {
            (false, false) => self.set_visible(row, false),
            (true, false) => self.remove_elt(row, level)?,
            (true, true) => {
                if self.in_target(row) {
                    if self.level_refs(level) > 0 {
                        self.emit_row(row, changed);
                    }
                    if snapshot.child_count > 0 {
                        self.update_children(row, level)?;
                    }
                }
            }
            (false, true) => {
                self.set_visible(row, true);
                if self.is_built(self.inner.virtual_root) {
                    self.emit_row_inserted_for(row)?;
                } else {
                    self.build_root(true)?;
                }
            }
        }
        self.check_ancestors(row)
    }

    // gtk_tree_model_filter_row_inserted: an unbuilt top level is pulled in silently first.
    fn row_inserted(&self, row: TreeRowHandle) -> Result<(), TreeFilterError> {
        if self.inner.root_missing.get() || !self.under_root(row) {
            return Ok(());
        }
        let snapshot = self.inner.source.get(row)?;
        let visible = self.evaluate_row(&snapshot)?;
        self.set_visible(row, visible);
        let root = self.inner.virtual_root;
        let emit = if self.is_built(root) {
            visible && self.is_built(snapshot.parent)
        } else if root.is_some() || visible {
            self.inner.levels.borrow_mut().build(root);
            visible && self.visible_count(root)? > 0
        } else {
            false
        };
        self.check_ancestors(row)?;
        if emit {
            self.emit_row_inserted_for(row)?;
        }
        Ok(())
    }

    // gtk_tree_model_filter_row_has_child_toggled: may change the row's own visibility.
    fn row_has_child_toggled(&self, row: TreeRowHandle) -> Result<(), TreeFilterError> {
        if self.inner.root_missing.get() {
            return Ok(());
        }
        let root = self.inner.virtual_root;
        if Some(row) == root {
            if !self.is_built(root) {
                self.build_root(true)?;
            }
            return Ok(());
        }
        if !self.under_root(row) {
            return Ok(());
        }
        let snapshot = self.inner.source.get(row)?;
        let level = snapshot.parent;
        if !self.is_built(level) {
            return Ok(());
        }
        let requested = self.evaluate_row(&snapshot)?;
        match (self.is_visible_row(row), requested) {
            (false, false) => return Ok(()),
            (true, false) => return self.remove_elt(row, level),
            (false, true) => {
                self.set_visible(row, true);
                if self.in_target(row) {
                    self.emit_row(row, inserted);
                }
            }
            (true, true) => {}
        }
        if self.row_refs(level, row) > 0 && snapshot.child_count > 0 {
            self.build_level(Some(row))?;
        }
        if self.in_target(row) {
            self.emit_row(row, toggled);
        }
        Ok(())
    }

    // gtk_tree_model_filter_row_deleted; removing the virtual root empties the filter for good.
    fn row_deleted(&self, rows: &[TreeRowSnapshot<T>]) -> Result<(), TreeFilterError> {
        let Some(removed) = rows.first() else {
            return Ok(());
        };
        let root = self.inner.virtual_root;
        if root.is_some_and(|root| rows.iter().any(|row| row.handle == root)) {
            return self.virtual_root_deleted(rows);
        }
        let level = removed.parent;
        let in_proxy = !self.inner.root_missing.get()
            && self.is_built(level)
            && self.is_visible_row(removed.handle)
            && (level == root || level.is_some_and(|parent| self.in_target(parent)));
        let top = level == root;
        let path = if in_proxy && (top || self.level_refs(level) > 0) {
            let index = removed.path.indices().last().copied().unwrap_or(0);
            let index = usize::try_from(index).unwrap_or(0);
            let mut path = self.level_path(level)?;
            path.append_index(self.visible_before(level, index)?)?;
            Some(path)
        } else {
            None
        };
        self.forget_rows(rows);
        if in_proxy {
            self.finish_removal(level, path)?;
        }
        Ok(())
    }

    fn forget_rows(&self, rows: &[TreeRowSnapshot<T>]) {
        let mut levels = self.inner.levels.borrow_mut();
        for row in rows {
            levels.forget(row.parent, row.handle);
            if self.inner.visible_rows.borrow_mut().remove(&row.handle) {
                self.inner.stale.set(true);
            }
        }
    }

    // gtk_tree_model_filter_virtual_root_deleted: one row-deleted at the first path per
    // visible top-level row, then the levels are freed.
    fn virtual_root_deleted(&self, rows: &[TreeRowSnapshot<T>]) -> Result<(), TreeFilterError> {
        let root = self.inner.virtual_root;
        let visible = if self.is_built(root) {
            rows.iter()
                .filter(|row| row.parent == root && self.is_visible_row(row.handle))
                .count()
        } else {
            0
        };
        self.inner.root_missing.set(true);
        self.inner.levels.borrow_mut().clear();
        self.inner.visible_rows.borrow_mut().clear();
        self.inner.stale.set(true);
        let first = TreePath::new_first();
        for _ in 0..visible {
            self.emit(TreeRowSignal::RowDeleted {
                path: first.clone(),
            });
        }
        Ok(())
    }

    // gtk_tree_model_filter_rows_reordered: the visible rows of a built level, mapped to their
    // previous visible positions; nothing for an empty level.
    fn rows_reordered(
        &self,
        parent: Option<TreeRowHandle>,
        old_positions: &[usize],
    ) -> Result<(), TreeFilterError> {
        let root = self.inner.virtual_root;
        if self.inner.root_missing.get()
            || !self.is_built(parent)
            || parent.is_some_and(|row| Some(row) != root && !self.in_target(row))
        {
            return Ok(());
        }
        let current: Vec<TreeRowHandle> = self
            .inner
            .source
            .children(parent)?
            .into_iter()
            .map(|row| row.handle)
            .collect();
        let mut previous = vec![None; current.len()];
        for (new, old) in old_positions.iter().enumerate() {
            if let (Some(slot), Some(row)) = (previous.get_mut(*old), current.get(new)) {
                *slot = Some(*row);
            }
        }
        let rows = self.inner.visible_rows.borrow();
        let previous: Vec<TreeRowHandle> = previous
            .into_iter()
            .flatten()
            .filter(|row| rows.contains(row))
            .collect();
        let order: Vec<usize> = current
            .iter()
            .filter(|row| rows.contains(row))
            .filter_map(|row| previous.iter().position(|old| old == row))
            .collect();
        drop(rows);
        if order.is_empty() {
            return Ok(());
        }
        let path = self.level_path(parent)?;
        let parent = parent
            .filter(|row| Some(*row) != root)
            .map(|row| self.proxy_handle(row));
        self.emit(TreeRowSignal::RowsReordered {
            path,
            parent,
            old_positions: order,
        });
        Ok(())
    }

    fn build_projection(&self) -> Result<Projection<T>, TreeFilterError> {
        let source_revision = self.inner.source.revision();
        let root_missing = self.inner.root_missing.get();
        let mut projection = Projection {
            owner: self.inner.owner,
            source_revision,
            virtual_root: self.inner.virtual_root,
            root_missing,
            rows: Vec::new(),
            children: Vec::new(),
            roots: Vec::new(),
            source_index: BTreeMap::new(),
        };
        if !root_missing {
            self.project_level(&mut projection, self.inner.virtual_root, None, &[])?;
        }
        Ok(projection)
    }

    // Preorder over the recorded visibility; hidden rows hide their subtree.
    fn project_level(
        &self,
        projection: &mut Projection<T>,
        source_parent: Option<TreeRowHandle>,
        parent: Option<usize>,
        prefix: &[i32],
    ) -> Result<(), TreeFilterError> {
        for source in self.inner.source.children(source_parent)? {
            if !self.is_visible_row(source.handle) {
                continue;
            }
            let index = projection.rows.len();
            let siblings = match parent {
                Some(parent) => &mut projection.children[parent],
                None => &mut projection.roots,
            };
            let mut indices = prefix.to_vec();
            indices.push(siblings.len() as i32);
            siblings.push(index);
            let parent_handle = parent.map(|parent| {
                projection.rows[parent].child_count += 1;
                projection.rows[parent].handle
            });
            let handle = self.proxy_handle(source.handle);
            projection.rows.push(TreeFilterRowSnapshot {
                handle,
                path: Rc::new(TreePath::from_indices(&indices)?),
                parent: parent_handle,
                child_count: 0,
                source,
            });
            projection.children.push(Vec::new());
            projection.source_index.insert(handle.source, index);
            self.project_level(projection, Some(handle.source), Some(index), &indices)?;
        }
        Ok(())
    }
}

type RowSignal = TreeRowSignal<TreeFilterRowHandle>;

fn inserted(path: TreePath, row: TreeFilterRowHandle) -> RowSignal {
    TreeRowSignal::RowInserted { path, row }
}

fn changed(path: TreePath, row: TreeFilterRowHandle) -> RowSignal {
    TreeRowSignal::RowChanged { path, row }
}

fn toggled(path: TreePath, row: TreeFilterRowHandle) -> RowSignal {
    TreeRowSignal::RowHasChildToggled { path, row }
}
