//! Module: hex_toolkit::list_selection
//! Purpose: Own stable-handle flat-list selection policy and committed change events.
//! Created: 2026-10-05
//! Architecture: ListModel rows and weak model forwarding drive stable-handle selection;
//! Signal publishes owned events. Native TreeSelection/view/input dispatch is absent.

use crate::list_model::{ListModel, ListModelError, ListRowHandle, ListRowSnapshot};
use crate::signal::{HandlerId, Signal};
use std::cell::RefCell;
use std::collections::BTreeSet;
use std::rc::{Rc, Weak};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListSelectionMode {
    None,
    /// At most one row may be selected; empty selection is allowed.
    Single,
    /// Exactly one row is selected whenever the model is nonempty; the first row is the
    /// fallback when no selected row survives.
    Browse,
    Multiple,
}

/// Reason for a committed event. Model changes always emit so selected values and
/// positions stay current even when membership is unchanged.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListSelectionChangeKind {
    SelectionChanged,
    ModeChanged,
    ModelChanged,
    ModelReplaced,
}

/// Selection event: previously selected handles (possibly stale) and the selected rows in
/// current positional order.
#[derive(Debug)]
pub struct ListSelectionChange<T> {
    pub kind: ListSelectionChangeKind,
    pub before: Vec<ListRowHandle>,
    pub rows: Vec<ListRowSnapshot<T>>,
}

impl<T> Clone for ListSelectionChange<T> {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            before: self.before.clone(),
            rows: self.rows.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ListSelectionError {
    Model(ListModelError),
    SelectionDisabled,
    /// Range selection and select_all require Multiple mode.
    MultipleRequired,
}

impl From<ListModelError> for ListSelectionError {
    fn from(error: ListModelError) -> Self {
        Self::Model(error)
    }
}

struct State<T> {
    model: ListModel<T>,
    source_handler: Option<HandlerId>,
    mode: ListSelectionMode,
    selected: BTreeSet<ListRowHandle>,
    order: Vec<ListRowHandle>,
}

struct Inner<T> {
    state: RefCell<State<T>>,
    changed: Signal<ListSelectionChange<T>>,
}

impl<T> Drop for Inner<T> {
    fn drop(&mut self) {
        let state = self.state.get_mut();
        if let Some(handler) = state.source_handler.take() {
            state.model.disconnect_changed(handler);
        }
    }
}

/// Filter rows to the effective selection for mode, rewriting selected to match.
fn normalize<T>(
    rows: Vec<ListRowSnapshot<T>>,
    mode: ListSelectionMode,
    selected: &mut BTreeSet<ListRowHandle>,
) -> Vec<ListRowSnapshot<T>> {
    let fallback = if mode == ListSelectionMode::Browse {
        rows.first().cloned()
    } else {
        None
    };
    let mut result = Vec::new();
    for row in rows {
        let accepted = selected.contains(&row.handle)
            && match mode {
                ListSelectionMode::None => false,
                ListSelectionMode::Single | ListSelectionMode::Browse => result.is_empty(),
                ListSelectionMode::Multiple => true,
            };
        if accepted {
            result.push(row);
        }
    }
    if result.is_empty() {
        result.extend(fallback);
    }
    *selected = result.iter().map(|row| row.handle).collect();
    result
}

/// Selection over one ListModel; handles survive reorder and normalization drops removed rows.
/// Callbacks run outside state borrows.
pub struct ListSelection<T> {
    inner: Rc<Inner<T>>,
}

impl<T> Clone for ListSelection<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

pub struct WeakListSelection<T> {
    inner: Weak<Inner<T>>,
}

impl<T> Clone for WeakListSelection<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T> WeakListSelection<T> {
    pub fn upgrade(&self) -> Option<ListSelection<T>> {
        self.inner.upgrade().map(|inner| ListSelection { inner })
    }
}

impl<T: 'static> ListSelection<T> {
    /// Attach a model without emitting: Browse selects the first row, other modes start empty.
    pub fn new(model: ListModel<T>, mode: ListSelectionMode) -> Self {
        let mut selected = BTreeSet::new();
        let order = normalize(model.rows(), mode, &mut selected)
            .iter()
            .map(|row| row.handle)
            .collect();
        let selection = Self {
            inner: Rc::new(Inner {
                state: RefCell::new(State {
                    model,
                    source_handler: None,
                    mode,
                    selected,
                    order,
                }),
                changed: Signal::new(),
            }),
        };
        selection.attach_source();
        selection
    }

    fn attach_source(&self) {
        let weak = Rc::downgrade(&self.inner);
        let handler = self.model().connect_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                let selection = Self { inner };
                let mode = selection.mode();
                selection.update(mode, |_| {}, ListSelectionChangeKind::ModelChanged, true);
            }
        });
        self.inner.state.borrow_mut().source_handler = Some(handler);
    }

    /// Apply edit and mode to the current membership, normalize against current rows and
    /// emit when forced or when mode or selected order changed.
    fn update(
        &self,
        mode: ListSelectionMode,
        edit: impl FnOnce(&mut BTreeSet<ListRowHandle>),
        kind: ListSelectionChangeKind,
        force: bool,
    ) {
        let (before, rows) = {
            let mut state = self.inner.state.borrow_mut();
            let mut selected = std::mem::take(&mut state.selected);
            edit(&mut selected);
            let rows = normalize(state.model.rows(), mode, &mut selected);
            let order: Vec<_> = rows.iter().map(|row| row.handle).collect();
            let changed = state.mode != mode || state.order != order;
            state.selected = selected;
            state.mode = mode;
            let before = std::mem::replace(&mut state.order, order);
            if !force && !changed {
                return;
            }
            (before, rows)
        };
        self.inner
            .changed
            .emit(&ListSelectionChange { kind, before, rows });
    }

    pub fn model(&self) -> ListModel<T> {
        self.inner.state.borrow().model.clone()
    }

    /// Replace the model keeping only selected handles present in it (Browse then selects
    /// the first row); always emits ModelReplaced.
    pub fn set_model(&self, model: ListModel<T>) {
        let (old_model, old_handler) = {
            let mut state = self.inner.state.borrow_mut();
            let old_model = std::mem::replace(&mut state.model, model);
            (old_model, state.source_handler.take())
        };
        if let Some(handler) = old_handler {
            old_model.disconnect_changed(handler);
        }
        drop(old_model);
        self.attach_source();
        let mode = self.mode();
        self.update(mode, |_| {}, ListSelectionChangeKind::ModelReplaced, true);
    }

    /// Selected rows in current positional order, applying Browse fallback even before the
    /// model observer has run.
    pub fn selected_rows(&self) -> Vec<ListRowSnapshot<T>> {
        let state = self.inner.state.borrow();
        let mut selected = state.selected.clone();
        normalize(state.model.rows(), state.mode, &mut selected)
    }

    pub fn is_selected(&self, handle: ListRowHandle) -> Result<bool, ListSelectionError> {
        self.model().get(handle)?;
        Ok(self.selected_rows().iter().any(|row| row.handle == handle))
    }

    pub fn mode(&self) -> ListSelectionMode {
        self.inner.state.borrow().mode
    }

    /// Single/Browse keep the first selected row; Browse falls back to the first row and None
    /// clears membership.
    pub fn set_mode(&self, mode: ListSelectionMode) {
        self.update(mode, |_| {}, ListSelectionChangeKind::ModeChanged, false);
    }

    fn change(&self, edit: impl FnOnce(&mut BTreeSet<ListRowHandle>)) {
        let mode = self.mode();
        self.update(mode, edit, ListSelectionChangeKind::SelectionChanged, false);
    }

    /// Single/Browse replace membership; Multiple adds the row. None rejects selection.
    pub fn select(&self, handle: ListRowHandle) -> Result<(), ListSelectionError> {
        self.model().get(handle)?;
        let mode = self.mode();
        if mode == ListSelectionMode::None {
            return Err(ListSelectionError::SelectionDisabled);
        }
        self.change(|selected| {
            if mode != ListSelectionMode::Multiple {
                selected.clear();
            }
            selected.insert(handle);
        });
        Ok(())
    }

    /// Browse keeps a selected row, so unselecting its only row can be a no-op.
    pub fn unselect(&self, handle: ListRowHandle) -> Result<(), ListSelectionError> {
        self.model().get(handle)?;
        self.change(|selected| {
            selected.remove(&handle);
        });
        Ok(())
    }

    /// Handles of the inclusive positional interval between two rows, in either order.
    fn range(
        &self,
        first: ListRowHandle,
        last: ListRowHandle,
    ) -> Result<Vec<ListRowHandle>, ListSelectionError> {
        let model = self.model();
        let first = model.get(first)?.index;
        let last = model.get(last)?.index;
        let rows = model.rows();
        Ok(rows[first.min(last)..=first.max(last)]
            .iter()
            .map(|row| row.handle)
            .collect())
    }

    /// Select an inclusive interval; Multiple mode is required.
    pub fn select_range(
        &self,
        first: ListRowHandle,
        last: ListRowHandle,
    ) -> Result<(), ListSelectionError> {
        let range = self.range(first, last)?;
        if self.mode() != ListSelectionMode::Multiple {
            return Err(ListSelectionError::MultipleRequired);
        }
        self.change(|selected| selected.extend(range));
        Ok(())
    }

    /// Unselect an inclusive interval in any mode; Browse still keeps one row.
    pub fn unselect_range(
        &self,
        first: ListRowHandle,
        last: ListRowHandle,
    ) -> Result<(), ListSelectionError> {
        let range = self.range(first, last)?;
        self.change(|selected| {
            for handle in &range {
                selected.remove(handle);
            }
        });
        Ok(())
    }

    pub fn select_all(&self) -> Result<(), ListSelectionError> {
        if self.mode() != ListSelectionMode::Multiple {
            return Err(ListSelectionError::MultipleRequired);
        }
        let rows = self.model().rows();
        self.change(|selected| selected.extend(rows.iter().map(|row| row.handle)));
        Ok(())
    }

    /// Browse selects the first row instead of allowing an empty selection.
    pub fn unselect_all(&self) {
        self.change(BTreeSet::clear);
    }

    pub fn downgrade(&self) -> WeakListSelection<T> {
        WeakListSelection {
            inner: Rc::downgrade(&self.inner),
        }
    }

    /// Capture a weak selection handle in the callback for reentry.
    pub fn connect_changed(
        &self,
        callback: impl Fn(&ListSelectionChange<T>) + 'static,
    ) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }
}
