//! Module: hex_toolkit::list_model
//! Purpose: Own typed flat rows, stable handles and committed change events.
//! Created: 2026-10-05
//! Architecture: Typed flat rows use positional TreePath and stable per-model row handles; Signal
//! delivers committed events. GValue/TreeModel dispatch, hierarchy and native presentation are
//! absent.

use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::tree_path::{TreePath, TreePathError};
use std::cell::RefCell;
use std::rc::{Rc, Weak};

/// Opaque stable row identity scoped to one model; movement keeps it and removal invalidates it.
/// Identities are never reused within a model.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ListRowHandle {
    owner: OwnerId,
    id: u64,
}

/// A row's handle, its index when captured and its shared value. Index/path are positional and
/// may change after later mutations; Rc keeps the value alive after removal.
#[derive(Debug)]
pub struct ListRowSnapshot<T> {
    pub handle: ListRowHandle,
    pub index: usize,
    pub value: Rc<T>,
}

impl<T> Clone for ListRowSnapshot<T> {
    fn clone(&self) -> Self {
        Self {
            handle: self.handle,
            index: self.index,
            value: self.value.clone(),
        }
    }
}

impl<T> ListRowSnapshot<T> {
    /// Depth-one path for the captured position; it does not check that the row still exists.
    pub fn path(&self) -> Result<TreePath, TreePathError> {
        let index = i32::try_from(self.index).map_err(|_| TreePathError::IndexOverflow)?;
        TreePath::from_indices(&[index])
    }
}

/// Committed flat-list operation with owned values and positional metadata.
#[derive(Debug)]
pub enum ListChangeKind<T> {
    Inserted(ListRowSnapshot<T>),
    Removed(ListRowSnapshot<T>),
    Updated {
        before: ListRowSnapshot<T>,
        after: ListRowSnapshot<T>,
    },
    Moved {
        handle: ListRowHandle,
        from: usize,
        to: usize,
    },
    /// old_positions[new_index] is the old position supplying that row.
    Reordered {
        order: Vec<ListRowHandle>,
        old_positions: Vec<usize>,
    },
    Cleared(Vec<ListRowSnapshot<T>>),
}

impl<T> Clone for ListChangeKind<T> {
    fn clone(&self) -> Self {
        match self {
            Self::Inserted(row) => Self::Inserted(row.clone()),
            Self::Removed(row) => Self::Removed(row.clone()),
            Self::Updated { before, after } => Self::Updated {
                before: before.clone(),
                after: after.clone(),
            },
            Self::Moved { handle, from, to } => Self::Moved {
                handle: *handle,
                from: *from,
                to: *to,
            },
            Self::Reordered {
                order,
                old_positions,
            } => Self::Reordered {
                order: order.clone(),
                old_positions: old_positions.clone(),
            },
            Self::Cleared(rows) => Self::Cleared(rows.clone()),
        }
    }
}

/// Committed event; reentrant operations produce later revisions and separate events.
#[derive(Debug)]
pub struct ListChange<T> {
    pub revision: u64,
    pub kind: ListChangeKind<T>,
}

impl<T> Clone for ListChange<T> {
    fn clone(&self) -> Self {
        Self {
            revision: self.revision,
            kind: self.kind.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListModelError {
    IndexOutOfBounds,
    ForeignHandle,
    /// The row was removed.
    StaleHandle,
    /// A reorder is not a complete one-to-one permutation of the current positions.
    InvalidPermutation,
    /// A flat row path must have exactly one index.
    InvalidPath,
    Path(TreePathError),
}

/// Rejected insertion returns the caller's value.
#[derive(Debug)]
pub struct ListInsertError<T> {
    pub error: ListModelError,
    pub value: T,
}

/// Rejected replacement returns the caller's value.
#[derive(Debug)]
pub struct ListSetError<T> {
    pub error: ListModelError,
    pub value: T,
}

struct State<T> {
    owner: OwnerId,
    revision: u64,
    next_id: u64,
    rows: Vec<(u64, Rc<T>)>,
}

impl<T> State<T> {
    fn handle(&self, index: usize) -> ListRowHandle {
        ListRowHandle {
            owner: self.owner,
            id: self.rows[index].0,
        }
    }

    fn locate(&self, handle: ListRowHandle) -> Result<usize, ListModelError> {
        if handle.owner != self.owner {
            return Err(ListModelError::ForeignHandle);
        }
        self.rows
            .iter()
            .position(|(id, _)| *id == handle.id)
            .ok_or(ListModelError::StaleHandle)
    }

    fn row(&self, index: usize) -> ListRowSnapshot<T> {
        ListRowSnapshot {
            handle: self.handle(index),
            index,
            value: self.rows[index].1.clone(),
        }
    }

    fn all_rows(&self) -> Vec<ListRowSnapshot<T>> {
        (0..self.rows.len()).map(|index| self.row(index)).collect()
    }

    fn bump(&mut self) -> u64 {
        self.revision += 1;
        self.revision
    }
}

struct Inner<T> {
    state: RefCell<State<T>>,
    changed: Signal<ListChange<T>>,
}

/// Shared flat rows with stable handles and positional paths; values move into Rc without user
/// Clone/Eq and set always emits. Events are emitted after the state borrow ends.
pub struct ListModel<T> {
    inner: Rc<Inner<T>>,
}

impl<T> Clone for ListModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> Default for ListModel<T> {
    fn default() -> Self {
        Self::new()
    }
}

pub struct WeakListModel<T> {
    inner: Weak<Inner<T>>,
}

impl<T> Clone for WeakListModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> WeakListModel<T> {
    pub fn upgrade(&self) -> Option<ListModel<T>> {
        self.inner.upgrade().map(|inner| ListModel { inner })
    }
}

impl<T> ListModel<T> {
    pub fn new() -> Self {
        Self {
            inner: Rc::new(Inner {
                state: RefCell::new(State {
                    owner: OwnerId::new(),
                    revision: 0,
                    next_id: 0,
                    rows: Vec::new(),
                }),
                changed: Signal::new(),
            }),
        }
    }

    pub fn len(&self) -> usize {
        self.inner.state.borrow().rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn revision(&self) -> u64 {
        self.inner.state.borrow().revision
    }

    pub fn downgrade(&self) -> WeakListModel<T> {
        WeakListModel {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn handle_at(&self, index: usize) -> Result<ListRowHandle, ListModelError> {
        let state = self.inner.state.borrow();
        if index >= state.rows.len() {
            return Err(ListModelError::IndexOutOfBounds);
        }
        Ok(state.handle(index))
    }

    pub fn first(&self) -> Option<ListRowHandle> {
        self.handle_at(0).ok()
    }

    pub fn next_row(&self, handle: ListRowHandle) -> Result<Option<ListRowHandle>, ListModelError> {
        let state = self.inner.state.borrow();
        let next = state.locate(handle)? + 1;
        Ok((next < state.rows.len()).then(|| state.handle(next)))
    }

    pub fn previous_row(
        &self,
        handle: ListRowHandle,
    ) -> Result<Option<ListRowHandle>, ListModelError> {
        let state = self.inner.state.borrow();
        Ok(state
            .locate(handle)?
            .checked_sub(1)
            .map(|previous| state.handle(previous)))
    }

    /// Resolve a depth-one positional path to the handle currently occupying it.
    pub fn handle_for_path(&self, path: &TreePath) -> Result<ListRowHandle, ListModelError> {
        if path.depth() != 1 {
            return Err(ListModelError::InvalidPath);
        }
        self.handle_at(path.indices()[0] as usize)
    }

    pub fn path(&self, handle: ListRowHandle) -> Result<TreePath, ListModelError> {
        self.get(handle)?.path().map_err(ListModelError::Path)
    }

    pub fn get(&self, handle: ListRowHandle) -> Result<ListRowSnapshot<T>, ListModelError> {
        let state = self.inner.state.borrow();
        Ok(state.row(state.locate(handle)?))
    }

    /// Every current row in positional order; only Rc references are cloned.
    pub fn rows(&self) -> Vec<ListRowSnapshot<T>> {
        self.inner.state.borrow().all_rows()
    }

    fn publish(&self, revision: u64, kind: ListChangeKind<T>) {
        self.inner.changed.emit(&ListChange { revision, kind });
    }

    /// Insert at index in 0..=len; a rejected request returns the caller's value.
    pub fn insert(&self, index: usize, value: T) -> Result<ListRowHandle, ListInsertError<T>> {
        let (row, revision) = {
            let mut state = self.inner.state.borrow_mut();
            if index > state.rows.len() {
                return Err(ListInsertError {
                    error: ListModelError::IndexOutOfBounds,
                    value,
                });
            }
            state.next_id += 1;
            let id = state.next_id;
            state.rows.insert(index, (id, Rc::new(value)));
            (state.row(index), state.bump())
        };
        let handle = row.handle;
        self.publish(revision, ListChangeKind::Inserted(row));
        Ok(handle)
    }

    pub fn append(&self, value: T) -> Result<ListRowHandle, ListInsertError<T>> {
        self.insert(self.len(), value)
    }

    pub fn prepend(&self, value: T) -> Result<ListRowHandle, ListInsertError<T>> {
        self.insert(0, value)
    }

    fn insert_relative(
        &self,
        sibling: Option<ListRowHandle>,
        after: bool,
        value: T,
    ) -> Result<ListRowHandle, ListInsertError<T>> {
        let index = match sibling {
            Some(sibling) => match self.inner.state.borrow().locate(sibling) {
                Ok(index) => index + usize::from(after),
                Err(error) => return Err(ListInsertError { error, value }),
            },
            None if after => 0,
            None => self.len(),
        };
        self.insert(index, value)
    }

    /// Insert before a current sibling; None appends.
    pub fn insert_before(
        &self,
        sibling: Option<ListRowHandle>,
        value: T,
    ) -> Result<ListRowHandle, ListInsertError<T>> {
        self.insert_relative(sibling, false, value)
    }

    /// Insert after a current sibling; None prepends.
    pub fn insert_after(
        &self,
        sibling: Option<ListRowHandle>,
        value: T,
    ) -> Result<ListRowHandle, ListInsertError<T>> {
        self.insert_relative(sibling, true, value)
    }

    /// Remove all rows and emit one Cleared event; an empty model is a no-op.
    pub fn clear(&self) {
        let (rows, revision) = {
            let mut state = self.inner.state.borrow_mut();
            if state.rows.is_empty() {
                return;
            }
            let rows = state.all_rows();
            state.rows.clear();
            (rows, state.bump())
        };
        self.publish(revision, ListChangeKind::Cleared(rows));
    }

    /// Remove a current row, invalidating its handle, and return its snapshot.
    pub fn remove(&self, handle: ListRowHandle) -> Result<ListRowSnapshot<T>, ListModelError> {
        let (row, revision) = {
            let mut state = self.inner.state.borrow_mut();
            let index = state.locate(handle)?;
            let row = state.row(index);
            state.rows.remove(index);
            (row, state.bump())
        };
        self.publish(revision, ListChangeKind::Removed(row.clone()));
        Ok(row)
    }

    /// Replace a row value keeping identity and position; always emits Updated.
    pub fn set(&self, handle: ListRowHandle, value: T) -> Result<(), ListSetError<T>> {
        let (before, after, revision) = {
            let mut state = self.inner.state.borrow_mut();
            let index = match state.locate(handle) {
                Ok(index) => index,
                Err(error) => return Err(ListSetError { error, value }),
            };
            let before = state.row(index);
            state.rows[index].1 = Rc::new(value);
            (before, state.row(index), state.bump())
        };
        self.publish(revision, ListChangeKind::Updated { before, after });
        Ok(())
    }

    /// Move a row to a final index below len; moving to its current index is a no-op.
    pub fn move_row(&self, handle: ListRowHandle, to: usize) -> Result<(), ListModelError> {
        let (from, revision) = {
            let mut state = self.inner.state.borrow_mut();
            let from = state.locate(handle)?;
            if to >= state.rows.len() {
                return Err(ListModelError::IndexOutOfBounds);
            }
            if from == to {
                return Ok(());
            }
            let row = state.rows.remove(from);
            state.rows.insert(to, row);
            (from, state.bump())
        };
        self.publish(revision, ListChangeKind::Moved { handle, from, to });
        Ok(())
    }

    fn move_relative(
        &self,
        handle: ListRowHandle,
        sibling: Option<ListRowHandle>,
        after: bool,
    ) -> Result<(), ListModelError> {
        let to = {
            let state = self.inner.state.borrow();
            let from = state.locate(handle)?;
            match sibling {
                Some(sibling) => {
                    let sibling_index = state.locate(sibling)?;
                    if from == sibling_index {
                        return Ok(());
                    }
                    sibling_index - usize::from(from < sibling_index) + usize::from(after)
                }
                None if after => 0,
                None => state.rows.len() - 1,
            }
        };
        self.move_row(handle, to)
    }

    /// Move before a sibling; None moves to the end.
    pub fn move_before(
        &self,
        handle: ListRowHandle,
        sibling: Option<ListRowHandle>,
    ) -> Result<(), ListModelError> {
        self.move_relative(handle, sibling, false)
    }

    /// Move after a sibling; None moves to the beginning.
    pub fn move_after(
        &self,
        handle: ListRowHandle,
        sibling: Option<ListRowHandle>,
    ) -> Result<(), ListModelError> {
        self.move_relative(handle, sibling, true)
    }

    /// Swap two rows as one Reordered event.
    pub fn swap(&self, first: ListRowHandle, second: ListRowHandle) -> Result<(), ListModelError> {
        let positions = {
            let state = self.inner.state.borrow();
            let first = state.locate(first)?;
            let second = state.locate(second)?;
            let mut positions: Vec<usize> = (0..state.rows.len()).collect();
            positions.swap(first, second);
            positions
        };
        self.reorder(&positions)
    }

    /// Reorder by a complete permutation (old_positions[new_index] is the previous index).
    /// It is validated before any change; an identity permutation emits nothing.
    pub fn reorder(&self, old_positions: &[usize]) -> Result<(), ListModelError> {
        let (order, revision) = {
            let mut state = self.inner.state.borrow_mut();
            let count = state.rows.len();
            if old_positions.len() != count {
                return Err(ListModelError::InvalidPermutation);
            }
            if old_positions
                .iter()
                .enumerate()
                .all(|(new, old)| new == *old)
            {
                return Ok(());
            }
            let mut seen = vec![false; count];
            for &old in old_positions {
                if old >= count || seen[old] {
                    return Err(ListModelError::InvalidPermutation);
                }
                seen[old] = true;
            }
            state.rows = old_positions
                .iter()
                .map(|&old| state.rows[old].clone())
                .collect();
            let order = (0..count).map(|index| state.handle(index)).collect();
            (order, state.bump())
        };
        let old_positions = old_positions.to_vec();
        self.publish(
            revision,
            ListChangeKind::Reordered {
                order,
                old_positions,
            },
        );
        Ok(())
    }

    /// Observe committed row operations in connection order. Capture WeakListModel to avoid
    /// cycles.
    pub fn connect_changed(&self, callback: impl Fn(&ListChange<T>) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }
}

/// Row reference owning its whole model; it follows the stable row through insertion, moves
/// and reorders, and has no path once the row is removed (later rows never revive it).
pub struct ListRowReference<T> {
    model: ListModel<T>,
    handle: ListRowHandle,
}

impl<T> ListRowReference<T> {
    /// Reference the row currently at a depth-one path of model.
    pub fn new(model: &ListModel<T>, path: &TreePath) -> Result<Self, ListModelError> {
        Self::from_handle(model, model.handle_for_path(path)?)
    }

    /// Reference a live row of model; foreign and removed handles reject.
    pub fn from_handle(
        model: &ListModel<T>,
        handle: ListRowHandle,
    ) -> Result<Self, ListModelError> {
        model.inner.state.borrow().locate(handle)?;
        Ok(Self {
            model: model.clone(),
            handle,
        })
    }

    pub fn handle(&self) -> ListRowHandle {
        self.handle
    }

    pub fn model(&self) -> &ListModel<T> {
        &self.model
    }

    pub fn valid(&self) -> bool {
        self.path().is_some()
    }

    /// Current position of the referenced row, or None after its removal.
    pub fn path(&self) -> Option<TreePath> {
        self.model.path(self.handle).ok()
    }

    pub fn get(&self) -> Result<ListRowSnapshot<T>, ListModelError> {
        self.model.get(self.handle)
    }

    /// A new reference to the same live row; None once the row is removed.
    pub fn copy(&self) -> Option<Self> {
        Self::from_handle(&self.model, self.handle).ok()
    }
}
