//! Module: hex_toolkit::combo_box
//! Purpose: Own typed and column-backed combo selection, optional Entry and button/cell bodies.
//! Created: 2026-10-05
//! Architecture: ListModel owns values, private ListSelection owns active rows, and Entry
//! optionally owns text under an exact concrete parent claim; weak forwarding publishes
//! committed changes. ColumnModel-backed ComboBox adds Button/CellView bodies and owned Menu
//! trees opened through the Menu's popup toplevel (or an explicit WindowNative binding);
//! ComboBoxText is a ComboBox over a two-string list store; tearoff shares Menu's session.

use crate::cell_area::{CellArea, CellAreaApply, CellView};
use crate::cell_renderer::{CellAttribute, CellLayout, CellRendererError, CellRendererText};
use crate::column_store::{
    ColumnIter, ColumnListStore, ColumnModel, ColumnSignalKind, ColumnStoreError, ColumnType,
    ColumnValue,
};
use crate::entry::{Entry, EntryError};
use crate::identity::OwnerId;
use crate::list_model::{ListModel, ListModelError, ListRowHandle, ListRowSnapshot};
use crate::list_selection::{
    ListSelection, ListSelectionChangeKind, ListSelectionError, ListSelectionMode,
};
use crate::menu::{Menu, MenuEnvironment, MenuItem, MenuNativePopup};
use crate::range::RangeAction;
use crate::signal::{HandlerId, Signal};
use crate::tree_path::{TreePath, TreePathError};
use crate::widget::{Button, WidgetChange, WidgetError, WidgetState};
use crate::widget_object::{OwnedWidget, WidgetObject, collect_show_all_children};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

// gtk_combo_box_menu_popup starts the active-row overlay two pixels above the bin child.
const COMBO_MENU_ANCHOR_DY: i32 = -2;

/// Explicit active-row fallback policy, separate from native GtkComboBox behavior.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComboRemovalPolicy {
    /// Single selection permits no active row. Removing the active row clears it.
    Clear,
    /// Browse selection preserves a valid active row; when none survives, the first
    /// current row becomes active. Explicit clearing also falls back while nonempty.
    FirstAvailable,
}

impl ComboRemovalPolicy {
    fn selection_mode(self) -> ListSelectionMode {
        match self {
            Self::Clear => ListSelectionMode::Single,
            Self::FirstAvailable => ListSelectionMode::Browse,
        }
    }
}

/// Committed combo change classification; activation is a separate explicit signal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComboBoxChangeKind {
    ActiveChanged,
    /// The attached model refreshed active values/positions or removed a selection.
    ModelChanged,
    ModelReplaced,
    RemovalPolicyChanged,
    /// Optional Entry committed a text difference; active membership is independent.
    EntryTextChanged,
}

/// A committed change and the active row at delivery time.
#[derive(Debug)]
pub struct ComboBoxChange<T> {
    pub kind: ComboBoxChangeKind,
    pub active: Option<ListRowSnapshot<T>>,
}

impl<T> Clone for ComboBoxChange<T> {
    fn clone(&self) -> Self {
        Self {
            kind: self.kind,
            active: self.active.clone(),
        }
    }
}

/// Local eligibility, source-model, selection or Entry failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComboBoxError {
    Widget(WidgetError),
    Model(ListModelError),
    Selection(ListSelectionError),
    Entry(EntryError),
    Path(TreePathError),
}

impl From<ListModelError> for ComboBoxError {
    fn from(error: ListModelError) -> Self {
        Self::Model(error)
    }
}

impl From<ListSelectionError> for ComboBoxError {
    fn from(error: ListSelectionError) -> Self {
        Self::Selection(error)
    }
}

struct Inner<T: 'static> {
    owner: OwnerId,
    widget: WidgetState,
    selection: ListSelection<T>,
    entry: Option<Entry>,
    changed: Signal<ComboBoxChange<T>>,
    activated: Signal<Option<ListRowSnapshot<T>>>,
    source_error: Cell<Option<ComboBoxError>>,
}

impl<T: 'static> Drop for Inner<T> {
    fn drop(&mut self) {
        if let Some(entry) = &self.entry {
            entry.widget().release_container_parent(self.owner);
        }
    }
}

/// Shared typed combo with at-most-one selection and optional owned Entry; model edits bypass
/// user eligibility. Capture weak handles; no native window.
pub struct ComboBoxModel<T: 'static> {
    inner: Rc<Inner<T>>,
}

impl<T: 'static> Clone for ComboBoxModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: 'static> WidgetObject for ComboBoxModel<T> {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        // GTK3.24.52 gtkcombobox.c public forall exposes the bin child only.
        match &self.inner.entry {
            Some(entry) => {
                collect_show_all_children(std::iter::once(&OwnedWidget::new(entry.clone())))
            }
            None => Ok(Vec::new()),
        }
    }
}

/// Non-owning combo handle, without requiring T to implement Clone.
pub struct WeakComboBoxModel<T: 'static> {
    inner: Weak<Inner<T>>,
}

impl<T: 'static> Clone for WeakComboBoxModel<T> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

impl<T: 'static> WeakComboBoxModel<T> {
    pub fn upgrade(&self) -> Option<ComboBoxModel<T>> {
        self.inner.upgrade().map(|inner| ComboBoxModel { inner })
    }
}

impl<T: 'static> ComboBoxModel<T> {
    /// Construct hidden, sensitive, live combo state with Clear policy and no active
    /// row, even if the model is nonempty. Construction emits no combo callbacks.
    pub fn new(model: ListModel<T>) -> Result<Self, ComboBoxError> {
        Self::construct(model, None)
    }

    /// Adopt an unparented live Entry keeping its text and flags; parented or destroyed
    /// entries are rejected. Drop releases only this claim.
    pub fn new_with_entry(model: ListModel<T>, entry: Entry) -> Result<Self, ComboBoxError> {
        Self::construct(model, Some(entry))
    }

    fn construct(model: ListModel<T>, entry: Option<Entry>) -> Result<Self, ComboBoxError> {
        let combo = Self {
            inner: Rc::new(Inner {
                owner: OwnerId::new(),
                widget: WidgetState::new_builtin("GtkComboBox", "combobox"),
                selection: ListSelection::new(model, ListSelectionMode::Single),
                entry,
                changed: Signal::new(),
                activated: Signal::new(),
                source_error: Cell::new(None),
            }),
        };
        let body_source = combo.downgrade();
        combo
            .widget()
            .set_owned_body_capture(move || body_source.upgrade().map(OwnedWidget::new))
            .expect("fresh model combo body capture");
        if let Some(entry) = &combo.inner.entry {
            let transition = entry
                .widget()
                .prepare_parent_transition(Some(&combo.inner.widget))
                .map_err(ComboBoxError::Widget)?;
            entry
                .widget()
                .claim_container_parent(combo.inner.owner, &combo.inner.widget)
                .map_err(ComboBoxError::Widget)?;
            transition
                .publish_now()
                .map_err(|error| ComboBoxError::Widget(error.into_widget_error()))?;
        }
        combo.attach_observers();
        Ok(combo)
    }

    fn attach_observers(&self) {
        // Dispose destroys the handlers, so their captures are released with the combo.
        let weak = self.downgrade();
        let _ = self.inner.widget.connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(combo)) = (change, weak.upgrade()) {
                combo.inner.changed.disconnect_all();
                combo.inner.activated.disconnect_all();
            }
        });
        let weak = self.downgrade();
        self.inner.selection.connect_changed(move |change| {
            let Some(combo) = weak.upgrade() else {
                return;
            };
            if combo.inner.widget.is_destroyed() {
                return;
            }
            let kind = match change.kind {
                ListSelectionChangeKind::SelectionChanged => ComboBoxChangeKind::ActiveChanged,
                ListSelectionChangeKind::ModeChanged => ComboBoxChangeKind::RemovalPolicyChanged,
                ListSelectionChangeKind::ModelChanged => ComboBoxChangeKind::ModelChanged,
                ListSelectionChangeKind::ModelReplaced => ComboBoxChangeKind::ModelReplaced,
            };
            let active = change.rows.first().cloned();
            combo.inner.changed.emit(&ComboBoxChange { kind, active });
        });
        let Some(entry) = &self.inner.entry else {
            return;
        };
        let weak = self.downgrade();
        entry.editable().connect_text_changed(move |_| {
            let Some(combo) = weak.upgrade() else {
                return;
            };
            if combo.inner.widget.is_destroyed() {
                return;
            }
            let active = combo.active_row();
            let kind = ComboBoxChangeKind::EntryTextChanged;
            combo.inner.changed.emit(&ComboBoxChange { kind, active });
        });
        let weak = self.downgrade();
        entry.connect_activate(move |_| {
            if let Some(combo) = weak.upgrade() {
                let result = combo.forward_activation();
                combo.record(result);
            }
        });
    }

    fn record(&self, result: Result<(), ComboBoxError>) {
        if let Err(error) = result {
            self.inner.source_error.set(Some(error));
        }
    }

    // A forwarded Entry activation needs both the combo and the Entry to be interactive.
    fn forward_activation(&self) -> Result<(), ComboBoxError> {
        self.ensure_interactive()?;
        if let Some(entry) = &self.inner.entry {
            entry
                .widget()
                .ensure_interactive()
                .map_err(|error| ComboBoxError::Entry(EntryError::Widget(error)))?;
        }
        self.inner.activated.emit(&self.active_row());
        Ok(())
    }

    fn ensure_interactive(&self) -> Result<(), ComboBoxError> {
        self.inner
            .widget
            .ensure_interactive()
            .map_err(ComboBoxError::Widget)
    }

    // Terminal destroy: a destroyed combo keeps its active row and refuses every write.
    fn ensure_live(&self) -> Result<(), ComboBoxError> {
        self.inner
            .widget
            .ensure_live()
            .map_err(ComboBoxError::Widget)
    }

    pub fn widget(&self) -> WidgetState {
        self.inner.widget.clone()
    }

    pub fn model(&self) -> ListModel<T> {
        self.inner.selection.model()
    }

    pub fn entry(&self) -> Option<Entry> {
        self.inner.entry.clone()
    }

    pub fn selected_rows(&self) -> Vec<ListRowSnapshot<T>> {
        self.inner.selection.selected_rows()
    }

    /// Return owned current model row snapshots without cloning caller T values.
    pub fn model_rows(&self) -> Vec<ListRowSnapshot<T>> {
        self.model().rows()
    }

    /// The active row with its current index and shared value, if any.
    pub fn active_row(&self) -> Option<ListRowSnapshot<T>> {
        self.selected_rows().into_iter().next()
    }

    pub fn active_handle(&self) -> Option<ListRowHandle> {
        self.active_row().map(|row| row.handle)
    }

    /// Return current positional active index; stable handles preserve identity through reorder.
    pub fn active_index(&self) -> Option<usize> {
        self.active_row().map(|row| row.index)
    }

    pub fn active_path(&self) -> Result<Option<TreePath>, ComboBoxError> {
        self.active_row()
            .map(|row| row.path().map_err(ComboBoxError::Path))
            .transpose()
    }

    /// Select a stable handle or clear via None; under FirstAvailable clearing picks the first
    /// row. Foreign/stale handles are rejected by the ListModel without partial mutation.
    pub fn set_active_handle(&self, handle: Option<ListRowHandle>) -> Result<(), ComboBoxError> {
        self.ensure_live()?;
        match handle {
            Some(handle) => self.inner.selection.select(handle)?,
            None => self.inner.selection.unselect_all(),
        }
        Ok(())
    }

    /// Select the row currently at index, or clear via None; indices are not row IDs.
    pub fn set_active_index(&self, index: Option<usize>) -> Result<(), ComboBoxError> {
        self.ensure_live()?;
        let handle = index
            .map(|index| self.model().handle_at(index))
            .transpose()?;
        self.set_active_handle(handle)
    }

    pub fn set_active_path(&self, path: Option<&TreePath>) -> Result<(), ComboBoxError> {
        self.ensure_live()?;
        let handle = path
            .map(|path| self.model().handle_for_path(path))
            .transpose()?;
        self.set_active_handle(handle)
    }

    /// Replace the source; old handles clear and fallback follows policy. The Entry is retained.
    pub fn set_model(&self, model: ListModel<T>) -> Result<(), ComboBoxError> {
        self.ensure_live()?;
        self.inner.selection.set_model(model);
        Ok(())
    }

    pub fn removal_policy(&self) -> ComboRemovalPolicy {
        if self.inner.selection.mode() == ListSelectionMode::Browse {
            ComboRemovalPolicy::FirstAvailable
        } else {
            ComboRemovalPolicy::Clear
        }
    }

    /// FirstAvailable picks the first row only when no active row survives; switching to
    /// Clear retains a current active row.
    pub fn set_removal_policy(&self, policy: ComboRemovalPolicy) -> Result<(), ComboBoxError> {
        self.ensure_live()?;
        self.inner.selection.set_mode(policy.selection_mode());
        Ok(())
    }

    /// Apply an explicit eligible user row choice. There is no native popup, key map,
    /// list hit testing or automatic Entry text replacement attached to this call.
    pub fn select_user(&self, handle: ListRowHandle) -> Result<(), ComboBoxError> {
        self.ensure_interactive()?;
        self.set_active_handle(Some(handle))
    }

    /// Emit an eligible combo activation even if no row is active; does not activate the Entry.
    pub fn activate(&self) -> Result<(), ComboBoxError> {
        self.ensure_interactive()?;
        self.inner.activated.emit(&self.active_row());
        Ok(())
    }

    pub fn downgrade(&self) -> WeakComboBoxModel<T> {
        WeakComboBoxModel {
            inner: Rc::downgrade(&self.inner),
        }
    }

    pub fn connect_changed(&self, callback: impl Fn(&ComboBoxChange<T>) + 'static) -> HandlerId {
        self.inner.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, id: HandlerId) -> bool {
        self.inner.changed.disconnect(id)
    }

    /// Observe explicit combo activation or an eligible forwarded Entry activation.
    pub fn connect_activate(
        &self,
        callback: impl Fn(&Option<ListRowSnapshot<T>>) + 'static,
    ) -> HandlerId {
        self.inner.activated.connect(callback)
    }

    pub fn disconnect_activate(&self, id: HandlerId) -> bool {
        self.inner.activated.disconnect(id)
    }

    /// Take the last Entry activation forwarding error.
    pub fn take_source_error(&self) -> Option<ComboBoxError> {
        self.inner.source_error.take()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComboTextRow {
    pub id: Option<String>,
    pub text: String,
}

#[derive(Debug)]
pub enum ComboTextError {
    Combo(ColumnComboError),
    Model(ColumnStoreError),
    Cell(CellRendererError),
    /// The combo's model was replaced by one that is not this text combo's list store.
    ForeignModel,
    InvalidString,
}

impl std::fmt::Display for ComboTextError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "combo box text: {self:?}")
    }
}

impl std::error::Error for ComboTextError {}

impl From<ColumnComboError> for ComboTextError {
    fn from(error: ColumnComboError) -> Self {
        Self::Combo(error)
    }
}

impl From<ColumnStoreError> for ComboTextError {
    fn from(error: ColumnStoreError) -> Self {
        Self::Model(error)
    }
}

impl From<CellRendererError> for ComboTextError {
    fn from(error: CellRendererError) -> Self {
        Self::Cell(error)
    }
}

const COMBO_TEXT_COLUMN: usize = 0;
const COMBO_TEXT_ID_COLUMN: usize = 1;

/// GtkComboBoxText: a column ComboBox over a (text, id) string list store, entry text column 0,
/// id column 1 and, without an entry, a column-0 text cell; the popup is the ComboBox Menu.
#[derive(Clone)]
pub struct ComboBoxText {
    combo: ComboBox,
}

impl WidgetObject for ComboBoxText {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn parent_instance(&self) -> Option<OwnedWidget> {
        Some(OwnedWidget::new(self.combo.clone()))
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.combo.show_all_children()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        self.combo.forall_children()
    }
}

impl ComboBoxText {
    pub fn new() -> Result<Self, ComboTextError> {
        Self::construct(false)
    }

    pub fn new_with_entry() -> Result<Self, ComboTextError> {
        Self::construct(true)
    }

    // gtk_combo_box_text_init sets the store; constructed sets the columns and the text cell.
    fn construct(with_entry: bool) -> Result<Self, ComboTextError> {
        let store = ColumnListStore::new(&[ColumnType::String, ColumnType::String])?;
        let model = store.model().clone();
        let combo = if with_entry {
            ComboBox::new_with_model_and_entry(model)?
        } else {
            ComboBox::new_with_model(model)?
        };
        combo
            .widget()
            .set_constructed_type("GtkComboBoxText", "combobox");
        combo.set_entry_text_column(Some(COMBO_TEXT_COLUMN))?;
        combo.set_id_column(Some(COMBO_TEXT_ID_COLUMN))?;
        if !with_entry {
            // The closed selector is a button. Keep its caption centered in the
            // full button, balancing the trailing arrow with the same leading inset.
            let cell = combo.text_renderer();
            cell.renderer().set_alignment(0.5, 0.5)?;
            if let Some(view) = &combo.0.cell_view {
                view.widget().set_margin_start(crate::misc::MIN_ARROW_SIZE as i16)
                    .map_err(ColumnComboError::Layout)?;
            }
            let layout = combo.cell_layout();
            layout.pack_start(&cell.renderer(), true)?;
            layout.add_attribute(&cell.renderer(), "text", COMBO_TEXT_COLUMN)?;
        }
        Ok(Self { combo })
    }

    pub fn combo_box(&self) -> ComboBox {
        self.combo.clone()
    }

    pub fn widget(&self) -> WidgetState {
        self.combo.widget()
    }

    pub fn entry(&self) -> Option<Entry> {
        self.combo.entry()
    }

    pub fn active(&self) -> Option<usize> {
        self.combo.get_active().ok().flatten()
    }

    pub fn set_active(&self, position: Option<usize>) -> Result<(), ComboTextError> {
        Ok(self.combo.set_active(position)?)
    }

    pub fn get_active_id(&self) -> Option<String> {
        self.combo.get_active_id().ok().flatten()
    }

    pub fn set_active_id(&self, id: Option<&str>) -> Result<bool, ComboTextError> {
        Ok(self.combo.set_active_id(id)?)
    }

    /// The entry text with an entry, else the active row's text column.
    pub fn get_active_text(&self) -> Result<Option<String>, ComboTextError> {
        // A destroyed combo has dropped its entry child: no text, as gtk_bin_get_child gives none.
        if self.widget().is_destroyed() {
            return Ok(None);
        }
        if let Some(entry) = self.entry() {
            let text = entry.get_text().map_err(ColumnComboError::Entry)?;
            return Ok(Some(text));
        }
        let Some(iter) = self.combo.get_active_iter() else {
            return Ok(None);
        };
        let column = self
            .combo
            .get_entry_text_column()
            .unwrap_or(COMBO_TEXT_COLUMN);
        let store = self.current_store()?;
        match store.get_value(&iter, column)? {
            ColumnValue::String(text) => Ok(text),
            _ => Err(ComboTextError::Model(ColumnStoreError::InvalidColumn)),
        }
    }

    // The list store the combo shows now, its own or one set later: GTK requires only that
    // the model is a list store (gtk_combo_box_text_insert's GTK_IS_LIST_STORE).
    fn current_store(&self) -> Result<ColumnListStore, ComboTextError> {
        self.combo
            .get_model()
            .as_ref()
            .and_then(ColumnListStore::from_model)
            .ok_or(ComboTextError::ForeignModel)
    }

    /// gtk_combo_box_text_insert: negative positions append; the text goes to the entry text
    /// column (column 0 when unset without an entry) and an id to the id column.
    pub fn insert(
        &self,
        position: i32,
        id: Option<&str>,
        text: &str,
    ) -> Result<(), ComboTextError> {
        let checked = |text: &str| {
            if text.contains('\0') {
                Err(ComboTextError::InvalidString)
            } else {
                Ok(text.to_owned())
            }
        };
        let text = checked(text)?;
        let id = id.map(checked).transpose()?;
        let store = self.current_store()?;
        let text_column = match self.combo.get_entry_text_column() {
            Some(column) => column,
            None if self.combo.get_has_entry() => {
                return Err(ComboTextError::Combo(ColumnComboError::InvalidColumn));
            }
            None => COMBO_TEXT_COLUMN,
        };
        let mut values = vec![(text_column, ColumnValue::String(Some(text)))];
        if let Some(id) = id {
            let id_column = self
                .combo
                .get_id_column()
                .ok_or(ComboTextError::Combo(ColumnComboError::InvalidColumn))?;
            values.push((id_column, ColumnValue::String(Some(id))));
        }
        let iter = if position < 0 {
            store.append()?
        } else {
            store.insert(position)?
        };
        for (column, value) in values {
            store.set_value(&iter, column, value)?;
        }
        Ok(())
    }

    pub fn insert_text(&self, position: i32, text: &str) -> Result<(), ComboTextError> {
        self.insert(position, None, text)
    }

    pub fn append(&self, id: Option<&str>, text: &str) -> Result<(), ComboTextError> {
        self.insert(-1, id, text)
    }

    pub fn append_text(&self, text: &str) -> Result<(), ComboTextError> {
        self.append(None, text)
    }

    pub fn prepend(&self, id: Option<&str>, text: &str) -> Result<(), ComboTextError> {
        self.insert(0, id, text)
    }

    pub fn prepend_text(&self, text: &str) -> Result<(), ComboTextError> {
        self.prepend(None, text)
    }

    /// Removes the row at position; false when there is none.
    pub fn remove(&self, position: i32) -> Result<bool, ComboTextError> {
        let store = self.current_store()?;
        let Ok(index) = usize::try_from(position) else {
            return Ok(false);
        };
        let mut iter = ColumnIter::invalid();
        if !store.iter_nth_child(&mut iter, None, index)? {
            return Ok(false);
        }
        store.remove(&mut iter)?;
        Ok(true)
    }

    /// gtk_combo_box_text_remove_all: clears the list store; a foreign model is left alone.
    pub fn remove_all(&self) {
        if let Ok(store) = self.current_store() {
            let _ = store.clear();
        }
    }

    /// The GtkComboBox changed signal.
    pub fn connect_changed(&self, callback: impl Fn(&ComboBox) + 'static) -> HandlerId {
        self.combo.connect_changed(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.combo.disconnect_changed(handler)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComboButtonSensitivity {
    Auto,
    On,
    Off,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ComboProperty {
    PopupFixedWidth,
    CellArea,
    PopupShown,
    WrapWidth,
    RowSpanColumn,
    ColumnSpanColumn,
    AddTearoffs,
    TearoffTitle,
}

impl ComboProperty {
    /// The GObject property name its notify carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::PopupFixedWidth => "popup-fixed-width",
            Self::CellArea => "cell-area",
            Self::PopupShown => "popup-shown",
            Self::WrapWidth => "wrap-width",
            Self::RowSpanColumn => "row-span-column",
            Self::ColumnSpanColumn => "column-span-column",
            Self::AddTearoffs => "add-tearoffs",
            Self::TearoffTitle => "tearoff-title",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ComboPropertyValue {
    Bool(bool),
    CellArea(Option<CellArea>),
    Number(usize),
    Column(Option<usize>),
    Text(Option<String>),
}

pub type ComboCellArea = crate::cell_area::CellAreaSource;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComboPropertyNotification {
    pub property: ComboProperty,
    pub value: ComboPropertyValue,
}

#[derive(Debug)]
pub enum ColumnComboError {
    Model(ColumnStoreError),
    Entry(EntryError),
    Widget(WidgetError),
    Cell(CellRendererError),
    Area(crate::cell_area::CellAreaError),
    Bell(crate::widget::WidgetBellError),
    InvalidColumn,
    ConstructOnlyProperty(ComboProperty),
    InvalidPropertyValue(ComboProperty),
    ReadOnlyProperty(ComboProperty),
    InvalidText,
    MissingModel,
    InvalidIter,
    Separator,
    /// The popup window or device does not belong to this combo's toplevel or display.
    UnrelatedWindow,
    Menu(crate::menu::MenuError),
    Box(crate::widget_box::WidgetBoxError),
    Layout(crate::widget_layout::WidgetLayoutError),
    Class(crate::widget::WidgetClassError),
    Transient(crate::window::WindowTransientError),
}

impl From<ColumnStoreError> for ColumnComboError {
    fn from(error: ColumnStoreError) -> Self {
        Self::Model(error)
    }
}

impl From<EntryError> for ColumnComboError {
    fn from(error: EntryError) -> Self {
        Self::Entry(error)
    }
}

impl From<WidgetError> for ColumnComboError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

impl From<CellRendererError> for ColumnComboError {
    fn from(error: CellRendererError) -> Self {
        Self::Cell(error)
    }
}

impl From<crate::cell_area::CellAreaError> for ColumnComboError {
    fn from(error: crate::cell_area::CellAreaError) -> Self {
        Self::Area(error)
    }
}

impl From<crate::menu::MenuError> for ColumnComboError {
    fn from(error: crate::menu::MenuError) -> Self {
        Self::Menu(error)
    }
}

impl From<crate::widget_box::WidgetBoxError> for ColumnComboError {
    fn from(error: crate::widget_box::WidgetBoxError) -> Self {
        Self::Box(error)
    }
}

pub struct ComboFormatRequest {
    pub model: ColumnModel,
    pub iter: ColumnIter,
    pub path: TreePath,
    pub text: Option<String>,
}

#[derive(Clone)]
pub struct ComboFormatEntryText {
    pub combo: ComboBox,
    pub path: String,
}

#[derive(Clone)]
pub struct ComboMoveActive {
    pub combo: ComboBox,
    pub scroll: Option<RangeAction>,
}

/// Stop flags of the stoppable signal emissions currently running, innermost last.
#[derive(Default)]
struct EmissionStops(RefCell<Vec<Rc<Cell<bool>>>>);

impl EmissionStops {
    fn run<R>(&self, body: impl FnOnce(&Cell<bool>) -> R) -> R {
        let stopped = Rc::new(Cell::new(false));
        self.0.borrow_mut().push(stopped.clone());
        let result = body(&stopped);
        self.0.borrow_mut().pop();
        result
    }

    fn stop(&self) -> bool {
        let current = self.0.borrow().last().cloned();
        current.map(|stopped| stopped.set(true)).is_some()
    }
}

// Wraps the box class: popup width follows allocation, destroy retires the combo and
// arrow/page keys move the active row.
struct ComboWidgetClass {
    owner: Weak<ColumnComboInner>,
    parent: Rc<dyn crate::widget::WidgetClass>,
}

impl crate::widget::WidgetClass for ComboWidgetClass {
    fn draw_checked(
        &self,
        draw: &crate::widget::WidgetDraw,
    ) -> Result<bool, crate::widget::WidgetClassError> {
        self.parent.draw_checked(draw)
    }

    fn map<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.map(widget)
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        self.parent.unmap(widget)
    }

    fn get_request_mode(&self, widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        self.parent.get_request_mode(widget)
    }

    fn get_preferred_width(&self, widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.parent.get_preferred_width(widget)
    }

    fn get_preferred_height(&self, widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.parent.get_preferred_height(widget)
    }

    fn get_preferred_width_for_height(
        &self,
        widget: &WidgetState,
        height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.parent.get_preferred_width_for_height(widget, height)
    }

    fn get_preferred_height_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.parent.get_preferred_height_for_width(widget, width)
    }

    fn has_baseline_support(&self, widget: &WidgetState) -> bool {
        self.parent.has_baseline_support(widget)
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        widget: &WidgetState,
        width: i32,
    ) -> (
        crate::widget_layout::WidgetAxisSize,
        crate::widget_layout::WidgetBaselines,
    ) {
        self.parent
            .get_preferred_height_and_baseline_for_width(widget, width)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: crate::geometry::GdkRectangle,
        baseline: i32,
    ) -> Result<(), crate::widget::WidgetClassError> {
        self.parent.size_allocate(widget, allocation, baseline)?;
        if let Some(inner) = self.owner.upgrade() {
            let combo = ComboBox(inner);
            if combo.get_popup_shown() {
                let result = combo.update_popup_width();
                combo.record(result);
            }
        }
        Ok(())
    }

    fn direction_changed(
        &self,
        widget: &WidgetState,
        previous: crate::widget_layout::WidgetLayoutDirection,
    ) {
        self.parent.direction_changed(widget, previous);
    }

    fn destroy(&self, _widget: &WidgetState) {
        if let Some(inner) = self.owner.upgrade() {
            ComboBox(inner).retire_base();
        }
    }

    fn key_press_event(&self, event: &crate::widget::WidgetEvent) -> bool {
        let handled = event.widget.key_event_default(event);
        if handled || event.widget.is_destroyed() {
            return handled;
        }
        let Some(inner) = self.owner.upgrade() else {
            return false;
        };
        let combo = ComboBox(inner);
        combo
            .handle_popup_key(&event.event)
            .and_then(|handled| {
                if handled {
                    Ok(true)
                } else {
                    combo.handle_move_key(&event.event)
                }
            })
            .unwrap_or_else(|error| {
                combo.0.error.replace(Some(error));
                true
            })
    }
}

pub trait ComboBoxClass {
    fn changed(&self, _combo: &ComboBox) {}

    fn move_active(
        &self,
        combo: &ComboBox,
        scroll: Option<RangeAction>,
    ) -> Result<(), ColumnComboError> {
        combo.move_active_default(scroll)
    }

    fn format_entry_text(&self, _combo: &ComboBox, request: &ComboFormatRequest) -> Option<String> {
        request.text.clone()
    }

    fn format_entry_text_signal(
        &self,
        combo: &ComboBox,
        path: &str,
    ) -> Result<Option<String>, ColumnComboError> {
        Ok(combo
            .format_request(path)?
            .as_ref()
            .and_then(|request| self.format_entry_text(combo, request)))
    }
}

pub type ComboRowSeparator = Rc<dyn Fn(&ColumnModel, &ColumnIter) -> bool>;
pub type ComboEntryFormatter = Rc<dyn Fn(&ComboFormatRequest) -> Option<String>>;

struct ColumnComboInner {
    widget: WidgetState,
    body: crate::widget_box::WidgetBox,
    button: Button,
    entry: Option<Entry>,
    cell_view: Option<CellView>,
    popup: RefCell<Option<Rc<ComboPopup>>>,
    render_context: RefCell<Option<crate::cell_renderer::CellRenderContext>>,
    // Bumped when popup rows must be rebuilt for reasons outside the popup stamp's sources.
    render_generation: Cell<u64>,
    layout: CellLayout,
    area: RefCell<Option<CellArea>>,
    area_handler: Cell<Option<HandlerId>>,
    renderer: CellRendererText,
    model: RefCell<Option<ColumnModel>>,
    handlers: RefCell<Vec<(ColumnModel, ColumnSignalKind, HandlerId)>>,
    model_generation: Cell<u64>,
    active: Cell<Option<ColumnIter>>,
    pending_active: Cell<Option<usize>>,
    text_column: Cell<Option<usize>>,
    id_column: Cell<Option<usize>>,
    sensitivity: Cell<ComboButtonSensitivity>,
    has_frame: Cell<bool>,
    popup_fixed_width: Cell<bool>,
    wrap_width: Cell<usize>,
    row_span: Cell<Option<usize>>,
    column_span: Cell<Option<usize>>,
    tearoffs: Cell<bool>,
    title: RefCell<Option<String>>,
    separator: RefCell<Option<ComboRowSeparator>>,
    formatter: RefCell<Option<ComboEntryFormatter>>,
    class: RefCell<Option<Rc<dyn ComboBoxClass>>>,
    syncing: Cell<bool>,
    pending_sync: Cell<bool>,
    retired: Cell<bool>,
    changed: Signal<ComboBox>,
    popup_requested: Signal<ComboBox>,
    popdown_requested: Signal<ComboBox, bool>,
    move_active: Signal<ComboMoveActive>,
    move_active_after: Signal<ComboMoveActive>,
    move_stops: EmissionStops,
    property_notify: Signal<ComboPropertyNotification>,
    format_entry: Signal<ComboFormatEntryText, Option<String>>,
    format_entry_after: Signal<ComboFormatEntryText, Option<String>>,
    format_stops: EmissionStops,
    error: RefCell<Option<ColumnComboError>>,
}

impl ColumnComboInner {
    // The cell area and models can outlive the combo, so their observers are disconnected.
    fn disconnect_external(&self) {
        if let (Some(area), Some(handler)) = (self.area.borrow().as_ref(), self.area_handler.take())
        {
            area.disconnect_apply_attributes(handler);
        }
        for (model, kind, handler) in self.handlers.take() {
            model.disconnect(kind, handler);
        }
    }
}

impl Drop for ColumnComboInner {
    fn drop(&mut self) {
        self.disconnect_external();
    }
}

/// Column-backed selection owns a Button/CellView or Entry and a Menu tree; iterators follow
/// reorders and source removal clears selection. Cell rendering and popup services are explicit.
#[derive(Clone)]
pub struct ComboBox(Rc<ColumnComboInner>);

impl WidgetObject for ComboBox {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        if self.0.retired.get() {
            return Ok(Vec::new());
        }
        let mut children = vec![OwnedWidget::new(self.0.button.clone())];
        if let Some(entry) = &self.0.entry {
            children.push(OwnedWidget::new(entry.clone()));
        }
        collect_show_all_children(children.iter())
    }

    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        match (&self.0.entry, self.0.retired.get()) {
            (Some(entry), false) => {
                collect_show_all_children(std::iter::once(&OwnedWidget::new(entry.clone())))
            }
            _ => Ok(Vec::new()),
        }
    }
}

impl ComboBox {
    pub fn new() -> Result<Self, ColumnComboError> {
        Self::construct(None, false, CellLayout::new())
    }

    pub fn new_with_entry() -> Result<Self, ColumnComboError> {
        Self::construct(None, true, CellLayout::new())
    }

    pub fn new_with_model(model: ColumnModel) -> Result<Self, ColumnComboError> {
        Self::construct(Some(model), false, CellLayout::new())
    }

    pub fn new_with_model_and_entry(model: ColumnModel) -> Result<Self, ColumnComboError> {
        Self::construct(Some(model), true, CellLayout::new())
    }

    pub fn new_with_area(area: impl Into<ComboCellArea>) -> Result<Self, ColumnComboError> {
        Self::construct(None, false, area)
    }

    pub fn new_with_area_and_entry(
        area: impl Into<ComboCellArea>,
    ) -> Result<Self, ColumnComboError> {
        Self::construct(None, true, area)
    }

    fn construct(
        model: Option<ColumnModel>,
        with_entry: bool,
        source: impl Into<ComboCellArea>,
    ) -> Result<Self, ColumnComboError> {
        let area = source.into().resolve()?;
        let layout = area.layout();
        let renderer = CellRendererText::new();
        let (entry, cell_view) = if with_entry {
            layout.pack_start(&renderer.renderer(), true)?;
            (Some(Entry::new("")?), None)
        } else {
            let view = CellView::new_with_context(&area, &area.create_context())?;
            (None, Some(view))
        };
        let combo = Self(Rc::new_cyclic(|weak: &Weak<ColumnComboInner>| {
            let body = crate::widget_box::WidgetBox::with_class_wrapper(
                crate::box_layout::BoxOrientation::Horizontal,
                0,
                |parent| {
                    Rc::new(ComboWidgetClass {
                        owner: weak.clone(),
                        parent,
                    })
                },
            );
            body.widget()
                .set_constructed_type("GtkComboBox", "combobox");
            ColumnComboInner {
                widget: body.widget(),
                body,
                button: Button::new(""),
                entry,
                cell_view,
                popup: RefCell::new(None),
                render_context: RefCell::new(None),
                render_generation: Cell::new(0),
                layout,
                area: RefCell::new(Some(area)),
                area_handler: Cell::new(None),
                renderer,
                model: RefCell::new(None),
                handlers: RefCell::new(Vec::new()),
                model_generation: Cell::new(0),
                active: Cell::new(None),
                pending_active: Cell::new(None),
                text_column: Cell::new(None),
                id_column: Cell::new(None),
                sensitivity: Cell::new(ComboButtonSensitivity::Auto),
                has_frame: Cell::new(true),
                popup_fixed_width: Cell::new(true),
                wrap_width: Cell::new(0),
                row_span: Cell::new(None),
                column_span: Cell::new(None),
                tearoffs: Cell::new(false),
                title: RefCell::new(None),
                separator: RefCell::new(None),
                formatter: RefCell::new(None),
                class: RefCell::new(None),
                syncing: Cell::new(false),
                pending_sync: Cell::new(false),
                retired: Cell::new(false),
                changed: Signal::new(),
                popup_requested: Signal::new(),
                popdown_requested: Signal::new(),
                move_active: Signal::new(),
                move_active_after: Signal::new(),
                move_stops: EmissionStops::default(),
                property_notify: Signal::new(),
                format_entry: Signal::new(),
                format_entry_after: Signal::new(),
                format_stops: EmissionStops::default(),
                error: RefCell::new(None),
            }
        }));
        let body_source = Rc::downgrade(&combo.0);
        combo
            .widget()
            .set_owned_body_capture(move || {
                body_source
                    .upgrade()
                    .map(|inner| OwnedWidget::new(ComboBox(inner)))
            })
            .expect("fresh column combo body capture");
        let button = &combo.0.button;
        combo
            .0
            .body
            .pack_end(OwnedWidget::new(button.clone()), !with_entry, true, 0)?;
        let weak = Rc::downgrade(&combo.0);
        combo.widget().connect_changed(move |change| {
            if let (WidgetChange::Destroyed, Some(inner)) = (change, weak.upgrade()) {
                ComboBox(inner).retire_base();
            }
        })?;
        button.widget().show()?;
        if let Some(entry) = &combo.0.entry {
            entry.widget().show()?;
        }
        let weak = Rc::downgrade(&combo.0);
        let area = combo.cell_area().expect("fresh ComboBox cell area");
        let handler = area.connect_apply_attributes_after(move |request| {
            if let Some(inner) = weak.upgrade() {
                let combo = ComboBox(inner);
                let result = combo.update_popup_row_sensitivity(request);
                combo.record(result);
            }
        });
        combo.0.area_handler.set(Some(handler));
        let content =
            crate::widget_box::WidgetBox::new(crate::box_layout::BoxOrientation::Horizontal, 0);
        if let Some(view) = &combo.0.cell_view {
            content.widget().set_expand(crate::WidgetLayoutAxis::Horizontal, true)
                .map_err(ColumnComboError::Layout)?;
            view.set_fit_model(true)?;
            view.set_draw_sensitive(true)?;
            view.widget().show()?;
            content.pack_start(OwnedWidget::new(view.clone()), true, true, 0)?;
        }
        let arrow = crate::misc::Arrow::new(
            crate::misc::ArrowType::Down,
            crate::widget_layout::FrameShadowType::None,
        );
        arrow.widget().show()?;
        content.pack_end(OwnedWidget::new(arrow), false, true, 0)?;
        content.widget().show()?;
        button.set_child(Some(&OwnedWidget::new(content)))?;
        let weak = Rc::downgrade(&combo.0);
        button.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                let combo = ComboBox(inner);
                let result = if combo.get_popup_shown() {
                    combo.popdown()
                } else {
                    combo.popup()
                };
                combo.record(result);
            }
        })?;
        if let Some(entry) = &combo.0.entry {
            combo
                .0
                .body
                .pack_start(OwnedWidget::new(entry.clone()), true, true, 0)?;
            // A user edit of the Entry text leaves no row active.
            let weak = Rc::downgrade(&combo.0);
            entry.editable().connect_text_changed(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.syncing.get() || inner.widget.is_destroyed() {
                    return;
                }
                inner.active.set(None);
                ComboBox(inner).emit_changed();
            });
        }
        combo.ensure_popup()?;
        combo.set_model(model)?;
        combo.refresh_button()?;
        Ok(combo)
    }

    // Destruction releases the model, area, popup and child widgets once.
    fn retire_base(&self) {
        if self.0.retired.replace(true) {
            return;
        }
        self.0.active.set(None);
        self.0.pending_active.set(None);
        if let Some(popup) = self.0.popup.take() {
            popup.menu.widget().destroy();
        }
        self.0.disconnect_external();
        // GObject's dispose destroys the instance's handlers: handlers still queued in a
        // running emission no longer run.
        let inner = &self.0;
        inner.changed.disconnect_all();
        inner.popup_requested.disconnect_all();
        inner.popdown_requested.disconnect_all();
        inner.move_active.disconnect_all();
        inner.move_active_after.disconnect_all();
        inner.property_notify.disconnect_all();
        inner.format_entry.disconnect_all();
        inner.format_entry_after.disconnect_all();
        drop(self.0.model.take());
        drop(self.0.area.take());
        drop(self.0.separator.take());
        if let Some(entry) = &self.0.entry {
            entry.widget().destroy();
        }
        self.0.button.widget().destroy();
    }

    // Terminal destroy: a destroyed combo refuses every write and keeps its last state.
    fn writable(&self) -> Result<(), ColumnComboError> {
        if self.0.retired.get() {
            return Err(ColumnComboError::Widget(WidgetError::Destroyed));
        }
        Ok(())
    }

    fn record(&self, result: Result<(), ColumnComboError>) {
        if let Err(error) = result {
            self.0.error.replace(Some(error));
        }
    }

    pub fn widget(&self) -> WidgetState {
        self.0.widget.clone()
    }

    pub fn button(&self) -> Button {
        self.0.button.clone()
    }

    /// The entry child; a destroyed combo has no child, as GTK's destroyed bin.
    pub fn entry(&self) -> Option<Entry> {
        if self.0.widget.is_destroyed() {
            return None;
        }
        self.0.entry.clone()
    }

    pub fn get_has_entry(&self) -> bool {
        self.0.entry.is_some()
    }

    pub fn get_model(&self) -> Option<ColumnModel> {
        self.0.model.borrow().clone()
    }

    pub fn cell_layout(&self) -> CellLayout {
        self.0.layout.clone()
    }

    pub fn cell_area(&self) -> Option<CellArea> {
        self.0.area.borrow().clone()
    }

    pub fn text_renderer(&self) -> CellRendererText {
        self.0.renderer.clone()
    }

    /// Replaces the model, clears the active row and applies an index set before any model.
    pub fn set_model(&self, model: Option<ColumnModel>) -> Result<(), ColumnComboError> {
        if self.0.retired.get() {
            return Err(ColumnComboError::Widget(WidgetError::Destroyed));
        }
        let same = match (&*self.0.model.borrow(), &model) {
            (None, None) => true,
            (Some(current), Some(next)) => current.same_model(next),
            _ => false,
        };
        if same {
            return Ok(());
        }
        if let Some(model) = &model {
            for column in [self.0.text_column.get(), self.0.id_column.get()]
                .into_iter()
                .flatten()
            {
                column_combo_string_column(model, column)?;
            }
            for column in [self.0.row_span.get(), self.0.column_span.get()]
                .into_iter()
                .flatten()
            {
                column_combo_integer_column(model, column)?;
            }
        }
        for (source, kind, handler) in self.0.handlers.take() {
            source.disconnect(kind, handler);
        }
        if let Some(model) = &model {
            let handlers = COLUMN_COMBO_SIGNALS
                .into_iter()
                .map(|kind| {
                    let weak = Rc::downgrade(&self.0);
                    let handler = model.connect(kind, move |_| {
                        let Some(inner) = weak.upgrade() else {
                            return;
                        };
                        if !inner.widget.is_destroyed() {
                            let combo = ComboBox(inner);
                            let result = combo.reconcile(kind);
                            combo.record(result);
                        }
                    });
                    (model.clone(), kind, handler)
                })
                .collect();
            self.0.handlers.replace(handlers);
        }
        self.0
            .model_generation
            .set(self.0.model_generation.get() + 1);
        let retired = self.0.model.replace(model);
        drop(retired);
        self.0.active.set(None);
        self.refresh_button()?;
        // gtk_combo_box_set_model applies a remembered active index first; "model" notifies last.
        let result = match self.0.pending_active.take() {
            Some(index) if self.get_model().is_some() => self.set_active(Some(index)),
            pending => {
                self.0.pending_active.set(pending);
                self.synchronize()
            }
        };
        self.0.widget.notify_property("model");
        result
    }

    // gtk_combo_box_model_row_deleted emits changed for every deletion that leaves no valid
    // active row, an already empty one included.
    fn reconcile(&self, kind: ColumnSignalKind) -> Result<(), ColumnComboError> {
        let before = self.0.active.get();
        let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
        if before.is_some_and(|iter| !model.iter_is_valid(&iter)) {
            self.0.active.set(None);
        }
        self.refresh_button()?;
        self.synchronize()?;
        let after = self.0.active.get();
        if before != after || (kind == ColumnSignalKind::RowDeleted && after.is_none()) {
            self.emit_changed();
        }
        Ok(())
    }

    fn refresh_button(&self) -> Result<(), ColumnComboError> {
        let enabled = match self.0.sensitivity.get() {
            ComboButtonSensitivity::On => true,
            ComboButtonSensitivity::Off => false,
            ComboButtonSensitivity::Auto => self.get_model().is_some_and(|model| !model.is_empty()),
        };
        self.0.button.widget().set_sensitive(enabled)?;
        Ok(())
    }

    pub fn get_active_iter(&self) -> Option<ColumnIter> {
        let iter = self.0.active.get()?;
        self.get_model()
            .filter(|model| model.iter_is_valid(&iter))
            .map(|_| iter)
    }

    pub fn get_active(&self) -> Result<Option<usize>, ColumnComboError> {
        let Some(iter) = self.get_active_iter() else {
            return Ok(None);
        };
        let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
        let path = model.get_path(&iter)?;
        Ok(path.indices().first().map(|index| *index as usize))
    }

    /// Without a model the index is kept and applied when a model is set.
    pub fn set_active(&self, index: Option<usize>) -> Result<(), ColumnComboError> {
        self.writable()?;
        let Some(model) = self.get_model() else {
            self.0.pending_active.set(index);
            return self.set_active_iter(None);
        };
        let Some(index) = index else {
            return self.set_active_iter(None);
        };
        let mut iter = ColumnIter::invalid();
        if !model.iter_nth_child(&mut iter, None, index)? {
            self.0.active.set(None);
            self.synchronize()?;
            self.emit_changed();
            return Ok(());
        }
        self.set_active_iter(Some(iter))
    }

    pub fn set_active_iter(&self, iter: Option<ColumnIter>) -> Result<(), ColumnComboError> {
        self.writable()?;
        if let Some(iter) = iter {
            if !self
                .get_model()
                .is_some_and(|model| model.iter_is_valid(&iter))
            {
                return Err(ColumnComboError::InvalidIter);
            }
        }
        if self.0.active.get() == iter {
            return Ok(());
        }
        self.0.active.set(iter);
        self.synchronize()?;
        self.emit_changed();
        Ok(())
    }

    /// An eligible user choice; separator rows cannot become active.
    pub fn select_user(&self, iter: ColumnIter) -> Result<(), ColumnComboError> {
        self.widget().ensure_interactive()?;
        let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
        if !model.iter_is_valid(&iter) {
            return Err(ColumnComboError::InvalidIter);
        }
        if self.is_separator(&model, &iter) {
            return Err(ColumnComboError::Separator);
        }
        self.set_active_iter(Some(iter))
    }

    fn is_separator(&self, model: &ColumnModel, iter: &ColumnIter) -> bool {
        let separator = self.0.separator.borrow().clone();
        separator.is_some_and(|separator| separator(model, iter))
    }

    pub fn get_active_id(&self) -> Result<Option<String>, ColumnComboError> {
        let (Some(iter), Some(column)) = (self.get_active_iter(), self.0.id_column.get()) else {
            return Ok(None);
        };
        let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
        column_combo_text(&model, &iter, column)
    }

    /// Activates the first top-level row whose id column equals id; None clears.
    pub fn set_active_id(&self, id: Option<&str>) -> Result<bool, ColumnComboError> {
        self.writable()?;
        let Some(id) = id else {
            self.set_active(None)?;
            return Ok(true);
        };
        let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
        let column = self
            .0
            .id_column
            .get()
            .ok_or(ColumnComboError::InvalidColumn)?;
        let mut iter = ColumnIter::invalid();
        let mut more = model.get_iter_first(&mut iter)?;
        while more {
            if column_combo_text(&model, &iter, column)?.as_deref() == Some(id) {
                self.set_active_iter(Some(iter))?;
                // gtk_combo_box_set_active_id notifies after every search.
                self.0.widget.notify_property("active-id");
                return Ok(true);
            }
            more = model.iter_next(&mut iter)?;
        }
        self.0.widget.notify_property("active-id");
        Ok(false)
    }

    pub fn get_id_column(&self) -> Option<usize> {
        self.0.id_column.get()
    }

    pub fn set_id_column(&self, column: Option<usize>) -> Result<(), ColumnComboError> {
        self.writable()?;
        if let (Some(model), Some(column)) = (self.get_model(), column) {
            column_combo_string_column(&model, column)?;
        }
        if self.0.id_column.replace(column) != column {
            self.0.widget.notify_property("id-column");
            self.0.widget.notify_property("active-id");
        }
        Ok(())
    }

    pub fn get_entry_text_column(&self) -> Option<usize> {
        self.0.text_column.get()
    }

    pub fn set_entry_text_column(&self, column: Option<usize>) -> Result<(), ColumnComboError> {
        self.writable()?;
        if let (Some(model), Some(column)) = (self.get_model(), column) {
            column_combo_string_column(&model, column)?;
        }
        if self.0.text_column.get() == column {
            return Ok(());
        }
        self.0.text_column.set(column);
        self.0.widget.notify_property("entry-text-column");
        if self.0.entry.is_some() {
            let attributes = column.map(|column| CellAttribute {
                property: "text".to_owned(),
                column,
            });
            self.0
                .layout
                .set_attributes(&self.0.renderer.renderer(), attributes.as_slice())?;
        }
        // GTK formats the entry text only when the active row changes: a new text column
        // rebuilds the popup rows but leaves the entry and emits no format-entry-text.
        self.refresh_popup()
    }

    // Callbacks run by a pass can request another; the pass repeats until none is pending.
    fn synchronize(&self) -> Result<(), ColumnComboError> {
        if self.0.syncing.replace(true) {
            self.0.pending_sync.set(true);
            return Ok(());
        }
        let result = loop {
            self.0.pending_sync.set(false);
            let result = self.synchronize_once();
            if result.is_err() || !self.0.pending_sync.get() {
                break result;
            }
        };
        self.0.syncing.set(false);
        result
    }

    fn synchronize_once(&self) -> Result<(), ColumnComboError> {
        self.refresh_popup()?;
        let model = self.get_model();
        let active = self.get_active_iter();
        let Some(view) = &self.0.cell_view else {
            return self.synchronize_entry(model.as_ref(), active);
        };
        let same_model = match (view.get_model(), model.as_ref()) {
            (None, None) => true,
            (Some(before), Some(after)) => before.same_model(after),
            _ => false,
        };
        if !same_model {
            view.set_model(model.as_ref())?;
        }
        // Without a model the view's set_model already cleared its displayed row.
        let Some(model) = model.as_ref() else {
            return Ok(());
        };
        let path = active.map(|iter| model.get_path(&iter)).transpose()?;
        view.set_displayed_row(path.as_ref())?;
        Ok(())
    }

    fn synchronize_entry(
        &self,
        model: Option<&ColumnModel>,
        active: Option<ColumnIter>,
    ) -> Result<(), ColumnComboError> {
        let (Some(model), Some(iter)) = (model, active) else {
            self.0.renderer.set_text(None)?;
            return Ok(());
        };
        let text = self.format_entry_text(&model.get_string_from_iter(&iter)?)?;
        self.0.renderer.set_text(text.as_deref())?;
        if let (Some(entry), Some(text)) = (&self.0.entry, &text) {
            entry.set_text(text)?;
        }
        Ok(())
    }

    // During a synchronization pass the notification is folded into another pass.
    fn emit_changed(&self) {
        if self.0.syncing.get() {
            self.0.pending_sync.set(true);
            return;
        }
        self.0.changed.emit(self);
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.changed(self);
        }
        // gtk_combo_box_set_active_internal notifies after changed; active-id only with an id
        // column.
        self.0.widget.notify_property("active");
        if self.0.id_column.get().is_some() {
            self.0.widget.notify_property("active-id");
        }
    }

    pub fn set_class(&self, class: Option<Rc<dyn ComboBoxClass>>) {
        let retired = self.0.class.replace(class);
        drop(retired);
    }

    pub fn connect_format_entry_text(
        &self,
        callback: impl Fn(&ComboFormatEntryText) -> Option<String> + 'static,
    ) -> HandlerId {
        self.0.format_entry.connect(callback)
    }

    pub fn connect_format_entry_text_after(
        &self,
        callback: impl Fn(&ComboFormatEntryText) -> Option<String> + 'static,
    ) -> HandlerId {
        self.0.format_entry_after.connect(callback)
    }

    pub fn disconnect_format_entry_text(&self, handler: HandlerId) -> bool {
        self.0.format_entry.disconnect(handler) || self.0.format_entry_after.disconnect(handler)
    }

    pub fn set_format_entry_text_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.format_entry.set_blocked(handler, blocked)
            || self.0.format_entry_after.set_blocked(handler, blocked)
    }

    pub fn stop_format_entry_text_emission(&self) -> bool {
        self.0.format_stops.stop()
    }

    /// Ordinary, class and after handlers share the first non-null string result; empty is success.
    /// The path stays the original argument; the class reads the current canonical model.
    pub fn format_entry_text(&self, path: &str) -> Result<Option<String>, ColumnComboError> {
        let event = ComboFormatEntryText {
            combo: self.clone(),
            path: path.to_owned(),
        };
        let before = self.0.format_entry.snapshot_ids();
        let after = self.0.format_entry_after.snapshot_ids();
        let emit = |signal: &Signal<ComboFormatEntryText, Option<String>>,
                    ids: &[HandlerId],
                    stopped: &Cell<bool>| {
            let mut text = None;
            signal.emit_in(
                &event,
                ids,
                |_, result| {
                    text = result;
                    text.is_some()
                },
                || stopped.get(),
            );
            text
        };
        let text = self.0.format_stops.run(|stopped| {
            let mut text = emit(&self.0.format_entry, &before, stopped);
            if text.is_none() && !stopped.get() {
                let formatter = self.0.formatter.borrow().clone();
                let class = self.0.class.borrow().clone();
                text = if let Some(formatter) = formatter {
                    self.format_request(path)?
                        .as_ref()
                        .and_then(|r| formatter(r))
                } else if let Some(class) = class {
                    class.format_entry_text_signal(self, path)?
                } else {
                    self.format_entry_text_default(path)?
                };
            }
            if text.is_none() && !stopped.get() {
                text = emit(&self.0.format_entry_after, &after, stopped);
            }
            Ok::<_, ColumnComboError>(text)
        })?;
        if text.as_ref().is_some_and(|text| text.contains('\0')) {
            return Err(ColumnComboError::InvalidText);
        }
        Ok(text)
    }

    pub fn format_entry_text_default(
        &self,
        path: &str,
    ) -> Result<Option<String>, ColumnComboError> {
        if self.0.text_column.get().is_none() {
            return Ok(None);
        }
        Ok(self.format_request(path)?.and_then(|request| request.text))
    }

    fn format_request(&self, path: &str) -> Result<Option<ComboFormatRequest>, ColumnComboError> {
        let Some(model) = self.get_model() else {
            return Ok(None);
        };
        let mut iter = ColumnIter::invalid();
        if !model.get_iter_from_string(&mut iter, path)? {
            return Err(ColumnComboError::InvalidIter);
        }
        let text = self
            .0
            .text_column
            .get()
            .map(|column| column_combo_text(&model, &iter, column))
            .transpose()?
            .flatten();
        Ok(Some(ComboFormatRequest {
            path: model.get_path(&iter)?,
            model,
            iter,
            text,
        }))
    }

    pub fn connect_changed(&self, callback: impl Fn(&ComboBox) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn connect_changed_after(&self, callback: impl Fn(&ComboBox) + 'static) -> HandlerId {
        self.0.changed.connect_after(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn connect_move_active(&self, callback: impl Fn(&ComboMoveActive) + 'static) -> HandlerId {
        self.0.move_active.connect(callback)
    }

    pub fn connect_move_active_after(
        &self,
        callback: impl Fn(&ComboMoveActive) + 'static,
    ) -> HandlerId {
        self.0.move_active_after.connect(callback)
    }

    pub fn disconnect_move_active(&self, handler: HandlerId) -> bool {
        self.0.move_active.disconnect(handler) || self.0.move_active_after.disconnect(handler)
    }

    pub fn set_move_active_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.move_active.set_blocked(handler, blocked)
            || self.0.move_active_after.set_blocked(handler, blocked)
    }

    pub fn stop_move_active_emission(&self) -> bool {
        self.0.move_stops.stop()
    }

    /// Emits move-active: ordinary handlers, the class handler, then after handlers; a stop
    /// skips the rest. The class result is returned after the after handlers ran.
    pub fn move_active(
        &self,
        scroll: impl Into<Option<RangeAction>>,
    ) -> Result<(), ColumnComboError> {
        self.writable()?;
        let request = ComboMoveActive {
            combo: self.clone(),
            scroll: scroll.into(),
        };
        let before = self.0.move_active.snapshot_ids();
        let after = self.0.move_active_after.snapshot_ids();
        self.0.move_stops.run(|stopped| {
            let signal = &self.0.move_active;
            signal.emit_in(&request, &before, |_, ()| false, || stopped.get());
            if stopped.get() {
                return Ok(());
            }
            let class = self.0.class.borrow().clone();
            let result = match class {
                Some(class) => class.move_active(self, request.scroll),
                None => self.move_active_default(request.scroll),
            };
            if !stopped.get() {
                let signal = &self.0.move_active_after;
                signal.emit_in(&request, &after, |_, ()| false, || stopped.get());
            }
            result
        })
    }

    /// Moves to the nearest sensitive non-separator row in preorder, or rings the error bell.
    pub fn move_active_default(&self, scroll: Option<RangeAction>) -> Result<(), ColumnComboError> {
        let Some(model) = self.get_model() else {
            return self.bell();
        };
        let active = self.get_active_iter();
        let Some(scroll) = scroll else {
            return Ok(());
        };
        let (backward, endpoint) = match scroll {
            RangeAction::StepBackward | RangeAction::StepUp | RangeAction::StepLeft => {
                (true, active.is_none())
            }
            RangeAction::StepForward | RangeAction::StepDown | RangeAction::StepRight => {
                (false, active.is_none())
            }
            RangeAction::PageBackward
            | RangeAction::PageUp
            | RangeAction::PageLeft
            | RangeAction::Start => (false, true),
            RangeAction::PageForward
            | RangeAction::PageDown
            | RangeAction::PageRight
            | RangeAction::End => (true, true),
            RangeAction::None | RangeAction::Jump => return Ok(()),
        };
        let mut passed_active = false;
        let mut selected = None;
        let mut failure = None;
        model.foreach(|_, _, iter| {
            if !endpoint {
                if Some(*iter) == active {
                    passed_active = true;
                    return backward;
                }
                if !backward && !passed_active {
                    return false;
                }
            }
            match self.row_sensitive(&model, iter) {
                Ok(false) => false,
                Ok(true) => {
                    selected = Some(*iter);
                    !backward
                }
                Err(error) => {
                    failure = Some(error);
                    true
                }
            }
        })?;
        if let Some(error) = failure {
            return Err(error);
        }
        match selected.filter(|selected| Some(*selected) != active) {
            Some(selected) => self.set_active_iter(Some(selected)),
            None => self.bell(),
        }
    }

    fn row_sensitive(
        &self,
        model: &ColumnModel,
        iter: &ColumnIter,
    ) -> Result<bool, ColumnComboError> {
        if self.is_separator(model, iter) {
            return Ok(false);
        }
        let Some(area) = self.cell_area() else {
            return Ok(true);
        };
        area.apply_attributes(model, iter, false, false)?;
        Ok(area_sensitive(&area))
    }

    fn bell(&self) -> Result<(), ColumnComboError> {
        if !self.widget().is_destroyed() {
            self.widget()
                .request_error_bell()
                .map_err(ColumnComboError::Bell)?;
        }
        Ok(())
    }

    // GtkComboBox bindings: Alt+Down emits popup; Alt+Up and Escape emit popdown, which handles
    // the key only when it closed a shown popup.
    fn handle_popup_key(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ColumnComboError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let Some(key) = event.get_keyval() else {
            return Ok(false);
        };
        let is_key = |names: &[&str]| {
            names
                .iter()
                .any(|name| crate::keysym::keyval_from_name(name) == key)
        };
        let root = self.widget().get_toplevel()?;
        let body = root.capture_typed_owned_body::<crate::window::Window>()?;
        let policy = body
            .as_ref()
            .and_then(|body| body.downcast_ref::<crate::window::Window>())
            .map(crate::window::Window::accelerator_policy)
            .unwrap_or_default();
        drop(body);
        let modifiers = event.get_state().unwrap_or(0) & policy.get_default_mod_mask();
        let alt = modifiers == crate::accelerator::ACCEL_ALT;
        if alt && is_key(&["Down", "KP_Down"]) {
            self.emit_popup()?;
            return Ok(true);
        }
        if (alt && is_key(&["Up", "KP_Up"])) || (modifiers == 0 && is_key(&["Escape"])) {
            return self.emit_popdown();
        }
        Ok(false)
    }

    // Unmodified arrow, page, home and end keys emit move-active.
    fn handle_move_key(
        &self,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ColumnComboError> {
        if event.get_event_type() != crate::gdk_event::GdkEventType::KeyPress {
            return Ok(false);
        }
        let Some(key) = event.get_keyval() else {
            return Ok(false);
        };
        let scroll = [
            ("Up", RangeAction::StepUp),
            ("KP_Up", RangeAction::StepUp),
            ("Down", RangeAction::StepDown),
            ("KP_Down", RangeAction::StepDown),
            ("Page_Up", RangeAction::PageUp),
            ("KP_Page_Up", RangeAction::PageUp),
            ("Page_Down", RangeAction::PageDown),
            ("KP_Page_Down", RangeAction::PageDown),
            ("Home", RangeAction::Start),
            ("KP_Home", RangeAction::Start),
            ("End", RangeAction::End),
            ("KP_End", RangeAction::End),
        ]
        .into_iter()
        .find_map(|(name, scroll)| {
            (crate::keysym::keyval_from_name(name) == key).then_some(scroll)
        });
        let Some(scroll) = scroll else {
            return Ok(false);
        };
        let root = self.widget().get_toplevel()?;
        let body = root.capture_typed_owned_body::<crate::window::Window>()?;
        let policy = body
            .as_ref()
            .and_then(|body| body.downcast_ref::<crate::window::Window>())
            .map(crate::window::Window::accelerator_policy)
            .unwrap_or_default();
        drop(body);
        if event.get_state().unwrap_or(0) & policy.get_default_mod_mask() != 0 {
            return Ok(false);
        }
        self.move_active(scroll)?;
        Ok(true)
    }

    pub fn set_format_entry_text_func(
        &self,
        formatter: Option<ComboEntryFormatter>,
    ) -> Result<(), ColumnComboError> {
        self.writable()?;
        let retired = self.0.formatter.replace(formatter);
        drop(retired);
        self.synchronize()
    }

    pub fn get_row_separator_func(&self) -> Option<ComboRowSeparator> {
        self.0.separator.borrow().clone()
    }

    pub fn set_row_separator_func(
        &self,
        separator: Option<ComboRowSeparator>,
    ) -> Result<(), ColumnComboError> {
        self.writable()?;
        let retired = self.0.separator.replace(separator);
        drop(retired);
        self.invalidate_popup();
        self.refresh_popup()
    }

    pub fn get_button_sensitivity(&self) -> ComboButtonSensitivity {
        self.0.sensitivity.get()
    }

    pub fn set_button_sensitivity(
        &self,
        sensitivity: ComboButtonSensitivity,
    ) -> Result<(), ColumnComboError> {
        self.writable()?;
        if self.0.sensitivity.replace(sensitivity) == sensitivity {
            return Ok(());
        }
        self.refresh_button()?;
        self.0.widget.notify_property("button-sensitivity");
        Ok(())
    }

    pub fn get_focus_on_click(&self) -> bool {
        self.0.widget.focus_on_click()
    }

    pub fn set_focus_on_click(&self, enabled: bool) -> Result<(), ColumnComboError> {
        self.writable()?;
        self.0.widget.set_focus_on_click(enabled)?;
        self.0.button.set_focus_on_click(enabled)?;
        Ok(())
    }

    pub fn get_has_frame(&self) -> bool {
        self.0.has_frame.get()
    }

    pub fn set_has_frame(&self, framed: bool) -> Result<(), ColumnComboError> {
        self.writable()?;
        if self.0.has_frame.replace(framed) == framed {
            return Ok(());
        }
        if let Some(entry) = &self.0.entry {
            entry.set_has_frame(framed);
        }
        self.0.button.set_relief(if framed {
            crate::widget::ButtonRelief::Normal
        } else {
            crate::widget::ButtonRelief::None
        })?;
        self.0.widget.notify_property("has-frame");
        Ok(())
    }

    pub fn get_popup_fixed_width(&self) -> bool {
        self.0.popup_fixed_width.get()
    }

    pub fn set_popup_fixed_width(&self, value: bool) -> Result<(), ColumnComboError> {
        self.writable()?;
        if self.0.popup_fixed_width.replace(value) == value {
            return Ok(());
        }
        if !self.widget().is_destroyed() && self.get_popup_shown() {
            self.update_popup_width()?;
        }
        self.notify(ComboProperty::PopupFixedWidth);
        Ok(())
    }

    pub fn property(&self, property: ComboProperty) -> ComboPropertyValue {
        use ComboProperty as P;
        use ComboPropertyValue as V;
        match property {
            P::PopupFixedWidth => V::Bool(self.get_popup_fixed_width()),
            P::CellArea => V::CellArea(self.cell_area()),
            P::PopupShown => V::Bool(self.get_popup_shown()),
            P::WrapWidth => V::Number(self.get_wrap_width()),
            P::RowSpanColumn => V::Column(self.get_row_span_column()),
            P::ColumnSpanColumn => V::Column(self.get_column_span_column()),
            P::AddTearoffs => V::Bool(self.get_add_tearoffs()),
            P::TearoffTitle => V::Text(self.get_title()),
        }
    }

    pub fn set_property(
        &self,
        property: ComboProperty,
        value: ComboPropertyValue,
    ) -> Result<(), ColumnComboError> {
        use ComboProperty as P;
        use ComboPropertyValue as V;
        match (property, value) {
            (P::CellArea, _) => Err(ColumnComboError::ConstructOnlyProperty(property)),
            (P::PopupShown, _) => Err(ColumnComboError::ReadOnlyProperty(property)),
            (P::PopupFixedWidth, V::Bool(value)) => self.set_popup_fixed_width(value),
            (P::WrapWidth, V::Number(value)) => self.set_wrap_width(value),
            (P::RowSpanColumn, V::Column(value)) => self.set_row_span_column(value),
            (P::ColumnSpanColumn, V::Column(value)) => self.set_column_span_column(value),
            (P::AddTearoffs, V::Bool(value)) => self.set_add_tearoffs(value),
            (P::TearoffTitle, V::Text(value)) => self.set_title(value.as_deref()),
            _ => Err(ColumnComboError::InvalidPropertyValue(property)),
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&ComboPropertyNotification) + 'static,
    ) -> HandlerId {
        self.0.property_notify.connect(callback)
    }

    pub fn disconnect_property_changed(&self, handler: HandlerId) -> bool {
        self.0.property_notify.disconnect(handler)
    }

    pub fn set_property_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.property_notify.set_blocked(handler, blocked)
    }

    fn notify(&self, property: ComboProperty) {
        self.0.widget.notify_property(property.name());
        let value = self.property(property);
        let notification = ComboPropertyNotification { property, value };
        self.0.property_notify.emit(&notification);
    }

    pub fn get_wrap_width(&self) -> usize {
        self.0.wrap_width.get()
    }

    pub fn set_wrap_width(&self, width: usize) -> Result<(), ColumnComboError> {
        self.writable()?;
        if self.0.wrap_width.replace(width) == width {
            return Ok(());
        }
        self.refresh_popup()?;
        self.notify(ComboProperty::WrapWidth);
        Ok(())
    }

    pub fn get_row_span_column(&self) -> Option<usize> {
        self.0.row_span.get()
    }

    pub fn set_row_span_column(&self, column: Option<usize>) -> Result<(), ColumnComboError> {
        self.set_span_column(&self.0.row_span, column, ComboProperty::RowSpanColumn)
    }

    pub fn get_column_span_column(&self) -> Option<usize> {
        self.0.column_span.get()
    }

    pub fn set_column_span_column(&self, column: Option<usize>) -> Result<(), ColumnComboError> {
        self.set_span_column(&self.0.column_span, column, ComboProperty::ColumnSpanColumn)
    }

    // Span columns name integer model columns used by the wrapped popup grid.
    fn set_span_column(
        &self,
        slot: &Cell<Option<usize>>,
        column: Option<usize>,
        property: ComboProperty,
    ) -> Result<(), ColumnComboError> {
        self.writable()?;
        if let Some(column) = column {
            let model = self.get_model().ok_or(ColumnComboError::MissingModel)?;
            column_combo_integer_column(&model, column)?;
        }
        if slot.replace(column) == column {
            return Ok(());
        }
        self.refresh_popup()?;
        self.notify(property);
        Ok(())
    }

    pub fn get_add_tearoffs(&self) -> bool {
        self.0.tearoffs.get()
    }

    pub fn set_add_tearoffs(&self, value: bool) -> Result<(), ColumnComboError> {
        self.writable()?;
        if self.0.tearoffs.replace(value) == value {
            return Ok(());
        }
        self.refresh_popup()?;
        self.notify(ComboProperty::AddTearoffs);
        Ok(())
    }

    pub fn get_title(&self) -> Option<String> {
        self.0.title.borrow().clone()
    }

    pub fn set_title(&self, title: Option<&str>) -> Result<(), ColumnComboError> {
        self.writable()?;
        if title.is_some_and(|title| title.contains('\0')) {
            return Err(ColumnComboError::InvalidText);
        }
        if self.get_title().as_deref().unwrap_or("") == title.unwrap_or("") {
            return Ok(());
        }
        self.0.title.replace(title.map(str::to_owned));
        let popup = self.0.popup.borrow().clone();
        if let Some(popup) = popup {
            popup.menu.set_title(title)?;
        }
        self.notify(ComboProperty::TearoffTitle);
        Ok(())
    }

    pub fn take_source_error(&self) -> Option<ColumnComboError> {
        self.0.error.borrow_mut().take()
    }
}

fn area_sensitive(area: &CellArea) -> bool {
    let mut sensitive = false;
    area.foreach(|cell| {
        sensitive |= cell.get_sensitive();
        sensitive
    });
    sensitive
}

/// Everything the popup rows were built from; an equal stamp means the popup is current.
#[derive(Clone, Copy, Eq, PartialEq)]
struct ComboPopupStamp {
    model_generation: u64,
    model_revision: Option<u64>,
    layout_revision: u64,
    wrap: usize,
    row_span: Option<usize>,
    column_span: Option<usize>,
    tearoffs: bool,
    render_generation: u64,
}

struct ComboPopupRow {
    iter: ColumnIter,
    item: MenuItem,
    has_view: bool,
    activation: Option<HandlerId>,
}

impl Drop for ComboPopupRow {
    fn drop(&mut self) {
        if let Some(handler) = self.activation.take() {
            self.item.disconnect(handler);
        }
    }
}

struct ComboPopup {
    menu: Menu,
    scroll_handler: Cell<Option<HandlerId>>,
    environment: MenuEnvironment,
    rows: RefCell<Vec<ComboPopupRow>>,
    stamp: Cell<Option<ComboPopupStamp>>,
    building: Cell<bool>,
    dirty: Cell<bool>,
    native: RefCell<Option<MenuNativePopup>>,
}

impl Drop for ComboPopup {
    fn drop(&mut self) {
        if let Some(handler) = self.scroll_handler.take() {
            self.menu.disconnect_popped_up(handler);
        }
        let _ = self.menu.detach();
    }
}

struct ComboPopupBuild<'a> {
    combo: &'a ComboBox,
    popup: &'a ComboPopup,
    model: &'a ColumnModel,
    area: CellArea,
    rows: Vec<ComboPopupRow>,
}

impl ComboPopupBuild<'_> {
    // One menu level per model level; rows with children get submenus.
    fn level(&mut self, menu: &Menu, parent: Option<ColumnIter>) -> Result<(), ColumnComboError> {
        let count = self.model.iter_n_children(parent.as_ref())?;
        let context = self.area.create_context();
        let mut occupied: Vec<[u32; 4]> = menu
            .attachments()
            .iter()
            .map(|rect| [rect.left, rect.right, rect.top, rect.bottom])
            .collect();
        let mut siblings = Vec::new();
        let mut has_submenu = false;
        for index in 0..count {
            let mut iter = ColumnIter::invalid();
            if !self
                .model
                .iter_nth_child(&mut iter, parent.as_ref(), index)?
            {
                break;
            }
            let row = if self.combo.is_separator(self.model, &iter) {
                ComboPopupRow {
                    iter,
                    item: crate::menu::SeparatorMenuItem::new()?.menu_item(),
                    has_view: false,
                    activation: None,
                }
            } else {
                self.item_row(iter, &context, &mut has_submenu)?
            };
            row.item.widget().show()?;
            if self.combo.get_wrap_width() > 0 {
                let cols =
                    combo_popup_span(self.model, &iter, self.combo.get_column_span_column())?;
                let rows = combo_popup_span(self.model, &iter, self.combo.get_row_span_column())?;
                let rect = self.grid_position(&occupied, cols, rows)?;
                menu.attach(&row.item, rect[0], rect[1], rect[2], rect[3])?;
                occupied.push(rect);
            } else {
                menu.shell().append(&row.item)?;
            }
            siblings.push(row.item.clone());
            self.rows.push(row);
        }
        for item in siblings {
            item.set_reserve_indicator(has_submenu)?;
        }
        Ok(())
    }

    fn item_row(
        &mut self,
        iter: ColumnIter,
        context: &crate::cell_area::CellAreaContext,
        has_submenu: &mut bool,
    ) -> Result<ComboPopupRow, ColumnComboError> {
        let view = CellView::new_with_context(&self.area, context)?;
        view.set_model(Some(self.model))?;
        view.set_displayed_row(Some(&self.model.get_path(&iter)?))?;
        let host = self.combo.0.render_context.borrow().clone();
        if let Some(mut host) = host {
            host.widget = view.widget();
            view.set_render_context(Some(host))?;
        }
        let children = self.model.iter_has_child(&iter)?;
        view.set_draw_sensitive(children)?;
        view.widget().show()?;
        let item = MenuItem::new()?;
        item.button().set_child(Some(&OwnedWidget::new(view)))?;
        if children {
            let submenu = Menu::new(&self.popup.environment)?;
            self.level(&submenu, Some(iter))?;
            item.set_submenu(Some(&submenu))?;
            *has_submenu = true;
        }
        self.area
            .apply_attributes(self.model, &iter, false, false)?;
        let sensitive = area_sensitive(&self.area);
        item.widget().set_sensitive(children || sensitive)?;
        let weak = Rc::downgrade(&self.combo.0);
        let model = self.model.clone();
        let activation = item.connect_activate(move |item| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let combo = ComboBox(inner);
            if item.get_submenu().is_some()
                || !item.widget().is_sensitive()
                || !combo
                    .get_model()
                    .is_some_and(|current| current.same_model(&model))
                || !model.iter_is_valid(&iter)
            {
                return;
            }
            let result = combo.select_user(iter).and_then(|()| combo.popdown());
            combo.record(result);
        });
        Ok(ComboPopupRow {
            iter,
            item,
            has_view: true,
            activation: Some(activation),
        })
    }

    // Without span columns items flow left to right and wrap; with spans each item takes the
    // first free cell scanning rows top to bottom, like GTK's wrapped combo menus.
    fn grid_position(
        &self,
        occupied: &[[u32; 4]],
        cols: u32,
        rows: u32,
    ) -> Result<[u32; 4], ColumnComboError> {
        let wrap = u32::try_from(self.combo.get_wrap_width()).unwrap_or(u32::MAX);
        if cols == 0 || rows == 0 || cols > wrap {
            return Err(ColumnComboError::InvalidColumn);
        }
        let (mut x, mut y) = (0, 0);
        if self.combo.get_row_span_column().is_none()
            && self.combo.get_column_span_column().is_none()
        {
            if let Some(previous) = occupied.last() {
                x = previous[1];
                y = previous[2];
            }
            if x + cols > wrap {
                x = 0;
                y += 1;
            }
            return Ok([x, x + cols, y, y + rows]);
        }
        loop {
            if x + cols > wrap {
                x = 0;
                y += 1;
            }
            let intersects = occupied.iter().any(|other| {
                x + cols > other[0] && x < other[1] && y + rows > other[2] && y < other[3]
            });
            if !intersects {
                return Ok([x, x + cols, y, y + rows]);
            }
            x += 1;
        }
    }
}

fn combo_popup_span(
    model: &ColumnModel,
    iter: &ColumnIter,
    column: Option<usize>,
) -> Result<u32, ColumnComboError> {
    let Some(column) = column else {
        return Ok(1);
    };
    match model.get_value(iter, column)? {
        ColumnValue::I32(value) if value > 0 => Ok(value as u32),
        _ => Err(ColumnComboError::InvalidColumn),
    }
}

impl ComboBox {
    // Keeps popup item sensitivity in step with cell data applied for their rows.
    fn update_popup_row_sensitivity(
        &self,
        request: &CellAreaApply,
    ) -> Result<(), ColumnComboError> {
        if !self
            .get_model()
            .is_some_and(|model| model.same_model(&request.model))
        {
            return Ok(());
        }
        let popup = self.0.popup.borrow().clone();
        let Some(popup) = popup else {
            return Ok(());
        };
        let items: Vec<_> = popup
            .rows
            .borrow()
            .iter()
            .filter(|row| row.iter == request.iter && row.has_view)
            .map(|row| row.item.clone())
            .collect();
        let Some(area) = self.cell_area().filter(|_| !items.is_empty()) else {
            return Ok(());
        };
        let sensitive = area_sensitive(&area);
        for item in items {
            item.widget()
                .set_sensitive(item.get_submenu().is_some() || sensitive)?;
        }
        Ok(())
    }

    fn ensure_popup(&self) -> Result<Rc<ComboPopup>, ColumnComboError> {
        if let Some(popup) = self.0.popup.borrow().clone() {
            return Ok(popup);
        }
        let environment = MenuEnvironment::default();
        let menu = Menu::new(&environment)?;
        menu.attach_to_widget(&self.widget(), None)?;
        menu.set_property(
            crate::menu::MenuProperty::MenuTypeHint,
            crate::menu::MenuPropertyValue::TypeHint(crate::gdk_window::GdkWindowTypeHint::Combo),
        )?;
        menu.set_title(self.get_title().as_deref())?;
        let weak = Rc::downgrade(&self.0);
        menu.widget().connect_changed(move |change| {
            if matches!(change, WidgetChange::Visible(_) | WidgetChange::Destroyed) {
                if let Some(inner) = weak.upgrade() {
                    ComboBox(inner).notify(ComboProperty::PopupShown);
                }
            }
        })?;
        let popup = Rc::new(ComboPopup {
            menu,
            scroll_handler: Cell::new(None),
            environment,
            rows: RefCell::new(Vec::new()),
            stamp: Cell::new(None),
            building: Cell::new(false),
            dirty: Cell::new(false),
            native: RefCell::new(None),
        });
        self.0.popup.replace(Some(popup.clone()));
        Ok(popup)
    }

    fn invalidate_popup(&self) {
        let generation = self.0.render_generation.get();
        self.0.render_generation.set(generation + 1);
    }

    // Cell data callbacks can edit the model while rows are built; a nested request marks the
    // popup dirty and the build repeats.
    fn refresh_popup(&self) -> Result<(), ColumnComboError> {
        let popup = self.ensure_popup()?;
        if popup.building.replace(true) {
            popup.dirty.set(true);
            self.0.pending_sync.set(true);
            return Ok(());
        }
        let result = loop {
            popup.dirty.set(false);
            let result = self.refresh_popup_contents(&popup);
            if !popup.dirty.get() {
                break result;
            }
        };
        popup.building.set(false);
        result
    }

    // Rows are built into a staged menu and then moved into the live one.
    fn refresh_popup_contents(&self, popup: &ComboPopup) -> Result<(), ColumnComboError> {
        let model = self.get_model();
        let wrap = self.get_wrap_width();
        let stamp = ComboPopupStamp {
            model_generation: self.0.model_generation.get(),
            model_revision: model.as_ref().map(ColumnModel::revision),
            layout_revision: self.0.layout.revision(),
            wrap,
            row_span: self.get_row_span_column().filter(|_| wrap > 0),
            column_span: self.get_column_span_column().filter(|_| wrap > 0),
            tearoffs: self.get_add_tearoffs(),
            render_generation: self.0.render_generation.get(),
        };
        if popup.stamp.get() == Some(stamp) {
            return Ok(());
        }
        let Some(area) = self.cell_area() else {
            return Ok(());
        };
        let staged = Menu::new(&popup.environment)?;
        if self.get_add_tearoffs() {
            let item = crate::menu::TearoffMenuItem::new()?;
            item.widget().show()?;
            if wrap > 0 {
                let wrap = u32::try_from(wrap).unwrap_or(u32::MAX);
                staged.attach(&item.menu_item(), 0, wrap, 0, 1)?;
            } else {
                staged.shell().append(&item.menu_item())?;
            }
        }
        let rows = match &model {
            Some(model) => {
                let mut build = ComboPopupBuild {
                    combo: self,
                    popup,
                    model,
                    area,
                    rows: Vec::new(),
                };
                build.level(&staged, None)?;
                build.rows
            }
            None => Vec::new(),
        };
        popup.stamp.set(None);
        let shell = popup.menu.shell();
        for item in shell.items() {
            shell.remove(&item)?;
        }
        let grid = staged.attachments();
        for item in staged.shell().items() {
            let item = staged.shell().remove(&item)?;
            shell.append(&item)?;
            if let Some(rect) = grid.iter().find(|rect| rect.item == item.id()) {
                popup
                    .menu
                    .attach(&item, rect.left, rect.right, rect.top, rect.bottom)?;
            }
        }
        let retired = popup.rows.replace(rows);
        drop(retired);
        popup.stamp.set(Some(stamp));
        Ok(())
    }

    pub fn popup_menu(&self) -> Result<Menu, ColumnComboError> {
        self.refresh_popup()?;
        Ok(self.ensure_popup()?.menu.clone())
    }

    pub fn get_popup_shown(&self) -> bool {
        self.0.popup.borrow().as_ref().is_some_and(|popup| {
            !popup.menu.widget().is_destroyed() && popup.menu.widget().is_visible()
        })
    }

    pub fn set_cell_render_context(
        &self,
        context: Option<crate::cell_renderer::CellRenderContext>,
    ) -> Result<(), ColumnComboError> {
        self.invalidate_popup();
        self.0.render_context.replace(context.clone());
        if let Some(view) = &self.0.cell_view {
            let host = context.map(|mut host| {
                host.widget = view.widget();
                host
            });
            view.set_render_context(host)?;
        }
        self.refresh_popup()
    }

    /// Bind the realized popup Window and its transient parent, which must own this combo's
    /// toplevel; fonts, cell context and native services stay explicit. No grabs are created.
    pub fn bind_popup_native(
        &self,
        native: &crate::window::WindowNative,
        parent: &crate::window::Window,
        context: &crate::context::MainContext,
    ) -> Result<MenuNativePopup, ColumnComboError> {
        self.refresh_popup()?;
        let popup = self.ensure_popup()?;
        if !self
            .widget()
            .get_toplevel()?
            .shares_state_with(&parent.widget())
        {
            return Err(ColumnComboError::UnrelatedWindow);
        }
        native
            .owner()
            .set_transient_for(Some(parent))
            .map_err(ColumnComboError::Transient)?;
        let binding = MenuNativePopup::bind(&popup.menu, native, context)?;
        popup.native.replace(Some(binding.clone()));
        Ok(binding)
    }

    /// A mapped combo emits the popup signal, as gtk_combo_box_popup does.
    pub fn popup(&self) -> Result<(), ColumnComboError> {
        if !self.widget().get_mapped() {
            return Ok(());
        }
        self.emit_popup()
    }

    /// The popup action signal: handlers, then gtk_combo_box_real_popup, which opens the popup
    /// for the current event device or else the display's default pointer.
    pub fn emit_popup(&self) -> Result<(), ColumnComboError> {
        self.0.popup_requested.emit(self);
        if self.widget().is_destroyed() {
            return Ok(());
        }
        let runtime = self.widget().current_event_runtime()?;
        let device = runtime
            .as_ref()
            .and_then(crate::context::EventRuntime::get_current_event_device)
            .or_else(|| {
                let window = self.widget().get_window()?;
                let display = window.get_display().native_display()?;
                display.get_default_seat()?.get_pointer()
            });
        match device {
            Some(device) => self.popup_for_device(&device),
            None if self.widget().get_realized() => self.show_popup(),
            None => Ok(()),
        }
    }

    /// The popdown action signal: handlers, then gtk_combo_box_real_popdown, which closes a shown
    /// popup and returns whether it did; handler return values are not accumulated.
    pub fn emit_popdown(&self) -> Result<bool, ColumnComboError> {
        self.0.popdown_requested.emit_all(self);
        if self.widget().is_destroyed() || !self.get_popup_shown() {
            return Ok(false);
        }
        self.popdown()?;
        Ok(true)
    }

    pub fn connect_popup(&self, callback: impl Fn(&ComboBox) + 'static) -> HandlerId {
        self.0.popup_requested.connect(callback)
    }

    pub fn connect_popdown(&self, callback: impl Fn(&ComboBox) -> bool + 'static) -> HandlerId {
        self.0.popdown_requested.connect(callback)
    }

    pub fn disconnect_popup_signal(&self, handler: HandlerId) -> bool {
        self.0.popup_requested.disconnect(handler) || self.0.popdown_requested.disconnect(handler)
    }

    // The width of the combo gadget's content box (allocation inside margin, border, padding).
    fn content_width(&self) -> Result<i32, ColumnComboError> {
        fn native(error: impl std::error::Error + 'static) -> ColumnComboError {
            ColumnComboError::Menu(crate::menu::menu_native_error(error))
        }
        let style = self
            .widget()
            .get_style_context()
            .map_err(native)?
            .capture()
            .map_err(native)?
            .computed();
        let content = crate::css_paint::css_gadget_content(style, self.widget().allocation())
            .map_err(native)?;
        Ok(content.width)
    }

    // The bin child the menu is anchored to: the cell view or the entry.
    fn popup_anchor(&self) -> WidgetState {
        match (&self.0.cell_view, &self.0.entry) {
            (Some(view), _) => view.widget(),
            (None, Some(entry)) => entry.widget(),
            (None, None) => self.widget(),
        }
    }

    // The menu is at least as wide as the combo content; a fixed width uses the minimum request.
    fn update_popup_width(&self) -> Result<(), ColumnComboError> {
        let popup = self.0.popup.borrow().clone();
        let Some(popup) = popup else {
            return Ok(());
        };
        let menu = popup.menu.widget();
        menu.set_size_request(-1, -1)
            .map_err(ColumnComboError::Layout)?;
        if self.get_wrap_width() > 0 {
            return Ok(());
        }
        let request = menu
            .get_preferred_width()
            .map_err(ColumnComboError::Class)?;
        let preferred = if self.get_popup_fixed_width() {
            request.minimum
        } else {
            request.natural
        };
        let width = self.content_width()?.max(preferred);
        menu.set_size_request(width, -1)
            .map_err(ColumnComboError::Layout)?;
        Ok(())
    }

    fn show_popup(&self) -> Result<(), ColumnComboError> {
        self.refresh_popup()?;
        let popup = self.ensure_popup()?;
        if popup.menu.widget().is_visible() {
            return Ok(());
        }
        if let Some(index) = self.get_active()? {
            popup.menu.set_active(index)?;
        }
        self.update_popup_width()?;
        self.place_popup(&popup)
    }

    // gtk_combo_box_menu_popup: wrapped or cell-less menus drop below the bin child and flip;
    // otherwise the active row is laid over the bin child and placement feedback scrolls it.
    fn place_popup(&self, popup: &ComboPopup) -> Result<(), ColumnComboError> {
        use crate::gdk_window::{GdkAnchorHints, GdkGravity};
        use crate::menu::{MenuProperty, MenuPropertyValue};
        if let Some(handler) = popup.scroll_handler.take() {
            popup.menu.disconnect_popped_up(handler);
        }
        let menu = &popup.menu;
        let anchor = self.popup_anchor();
        if self.get_wrap_width() > 0 || self.0.cell_view.is_none() {
            let hints = GdkAnchorHints::FLIP_Y
                .union(GdkAnchorHints::SLIDE)
                .union(GdkAnchorHints::RESIZE);
            menu.set_property(
                MenuProperty::AnchorHints,
                MenuPropertyValue::AnchorHints(hints),
            )?;
            menu.set_property(MenuProperty::RectAnchorDx, MenuPropertyValue::Integer(0))?;
            menu.popup_at_widget(&anchor, GdkGravity::SouthWest, GdkGravity::NorthWest)?;
            return Ok(());
        }
        let items = menu.shell().items();
        let shown = |item: &MenuItem| item.widget().is_visible();
        let active = menu
            .get_active()
            .filter(shown)
            .or_else(|| items.iter().find(|item| shown(item)).cloned());
        let mut dy = COMBO_MENU_ANCHOR_DY;
        if let Some(active) = &active {
            let height = |item: &MenuItem| {
                item.widget()
                    .get_preferred_height()
                    .map(|size| size.minimum)
                    .map_err(ColumnComboError::Class)
            };
            for item in items.iter().take_while(|item| item.id() != active.id()) {
                if shown(item) {
                    dy -= height(item)?;
                }
            }
            dy -= height(active)? / 2;
        }
        // gtk_combo_box_menu_popup selects the active row's item before placing it over the
        // combo, so the keyboard starts from the current row.
        if let Some(active) = &active {
            menu.shell().select_item(active)?;
        }
        menu.set_property(
            MenuProperty::AnchorHints,
            MenuPropertyValue::AnchorHints(GdkAnchorHints::SLIDE.union(GdkAnchorHints::RESIZE)),
        )?;
        menu.set_property(MenuProperty::RectAnchorDy, MenuPropertyValue::Integer(dy))?;
        let weak = Rc::downgrade(&self.0);
        let handler = menu.connect_popped_up(move |event| {
            if let Err(error) = event.menu.update_scroll_offset(&event.geometry) {
                if let Some(inner) = weak.upgrade() {
                    ComboBox(inner).record(Err(error.into()));
                }
            }
        });
        popup.scroll_handler.set(Some(handler));
        menu.popup_at_widget(&anchor, GdkGravity::West, GdkGravity::NorthWest)?;
        Ok(())
    }

    pub fn popup_for_device(
        &self,
        device: &crate::gdk_device::GdkDevice,
    ) -> Result<(), ColumnComboError> {
        if !self.widget().get_realized() {
            return Ok(());
        }
        if self
            .widget()
            .get_window()
            .is_none_or(|window| window.get_display() != device.get_display())
        {
            return Err(ColumnComboError::UnrelatedWindow);
        }
        self.show_popup()
    }

    pub fn popdown(&self) -> Result<(), ColumnComboError> {
        let popup = self.0.popup.borrow().clone();
        let Some(popup) = popup else {
            return Ok(());
        };
        let native = popup.native.borrow().clone();
        match native {
            Some(native) => native.popdown()?,
            None => popup.menu.popdown()?,
        }
        Ok(())
    }
}

const COLUMN_COMBO_SIGNALS: [ColumnSignalKind; 5] = [
    ColumnSignalKind::RowChanged,
    ColumnSignalKind::RowDeleted,
    ColumnSignalKind::RowInserted,
    ColumnSignalKind::RowsReordered,
    ColumnSignalKind::RowHasChildToggled,
];

fn column_combo_string_column(model: &ColumnModel, column: usize) -> Result<(), ColumnComboError> {
    if model.get_column_type(column)? == ColumnType::String {
        Ok(())
    } else {
        Err(ColumnComboError::InvalidColumn)
    }
}

fn column_combo_integer_column(model: &ColumnModel, column: usize) -> Result<(), ColumnComboError> {
    if model.get_column_type(column)? == ColumnType::I32 {
        Ok(())
    } else {
        Err(ColumnComboError::InvalidColumn)
    }
}

fn column_combo_text(
    model: &ColumnModel,
    iter: &ColumnIter,
    column: usize,
) -> Result<Option<String>, ColumnComboError> {
    match model.get_value(iter, column)? {
        ColumnValue::String(value) => Ok(value),
        _ => Err(ColumnComboError::InvalidColumn),
    }
}
