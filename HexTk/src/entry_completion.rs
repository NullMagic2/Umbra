//! Module: hex_toolkit::entry_completion
//! Purpose: Own model-backed completion matching and explicit Entry selection/insertion.
//! Created: 2026-10-25
//! Architecture: ColumnModel owns rows; Entry owns editable text. Completion keeps a weak
//! Entry attachment, its CellArea and typed callbacks. Entry edits drive matching; the popup
//! is GTK's combo-hinted popup Window: an etched Frame around a box holding the match TreeView
//! (in a ScrolledWindow) and the action TreeView, placed and grabbed as GTK does.
//! Refilter timeouts and the inline check idle run on the Entry's runtime timers.
//! Reference: GTK3.24.52 gtkentrycompletion.c, GTK authors, LGPL-2.0-or-later.

use crate::cell_area::{CellArea, CellAreaError, CellAreaSource};
use crate::cell_renderer::{
    CellLayout, CellRenderContext, CellRendererError, CellRendererText, CellTextServices,
};
use crate::column_store::{
    ColumnIter, ColumnListStore, ColumnModel, ColumnSignalKind, ColumnStoreError, ColumnType,
    ColumnValue,
};
use crate::entry::{Entry, EntryError, EntryProperty, WeakEntry};
use crate::frame::{Frame, FrameError, FrameShadowType, FrameSlot};
use crate::gdk_event::GdkEvent;
use crate::geometry::{GdkRectangle, PixelRect};
use crate::scrolled_window::{
    ScrolledWindow, ScrolledWindowError, ScrolledWindowPolicies, ScrolledWindowPolicy,
};
use crate::signal::{HandledSignal, HandlerId, Signal};
use crate::tree_path::TreePath;
use crate::tree_view::{TreeView, TreeViewError};
use crate::tree_view_column::{TreeColumnError, TreeViewColumn};
use crate::widget::{WidgetClassError, WidgetError, WidgetEventKind, WidgetState};
use crate::widget_box::{WidgetBox, WidgetBoxError};
use crate::widget_layout::WidgetLayoutError;
use crate::widget_object::OwnedWidget;
use crate::window::{Window, WindowError, WindowTransientError, WindowType};
use crate::window_group::{WindowEnvironment, WindowGroupError};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

#[derive(Debug)]
pub enum CompletionError {
    Model(ColumnStoreError),
    Entry(EntryError),
    Cell(CellRendererError),
    Area(CellAreaError),
    Widget(WidgetError),
    WidgetClass(WidgetClassError),
    Layout(WidgetLayoutError),
    Window(WindowError),
    Transient(WindowTransientError),
    Group(WindowGroupError),
    View(TreeViewError),
    Column(TreeColumnError),
    Scrolled(ScrolledWindowError),
    Frame(FrameError),
    Container(WidgetBoxError),
    /// Style, font or native placement services failed or are missing.
    Service(String),
    MissingEntry,
    MissingModel,
    MissingTextColumn,
    InvalidColumn,
    /// A match or action index is out of range, or a popup child could not be packed.
    Limit,
    /// A capture row no longer exists in its model.
    Stale,
    Reentered,
}

macro_rules! completion_error_from {
    ($($source:ty => $variant:ident),*) => {$(
        impl From<$source> for CompletionError {
            fn from(value: $source) -> Self {
                Self::$variant(value)
            }
        }
    )*};
}

completion_error_from!(
    ColumnStoreError => Model,
    WidgetError => Widget,
    EntryError => Entry,
    CellRendererError => Cell,
    CellAreaError => Area,
    WidgetClassError => WidgetClass,
    WidgetLayoutError => Layout,
    WindowError => Window,
    WindowTransientError => Transient,
    WindowGroupError => Group,
    TreeViewError => View,
    TreeColumnError => Column,
    ScrolledWindowError => Scrolled,
    FrameError => Frame,
    WidgetBoxError => Container
);

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionMatch {
    pub iter: ColumnIter,
    pub text: String,
}

/// The match set computed for one Entry text, bound to the model it was read from.
#[derive(Clone)]
pub struct CompletionCapture {
    model: ColumnModel,
    key: String,
    matches: Vec<CompletionMatch>,
    popup_requested: bool,
}

impl CompletionCapture {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn matches(&self) -> &[CompletionMatch] {
        &self.matches
    }

    pub fn popup_requested(&self) -> bool {
        self.popup_requested
    }
}

pub struct CompletionMatchRequest {
    pub model: ColumnModel,
    pub iter: ColumnIter,
    pub key: String,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionPrefixRequest {
    pub key: String,
    pub prefix: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionAction {
    pub text: String,
    pub markup: bool,
}

/// An action-activated emission: GTK's signal takes any index, so the action is None for an
/// index outside the current actions.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CompletionActionActivated {
    pub index: i32,
    pub action: Option<CompletionAction>,
}

/// GtkEntryCompletion's writable notifying properties (cell-area is construct-only). As in
/// gtkentrycompletion.c each setter notifies once per real change and never for equal values.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EntryCompletionProperty {
    Model,
    MinimumKeyLength,
    TextColumn,
    InlineCompletion,
    PopupCompletion,
    PopupSetWidth,
    PopupSingleMatch,
    InlineSelection,
}

impl EntryCompletionProperty {
    pub fn name(self) -> &'static str {
        match self {
            Self::Model => "model",
            Self::MinimumKeyLength => "minimum-key-length",
            Self::TextColumn => "text-column",
            Self::InlineCompletion => "inline-completion",
            Self::PopupCompletion => "popup-completion",
            Self::PopupSetWidth => "popup-set-width",
            Self::PopupSingleMatch => "popup-single-match",
            Self::InlineSelection => "inline-selection",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CompletionPopupNotification {
    pub property: &'static str,
    pub value: bool,
}

pub trait EntryCompletionClass {
    fn match_selected(&self, _: &EntryCompletion, _: &CompletionMatchRequest) -> bool {
        false
    }

    fn cursor_on_match(&self, _: &EntryCompletion, _: &CompletionMatchRequest) -> bool {
        false
    }

    fn insert_prefix(&self, _: &EntryCompletion, _: &CompletionPrefixRequest) -> bool {
        false
    }

    fn action_activated(&self, _: &EntryCompletion, _: &CompletionActionActivated) {}

    fn no_matches(&self, _: &EntryCompletion, _: &CompletionCapture) {}
}

pub type CompletionMatcher = Rc<dyn Fn(&CompletionMatchRequest) -> bool>;

struct CompletionEntryBinding {
    entry: WeakEntry,
    notify: Option<HandlerId>,
    activate: Option<HandlerId>,
    focus_out: Option<HandlerId>,
}

impl Drop for CompletionEntryBinding {
    fn drop(&mut self) {
        let Some(entry) = self.entry.upgrade() else {
            return;
        };
        if let Some(handler) = self.notify.take() {
            entry.disconnect_property_notify(handler);
        }
        if let Some(handler) = self.activate.take() {
            entry.disconnect_activate(handler);
        }
        if let Some(handler) = self.focus_out.take() {
            entry.widget().disconnect_event(handler);
        }
    }
}

/// Row signal handlers on the source model, standing in for the filter model's observers.
struct CompletionSourceObserver {
    model: ColumnModel,
    handlers: Vec<(ColumnSignalKind, HandlerId)>,
}

impl Drop for CompletionSourceObserver {
    fn drop(&mut self) {
        for (kind, handler) in self.handlers.drain(..) {
            self.model.disconnect(kind, handler);
        }
    }
}

/// The widgets gtk_entry_completion_constructed builds. The Window is rebuilt in the Entry
/// toplevel's environment when that differs; the grab is held only while the popup is shown.
struct CompletionPopup {
    window: RefCell<Window>,
    vbox: WidgetBox,
    scrolled: ScrolledWindow,
    tree_view: TreeView,
    column: TreeViewColumn,
    action_view: TreeView,
    action_store: ColumnListStore,
    action_renderer: CellRendererText,
    capture: RefCell<Option<CompletionCapture>>,
    grab: RefCell<Option<CompletionGrab>>,
    ignore_enter: Cell<bool>,
    first_selection_change: Cell<bool>,
}

impl Drop for CompletionPopup {
    fn drop(&mut self) {
        drop(self.grab.borrow_mut().take());
        self.window.borrow().widget().destroy();
    }
}

/// GTK's has_grab: the toolkit (device or group) grab on the popup Window and, for a native
/// popup, the seat's pointer and touch grab. Dropping it releases both.
struct CompletionGrab {
    window: WidgetState,
    device: Option<crate::gdk_device::GdkDevice>,
    seat: Option<(crate::gdk_device::GdkSeat, crate::x11_worker::X11Worker)>,
}

impl Drop for CompletionGrab {
    fn drop(&mut self) {
        if let Some((seat, worker)) = self.seat.take() {
            let _ = worker.wait_native(seat.ungrab());
        }
        let _ = match &self.device {
            Some(device) => crate::window_group::device_grab_remove(&self.window, device)
                .map_err(|error| format!("{error:?}")),
            None => self
                .window
                .grab_remove()
                .map_err(|error| format!("{error:?}")),
        };
    }
}

struct CompletionInner {
    model: RefCell<Option<ColumnModel>>,
    source_observer: RefCell<Option<CompletionSourceObserver>>,
    entry: RefCell<Option<WeakEntry>>,
    entry_binding: RefCell<Option<CompletionEntryBinding>>,
    has_completion: Cell<bool>,
    text_column: Cell<Option<usize>>,
    area: CellArea,
    layout: CellLayout,
    action_services: RefCell<Option<CellTextServices>>,
    renderer: RefCell<Option<CellRendererText>>,
    minimum: Cell<usize>,
    inline_completion: Cell<bool>,
    inline_selection: Cell<bool>,
    popup_completion: Cell<bool>,
    popup_set_width: Cell<bool>,
    popup_single_match: Cell<bool>,
    matcher: RefCell<Option<CompletionMatcher>>,
    class: RefCell<Option<Rc<dyn EntryCompletionClass>>>,
    actions: RefCell<Vec<CompletionAction>>,
    prefix: RefCell<Option<String>>,
    /// case_normalized_key: the last filtered key text; it outlives the filter model.
    last_key: RefCell<Option<String>>,
    filtered: RefCell<Option<CompletionCapture>>,
    selected: HandledSignal<CompletionMatchRequest>,
    cursor: HandledSignal<CompletionMatchRequest>,
    insert: HandledSignal<CompletionPrefixRequest>,
    activated: Signal<CompletionActionActivated>,
    no_matches: Signal<CompletionCapture>,
    busy: Cell<bool>,
    changed_blocked: Cell<bool>,
    popup: CompletionPopup,
    popup_notifications: Signal<CompletionPopupNotification>,
    property_notify: Signal<EntryCompletionProperty>,
    popup_error: RefCell<Option<String>>,
    timeout: RefCell<Option<crate::context::RuntimeTimer>>,
    check: RefCell<Option<crate::context::RuntimeTimer>>,
    check_pending: Cell<bool>,
    current: Cell<i32>,
}

/// current_selected with no popup row selected.
const NO_ROW: i32 = -1;
/// GTK's PAGE_STEP for Page_Up/Page_Down over completion rows.
const COMPLETION_PAGE_STEP: i32 = 14;
const KEY_TAB: u32 = 0xff09;
const KEY_KP_TAB: u32 = 0xff89;
const KEY_ISO_LEFT_TAB: u32 = 0xfe20;
const KEY_RETURN: u32 = 0xff0d;
const KEY_KP_ENTER: u32 = 0xff8d;
const KEY_ISO_ENTER: u32 = 0xfe34;
const KEY_ESCAPE: u32 = 0xff1b;
const KEY_LEFT: u32 = 0xff51;
const KEY_UP: u32 = 0xff52;
const KEY_RIGHT: u32 = 0xff53;
const KEY_DOWN: u32 = 0xff54;
const KEY_PAGE_UP: u32 = 0xff55;
const KEY_PAGE_DOWN: u32 = 0xff56;
const KEY_KP_LEFT: u32 = 0xff96;
const KEY_KP_UP: u32 = 0xff97;
const KEY_KP_RIGHT: u32 = 0xff98;
const KEY_KP_DOWN: u32 = 0xff99;

/// Columns of GTK's action store: the action text and whether it is markup.
const ACTION_TEXT_COLUMN: usize = 0;
const ACTION_MARKUP_COLUMN: usize = 1;
/// The tree view style property GTK adds to each completion row height.
const VERTICAL_SEPARATOR_PROPERTY: &str = "vertical-separator";
/// Divisor centering the Entry request in its allocation and splitting the workarea.
const HALF: i64 = 2;

/// GTK's COMPLETION_TIMEOUT between the last key change and the refilter/popup pass.
const COMPLETION_TIMEOUT_MS: u64 = 300;
/// G_PRIORITY_HIGH, the inline-completion check idle priority.
const COMPLETION_CHECK_PRIORITY: i32 = -100;

struct BusyGuard<'a>(&'a Cell<bool>);

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

#[derive(Clone)]
pub struct EntryCompletion(Rc<CompletionInner>);

impl EntryCompletion {
    pub fn new() -> Result<Self, CompletionError> {
        Self::new_with_area(CellLayout::new())
    }

    pub fn new_with_area(source: impl Into<CellAreaSource>) -> Result<Self, CompletionError> {
        let area = source.into().resolve()?;
        let layout = area.layout();
        let popup = build_popup(&area)?;
        let completion = Self(Rc::new(CompletionInner {
            model: RefCell::new(None),
            source_observer: RefCell::new(None),
            entry: RefCell::new(None),
            entry_binding: RefCell::new(None),
            has_completion: Cell::new(false),
            text_column: Cell::new(None),
            area,
            layout,
            action_services: RefCell::new(None),
            renderer: RefCell::new(None),
            minimum: Cell::new(1),
            inline_completion: Cell::new(false),
            inline_selection: Cell::new(false),
            popup_completion: Cell::new(true),
            popup_set_width: Cell::new(true),
            popup_single_match: Cell::new(true),
            matcher: RefCell::new(None),
            class: RefCell::new(None),
            actions: RefCell::new(Vec::new()),
            prefix: RefCell::new(None),
            last_key: RefCell::new(None),
            filtered: RefCell::new(None),
            selected: HandledSignal::new(),
            cursor: HandledSignal::new(),
            insert: HandledSignal::new(),
            activated: Signal::new(),
            no_matches: Signal::new(),
            busy: Cell::new(false),
            changed_blocked: Cell::new(false),
            popup,
            popup_notifications: Signal::new(),
            property_notify: Signal::new(),
            popup_error: RefCell::new(None),
            timeout: RefCell::new(None),
            check: RefCell::new(None),
            check_pending: Cell::new(false),
            current: Cell::new(NO_ROW),
        }));
        completion.connect_popup()?;
        Ok(completion)
    }

    pub fn same_completion(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    fn class(&self) -> Option<Rc<dyn EntryCompletionClass>> {
        self.0.class.borrow().clone()
    }

    pub fn set_class(&self, class: Option<Rc<dyn EntryCompletionClass>>) {
        self.0.prefix.take();
        drop(self.0.class.replace(class));
    }

    pub fn set_entry(&self, entry: Option<&Entry>) -> Result<(), CompletionError> {
        if entry.is_some_and(|entry| entry.widget().is_destroyed()) {
            return Err(CompletionError::Widget(WidgetError::Destroyed));
        }
        self.0.prefix.take();
        self.dismiss_popup();
        drop(self.0.timeout.take());
        drop(self.0.check.take());
        self.0.check_pending.set(false);
        let binding = entry.map(|entry| self.bind_entry(entry)).transpose()?;
        self.0.has_completion.set(false);
        self.0.entry.replace(entry.map(Entry::downgrade));
        drop(self.0.entry_binding.replace(binding));
        Ok(())
    }

    fn bind_entry(&self, entry: &Entry) -> Result<CompletionEntryBinding, CompletionError> {
        let mut binding = CompletionEntryBinding {
            entry: entry.downgrade(),
            notify: None,
            activate: None,
            focus_out: None,
        };
        let weak = Rc::downgrade(&self.0);
        binding.notify = Some(entry.connect_property_notify(move |event| {
            let Some(inner) = weak.upgrade() else { return };
            if inner.inline_completion.get()
                && matches!(
                    event.property,
                    EntryProperty::CursorPosition | EntryProperty::SelectionBound
                )
            {
                inner.has_completion.set(false);
            }
        }));
        let weak = Rc::downgrade(&self.0);
        binding.activate = Some(entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                EntryCompletion(inner).accept_inline();
            }
        }));
        let weak = Rc::downgrade(&self.0);
        binding.focus_out = Some(entry.widget().connect_specific_event(
            crate::widget::WidgetEventKind::FocusOut,
            move |_| {
                if let Some(inner) = weak.upgrade() {
                    // accept_completion_callback, then gtk_entry_focus_out's popdown.
                    let completion = EntryCompletion(inner);
                    completion.accept_inline();
                    completion.dismiss_popup();
                }
                false
            },
        )?);
        Ok(binding)
    }

    // Activation or focus loss accepts a pending inline prefix by moving the cursor to the end.
    fn accept_inline(&self) {
        if !self.get_inline_completion() || !self.0.has_completion.get() {
            return;
        }
        if let Some(entry) = self.get_entry() {
            entry.editable().set_position(None);
        }
    }

    pub fn get_entry(&self) -> Option<Entry> {
        self.0.entry.borrow().as_ref().and_then(WeakEntry::upgrade)
    }

    fn live_entry(&self) -> Result<Entry, CompletionError> {
        let entry = self.get_entry().ok_or(CompletionError::MissingEntry)?;
        if entry.widget().is_destroyed() {
            return Err(CompletionError::Widget(WidgetError::Destroyed));
        }
        Ok(entry)
    }

    pub fn get_model(&self) -> Option<ColumnModel> {
        self.0.model.borrow().clone()
    }

    /// gtk_entry_completion_set_model: None clears the view, pops down, drops the filter without
    /// notify; a model refilters with the last key, always notifies and resizes a shown popup.
    pub fn set_model(&self, model: Option<ColumnModel>) -> Result<(), CompletionError> {
        let Some(model) = model else {
            self.show_matches(None)?;
            self.dismiss_popup();
            self.0.filtered.take();
            drop(self.0.source_observer.replace(None));
            drop(self.0.model.replace(None));
            return Ok(());
        };
        if let Some(column) = self.0.text_column.get() {
            completion_column(&model, column)?;
        }
        self.0.filtered.take();
        let key = self
            .0
            .last_key
            .borrow()
            .clone()
            .filter(|_| self.0.text_column.get().is_some() && !self.0.busy.get());
        let observer = self.observe_source(&model);
        drop(self.0.source_observer.replace(Some(observer)));
        drop(self.0.model.replace(Some(model)));
        match key {
            Some(key) => {
                self.0.busy.set(true);
                let _busy = BusyGuard(&self.0.busy);
                self.filter(key)?;
            }
            None => self.show_matches(None)?,
        }
        self.notify(EntryCompletionProperty::Model);
        if self.popup_shown() {
            self.resize_popup()?;
        }
        Ok(())
    }

    fn observe_source(&self, model: &ColumnModel) -> CompletionSourceObserver {
        let kinds = [
            ColumnSignalKind::RowChanged,
            ColumnSignalKind::RowDeleted,
            ColumnSignalKind::RowHasChildToggled,
            ColumnSignalKind::RowInserted,
            ColumnSignalKind::RowsReordered,
        ];
        let handlers = kinds
            .into_iter()
            .map(|kind| {
                let weak = Rc::downgrade(&self.0);
                let handler = model.connect(kind, move |_| {
                    if let Some(inner) = weak.upgrade() {
                        EntryCompletion(inner).source_changed();
                    }
                });
                (kind, handler)
            })
            .collect();
        CompletionSourceObserver {
            model: model.clone(),
            handlers,
        }
    }

    pub fn get_text_column(&self) -> Option<usize> {
        self.0.text_column.get()
    }

    /// Adds a fresh text cell for each changed column (the property form only changes lookup);
    /// no column (GTK's -1) is refused unchanged, as gtk_entry_completion_set_text_column does.
    pub fn set_text_column(&self, column: Option<usize>) -> Result<(), CompletionError> {
        if !self.set_text_column_property(column)? {
            return Ok(());
        }
        let Some(column) = column else {
            return Ok(());
        };
        let renderer = CellRendererText::new();
        self.0.layout.pack_start(&renderer.renderer(), true)?;
        self.0
            .layout
            .add_attribute(&renderer.renderer(), "text", column)?;
        drop(self.0.renderer.replace(Some(renderer)));
        Ok(())
    }

    /// Returns whether the column changed.
    pub fn set_text_column_property(&self, column: Option<usize>) -> Result<bool, CompletionError> {
        let Some(column) = column else {
            return Ok(false);
        };
        if let Some(model) = self.get_model() {
            completion_column(&model, column)?;
        }
        let column = Some(column);
        if self.0.text_column.get() == column {
            return Ok(false);
        }
        self.0.prefix.take();
        self.0.text_column.set(column);
        self.notify(EntryCompletionProperty::TextColumn);
        Ok(true)
    }

    pub fn cell_layout(&self) -> CellLayout {
        self.0.layout.clone()
    }

    pub fn cell_area(&self) -> CellArea {
        self.0.area.clone()
    }

    /// Explicit font services for the action renderer; markup actions need them to shape.
    pub fn set_action_text_services(&self, services: Option<CellTextServices>) {
        self.0.action_services.replace(services.clone());
        self.0.popup.action_renderer.set_text_services(services);
    }

    pub fn get_minimum_key_length(&self) -> usize {
        self.0.minimum.get()
    }

    pub fn set_minimum_key_length(&self, length: usize) {
        self.0.prefix.take();
        if self.0.minimum.replace(length) != length {
            self.notify(EntryCompletionProperty::MinimumKeyLength);
        }
    }

    pub fn get_inline_completion(&self) -> bool {
        self.0.inline_completion.get()
    }

    pub fn set_inline_completion(&self, value: bool) {
        self.0.prefix.take();
        if self.0.inline_completion.replace(value) != value {
            self.notify(EntryCompletionProperty::InlineCompletion);
        }
    }

    pub fn get_inline_selection(&self) -> bool {
        self.0.inline_selection.get()
    }

    pub fn set_inline_selection(&self, value: bool) {
        self.0.prefix.take();
        if self.0.inline_selection.replace(value) != value {
            self.notify(EntryCompletionProperty::InlineSelection);
        }
    }

    pub fn get_popup_completion(&self) -> bool {
        self.0.popup_completion.get()
    }

    pub fn set_popup_completion(&self, value: bool) -> Result<(), CompletionError> {
        self.set_popup_flag(
            &self.0.popup_completion,
            EntryCompletionProperty::PopupCompletion,
            value,
        )
    }

    pub fn get_popup_set_width(&self) -> bool {
        self.0.popup_set_width.get()
    }

    // Does not change the match set, inline prefix or popup; the next sizing operation reads it.
    pub fn set_popup_set_width(&self, value: bool) {
        if self.0.popup_set_width.replace(value) != value {
            self.notify_popup(EntryCompletionProperty::PopupSetWidth, value);
        }
    }

    pub fn get_popup_single_match(&self) -> bool {
        self.0.popup_single_match.get()
    }

    pub fn set_popup_single_match(&self, value: bool) -> Result<(), CompletionError> {
        self.set_popup_flag(
            &self.0.popup_single_match,
            EntryCompletionProperty::PopupSingleMatch,
            value,
        )
    }

    fn set_popup_flag(
        &self,
        flag: &Cell<bool>,
        property: EntryCompletionProperty,
        value: bool,
    ) -> Result<(), CompletionError> {
        if flag.get() == value {
            return Ok(());
        }
        self.0.prefix.take();
        flag.set(value);
        let refreshed = self.refresh_popup_policy();
        self.notify_popup(property, value);
        refreshed
    }

    fn notify(&self, property: EntryCompletionProperty) {
        self.0.property_notify.emit(&property);
    }

    // Popup flags notify through the generic notify, then the typed popup notification.
    fn notify_popup(&self, property: EntryCompletionProperty, value: bool) {
        self.notify(property);
        self.0
            .popup_notifications
            .emit(&CompletionPopupNotification {
                property: property.name(),
                value,
            });
    }

    pub fn set_match_func(&self, matcher: Option<CompletionMatcher>) {
        self.0.prefix.take();
        drop(self.0.matcher.replace(matcher));
    }

    pub(crate) fn is_processing(&self) -> bool {
        self.0.busy.get()
    }

    /// gtk_entry_completion_changed: with popup completion, restart the refilter timeout on the
    /// Entry's runtime (or refilter at once without one); an emptied key pops down.
    pub(crate) fn entry_changed(&self, entry: &Entry) {
        if self.0.changed_blocked.get() || !self.get_popup_completion() {
            return;
        }
        drop(self.0.timeout.take());
        if self.get_minimum_key_length() > 0 && entry.editable().length() == 0 {
            self.dismiss_popup();
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let scheduled = entry.timing_service().and_then(|service| {
            service
                .timeout(COMPLETION_TIMEOUT_MS, move || {
                    if let Some(inner) = weak.upgrade() {
                        EntryCompletion(inner).run_timeout();
                    }
                })
                .ok()
        });
        match scheduled {
            Some(timer) => drop(self.0.timeout.replace(Some(timer))),
            None => self.run_timeout(),
        }
    }

    /// gtk_entry_completion_timeout: a long-enough key refilters, then the popup opens or closes.
    fn run_timeout(&self) {
        if self.is_processing() {
            return;
        }
        let result = self.live_entry().and_then(|entry| {
            if self.get_model().is_none() || self.0.text_column.get().is_none() {
                return Ok(());
            }
            if entry.editable().length() < self.get_minimum_key_length() {
                self.dismiss_popup();
                return Ok(());
            }
            let capture = self.collect()?;
            self.present_popup(&capture)
        });
        if let Err(error) = result {
            self.0.popup_error.replace(Some(format!("{error:?}")));
        }
    }

    /// completion_insert_text_callback: with inline completion, one high-priority idle refilters
    /// and inserts the common prefix; prefix insertion itself does not schedule another.
    pub(crate) fn entry_inserted(&self, entry: &Entry) {
        if !self.get_inline_completion() || self.is_processing() || self.0.check_pending.get() {
            return;
        }
        self.0.check_pending.set(true);
        let weak = Rc::downgrade(&self.0);
        let scheduled = entry.timing_service().and_then(|service| {
            service
                .timeout_full(COMPLETION_CHECK_PRIORITY, 0, move || {
                    if let Some(inner) = weak.upgrade() {
                        EntryCompletion(inner).run_check();
                    }
                })
                .ok()
        });
        match scheduled {
            Some(timer) => drop(self.0.check.replace(Some(timer))),
            None => self.run_check(),
        }
    }

    /// gtk_entry_completion_key_press: Enter and Escape cancel a pending refilter; with the popup
    /// shown, cursor keys walk match then action rows, and Escape, arrows, Tab and Enter close it.
    pub(crate) fn key_press(&self, entry: &Entry, keyval: u32) -> Result<bool, CompletionError> {
        if !self.get_popup_completion() {
            return Ok(false);
        }
        let enter = matches!(keyval, KEY_RETURN | KEY_KP_ENTER | KEY_ISO_ENTER);
        if enter || keyval == KEY_ESCAPE {
            drop(self.0.timeout.take());
        }
        if !self.popup_shown() {
            return Ok(false);
        }
        let Some(capture) = self.0.popup.capture.borrow().clone() else {
            return Ok(false);
        };
        let matches = capture.matches.len() as i32;
        let last = matches + self.0.actions.borrow().len() as i32 - 1;
        let current = self.0.current.get();
        if matches!(
            keyval,
            KEY_UP | KEY_KP_UP | KEY_DOWN | KEY_KP_DOWN | KEY_PAGE_UP | KEY_PAGE_DOWN
        ) {
            let next = match keyval {
                KEY_UP | KEY_KP_UP if current < 0 => last,
                KEY_UP | KEY_KP_UP => current - 1,
                KEY_DOWN | KEY_KP_DOWN if current < last => current + 1,
                KEY_DOWN | KEY_KP_DOWN => NO_ROW,
                KEY_PAGE_UP if current < 0 => last,
                KEY_PAGE_UP if current == 0 => NO_ROW,
                KEY_PAGE_UP if current < matches => (current - COMPLETION_PAGE_STEP).max(0),
                KEY_PAGE_UP => (current - COMPLETION_PAGE_STEP).max(matches - 1),
                _ if current < 0 => 0,
                _ if current < matches - 1 => (current + COMPLETION_PAGE_STEP).min(matches - 1),
                _ if current == last => NO_ROW,
                _ => (current + COMPLETION_PAGE_STEP).min(last),
            };
            self.0.current.set(next);
            self.select_popup_row(next, matches)?;
            let prefix = self.get_completion_prefix();
            if (0..matches).contains(&next) {
                if self.get_inline_selection() {
                    if prefix.is_none() {
                        self.0.prefix.replace(Some(entry.editable().text()));
                    }
                    self.cursor_on_match(&capture, next as usize)?;
                }
            } else if let (true, Some(prefix)) = (self.get_inline_selection(), prefix) {
                self.with_changed_blocked(|| entry.set_text(&prefix))?;
                entry.editable().set_position(None);
            }
            return Ok(true);
        }
        let inline = self.get_inline_selection();
        if matches!(
            keyval,
            KEY_ESCAPE | KEY_LEFT | KEY_KP_LEFT | KEY_RIGHT | KEY_KP_RIGHT
        ) {
            entry.reset_im_context()?;
            self.dismiss_popup();
            let mut handled = current >= 0;
            if handled && inline {
                if keyval == KEY_ESCAPE {
                    let prefix = self.get_completion_prefix().unwrap_or_default();
                    self.with_changed_blocked(|| entry.set_text(&prefix))?;
                }
                if matches!(keyval, KEY_RIGHT | KEY_KP_RIGHT | KEY_ESCAPE) {
                    entry.editable().set_position(None);
                } else {
                    handled = false;
                }
            }
            if inline {
                self.0.prefix.take();
            }
            return Ok(handled);
        }
        if matches!(keyval, KEY_TAB | KEY_KP_TAB | KEY_ISO_LEFT_TAB) {
            entry.reset_im_context()?;
            self.dismiss_popup();
            self.0.prefix.take();
            return Ok(false);
        }
        if !enter {
            return Ok(false);
        }
        entry.reset_im_context()?;
        self.dismiss_popup();
        self.0.prefix.take();
        if current < 0 {
            return Ok(false);
        }
        if current < matches {
            self.select_match(&capture, current as usize)?;
        } else {
            self.activate_action((current - matches) as usize)?;
        }
        Ok(true)
    }

    /// check_completion_callback: complete, then insert_prefix.
    fn run_check(&self) {
        self.0.check_pending.set(false);
        if self.is_processing() || self.get_model().is_none() || self.0.text_column.get().is_none()
        {
            return;
        }
        let result = self.complete().and_then(|_| self.insert_prefix());
        if let Err(error) = result {
            self.0.popup_error.replace(Some(format!("{error:?}")));
        }
    }

    pub fn get_completion_prefix(&self) -> Option<String> {
        self.0.prefix.borrow().clone()
    }

    /// gtk_entry_completion_complete: refilter against the folded key whatever its length, emit
    /// no-matches and refresh a shown popup; inline insertion is a separate insert_prefix step.
    pub fn complete(&self) -> Result<CompletionCapture, CompletionError> {
        let capture = self.collect()?;
        if self.popup_shown() {
            self.resize_popup()?;
        }
        Ok(capture)
    }

    // Both custom and default matchers receive compatibility-decomposed, fully folded keys.
    fn collect(&self) -> Result<CompletionCapture, CompletionError> {
        if self.0.busy.replace(true) {
            return Err(CompletionError::Reentered);
        }
        let _busy = BusyGuard(&self.0.busy);
        let entry = self.live_entry()?;
        let capture = self.filter(entry.editable().text())?;
        if capture.matches.is_empty() {
            self.0.no_matches.emit(&capture);
            if let Some(class) = self.class() {
                class.no_matches(self, &capture);
            }
        }
        Ok(capture)
    }

    /// The filter model's visible function over the source rows for one key text; the result
    /// becomes the current filter and the match view's rows.
    fn filter(&self, text: String) -> Result<CompletionCapture, CompletionError> {
        let model = self.get_model().ok_or(CompletionError::MissingModel)?;
        let column = self
            .0
            .text_column
            .get()
            .ok_or(CompletionError::MissingTextColumn)?;
        completion_column(&model, column)?;
        let matcher = self.0.matcher.borrow().clone();
        let key = completion_key(&text);
        let mut matches = Vec::new();
        for index in 0..model.iter_n_children(None)? {
            let mut iter = ColumnIter::invalid();
            if !model.iter_nth_child(&mut iter, None, index)? {
                break;
            }
            let Some(text) = completion_text(&model, &iter, column)? else {
                continue;
            };
            let request = CompletionMatchRequest {
                model: model.clone(),
                iter,
                key: key.clone(),
                text,
            };
            let accepted = match &matcher {
                Some(matcher) => matcher(&request),
                None => completion_key(&request.text).starts_with(&key),
            };
            if accepted {
                matches.push(CompletionMatch {
                    iter,
                    text: request.text,
                });
            }
        }
        let popup_requested = self.get_popup_completion()
            && (matches.len() > 1
                || (self.get_popup_single_match() && matches.len() == 1)
                || !self.0.actions.borrow().is_empty());
        let capture = CompletionCapture {
            model,
            key: text,
            matches,
            popup_requested,
        };
        self.0.last_key.replace(Some(capture.key.clone()));
        drop(self.0.filtered.replace(Some(capture.clone())));
        self.show_matches(Some(&capture))?;
        Ok(capture)
    }

    /// GtkTreeModelFilter re-evaluates the last key when source rows change; a shown popup is
    /// resized for the new rows. Changes made while matching are not observed.
    fn source_changed(&self) {
        let Some(text) = self
            .0
            .filtered
            .borrow()
            .as_ref()
            .map(|capture| capture.key.clone())
        else {
            return;
        };
        if self.0.busy.replace(true) {
            return;
        }
        let filtered = {
            let _busy = BusyGuard(&self.0.busy);
            self.filter(text)
        };
        let result = filtered.and_then(|_| {
            if !self.popup_shown() {
                return Ok(());
            }
            self.resize_popup()?;
            self.allocate_popup_window(&self.popup_window())
        });
        if let Err(error) = result {
            self.0.popup_error.replace(Some(format!("{error:?}")));
        }
    }

    pub fn compute_prefix(&self, key: &str) -> Result<Option<String>, CompletionError> {
        let Some(column) = self.0.text_column.get() else {
            return Ok(None);
        };
        let (Some(filter), Some(model)) = (self.0.filtered.borrow().clone(), self.get_model())
        else {
            return Ok(None);
        };
        let mut texts = Vec::new();
        for row in &filter.matches {
            if let Some(text) = completion_text(&model, &row.iter, column)? {
                texts.push(text);
            }
        }
        Ok(common_prefix(texts.iter().map(String::as_str), key))
    }

    pub fn insert_prefix(&self) -> Result<bool, CompletionError> {
        if self.0.busy.replace(true) {
            return Err(CompletionError::Reentered);
        }
        let _busy = BusyGuard(&self.0.busy);
        let entry = self.live_entry()?;
        let key = entry.editable().text();
        let Some(prefix) = self.compute_prefix(&key)? else {
            return Ok(false);
        };
        self.insert_prefix_value(&entry, &key, prefix)
    }

    fn insert_prefix_value(
        &self,
        entry: &Entry,
        key: &str,
        prefix: String,
    ) -> Result<bool, CompletionError> {
        let request = CompletionPrefixRequest {
            key: key.to_owned(),
            prefix,
        };
        if self.0.insert.emit_handled(&request).is_some() {
            return Ok(true);
        }
        if self
            .class()
            .is_some_and(|class| class.insert_prefix(self, &request))
        {
            return Ok(true);
        }
        let key_length = key.chars().count();
        let prefix_length = request.prefix.chars().count();
        if prefix_length <= key_length {
            return Ok(true);
        }
        let editable = entry.editable();
        editable
            .insert_text(prefix_length, &request.prefix[key.len()..])
            .map_err(|error| CompletionError::Entry(EntryError::Editable(error)))?;
        editable.select_region(key_length, Some(prefix_length));
        self.0.has_completion.set(true);
        Ok(true)
    }

    pub fn select_match(
        &self,
        capture: &CompletionCapture,
        index: usize,
    ) -> Result<bool, CompletionError> {
        self.apply_match(capture, index, false)
    }

    pub fn cursor_on_match(
        &self,
        capture: &CompletionCapture,
        index: usize,
    ) -> Result<bool, CompletionError> {
        self.apply_match(capture, index, true)
    }

    /// GTK's match-selected emission for any row: handlers, class, then the default filling the
    /// entry; without a live entry it answers Err after the handlers ran (GTK warns, TRUE).
    pub fn emit_match_selected(
        &self,
        model: &ColumnModel,
        iter: &ColumnIter,
    ) -> Result<bool, CompletionError> {
        if !model.iter_is_valid(iter) {
            return Err(CompletionError::Stale);
        }
        let text = match self.0.text_column.get() {
            Some(column) => completion_text(model, iter, column)?.unwrap_or_default(),
            None => String::new(),
        };
        let key = self
            .get_entry()
            .filter(|entry| !entry.widget().is_destroyed())
            .map(|entry| entry.editable().text())
            .unwrap_or_default();
        let request = CompletionMatchRequest {
            model: model.clone(),
            iter: *iter,
            key: completion_key(&key),
            text,
        };
        self.with_changed_blocked(|| {
            if self.0.selected.emit_handled(&request).is_some() {
                return Ok(true);
            }
            if let Some(class) = self.class() {
                if class.match_selected(self, &request) {
                    return Ok(true);
                }
            }
            let entry = self.live_entry()?;
            entry.set_text(&request.text)?;
            entry.editable().set_position(None);
            Ok(true)
        })
    }

    fn apply_match(
        &self,
        capture: &CompletionCapture,
        index: usize,
        cursor: bool,
    ) -> Result<bool, CompletionError> {
        let entry = self.live_entry()?;
        entry.widget().ensure_interactive()?;
        let row = capture.matches.get(index).ok_or(CompletionError::Limit)?;
        if !capture.model.iter_is_valid(&row.iter) {
            return Err(CompletionError::Stale);
        }
        let request = CompletionMatchRequest {
            model: capture.model.clone(),
            iter: row.iter,
            key: capture.key.clone(),
            text: row.text.clone(),
        };
        let signal = if cursor {
            &self.0.cursor
        } else {
            &self.0.selected
        };
        // GTK blocks the Entry changed handler around both emissions and the default
        // set_text, so selecting a row does not schedule another refilter.
        self.with_changed_blocked(|| {
            if signal.emit_handled(&request).is_some() {
                return Ok(true);
            }
            if let Some(class) = self.class() {
                let handled = if cursor {
                    class.cursor_on_match(self, &request)
                } else {
                    class.match_selected(self, &request)
                };
                if handled {
                    return Ok(true);
                }
            }
            // GTK's default inserts into completion->priv->entry: a handler that detached the
            // completion (or destroyed the entry) leaves the text alone.
            let attached = self.get_entry().is_some_and(|current| {
                current.widget().shares_state_with(&entry.widget())
                    && !current.widget().is_destroyed()
            });
            if !attached {
                return Ok(true);
            }
            entry.set_text(&row.text)?;
            entry.editable().set_position(None);
            Ok(true)
        })
    }

    pub fn insert_action_text(&self, index: i32, text: &str) -> Result<(), CompletionError> {
        self.insert_action(index, text, false)
    }

    pub fn insert_action_markup(&self, index: i32, markup: &str) -> Result<(), CompletionError> {
        self.insert_action(index, markup, true)
    }

    // A negative or past-the-end index appends, as in GTK.
    fn insert_action(&self, index: i32, text: &str, markup: bool) -> Result<(), CompletionError> {
        self.0.prefix.take();
        {
            let mut actions = self.0.actions.borrow_mut();
            let index = usize::try_from(index)
                .unwrap_or(actions.len())
                .min(actions.len());
            let action = CompletionAction {
                text: text.to_owned(),
                markup,
            };
            actions.insert(index, action);
            let position = i32::try_from(index).map_err(|_| CompletionError::Limit)?;
            let store = &self.0.popup.action_store;
            let iter = store.insert(position)?;
            store.set(
                &iter,
                &[
                    (
                        ACTION_TEXT_COLUMN,
                        ColumnValue::String(Some(text.to_owned())),
                    ),
                    (ACTION_MARKUP_COLUMN, ColumnValue::Bool(markup)),
                ],
            )?;
        }
        self.pack_action_view()?;
        self.refresh_popup_policy()
    }

    pub fn delete_action(&self, index: usize) -> Result<CompletionAction, CompletionError> {
        if index >= self.0.actions.borrow().len() {
            return Err(CompletionError::Limit);
        }
        self.0.prefix.take();
        let removed = self.0.actions.borrow_mut().remove(index);
        let store = &self.0.popup.action_store;
        let mut iter = ColumnIter::invalid();
        if store.iter_nth_child(&mut iter, None, index)? {
            store.remove(&mut iter)?;
        }
        self.refresh_popup_policy()?;
        Ok(removed)
    }

    pub fn actions(&self) -> Vec<CompletionAction> {
        self.0.actions.borrow().clone()
    }

    /// Activates an existing action (the popup's activation path); other indexes are refused.
    pub fn activate_action(&self, index: usize) -> Result<(), CompletionError> {
        if index >= self.0.actions.borrow().len() {
            return Err(CompletionError::Limit);
        }
        let index = i32::try_from(index).map_err(|_| CompletionError::Limit)?;
        self.emit_action_activated(index);
        Ok(())
    }

    /// g_signal_emit_by_name (completion, "action-activated", index): handlers, then the class
    /// handler, for any index, as GTK's signal does.
    pub fn emit_action_activated(&self, index: i32) {
        let action = usize::try_from(index)
            .ok()
            .and_then(|index| self.0.actions.borrow().get(index).cloned());
        let request = CompletionActionActivated { index, action };
        self.0.activated.emit(&request);
        if let Some(class) = self.class() {
            class.action_activated(self, &request);
        }
    }

    pub fn connect_match_selected(
        &self,
        callback: impl Fn(&CompletionMatchRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.selected.connect(callback)
    }

    pub fn connect_cursor_on_match(
        &self,
        callback: impl Fn(&CompletionMatchRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.cursor.connect(callback)
    }

    pub fn connect_insert_prefix(
        &self,
        callback: impl Fn(&CompletionPrefixRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.insert.connect(callback)
    }

    pub fn connect_action_activated(
        &self,
        callback: impl Fn(&CompletionActionActivated) + 'static,
    ) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_no_matches(&self, callback: impl Fn(&CompletionCapture) + 'static) -> HandlerId {
        self.0.no_matches.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.selected.disconnect(handler)
            || self.0.cursor.disconnect(handler)
            || self.0.insert.disconnect(handler)
            || self.0.activated.disconnect(handler)
            || self.0.no_matches.disconnect(handler)
    }

    pub fn popup_property(&self, name: &str) -> Result<bool, CompletionError> {
        match name {
            "popup-completion" => Ok(self.get_popup_completion()),
            "popup-set-width" => Ok(self.get_popup_set_width()),
            "popup-single-match" => Ok(self.get_popup_single_match()),
            _ => Err(CompletionError::InvalidColumn),
        }
    }

    pub fn set_popup_property(&self, name: &str, value: bool) -> Result<(), CompletionError> {
        match name {
            "popup-completion" => self.set_popup_completion(value),
            "popup-set-width" => Ok(self.set_popup_set_width(value)),
            "popup-single-match" => self.set_popup_single_match(value),
            _ => Err(CompletionError::InvalidColumn),
        }
    }

    pub fn connect_popup_property_notify(
        &self,
        callback: impl Fn(&CompletionPopupNotification) + 'static,
    ) -> HandlerId {
        self.0.popup_notifications.connect(callback)
    }

    pub fn disconnect_popup_property_notify(&self, id: HandlerId) -> bool {
        self.0.popup_notifications.disconnect(id)
    }

    /// GObject notify for every property; handlers run after the value is stored.
    pub fn connect_property_notify(
        &self,
        callback: impl Fn(&EntryCompletionProperty) + 'static,
    ) -> HandlerId {
        self.0.property_notify.connect(callback)
    }

    pub fn disconnect_property_notify(&self, id: HandlerId) -> bool {
        self.0.property_notify.disconnect(id)
    }

    pub fn take_popup_error(&self) -> Option<String> {
        self.0.popup_error.borrow_mut().take()
    }

    /// _gtk_entry_completion_popdown: releases the grabs and hides the popup Window.
    pub fn dismiss_popup(&self) {
        if !self.popup_shown() {
            return;
        }
        let popup = &self.0.popup;
        popup.ignore_enter.set(false);
        let grab = popup.grab.borrow_mut().take();
        drop(grab);
        let window = popup.window.borrow().clone();
        if let Err(error) = window.widget().hide() {
            self.0.popup_error.replace(Some(format!("{error:?}")));
        }
    }

    /// The popup Window while it is shown.
    pub fn popup_control(&self) -> Option<Window> {
        self.popup_shown().then(|| self.popup_window())
    }

    /// The constructed popup Window, shown or hidden.
    pub fn popup_window(&self) -> Window {
        self.0.popup.window.borrow().clone()
    }

    pub fn popup_tree_view(&self) -> TreeView {
        self.0.popup.tree_view.clone()
    }

    pub fn popup_action_view(&self) -> TreeView {
        self.0.popup.action_view.clone()
    }

    fn popup_shown(&self) -> bool {
        self.0.popup.window.borrow().widget().is_visible()
    }

    fn refresh_popup_policy(&self) -> Result<(), CompletionError> {
        if !self.get_popup_completion() {
            self.dismiss_popup();
            return Ok(());
        }
        if !self.popup_shown() {
            return Ok(());
        }
        let result = self
            .collect()
            .and_then(|capture| self.present_popup(&capture));
        if result.is_err() {
            self.dismiss_popup();
        }
        result
    }

    /// The Entry's size-allocate: a shown popup follows the new Entry width and position.
    pub(crate) fn apply_popup_width(&self) -> Result<(), CompletionError> {
        if !self.popup_shown() {
            return Ok(());
        }
        self.resize_popup()?;
        self.allocate_popup_window(&self.popup_window())
    }

    /// The popup decision of gtk_entry_completion_timeout: with selections cleared, enough
    /// matches or any action resize a shown popup or pop it up; otherwise it pops down.
    pub fn present_popup(&self, capture: &CompletionCapture) -> Result<(), CompletionError> {
        let entry = self.live_entry()?;
        let shown = self
            .0
            .popup
            .capture
            .borrow()
            .as_ref()
            .is_some_and(|current| {
                current.model.same_model(&capture.model) && current.matches == capture.matches
            });
        if !shown {
            self.show_matches(Some(capture))?;
        }
        self.0.current.set(NO_ROW);
        self.select_popup_row(NO_ROW, 0)?;
        let matches = capture.matches.len();
        let threshold = usize::from(!self.get_popup_single_match());
        let wanted = self.get_popup_completion()
            && (matches > threshold || !self.0.actions.borrow().is_empty())
            && entry.widget().ensure_interactive().is_ok();
        if !wanted {
            self.dismiss_popup();
        } else if self.popup_shown() {
            self.resize_popup()?;
            self.allocate_popup_window(&self.popup_window())?;
        } else {
            self.popup()?;
        }
        Ok(())
    }

    /// _gtk_entry_completion_popup: only for a mapped, focused Entry without a held grab.
    /// The popup joins the Entry toplevel's group as a transient, is shown, then grabbed.
    fn popup(&self) -> Result<(), CompletionError> {
        if self.popup_shown() {
            return Ok(());
        }
        let entry = self.live_entry()?;
        let widget = entry.widget();
        let popup = &self.0.popup;
        if !widget.get_mapped() || !widget.has_focus() || popup.grab.borrow().is_some() {
            return Ok(());
        }
        popup.ignore_enter.set(true);
        popup.action_view.columns_autosize()?;
        let toplevel = widget.containing_window()?;
        let window = self.popup_window_for(toplevel.as_ref())?;
        let target = window.widget();
        target.set_font_map(widget.effective_font_map()?.as_ref())?;
        target.set_label_render_services(widget.effective_label_render_services()?)?;
        self.resize_popup()?;
        if let Some(toplevel) = &toplevel {
            window.set_transient_for(Some(toplevel))?;
            toplevel.get_group().add_window(&window)?;
        }
        target.show()?;
        self.allocate_popup_window(&window)?;
        // A refused grab leaves the popup shown, as GTK never fails to show it after a grab.
        match self.grab_popup(&window) {
            Ok(grab) => drop(popup.grab.replace(Some(grab))),
            Err(error) => {
                self.0.popup_error.replace(Some(format!("{error:?}")));
            }
        }
        Ok(())
    }

    // The popup Window lives in the environment of the Entry's toplevel; a different one
    // moves the Frame into a new Window there and destroys the old Window.
    fn popup_window_for(&self, toplevel: Option<&Window>) -> Result<Window, CompletionError> {
        let current = self.popup_window();
        let Some(toplevel) = toplevel else {
            return Ok(current);
        };
        let environment = toplevel.environment();
        if environment
            .default_group()
            .same_group(&current.environment().default_group())
        {
            return Ok(current);
        }
        let window = popup_window_new(&environment)?;
        self.connect_window(&window)?;
        let body = current.set_child(None)?;
        window.set_child(body.as_ref())?;
        drop(self.0.popup.window.replace(window.clone()));
        current.widget().destroy();
        Ok(window)
    }

    // gtk_device_grab_add with the seat pointer (a group grab without a native seat), then
    // gdk_seat_grab of pointer and touch with owner events; GTK ignores the grab status.
    fn grab_popup(&self, window: &Window) -> Result<CompletionGrab, CompletionError> {
        let widget = window.widget();
        let native = widget.get_window();
        let seat = native
            .as_ref()
            .and_then(|native| native.get_display().native_display())
            .and_then(|display| display.get_default_seat());
        let device = seat
            .as_ref()
            .and_then(crate::gdk_device::GdkSeat::get_pointer);
        match &device {
            Some(device) => {
                crate::window_group::device_grab_add(
                    &OwnedWidget::new(window.clone()),
                    device,
                    true,
                )?;
            }
            None => {
                widget.grab_add()?;
            }
        }
        let mut grab = CompletionGrab {
            window: widget,
            device,
            seat: None,
        };
        let (Some(native), Some(seat)) = (native, seat) else {
            return Ok(grab);
        };
        let worker = native.native_display().worker();
        let capabilities = crate::gdk_device::GdkSeatCapabilities::POINTER
            .union(crate::gdk_device::GdkSeatCapabilities::TOUCH);
        let granted = seat
            .ensure_native_grab_window(&native)
            .map_err(service)
            .and_then(|()| {
                worker
                    .wait_native(seat.grab(&native, capabilities, true, None, None, None))
                    .map_err(service)?
                    .map_err(service)
            });
        match granted {
            Ok(_) => grab.seat = Some((seat, worker)),
            Err(error) => {
                self.0.popup_error.replace(Some(format!("{error:?}")));
            }
        }
        Ok(grab)
    }

    /// _gtk_entry_completion_resize_popup: rows fit the workarea above or below the Entry and
    /// the Window moves there. Returns whether it sits above; a windowless Entry is skipped.
    fn resize_popup(&self) -> Result<bool, CompletionError> {
        let entry = self.live_entry()?;
        let popup = &self.0.popup;
        let Some(capture) = popup.capture.borrow().clone() else {
            return Ok(false);
        };
        let Some((origin_x, origin_y, area)) = entry_placement(&entry)? else {
            return Ok(false);
        };
        let widget = entry.widget();
        let allocation = widget.allocation();
        let (entry_req, _) = widget.preferred_size()?;
        let (offset_x, offset_y) = if widget.get_has_window() {
            (0, 0)
        } else {
            (i64::from(allocation.x), i64::from(allocation.y))
        };
        let mut x = origin_x + offset_x;
        let mut y = origin_y
            + offset_y
            + (i64::from(allocation.height) - i64::from(entry_req.height)) / HALF;
        let matches = capture.matches.len() as i64;
        let actions = self.0.actions.borrow().len() as i64;
        popup.tree_view.widget().preferred_size()?;
        let height = i64::from(self.row_height()?);
        let (area_x, area_y) = (i64::from(area.x), i64::from(area.y));
        let (area_width, area_height) = (i64::from(area.width), i64::from(area.height));
        let items = if height == 0 {
            0
        } else if y > area_height / HALF {
            matches.min(((y - area_y) - actions * height) / height - 1)
        } else {
            matches.min(((area_height - y) - actions * height) / height - 1)
        };
        if items <= 0 {
            popup.scrolled.widget().hide()?;
        } else {
            popup.scrolled.widget().show()?;
        }
        let width = if self.get_popup_set_width() {
            allocation.width.min(area.width)
        } else {
            -1
        };
        popup.tree_view.columns_autosize()?;
        popup.scrolled.set_min_content_width(width)?;
        let window = self.popup_window();
        window.widget().set_size_request(width, -1)?;
        popup
            .scrolled
            .set_min_content_height(pixel_i32(items.max(0) * height)?)?;
        if actions > 0 {
            popup.action_view.widget().show()?;
        } else {
            popup.action_view.widget().hide()?;
        }
        let (popup_req, _) = window.widget().preferred_size()?;
        let (popup_width, popup_height) = (i64::from(popup_req.width), i64::from(popup_req.height));
        if x < area_x {
            x = area_x;
        } else if x + popup_width > area_x + area_width {
            x = area_x + area_width - popup_width;
        }
        let entry_height = i64::from(entry_req.height);
        let below_fits = y + entry_height + popup_height <= area_y + area_height;
        let above = if below_fits || y - area_y < (area_y + area_height) - (y + entry_height) {
            y += entry_height;
            false
        } else {
            y -= popup_height;
            true
        };
        if matches > 0 {
            let row = if above { matches - 1 } else { 0 };
            let path = row_path(pixel_i32(row)?)?;
            popup.tree_view.scroll_to_cell(Some(&path), None, None)?;
        }
        // gtk_window_move: root positions are applied through a "+x+y" geometry.
        if x >= 0 && y >= 0 {
            window.parse_geometry(&format!("+{x}+{y}"));
        }
        Ok(above)
    }

    // A non-resizable popup gets its minimum size; the views lay out their rows from it.
    fn allocate_popup_window(&self, window: &Window) -> Result<(), CompletionError> {
        let (minimum, _) = window.widget().preferred_size()?;
        let allocation = GdkRectangle {
            x: 0,
            y: 0,
            width: minimum.width.max(1),
            height: minimum.height.max(1),
        };
        window
            .widget()
            .size_allocate_with_baseline(allocation, -1)?;
        Ok(())
    }

    /// GTK's filter model as shown by the match TreeView: a list projection of the matched
    /// source rows with every source column, replaced on each refilter.
    fn show_matches(&self, capture: Option<&CompletionCapture>) -> Result<(), CompletionError> {
        let popup = &self.0.popup;
        let Some(capture) = capture else {
            popup.tree_view.set_model(None)?;
            drop(popup.capture.replace(None));
            return Ok(());
        };
        let model = &capture.model;
        let types = (0..model.get_n_columns())
            .map(|column| model.get_column_type(column))
            .collect::<Result<Vec<_>, _>>()?;
        let store = ColumnListStore::new(&types)?;
        for row in &capture.matches {
            let values = (0..types.len())
                .map(|column| Ok((column, model.get_value(&row.iter, column)?)))
                .collect::<Result<Vec<_>, CompletionError>>()?;
            let iter = store.append()?;
            store.set(&iter, &values)?;
        }
        popup.tree_view.set_model(Some(store.model()))?;
        drop(popup.capture.replace(Some(capture.clone())));
        Ok(())
    }

    // Keyboard row walking: a match row moves the match view cursor, an action row the action
    // view cursor, and no row clears both selections.
    fn select_popup_row(&self, row: i32, matches: i32) -> Result<(), CompletionError> {
        let popup = &self.0.popup;
        if row < 0 {
            popup.tree_view.get_selection().unselect_all()?;
            popup.action_view.get_selection().unselect_all()?;
        } else if row < matches {
            popup.action_view.get_selection().unselect_all()?;
            popup.tree_view.set_cursor(&row_path(row)?, None, false)?;
        } else {
            popup.tree_view.get_selection().unselect_all()?;
            popup
                .action_view
                .set_cursor(&row_path(row - matches)?, None, false)?;
        }
        Ok(())
    }

    // The action view joins the box below the matches when the first action is inserted.
    fn pack_action_view(&self) -> Result<(), CompletionError> {
        let popup = &self.0.popup;
        if popup.action_view.widget().has_container_parent() {
            return Ok(());
        }
        popup.action_view.set_cursor(&row_path(0)?, None, false)?;
        popup
            .vbox
            .pack_start(OwnedWidget::new(popup.action_view.clone()), false, false, 0)?;
        popup.action_view.widget().show()?;
        Ok(())
    }

    fn with_changed_blocked<T>(&self, operation: impl FnOnce() -> T) -> T {
        let previous = self.0.changed_blocked.replace(true);
        let result = operation();
        self.0.changed_blocked.set(previous);
        result
    }

    /// Row height of both views: the larger cell height, for the last row's data, plus the
    /// tree view vertical-separator, as gtk_tree_view_column_cell_get_size reports it.
    fn row_height(&self) -> Result<u32, CompletionError> {
        let popup = &self.0.popup;
        let mut height = 0;
        let views = [
            (&popup.tree_view, Some(popup.column.clone())),
            (&popup.action_view, popup.action_view.get_column(0)),
        ];
        for (view, column) in views {
            let (Some(model), Some(column)) = (view.get_model(), column) else {
                continue;
            };
            let count = model.iter_n_children(None)?;
            let mut iter = ColumnIter::invalid();
            if count > 0 && model.iter_nth_child(&mut iter, None, count - 1)? {
                column.cell_set_cell_data(&model, &iter, false, false)?;
            }
            let context = view_render_context(&view.widget())?;
            height = height.max(column.cell_get_size(&context)?.1);
        }
        let separator = popup
            .tree_view
            .widget()
            .style_get_property(VERTICAL_SEPARATOR_PROPERTY)
            .map_err(service)?;
        let separator = match separator {
            crate::style_values::StyleValue::Number(value) if value >= 0.0 => value as u32,
            _ => 0,
        };
        Ok(height.saturating_add(separator))
    }

    // Each view lays out its rows over its own allocation with the shared row height.
    fn allocate_view(
        &self,
        view: &TreeView,
        allocation: &GdkRectangle,
    ) -> Result<(), CompletionError> {
        if view.get_model().is_none() || allocation.width <= 0 || allocation.height <= 0 {
            return Ok(());
        }
        let height = self.row_height()?;
        if height == 0 {
            return Ok(());
        }
        let context = view_render_context(&view.widget())?;
        let bounds = PixelRect::new(
            allocation.x.into(),
            allocation.y.into(),
            allocation.width.unsigned_abs(),
            allocation.height.unsigned_abs(),
        )
        .map_err(service)?;
        view.allocate(&context, bounds, height, 0)?;
        Ok(())
    }

    /// View handlers: presses pick rows, enter is ignored until the first motion, allocations
    /// lay out rows, and a focused view undoes its first selection change, as GTK does.
    fn connect_popup(&self) -> Result<(), CompletionError> {
        let popup = &self.0.popup;
        self.connect_window(&popup.window.borrow())?;
        for (view, list) in [(&popup.tree_view, true), (&popup.action_view, false)] {
            let widget = view.widget();
            let weak = Rc::downgrade(&self.0);
            widget.connect_specific_event(WidgetEventKind::ButtonPress, move |event| {
                dispatch(&weak, |completion| {
                    completion.view_button_press(list, &event.event)
                })
            })?;
            let weak = Rc::downgrade(&self.0);
            widget.connect_specific_event(WidgetEventKind::Enter, move |_| {
                weak.upgrade()
                    .is_some_and(|inner| inner.popup.ignore_enter.get())
            })?;
            let weak = Rc::downgrade(&self.0);
            widget.connect_specific_event(WidgetEventKind::Motion, move |_| {
                if let Some(inner) = weak.upgrade() {
                    inner.popup.ignore_enter.set(false);
                }
                false
            })?;
            let weak = Rc::downgrade(&self.0);
            let target = view.downgrade();
            widget.connect_size_allocate(move |allocation| {
                let (Some(inner), Some(view)) = (weak.upgrade(), target.upgrade()) else {
                    return;
                };
                let completion = EntryCompletion(inner);
                if let Err(error) = completion.allocate_view(&view, allocation) {
                    completion.0.popup_error.replace(Some(format!("{error:?}")));
                }
            })?;
        }
        let weak = Rc::downgrade(&self.0);
        popup.tree_view.get_selection().connect_changed(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let view = &inner.popup.tree_view;
            if inner.popup.first_selection_change.replace(false) && view.widget().is_focus() {
                if let Err(error) = view.get_selection().unselect_all() {
                    inner.popup_error.replace(Some(format!("{error:?}")));
                }
            }
        });
        Ok(())
    }

    // Keys reaching the popup Window go to the Entry; other presses there pop it down.
    fn connect_window(&self, window: &Window) -> Result<(), CompletionError> {
        let widget = window.widget();
        for kind in [WidgetEventKind::KeyPress, WidgetEventKind::KeyRelease] {
            let weak = Rc::downgrade(&self.0);
            widget.connect_specific_event(kind, move |event| {
                dispatch(&weak, |completion| {
                    if !completion.popup_shown() {
                        return Ok(false);
                    }
                    completion.live_entry()?.widget().event(&event.event);
                    Ok(true)
                })
            })?;
        }
        let weak = Rc::downgrade(&self.0);
        widget.connect_specific_event(WidgetEventKind::ButtonPress, move |_| {
            dispatch(&weak, |completion| {
                if !completion.popup_shown() {
                    return Ok(false);
                }
                completion.dismiss_popup();
                Ok(true)
            })
        })?;
        Ok(())
    }

    /// gtk_entry_completion_list_button_press and action_button_press: the row under the
    /// press emits match-selected (changed blocked) or action-activated, then pops down.
    fn view_button_press(&self, list: bool, event: &GdkEvent) -> Result<bool, CompletionError> {
        if !self.popup_shown() {
            return Ok(false);
        }
        let popup = &self.0.popup;
        let view = if list {
            &popup.tree_view
        } else {
            self.live_entry()?.reset_im_context()?;
            &popup.action_view
        };
        let Some(point) = event.get_coords() else {
            return Ok(false);
        };
        if !point.x.is_finite() || !point.y.is_finite() {
            return Ok(false);
        }
        let (x, y) = view.convert_widget_to_bin_window_coords(point.x as i64, point.y as i64)?;
        let Some((path, ..)) = view.get_path_at_pos(x, y)? else {
            return Ok(false);
        };
        let index = path
            .indices()
            .first()
            .and_then(|index| usize::try_from(*index).ok())
            .ok_or(CompletionError::Limit)?;
        if list {
            let capture = popup
                .capture
                .borrow()
                .clone()
                .ok_or(CompletionError::Stale)?;
            self.select_match(&capture, index)?;
        } else {
            self.activate_action(index)?;
        }
        self.dismiss_popup();
        Ok(true)
    }
}

// Runs a popup event handler; a failure is kept for take_popup_error and ends the event.
fn dispatch(
    weak: &Weak<CompletionInner>,
    handler: impl FnOnce(&EntryCompletion) -> Result<bool, CompletionError>,
) -> bool {
    let Some(inner) = weak.upgrade() else {
        return false;
    };
    let completion = EntryCompletion(inner);
    match handler(&completion) {
        Ok(handled) => handled,
        Err(error) => {
            completion.0.popup_error.replace(Some(format!("{error:?}")));
            true
        }
    }
}

fn service(error: impl std::fmt::Debug) -> CompletionError {
    CompletionError::Service(format!("{error:?}"))
}

fn pixel_i32(value: i64) -> Result<i32, CompletionError> {
    i32::try_from(value).map_err(|_| CompletionError::Limit)
}

fn row_path(row: i32) -> Result<TreePath, CompletionError> {
    TreePath::from_indices(&[row]).map_err(|_| CompletionError::Limit)
}

/// The popup Window of gtk_entry_completion_constructed: a non-resizable popup with the
/// combo type hint.
fn popup_window_new(environment: &WindowEnvironment) -> Result<Window, CompletionError> {
    let window = Window::with_type_environment(WindowType::Popup, environment)?;
    window.set_resizable(false);
    window.request_initial_hints(Some(crate::gdk_window::GdkWindowTypeHint::Combo), None);
    Ok(window)
}

/// gtk_entry_completion_constructed: headerless hover TreeViews for matches (CellArea column,
/// in a ScrolledWindow) and actions (text/markup store), in an etched Frame and vertical box.
fn build_popup(area: &CellArea) -> Result<CompletionPopup, CompletionError> {
    let tree_view = TreeView::new()?;
    tree_view.set_headers_visible(false)?;
    tree_view.set_hover_selection(true);
    tree_view.set_activate_on_single_click(true);
    let selection = tree_view.get_selection();
    selection.set_mode(crate::list_selection::ListSelectionMode::Single)?;
    selection.unselect_all()?;
    let column = TreeViewColumn::new_with_cell_area(area)?;
    tree_view.append_column(&column)?;
    tree_view.widget().show()?;
    let scrolled = ScrolledWindow::new()?;
    scrolled.set_policies(ScrolledWindowPolicies {
        horizontal: ScrolledWindowPolicy::Never,
        vertical: ScrolledWindowPolicy::Automatic,
    })?;
    scrolled.set_shadow_type(FrameShadowType::None)?;
    scrolled.vscrollbar().widget().set_size_request(-1, 0)?;
    scrolled.set_child(Some(OwnedWidget::new(tree_view.clone())))?;
    let action_store = ColumnListStore::new(&[ColumnType::String, ColumnType::Bool])?;
    let action_view = TreeView::new_with_model(action_store.model())?;
    action_view.set_headers_visible(false)?;
    action_view.set_hover_selection(true);
    let selection = action_view.get_selection();
    selection.set_mode(crate::list_selection::ListSelectionMode::Single)?;
    selection.unselect_all()?;
    let action_renderer = CellRendererText::new();
    action_view.insert_column_with_data_func(
        0,
        "",
        &action_renderer.renderer(),
        Some(Rc::new(action_cell_data)),
    )?;
    let window = popup_window_new(&WindowEnvironment::new())?;
    let frame = Frame::new(None)?;
    frame.set_shadow_type(FrameShadowType::EtchedIn)?;
    frame.widget().show()?;
    window.set_child(Some(&OwnedWidget::new(frame.clone())))?;
    let vbox = WidgetBox::new(crate::box_layout::BoxOrientation::Vertical, 0);
    frame.set_child(FrameSlot::Content, Some(OwnedWidget::new(vbox.clone())))?;
    vbox.pack_start(OwnedWidget::new(scrolled.clone()), true, true, 0)?;
    vbox.widget().show()?;
    Ok(CompletionPopup {
        window: RefCell::new(window),
        vbox,
        scrolled,
        tree_view,
        column,
        action_view,
        action_store,
        action_renderer,
        capture: RefCell::new(None),
        grab: RefCell::new(None),
        ignore_enter: Cell::new(false),
        first_selection_change: Cell::new(true),
    })
}

// gtk_entry_completion_action_data_func: the markup flag picks markup or plain text.
fn action_cell_data(
    _: &CellLayout,
    cell: &crate::cell_renderer::CellRenderer,
    model: &ColumnModel,
    iter: &ColumnIter,
) {
    let text = match model.get_value(iter, ACTION_TEXT_COLUMN) {
        Ok(ColumnValue::String(text)) => text,
        _ => None,
    };
    let markup = matches!(
        model.get_value(iter, ACTION_MARKUP_COLUMN),
        Ok(ColumnValue::Bool(true))
    );
    let (set, cleared) = if markup {
        ("markup", "text")
    } else {
        ("text", "markup")
    };
    let value = crate::cell_renderer::CellValue::String;
    let _ = cell.set_property(cleared, value(None));
    let _ = cell.set_property(set, value(text));
}

/// Render host of a popup view: the popup Window passes on the Entry's font map and text
/// services, so the view draws with its own CSS font and state palettes.
fn view_render_context(widget: &WidgetState) -> Result<CellRenderContext, CompletionError> {
    CellRenderContext::for_widget(widget).map_err(service)
}

/// Root origin of the Entry's window and its monitor workarea, read through the native worker;
/// None when the Entry has no window, where GTK's resize returns early.
fn entry_placement(entry: &Entry) -> Result<Option<(i64, i64, GdkRectangle)>, CompletionError> {
    let Some(window) = entry.widget().get_window() else {
        return Ok(None);
    };
    let display = window.native_display();
    let desktop = display
        .native_desktop()
        .ok_or_else(|| CompletionError::Service("Entry window has no native desktop".into()))?;
    let target = window.clone();
    let (origin, monitor) = display
        .worker()
        .wait_native(async move {
            let origin = target.get_origin().await;
            let monitor = desktop.get_monitor_at_window(&target).await;
            (origin, monitor)
        })
        .map_err(service)?;
    let origin = origin.map_err(service)?;
    let workarea = monitor
        .map_err(service)?
        .ok_or_else(|| CompletionError::Service("Entry window has no monitor".into()))?
        .get_workarea();
    let whole = |value: f64| pixel_i32(value.trunc() as i64);
    Ok(Some((
        i64::from(whole(origin.x)?),
        i64::from(whole(origin.y)?),
        GdkRectangle {
            x: whole(workarea.x)?,
            y: whole(workarea.y)?,
            width: whole(workarea.width)?,
            height: whole(workarea.height)?,
        },
    )))
}

fn completion_key(text: &str) -> String {
    crate::unicode_normalization::compatibility_casefold(text)
}

fn completion_column(model: &ColumnModel, column: usize) -> Result<(), CompletionError> {
    if model.get_column_type(column)? == ColumnType::String {
        Ok(())
    } else {
        Err(CompletionError::InvalidColumn)
    }
}

fn completion_text(
    model: &ColumnModel,
    iter: &ColumnIter,
    column: usize,
) -> Result<Option<String>, CompletionError> {
    match model.get_value(iter, column)? {
        ColumnValue::String(text) => Ok(text),
        _ => Err(CompletionError::InvalidColumn),
    }
}

// Longest common prefix of the texts that start with key, or None when none do.
fn common_prefix<'a>(texts: impl Iterator<Item = &'a str>, key: &str) -> Option<String> {
    let mut prefix: Option<String> = None;
    for text in texts.filter(|text| text.starts_with(key)) {
        let Some(prefix) = &mut prefix else {
            prefix = Some(text.to_owned());
            continue;
        };
        let shared = prefix
            .chars()
            .zip(text.chars())
            .take_while(|(left, right)| left == right)
            .map(|(character, _)| character.len_utf8())
            .sum();
        prefix.truncate(shared);
    }
    prefix
}
