//! Module: hex_toolkit.tree_view
//! Purpose: Own hierarchical model rows, columns, selection and local view actions.
//! Created: 2026-10-26
//! Architecture: ColumnModel supplies persistent iterators; TreeViewColumn supplies renderer
//! attributes and painting; Box/Button bodies own rows and headers. Main, bin and header windows
//! are created in order and torn down child-first. Search, hover and popup timers use the runtime
//! timing authority; cell scroll requests keep stable rows. Callback errors are kept for
//! take_forwarding_error.
//! Provenance: GTK 3.24 TreeView/TreeSelection API, GTK contributors, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::cell_renderer::{
    CellActivation, CellDataFunc, CellEditable, CellPaint, CellRenderContext, CellRenderer,
    CellRendererFlags, CellRendererMode,
};
use crate::column_store::{
    ColumnIter, ColumnModel, ColumnSignalKind, TREE_MODEL_ROW_TARGET, TreeDragSelectionData,
};
use crate::context::{MainLoop, RuntimeTimer, RuntimeTimingService, WeakRuntimeTimingService};
use crate::editable::EditableModel;
use crate::entry::Entry;
use crate::event_controller::{
    ControllerError, EventController, EventControllerClass, PropagationPhase,
};
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::list_selection::ListSelectionMode;
use crate::signal::{HandlerId, Signal};
use crate::tree_path::TreePath;
use crate::tree_view_column::{TreeColumnProperty, TreeColumnSizing, TreeViewColumn};
use crate::widget::{
    WidgetClass, WidgetClassError, WidgetError, WidgetEvent, WidgetFocusDirection,
    WidgetNativeError, WidgetState,
};
use crate::widget_box::{WidgetBox, WidgetBoxChildId};
use crate::widget_layout::{WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::any::Any;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

pub const TREE_HOVER_EXPAND_DELAY_MS: u64 = 500;
const TREE_SEARCH_DIALOG_TIMEOUT_MS: u64 = 5_000;
const TREE_SEARCH_POPDOWN_GRACE_MS: u64 = 200;
const TREE_SEARCH_ROW_ALIGNMENT: f64 = 0.5;
const TREE_SEARCH_ENTRY_WIDTH_CHARS: i32 = 20;
const TREE_SEARCH_POPUP_BORDER: u16 = 3;
const TREE_SEARCH_TAB_KEYVAL: u32 = 0xff09;
const TREE_SEARCH_KP_TAB_KEYVAL: u32 = 0xff89;
const TREE_SEARCH_ISO_LEFT_TAB_KEYVAL: u32 = 0xfe20;
const TREE_SEARCH_ESCAPE_KEYVAL: u32 = 0xff1b;
const TREE_SEARCH_UP_KEYVAL: u32 = 0xff52;
const TREE_SEARCH_DOWN_KEYVAL: u32 = 0xff54;
const TREE_SEARCH_KP_UP_KEYVAL: u32 = 0xff97;
const TREE_SEARCH_KP_DOWN_KEYVAL: u32 = 0xff99;
const TREE_HEADER_RESIZE_EDGE_WIDTH: i64 = 4;
const TREE_RUBBER_BAND_NODE: &str = "rubberband";
const TREE_VIEW_STYLE_CLASS: &str = "view";
const TREE_ALLOW_RULES_PROPERTY: &str = "allow-rules";
const TREE_EVEN_ROW_COLOR_PROPERTY: &str = "even-row-color";
const TREE_ODD_ROW_COLOR_PROPERTY: &str = "odd-row-color";
const TREE_GRID_LINE_WIDTH_PROPERTY: &str = "grid-line-width";
const TREE_GRID_LINE_PATTERN_PROPERTY: &str = "grid-line-pattern";
const TREE_LINE_WIDTH_PROPERTY: &str = "tree-line-width";
const TREE_LINE_PATTERN_PROPERTY: &str = "tree-line-pattern";
const DEFAULT_TREE_LINE_WIDTH: i32 = 1;
/// GTK's default line pattern: one pixel on, one pixel off.
const DEFAULT_TREE_LINE_PATTERN: &str = "\u{1}\u{1}";
/// Cairo dash offset GTK applies to tree and grid lines.
const TREE_LINE_DASH_OFFSET: f64 = 0.5;
/// Pixel-center offset of GTK's one-pixel line strokes.
const TREE_LINE_CENTER: f64 = 0.5;
const TREE_AUTOSCROLL_INTERVAL_MS: u64 = 150;
const TREE_AUTOSCROLL_EDGE_SIZE: i64 = 15;
/// TREE_VIEW_COLUMN_DRAG_DEAD_MULTIPLIER: header heights of slack beyond the outer drop slots.
const TREE_COLUMN_DRAG_DEAD_MULTIPLIER: i64 = 10;
const TREE_COLUMN_DROP_MARKER_WIDTH: u32 = 2;
const TREE_HEADER_RESIZE_CURSOR: &str = "col-resize";
/// GDK_BUTTON1_MASK: reorderable rows drag with the primary button.
const TREE_REORDER_BUTTON_MASK: u32 = 1 << 8;
const TREE_EXPANDER_SIZE_PROPERTY: &str = "expander-size";
const TREE_INDENT_EXPANDERS_PROPERTY: &str = "indent-expanders";
const DEFAULT_TREE_EXPANDER_SIZE: i32 = 14;
const TREE_HORIZONTAL_SEPARATOR_PROPERTY: &str = "horizontal-separator";
const TREE_VERTICAL_SEPARATOR_PROPERTY: &str = "vertical-separator";
const DEFAULT_TREE_VERTICAL_SEPARATOR: i32 = 2;
const DEFAULT_TREE_HORIZONTAL_SEPARATOR: i32 = 4;
/// A separator row without wide-separators: a 2 px line between GtkWidget's default
/// focus-padding (1 px) on each side (validate_row).
const TREE_SEPARATOR_LINE_HEIGHT: u32 = 2;
const TREE_FOCUS_PADDING: u32 = 1;
const INITIAL_TREE_HEADER_HEIGHT: u32 = 1;
const TREE_NATIVE_MAIN: usize = 0;
const TREE_NATIVE_BIN: usize = 1;
const TREE_NATIVE_HEADER: usize = 2;
const TREE_NATIVE_WINDOW_COUNT: usize = 3;
const TREE_NATIVE_BIN_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::SCROLL
        .union(crate::gdk_event::GdkEventMask::SMOOTH_SCROLL)
        .union(crate::gdk_event::GdkEventMask::POINTER_MOTION)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE);
const TREE_NATIVE_HEADER_EVENTS: crate::gdk_event::GdkEventMask =
    crate::gdk_event::GdkEventMask::SCROLL
        .union(crate::gdk_event::GdkEventMask::SMOOTH_SCROLL)
        .union(crate::gdk_event::GdkEventMask::ENTER_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::LEAVE_NOTIFY)
        .union(crate::gdk_event::GdkEventMask::BUTTON_PRESS)
        .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
        .union(crate::gdk_event::GdkEventMask::KEY_PRESS)
        .union(crate::gdk_event::GdkEventMask::KEY_RELEASE);

const MODEL_SIGNALS: [ColumnSignalKind; 5] = [
    ColumnSignalKind::RowChanged,
    ColumnSignalKind::RowDeleted,
    ColumnSignalKind::RowInserted,
    ColumnSignalKind::RowsReordered,
    ColumnSignalKind::RowHasChildToggled,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum TreeViewError {
    Destroyed,
    NoModel,
    InvalidPath,
    ForeignColumn,
    AlreadyAttached,
    MultipleRequired,
    InvalidValue,
    MissingAllocation,
    Unsupported,
    Service(String),
}

impl fmt::Display for TreeViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "tree view operation failed: {self:?}")
    }
}

impl std::error::Error for TreeViewError {}

fn service(error: impl fmt::Debug) -> TreeViewError {
    TreeViewError::Service(format!("{error:?}"))
}

pub struct TreeRowEvent {
    pub model: ColumnModel,
    pub iter: ColumnIter,
    pub path: TreePath,
    pub column: Option<TreeViewColumn>,
}

pub struct TreeSelectionChange {
    pub model: Option<ColumnModel>,
    pub selected: Vec<TreePath>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeViewAction {
    SelectAll,
    UnselectAll,
    SelectCursorRow,
    ToggleCursorRow,
    SelectCursorParent,
    ExpandCollapseCursorRow,
    MoveCursor,
    StartInteractiveSearch,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TreeMovementStep {
    LogicalPositions,
    VisualPositions,
    #[default]
    DisplayLines,
    Pages,
    BufferEnds,
}

/// Per-signal action arguments; extend_selection and modify_selection carry the modifier
/// intents of the triggering event.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct TreeViewActionArguments {
    pub step: TreeMovementStep,
    pub count: i32,
    pub start_editing: bool,
    pub logical: bool,
    pub expand: bool,
    pub open_all: bool,
    pub extend_selection: bool,
    pub modify_selection: bool,
}

#[derive(Clone)]
pub struct TreeViewActionRequest {
    pub view: TreeView,
    pub action: TreeViewAction,
    pub arguments: TreeViewActionArguments,
}

pub trait TreeViewClass {
    fn columns_changed(&self, _view: &TreeView) {}

    fn cursor_changed(&self, _view: &TreeView) {}

    fn row_activated(&self, _view: &TreeView, _event: &TreeRowEvent) {}

    fn row_expanded(&self, _view: &TreeView, _event: &TreeRowEvent) {}

    fn row_collapsed(&self, _view: &TreeView, _event: &TreeRowEvent) {}

    fn test_expand_row(&self, _view: &TreeView, _event: &TreeRowEvent) -> bool {
        false
    }

    fn test_collapse_row(&self, _view: &TreeView, _event: &TreeRowEvent) -> bool {
        false
    }

    fn action(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        match request.action {
            TreeViewAction::SelectAll => self.select_all(request),
            TreeViewAction::UnselectAll => self.unselect_all(request),
            TreeViewAction::SelectCursorRow => self.select_cursor_row(request),
            TreeViewAction::ToggleCursorRow => self.toggle_cursor_row(request),
            TreeViewAction::SelectCursorParent => self.select_cursor_parent(request),
            TreeViewAction::ExpandCollapseCursorRow => self.expand_collapse_cursor_row(request),
            TreeViewAction::MoveCursor => self.move_cursor(request),
            TreeViewAction::StartInteractiveSearch => self.start_interactive_search(request),
        }
    }

    fn select_all(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn unselect_all(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn select_cursor_row(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn toggle_cursor_row(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn select_cursor_parent(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn expand_collapse_cursor_row(
        &self,
        request: &TreeViewActionRequest,
    ) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn move_cursor(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }

    fn start_interactive_search(
        &self,
        request: &TreeViewActionRequest,
    ) -> Result<bool, TreeViewError> {
        request.view.default_action(request)
    }
}

struct DefaultTreeClass;

impl TreeViewClass for DefaultTreeClass {}

pub trait TreeSelectionClass {
    fn changed(&self, _selection: &TreeSelection, _event: &TreeSelectionChange) {}
}

struct DefaultSelectionClass;

impl TreeSelectionClass for DefaultSelectionClass {}

pub type TreeSelectFunction =
    Rc<dyn Fn(&TreeSelection, &ColumnModel, &TreePath, bool, Option<&dyn Any>) -> bool>;

pub type TreeRowSeparatorFunction = Rc<dyn Fn(&ColumnModel, &ColumnIter) -> bool>;

// Callable identity is independent of its owned data: replacement releases the old data.
pub type TreeSearchEqualFunction =
    fn(&ColumnModel, usize, &str, &ColumnIter, Option<&dyn Any>) -> bool;

pub type TreeSearchDestroyFunction = fn(Option<&dyn Any>);

pub type TreeSearchEqualClosure = Rc<dyn Fn(&ColumnModel, usize, &str, &ColumnIter) -> bool>;

struct TreeSearchClosureData {
    callback: TreeSearchEqualClosure,
}

pub type TreeDestroyCountFunction = Rc<dyn Fn(&TreeView, &TreePath, usize)>;

pub type TreeColumnDropFunction = Rc<dyn Fn(&TreeColumnDropRequest) -> bool>;

#[derive(Clone)]
pub struct TreeColumnDropRequest {
    pub view: TreeView,
    pub column: TreeViewColumn,
    pub left: Option<TreeViewColumn>,
    pub right: Option<TreeViewColumn>,
}

struct ModelBinding {
    model: ColumnModel,
    handlers: Vec<(ColumnSignalKind, HandlerId)>,
}

impl Drop for ModelBinding {
    fn drop(&mut self) {
        for (kind, handler) in self.handlers.drain(..) {
            self.model.disconnect(kind, handler);
        }
    }
}

struct ColumnBinding {
    column: TreeViewColumn,
    admission: WidgetBoxChildId,
    changed: HandlerId,
}

impl Drop for ColumnBinding {
    fn drop(&mut self) {
        self.column.disconnect_changed(self.changed);
    }
}

struct TreeAdjustmentBinding {
    source: Adjustment,
    handler: HandlerId,
}

impl Drop for TreeAdjustmentBinding {
    fn drop(&mut self) {
        self.source.disconnect_value_changed(self.handler);
    }
}

// Stable row identity follows insert/reorder in the same model.
#[derive(Clone)]
struct TreePendingScroll {
    model: ColumnModel,
    row: Option<ColumnIter>,
    column: Option<TreeViewColumn>,
    alignment: Option<(f64, f64)>,
}

// One primary press at widget (x, y) with its modifier state and server time; double marks
// GDK's synthesized double press.
#[derive(Clone, Copy)]
struct TreeRowPress {
    x: i64,
    y: i64,
    state: u32,
    time: u32,
    double: bool,
}

#[derive(Clone)]
struct TreeViewFrame {
    context: CellRenderContext,
    bounds: PixelRect,
    heights: TreeRowHeights,
    header_height: u32,
}

/// GTK's rbtree validation: heights and pushed paddings of validated rows for one measurement
/// key; a row without a height is invalid, valid widths stay in the grow-only column contexts.
#[derive(Default)]
struct TreeRowCache {
    key: Option<TreeMeasureKey>,
    heights: std::collections::BTreeMap<ColumnIter, u32>,
    paddings: Vec<u32>,
}

/// What a validated row size depends on besides its own model data: the render context, the
/// visible columns in order, the expander column and the view's size-affecting settings.
#[derive(Clone)]
struct TreeMeasureKey {
    font: usize,
    style: crate::widget_paint::WidgetPaintStyle,
    direction: WidgetLayoutDirection,
    columns: Vec<TreeViewColumn>,
    expander: Option<TreeViewColumn>,
    separators: (i32, i32, u32),
    grid_lines: TreeViewGridLines,
    fixed_height: bool,
    indentation: u32,
    show_expanders: bool,
}

impl PartialEq for TreeMeasureKey {
    fn eq(&self, other: &Self) -> bool {
        let same_columns = |a: &[TreeViewColumn], b: &[TreeViewColumn]| {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| TreeView::same_column(a, b))
        };
        let same_expander = match (&self.expander, &other.expander) {
            (Some(a), Some(b)) => TreeView::same_column(a, b),
            (None, None) => true,
            _ => false,
        };
        self.font == other.font
            && self.style == other.style
            && self.direction == other.direction
            && same_columns(&self.columns, &other.columns)
            && same_expander
            && self.separators == other.separators
            && self.grid_lines == other.grid_lines
            && self.fixed_height == other.fixed_height
            && self.indentation == other.indentation
            && self.show_expanders == other.show_expanders
    }
}

/// The visible columns with their requested widths and the per-row heights of one pass.
struct TreeRowValidation {
    columns: Vec<TreeViewColumn>,
    widths: Vec<u32>,
    heights: Vec<u32>,
}

// Horizontal and vertical separator style values and the expander extent, in pixels.
struct TreeSeparators {
    horizontal: i32,
    vertical: i32,
    expander: u32,
}

// Row heights of one layout: an explicit uniform height (TreeView::allocate) or GTK's per-row
// validation heights, measured again whenever the rows change.
#[derive(Clone)]
enum TreeRowHeights {
    Uniform(u32),
    Measured,
}

// GtkTreeViewChild: the cell editor is a direct child of the view on the bin window, allocated
// over the edited cell in bin-window coordinates; dropping the record unparents it.
struct TreeViewEditor {
    iter: ColumnIter,
    column: TreeViewColumn,
    renderer: CellRenderer,
    editor: CellEditable,
    done: HandlerId,
    removed: HandlerId,
    canceled: bool,
}

impl Drop for TreeViewEditor {
    fn drop(&mut self) {
        self.editor.disconnect_editing_done(self.done);
        self.editor.disconnect_remove_widget(self.removed);
        self.editor.set_editing_canceled(self.canceled);
        let widget = self.editor.widget();
        if widget.checked_container_parent().ok().flatten().is_some() {
            let _ = widget.unparent();
        }
        let _ = self.renderer.stop_editing(self.canceled);
    }
}

/// Row path, column and the position inside that cell returned by get_path_at_pos.
pub type TreePathHit = (TreePath, TreeViewColumn, i64, i64);

#[derive(Clone)]
pub struct TreeCellAllocation {
    pub iter: ColumnIter,
    pub column: TreeViewColumn,
    pub background: PixelRect,
    pub cell: PixelRect,
}

#[derive(Clone)]
pub struct TreeViewAllocation {
    pub bounds: PixelRect,
    pub header_height: u32,
    pub row_height: u32,
    pub content_width: u32,
    pub content_height: u32,
    pub cells: Vec<TreeCellAllocation>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TreeViewGridLines {
    #[default]
    None,
    Horizontal,
    Vertical,
    Both,
}

type TreeSearchPositionCallback =
    dyn Fn(&TreeView, &crate::window::Window) -> Result<(), TreeViewError>;

#[derive(Clone, Default)]
pub struct TreeSearchPositionFunction(Option<Rc<TreeSearchPositionCallback>>);

impl TreeSearchPositionFunction {
    pub fn new(
        callback: impl Fn(&TreeView, &crate::window::Window) -> Result<(), TreeViewError> + 'static,
    ) -> Self {
        Self(Some(Rc::new(callback)))
    }

    pub fn is_default(&self) -> bool {
        self.0.is_none()
    }

    pub fn same_function(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (None, None) => true,
            (Some(left), Some(right)) => Rc::ptr_eq(left, right),
            _ => false,
        }
    }

    pub fn position(
        &self,
        view: &TreeView,
        window: &crate::window::Window,
    ) -> Result<(), TreeViewError> {
        match &self.0 {
            Some(callback) => callback(view, window),
            None => view.position_search_popup_default(window),
        }
    }
}

struct TreeSearchPositionContext {
    tree: GdkRectangle,
    workarea: GdkRectangle,
}

struct TreeSearchMenuWatch {
    popover: crate::popover::WeakPopover,
    closed: HandlerId,
    lifecycle: HandlerId,
}

impl Drop for TreeSearchMenuWatch {
    fn drop(&mut self) {
        if let Some(popover) = self.popover.upgrade() {
            popover.disconnect_closed(self.closed);
            popover.widget().disconnect_changed(self.lifecycle);
        }
    }
}

// The popup owns its window, entry, handlers and timers; dropping it cancels all of them, so
// callbacks always act on the current popup only.
struct TreeSearchPopup {
    window: crate::window::Window,
    entry: Entry,
    changed: HandlerId,
    activated: HandlerId,
    preedit: HandlerId,
    populate: HandlerId,
    events: HandlerId,
    key: EventController,
    focus_device: RefCell<Option<crate::gdk_device::WeakGdkDevice>>,
    menu: RefCell<Option<TreeSearchMenuWatch>>,
    menu_open: Cell<bool>,
    popdown_disabled: Cell<bool>,
    popdown_timeout: RefCell<Option<RuntimeTimer>>,
    selected_ordinal: Cell<usize>,
    timeout: RefCell<Option<RuntimeTimer>>,
}

impl Drop for TreeSearchPopup {
    fn drop(&mut self) {
        self.timeout.take();
        self.popdown_timeout.take();
        self.menu.take();
        self.window.widget().disconnect_event(self.events);
        self.entry.disconnect_populate_popup(self.populate);
        self.entry.disconnect_preedit_changed(self.preedit);
        self.entry.editable().disconnect_text_changed(self.changed);
        self.entry.disconnect_activate(self.activated);
        let _ = self.key.detach();
        self.window.widget().destroy();
        self.entry.widget().destroy();
    }
}

// Records whether the input method committed text or changed preedit during one key filter.
struct TreeSearchImObservation {
    context: crate::im_context::ImContext,
    commit: HandlerId,
    preedit: HandlerId,
    committed: Rc<Cell<bool>>,
    changed: Rc<Cell<bool>>,
}

impl TreeSearchImObservation {
    fn new(context: &crate::im_context::ImContext) -> Self {
        let committed = Rc::new(Cell::new(false));
        let changed = Rc::new(Cell::new(false));
        let flag = committed.clone();
        let commit = context.connect_commit(move |_| flag.set(true));
        let flag = changed.clone();
        let preedit = context.connect_preedit_changed(move |_| flag.set(true));
        Self {
            context: context.clone(),
            commit,
            preedit,
            committed,
            changed,
        }
    }
}

impl Drop for TreeSearchImObservation {
    fn drop(&mut self) {
        self.context.disconnect(self.commit);
        self.context.disconnect(self.preedit);
    }
}

fn is_search_dismiss_key(keyval: u32) -> bool {
    matches!(
        keyval,
        TREE_SEARCH_ESCAPE_KEYVAL
            | TREE_SEARCH_TAB_KEYVAL
            | TREE_SEARCH_KP_TAB_KEYVAL
            | TREE_SEARCH_ISO_LEFT_TAB_KEYVAL
    )
}

impl TreeView {
    pub fn get_search_position_func(&self) -> TreeSearchPositionFunction {
        self.0.search_position.borrow().clone()
    }

    pub fn set_search_position_func(&self, function: Option<TreeSearchPositionFunction>) {
        if self.write_refused() {
            return;
        }
        *self.0.search_position.borrow_mut() = function.unwrap_or_default();
    }

    /// Native callers resolve the current tree origin and monitor workarea before admission.
    pub fn set_search_position_context(
        &self,
        tree: GdkRectangle,
        workarea: GdkRectangle,
    ) -> Result<(), TreeViewError> {
        if tree.width < 0 || tree.height < 0 || workarea.width <= 0 || workarea.height <= 0 {
            return Err(TreeViewError::InvalidValue);
        }
        *self.0.search_context.borrow_mut() = Some(TreeSearchPositionContext { tree, workarea });
        Ok(())
    }

    // Places the popup below the tree's right edge, kept inside the monitor workarea.
    fn position_search_popup_default(
        &self,
        window: &crate::window::Window,
    ) -> Result<(), TreeViewError> {
        let explicit = self
            .0
            .search_context
            .borrow()
            .as_ref()
            .map(|context| (context.tree, context.workarea));
        let (tree, workarea) = match explicit {
            Some(context) => context,
            None => self.native_search_context()?,
        };
        let width = window
            .widget()
            .preferred_axis(crate::widget_layout::WidgetLayoutAxis::Horizontal, -1)
            .map_err(service)?
            .minimum
            .max(1);
        let height = window
            .widget()
            .preferred_axis(crate::widget_layout::WidgetLayoutAxis::Vertical, width)
            .map_err(service)?
            .minimum
            .max(1);
        let tree_right = i64::from(tree.x) + i64::from(tree.width);
        let tree_bottom = i64::from(tree.y) + i64::from(tree.height);
        let work_right = i64::from(workarea.x) + i64::from(workarea.width);
        let work_bottom = i64::from(workarea.y) + i64::from(workarea.height);
        let x = if tree_right > work_right {
            work_right - i64::from(width)
        } else {
            (tree_right - i64::from(width)).max(i64::from(workarea.x))
        };
        let y = if tree_bottom + i64::from(height) > work_bottom {
            work_bottom - i64::from(height)
        } else {
            tree_bottom.max(i64::from(workarea.y))
        };
        let x = i32::try_from(x).map_err(|_| TreeViewError::InvalidValue)?;
        let y = i32::try_from(y).map_err(|_| TreeViewError::InvalidValue)?;
        let allocation = GdkRectangle {
            x: 0,
            y: 0,
            width,
            height,
        };
        window
            .widget()
            .size_allocate_with_baseline(allocation, -1)
            .map_err(service)?;
        // gtk_window_move: root coordinates are never negative, so a "+x+y" geometry moves the
        // popup now when realized and otherwise places it at creation.
        if x >= 0 && y >= 0 {
            window.parse_geometry(&format!("+{x}+{y}"));
        }
        Ok(())
    }

    // As gtk_tree_view_search_position_func: the realized tree window's root origin and
    // size, and the workarea of the monitor showing it, read through the native worker.
    fn native_search_context(&self) -> Result<(GdkRectangle, GdkRectangle), TreeViewError> {
        let windows = self
            .native_window_set()
            .map_err(|_| TreeViewError::Unsupported)?;
        let window = windows[TREE_NATIVE_MAIN].clone();
        let display = window.native_display();
        let desktop = display.native_desktop().ok_or(TreeViewError::Unsupported)?;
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
            .ok_or(TreeViewError::Unsupported)?
            .get_workarea();
        let allocation = self.widget().allocation();
        let pixel = |value: f64| whole_pixel(value.trunc());
        Ok((
            GdkRectangle {
                x: pixel(origin.x)?,
                y: pixel(origin.y)?,
                width: allocation.width,
                height: allocation.height,
            },
            GdkRectangle {
                x: pixel(workarea.x)?,
                y: pixel(workarea.y)?,
                width: pixel(workarea.width)?,
                height: pixel(workarea.height)?,
            },
        ))
    }

    pub fn search_popup_window(&self) -> Option<crate::window::Window> {
        self.0
            .search_popup
            .borrow()
            .as_ref()
            .map(|popup| popup.window.clone())
    }

    fn forward(&self, result: Result<(), TreeViewError>) {
        if let Err(error) = result {
            *self.0.forwarding_error.borrow_mut() = Some(error);
        }
    }

    fn current_search_popup(&self) -> Option<Rc<TreeSearchPopup>> {
        self.0.search_popup.borrow().clone()
    }

    // Sends synthetic focus changes to a realized target for every keyboard of its display, as
    // GTK does when moving focus into and out of the search entry.
    fn send_search_focus_change(
        &self,
        popup: &TreeSearchPopup,
        target: &WidgetState,
        focus_in: bool,
    ) -> Result<(), TreeViewError> {
        if !target.get_realized() {
            return Ok(());
        }
        let Some(native) = target.get_window() else {
            return Ok(());
        };
        let manager = native
            .event_device_manager()
            .ok_or(TreeViewError::Unsupported)?;
        let trigger = popup
            .focus_device
            .borrow()
            .as_ref()
            .and_then(crate::gdk_device::WeakGdkDevice::upgrade);
        for kind in [
            crate::gdk_device::GdkDeviceType::Master,
            crate::gdk_device::GdkDeviceType::Slave,
            crate::gdk_device::GdkDeviceType::Floating,
        ] {
            for keyboard in manager.list_devices(kind) {
                if keyboard.get_source() != crate::gdk_device::GdkInputSource::Keyboard
                    || keyboard.get_device_type() != crate::gdk_device::GdkDeviceType::Master
                        && native.get_device_events(&keyboard).map_err(service)?.bits() == 0
                {
                    continue;
                }
                let event =
                    GdkEvent::native_focus(&native, trigger.clone(), focus_in).map_err(service)?;
                let _ = target.send_focus_change(&event, true);
            }
        }
        Ok(())
    }

    pub fn hide_search_popup(&self) -> Result<(), TreeViewError> {
        let Some(popup) = self.current_search_popup() else {
            return Ok(());
        };
        if popup.popdown_disabled.get() {
            return Ok(());
        }
        popup.timeout.take();
        self.send_search_focus_change(&popup, &popup.entry.widget(), false)?;
        popup.window.widget().hide().map_err(service)?;
        popup.entry.set_text("").map_err(service)?;
        self.send_search_focus_change(&popup, &self.widget(), true)
    }

    fn timing(&self, purpose: &str) -> Result<RuntimeTimingService, TreeViewError> {
        self.0
            .hover_timing
            .borrow()
            .as_ref()
            .and_then(WeakRuntimeTimingService::upgrade)
            .ok_or_else(|| {
                TreeViewError::Service(format!(
                    "{purpose} requires an active runtime timing service"
                ))
            })
    }

    fn uses_timing(&self, source: &WeakRuntimeTimingService) -> bool {
        self.0
            .hover_timing
            .borrow()
            .as_ref()
            .is_some_and(|current| current.same_service(source))
    }

    // Restarts the dialog timeout; an expiry hides the popup only while its service is current.
    fn arm_search_timeout(&self, popup: &TreeSearchPopup) -> Result<(), TreeViewError> {
        if !popup.window.widget().is_visible() {
            return Ok(());
        }
        let timing = self.timing("interactive search")?;
        popup.timeout.take();
        let source = timing.downgrade();
        let weak = self.downgrade();
        let timer = timing
            .timeout(TREE_SEARCH_DIALOG_TIMEOUT_MS, move || {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                if !view.uses_timing(&source) {
                    return;
                }
                if let Some(popup) = view.current_search_popup() {
                    popup.timeout.take();
                }
                view.forward(view.hide_search_popup());
            })
            .map_err(service)?;
        *popup.timeout.borrow_mut() = Some(timer);
        Ok(())
    }

    fn search_popup_changed(&self, popup: &TreeSearchPopup) -> Result<(), TreeViewError> {
        self.arm_search_timeout(popup)?;
        self.get_selection().unselect_all()?;
        let text = popup.entry.get_text().map_err(service)?;
        let found = !text.is_empty() && self.search_nth(&text, 1, true)?.is_some();
        popup.selected_ordinal.set(usize::from(found));
        Ok(())
    }

    fn move_search_match(&self, popup: &TreeSearchPopup, up: bool) -> Result<bool, TreeViewError> {
        let text = popup.entry.get_text().map_err(service)?;
        if text.is_empty() {
            return Ok(true);
        }
        let selected = popup.selected_ordinal.get();
        let next = if up {
            match selected.checked_sub(1).filter(|next| *next != 0) {
                Some(next) => next,
                None => return Ok(false),
            }
        } else {
            selected + 1
        };
        self.get_selection().unselect_all()?;
        let found = self.search_nth(&text, next, true)?.is_some();
        if found {
            popup.selected_ordinal.set(next);
        } else if selected != 0 {
            self.search_nth(&text, selected, true)?;
        }
        Ok(found)
    }

    fn search_primary_modifier(&self, popup: &TreeSearchPopup) -> Result<u32, TreeViewError> {
        let screen = match popup
            .entry
            .widget()
            .bound_native_screen()
            .map_err(service)?
        {
            Some(screen) => Some(screen),
            None => self.widget().bound_native_screen().map_err(service)?,
        };
        if let Some(screen) = screen {
            if let Some(keymap) = screen.get_prepared_keymap().map_err(service)? {
                return popup
                    .entry
                    .widget()
                    .get_modifier_mask(
                        &keymap,
                        crate::gdk_keymap::GdkModifierIntent::PrimaryAccelerator,
                    )
                    .map_err(service);
            }
        }
        Ok(popup.window.accelerator_policy().primary_modifier())
    }

    fn search_popup_key(
        &self,
        popup: &TreeSearchPopup,
        event: &crate::event_controller::ControllerKeyEvent,
    ) -> Result<bool, TreeViewError> {
        let keyval = event.keyval;
        let up = match keyval {
            key if is_search_dismiss_key(key) => {
                self.hide_search_popup()?;
                return Ok(true);
            }
            TREE_SEARCH_UP_KEYVAL | TREE_SEARCH_KP_UP_KEYVAL => true,
            TREE_SEARCH_DOWN_KEYVAL | TREE_SEARCH_KP_DOWN_KEYVAL => false,
            key if key == u32::from(b'g') || key == u32::from(b'G') => {
                let primary = self.search_primary_modifier(popup)?;
                let modifiers = event.state & (primary | crate::accelerator::ACCEL_SHIFT);
                if modifiers == primary | crate::accelerator::ACCEL_SHIFT {
                    true
                } else if modifiers == primary {
                    false
                } else {
                    return Ok(false);
                }
            }
            _ => return Ok(false),
        };
        if !self.move_search_match(popup, up)? {
            popup.entry.widget().request_error_bell().map_err(service)?;
        }
        if popup.timeout.borrow().is_some() {
            self.arm_search_timeout(popup)?;
        }
        Ok(true)
    }

    fn search_popup_event(
        &self,
        popup: &TreeSearchPopup,
        event: &GdkEvent,
    ) -> Result<bool, TreeViewError> {
        match event.get_event_type() {
            GdkEventType::Delete | GdkEventType::ButtonPress => {
                let device = if event.get_event_type() == GdkEventType::ButtonPress {
                    event
                        .get_device()
                        .and_then(|device| device.get_associated_device())
                } else {
                    None
                };
                *popup.focus_device.borrow_mut() =
                    device.as_ref().map(crate::gdk_device::GdkDevice::downgrade);
                self.hide_search_popup()?;
                Ok(true)
            }
            GdkEventType::Scroll => {
                let up = match event.get_scroll_direction() {
                    Some(crate::gdk_event::GdkScrollDirection::Up) => true,
                    Some(crate::gdk_event::GdkScrollDirection::Down) => false,
                    _ => return Ok(false),
                };
                self.move_search_match(popup, up)?;
                if popup.timeout.borrow().is_some() {
                    self.arm_search_timeout(popup)?;
                }
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    // While the entry's context menu is open the popup stays up; closing it re-enables popdown
    // after a short grace period.
    fn watch_search_menu(
        &self,
        popup: &TreeSearchPopup,
        menu: &crate::popover::Popover,
    ) -> Result<(), TreeViewError> {
        popup.menu_open.set(true);
        popup.popdown_disabled.set(true);
        popup.popdown_timeout.take();
        popup.menu.take();
        let weak = self.downgrade();
        let closed = menu.connect_closed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.search_menu_closed();
            }
        });
        let weak = self.downgrade();
        let lifecycle = menu.widget().connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(view) = weak.upgrade() {
                    view.search_menu_closed();
                }
            }
        });
        let lifecycle = match lifecycle {
            Ok(handler) => handler,
            Err(error) => {
                menu.disconnect_closed(closed);
                return Err(service(error));
            }
        };
        *popup.menu.borrow_mut() = Some(TreeSearchMenuWatch {
            popover: menu.downgrade(),
            closed,
            lifecycle,
        });
        Ok(())
    }

    fn search_menu_closed(&self) {
        if let Some(popup) = self.current_search_popup() {
            if popup.menu_open.replace(false) {
                self.forward(self.arm_search_popdown(&popup));
            }
        }
    }

    fn arm_search_popdown(&self, popup: &TreeSearchPopup) -> Result<(), TreeViewError> {
        let timing = self.timing("search menu retirement")?;
        let source = timing.downgrade();
        let weak = self.downgrade();
        let timer = timing
            .timeout_full(
                crate::context::HIGH_TIMEOUT_PRIORITY,
                TREE_SEARCH_POPDOWN_GRACE_MS,
                move || {
                    let Some(view) = weak.upgrade() else {
                        return;
                    };
                    let Some(popup) = view.current_search_popup() else {
                        return;
                    };
                    if view.uses_timing(&source) && !popup.menu_open.get() {
                        popup.popdown_timeout.take();
                        popup.popdown_disabled.set(false);
                    }
                },
            )
            .map_err(service)?;
        *popup.popdown_timeout.borrow_mut() = Some(timer);
        Ok(())
    }

    fn visible_search_popup(&self) -> Option<Rc<TreeSearchPopup>> {
        self.current_search_popup()
            .filter(|popup| popup.window.widget().is_visible())
    }

    fn ensure_search_popup(&self) -> Result<Rc<TreeSearchPopup>, TreeViewError> {
        if let Some(popup) = self
            .current_search_popup()
            .filter(|popup| !popup.window.widget().is_destroyed())
        {
            return Ok(popup);
        }
        let parent = self.widget().containing_window().map_err(service)?;
        let environment = parent
            .as_ref()
            .map(|parent| parent.environment())
            .unwrap_or_else(crate::window_group::WindowEnvironment::new);
        let window = crate::window::Window::with_type_environment(
            crate::window::WindowType::Popup,
            &environment,
        )
        .map_err(service)?;
        let entry = Entry::new("").map_err(service)?;
        entry.set_width_chars(TREE_SEARCH_ENTRY_WIDTH_CHARS);
        entry.widget().show().map_err(service)?;
        let container = crate::widget_box::WidgetBox::new(crate::box_layout::BoxOrientation::Horizontal, 0);
        let border = TREE_SEARCH_POPUP_BORDER as i16;
        container
            .widget()
            .set_margins(crate::widget_layout::WidgetMargins {
                left: border,
                right: border,
                top: border,
                bottom: border,
            })
            .map_err(service)?;
        container
            .pack_start(OwnedWidget::new(entry.clone()), true, true, 0)
            .map_err(service)?;
        container.widget().show().map_err(service)?;
        window.set_modal(true).map_err(service)?;
        window
            .set_child(Some(&OwnedWidget::new(container)))
            .map_err(service)?;
        if let Some(parent) = parent {
            window.set_transient_for(Some(&parent)).map_err(service)?;
        }
        let weak = self.downgrade();
        let changed = entry.editable().connect_text_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                if let Some(popup) = view.visible_search_popup() {
                    view.forward(view.search_popup_changed(&popup));
                }
            }
        });
        let weak = self.downgrade();
        let preedit = entry.connect_preedit_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                if let Some(popup) = view.visible_search_popup() {
                    view.forward(view.arm_search_timeout(&popup));
                }
            }
        });
        let weak = self.downgrade();
        let populate = entry.connect_populate_popup(false, move |request| {
            if request.popup.downcast_ref::<crate::menu::Menu>().is_none() {
                return;
            }
            let Some(view) = weak.upgrade() else {
                return;
            };
            let Some(popup) = view.visible_search_popup() else {
                return;
            };
            if let Some(menu) = request.entry.current_popup() {
                let shown = menu.child().is_some_and(|child| {
                    child
                        .widget_state()
                        .shares_state_with(&request.popup.widget_state())
                });
                if shown {
                    view.forward(view.watch_search_menu(&popup, &menu));
                }
            }
        });
        let weak = self.downgrade();
        let activated = entry.connect_activate(move |_| {
            let Some(view) = weak.upgrade() else {
                return;
            };
            let result = view.hide_search_popup().and_then(|_| {
                let (path, column) = view.get_cursor()?;
                if let Some(path) = path {
                    if view.get_selection().path_is_selected(&path)? {
                        view.row_activated(&path, column.as_ref())?;
                    }
                }
                Ok(())
            });
            view.forward(result);
        });
        let key = EventController::with_class(
            &entry.widget(),
            Rc::new(TreeSearchKeyController(self.downgrade())),
        )
        .map_err(service)?;
        key.set_propagation_phase(PropagationPhase::Capture)
            .map_err(service)?;
        let weak = self.downgrade();
        let events = window
            .widget()
            .connect_event(move |event| {
                let Some(view) = weak.upgrade() else {
                    return false;
                };
                let Some(popup) = view.visible_search_popup() else {
                    return false;
                };
                match view.search_popup_event(&popup, &event.event) {
                    Ok(handled) => handled,
                    Err(error) => {
                        view.forward(Err(error));
                        true
                    }
                }
            })
            .map_err(service)?;
        let popup = Rc::new(TreeSearchPopup {
            window,
            entry,
            changed,
            activated,
            preedit,
            populate,
            events,
            key,
            focus_device: RefCell::new(None),
            menu: RefCell::new(None),
            menu_open: Cell::new(false),
            popdown_disabled: Cell::new(false),
            popdown_timeout: RefCell::new(None),
            selected_ordinal: Cell::new(0),
            timeout: RefCell::new(None),
        });
        let retired = self.0.search_popup.replace(Some(popup.clone()));
        drop(retired);
        Ok(popup)
    }

    fn show_search_popup_with_device(
        &self,
        keybinding: bool,
        device: Option<&crate::gdk_device::GdkDevice>,
    ) -> Result<bool, TreeViewError> {
        if !keybinding && !self.get_enable_search() || self.get_search_entry().is_some() {
            return Ok(false);
        }
        if self.visible_search_popup().is_some() {
            return Ok(true);
        }
        let focused = self.widget().has_focus()
            || self
                .get_columns()
                .iter()
                .any(|column| column.get_visible() && column.get_button().widget().has_focus());
        if !focused || self.get_search_column() < 0 {
            return Ok(false);
        }
        let popup = self.ensure_search_popup()?;
        if keybinding {
            popup.entry.set_text("").map_err(service)?;
        }
        self.get_search_position_func()
            .position(self, &popup.window)?;
        popup
            .entry
            .grab_focus_without_selecting()
            .map_err(service)?;
        *popup.focus_device.borrow_mut() = device.map(crate::gdk_device::GdkDevice::downgrade);
        popup.window.widget().show().map_err(service)?;
        self.send_search_focus_change(&popup, &popup.entry.widget(), true)?;
        self.search_popup_changed(&popup)?;
        Ok(true)
    }

    // Called by the WidgetClass after its inherited binding handler: text the hidden entry's
    // input method commits or composes opens the popup and searches; focus stays on the view.
    fn search_keypress_after_bindings(&self, event: &GdkEvent) -> Result<bool, TreeViewError> {
        if event.get_event_type() != GdkEventType::KeyPress
            || !self.widget().has_focus()
            || !self.get_enable_search()
            || self.get_search_entry().is_some()
            || event.get_keyval().is_some_and(is_search_dismiss_key)
        {
            return Ok(false);
        }
        let popup = self.ensure_search_popup()?;
        if popup.window.widget().is_visible() {
            return Ok(false);
        }
        let context = popup.entry.input_method().map_err(service)?;
        let _ = context.take_error();
        let observation = TreeSearchImObservation::new(&context);
        let filtered = context.filter_keypress(event);
        let (committed, preedit) = (observation.committed.get(), observation.changed.get());
        drop(observation);
        if let Some(error) = context.take_error() {
            return Err(service(error));
        }
        filtered.map_err(service)?;
        if !committed && !preedit {
            return Ok(false);
        }
        if !self.show_search_popup_with_device(false, event.get_device().as_ref())? {
            popup.entry.set_text("").map_err(service)?;
            return Ok(false);
        }
        let text = popup.entry.get_text().map_err(service)?;
        if !text.is_empty() && self.get_model().is_some() {
            self.search(&text)?;
        }
        self.widget().grab_focus().map_err(service)?;
        Ok(true)
    }
}

struct SearchEntryBinding {
    entry: Entry,
    editable: EditableModel,
    handler: HandlerId,
}

impl Drop for SearchEntryBinding {
    fn drop(&mut self) {
        self.editable.disconnect_text_changed(self.handler);
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeViewProperty {
    ActivateOnSingleClick,
    HeadersVisible,
    HeadersClickable,
    ShowExpanders,
    LevelIndentation,
    EnableSearch,
    SearchColumn,
    Model,
    ExpanderColumn,
    TooltipColumn,
    GridLines,
    EnableTreeLines,
    FixedHeightMode,
    UbuntuAlmostFixedHeightMode,
    HoverSelection,
    HoverExpand,
    RulesHint,
    RubberBanding,
    Reorderable,
}

impl TreeViewProperty {
    /// The GObject property name its widget notify carries.
    pub const fn name(self) -> &'static str {
        match self {
            Self::ActivateOnSingleClick => "activate-on-single-click",
            Self::HeadersVisible => "headers-visible",
            Self::HeadersClickable => "headers-clickable",
            Self::ShowExpanders => "show-expanders",
            Self::LevelIndentation => "level-indentation",
            Self::EnableSearch => "enable-search",
            Self::SearchColumn => "search-column",
            Self::Model => "model",
            Self::ExpanderColumn => "expander-column",
            Self::TooltipColumn => "tooltip-column",
            Self::GridLines => "enable-grid-lines",
            Self::EnableTreeLines => "enable-tree-lines",
            Self::FixedHeightMode => "fixed-height-mode",
            Self::UbuntuAlmostFixedHeightMode => "ubuntu-almost-fixed-height-mode",
            Self::HoverSelection => "hover-selection",
            Self::HoverExpand => "hover-expand",
            Self::RulesHint => "rules-hint",
            Self::RubberBanding => "rubber-banding",
            Self::Reorderable => "reorderable",
        }
    }
}

#[derive(Clone)]
pub enum TreeViewValue {
    Bool(bool),
    I32(i32),
    Model(Option<ColumnModel>),
    Column(Option<TreeViewColumn>),
    GridLines(TreeViewGridLines),
}

#[derive(Clone)]
pub struct TreeViewPropertyChange {
    pub property: TreeViewProperty,
    pub value: TreeViewValue,
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TreeViewNotificationState {
    Running,
    Restart,
    Stopped,
}

/// Defers property notifications until finished or dropped; nested freezes deliver at the
/// outermost thaw.
pub struct TreeViewNotificationFreeze(TreeView);

impl TreeViewNotificationFreeze {
    pub fn finish(self) {}
}

impl Drop for TreeViewNotificationFreeze {
    fn drop(&mut self) {
        self.0.thaw_notifications();
    }
}

struct ViewState {
    model: Option<ModelBinding>,
    /// GTK's is_list: whether the last model set was list-only; unsetting the model keeps it.
    is_list: bool,
    columns: Vec<ColumnBinding>,
    /// Rows in display order (expanded ancestors only), computed on demand after a change.
    visible: Option<Rc<Vec<(ColumnIter, TreePath)>>>,
    row_cache: TreeRowCache,
    expanded: Vec<ColumnIter>,
    cursor: Option<ColumnIter>,
    focus_column: Option<TreeViewColumn>,
    headers_visible: bool,
    activate_single: bool,
    show_expanders: bool,
    indentation: u32,
    enable_search: bool,
    search_column: i32,
    tooltip_column: i32,
    separator: Option<TreeRowSeparatorFunction>,
    search_equal: TreeSearchEqualFunction,
    search_equal_data: Option<Rc<dyn Any>>,
    search_equal_destroy: Option<TreeSearchDestroyFunction>,
    destroy_count: Option<TreeDestroyCountFunction>,
    destroy_rows: Vec<(ColumnIter, Rc<TreePath>)>,
    column_drop: Option<TreeColumnDropFunction>,
    expander_column: Option<TreeViewColumn>,
    allocation: Option<TreeViewAllocation>,
    grid_lines: TreeViewGridLines,
    tree_lines: bool,
    fixed_height: bool,
    almost_fixed_height: bool,
    hover_selection: bool,
    draw_keyfocus: bool,
    hover_expand: bool,
    hover_row: Option<ColumnIter>,
    rules_hint: bool,
    rubber_banding: bool,
    rubber_band: Option<TreeRubberBand>,
    reorderable: bool,
    drag_source: Option<TreeViewDragConfiguration>,
    drag_dest: Option<TreeViewDragConfiguration>,
    drag_destination: Option<ColumnIter>,
    drag_empty_destination: bool,
    drag_position: TreeViewDropPosition,
    hadjustment: Adjustment,
    vadjustment: Adjustment,
}

struct ViewInner {
    body: WidgetBox,
    headers: WidgetBox,
    rows: WidgetBox,
    state: RefCell<ViewState>,
    class: Rc<dyn TreeViewClass>,
    selection: TreeSelection,
    syncing: Cell<bool>,
    columns_changed: Signal<TreeView>,
    cursor_changed: Signal<TreeView>,
    row_activated: Signal<TreeRowEvent>,
    row_expanded: Signal<TreeRowEvent>,
    row_collapsed: Signal<TreeRowEvent>,
    test_expand: Signal<TreeRowEvent, bool>,
    test_collapse: Signal<TreeRowEvent, bool>,
    actions: Signal<TreeViewActionRequest, bool>,
    property_changed: Signal<TreeViewPropertyChange>,
    notifications: RefCell<Vec<(TreeViewProperty, Rc<Cell<TreeViewNotificationState>>)>>,
    notification_pending: RefCell<Vec<TreeViewProperty>>,
    notification_freeze: Cell<usize>,
    forwarding_error: RefCell<Option<TreeViewError>>,
    search_entry: RefCell<Option<SearchEntryBinding>>,
    search_position: RefCell<TreeSearchPositionFunction>,
    search_context: RefCell<Option<TreeSearchPositionContext>>,
    search_device: RefCell<Option<crate::gdk_device::WeakGdkDevice>>,
    search_popup: RefCell<Option<Rc<TreeSearchPopup>>>,
    retiring: Cell<bool>,
    tooltip_handler: Cell<Option<HandlerId>>,
    search_lifecycle: Cell<Option<HandlerId>>,
    input_controller: RefCell<Option<EventController>>,
    drag_controller: RefCell<Option<EventController>>,
    header_controller: RefCell<Option<EventController>>,
    frame: RefCell<Option<TreeViewFrame>>,
    pending_scroll: RefCell<Option<TreePendingScroll>>,
    header_extent: Cell<u32>,
    measurement_error: RefCell<Option<TreeViewError>>,
    vertical_origin: Cell<Option<i32>>,
    cursor_offset: Cell<i64>,
    vertical_binding: RefCell<Option<TreeAdjustmentBinding>>,
    horizontal_binding: RefCell<Option<TreeAdjustmentBinding>>,
    editor: RefCell<Option<TreeViewEditor>>,
    pending_editor: RefCell<Option<(ColumnIter, TreeViewColumn, Option<CellRenderer>)>>,
    header_resize: RefCell<Option<TreeHeaderResize>>,
    hover_timing: RefCell<Option<WeakRuntimeTimingService>>,
    hover_owned_timing: RefCell<Option<RuntimeTimingService>>,
    hover_timer: RefCell<Option<RuntimeTimer>>,
    rubber_timer: RefCell<Option<RuntimeTimer>>,
    column_drag: RefCell<Option<TreeColumnDrag>>,
    header_cursor: Cell<bool>,
    // Time and bin position of the last first press, for GTK's own double-click test.
    last_press: Cell<Option<(u32, i64, i64)>>,
    native_failure: RefCell<Option<WidgetNativeError>>,
    native_busy: Cell<bool>,
    native_windows: RefCell<Option<TreeNativeWindows>>,
    scroll_policies: crate::viewport::ScrollablePolicies,
}

impl Drop for ViewInner {
    fn drop(&mut self) {
        if let Some(timing) = self.hover_owned_timing.get_mut().take() {
            timing.close();
        }
        if let Some(handler) = self.tooltip_handler.take() {
            self.body.widget().disconnect_query_tooltip(handler);
        }
        for controller in [
            &mut self.header_controller,
            &mut self.input_controller,
            &mut self.drag_controller,
        ] {
            if let Some(controller) = controller.get_mut().take() {
                let _ = controller.detach();
            }
        }
        if let Some(handler) = self.search_lifecycle.take() {
            self.body.widget().disconnect_changed(handler);
        }
        let destroyed = self.body.widget().is_destroyed();
        let state = self.state.get_mut();
        let data = state.search_equal_data.take();
        if !destroyed {
            retire_tree_search_data(data, state.search_equal_destroy.take());
        }
    }
}

#[derive(Clone)]
pub struct TreeView(Rc<ViewInner>);

#[derive(Clone)]
pub struct WeakTreeView(Weak<ViewInner>);

impl WeakTreeView {
    pub fn upgrade(&self) -> Option<TreeView> {
        self.0.upgrade().map(TreeView)
    }
}

impl WidgetObject for TreeView {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    // Rows, expanders and the edit host are internal: show_all must not reveal an expander
    // the view hides, so it shows only the view; forall still reaches every internal widget.
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        Ok(Vec::new())
    }

    fn forall_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let mut children = self.0.body.forall_children()?;
        if let Some(editor) = self.get_edit_widget() {
            children.push(editor.object());
        }
        Ok(children)
    }

    fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        Some(self)
    }
}

// GtkScrollable: the visible header is the border that does not scroll (GTK get_border).
impl crate::viewport::Scrollable for TreeView {
    fn scroll_adjustment(&self, axis: crate::widget_layout::WidgetLayoutAxis) -> Adjustment {
        match axis {
            crate::widget_layout::WidgetLayoutAxis::Horizontal => self.get_hadjustment(),
            crate::widget_layout::WidgetLayoutAxis::Vertical => self.get_vadjustment(),
        }
    }

    fn set_scroll_adjustment(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        match axis {
            crate::widget_layout::WidgetLayoutAxis::Horizontal => {
                self.set_hadjustment(adjustment)?
            }
            crate::widget_layout::WidgetLayoutAxis::Vertical => self.set_vadjustment(adjustment)?,
        }
        Ok(())
    }

    fn scroll_border(&self) -> Option<crate::widget_paint::WidgetPaintPadding> {
        Some(crate::widget_paint::WidgetPaintPadding {
            top: self.effective_header_height(),
            ..Default::default()
        })
    }

    fn scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
    ) -> crate::viewport::ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }
}

// GtkScrollable hscroll-policy/vscroll-policy; ScrolledWindow sizes the view by them.
impl TreeView {
    pub fn get_scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
    ) -> crate::viewport::ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }

    pub fn set_scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        policy: crate::viewport::ViewportScrollPolicy,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.0
            .scroll_policies
            .set(&self.widget(), axis, policy)
            .map_err(service)
    }
}

impl TreeView {
    pub fn new() -> Result<Self, TreeViewError> {
        Self::with_class(Rc::new(DefaultTreeClass), Rc::new(DefaultSelectionClass))
    }

    pub fn new_with_model(model: &ColumnModel) -> Result<Self, TreeViewError> {
        let view = Self::new()?;
        view.set_model(Some(model))?;
        Ok(view)
    }

    /// Builds the body box (headers above rows) with the tree style properties and the pointer,
    /// header-resize and drag controllers.
    pub fn with_class(
        class: Rc<dyn TreeViewClass>,
        selection_class: Rc<dyn TreeSelectionClass>,
    ) -> Result<Self, TreeViewError> {
        let widget_class = Rc::new(RefCell::new(Weak::new()));
        let weak_class = widget_class.clone();
        let body = WidgetBox::with_class_wrapper(BoxOrientation::Vertical, 0, move |parent| {
            Rc::new(TreeViewWidgetClass {
                parent,
                view: weak_class,
            })
        });
        body.widget()
            .set_constructed_type("GtkTreeView", "treeview");
        body.widget().set_has_window(true).map_err(service)?;
        let style_class = body.widget().style_class();
        let defaults = [
            (
                TREE_EXPANDER_SIZE_PROPERTY,
                crate::style_values::StyleValue::Number(f64::from(DEFAULT_TREE_EXPANDER_SIZE)),
            ),
            (
                TREE_HORIZONTAL_SEPARATOR_PROPERTY,
                crate::style_values::StyleValue::Number(f64::from(
                    DEFAULT_TREE_HORIZONTAL_SEPARATOR,
                )),
            ),
            (
                TREE_VERTICAL_SEPARATOR_PROPERTY,
                crate::style_values::StyleValue::Number(f64::from(DEFAULT_TREE_VERTICAL_SEPARATOR)),
            ),
            (
                TREE_INDENT_EXPANDERS_PROPERTY,
                crate::style_values::StyleValue::Bool(true),
            ),
            (
                TREE_ALLOW_RULES_PROPERTY,
                crate::style_values::StyleValue::Bool(true),
            ),
            (
                TREE_EVEN_ROW_COLOR_PROPERTY,
                crate::style_values::StyleValue::Object(crate::style_values::StyleObject::new(
                    None::<crate::gdk_values::GdkColor>,
                )),
            ),
            (
                TREE_ODD_ROW_COLOR_PROPERTY,
                crate::style_values::StyleValue::Object(crate::style_values::StyleObject::new(
                    None::<crate::gdk_values::GdkColor>,
                )),
            ),
            (
                TREE_GRID_LINE_WIDTH_PROPERTY,
                crate::style_values::StyleValue::Number(f64::from(DEFAULT_TREE_LINE_WIDTH)),
            ),
            (
                TREE_LINE_WIDTH_PROPERTY,
                crate::style_values::StyleValue::Number(f64::from(DEFAULT_TREE_LINE_WIDTH)),
            ),
            (
                TREE_GRID_LINE_PATTERN_PROPERTY,
                crate::style_values::StyleValue::Text(DEFAULT_TREE_LINE_PATTERN.to_owned()),
            ),
            (
                TREE_LINE_PATTERN_PROPERTY,
                crate::style_values::StyleValue::Text(String::new()),
            ),
        ];
        for (name, default) in defaults {
            if style_class.find_style_property(name).is_none() {
                style_class
                    .install_style_property(crate::style_values::StylePropertySpec {
                        name: name.to_owned(),
                        default,
                    })
                    .map_err(service)?;
            }
        }
        body.widget().set_can_focus(true).map_err(service)?;
        body.widget()
            .get_style_context()
            .map_err(service)?
            .add_class(TREE_VIEW_STYLE_CLASS)
            .map_err(service)?;
        let headers = WidgetBox::new(BoxOrientation::Horizontal, 0);
        let rows = WidgetBox::new(BoxOrientation::Vertical, 0);
        headers.widget().set_visible(true).map_err(service)?;
        rows.widget().set_visible(true).map_err(service)?;
        body.pack_start(OwnedWidget::new(headers.clone()), false, true, 0)
            .map_err(service)?;
        body.pack_start(OwnedWidget::new(rows.clone()), true, true, 0)
            .map_err(service)?;
        let horizontal = Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(service)?;
        let vertical = Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(service)?;
        let view = Self(Rc::new_cyclic(|weak| ViewInner {
            body,
            headers,
            rows,
            state: RefCell::new(ViewState {
                model: None,
                is_list: false,
                columns: Vec::new(),
                visible: None,
                row_cache: TreeRowCache::default(),
                expanded: Vec::new(),
                cursor: None,
                focus_column: None,
                headers_visible: true,
                activate_single: false,
                show_expanders: true,
                indentation: 0,
                enable_search: true,
                search_column: -1,
                tooltip_column: -1,
                separator: None,
                search_equal: tree_search_equal_default,
                search_equal_data: None,
                search_equal_destroy: None,
                destroy_count: None,
                destroy_rows: Vec::new(),
                column_drop: None,
                expander_column: None,
                allocation: None,
                grid_lines: TreeViewGridLines::None,
                tree_lines: true,
                fixed_height: false,
                almost_fixed_height: false,
                hover_selection: false,
                draw_keyfocus: true,
                hover_expand: false,
                hover_row: None,
                rules_hint: false,
                rubber_banding: false,
                rubber_band: None,
                reorderable: false,
                drag_source: None,
                drag_dest: None,
                drag_destination: None,
                drag_empty_destination: false,
                drag_position: TreeViewDropPosition::Before,
                hadjustment: horizontal,
                vadjustment: vertical,
            }),
            class,
            selection: TreeSelection(Rc::new(SelectionInner {
                view: WeakTreeView(weak.clone()),
                class: selection_class,
                state: RefCell::new(SelectionState {
                    mode: ListSelectionMode::Single,
                    selected: Vec::new(),
                    anchor: None,
                    filter: None,
                    user_data: None,
                }),
                changed: Signal::new(),
                mode_changed: Signal::new(),
                held_changed: Cell::new(None),
            })),
            syncing: Cell::new(false),
            columns_changed: Signal::new(),
            cursor_changed: Signal::new(),
            row_activated: Signal::new(),
            row_expanded: Signal::new(),
            row_collapsed: Signal::new(),
            test_expand: Signal::new(),
            test_collapse: Signal::new(),
            actions: Signal::new(),
            property_changed: Signal::new(),
            notifications: RefCell::new(Vec::new()),
            notification_pending: RefCell::new(Vec::new()),
            notification_freeze: Cell::new(0),
            forwarding_error: RefCell::new(None),
            search_entry: RefCell::new(None),
            search_position: RefCell::new(TreeSearchPositionFunction::default()),
            search_context: RefCell::new(None),
            search_device: RefCell::new(None),
            search_popup: RefCell::new(None),
            retiring: Cell::new(false),
            tooltip_handler: Cell::new(None),
            search_lifecycle: Cell::new(None),
            input_controller: RefCell::new(None),
            drag_controller: RefCell::new(None),
            header_controller: RefCell::new(None),
            frame: RefCell::new(None),
            pending_scroll: RefCell::new(None),
            header_extent: Cell::new(INITIAL_TREE_HEADER_HEIGHT),
            measurement_error: RefCell::new(None),
            vertical_origin: Cell::new(Some(0)),
            cursor_offset: Cell::new(0),
            vertical_binding: RefCell::new(None),
            horizontal_binding: RefCell::new(None),
            editor: RefCell::new(None),
            pending_editor: RefCell::new(None),
            header_resize: RefCell::new(None),
            hover_timing: RefCell::new(None),
            hover_owned_timing: RefCell::new(None),
            hover_timer: RefCell::new(None),
            rubber_timer: RefCell::new(None),
            column_drag: RefCell::new(None),
            header_cursor: Cell::new(false),
            last_press: Cell::new(None),
            native_failure: RefCell::new(None),
            native_busy: Cell::new(false),
            native_windows: RefCell::new(None),
            scroll_policies: crate::viewport::ScrollablePolicies::default(),
        }));
        *widget_class.borrow_mut() = Rc::downgrade(&view.0);
        view.bind_adjustment(true);
        view.bind_adjustment(false);
        let weak = view.downgrade();
        view.widget()
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .map_err(service)?;
        let weak = view.downgrade();
        let lifecycle = view
            .widget()
            .connect_changed(move |change| {
                if matches!(change, crate::widget::WidgetChange::Destroyed) {
                    if let Some(view) = weak.upgrade() {
                        view.cancel_hover_timeout();
                        view.0.state.borrow_mut().hover_row = None;
                        let popup = view.0.search_popup.take();
                        drop(popup);
                    }
                }
            })
            .map_err(service)?;
        view.0.search_lifecycle.set(Some(lifecycle));
        let controllers = [
            (
                Rc::new(TreePointerController(view.downgrade())) as Rc<dyn EventControllerClass>,
                None,
                &view.0.input_controller,
            ),
            (
                Rc::new(TreeHeaderResizeController(view.downgrade())),
                Some(PropagationPhase::Capture),
                &view.0.header_controller,
            ),
            (
                Rc::new(TreeDragLifecycle(view.downgrade())),
                Some(PropagationPhase::Target),
                &view.0.drag_controller,
            ),
        ];
        for (class, phase, slot) in controllers {
            let controller = EventController::with_class(&view.widget(), class).map_err(service)?;
            if let Some(phase) = phase {
                controller.set_propagation_phase(phase).map_err(service)?;
            } else {
                // The pointer controller's keys stand in for GtkTreeView class bindings.
                controller.run_as_class_handler(
                    crate::event_controller::ClassHandlerSlot::KeysAfterChainUp,
                );
            }
            *slot.borrow_mut() = Some(controller);
        }
        Ok(view)
    }

    pub fn widget(&self) -> WidgetState {
        self.0.body.widget()
    }

    /// Terminal destroy (HexTk design, tests/widgets): a destroyed view refuses every public
    /// write before any change or notify; retire_view_owners runs before the destroyed mark.
    fn write_refused(&self) -> bool {
        self.widget().is_destroyed()
    }

    fn ensure_writable(&self) -> Result<(), TreeViewError> {
        if self.write_refused() {
            return Err(TreeViewError::Destroyed);
        }
        Ok(())
    }

    pub fn body(&self) -> WidgetBox {
        self.0.body.clone()
    }

    pub fn downgrade(&self) -> WeakTreeView {
        WeakTreeView(Rc::downgrade(&self.0))
    }

    pub fn get_model(&self) -> Option<ColumnModel> {
        self.0
            .state
            .borrow()
            .model
            .as_ref()
            .map(|binding| binding.model.clone())
    }

    pub fn get_selection(&self) -> TreeSelection {
        self.0.selection.clone()
    }

    /// Returns the last error raised inside a model, column, timer or popup callback.
    pub fn take_forwarding_error(&self) -> Option<TreeViewError> {
        self.0.forwarding_error.borrow_mut().take()
    }

    /// gtk_widget_has_focus: the window's focus widget while that toplevel has the keyboard
    /// focus (a focus widget of an unfocused toplevel has no focus).
    pub fn has_focus(&self) -> Result<bool, TreeViewError> {
        Ok(self.widget().has_focus())
    }

    // Layout-affecting changes end cell editing and drop the cached allocation.
    fn invalidate(&self) {
        self.stop_cell_editing(true);
        self.0.state.borrow_mut().allocation = None;
    }

    // GObject dispose destroys the instance's handlers: an emission in progress skips the
    // remaining ones and later emissions reach none.
    fn disconnect_view_handlers(&self) {
        self.0.columns_changed.disconnect_all();
        self.0.cursor_changed.disconnect_all();
        self.0.row_activated.disconnect_all();
        self.0.row_expanded.disconnect_all();
        self.0.row_collapsed.disconnect_all();
        self.0.test_expand.disconnect_all();
        self.0.test_collapse.disconnect_all();
        self.0.actions.disconnect_all();
        self.0.property_changed.disconnect_all();
    }

    // Widget destruction releases columns, rows, search state, callback data and the model.
    fn retire_view_owners(&self) {
        if self.0.retiring.replace(true) {
            return;
        }
        self.0.pending_scroll.take();
        self.0.pending_editor.take();
        let editor = self.0.editor.take();
        if let Some(mut editor) = editor {
            editor.canceled = true;
        }
        self.cancel_rubber_band();
        self.cancel_hover_timeout();
        loop {
            let binding = {
                let mut state = self.0.state.borrow_mut();
                if state.columns.is_empty() {
                    break;
                }
                let binding = state.columns.remove(0);
                let same = |column: &Option<TreeViewColumn>| {
                    column
                        .as_ref()
                        .is_some_and(|column| Self::same_column(column, &binding.column))
                };
                if same(&state.focus_column) {
                    state.focus_column = None;
                }
                if same(&state.expander_column) {
                    state.expander_column = None;
                }
                binding
            };
            binding.column.bind_tree_view(None);
            // gtk_tree_view_remove_column unparents the header, so the column keeps a live
            // button after the view's destroy.
            let _ = self.0.headers.remove(binding.admission);
            let _ = binding.column.bind_sort_model(None);
            drop(binding);
            self.emit_columns_changed();
        }
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.expanded.clear();
            state.cursor = None;
            state.hover_row = None;
            state.drag_destination = None;
            state.drag_empty_destination = false;
            state.allocation = None;
            state.destroy_rows.clear();
            state.visible.take()
        };
        drop(retired);
        self.0.frame.take();
        self.0.header_resize.take();
        {
            let mut selection = self.0.selection.0.state.borrow_mut();
            selection.selected.clear();
            selection.anchor = None;
        }
        self.0.search_popup.take();
        self.0.search_entry.take();
        // gtk_tree_view_destroy runs the separator, position, drag and count destroy notifies.
        let functions = {
            let mut state = self.0.state.borrow_mut();
            (
                state.separator.take(),
                state.destroy_count.take(),
                state.column_drop.take(),
            )
        };
        drop(functions);
        drop(self.0.search_position.take());
        let (data, destroy) = {
            let mut state = self.0.state.borrow_mut();
            (state.search_equal_data.take(), state.search_equal_destroy)
        };
        // Destruction notifies only for a nonempty data slot; the callable stays queryable.
        if data.is_some() {
            retire_tree_search_data(data, destroy);
        }
        let model = self.0.state.borrow_mut().model.take();
        if model.is_some() {
            drop(model);
            self.0.state.borrow_mut().search_column = -1;
            self.notify_property(TreeViewProperty::Model);
        }
    }

    pub fn set_model(&self, model: Option<&ColumnModel>) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let current = self.get_model();
        let unchanged = match (&current, model) {
            (None, None) => true,
            (Some(current), Some(model)) => current.same_model(model),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        let had_model = current.is_some();
        self.cancel_rubber_band();
        self.cancel_hover_timeout();
        self.invalidate();
        self.invalidate_row_cache();
        self.0.pending_scroll.take();
        if had_model {
            self.0.vertical_origin.set(Some(0));
        }
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.hover_row = None;
            state.expanded.clear();
            state.destroy_rows.clear();
            state.cursor = None;
            state.drag_destination = None;
            state.drag_empty_destination = false;
            if had_model {
                state.search_column = -1;
            }
            state.model.take()
        };
        drop(retired);
        self.get_selection().commit_selected(Vec::new());
        // Tearing the old model down drops the cursor and emits cursor-changed, set or not.
        if had_model {
            self.emit_cursor_changed();
        }
        if let Some(model) = model {
            let mut binding = ModelBinding {
                model: model.clone(),
                handlers: Vec::new(),
            };
            for kind in MODEL_SIGNALS {
                let weak = self.downgrade();
                let handler = model.connect(kind, move |event| {
                    if let Some(view) = weak.upgrade() {
                        view.forward(view.model_changed(event));
                    }
                });
                binding.handlers.push((kind, handler));
            }
            {
                let mut state = self.0.state.borrow_mut();
                state.model = Some(binding);
                state.is_list =
                    model.get_flags() & crate::column_store::COLUMN_MODEL_LIST_ONLY != 0;
            }
            if self.get_search_column() == -1 {
                for index in 0..model.get_n_columns() {
                    let type_ = model.get_column_type(index).map_err(service)?;
                    if model.can_transform_to_string(&type_) {
                        self.0.state.borrow_mut().search_column = index as i32;
                        break;
                    }
                }
            }
        }
        for column in self.get_columns() {
            column.bind_sort_model(model).map_err(service)?;
        }
        self.synchronize()?;
        self.notify_property(TreeViewProperty::Model);
        self.get_selection().emit_changed()?;
        if self.widget().get_realized() {
            self.widget().queue_resize().map_err(service)?;
        }
        Ok(())
    }

    fn model_changed(
        &self,
        event: &crate::column_store::ColumnModelEvent,
    ) -> Result<(), TreeViewError> {
        let successor = self.deleted_cursor_successor(event)?;
        self.forward_destroy_count(event)?;
        self.invalidate();
        self.invalidate_rows_for(event);
        // gtk_tree_view_row_deleted frees a row's child rbtree with its last child, so the row
        // is no longer expanded (no row-collapsed is emitted).
        if matches!(
            event.kind,
            ColumnSignalKind::RowDeleted | ColumnSignalKind::RowHasChildToggled
        ) {
            if let Some(model) = self.get_model() {
                let expanded = self.0.state.borrow().expanded.clone();
                let kept: Vec<ColumnIter> = expanded
                    .into_iter()
                    .filter(|iter| {
                        model.iter_is_valid(iter) && model.iter_has_child(iter).unwrap_or(false)
                    })
                    .collect();
                self.0.state.borrow_mut().expanded = kept;
            }
        }
        // Grow-only columns keep their measured widths across model changes.
        for column in self.get_columns() {
            if column.get_sizing() != TreeColumnSizing::GrowOnly {
                column.get_cell_area().reset_contexts();
            }
        }
        // GTK moves a deleted cursor first and reports the lost selected row afterwards.
        let selection = self.get_selection();
        if successor.is_some() {
            selection.0.held_changed.set(Some(false));
        }
        let synchronized = self.synchronize();
        let held = selection.0.held_changed.take() == Some(true);
        synchronized?;
        if let Some(row) = successor {
            self.replace_cursor(row)?;
        }
        if held {
            selection.emit_changed()?;
        }
        Ok(())
    }

    // gtk_tree_view_row_deleted: a deleted cursor row passes the cursor to the next row in
    // display order, else to the previous sibling or the parent; Some(None) clears it.
    fn deleted_cursor_successor(
        &self,
        event: &crate::column_store::ColumnModelEvent,
    ) -> Result<Option<Option<ColumnIter>>, TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let (cursor, rows) = {
            let state = self.0.state.borrow();
            (state.cursor, state.destroy_rows.clone())
        };
        let Some(cursor) = cursor.filter(|cursor| {
            event.kind == ColumnSignalKind::RowDeleted && !model.iter_is_valid(cursor)
        }) else {
            return Ok(None);
        };
        let Some(index) = rows.iter().position(|(iter, _)| *iter == cursor) else {
            return Ok(Some(None));
        };
        let depth = rows[index].1.depth();
        let live = |iter: &ColumnIter| model.iter_is_valid(iter);
        let next = rows[index + 1..].iter().find(|(iter, _)| live(iter));
        let previous = || {
            rows[..index]
                .iter()
                .rev()
                .find(|(iter, path)| path.depth() <= depth && live(iter))
        };
        Ok(Some(next.or_else(previous).map(|(iter, _)| *iter)))
    }

    /// gtk_tree_view_focus_to_cursor: no cursor goes to the first selected, else focusable, row
    /// (selected unless multiple); a missing focus column becomes the first visible one.
    fn focus_to_cursor(&self) -> Result<(), TreeViewError> {
        let Some(model) = self.get_model() else {
            return Ok(());
        };
        let rows = self.visible_rows()?;
        if rows.is_empty() || !self.widget().get_realized() {
            return Ok(());
        }
        if self.get_cursor()?.0.is_none() {
            let selected = self.get_selection().get_selected_rows()?.1;
            let target = match selected.into_iter().next() {
                Some(path) => self.resolve(&path).ok().map(|(_, iter)| iter),
                None => rows
                    .iter()
                    .map(|(iter, _)| *iter)
                    .find(|iter| !self.is_separator(&model, iter)),
            };
            if let Some(iter) = target {
                if self.get_selection().get_mode() == ListSelectionMode::Multiple {
                    self.0.state.borrow_mut().cursor = Some(iter);
                    self.widget().queue_draw().map_err(service)?;
                    self.emit_cursor_changed();
                } else {
                    self.replace_cursor(Some(iter))?;
                }
            }
        }
        if self.get_cursor()?.0.is_some() {
            let first = self
                .get_columns()
                .into_iter()
                .find(TreeViewColumn::get_visible);
            let entered = {
                let mut state = self.0.state.borrow_mut();
                state.draw_keyfocus = true;
                let entered = state.focus_column.is_none();
                if entered {
                    state.focus_column = first.clone();
                }
                entered.then_some(first).flatten()
            };
            // The view's first focus grab with no focus column explicitly focuses into the
            // first cell of the new focus column's area (right, or left in RTL).
            if let Some(column) = entered {
                let area = column.get_cell_area();
                if area.get_focus_cell().is_none() {
                    let direction =
                        if self.widget().direction() == WidgetLayoutDirection::RightToLeft {
                            crate::cell_area::CellFocusDirection::Left
                        } else {
                            crate::cell_area::CellFocusDirection::Right
                        };
                    area.focus(direction).map_err(service)?;
                }
            }
        }
        Ok(())
    }

    // gtk_tree_view_real_set_cursor with CLEAR_AND_SELECT for a cursor the model or a collapse
    // took away: the new row is selected, then cursor-changed is emitted.
    fn replace_cursor(&self, row: Option<ColumnIter>) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let row = row.filter(|iter| model.iter_is_valid(iter) && !self.is_separator(&model, iter));
        self.0.state.borrow_mut().cursor = row;
        if let Some(iter) = row {
            self.get_selection()
                .select_cursor_node(self, &model, &iter, false, false)?;
        }
        self.widget().queue_draw().map_err(service)?;
        self.emit_cursor_changed();
        Ok(())
    }

    fn all_rows(model: &ColumnModel) -> Result<Vec<(ColumnIter, TreePath)>, TreeViewError> {
        let mut rows = Vec::new();
        model
            .foreach(|_, path, iter| {
                rows.push((*iter, path.clone()));
                false
            })
            .map_err(service)?;
        Ok(rows)
    }

    pub fn visible_rows(&self) -> Result<Vec<(ColumnIter, TreePath)>, TreeViewError> {
        Ok(self.shared_visible_rows()?.as_ref().clone())
    }

    // The display-order rows, walked like GTK's rbtree: only the children of expanded rows are
    // visited, so a lazy proxy model builds no collapsed level. Cached until the next change.
    fn shared_visible_rows(&self) -> Result<Rc<Vec<(ColumnIter, TreePath)>>, TreeViewError> {
        if let Some(rows) = self.0.state.borrow().visible.clone() {
            return Ok(rows);
        }
        let mut rows = Vec::new();
        if let Some(model) = self.get_model() {
            let expanded: std::collections::BTreeSet<ColumnIter> =
                self.0.state.borrow().expanded.iter().copied().collect();
            let mut indices = Vec::new();
            Self::collect_visible(&model, None, &expanded, &mut indices, &mut rows)?;
        }
        let rows = Rc::new(rows);
        self.0.state.borrow_mut().visible = Some(rows.clone());
        Ok(rows)
    }

    fn collect_visible(
        model: &ColumnModel,
        parent: Option<&ColumnIter>,
        expanded: &std::collections::BTreeSet<ColumnIter>,
        indices: &mut Vec<i32>,
        rows: &mut Vec<(ColumnIter, TreePath)>,
    ) -> Result<(), TreeViewError> {
        let mut child = ColumnIter::invalid();
        if !model.iter_children(&mut child, parent).map_err(service)? {
            return Ok(());
        }
        let mut index = 0_i32;
        loop {
            indices.push(index);
            let path = TreePath::from_indices(indices).map_err(service)?;
            rows.push((child, path));
            if expanded.contains(&child) {
                Self::collect_visible(model, Some(&child), expanded, indices, rows)?;
            }
            indices.pop();
            index += 1;
            if !model.iter_next(&mut child).map_err(service)? {
                return Ok(());
            }
        }
    }

    fn resolve(&self, path: &TreePath) -> Result<(ColumnModel, ColumnIter), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let mut iter = ColumnIter::invalid();
        // The view finds rows by exact path (GTK's rbtree), so a list store's lookup that
        // ignored a deeper path's other indices names no row here.
        if !model.get_iter(&mut iter, path).map_err(service)?
            || model.get_path(&iter).map_err(service)? != *path
        {
            return Err(TreeViewError::InvalidPath);
        }
        Ok((model, iter))
    }

    fn is_separator(&self, model: &ColumnModel, iter: &ColumnIter) -> bool {
        let function = self.0.state.borrow().separator.clone();
        function.is_some_and(|function| function(model, iter))
    }

    /// Rebuilds one row body per visible row; a nested request during a rebuild is ignored.
    pub fn synchronize(&self) -> Result<(), TreeViewError> {
        if self.0.syncing.replace(true) {
            return Ok(());
        }
        let result = self.rebuild_rows();
        self.0.syncing.set(false);
        result
    }

    // GTK draws rows and builds no widget per row: a change refreshes the display rows, drops
    // stale expansion and cursor state, reconciles the selection and queues a resize.
    fn rebuild_rows(&self) -> Result<(), TreeViewError> {
        self.stop_cell_editing(true);
        if let Some(model) = self.get_model() {
            let mut state = self.0.state.borrow_mut();
            state.expanded.retain(|iter| model.iter_is_valid(iter));
            if state.cursor.is_some_and(|iter| !model.iter_is_valid(&iter)) {
                state.cursor = None;
            }
        }
        self.0.state.borrow_mut().visible = None;
        let visible = self.shared_visible_rows()?;
        let mut destroy_rows = Vec::with_capacity(visible.len());
        for (iter, path) in visible.iter() {
            destroy_rows.push((*iter, Rc::new(path.clone())));
        }
        self.0.state.borrow_mut().destroy_rows = destroy_rows;
        self.get_selection().reconcile(&visible)?;
        // Row changes invalidate their rbtree nodes: the view measures and lays out again.
        self.widget().queue_resize().map_err(service)
    }

    pub fn get_columns(&self) -> Vec<TreeViewColumn> {
        self.0
            .state
            .borrow()
            .columns
            .iter()
            .map(|binding| binding.column.clone())
            .collect()
    }

    pub fn get_n_columns(&self) -> usize {
        self.0.state.borrow().columns.len()
    }

    pub fn get_column(&self, index: i32) -> Option<TreeViewColumn> {
        usize::try_from(index)
            .ok()
            .and_then(|index| self.get_columns().get(index).cloned())
    }

    pub fn same_column(a: &TreeViewColumn, b: &TreeViewColumn) -> bool {
        a.header().widget().shares_state_with(&b.header().widget())
    }

    fn column_index(&self, column: &TreeViewColumn) -> Option<usize> {
        self.0
            .state
            .borrow()
            .columns
            .iter()
            .position(|binding| Self::same_column(&binding.column, column))
    }

    fn owns_column(&self, column: &TreeViewColumn) -> bool {
        self.column_index(column).is_some()
    }

    pub fn append_column(&self, column: &TreeViewColumn) -> Result<usize, TreeViewError> {
        self.insert_column(column, -1)
    }

    pub fn insert_column(
        &self,
        column: &TreeViewColumn,
        position: i32,
    ) -> Result<usize, TreeViewError> {
        self.ensure_writable()?;
        if self.get_fixed_height_mode() && column.get_sizing() != TreeColumnSizing::Fixed {
            return Err(TreeViewError::InvalidValue);
        }
        if column.header().widget().has_container_parent() || self.owns_column(column) {
            return Err(TreeViewError::AlreadyAttached);
        }
        self.invalidate();
        column
            .bind_sort_model(self.get_model().as_ref())
            .map_err(service)?;
        let admission = self
            .0
            .headers
            .pack_start(
                OwnedWidget::new(column.header()),
                column.get_expand(),
                true,
                0,
            )
            .map_err(service)?;
        let weak = self.downgrade();
        let changed = column.connect_changed(move |property| {
            if matches!(
                property,
                TreeColumnProperty::Width | TreeColumnProperty::XOffset
            ) {
                return;
            }
            if let Some(view) = weak.upgrade() {
                view.invalidate();
                view.forward(view.synchronize());
            }
        });
        let index = match usize::try_from(position) {
            Ok(position) => position.min(self.get_n_columns()),
            Err(_) => self.get_n_columns(),
        };
        self.0.state.borrow_mut().columns.insert(
            index,
            ColumnBinding {
                column: column.clone(),
                admission,
                changed,
            },
        );
        column.bind_tree_view(Some(self));
        self.0
            .headers
            .reorder_child(admission, index as i32)
            .map_err(service)?;
        self.synchronize()?;
        self.emit_columns_changed();
        Ok(self.get_n_columns())
    }

    pub fn remove_column(&self, column: &TreeViewColumn) -> Result<usize, TreeViewError> {
        self.ensure_writable()?;
        let index = self
            .column_index(column)
            .ok_or(TreeViewError::ForeignColumn)?;
        self.invalidate();
        let retired = self.0.state.borrow_mut().columns.remove(index);
        column.bind_tree_view(None);
        self.0.headers.remove(retired.admission).map_err(service)?;
        column.bind_sort_model(None).map_err(service)?;
        drop(retired);
        {
            let mut state = self.0.state.borrow_mut();
            let same = |other: &Option<TreeViewColumn>| {
                other
                    .as_ref()
                    .is_some_and(|other| Self::same_column(other, column))
            };
            if same(&state.focus_column) {
                state.focus_column = None;
            }
            if same(&state.expander_column) {
                state.expander_column = None;
            }
        }
        self.synchronize()?;
        self.emit_columns_changed();
        Ok(self.get_n_columns())
    }

    pub fn move_column_after(
        &self,
        column: &TreeViewColumn,
        base: Option<&TreeViewColumn>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let from = self
            .column_index(column)
            .ok_or(TreeViewError::ForeignColumn)?;
        if base.is_some_and(|base| Self::same_column(base, column)) {
            return Ok(());
        }
        let to = match base {
            Some(base) => {
                self.column_index(base)
                    .ok_or(TreeViewError::ForeignColumn)?
                    + 1
            }
            None => 0,
        };
        // Already right after the base (or first): gtk_tree_view_move_column_after returns.
        if to == from {
            return Ok(());
        }
        self.invalidate();
        let (id, index) = {
            let mut state = self.0.state.borrow_mut();
            let item = state.columns.remove(from);
            let id = item.admission;
            let index = if from < to { to - 1 } else { to };
            state.columns.insert(index, item);
            (id, index)
        };
        self.0
            .headers
            .reorder_child(id, index as i32)
            .map_err(service)?;
        self.synchronize()?;
        self.emit_columns_changed();
        Ok(())
    }

    pub fn insert_column_with_attributes(
        &self,
        position: i32,
        title: &str,
        renderer: &CellRenderer,
        attributes: &[(&str, usize)],
    ) -> Result<usize, TreeViewError> {
        self.ensure_writable()?;
        let column =
            TreeViewColumn::new_with_attributes(title, renderer, attributes).map_err(service)?;
        self.insert_column(&column, position)
    }

    pub fn insert_column_with_data_func(
        &self,
        position: i32,
        title: &str,
        renderer: &CellRenderer,
        function: Option<CellDataFunc>,
    ) -> Result<usize, TreeViewError> {
        self.ensure_writable()?;
        let column = TreeViewColumn::new().map_err(service)?;
        column.set_title(title).map_err(service)?;
        column.pack_start(renderer, true).map_err(service)?;
        column
            .set_cell_data_func(renderer, function)
            .map_err(service)?;
        self.insert_column(&column, position)
    }

    fn emit_columns_changed(&self) {
        self.0.columns_changed.emit(self);
        self.0.class.columns_changed(self);
    }

    fn emit_cursor_changed(&self) {
        self.0.cursor_changed.emit(self);
        self.0.class.cursor_changed(self);
    }

    fn row_event(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
    ) -> Result<TreeRowEvent, TreeViewError> {
        if column.is_some_and(|column| !self.owns_column(column)) {
            return Err(TreeViewError::ForeignColumn);
        }
        let (model, iter) = self.resolve(path)?;
        Ok(TreeRowEvent {
            model,
            iter,
            path: path.clone(),
            column: column.cloned(),
        })
    }

    pub fn row_expanded(&self, path: &TreePath) -> Result<bool, TreeViewError> {
        let (_, iter) = self.resolve(path)?;
        Ok(self.0.state.borrow().expanded.contains(&iter))
    }

    /// Whether every proper ancestor of the path is expanded: GTK's rbtree holds a node only
    /// for such rows (_gtk_tree_view_find_node).
    fn ancestors_expanded(&self, path: &TreePath) -> Result<bool, TreeViewError> {
        let mut ancestor = path.clone();
        while ancestor.up() && ancestor.depth() != 0 {
            if !self.row_expanded(&ancestor)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // Test handlers or the class may veto; collapsing first reports the destroyed child rows. A
    // row under a collapsed ancestor has no node to expand or collapse.
    fn change_expansion(&self, path: &TreePath, expand: bool) -> Result<bool, TreeViewError> {
        let event = self.row_event(path, None)?;
        if !event.model.iter_has_child(&event.iter).map_err(service)?
            || self.row_expanded(path)? == expand
            || !self.ancestors_expanded(path)?
        {
            return Ok(false);
        }
        let veto = if expand {
            self.0.test_expand.emit_handled(&event).is_some()
                || self.0.class.test_expand_row(self, &event)
        } else {
            self.0.test_collapse.emit_handled(&event).is_some()
                || self.0.class.test_collapse_row(self, &event)
        };
        // A test handler that destroyed the view leaves nothing to expand or collapse.
        if veto || self.write_refused() {
            return Ok(false);
        }
        let hidden_cursor = !expand && {
            let cursor = self.get_cursor()?.0;
            cursor.is_some_and(|cursor| path.is_ancestor(&cursor))
        };
        if !expand {
            let mut child_path = path.clone();
            child_path.append_index(0).map_err(service)?;
            let count = self
                .0
                .state
                .borrow()
                .destroy_rows
                .iter()
                .filter(|(_, other)| path.is_ancestor(other))
                .count();
            self.emit_destroy_count(&child_path, count);
        }
        self.invalidate();
        self.invalidate_row(&event.iter);
        {
            let mut state = self.0.state.borrow_mut();
            if expand {
                state.expanded.push(event.iter);
            } else {
                // Collapsing frees the row's child rbtree, so descendants lose their expansion.
                let model = &event.model;
                state.expanded.retain(|iter| {
                    *iter != event.iter
                        && !model
                            .get_path(iter)
                            .is_ok_and(|other| path.is_ancestor(&other))
                });
            }
        }
        self.synchronize()?;
        if hidden_cursor {
            self.replace_cursor(Some(event.iter))?;
        }
        if expand {
            self.0.row_expanded.emit(&event);
            self.0.class.row_expanded(self, &event);
        } else {
            self.0.row_collapsed.emit(&event);
            self.0.class.row_collapsed(self, &event);
        }
        Ok(true)
    }

    pub fn expand_row(&self, path: &TreePath, open_all: bool) -> Result<bool, TreeViewError> {
        self.ensure_writable()?;
        let changed = self.change_expansion(path, true)?;
        if open_all {
            let (model, _) = self.resolve(path)?;
            for (_, descendant) in Self::all_rows(&model)? {
                if path.is_ancestor(&descendant) {
                    self.change_expansion(&descendant, true)?;
                }
            }
        }
        Ok(changed)
    }

    pub fn collapse_row(&self, path: &TreePath) -> Result<bool, TreeViewError> {
        self.ensure_writable()?;
        self.change_expansion(path, false)
    }

    pub fn expand_all(&self) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        for (_, path) in Self::all_rows(&model)? {
            self.expand_row(&path, false)?;
        }
        Ok(())
    }

    pub fn collapse_all(&self) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        for (_, path) in Self::all_rows(&model)? {
            self.collapse_row(&path)?;
        }
        Ok(())
    }

    /// gtk_tree_view_expand_to_path: expands every prefix of the path, the path itself
    /// included; a prefix naming no row expands nothing and the walk goes on.
    pub fn expand_to_path(&self, path: &TreePath) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.get_model().ok_or(TreeViewError::NoModel)?;
        let mut prefix = TreePath::new();
        for index in path.indices() {
            prefix.append_index(*index).map_err(service)?;
            match self.expand_row(&prefix, false) {
                Ok(_) | Err(TreeViewError::InvalidPath) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    // The ancestors of a row, outermost first, so the row itself becomes visible (search).
    fn expand_ancestors(&self, path: &TreePath) -> Result<(), TreeViewError> {
        let mut ancestors = Vec::new();
        let mut current = path.clone();
        while current.up() {
            if current.depth() != 0 {
                ancestors.push(current.clone());
            }
        }
        for ancestor in ancestors.into_iter().rev() {
            self.expand_row(&ancestor, false)?;
        }
        Ok(())
    }

    pub fn map_expanded_rows(
        &self,
        mut function: impl FnMut(&TreeView, &TreePath),
    ) -> Result<usize, TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let expanded = self.0.state.borrow().expanded.clone();
        let mut count = 0;
        for (iter, path) in Self::all_rows(&model)? {
            if expanded.contains(&iter) {
                function(self, &path);
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn row_activated(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        // gtk_tree_view_row_activated passes any column through, one of another view too.
        let (model, iter) = self.resolve(path)?;
        let event = TreeRowEvent {
            model,
            iter,
            path: path.clone(),
            column: column.cloned(),
        };
        // RUN_LAST: ordinary handlers, the class handler, then the after handlers.
        if !self.is_separator(&event.model, &event.iter) {
            let signal = &self.0.row_activated;
            signal.emit_in(&event, &signal.phase_ids(false), |_, ()| false, || false);
            self.0.class.row_activated(self, &event);
            signal.emit_in(&event, &signal.phase_ids(true), |_, ()| false, || false);
        }
        Ok(())
    }

    pub fn get_cursor(&self) -> Result<(Option<TreePath>, Option<TreeViewColumn>), TreeViewError> {
        let state = self.0.state.borrow();
        let path = match (&state.model, state.cursor) {
            (Some(binding), Some(iter)) if binding.model.iter_is_valid(&iter) => {
                Some(binding.model.get_path(&iter).map_err(service)?)
            }
            _ => None,
        };
        Ok((path, state.focus_column.clone()))
    }

    pub fn set_cursor(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
        start_editing: bool,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let event = match self.row_event(path, column) {
            Ok(event) => event,
            Err(TreeViewError::NoModel) => return Ok(()),
            Err(TreeViewError::InvalidPath) => {
                self.stop_cell_editing(true);
                self.0.state.borrow_mut().cursor = None;
                self.emit_cursor_changed();
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        // gtk_tree_view_real_set_cursor: a separator, or a row under a collapsed ancestor, clears
        // the cursor (cursor-changed still runs); a visible focus column sticks.
        if !self.ancestors_expanded(path)? || self.is_separator(&event.model, &event.iter) {
            self.stop_cell_editing(true);
            {
                let mut state = self.0.state.borrow_mut();
                state.cursor = None;
                if let Some(column) = column.filter(|column| column.get_visible()) {
                    state.focus_column = Some(column.clone());
                }
            }
            self.emit_cursor_changed();
            return Ok(());
        }
        self.invalidate();
        {
            let mut state = self.0.state.borrow_mut();
            state.cursor = Some(event.iter);
            if let Some(column) = column.filter(|column| column.get_visible()) {
                state.focus_column = Some(column.clone());
            }
        }
        // CLEAR_AND_SELECT replaces the selection with one changed emission.
        self.get_selection()
            .select_cursor_node(self, &event.model, &event.iter, false, false)?;
        self.emit_cursor_changed();
        if start_editing && column.is_some_and(TreeViewColumn::get_visible) {
            self.request_cell_editing(path, column, None)?;
        }
        Ok(())
    }

    pub fn set_cursor_on_cell(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
        renderer: Option<&CellRenderer>,
        start_editing: bool,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        match (column, renderer) {
            (Some(column), Some(renderer)) => {
                if !self.owns_column(column) {
                    return Err(TreeViewError::ForeignColumn);
                }
                column.focus_cell(renderer).map_err(service)?;
            }
            (None, Some(_)) => return Err(TreeViewError::ForeignColumn),
            _ => {}
        }
        self.set_cursor(path, column, false)?;
        if start_editing && column.is_some_and(TreeViewColumn::get_visible) {
            self.request_cell_editing(path, column, renderer)?;
        }
        Ok(())
    }

    /// Queues editing of a cell; it starts at once when an allocation exists, else at the next one.
    pub fn request_cell_editing(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
        renderer: Option<&CellRenderer>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let (_, iter) = self.resolve(path)?;
        let column = column
            .cloned()
            .or_else(|| self.0.state.borrow().focus_column.clone())
            .or_else(|| {
                self.get_columns()
                    .into_iter()
                    .find(TreeViewColumn::get_visible)
            })
            .ok_or(TreeViewError::ForeignColumn)?;
        if !self.owns_column(&column) {
            return Err(TreeViewError::ForeignColumn);
        }
        if renderer.is_some_and(|renderer| {
            !column
                .layout()
                .get_cells()
                .iter()
                .any(|cell| cell.id() == renderer.id())
        }) {
            return Err(TreeViewError::InvalidValue);
        }
        self.stop_cell_editing(true);
        *self.0.pending_editor.borrow_mut() = Some((iter, column, renderer.cloned()));
        let frame = self.0.frame.borrow().clone();
        if let Some(frame) = frame {
            if self.allocation().is_err() {
                self.layout_frame(&frame)?;
            } else {
                self.start_pending_editor()?;
            }
        }
        Ok(())
    }

    pub fn get_edit_widget(&self) -> Option<CellEditable> {
        self.0
            .editor
            .borrow()
            .as_ref()
            .map(|editing| editing.editor.clone())
    }

    pub fn has_pending_cell_editing(&self) -> bool {
        self.0.pending_editor.borrow().is_some()
    }

    pub fn stop_cell_editing(&self, canceled: bool) {
        self.finish_cell_editing(canceled, !canceled);
    }

    // gtk_tree_view_remove_widget: an editor that held the focus hands it back to the view.
    fn finish_cell_editing(&self, canceled: bool, complete: bool) {
        self.0.pending_editor.take();
        let editing = self.0.editor.take();
        if let Some(mut editing) = editing {
            let focused = editing.editor.entry().widget().is_focus();
            editing.canceled = canceled;
            editing.editor.set_editing_canceled(canceled);
            if complete {
                editing.editor.editing_done();
            }
            drop(editing);
            if focused && !self.widget().is_destroyed() {
                let _ = self.widget().grab_focus();
            }
        }
    }

    fn start_pending_editor(&self) -> Result<(), TreeViewError> {
        let Some((iter, column, requested)) = self.0.pending_editor.take() else {
            return Ok(());
        };
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        if !model.iter_is_valid(&iter) {
            return Ok(());
        }
        let path = model.get_path(&iter).map_err(service)?;
        let allocation = self.allocation()?;
        let Some(cell) = allocation
            .cells
            .iter()
            .find(|cell| cell.iter == iter && Self::same_column(&cell.column, &column))
        else {
            return Ok(());
        };
        let frame = self
            .0
            .frame
            .borrow()
            .clone()
            .ok_or(TreeViewError::MissingAllocation)?;
        let expanded = self.0.state.borrow().expanded.contains(&iter);
        let has_child = model.iter_has_child(&iter).map_err(service)?;
        column
            .cell_set_cell_data(&model, &iter, has_child, expanded)
            .map_err(service)?;
        let editable =
            |renderer: &CellRenderer| renderer.snapshot().mode == CellRendererMode::Editable;
        let renderer = requested.or_else(|| {
            column.layout().get_cells().into_iter().find(|renderer| {
                renderer.get_visible() && renderer.get_sensitive() && editable(renderer)
            })
        });
        let Some(renderer) = renderer.filter(|renderer| editable(renderer)) else {
            return Ok(());
        };
        let _ = cell;
        let pixel = |area: GdkRectangle| {
            PixelRect::new(
                area.x.into(),
                area.y.into(),
                area.width.max(0).unsigned_abs(),
                area.height.max(0).unsigned_abs(),
            )
            .map_err(service)
        };
        let activation = CellActivation {
            event: None,
            path: path.to_path_string().unwrap_or_default(),
            background_area: pixel(self.get_background_area(Some(&path), Some(&column))?)?,
            cell_area: pixel(self.get_cell_area(Some(&path), Some(&column))?)?,
            flags: CellRendererFlags::FOCUSED,
        };
        let Some(editor) = renderer
            .start_editing(&frame.context, &activation)
            .map_err(service)?
        else {
            return Ok(());
        };
        // gtk_tree_view_put: the editor joins the view on its bin window.
        let widget = editor.widget();
        if let Ok(windows) = self.native_window_set() {
            widget
                .set_parent_window(Some(windows[TREE_NATIVE_BIN].clone()))
                .map_err(service)?;
        }
        widget.set_visible(true).map_err(service)?;
        widget.set_parent(&self.widget()).map_err(service)?;
        let weak = self.downgrade();
        let done = editor.connect_editing_done(move |editor| {
            if let Some(view) = weak.upgrade() {
                view.finish_cell_editing(editor.editing_canceled(), false);
            }
        });
        let weak = self.downgrade();
        let removed = editor.connect_remove_widget(move |_| {
            if let Some(view) = weak.upgrade() {
                view.finish_cell_editing(true, false);
            }
        });
        let retired = self.0.editor.replace(Some(TreeViewEditor {
            iter,
            column,
            renderer,
            editor: editor.clone(),
            done,
            removed,
            canceled: true,
        }));
        drop(retired);
        self.allocate_editor()?;
        editor.start_editing().map_err(service)?;
        editor.entry().widget().grab_focus().map_err(service)?;
        self.0.state.borrow_mut().draw_keyfocus = true;
        self.widget().queue_draw().map_err(service)?;
        Ok(())
    }

    pub fn click_row(
        &self,
        path: &TreePath,
        column: Option<&TreeViewColumn>,
        click_count: u32,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.widget().ensure_interactive().map_err(service)?;
        self.set_cursor(path, column, false)?;
        self.0.state.borrow_mut().draw_keyfocus = false;
        self.widget().queue_draw().map_err(service)?;
        if self.get_activate_on_single_click() || click_count >= 2 {
            self.row_activated(path, column)?;
        }
        Ok(())
    }

    /// gtk_tree_view_button_press at widget (x, y): plain presses activate/edit the cell, Control
    /// toggles, Shift extends, else select; a quick second press activates the row (no refocus).
    fn press_row(&self, press: TreeRowPress) -> Result<bool, TreeViewError> {
        let TreeRowPress {
            x,
            y,
            state,
            time,
            double,
        } = press;
        use crate::accelerator::{ACCEL_CONTROL as CONTROL, ACCEL_SHIFT as SHIFT};
        let Some(model) = self.get_model() else {
            return Ok(false);
        };
        self.ensure_layout()?;
        if self.allocation().is_err() {
            return Ok(false);
        }
        let (bin_x, bin_y) = self.convert_widget_to_bin_window_coords(x, y)?;
        if bin_y < 0 {
            return Ok(false);
        }
        let hit = self.get_path_at_pos(bin_x, bin_y)?;
        let Some((path, column, _, _)) = hit.filter(|(path, _, _, _)| {
            self.resolve(path)
                .is_ok_and(|(_, iter)| !self.is_separator(&model, &iter))
        }) else {
            self.widget().grab_focus().map_err(service)?;
            return Ok(true);
        };
        let (_, iter) = self.resolve(&path)?;
        self.0.state.borrow_mut().focus_column = Some(column.clone());
        if double {
            return Ok(true);
        }
        if model.iter_has_child(&iter).map_err(service)?
            && self.expander_hit(&path, &column, bin_x)?
        {
            self.end_rubber_band();
            self.0.last_press.set(None);
            if self.row_expanded(&path)? {
                self.collapse_row(&path)?;
            } else {
                self.expand_row(&path, false)?;
            }
            return Ok(true);
        }
        let modifiers = state & TREE_BINDING_MODIFIERS;
        let renderer = self.cell_at_position(&path, &column, bin_x)?;
        if let Some(renderer) = &renderer {
            column.focus_cell(renderer).map_err(service)?;
        }
        if modifiers == 0 && self.press_cell(&path, &column, renderer.as_ref())? {
            return Ok(true);
        }
        self.stop_cell_editing(false);
        self.0.state.borrow_mut().cursor = Some(iter);
        let selection = self.get_selection();
        if modifiers & CONTROL != 0 {
            self.emit_cursor_changed();
            selection.select_cursor_node(self, &model, &iter, false, true)?;
        } else if modifiers & SHIFT != 0 {
            self.emit_cursor_changed();
            selection.select_cursor_node(self, &model, &iter, true, false)?;
        } else {
            selection.select_cursor_node(self, &model, &iter, false, false)?;
            self.emit_cursor_changed();
        }
        self.0.state.borrow_mut().draw_keyfocus = false;
        self.widget().queue_draw().map_err(service)?;
        if self.second_press(time, bin_x, bin_y) {
            if !self.get_activate_on_single_click() {
                self.row_activated(&path, Some(&column))?;
            }
            return Ok(true);
        }
        self.widget().grab_focus().map_err(service)?;
        Ok(true)
    }

    // GTK's own double-click test on the first-press events: same conditions as GDK's double
    // press generation (time and distance settings); a match forgets the earlier press.
    fn second_press(&self, time: u32, x: i64, y: i64) -> bool {
        let setting = |name, default: u32| {
            let value = self.widget().setting_integer(name, i64::from(default));
            u32::try_from(value).unwrap_or(default)
        };
        let limit = setting(
            "gtk-double-click-time",
            crate::settings::DEFAULT_DOUBLE_CLICK_MILLISECONDS,
        );
        let distance = i64::from(setting(
            "gtk-double-click-distance",
            crate::settings::DEFAULT_DOUBLE_CLICK_DISTANCE,
        ));
        let matched = self
            .0
            .last_press
            .get()
            .is_some_and(|(last, last_x, last_y)| {
                time.wrapping_sub(last) < limit
                    && (x - last_x).abs() <= distance
                    && (y - last_y).abs() <= distance
            });
        self.0
            .last_press
            .set(if matched { None } else { Some((time, x, y)) });
        matched
    }

    // gtk_tree_view_column_get_cell_at_pos: the visible cell whose packed span holds bin_x.
    fn cell_at_position(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
        bin_x: i64,
    ) -> Result<Option<CellRenderer>, TreeViewError> {
        let Some(frame) = self.0.frame.borrow().clone() else {
            return Ok(None);
        };
        let (model, iter) = self.resolve(path)?;
        self.set_column_cell_data(column, &model, &iter)?;
        let area = self.get_cell_area(Some(path), Some(column))?;
        let bounds = PixelRect::new(
            i64::from(area.x),
            i64::from(area.y),
            area.width.max(0) as u32,
            area.height.max(0) as u32,
        )
        .map_err(service)?;
        column.allocate(&frame.context, bounds).map_err(service)?;
        for renderer in column.layout().get_cells() {
            if !renderer.get_visible() {
                continue;
            }
            if let Some((offset, width)) = column.cell_get_position(&renderer).map_err(service)? {
                let start = i64::from(area.x) + i64::from(offset);
                if (start..start + i64::from(width)).contains(&bin_x) {
                    return Ok(Some(renderer));
                }
            }
        }
        Ok(None)
    }

    // The cell event of a plain press: an activatable cell is activated, an editable one starts
    // editing when its row is the anchor (a second click). True when editing started.
    fn press_cell(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
        renderer: Option<&CellRenderer>,
    ) -> Result<bool, TreeViewError> {
        let Some(renderer) = renderer.filter(|renderer| renderer.get_sensitive()) else {
            return Ok(false);
        };
        let (_, iter) = self.resolve(path)?;
        let anchor = self.get_selection().0.state.borrow().anchor == Some(iter);
        let editable_column = column
            .layout()
            .get_cells()
            .iter()
            .any(|cell| cell.snapshot().mode == CellRendererMode::Editable);
        if !anchor && editable_column {
            return Ok(false);
        }
        match renderer.snapshot().mode {
            CellRendererMode::Activatable => {
                self.activate_cell(path, column, renderer)?;
                Ok(false)
            }
            CellRendererMode::Editable => {
                self.request_cell_editing(path, Some(column), Some(renderer))?;
                Ok(self.get_edit_widget().is_some())
            }
            CellRendererMode::Inert => Ok(false),
        }
    }

    /// Action signals have no accumulator: every handler runs, then the class handler, whose
    /// result is the emission result.
    pub fn dispatch_action(
        &self,
        action: TreeViewAction,
        arguments: TreeViewActionArguments,
    ) -> Result<bool, TreeViewError> {
        self.ensure_writable()?;
        let request = TreeViewActionRequest {
            view: self.clone(),
            action,
            arguments,
        };
        self.0.actions.emit_all(&request);
        self.0.class.action(&request)
    }

    /// GTK class handlers of the keybinding action signals; all require keyboard focus.
    pub fn default_action(&self, request: &TreeViewActionRequest) -> Result<bool, TreeViewError> {
        let arguments = &request.arguments;
        let selection = self.get_selection();
        let multiple = selection.get_mode() == ListSelectionMode::Multiple;
        match request.action {
            TreeViewAction::SelectAll | TreeViewAction::UnselectAll => {
                if !self.has_focus()? || !multiple {
                    return Ok(false);
                }
                if request.action == TreeViewAction::SelectAll {
                    selection.select_all()?;
                } else {
                    selection.unselect_all()?;
                }
                Ok(true)
            }
            TreeViewAction::SelectCursorRow => self.real_select_cursor_row(arguments),
            TreeViewAction::ToggleCursorRow => self.real_toggle_cursor_row(),
            TreeViewAction::SelectCursorParent => self.real_select_cursor_parent(arguments),
            TreeViewAction::ExpandCollapseCursorRow => {
                self.real_expand_collapse_cursor_row(arguments)
            }
            TreeViewAction::MoveCursor => self.real_move_cursor(arguments),
            TreeViewAction::StartInteractiveSearch => self.show_search_popup(),
        }
    }

    // The visible cursor row as (index, iter, path) in display order.
    fn cursor_row(&self, rows: &[(ColumnIter, TreePath)]) -> Option<(usize, ColumnIter, TreePath)> {
        let cursor = self.0.state.borrow().cursor?;
        rows.iter()
            .position(|(iter, _)| *iter == cursor)
            .map(|index| (index, rows[index].0, rows[index].1.clone()))
    }

    // From start, the first row in the search direction that is not a separator.
    fn first_focusable(
        &self,
        model: &ColumnModel,
        rows: &[(ColumnIter, TreePath)],
        start: usize,
        forward: bool,
    ) -> Option<usize> {
        let mut index = start;
        loop {
            let (iter, _) = rows.get(index)?;
            if !self.is_separator(model, iter) {
                return Some(index);
            }
            index = if forward {
                index + 1
            } else {
                index.checked_sub(1)?
            };
        }
    }

    // Keyboard cursor setter: separators clear the cursor and selecting moves honour the intents;
    // a selection callback that moved the cursor suppresses cursor-changed.
    fn move_cursor_to(
        &self,
        row: Option<&(ColumnIter, TreePath)>,
        select: bool,
        clamp: bool,
        arguments: &TreeViewActionArguments,
    ) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let row = row.filter(|(iter, _)| !self.is_separator(&model, iter));
        self.0.state.borrow_mut().cursor = row.map(|(iter, _)| *iter);
        if let Some((iter, path)) = row {
            if select && !arguments.modify_selection {
                self.get_selection().select_cursor_node(
                    self,
                    &model,
                    iter,
                    arguments.extend_selection,
                    false,
                )?;
            }
            if self.0.state.borrow().cursor != Some(*iter) || !model.iter_is_valid(iter) {
                return Ok(());
            }
            if clamp {
                self.clamp_row_visible(path)?;
            }
        }
        self.widget().queue_draw().map_err(service)?;
        self.emit_cursor_changed();
        Ok(())
    }

    fn clamp_row_visible(&self, path: &TreePath) -> Result<(), TreeViewError> {
        if self.widget().get_realized() {
            self.scroll_to_cell(Some(path), None, None)?;
        }
        Ok(())
    }

    /// gtk_tree_view_focus: from a header, Left/Right move along headers, Tab/Down enter the rows
    /// and Up/Shift-Tab leave; else the view takes the focus, then Shift-Tab goes to the headers.
    fn focus_class(&self, direction: WidgetFocusDirection) -> Result<bool, TreeViewError> {
        use WidgetFocusDirection as D;
        let widget = self.widget();
        if !widget.is_effectively_sensitive() || !widget.can_focus() {
            return Ok(false);
        }
        let header_focused = widget.get_focus_child().is_some();
        self.stop_cell_editing(false);
        if header_focused {
            return match direction {
                D::Left | D::Right => {
                    self.header_focus(direction, true)?;
                    Ok(true)
                }
                D::TabBackward | D::Up => Ok(false),
                D::TabForward | D::Down => {
                    widget.grab_focus().map_err(service)?;
                    Ok(true)
                }
            };
        }
        if !widget.has_focus() {
            widget.grab_focus().map_err(service)?;
            return Ok(true);
        }
        match direction {
            D::TabBackward => self.header_focus(direction, false),
            D::TabForward => Ok(false),
            _ => {
                widget.grab_focus().map_err(service)?;
                Ok(true)
            }
        }
    }

    /// gtk_tree_view_header_focus: Tab and vertical moves enter at the focus column (else the
    /// first header); Left/Right step along (RTL mirrored, bell at ends); it sets the focus column.
    fn header_focus(
        &self,
        direction: WidgetFocusDirection,
        clamp_column_visible: bool,
    ) -> Result<bool, TreeViewError> {
        use WidgetFocusDirection as D;
        if !self.get_headers_visible() {
            return Ok(false);
        }
        let widget = self.widget();
        let columns = self.get_columns();
        let button = |column: &TreeViewColumn| column.get_button().widget().clone();
        // The header buttons sit in an internal header box, so the focused header is the
        // button that holds or contains the window focus rather than the view's focus child.
        let focus = widget
            .containing_window()
            .map_err(service)?
            .and_then(|window| window.get_focus())
            .map(|focus| focus.widget_state());
        let mut focus_child = focus.and_then(|focus| {
            columns.iter().map(button).find(|header| {
                header.shares_state_with(&focus) || focus.is_ancestor(header).unwrap_or(false)
            })
        });
        let focusable = |column: &TreeViewColumn| {
            button(column).can_focus()
                && column.get_visible()
                && (column.get_clickable() || column.get_reorderable())
        };
        let Some(first) = columns.iter().position(focusable) else {
            return Ok(false);
        };
        let last = columns.iter().rposition(focusable).unwrap_or(first);
        let focus_column = self.0.state.borrow().focus_column.clone();
        let rtl = widget.direction() == WidgetLayoutDirection::RightToLeft;
        let grab = |target: &WidgetState| target.grab_focus().map_err(service);
        match (direction, &focus_child) {
            (D::TabBackward | D::TabForward | D::Up | D::Down, Some(_)) => return Ok(false),
            (D::TabBackward | D::TabForward | D::Up | D::Down, None) => {
                let target = focus_column
                    .as_ref()
                    .map(button)
                    .filter(WidgetState::can_focus)
                    .unwrap_or_else(|| button(&columns[first]));
                grab(&target)?;
                focus_child = Some(target);
            }
            (_, None) => {
                let target = match (&focus_column, direction) {
                    (Some(column), _) => button(column),
                    (None, D::Left) => button(&columns[last]),
                    (None, _) => button(&columns[first]),
                };
                grab(&target)?;
                focus_child = Some(target);
            }
            (_, Some(current)) => {
                let current = current.clone();
                if !current.child_focus(direction).map_err(service)? {
                    let index = columns
                        .iter()
                        .position(|column| button(column).shares_state_with(&current));
                    let forward = direction == if rtl { D::Left } else { D::Right };
                    match index {
                        Some(index)
                            if (index == first && !forward) || (index == last && forward) =>
                        {
                            self.error_bell();
                        }
                        Some(index) => {
                            let next = if forward {
                                columns[index + 1..].iter().find(|column| {
                                    column.get_visible() && button(column).can_focus()
                                })
                            } else {
                                columns[..index].iter().rev().find(|column| {
                                    column.get_visible() && button(column).can_focus()
                                })
                            };
                            if let Some(column) = next {
                                let target = button(column);
                                grab(&target)?;
                                focus_child = Some(target);
                            }
                        }
                        None => {}
                    }
                }
            }
        }
        let Some(focus_child) = focus_child else {
            return Ok(false);
        };
        if let Some(column) = columns
            .iter()
            .find(|column| button(column).shares_state_with(&focus_child))
        {
            self.0.state.borrow_mut().focus_column = Some(column.clone());
        }
        if clamp_column_visible {
            let focus_column = self.0.state.borrow().focus_column.clone();
            self.clamp_column_visible(focus_column.as_ref())?;
        }
        Ok(true)
    }

    // Scrolls horizontally just enough to show the column, or its start when it is wider than
    // the page.
    fn clamp_column_visible(&self, column: Option<&TreeViewColumn>) -> Result<(), TreeViewError> {
        let Some(column) = column else {
            return Ok(());
        };
        let adjustment = self.get_hadjustment();
        let (x, width) = (
            f64::from(column.get_x_offset()),
            f64::from(column.get_width()),
        );
        let (value, page) = (adjustment.get_value(), adjustment.get_page_size());
        let target = if width > page || value > x {
            x
        } else if value + page < x + width {
            x + width - page
        } else {
            return Ok(());
        };
        adjustment.set_value(target).map_err(service)
    }

    fn error_bell(&self) {
        let _ = self.widget().request_error_bell();
    }

    fn set_column_cell_data(
        &self,
        column: &TreeViewColumn,
        model: &ColumnModel,
        iter: &ColumnIter,
    ) -> Result<(), TreeViewError> {
        let expanded = self.0.state.borrow().expanded.contains(iter);
        let has_child = model.iter_has_child(iter).map_err(service)?;
        column
            .cell_set_cell_data(model, iter, has_child, expanded)
            .map_err(service)
    }

    fn real_move_cursor(&self, arguments: &TreeViewActionArguments) -> Result<bool, TreeViewError> {
        if self.get_model().is_none() || self.visible_rows()?.is_empty() || !self.has_focus()? {
            return Ok(false);
        }
        self.stop_cell_editing(false);
        self.0.state.borrow_mut().draw_keyfocus = true;
        self.widget().grab_focus().map_err(service)?;
        match arguments.step {
            TreeMovementStep::LogicalPositions | TreeMovementStep::VisualPositions => {
                self.move_cursor_left_right(arguments)?;
            }
            TreeMovementStep::DisplayLines => self.move_cursor_up_down(arguments)?,
            TreeMovementStep::Pages => self.move_cursor_page_up_down(arguments)?,
            TreeMovementStep::BufferEnds => self.move_cursor_start_end(arguments)?,
        }
        Ok(true)
    }

    // Cell focus may move inside the focus column first; at an edge keynav fails over to the
    // toplevel, or the bell rings while extending.
    fn move_cursor_up_down(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<(), TreeViewError> {
        let count = arguments.count;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        if !self.has_focus()? {
            return Ok(());
        }
        let Some((index, iter, path)) = self.cursor_row(&rows) else {
            return Ok(());
        };
        let up = count < 0;
        let direction = if up {
            crate::cell_area::CellFocusDirection::Up
        } else {
            crate::cell_area::CellFocusDirection::Down
        };
        let focus_column = self.0.state.borrow().focus_column.clone();
        let area = focus_column.as_ref().map(TreeViewColumn::get_cell_area);
        let mut last_focus = None;
        if let (Some(column), Some(area)) = (&focus_column, &area) {
            if count == -1 || count == 1 {
                self.set_column_cell_data(column, &model, &iter)?;
                last_focus = area.get_focus_cell();
                if area.focus(direction).map_err(service)? {
                    return Ok(());
                }
            }
        }
        let selection = self.get_selection();
        let mode = selection.get_mode();
        let selectable = selection.accepted(self, &model, &iter)?;
        let mut target = if selection.count_selected_rows() == 0
            && mode != ListSelectionMode::None
            && !arguments.modify_selection
            && selectable
        {
            Some(index)
        } else if count == -1 {
            index.checked_sub(1)
        } else {
            Some(index + 1).filter(|next| *next < rows.len())
        };
        target = target.and_then(|start| self.first_focusable(&model, &rows, start, count != -1));
        if mode == ListSelectionMode::Multiple && target.is_none() {
            let opposite = if count == -1 {
                index + 1 < rows.len()
            } else {
                index > 0
            };
            target = (!opposite && !selection.iter_is_selected(&iter)).then_some(index);
        }
        let mut grab_focus = true;
        match target {
            Some(target) => {
                self.move_cursor_to(Some(&rows[target]), true, true, arguments)?;
                if let Some(area) = &area {
                    area.focus(direction).map_err(service)?;
                }
            }
            None => {
                self.clamp_row_visible(&path)?;
                if arguments.extend_selection {
                    self.error_bell();
                } else {
                    let (keynav, tab) = if up {
                        (WidgetFocusDirection::Up, WidgetFocusDirection::TabBackward)
                    } else {
                        (WidgetFocusDirection::Down, WidgetFocusDirection::TabForward)
                    };
                    if !self.widget().keynav_failed(keynav).map_err(service)? {
                        let toplevel = self.widget().get_toplevel().map_err(service)?;
                        toplevel.child_focus(tab).map_err(service)?;
                        grab_focus = false;
                    }
                }
                if let Some(area) = &area {
                    area.set_focus_cell(last_focus.as_ref());
                }
            }
        }
        if grab_focus {
            self.widget().grab_focus().map_err(service)?;
        }
        Ok(())
    }

    // Moves by the vertical page increment from the remembered offset within the cursor row,
    // then scrolls so the new row keeps the old row's window position.
    fn move_cursor_page_up_down(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        if !self.has_focus()? {
            return Ok(());
        }
        let Some((_, _, old_path)) = self.cursor_row(&rows) else {
            return Ok(());
        };
        let Ok(allocation) = self.allocation() else {
            return Ok(());
        };
        let Some((_, row_y, _)) = self.row_extent(&allocation, &model, &old_path)? else {
            return Ok(());
        };
        let window_y = self.convert_tree_to_bin_window_coords(0, row_y)?.1;
        let vadjustment = self.get_vadjustment();
        let separator = i64::from(self.tree_style_integer(TREE_VERTICAL_SEPARATOR_PROPERTY)?);
        let increment = vadjustment.get_page_increment().trunc() as i64;
        let mut y = row_y + self.0.cursor_offset.get() + i64::from(arguments.count) * increment;
        let lower = vadjustment.get_lower().trunc() as i64;
        let upper = vadjustment.get_upper().trunc() as i64 - separator;
        y = if y > upper {
            upper
        } else if y < lower {
            lower
        } else {
            y
        };
        let height = i64::from(allocation.content_height);
        if y >= height {
            y = height - 1;
        }
        let Some((found, offset)) = self.row_at_tree_y(&allocation, y)? else {
            return Ok(());
        };
        self.0.cursor_offset.set(offset);
        let Some(start) = rows.iter().position(|(iter, _)| *iter == found) else {
            return Ok(());
        };
        let forward = arguments.count != -1;
        let Some(target) = self
            .first_focusable(&model, &rows, start, forward)
            .or_else(|| self.first_focusable(&model, &rows, start, !forward))
        else {
            return Ok(());
        };
        self.move_cursor_to(Some(&rows[target]), true, false, arguments)?;
        if let Some((_, new_y, _)) = self.row_extent(&allocation, &model, &rows[target].1)? {
            if self.widget().get_realized() {
                self.scroll_to_point(-1, narrow(new_y - window_y)?)?;
            }
        }
        self.clamp_row_visible(&rows[target].1)?;
        self.widget().queue_draw().map_err(service)?;
        if rows[target].1 == old_path {
            self.error_bell();
        }
        self.widget().grab_focus().map_err(service)?;
        Ok(())
    }

    fn move_cursor_start_end(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        if !self.has_focus()? || rows.is_empty() {
            return Ok(());
        }
        let Some((_, _, old_path)) = self.cursor_row(&rows) else {
            return Ok(());
        };
        let target = if arguments.count == -1 {
            self.first_focusable(&model, &rows, 0, true)
        } else {
            self.first_focusable(&model, &rows, rows.len() - 1, false)
        };
        let Some(target) = target else {
            return Ok(());
        };
        if rows[target].1 != old_path {
            self.move_cursor_to(Some(&rows[target]), true, true, arguments)?;
            self.widget().grab_focus().map_err(service)?;
        } else {
            self.error_bell();
        }
        Ok(())
    }

    // Moves cell focus across visible columns, starting in the focus column; the first column
    // whose area accepts focus becomes the focus column.
    fn move_cursor_left_right(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        if !self.has_focus()? {
            return Ok(());
        }
        let Some((_, iter, _)) = self.cursor_row(&rows) else {
            return Ok(());
        };
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let mut columns = self.get_columns();
        if rtl {
            columns.reverse();
        }
        let focus_column = self.0.state.borrow().focus_column.clone();
        let mut last_focus = None;
        let mut position = 0;
        if let Some(focus) = &focus_column {
            let area = focus.get_cell_area();
            last_focus = Some((area.clone(), area.get_focus_cell()));
            position = columns
                .iter()
                .position(|column| Self::same_column(column, focus))
                .unwrap_or(columns.len());
        }
        let direction = if arguments.count > 0 {
            crate::cell_area::CellFocusDirection::Right
        } else {
            crate::cell_area::CellFocusDirection::Left
        };
        let mut found = None;
        let mut index = Some(position);
        while let Some(current) = index.filter(|current| *current < columns.len()) {
            let column = &columns[current];
            if column.get_visible() {
                self.set_column_cell_data(column, &model, &iter)?;
                if column.get_cell_area().focus(direction).map_err(service)? {
                    found = Some(column.clone());
                    break;
                }
            }
            index = if arguments.count == 1 {
                Some(current + 1)
            } else {
                current.checked_sub(1)
            };
        }
        match found {
            Some(column) => {
                self.0.state.borrow_mut().focus_column = Some(column);
                self.widget().queue_draw().map_err(service)?;
                self.emit_cursor_changed();
                self.widget().grab_focus().map_err(service)?;
            }
            None => {
                self.error_bell();
                if let Some((area, cell)) = last_focus {
                    area.set_focus_cell(cell.as_ref());
                }
            }
        }
        let focus_column = self.0.state.borrow().focus_column.clone();
        self.clamp_column_visible(focus_column.as_ref())
    }

    // Editing starts on an editable focus cell, or an activatable one is activated.
    fn start_cursor_editing(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
    ) -> Result<bool, TreeViewError> {
        if !self.widget().get_realized() {
            return Ok(false);
        }
        let (model, iter) = self.resolve(path)?;
        self.set_column_cell_data(column, &model, &iter)?;
        let eligible = |renderer: &CellRenderer| {
            renderer.get_visible() && renderer.snapshot().mode != CellRendererMode::Inert
        };
        let renderer = match column.get_cell_area().get_focus_cell() {
            Some(focus) => eligible(&focus).then_some(focus),
            None => column.layout().get_cells().into_iter().find(eligible),
        };
        let Some(renderer) = renderer.filter(CellRenderer::get_sensitive) else {
            return Ok(false);
        };
        if renderer.snapshot().mode == CellRendererMode::Editable {
            self.request_cell_editing(path, Some(column), Some(&renderer))?;
            return Ok(self.get_edit_widget().is_some() || self.has_pending_cell_editing());
        }
        self.activate_cell(path, column, &renderer)
    }

    // A cursor or selection change drops the cached layout until the next size-allocate;
    // pointer and key handlers lay the rows out again in the last frame (GTK validates rows).
    fn ensure_layout(&self) -> Result<(), TreeViewError> {
        let frame = self.0.frame.borrow().clone();
        match frame {
            Some(frame) if self.allocation().is_err() => self.layout_frame(&frame).map(drop),
            _ => Ok(()),
        }
    }

    // Activates one cell of a laid-out row with the cell area as its activation area.
    fn activate_cell(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
        renderer: &CellRenderer,
    ) -> Result<bool, TreeViewError> {
        self.ensure_layout()?;
        let Some(frame) = self.0.frame.borrow().clone() else {
            return Ok(false);
        };
        let area = self.get_cell_area(Some(path), Some(column))?;
        let (x, y) =
            self.convert_bin_window_to_widget_coords(i64::from(area.x), i64::from(area.y))?;
        let rectangle = PixelRect::new(
            x + frame.bounds.x(),
            y + frame.bounds.y(),
            area.width.max(0) as u32,
            area.height.max(0) as u32,
        )
        .map_err(service)?;
        let activation = CellActivation {
            event: None,
            path: path.to_path_string().unwrap_or_default(),
            background_area: rectangle,
            cell_area: rectangle,
            flags: CellRendererFlags::FOCUSED,
        };
        renderer
            .activate(&frame.context, &activation)
            .map_err(service)
    }

    fn real_select_cursor_row(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<bool, TreeViewError> {
        if !self.has_focus()? {
            return Ok(false);
        }
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        let Some((_, iter, path)) = self.cursor_row(&rows) else {
            return Ok(false);
        };
        let focus_column = self.0.state.borrow().focus_column.clone();
        if !arguments.extend_selection && arguments.start_editing {
            if let Some(column) = &focus_column {
                if self.start_cursor_editing(&path, column)? {
                    return Ok(true);
                }
            }
        }
        self.get_selection().select_cursor_node(
            self,
            &model,
            &iter,
            arguments.extend_selection,
            arguments.modify_selection,
        )?;
        if !model.iter_is_valid(&iter) || model.get_path(&iter).map_err(service)? != path {
            return Ok(false);
        }
        self.clamp_row_visible(&path)?;
        self.widget().grab_focus().map_err(service)?;
        self.widget().queue_draw().map_err(service)?;
        if !arguments.extend_selection {
            self.row_activated(&path, focus_column.as_ref())?;
        }
        Ok(true)
    }

    fn real_toggle_cursor_row(&self) -> Result<bool, TreeViewError> {
        if !self.has_focus()? {
            return Ok(false);
        }
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        let Some((_, iter, path)) = self.cursor_row(&rows) else {
            return Ok(false);
        };
        self.get_selection()
            .select_cursor_node(self, &model, &iter, false, true)?;
        if self.0.state.borrow().cursor != Some(iter) || !model.iter_is_valid(&iter) {
            return Ok(false);
        }
        self.clamp_row_visible(&path)?;
        self.widget().grab_focus().map_err(service)?;
        self.widget().queue_draw().map_err(service)?;
        Ok(true)
    }

    fn real_select_cursor_parent(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<bool, TreeViewError> {
        if !self.has_focus()? {
            return Ok(false);
        }
        let rows = self.visible_rows()?;
        let Some((_, _, mut path)) = self.cursor_row(&rows) else {
            return Ok(false);
        };
        if path.depth() <= 1 || !path.up() {
            return Ok(false);
        }
        let parent = rows.iter().find(|(_, row)| *row == path).cloned();
        let selecting = TreeViewActionArguments {
            modify_selection: arguments.modify_selection,
            ..TreeViewActionArguments::default()
        };
        self.move_cursor_to(parent.as_ref(), true, true, &selecting)?;
        self.widget().grab_focus().map_err(service)?;
        Ok(true)
    }

    fn real_expand_collapse_cursor_row(
        &self,
        arguments: &TreeViewActionArguments,
    ) -> Result<bool, TreeViewError> {
        if !self.has_focus()? {
            return Ok(false);
        }
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.visible_rows()?;
        let Some((_, iter, path)) = self.cursor_row(&rows) else {
            return Ok(false);
        };
        if !model.iter_has_child(&iter).map_err(service)? {
            return Ok(false);
        }
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let expand = arguments.expand != (!arguments.logical && rtl);
        if expand {
            self.expand_row(&path, arguments.open_all)?;
        } else {
            self.collapse_row(&path)?;
        }
        Ok(true)
    }

    fn with_search_device<T>(
        &self,
        device: Option<&crate::gdk_device::GdkDevice>,
        callback: impl FnOnce() -> T,
    ) -> T {
        let previous = self
            .0
            .search_device
            .replace(device.map(crate::gdk_device::GdkDevice::downgrade));
        let result = callback();
        *self.0.search_device.borrow_mut() = previous;
        result
    }

    fn show_search_popup(&self) -> Result<bool, TreeViewError> {
        let device = self
            .0
            .search_device
            .borrow()
            .as_ref()
            .and_then(crate::gdk_device::WeakGdkDevice::upgrade);
        self.show_search_popup_with_device(true, device.as_ref())
    }

    pub fn get_search_entry(&self) -> Option<Entry> {
        self.0
            .search_entry
            .borrow()
            .as_ref()
            .map(|binding| binding.entry.clone())
    }

    /// A custom entry replaces the built-in popup; its text changes run the search directly.
    pub fn set_search_entry(&self, entry: Option<&Entry>) {
        if self.write_refused() {
            return;
        }
        self.0.search_popup.take();
        let binding = entry.map(|entry| {
            let editable = entry.editable();
            let weak = self.downgrade();
            let source = entry.clone();
            let handler = editable.connect_text_changed(move |_| {
                let Some(view) = weak.upgrade() else {
                    return;
                };
                let result = source.get_text().map_err(service).and_then(|text| {
                    if !text.is_empty() {
                        view.search(&text)?;
                    }
                    Ok(())
                });
                view.forward(result);
            });
            SearchEntryBinding {
                entry: entry.clone(),
                editable,
                handler,
            }
        });
        let retired = self.0.search_entry.replace(binding);
        drop(retired);
    }

    pub fn get_grid_lines(&self) -> TreeViewGridLines {
        self.0.state.borrow().grid_lines
    }

    pub fn set_grid_lines(&self, value: TreeViewGridLines) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.get_grid_lines() != value {
            self.invalidate();
            self.0.state.borrow_mut().grid_lines = value;
            self.widget().queue_draw().map_err(service)?;
            self.notify_property(TreeViewProperty::GridLines);
        }
        Ok(())
    }

    pub fn get_enable_tree_lines(&self) -> bool {
        self.0.state.borrow().tree_lines
    }

    pub fn set_enable_tree_lines(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.get_enable_tree_lines() != value {
            self.invalidate();
            self.0.state.borrow_mut().tree_lines = value;
            self.widget().queue_draw().map_err(service)?;
            self.notify_property(TreeViewProperty::EnableTreeLines);
        }
        Ok(())
    }

    pub fn get_fixed_height_mode(&self) -> bool {
        self.0.state.borrow().fixed_height
    }

    /// Fixed-height mode requires every column to use fixed sizing.
    pub fn set_fixed_height_mode(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if value
            && self
                .get_columns()
                .iter()
                .any(|column| column.get_sizing() != TreeColumnSizing::Fixed)
        {
            return Err(TreeViewError::InvalidValue);
        }
        if self.get_fixed_height_mode() != value {
            self.invalidate();
            self.0.state.borrow_mut().fixed_height = value;
            self.widget().queue_resize().map_err(service)?;
            self.notify_property(TreeViewProperty::FixedHeightMode);
        }
        Ok(())
    }

    pub fn get_ubuntu_almost_fixed_height_mode(&self) -> bool {
        self.0.state.borrow().almost_fixed_height
    }

    /// Ubuntu's private mode (rows share the first row's height; rows here already share one
    /// height). Its write-only property setter never notifies.
    pub fn set_ubuntu_almost_fixed_height_mode(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let changed =
            std::mem::replace(&mut self.0.state.borrow_mut().almost_fixed_height, value) != value;
        if changed {
            self.widget().queue_resize().map_err(service)?;
        }
        Ok(())
    }

    pub fn get_hover_selection(&self) -> bool {
        self.0.state.borrow().hover_selection
    }

    pub fn set_hover_selection(&self, value: bool) {
        if self.write_refused() {
            return;
        }
        self.set_flag(TreeViewProperty::HoverSelection, value, |state| {
            &mut state.hover_selection
        });
    }

    pub fn get_hover_expand(&self) -> bool {
        self.0.state.borrow().hover_expand
    }

    pub fn set_hover_expand(&self, value: bool) {
        if self.write_refused() {
            return;
        }
        self.set_flag(TreeViewProperty::HoverExpand, value, |state| {
            &mut state.hover_expand
        });
    }

    pub fn get_rules_hint(&self) -> bool {
        self.0.state.borrow().rules_hint
    }

    pub fn set_rules_hint(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.set_flag(TreeViewProperty::RulesHint, value, |state| {
            &mut state.rules_hint
        }) {
            self.widget().queue_draw().map_err(service)?;
        }
        Ok(())
    }

    pub fn get_rubber_banding(&self) -> bool {
        self.0.state.borrow().rubber_banding
    }

    pub fn set_rubber_banding(&self, enabled: bool) {
        if self.write_refused() {
            return;
        }
        self.set_flag(TreeViewProperty::RubberBanding, enabled, |state| {
            &mut state.rubber_banding
        });
    }

    // Stores a boolean property and notifies when it changed; returns whether it changed.
    fn set_flag(
        &self,
        property: TreeViewProperty,
        value: bool,
        field: impl FnOnce(&mut ViewState) -> &mut bool,
    ) -> bool {
        let changed = {
            let mut state = self.0.state.borrow_mut();
            let slot = field(&mut state);
            std::mem::replace(slot, value) != value
        };
        if changed {
            self.notify_property(property);
        }
        changed
    }

    pub fn is_rubber_banding_active(&self) -> bool {
        let state = self.0.state.borrow();
        state.rubber_banding && state.rubber_band.as_ref().is_some_and(|band| band.active)
    }

    /// GTK arms a band only for a primary press on an unselected row in multiple mode; Ctrl
    /// toggles and Shift extends the rows the band covers.
    pub fn begin_rubber_band(
        &self,
        x: i64,
        y: i64,
        modify: bool,
        extend: bool,
    ) -> Result<bool, TreeViewError> {
        self.ensure_writable()?;
        let selection = self.get_selection();
        if !self.get_rubber_banding() || selection.get_mode() != ListSelectionMode::Multiple {
            return Ok(false);
        }
        let press = self.convert_widget_to_tree_coords(x, y)?;
        let allocation = self.allocation()?;
        let Some((row, _)) = self.row_at_tree_y(&allocation, press.1)? else {
            return Ok(false);
        };
        if selection.iter_is_selected(&row) {
            return Ok(false);
        }
        self.cancel_rubber_band();
        self.0.state.borrow_mut().rubber_band = Some(TreeRubberBand {
            press,
            pointer: (x, y),
            current: press,
            active: false,
            modify,
            extend,
            covered: Vec::new(),
            node: None,
        });
        Ok(true)
    }

    /// Past the drag threshold the band becomes active, gets its rubberband CSS node and
    /// autoscroll, and from then on covers every row its vertical extent reaches.
    pub fn update_rubber_band(&self, x: i64, y: i64) -> Result<(), TreeViewError> {
        let Some(press) = self
            .0
            .state
            .borrow()
            .rubber_band
            .as_ref()
            .map(|band| band.press)
        else {
            return Ok(());
        };
        let current = self.convert_widget_to_tree_coords(x, y)?;
        let active = {
            let mut state = self.0.state.borrow_mut();
            let band = state.rubber_band.as_mut().expect("armed rubber band");
            band.pointer = (x, y);
            band.active
        };
        if !active {
            let narrow = |value| i32::try_from(value).map_err(|_| TreeViewError::InvalidValue);
            if !self
                .widget()
                .drag_check_threshold(
                    narrow(press.0)?,
                    narrow(press.1)?,
                    narrow(current.0)?,
                    narrow(current.1)?,
                )
                .map_err(service)?
            {
                return Ok(());
            }
            let parent = self.widget().get_style_context().map_err(service)?;
            let node = crate::style_context::StyleContext::new(
                &self.widget(),
                TREE_RUBBER_BAND_NODE,
                None,
                &[],
                parent.get_state().css_state(),
            )
            .map_err(service)?;
            node.set_parent(Some(&parent)).map_err(service)?;
            if let Some(band) = self.0.state.borrow_mut().rubber_band.as_mut() {
                band.active = true;
                band.node = Some(node);
            }
            self.arm_rubber_band_autoscroll();
        }
        self.refresh_rubber_band()
    }

    // gtk_tree_view_update_rubber_band: clamp the pointer to the bin window, then rows entering
    // the band get the select operation and leaving rows the unselect one, without signals.
    fn refresh_rubber_band(&self) -> Result<(), TreeViewError> {
        let Some((pointer, press, modify, extend, covered)) =
            self.0.state.borrow().rubber_band.as_ref().map(|band| {
                (
                    band.pointer,
                    band.press,
                    band.modify,
                    band.extend,
                    band.covered.clone(),
                )
            })
        else {
            return Ok(());
        };
        let (bin_x, bin_y) = self.convert_widget_to_bin_window_coords(pointer.0, pointer.1)?;
        let current = self.convert_bin_window_to_tree_coords(bin_x.max(0), bin_y.max(0))?;
        let allocation = self.allocation()?;
        let rows = self.visible_rows()?;
        let mut targets = Vec::new();
        if !rows.is_empty() {
            // Rows have their own heights: the band covers the rows under its two edges and
            // every row between them, clamped to the first and last rows.
            let last = rows.len() - 1;
            let index_at = |y: i64| -> Result<usize, TreeViewError> {
                if y < 0 {
                    return Ok(0);
                }
                Ok(match self.row_at_tree_y(&allocation, y)? {
                    Some((iter, _)) => rows.iter().position(|(row, _)| *row == iter).unwrap_or(0),
                    None => last,
                })
            };
            let first = index_at(press.1.min(current.1))?;
            let end = index_at(press.1.max(current.1))?;
            for (iter, _) in &rows[first.min(end)..=end.max(first)] {
                targets.push(*iter);
            }
        }
        let view_model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let selection = self.get_selection();
        for iter in &targets {
            if !covered.contains(iter) {
                selection.rubber_band_apply(self, &view_model, iter, true, modify, extend)?;
            }
        }
        for iter in &covered {
            if !targets.contains(iter) {
                selection.rubber_band_apply(self, &view_model, iter, false, modify, extend)?;
            }
        }
        if let Some(band) = self.0.state.borrow_mut().rubber_band.as_mut() {
            band.current = current;
            band.covered = targets;
        }
        self.widget().queue_draw().map_err(service)
    }

    /// Port of gtk_tree_view_stop_rubber_band: an active band leaves the anchor on its first
    /// row and the cursor on its last, then emits one selection change.
    pub fn end_rubber_band(&self) {
        self.0.rubber_timer.take();
        let band = self.0.state.borrow_mut().rubber_band.take();
        let Some(band) = band.filter(|band| band.active) else {
            return;
        };
        let result = (|| {
            self.widget().queue_draw().map_err(service)?;
            let selection = self.get_selection();
            if let Some(first) = band.covered.first() {
                selection.0.state.borrow_mut().anchor = Some(*first);
            }
            if let Some(last) = band.covered.last() {
                self.0.state.borrow_mut().cursor = Some(*last);
                self.emit_cursor_changed();
            }
            selection.emit_changed()
        })();
        self.forward(result);
    }

    // Drops a band without the end-of-band anchor, cursor and selection signal.
    fn cancel_rubber_band(&self) {
        self.0.rubber_timer.take();
        let band = self.0.state.borrow_mut().rubber_band.take();
        drop(band);
    }

    // GTK's scroll_row_timeout: every interval the view scrolls toward a pointer near an edge
    // and the band follows. Without a runtime timing service the band does not autoscroll.
    fn arm_rubber_band_autoscroll(&self) {
        let Ok(timing) = self.timing("rubber band autoscroll") else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout(TREE_AUTOSCROLL_INTERVAL_MS, move || {
            if let Some(view) = weak.upgrade() {
                view.0.rubber_timer.take();
                if view.is_rubber_banding_active() {
                    view.forward(view.rubber_band_autoscroll());
                    view.arm_rubber_band_autoscroll();
                }
            }
        });
        if let Ok(timer) = timer {
            let retired = self.0.rubber_timer.replace(Some(timer));
            drop(retired);
        }
    }

    fn rubber_band_autoscroll(&self) -> Result<(), TreeViewError> {
        let Some(pointer) = self
            .0
            .state
            .borrow()
            .rubber_band
            .as_ref()
            .map(|band| band.pointer)
        else {
            return Ok(());
        };
        let (x, y) = self.convert_widget_to_tree_coords(pointer.0, pointer.1)?;
        let visible = self.get_visible_rect()?;
        let edge = TREE_AUTOSCROLL_EDGE_SIZE;
        let mut offset = x - (i64::from(visible.x) + edge);
        if offset > 0 {
            offset = (x - (i64::from(visible.x) + i64::from(visible.width) - edge)).max(0);
        }
        if offset != 0 {
            let horizontal = self.get_hadjustment();
            horizontal
                .set_value((horizontal.get_value() + (offset / 2) as f64).max(0.0))
                .map_err(service)?;
        }
        let mut offset = y - (i64::from(visible.y) + 2 * edge);
        if offset > 0 {
            offset = (y - (i64::from(visible.y) + i64::from(visible.height) - 2 * edge)).max(0);
        }
        if offset != 0 {
            let vertical = self.get_vadjustment();
            vertical
                .set_value((vertical.get_value() + offset as f64).max(0.0))
                .map_err(service)?;
        }
        self.refresh_rubber_band()
    }

    fn paint_rubber_band(
        &self,
        paint: &mut CellPaint,
        allocation: &TreeViewAllocation,
        _context: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), TreeViewError> {
        let Some((press, current, node)) =
            self.0.state.borrow().rubber_band.as_ref().and_then(|band| {
                band.node
                    .clone()
                    .map(|node| (band.press, band.current, node))
            })
        else {
            return Ok(());
        };
        let (x, y) =
            self.tree_to_widget_for(allocation, press.0.min(current.0), press.1.min(current.1))?;
        let rectangle = PixelRect::new(
            allocation.bounds.x() + x,
            allocation.bounds.y() + y,
            u32::try_from(press.0.abs_diff(current.0) + 1)
                .map_err(|_| TreeViewError::InvalidValue)?,
            u32::try_from(press.1.abs_diff(current.1) + 1)
                .map_err(|_| TreeViewError::InvalidValue)?,
        )
        .map_err(service)?;
        let clip = crate::vector_render::VectorClipRect::from_rect(rectangle)
            .map_err(service)?
            .intersection(clip);
        let style = node.capture().map_err(service)?.computed().clone();
        let gadget = crate::css_paint::CssGadget::new(style).map_err(service)?;
        let mut painter = crate::css_paint::CssBoxPainter::with_clip_rect(
            clip,
            crate::vector_path::FlattenOptions::default(),
        );
        painter.gadget(&gadget, rectangle).map_err(service)?;
        paint.clipped_fills.extend(painter.into_fills());
        Ok(())
    }

    // Hover and search timers use the EventRuntime timing authority; a caller-supplied loop
    // closes on replacement. Pointer timestamps do not advance timers.
    pub fn set_search_main_loop(&self, main_loop: Option<MainLoop>) -> Result<(), TreeViewError> {
        self.set_hover_main_loop(main_loop)
    }

    pub fn set_hover_main_loop(&self, main_loop: Option<MainLoop>) -> Result<(), TreeViewError> {
        let reused = main_loop.as_ref().is_some_and(|main_loop| {
            self.0
                .hover_owned_timing
                .borrow()
                .as_ref()
                .is_some_and(|service| service.uses_main_loop(main_loop))
        });
        if reused {
            return Ok(());
        }
        let service = main_loop.map(RuntimeTimingService::new);
        self.replace_hover_timing(
            service.as_ref().map(RuntimeTimingService::downgrade),
            service,
        )
    }

    fn bind_hover_timing(&self, service: WeakRuntimeTimingService) -> Result<(), TreeViewError> {
        if self.uses_timing(&service) {
            return Ok(());
        }
        self.replace_hover_timing(Some(service), None)
    }

    // Pending timers are cancelled and rearmed on the new service.
    fn replace_hover_timing(
        &self,
        service: Option<WeakRuntimeTimingService>,
        owned: Option<RuntimeTimingService>,
    ) -> Result<(), TreeViewError> {
        self.cancel_hover_timeout();
        let popup = self.current_search_popup();
        if let Some(popup) = &popup {
            popup.timeout.take();
            popup.popdown_timeout.take();
        }
        *self.0.hover_timing.borrow_mut() = service;
        let retired = self.0.hover_owned_timing.replace(owned);
        if let Some(retired) = retired {
            retired.close();
        }
        if self.get_hover_expand() && self.0.state.borrow().hover_row.is_some() {
            self.arm_hover_timeout()?;
        }
        let active = self
            .0
            .hover_timing
            .borrow()
            .as_ref()
            .and_then(WeakRuntimeTimingService::upgrade)
            .is_some();
        if let Some(popup) = popup.filter(|popup| active && popup.window.widget().is_visible()) {
            self.arm_search_timeout(&popup)?;
            if popup.popdown_disabled.get() && !popup.menu_open.get() {
                self.arm_search_popdown(&popup)?;
            }
        }
        Ok(())
    }

    fn cancel_hover_timeout(&self) {
        self.0.hover_timer.take();
    }

    fn arm_hover_timeout(&self) -> Result<(), TreeViewError> {
        let timing = self.timing("hover expansion")?;
        let weak = self.downgrade();
        let timer = timing
            .timeout(TREE_HOVER_EXPAND_DELAY_MS, move || {
                if let Some(view) = weak.upgrade() {
                    view.forward(view.hover_timeout());
                }
            })
            .map_err(service)?;
        let retired = self.0.hover_timer.replace(Some(timer));
        drop(retired);
        Ok(())
    }

    fn hover_timeout(&self) -> Result<(), TreeViewError> {
        self.0.hover_timer.take();
        let Some(iter) = self.0.state.borrow().hover_row else {
            return Ok(());
        };
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let path = model.get_path(&iter).map_err(service)?;
        if self.row_expanded(&path)? {
            self.collapse_row(&path)?;
        } else {
            self.expand_row(&path, false)?;
        }
        Ok(())
    }

    fn update_hover_prelight(&self, iter: Option<ColumnIter>) -> Result<(), TreeViewError> {
        if self.0.state.borrow().hover_row == iter {
            return Ok(());
        }
        self.cancel_hover_timeout();
        self.0.state.borrow_mut().hover_row = iter;
        self.widget().queue_draw().map_err(service)?;
        if iter.is_some() && self.get_hover_expand() {
            self.arm_hover_timeout()?;
        }
        Ok(())
    }

    // Hover selection selects the row under the pointer and moves the cursor there without
    // scrolling or changing the focus column.
    fn hover_select_row(&self, iter: Option<ColumnIter>) -> Result<(), TreeViewError> {
        let selection = self.get_selection();
        let mode = selection.get_mode();
        if !self.get_hover_selection()
            || self.0.editor.borrow().is_some()
            || !matches!(mode, ListSelectionMode::Single | ListSelectionMode::Browse)
        {
            return Ok(());
        }
        let Some(model) = self.get_model() else {
            return Ok(());
        };
        match iter {
            Some(iter) => {
                if selection.iter_is_selected(&iter) || self.is_separator(&model, &iter) {
                    return Ok(());
                }
                selection.select_iter(&iter)?;
            }
            None if mode == ListSelectionMode::Single => selection.unselect_all()?,
            None => return Ok(()),
        }
        let selected = iter.filter(|iter| selection.iter_is_selected(iter));
        if let Some(iter) = selected {
            let mut state = self.0.state.borrow_mut();
            state.cursor = Some(iter);
            state.draw_keyfocus = false;
        }
        self.widget().queue_draw().map_err(service)?;
        if selected.is_some() {
            self.emit_cursor_changed();
        }
        Ok(())
    }

    pub fn pointer_motion(&self, x: i64, y: i64, _now_ms: u64) -> Result<(), TreeViewError> {
        let iter = match self.get_path_at_pos(x, y)? {
            Some((path, _, _, _)) => Some(self.resolve(&path)?.1),
            None => None,
        };
        self.hover_select_row(iter)?;
        self.update_hover_prelight(iter)
    }

    pub fn get_headers_visible(&self) -> bool {
        self.0.state.borrow().headers_visible
    }

    pub fn set_headers_visible(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.get_headers_visible() == value {
            return Ok(());
        }
        self.invalidate();
        self.0.state.borrow_mut().headers_visible = value;
        self.0
            .headers
            .widget()
            .set_child_visible(value)
            .map_err(service)?;
        self.widget().queue_resize().map_err(service)?;
        self.notify_property(TreeViewProperty::HeadersVisible);
        Ok(())
    }

    pub fn get_headers_clickable(&self) -> bool {
        self.get_columns().iter().all(TreeViewColumn::get_clickable)
    }

    pub fn set_headers_clickable(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.invalidate();
        let mut changed = false;
        for column in self.get_columns() {
            if column.get_clickable() != value {
                column.set_clickable(value);
                changed = true;
            }
        }
        if changed {
            self.notify_property(TreeViewProperty::HeadersClickable);
        }
        Ok(())
    }

    pub fn get_activate_on_single_click(&self) -> bool {
        self.0.state.borrow().activate_single
    }

    pub fn set_activate_on_single_click(&self, value: bool) {
        if self.write_refused() {
            return;
        }
        self.set_flag(TreeViewProperty::ActivateOnSingleClick, value, |state| {
            &mut state.activate_single
        });
    }

    pub fn get_show_expanders(&self) -> bool {
        self.0.state.borrow().show_expanders
    }

    pub fn set_show_expanders(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.get_show_expanders() == value {
            return Ok(());
        }
        self.invalidate();
        self.0.state.borrow_mut().show_expanders = value;
        self.synchronize()?;
        self.widget().queue_resize().map_err(service)?;
        self.notify_property(TreeViewProperty::ShowExpanders);
        Ok(())
    }

    pub(crate) fn get_expander_size(&self) -> Result<i32, TreeViewError> {
        self.tree_style_integer(TREE_EXPANDER_SIZE_PROPERTY)
    }

    fn tree_style_integer(&self, name: &str) -> Result<i32, TreeViewError> {
        match self.widget().style_get_property(name).map_err(service)? {
            crate::style_values::StyleValue::Number(value)
                if value.is_finite()
                    && value >= 0.0
                    && value <= f64::from(i32::MAX)
                    && value.fract() == 0.0 =>
            {
                Ok(value as i32)
            }
            _ => Err(TreeViewError::InvalidValue),
        }
    }

    pub fn get_level_indentation(&self) -> u32 {
        self.0.state.borrow().indentation
    }

    /// GTK's typed setter stores without notifying; the property write notifies a change.
    pub fn set_level_indentation(&self, value: u32) -> Result<(), TreeViewError> {
        self.store_level_indentation(value).map(|_| ())
    }

    fn store_level_indentation(&self, value: u32) -> Result<bool, TreeViewError> {
        self.ensure_writable()?;
        if value > i32::MAX as u32 {
            return Err(TreeViewError::InvalidValue);
        }
        if self.get_level_indentation() == value {
            return Ok(false);
        }
        self.invalidate();
        self.0.state.borrow_mut().indentation = value;
        self.widget().queue_resize().map_err(service)?;
        Ok(true)
    }

    // The property stores the explicit choice; this getter resolves the fallback. A view whose
    // last model was list-only has no expander; a hidden explicit column suppresses arrows.
    pub fn get_expander_column(&self) -> Option<TreeViewColumn> {
        if self.0.state.borrow().is_list {
            return None;
        }
        self.0.state.borrow().expander_column.clone().or_else(|| {
            self.get_columns()
                .into_iter()
                .find(|column| column.get_visible())
        })
    }

    pub fn set_expander_column(
        &self,
        column: Option<&TreeViewColumn>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if column.is_some_and(|column| !self.owns_column(column)) {
            return Err(TreeViewError::ForeignColumn);
        }
        let equal = match (&self.0.state.borrow().expander_column, column) {
            (None, None) => true,
            (Some(previous), Some(next)) => Self::same_column(previous, next),
            _ => false,
        };
        if !equal {
            let retired = {
                let mut state = self.0.state.borrow_mut();
                state.allocation = None;
                std::mem::replace(&mut state.expander_column, column.cloned())
            };
            drop(retired);
            self.notify_property(TreeViewProperty::ExpanderColumn);
        }
        Ok(())
    }

    pub fn get_enable_search(&self) -> bool {
        self.0.state.borrow().enable_search
    }

    pub fn set_enable_search(&self, value: bool) {
        if self.write_refused() {
            return;
        }
        self.set_flag(TreeViewProperty::EnableSearch, value, |state| {
            &mut state.enable_search
        });
    }

    pub fn get_search_column(&self) -> i32 {
        self.0.state.borrow().search_column
    }

    pub fn set_search_column(&self, column: i32) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if column < -1 {
            return Err(TreeViewError::InvalidValue);
        }
        if self.get_search_column() != column {
            self.0.state.borrow_mut().search_column = column;
            self.notify_property(TreeViewProperty::SearchColumn);
        }
        Ok(())
    }

    /// Replacing the function first releases the old data through its destroy notifier.
    pub fn set_search_equal_func(
        &self,
        function: TreeSearchEqualFunction,
        user_data: Option<Rc<dyn Any>>,
        destroy: Option<TreeSearchDestroyFunction>,
    ) {
        if self.write_refused() {
            // The refused data still goes through its destroy notifier, as GTK's does later.
            retire_tree_search_data(user_data, destroy);
            return;
        }
        let (retired, old_destroy) = {
            let mut state = self.0.state.borrow_mut();
            (
                state.search_equal_data.take(),
                state.search_equal_destroy.take(),
            )
        };
        retire_tree_search_data(retired, old_destroy);
        let mut state = self.0.state.borrow_mut();
        state.search_equal = function;
        state.search_equal_data = user_data;
        state.search_equal_destroy = destroy;
    }

    pub fn get_search_equal_func(&self) -> TreeSearchEqualFunction {
        self.0.state.borrow().search_equal
    }

    pub fn get_search_equal_data(&self) -> Option<Rc<dyn Any>> {
        self.0.state.borrow().search_equal_data.clone()
    }

    pub fn get_search_equal_destroy_func(&self) -> Option<TreeSearchDestroyFunction> {
        self.0.state.borrow().search_equal_destroy
    }

    pub fn set_search_equal_closure(&self, callback: TreeSearchEqualClosure) {
        if self.write_refused() {
            return;
        }
        let data: Rc<dyn Any> = Rc::new(TreeSearchClosureData { callback });
        self.set_search_equal_func(tree_search_equal_closure, Some(data), None);
    }

    pub fn search(&self, key: &str) -> Result<Option<TreePath>, TreeViewError> {
        self.search_nth(key, 1, false)
    }

    // Moves the cursor to the ordinal-th row the equal function accepts (it returns false on a
    // match); popup searches cover visible rows only and also scroll the match into view.
    fn search_nth(
        &self,
        key: &str,
        ordinal: usize,
        visible_only: bool,
    ) -> Result<Option<TreePath>, TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let column = self.get_search_column();
        if column < 0 || ordinal == 0 {
            return Ok(None);
        }
        let callback = self.get_search_equal_func();
        let rows = if visible_only {
            self.visible_rows()?
        } else {
            Self::all_rows(&model)?
        };
        let mut matches = 0;
        for (iter, path) in rows {
            let data = self.get_search_equal_data();
            if callback(&model, column as usize, key, &iter, data.as_deref()) {
                continue;
            }
            matches += 1;
            if matches == ordinal {
                if visible_only {
                    self.scroll_to_cell(Some(&path), None, Some((TREE_SEARCH_ROW_ALIGNMENT, 0.0)))?;
                } else {
                    self.expand_ancestors(&path)?;
                }
                self.set_cursor(&path, None, false)?;
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    pub fn get_row_separator_func(&self) -> Option<TreeRowSeparatorFunction> {
        self.0.state.borrow().separator.clone()
    }

    pub fn set_row_separator_func(
        &self,
        function: Option<TreeRowSeparatorFunction>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.invalidate();
        self.invalidate_row_cache();
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().separator, function);
        drop(retired);
        self.synchronize()?;
        self.widget().queue_resize().map_err(service)
    }

    pub fn get_tooltip_column(&self) -> i32 {
        self.0.state.borrow().tooltip_column
    }

    /// A nonnegative column installs a query-tooltip handler showing that column's markup.
    pub fn set_tooltip_column(&self, column: i32) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let previous = self.get_tooltip_column();
        if previous == column {
            return Ok(());
        }
        if column == -1 {
            if let Some(handler) = self.0.tooltip_handler.take() {
                self.widget().disconnect_query_tooltip(handler);
            }
            self.widget().set_has_tooltip(false).map_err(service)?;
        } else if previous == -1 {
            if self.0.tooltip_handler.get().is_none() {
                let weak = self.downgrade();
                let handler = self
                    .widget()
                    .connect_query_tooltip(move |query| {
                        let Some(view) = weak.upgrade() else {
                            return false;
                        };
                        view.query_column_tooltip(query).unwrap_or_else(|error| {
                            view.forward(Err(error));
                            false
                        })
                    })
                    .map_err(service)?;
                self.0.tooltip_handler.set(Some(handler));
            }
            self.widget().set_has_tooltip(true).map_err(service)?;
        }
        self.0.state.borrow_mut().tooltip_column = column;
        self.notify_property(TreeViewProperty::TooltipColumn);
        Ok(())
    }

    fn query_column_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, TreeViewError> {
        let column = self.get_tooltip_column();
        if column < 0 {
            return Ok(false);
        }
        let Some(row) =
            self.get_tooltip_context(i64::from(query.x), i64::from(query.y), query.keyboard)?
        else {
            return Ok(false);
        };
        let value = row
            .model
            .get_value(&row.iter, column as usize)
            .map_err(service)?;
        // A value without a string transformation, or a NULL string, shows no tooltip.
        let Ok(Some(markup)) = row.model.transform_to_string(&value) else {
            return Ok(false);
        };
        query.tooltip.set_markup(Some(&markup)).map_err(service)?;
        self.set_tooltip_row(&query.tooltip, &row.path)?;
        Ok(true)
    }

    pub fn tooltip_text(&self, path: &TreePath) -> Result<Option<String>, TreeViewError> {
        let column = self.get_tooltip_column();
        if column < 0 {
            return Ok(None);
        }
        let (model, iter) = self.resolve(path)?;
        let value = model.get_value(&iter, column as usize).map_err(service)?;
        model.transform_to_string(&value).map_err(service)
    }

    pub fn get_tooltip_context(
        &self,
        x: i64,
        y: i64,
        keyboard: bool,
    ) -> Result<Option<TreeRowEvent>, TreeViewError> {
        if keyboard {
            let (path, column) = self.get_cursor()?;
            return path
                .as_ref()
                .map(|path| self.row_event(path, column.as_ref()))
                .transpose();
        }
        let (x, y) = self.convert_widget_to_bin_window_coords(x, y)?;
        self.get_path_at_pos(x, y)?
            .map(|(path, column, _, _)| self.row_event(&path, Some(&column)))
            .transpose()
    }

    pub fn set_tooltip_row(
        &self,
        tooltip: &crate::tooltip::Tooltip,
        path: &TreePath,
    ) -> Result<(), TreeViewError> {
        self.set_tooltip_cell(tooltip, Some(path), None, None)
    }

    /// Sets the tip area to the cell, row, column or whole visible view, in widget coordinates.
    pub fn set_tooltip_cell(
        &self,
        tooltip: &crate::tooltip::Tooltip,
        path: Option<&TreePath>,
        column: Option<&TreeViewColumn>,
        renderer: Option<&CellRenderer>,
    ) -> Result<(), TreeViewError> {
        let narrow = |value: i64| i32::try_from(value).map_err(|_| TreeViewError::InvalidValue);
        let mut rectangle = GdkRectangle::default();
        if let Some(column) = column {
            let (x, width) = if let Some(renderer) = renderer {
                let cell = self.get_cell_area(path, Some(column))?;
                let (offset, width) = column
                    .cell_get_position(renderer)
                    .map_err(service)?
                    .ok_or(TreeViewError::InvalidValue)?;
                (i64::from(cell.x) + i64::from(offset), i64::from(width))
            } else {
                let background = self.get_background_area(None, Some(column))?;
                (i64::from(background.x), i64::from(background.width))
            };
            rectangle.x = narrow(self.convert_bin_window_to_widget_coords(x, 0)?.0)?;
            rectangle.width = narrow(width)?;
        } else {
            rectangle.width = self.widget().allocation().width;
        }
        if let Some(path) = path {
            let background = self.get_background_area(Some(path), None)?;
            let y = self.convert_bin_window_to_widget_coords(0, i64::from(background.y))?;
            rectangle.y = narrow(y.1)?;
            rectangle.height = background.height;
        } else {
            let height = self.get_vadjustment().get_page_size().trunc();
            if !(0.0..=f64::from(i32::MAX)).contains(&height) {
                return Err(TreeViewError::InvalidValue);
            }
            rectangle.height = height as i32;
        }
        tooltip.set_tip_area(Some(rectangle)).map_err(service)
    }

    pub fn get_hadjustment(&self) -> Adjustment {
        self.0.state.borrow().hadjustment.clone()
    }

    pub fn get_vadjustment(&self) -> Adjustment {
        self.0.state.borrow().vadjustment.clone()
    }

    pub fn set_hadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(service)?,
        };
        if !self.get_hadjustment().same_owner(&adjustment) {
            self.invalidate();
            let retired = std::mem::replace(&mut self.0.state.borrow_mut().hadjustment, adjustment);
            drop(retired);
            self.bind_adjustment(false);
            // GtkScrollable's hadjustment property notifies on every replacement.
            self.widget().notify_property("hadjustment");
        }
        Ok(())
    }

    pub fn set_vadjustment(&self, adjustment: Option<Adjustment>) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let adjustment = match adjustment {
            Some(adjustment) => adjustment,
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(service)?,
        };
        if !self.get_vadjustment().same_owner(&adjustment) {
            self.invalidate();
            let retired = std::mem::replace(&mut self.0.state.borrow_mut().vadjustment, adjustment);
            drop(retired);
            self.bind_adjustment(true);
            // GtkScrollable's vadjustment property notifies on every replacement.
            self.widget().notify_property("vadjustment");
        }
        Ok(())
    }

    fn sync_vertical_origin(&self) {
        if self.widget().is_destroyed()
            || (!self.widget().get_realized() && self.0.frame.borrow().is_none())
        {
            return;
        }
        if self.widget().get_realized() {
            if let Some(native) = self.0.native_windows.borrow().as_ref() {
                self.0.vertical_origin.set(native.vertical.get());
                return;
            }
        }
        self.cache_vertical_origin();
    }

    fn cache_vertical_origin(&self) {
        let value = self.get_vadjustment().get_value().trunc();
        self.0.vertical_origin.set(
            (value >= f64::from(i32::MIN) && value <= f64::from(i32::MAX)).then_some(value as i32),
        );
    }

    // Value changes of the current adjustment move the native bin window; replacing the binding
    // disconnects the previous adjustment.
    fn bind_adjustment(&self, vertical: bool) {
        let source = if vertical {
            self.get_vadjustment()
        } else {
            self.get_hadjustment()
        };
        let weak = self.downgrade();
        let handler = source.connect_value_changed(move |_| {
            if let Some(view) = weak.upgrade() {
                view.adjustment_changed();
            }
        });
        let binding = Some(TreeAdjustmentBinding { source, handler });
        let retired = if vertical {
            self.0.vertical_binding.replace(binding)
        } else {
            self.0.horizontal_binding.replace(binding)
        };
        drop(retired);
        self.adjustment_changed();
    }

    fn adjustment_changed(&self) {
        if self.widget().is_destroyed() {
            return;
        }
        if !self.widget().get_realized() {
            self.sync_vertical_origin();
            return;
        }
        // Below a raster toplevel there are no windows to move: the origin follows at once.
        if self.0.native_windows.borrow().is_none() {
            self.sync_vertical_origin();
            if let Err(error) = self.widget().queue_draw() {
                self.remember_native_failure(WidgetNativeError::Widget(error));
            }
            return;
        }
        if self.0.native_busy.get() {
            if let Err(error) = self.widget().queue_allocate() {
                self.remember_native_failure(WidgetNativeError::Widget(error));
            }
            return;
        }
        if let Err(source) = self.update_native_geometry(TreeNativeUpdate::Adjustment) {
            let source = match self.widget().queue_allocate() {
                Ok(()) => source,
                Err(cleanup) => WidgetNativeError::Cleanup {
                    source: Box::new(source),
                    cleanup: Box::new(WidgetNativeError::Widget(cleanup)),
                },
            };
            self.remember_native_failure(source);
        }
    }

    fn remember_native_failure(&self, error: WidgetNativeError) {
        *self.0.native_failure.borrow_mut() = Some(error);
    }

    pub fn take_native_failure(&self) -> Option<WidgetNativeError> {
        self.0.native_failure.borrow_mut().take()
    }

    pub fn get_property(&self, property: TreeViewProperty) -> TreeViewValue {
        match property {
            TreeViewProperty::ActivateOnSingleClick => {
                TreeViewValue::Bool(self.get_activate_on_single_click())
            }
            TreeViewProperty::HeadersVisible => TreeViewValue::Bool(self.get_headers_visible()),
            TreeViewProperty::HeadersClickable => TreeViewValue::Bool(self.get_headers_clickable()),
            TreeViewProperty::ShowExpanders => TreeViewValue::Bool(self.get_show_expanders()),
            TreeViewProperty::LevelIndentation => {
                TreeViewValue::I32(self.get_level_indentation() as i32)
            }
            TreeViewProperty::EnableSearch => TreeViewValue::Bool(self.get_enable_search()),
            TreeViewProperty::SearchColumn => TreeViewValue::I32(self.get_search_column()),
            TreeViewProperty::Model => TreeViewValue::Model(self.get_model()),
            TreeViewProperty::ExpanderColumn => {
                TreeViewValue::Column(self.0.state.borrow().expander_column.clone())
            }
            TreeViewProperty::TooltipColumn => TreeViewValue::I32(self.get_tooltip_column()),
            TreeViewProperty::GridLines => TreeViewValue::GridLines(self.get_grid_lines()),
            TreeViewProperty::EnableTreeLines => TreeViewValue::Bool(self.get_enable_tree_lines()),
            TreeViewProperty::FixedHeightMode => TreeViewValue::Bool(self.get_fixed_height_mode()),
            TreeViewProperty::UbuntuAlmostFixedHeightMode => {
                TreeViewValue::Bool(self.get_ubuntu_almost_fixed_height_mode())
            }
            TreeViewProperty::HoverSelection => TreeViewValue::Bool(self.get_hover_selection()),
            TreeViewProperty::HoverExpand => TreeViewValue::Bool(self.get_hover_expand()),
            TreeViewProperty::RulesHint => TreeViewValue::Bool(self.get_rules_hint()),
            TreeViewProperty::RubberBanding => TreeViewValue::Bool(self.get_rubber_banding()),
            TreeViewProperty::Reorderable => TreeViewValue::Bool(self.get_reorderable()),
        }
    }

    /// Notifications raised while setting are delivered together when the call returns.
    pub fn set_property(
        &self,
        property: TreeViewProperty,
        value: TreeViewValue,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        // g_object_set_property freezes every notification of the object, the widget's too, and
        // the thaw delivers them last-queued first.
        let _widget_freeze = self.widget().freeze_notify();
        let freeze = self.freeze_notifications();
        // GtkTreeView's model and expander-column lack explicit-notify: GObject notifies them
        // after every well-typed assignment, an equal or refused one too.
        let always_notified = matches!(
            (property, &value),
            (TreeViewProperty::Model, TreeViewValue::Model(_))
                | (TreeViewProperty::ExpanderColumn, TreeViewValue::Column(_))
        );
        let result = self.set_property_inner(property, value);
        if always_notified {
            self.notify_property(property);
        }
        freeze.finish();
        result
    }

    fn set_property_inner(
        &self,
        property: TreeViewProperty,
        value: TreeViewValue,
    ) -> Result<(), TreeViewError> {
        use TreeViewProperty as P;
        use TreeViewValue as V;
        match (property, value) {
            (P::ActivateOnSingleClick, V::Bool(value)) => self.set_activate_on_single_click(value),
            (P::HeadersVisible, V::Bool(value)) => return self.set_headers_visible(value),
            (P::HeadersClickable, V::Bool(value)) => return self.set_headers_clickable(value),
            (P::ShowExpanders, V::Bool(value)) => return self.set_show_expanders(value),
            (P::LevelIndentation, V::I32(value)) if value >= 0 => {
                if self.store_level_indentation(value as u32)? {
                    self.notify_property(P::LevelIndentation);
                }
            }
            (P::EnableSearch, V::Bool(value)) => self.set_enable_search(value),
            (P::SearchColumn, V::I32(value)) => return self.set_search_column(value),
            (P::Model, V::Model(value)) => return self.set_model(value.as_ref()),
            (P::ExpanderColumn, V::Column(value)) => {
                return self.set_expander_column(value.as_ref());
            }
            (P::RubberBanding, V::Bool(value)) => self.set_rubber_banding(value),
            (P::GridLines, V::GridLines(value)) => return self.set_grid_lines(value),
            (P::EnableTreeLines, V::Bool(value)) => return self.set_enable_tree_lines(value),
            (P::FixedHeightMode, V::Bool(value)) => return self.set_fixed_height_mode(value),
            (P::UbuntuAlmostFixedHeightMode, V::Bool(value)) => {
                return self.set_ubuntu_almost_fixed_height_mode(value);
            }
            (P::HoverSelection, V::Bool(value)) => self.set_hover_selection(value),
            (P::HoverExpand, V::Bool(value)) => self.set_hover_expand(value),
            (P::RulesHint, V::Bool(value)) => return self.set_rules_hint(value),
            (P::Reorderable, V::Bool(value)) => return self.set_reorderable(value),
            (P::TooltipColumn, V::I32(value)) if value >= -1 => {
                return self.set_tooltip_column(value);
            }
            _ => return Err(TreeViewError::InvalidValue),
        }
        Ok(())
    }

    // While frozen, notifications queue once per property in LIFO order. A notification raised
    // for a property already being delivered restarts that delivery with the current value.
    fn notify_property(&self, property: TreeViewProperty) {
        if self.0.notification_freeze.get() > 0 {
            let mut pending = self.0.notification_pending.borrow_mut();
            if !pending.contains(&property) {
                pending.insert(0, property);
            }
            return;
        }
        let active = self
            .0
            .notifications
            .borrow()
            .iter()
            .find(|(detail, _)| *detail == property)
            .map(|(_, state)| state.clone());
        if let Some(state) = active {
            state.set(TreeViewNotificationState::Restart);
            return;
        }
        self.widget().notify_property(property.name());
        let state = Rc::new(Cell::new(TreeViewNotificationState::Running));
        self.0
            .notifications
            .borrow_mut()
            .push((property, state.clone()));
        loop {
            state.set(TreeViewNotificationState::Running);
            let change = TreeViewPropertyChange {
                property,
                value: self.get_property(property),
            };
            let handlers = self.0.property_changed.snapshot_ids();
            self.0.property_changed.emit_in(
                &change,
                &handlers,
                |_, ()| false,
                || state.get() != TreeViewNotificationState::Running,
            );
            if state.get() != TreeViewNotificationState::Restart {
                break;
            }
        }
        self.0
            .notifications
            .borrow_mut()
            .retain(|(_, active)| !Rc::ptr_eq(active, &state));
    }

    pub fn freeze_notifications(&self) -> TreeViewNotificationFreeze {
        self.0
            .notification_freeze
            .set(self.0.notification_freeze.get() + 1);
        TreeViewNotificationFreeze(self.clone())
    }

    fn thaw_notifications(&self) {
        let depth = self.0.notification_freeze.get();
        if depth == 0 {
            return;
        }
        self.0.notification_freeze.set(depth - 1);
        if depth == 1 {
            for property in self.0.notification_pending.take() {
                self.notify_property(property);
            }
        }
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&TreeViewPropertyChange) + 'static,
    ) -> HandlerId {
        self.0.property_changed.connect(callback)
    }

    pub fn set_property_handler_blocked(&self, handler: HandlerId, blocked: bool) -> bool {
        self.0.property_changed.set_blocked(handler, blocked)
    }

    /// Stops the in-progress delivery of one property notification; false when none is active.
    pub fn stop_property_notification(&self, property: TreeViewProperty) -> bool {
        let notifications = self.0.notifications.borrow();
        let active = notifications.iter().find(|(detail, _)| *detail == property);
        if let Some((_, state)) = active {
            state.set(TreeViewNotificationState::Stopped);
        }
        active.is_some()
    }

    pub fn connect_columns_changed(&self, callback: impl Fn(&TreeView) + 'static) -> HandlerId {
        self.0.columns_changed.connect(callback)
    }

    pub fn connect_cursor_changed(&self, callback: impl Fn(&TreeView) + 'static) -> HandlerId {
        self.0.cursor_changed.connect(callback)
    }

    pub fn connect_row_activated(&self, callback: impl Fn(&TreeRowEvent) + 'static) -> HandlerId {
        self.0.row_activated.connect(callback)
    }

    pub fn connect_row_activated_after(
        &self,
        callback: impl Fn(&TreeRowEvent) + 'static,
    ) -> HandlerId {
        self.0.row_activated.connect_after(callback)
    }

    pub fn connect_row_expanded(&self, callback: impl Fn(&TreeRowEvent) + 'static) -> HandlerId {
        self.0.row_expanded.connect(callback)
    }

    pub fn connect_row_collapsed(&self, callback: impl Fn(&TreeRowEvent) + 'static) -> HandlerId {
        self.0.row_collapsed.connect(callback)
    }

    pub fn connect_test_expand_row(
        &self,
        callback: impl Fn(&TreeRowEvent) -> bool + 'static,
    ) -> HandlerId {
        self.0.test_expand.connect(callback)
    }

    pub fn connect_test_collapse_row(
        &self,
        callback: impl Fn(&TreeRowEvent) -> bool + 'static,
    ) -> HandlerId {
        self.0.test_collapse.connect(callback)
    }

    pub fn connect_action(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.actions.connect(callback)
    }

    fn connect_one_action(
        &self,
        action: TreeViewAction,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action(move |request| request.action == action && callback(request))
    }

    pub fn connect_select_all(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::SelectAll, callback)
    }

    pub fn connect_unselect_all(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::UnselectAll, callback)
    }

    pub fn connect_select_cursor_row(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::SelectCursorRow, callback)
    }

    pub fn connect_toggle_cursor_row(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::ToggleCursorRow, callback)
    }

    pub fn connect_select_cursor_parent(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::SelectCursorParent, callback)
    }

    pub fn connect_expand_collapse_cursor_row(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::ExpandCollapseCursorRow, callback)
    }

    pub fn connect_move_cursor(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::MoveCursor, callback)
    }

    pub fn connect_start_interactive_search(
        &self,
        callback: impl Fn(&TreeViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_one_action(TreeViewAction::StartInteractiveSearch, callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.columns_changed.disconnect(handler)
            || self.0.cursor_changed.disconnect(handler)
            || self.0.row_activated.disconnect(handler)
            || self.0.row_expanded.disconnect(handler)
            || self.0.row_collapsed.disconnect(handler)
            || self.0.test_expand.disconnect(handler)
            || self.0.test_collapse.disconnect(handler)
            || self.0.actions.disconnect(handler)
            || self.0.property_changed.disconnect(handler)
    }
}

struct SelectionState {
    mode: ListSelectionMode,
    selected: Vec<ColumnIter>,
    anchor: Option<ColumnIter>,
    filter: Option<TreeSelectFunction>,
    user_data: Option<Rc<dyn Any>>,
}

struct SelectionInner {
    view: WeakTreeView,
    class: Rc<dyn TreeSelectionClass>,
    state: RefCell<SelectionState>,
    changed: Signal<TreeSelectionChange>,
    mode_changed: Signal<ListSelectionMode>,
    // While Some, changed is held back; true once a change is waiting to be emitted.
    held_changed: Cell<Option<bool>>,
}

#[derive(Clone)]
pub struct TreeSelection(Rc<SelectionInner>);

impl TreeSelection {
    /// None once the view is destroyed: GTK's dispose detaches the selection from its view.
    pub fn get_tree_view(&self) -> Option<TreeView> {
        self.0.view.upgrade().filter(|view| !view.write_refused())
    }

    pub fn get_mode(&self) -> ListSelectionMode {
        self.0.state.borrow().mode
    }

    pub fn get_select_function(&self) -> Option<TreeSelectFunction> {
        self.0.state.borrow().filter.clone()
    }

    pub fn get_user_data(&self) -> Option<Rc<dyn Any>> {
        self.0.state.borrow().user_data.clone()
    }

    pub fn set_select_function(
        &self,
        function: Option<TreeSelectFunction>,
        user_data: Option<Rc<dyn Any>>,
    ) {
        if self.view().is_err() {
            return;
        }
        let retired = {
            let mut state = self.0.state.borrow_mut();
            (
                std::mem::replace(&mut state.filter, function),
                std::mem::replace(&mut state.user_data, user_data),
            )
        };
        drop(retired);
    }

    // A destroyed view's selection refuses (GTK's dispose detaches it from the view).
    fn view(&self) -> Result<TreeView, TreeViewError> {
        self.get_tree_view().ok_or(TreeViewError::Destroyed)
    }

    pub fn count_selected_rows(&self) -> usize {
        self.get_selected_rows().map_or(0, |(_, rows)| rows.len())
    }

    pub fn get_selected_rows(&self) -> Result<(Option<ColumnModel>, Vec<TreePath>), TreeViewError> {
        let model = self.view()?.get_model();
        let selected = self.0.state.borrow().selected.clone();
        let mut paths = Vec::new();
        if let Some(model) = &model {
            for (iter, path) in TreeView::all_rows(model)? {
                if selected.contains(&iter) {
                    paths.push(path);
                }
            }
        }
        Ok((model, paths))
    }

    pub fn get_selected(&self) -> Result<Option<(ColumnModel, ColumnIter)>, TreeViewError> {
        if self.get_mode() == ListSelectionMode::Multiple {
            return Err(TreeViewError::MultipleRequired);
        }
        let Some(model) = self.view()?.get_model() else {
            return Ok(None);
        };
        let selected = self.0.state.borrow().selected.clone();
        Ok(selected
            .into_iter()
            .find(|iter| model.iter_is_valid(iter))
            .map(|iter| (model, iter)))
    }

    pub fn iter_is_selected(&self, iter: &ColumnIter) -> bool {
        self.0.state.borrow().selected.contains(iter)
            && self
                .get_tree_view()
                .and_then(|view| view.get_model())
                .is_some_and(|model| model.iter_is_valid(iter))
    }

    pub fn path_is_selected(&self, path: &TreePath) -> Result<bool, TreeViewError> {
        match self.view()?.resolve(path) {
            Ok((_, iter)) => Ok(self.iter_is_selected(&iter)),
            Err(TreeViewError::InvalidPath | TreeViewError::NoModel) => Ok(false),
            Err(error) => Err(error),
        }
    }

    // Separators are never selectable; the select function may veto any change.
    fn accepted(
        &self,
        view: &TreeView,
        model: &ColumnModel,
        iter: &ColumnIter,
    ) -> Result<bool, TreeViewError> {
        let selected = self.0.state.borrow().selected.contains(iter);
        self.accepted_as(view, model, iter, selected)
    }

    // The select function sees the row's selection state at the moment of the change.
    fn accepted_as(
        &self,
        view: &TreeView,
        model: &ColumnModel,
        iter: &ColumnIter,
        selected: bool,
    ) -> Result<bool, TreeViewError> {
        if view.is_separator(model, iter) {
            return Ok(false);
        }
        let (function, user) = {
            let state = self.0.state.borrow();
            (state.filter.clone(), state.user_data.clone())
        };
        match function {
            Some(function) => {
                let path = model.get_path(iter).map_err(service)?;
                Ok(function(self, model, &path, selected, user.as_deref()))
            }
            None => Ok(true),
        }
    }

    fn commit_selected(&self, selected: Vec<ColumnIter>) -> bool {
        let mut state = self.0.state.borrow_mut();
        if state.selected == selected {
            return false;
        }
        state.selected = selected;
        true
    }

    // One row of gtk_tree_view_update_rubber_band_selection_range: an unselected row must be
    // selectable; extend selects or unselects, modify toggles, plain bands follow the band.
    fn rubber_band_apply(
        &self,
        view: &TreeView,
        model: &ColumnModel,
        iter: &ColumnIter,
        entering: bool,
        modify: bool,
        extend: bool,
    ) -> Result<(), TreeViewError> {
        let selected = self.iter_is_selected(iter);
        if !selected && !self.accepted_as(view, model, iter, false)? {
            return Ok(());
        }
        let next = if modify && !extend {
            !selected
        } else {
            entering
        };
        if next != selected {
            let mut state = self.0.state.borrow_mut();
            if next {
                state.selected.push(*iter);
            } else {
                state.selected.retain(|row| row != iter);
            }
        }
        view.widget().queue_draw().map_err(service)
    }

    fn emit_changed(&self) -> Result<(), TreeViewError> {
        let (model, selected) = self.get_selected_rows()?;
        let event = TreeSelectionChange { model, selected };
        self.0.class.changed(self, &event);
        self.0.changed.emit(&event);
        Ok(())
    }

    fn replace_selected(&self, selected: Vec<ColumnIter>) -> Result<(), TreeViewError> {
        if self.commit_selected(selected) {
            if self.0.held_changed.get().is_some() {
                self.0.held_changed.set(Some(true));
            } else {
                self.emit_changed()?;
            }
        }
        Ok(())
    }

    fn reconcile(&self, visible: &[(ColumnIter, TreePath)]) -> Result<(), TreeViewError> {
        let selected = {
            let state = self.0.state.borrow();
            let mut selected: Vec<_> = state
                .selected
                .iter()
                .copied()
                .filter(|iter| visible.iter().any(|(row, _)| row == iter))
                .collect();
            match state.mode {
                ListSelectionMode::None => selected.clear(),
                ListSelectionMode::Single | ListSelectionMode::Browse => selected.truncate(1),
                ListSelectionMode::Multiple => {}
            }
            selected
        };
        self.replace_selected(selected)
    }

    /// Leaving multiple mode clears the selection without consulting the select function, then
    /// reselects the anchor row if it was selected.
    pub fn set_mode(&self, mode: ListSelectionMode) -> Result<(), TreeViewError> {
        let view = self.view()?;
        let (old, anchor, was_selected) = {
            let state = self.0.state.borrow();
            let anchor = state.anchor;
            let selected = anchor.is_some_and(|anchor| state.selected.contains(&anchor));
            (state.mode, anchor, selected)
        };
        if old == mode {
            return Ok(());
        }
        if mode != ListSelectionMode::Multiple {
            let model = view.get_model();
            let function = self.0.state.borrow_mut().filter.take();
            let cleared = if model.is_some() {
                self.unselect_all()
            } else {
                Ok(())
            };
            {
                let mut state = self.0.state.borrow_mut();
                if state.filter.is_none() {
                    state.filter = function;
                }
            }
            cleared?;
            if mode == ListSelectionMode::None {
                self.0.state.borrow_mut().anchor = None;
            } else if was_selected {
                let anchor = anchor.filter(|anchor| {
                    model
                        .as_ref()
                        .is_some_and(|model| model.iter_is_valid(anchor))
                });
                if let Some(anchor) = anchor {
                    self.select_iter(&anchor)?;
                }
            }
        }
        self.0.state.borrow_mut().mode = mode;
        self.0.mode_changed.emit(&mode);
        Ok(())
    }

    // Changes visible rows one at a time; bulk changes emit a single changed signal at the end.
    fn change_iters(
        &self,
        iters: &[ColumnIter],
        select: bool,
        bulk: bool,
    ) -> Result<(), TreeViewError> {
        let view = self.view()?;
        let model = view.get_model().ok_or(TreeViewError::NoModel)?;
        let mode = self.get_mode();
        if mode == ListSelectionMode::None {
            return Ok(());
        }
        if bulk && select && mode != ListSelectionMode::Multiple {
            return Err(TreeViewError::MultipleRequired);
        }
        let visible = view.visible_rows()?;
        let mut changed = false;
        let result = (|| {
            for iter in iters {
                if !visible.iter().any(|(row, _)| row == iter)
                    || self.iter_is_selected(iter) == select
                    || !self.accepted(&view, &model, iter)?
                {
                    continue;
                }
                let mut selected = self.0.state.borrow().selected.clone();
                if select {
                    if mode != ListSelectionMode::Multiple {
                        for current in &selected {
                            if !self.accepted(&view, &model, current)? {
                                return Ok(());
                            }
                        }
                        selected.clear();
                    }
                    selected.push(*iter);
                    if !bulk {
                        self.0.state.borrow_mut().anchor = Some(*iter);
                    }
                } else {
                    selected.retain(|current| current != iter);
                    let mut state = self.0.state.borrow_mut();
                    if mode != ListSelectionMode::Multiple && state.anchor == Some(*iter) {
                        state.anchor = None;
                    }
                }
                if bulk {
                    changed |= self.commit_selected(selected);
                } else {
                    self.replace_selected(selected)?;
                }
            }
            Ok(())
        })();
        if changed {
            let notified = self.emit_changed();
            if result.is_ok() {
                notified?;
            }
        }
        result
    }

    // Internal node selection of cursor actions: toggle and extend apply around the anchor in
    // multiple mode, single mode toggles off; one changed signal reports the update.
    fn select_cursor_node(
        &self,
        view: &TreeView,
        model: &ColumnModel,
        iter: &ColumnIter,
        extend: bool,
        toggle: bool,
    ) -> Result<(), TreeViewError> {
        let mode = self.get_mode();
        let current = self.0.state.borrow().selected.clone();
        let selected = current.contains(iter);
        let anchor = self
            .0
            .state
            .borrow()
            .anchor
            .filter(|anchor| model.iter_is_valid(anchor));
        let mut next = current.clone();
        match mode {
            ListSelectionMode::None => return Ok(()),
            ListSelectionMode::Single | ListSelectionMode::Browse => {
                if toggle && mode == ListSelectionMode::Single && selected {
                    if !self.accepted(view, model, iter)? {
                        return Ok(());
                    }
                    next.clear();
                } else {
                    for other in current.iter().filter(|other| *other != iter) {
                        if !self.accepted(view, model, other)? {
                            return Ok(());
                        }
                    }
                    if !selected && !self.accepted(view, model, iter)? {
                        return Ok(());
                    }
                    self.0.state.borrow_mut().anchor = Some(*iter);
                    next = vec![*iter];
                }
            }
            ListSelectionMode::Multiple => match anchor {
                None if extend => {
                    self.0.state.borrow_mut().anchor = Some(*iter);
                    if !selected && self.accepted(view, model, iter)? {
                        next.push(*iter);
                    }
                }
                Some(anchor) if extend => {
                    if !toggle {
                        next.clear();
                        for other in &current {
                            if !self.accepted(view, model, other)? {
                                next.push(*other);
                            }
                        }
                    }
                    for row in self.range_rows(view, &anchor, iter)? {
                        if !next.contains(&row) && self.accepted_as(view, model, &row, false)? {
                            next.push(row);
                        }
                    }
                }
                _ if toggle => {
                    self.0.state.borrow_mut().anchor = Some(*iter);
                    if self.accepted(view, model, iter)? {
                        if selected {
                            next.retain(|other| other != iter);
                        } else {
                            next.push(*iter);
                        }
                    }
                }
                _ => {
                    next.clear();
                    for other in &current {
                        if !self.accepted(view, model, other)? {
                            next.push(*other);
                        }
                    }
                    self.0.state.borrow_mut().anchor = Some(*iter);
                    if !next.contains(iter) && self.accepted_as(view, model, iter, false)? {
                        next.push(*iter);
                    }
                }
            },
        }
        self.replace_selected(next)
    }

    // Visible rows between two rows, inclusive, in display order.
    fn range_rows(
        &self,
        view: &TreeView,
        start: &ColumnIter,
        end: &ColumnIter,
    ) -> Result<Vec<ColumnIter>, TreeViewError> {
        let rows = view.visible_rows()?;
        let position = |target: &ColumnIter| rows.iter().position(|(iter, _)| iter == target);
        let (Some(first), Some(last)) = (position(start), position(end)) else {
            return Ok(Vec::new());
        };
        Ok(rows[first.min(last)..=first.max(last)]
            .iter()
            .map(|(iter, _)| *iter)
            .collect())
    }

    pub fn select_iter(&self, iter: &ColumnIter) -> Result<(), TreeViewError> {
        self.change_iters(&[*iter], true, false)
    }

    pub fn unselect_iter(&self, iter: &ColumnIter) -> Result<(), TreeViewError> {
        self.change_iters(&[*iter], false, false)
    }

    pub fn select_path(&self, path: &TreePath) -> Result<(), TreeViewError> {
        let (_, iter) = self.view()?.resolve(path)?;
        self.select_iter(&iter)
    }

    pub fn unselect_path(&self, path: &TreePath) -> Result<(), TreeViewError> {
        let (_, iter) = self.view()?.resolve(path)?;
        self.unselect_iter(&iter)
    }

    pub fn select_all(&self) -> Result<(), TreeViewError> {
        let rows = self.view()?.visible_rows()?;
        let iters: Vec<_> = rows.into_iter().map(|(iter, _)| iter).collect();
        self.change_iters(&iters, true, true)
    }

    /// Quiet while the view has no model, as gtk_tree_selection_unselect_all returns early.
    pub fn unselect_all(&self) -> Result<(), TreeViewError> {
        if self.view()?.get_model().is_none() {
            return Ok(());
        }
        let selected = self.0.state.borrow().selected.clone();
        self.change_iters(&selected, false, true)
    }

    pub fn select_range(&self, start: &TreePath, end: &TreePath) -> Result<(), TreeViewError> {
        self.change_range(start, end, true)
    }

    pub fn unselect_range(&self, start: &TreePath, end: &TreePath) -> Result<(), TreeViewError> {
        self.change_range(start, end, false)
    }

    fn change_range(
        &self,
        start: &TreePath,
        end: &TreePath,
        select: bool,
    ) -> Result<(), TreeViewError> {
        if select && self.get_mode() != ListSelectionMode::Multiple {
            return Err(TreeViewError::MultipleRequired);
        }
        let rows = self.view()?.visible_rows()?;
        let position = |target: &TreePath| {
            rows.iter()
                .position(|(_, path)| path == target)
                .ok_or(TreeViewError::InvalidPath)
        };
        let (first, last) = (position(start)?, position(end)?);
        self.0.state.borrow_mut().anchor = Some(rows[first].0);
        let chosen: Vec<_> = rows[first.min(last)..=first.max(last)]
            .iter()
            .map(|(iter, _)| *iter)
            .collect();
        self.change_iters(&chosen, select, true)
    }

    pub fn selected_foreach(
        &self,
        mut function: impl FnMut(&ColumnModel, &TreePath, &ColumnIter),
    ) -> Result<usize, TreeViewError> {
        let model = self.view()?.get_model().ok_or(TreeViewError::NoModel)?;
        let selected = self.0.state.borrow().selected.clone();
        let mut count = 0;
        for (iter, path) in TreeView::all_rows(&model)? {
            if selected.contains(&iter) {
                function(&model, &path, &iter);
                count += 1;
            }
        }
        Ok(count)
    }

    pub fn connect_changed(&self, function: impl Fn(&TreeSelectionChange) + 'static) -> HandlerId {
        self.0.changed.connect(function)
    }

    pub fn connect_changed_after(
        &self,
        function: impl Fn(&TreeSelectionChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect_after(function)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn connect_mode_changed(
        &self,
        function: impl Fn(&ListSelectionMode) + 'static,
    ) -> HandlerId {
        self.0.mode_changed.connect(function)
    }

    pub fn disconnect_mode_changed(&self, handler: HandlerId) -> bool {
        self.0.mode_changed.disconnect(handler)
    }
}

// Scroll destination for one axis: aligned placement when requested, else the minimal move
// that brings the cell fully into view.
fn scroll_cell_axis_destination(
    start: i32,
    extent: i32,
    visible_start: i32,
    visible_extent: i32,
    alignment: Option<f64>,
    orientation: BoxOrientation,
) -> Result<i32, TreeViewError> {
    if let Some(alignment) = alignment {
        // GTK evaluates the alignment expression in single precision before truncating.
        let destination = f64::from(
            start as f32
                - (i64::from(visible_extent) - i64::from(extent)) as f32 * alignment as f32,
        );
        let destination = if orientation == BoxOrientation::Vertical {
            destination.max(0.0)
        } else {
            destination
        };
        if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&destination) {
            return Err(TreeViewError::InvalidValue);
        }
        return Ok(destination.trunc() as i32);
    }
    let mut destination = i64::from(visible_start);
    if start < visible_start {
        destination = i64::from(start);
    }
    if i64::from(start) + i64::from(extent) > i64::from(visible_start) + i64::from(visible_extent) {
        destination = i64::from(start) + i64::from(extent) - i64::from(visible_extent);
    }
    i32::try_from(destination).map_err(|_| TreeViewError::InvalidValue)
}

fn narrow(value: i64) -> Result<i32, TreeViewError> {
    i32::try_from(value).map_err(|_| TreeViewError::InvalidValue)
}

fn whole_pixel(value: f64) -> Result<i32, TreeViewError> {
    let value = value.trunc();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
        return Err(TreeViewError::InvalidValue);
    }
    Ok(value as i32)
}

impl TreeView {
    /// Lays out rows of row_height below the header and columns at natural width; spare width is
    /// shared by expanding columns, else taken by the last column (GTK size_allocate_columns).
    pub fn allocate(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
        row_height: u32,
        header_height: u32,
    ) -> Result<TreeViewAllocation, TreeViewError> {
        if row_height == 0 || row_height > i32::MAX as u32 {
            return Err(TreeViewError::InvalidValue);
        }
        self.layout_rows(
            context,
            bounds,
            TreeRowHeights::Uniform(row_height),
            header_height,
        )
    }

    // Lays the frame out again: a measured frame validates its rows again first.
    fn layout_frame(&self, frame: &TreeViewFrame) -> Result<TreeViewAllocation, TreeViewError> {
        self.layout_rows(
            &frame.context,
            frame.bounds,
            frame.heights.clone(),
            frame.header_height,
        )
    }

    // The layout behind allocate: each row takes its own height (gtk_tree_view_get_row_height),
    // cells their GTK cell areas inside the row backgrounds (gtk_tree_view_bin_draw).
    fn layout_rows(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
        heights: TreeRowHeights,
        header_height: u32,
    ) -> Result<TreeViewAllocation, TreeViewError> {
        if header_height > i32::MAX as u32
            || bounds.width() > i32::MAX as u32
            || bounds.height() > i32::MAX as u32
        {
            return Err(TreeViewError::InvalidValue);
        }
        self.0.header_extent.set(header_height);
        if bounds.width() > 0 && bounds.height() > 0 {
            self.widget()
                .set_allocation_unchecked(GdkRectangle {
                    x: narrow(bounds.x())?,
                    y: narrow(bounds.y())?,
                    width: bounds.width() as i32,
                    height: bounds.height() as i32,
                })
                .map_err(service)?;
        }
        let rows = self.visible_rows()?;
        let validation = self.validate_rows(context, &rows)?;
        let (columns, mut widths) = (validation.columns, validation.widths);
        let row_heights = match &heights {
            TreeRowHeights::Uniform(height) => vec![*height; rows.len()],
            TreeRowHeights::Measured => validation
                .heights
                .into_iter()
                .map(|height| height.max(1))
                .collect(),
        };
        let row_height = match heights {
            TreeRowHeights::Uniform(height) => height,
            TreeRowHeights::Measured => row_heights.iter().copied().max().unwrap_or(1),
        };
        let expandable = columns.iter().filter(|column| column.get_expand()).count() as u32;
        let mut extra = bounds.width().saturating_sub(widths.iter().sum());
        let mut remaining = expandable;
        for (index, column) in columns.iter().enumerate() {
            if column.get_expand() {
                let addition = extra / remaining;
                widths[index] += addition;
                extra -= addition;
                remaining -= 1;
            }
        }
        // gtk_tree_view_size_allocate_columns gives the last column the spare width when no
        // column expands.
        if let (0, Some(last)) = (expandable, widths.last_mut()) {
            *last += extra;
        }
        let width: u32 = widths.iter().sum();
        let mut column_offset = 0_i64;
        for (column, width) in columns.iter().zip(&widths) {
            column
                .set_view_allocation(column_offset, *width)
                .map_err(service)?;
            column_offset += i64::from(*width);
        }
        let height = row_heights
            .iter()
            .try_fold(0_u32, |total, height| total.checked_add(*height))
            .filter(|total| *total <= i32::MAX as u32)
            .ok_or(TreeViewError::InvalidValue)?;
        let header = if self.get_headers_visible() {
            header_height.min(bounds.height())
        } else {
            0
        };
        let expander = self.get_expander_column();
        let separators = self.tree_separators()?;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let model = self.get_model();
        let mut cells = Vec::with_capacity(rows.len() * columns.len());
        let mut y = 0_i64;
        for ((iter, path), row_height) in rows.iter().zip(&row_heights) {
            let row_height = *row_height;
            let separator = model
                .as_ref()
                .is_some_and(|model| self.is_separator(model, iter));
            let mut x = 0_i64;
            for (column, width) in columns.iter().zip(&widths) {
                let background = PixelRect::new(x, y, *width, row_height).map_err(service)?;
                let expands = expander
                    .as_ref()
                    .is_some_and(|other| Self::same_column(other, column));
                let indentation = if expands {
                    self.expander_indentation(path.depth(), separators.expander)?
                } else {
                    0
                };
                let inset = separators.horizontal.unsigned_abs();
                let cell_width = width.saturating_sub(inset).saturating_sub(indentation);
                let cell_x = x
                    + i64::from(separators.horizontal / 2)
                    + if rtl { 0 } else { i64::from(indentation) };
                let (cell_y, cell_height) = if separator {
                    (y, row_height)
                } else {
                    (
                        y + i64::from(separators.vertical / 2),
                        row_height.saturating_sub(separators.vertical.unsigned_abs()),
                    )
                };
                let cell =
                    PixelRect::new(cell_x, cell_y, cell_width, cell_height).map_err(service)?;
                cells.push(TreeCellAllocation {
                    iter: *iter,
                    column: column.clone(),
                    background,
                    cell,
                });
                x += i64::from(*width);
            }
            y += i64::from(row_height);
        }
        let horizontal = self.get_hadjustment();
        let vertical = self.get_vadjustment();
        horizontal
            .configure(
                horizontal.get_value(),
                0.0,
                f64::from(width),
                1.0,
                f64::from(bounds.width()),
                f64::from(bounds.width()),
            )
            .map_err(service)?;
        vertical
            .configure(
                vertical.get_value(),
                0.0,
                f64::from(height),
                f64::from(row_height),
                f64::from(bounds.height() - header),
                f64::from(bounds.height() - header),
            )
            .map_err(service)?;
        self.cache_vertical_origin();
        let allocation = TreeViewAllocation {
            bounds,
            header_height: header,
            row_height,
            content_width: width,
            content_height: height,
            cells,
        };
        if header > 0 {
            self.allocate_headers(&columns, &widths, header)?;
        }
        self.0.state.borrow_mut().allocation = Some(allocation.clone());
        self.allocate_editor()?;
        *self.0.frame.borrow_mut() = Some(TreeViewFrame {
            context: context.clone(),
            bounds,
            heights,
            header_height,
        });
        self.sync_vertical_origin();
        if self.0.native_busy.get() {
            // The native operation in flight takes the allocation queued here afterwards.
            self.widget().queue_allocate().map_err(service)?;
        } else if let Err(error) = self.update_native_geometry(TreeNativeUpdate::Allocate) {
            let message = service(&error);
            self.remember_native_failure(error);
            return Err(message);
        }
        self.start_pending_editor()?;
        self.flush_pending_scroll()?;
        Ok(allocation)
    }

    // Rows measured for the layout: the first row alone in fixed-height mode, as GTK sizes
    // every row from it, else every visible row.
    fn measured_rows<'a>(
        &self,
        rows: &'a [(ColumnIter, TreePath)],
    ) -> &'a [(ColumnIter, TreePath)] {
        if self.get_fixed_height_mode() {
            &rows[..rows.len().min(1)]
        } else {
            rows
        }
    }

    fn measure_key(
        &self,
        context: &CellRenderContext,
        columns: &[TreeViewColumn],
        separators: &TreeSeparators,
    ) -> TreeMeasureKey {
        TreeMeasureKey {
            font: std::sync::Arc::as_ptr(&context.font) as *const u8 as usize,
            style: context.style,
            direction: context.direction,
            columns: columns.to_vec(),
            expander: self.get_expander_column(),
            separators: (
                separators.horizontal,
                separators.vertical,
                separators.expander,
            ),
            grid_lines: self.get_grid_lines(),
            fixed_height: self.get_fixed_height_mode(),
            indentation: self.get_level_indentation(),
            show_expanders: self.get_show_expanders(),
        }
    }

    // Every row becomes invalid: the next pass validates all of them again.
    fn invalidate_row_cache(&self) {
        let retired = std::mem::take(&mut self.0.state.borrow_mut().row_cache);
        drop(retired);
    }

    // A row whose data, children or expansion changed is validated again on the next pass.
    fn invalidate_row(&self, iter: &ColumnIter) {
        self.0.state.borrow_mut().row_cache.heights.remove(iter);
    }

    // gtk_tree_view_row_changed/has_child_toggled invalidate their node; a deleted row leaves
    // the cache; inserted rows have no height yet.
    fn invalidate_rows_for(&self, event: &crate::column_store::ColumnModelEvent) {
        match (event.kind, event.iter) {
            (ColumnSignalKind::RowChanged | ColumnSignalKind::RowHasChildToggled, Some(iter)) => {
                self.invalidate_row(&iter);
            }
            (ColumnSignalKind::RowDeleted, _) => {
                let Some(model) = self.get_model() else {
                    return;
                };
                let mut state = self.0.state.borrow_mut();
                state
                    .row_cache
                    .heights
                    .retain(|iter, _| model.iter_is_valid(iter));
            }
            _ => {}
        }
    }

    /// GTK validate_row of invalid rows only (row 0 in fixed-height mode); a changed key or a
    /// column that does not grow only validates every row again, as each layout did before.
    fn validate_rows(
        &self,
        context: &CellRenderContext,
        rows: &[(ColumnIter, TreePath)],
    ) -> Result<TreeRowValidation, TreeViewError> {
        let columns: Vec<_> = self
            .get_columns()
            .into_iter()
            .filter(TreeViewColumn::get_visible)
            .collect();
        let separators = self.tree_separators()?;
        let key = self.measure_key(context, &columns, &separators);
        let cacheable = columns
            .iter()
            .all(|column| column.get_sizing() == TreeColumnSizing::GrowOnly);
        let fresh = {
            let mut state = self.0.state.borrow_mut();
            let cache = &mut state.row_cache;
            let fresh = !cacheable || cache.key.as_ref() != Some(&key);
            if fresh {
                *cache = TreeRowCache {
                    key: Some(key),
                    heights: std::collections::BTreeMap::new(),
                    paddings: vec![separators.horizontal.unsigned_abs(); columns.len()],
                };
            }
            fresh
        };
        if fresh {
            for column in &columns {
                column.prepare_measurement_pass().map_err(service)?;
            }
        }
        let model = self.get_model();
        let pending: Vec<(ColumnIter, TreePath)> = {
            let state = self.0.state.borrow();
            self.measured_rows(rows)
                .iter()
                .filter(|(iter, _)| !state.row_cache.heights.contains_key(iter))
                .cloned()
                .collect()
        };
        if let Some(model) = model.as_ref().filter(|_| !columns.is_empty()) {
            self.validate_row_widths(context, model, &columns, &separators, &pending)?;
            self.validate_row_heights(context, model, &columns, &separators, &pending)?;
        }
        let paddings = self.0.state.borrow().row_cache.paddings.clone();
        let mut widths = Vec::with_capacity(columns.len());
        for (column, padding) in columns.iter().zip(paddings) {
            let measured = column
                .requested_width_padded(context, padding)
                .map_err(service)?;
            widths.push(measured.natural());
        }
        let heights = if columns.is_empty() || model.is_none() {
            vec![0; rows.len()]
        } else {
            let state = self.0.state.borrow();
            let cached = &state.row_cache.heights;
            let first = rows.first().and_then(|(iter, _)| cached.get(iter)).copied();
            let fixed = self.get_fixed_height_mode();
            rows.iter()
                .map(|(iter, _)| {
                    let own = if fixed {
                        first
                    } else {
                        cached.get(iter).copied()
                    };
                    own.unwrap_or_default()
                })
                .collect()
        };
        Ok(TreeRowValidation {
            columns,
            widths,
            heights,
        })
    }

    // The width half of validate_row: each column takes the row's cell widths, and the
    // expander column the depth padding the row pushes.
    fn validate_row_widths(
        &self,
        context: &CellRenderContext,
        model: &ColumnModel,
        columns: &[TreeViewColumn],
        separators: &TreeSeparators,
        pending: &[(ColumnIter, TreePath)],
    ) -> Result<(), TreeViewError> {
        let expander = self.get_expander_column();
        let horizontal = separators.horizontal.unsigned_abs();
        for (iter, path) in pending {
            let expanded = self.0.state.borrow().expanded.contains(iter);
            let has_child = model.iter_has_child(iter).map_err(service)?;
            for (index, column) in columns.iter().enumerate() {
                column
                    .cell_set_cell_data(model, iter, has_child, expanded)
                    .map_err(service)?;
                column.requested_width(context).map_err(service)?;
                if expander
                    .as_ref()
                    .is_some_and(|other| Self::same_column(other, column))
                {
                    let indentation =
                        self.expander_indentation(path.depth(), separators.expander)?;
                    let padding = horizontal.saturating_add(indentation);
                    let mut state = self.0.state.borrow_mut();
                    if let Some(slot) = state.row_cache.paddings.get_mut(index) {
                        *slot = (*slot).max(padding);
                    }
                }
            }
        }
        Ok(())
    }

    // The height half of validate_row, cached per row.
    fn validate_row_heights(
        &self,
        context: &CellRenderContext,
        model: &ColumnModel,
        columns: &[TreeViewColumn],
        separators: &TreeSeparators,
        pending: &[(ColumnIter, TreePath)],
    ) -> Result<(), TreeViewError> {
        let vertical = separators.vertical.unsigned_abs();
        let grid = if matches!(
            self.get_grid_lines(),
            TreeViewGridLines::Horizontal | TreeViewGridLines::Both
        ) {
            self.tree_style_integer(TREE_GRID_LINE_WIDTH_PROPERTY)?
                .unsigned_abs()
        } else {
            0
        };
        for (iter, _) in pending {
            let mut height = 0_u32;
            if self.is_separator(model, iter) {
                height = TREE_SEPARATOR_LINE_HEIGHT + 2 * TREE_FOCUS_PADDING;
            } else {
                let expanded = self.0.state.borrow().expanded.contains(iter);
                let has_child = model.iter_has_child(iter).map_err(service)?;
                for column in columns {
                    column
                        .cell_set_cell_data(model, iter, has_child, expanded)
                        .map_err(service)?;
                    let (_, cell) = column.cell_get_size(context).map_err(service)?;
                    height = height
                        .max(cell.saturating_add(vertical))
                        .max(separators.expander);
                }
            }
            let height = height.saturating_add(grid);
            let mut state = self.0.state.borrow_mut();
            state.row_cache.heights.insert(*iter, height);
        }
        Ok(())
    }

    // The separator style properties and gtk_tree_view_get_expander_size (expander-size plus
    // half the horizontal separator).
    fn tree_separators(&self) -> Result<TreeSeparators, TreeViewError> {
        let horizontal = self.tree_style_integer(TREE_HORIZONTAL_SEPARATOR_PROPERTY)?;
        let vertical = self.tree_style_integer(TREE_VERTICAL_SEPARATOR_PROPERTY)?;
        let expander = u32::try_from(self.get_expander_size()? + horizontal / 2)
            .map_err(|_| TreeViewError::InvalidValue)?;
        Ok(TreeSeparators {
            horizontal,
            vertical,
            expander,
        })
    }

    // Indentation of the expander column at a depth: (depth - 1) level indentations plus one
    // expander per level while expanders are drawn (a list model has no expander column).
    fn expander_indentation(&self, depth: usize, expander: u32) -> Result<u32, TreeViewError> {
        let depth = u32::try_from(depth.max(1)).map_err(|_| TreeViewError::InvalidValue)?;
        let mut indentation = (depth - 1).saturating_mul(self.get_level_indentation());
        if self.get_show_expanders() {
            indentation = indentation.saturating_add(depth.saturating_mul(expander));
        }
        Ok(indentation)
    }

    // The render context GTK cells measure with: the view's own style and inherited text
    // services, else the context of the last explicit layout.
    fn layout_context(&self) -> Result<CellRenderContext, TreeViewError> {
        match CellRenderContext::for_widget(&self.widget()) {
            Ok(context) => Ok(context),
            Err(error) => {
                let frame = self.0.frame.borrow();
                frame
                    .as_ref()
                    .map(|frame| frame.context.clone())
                    .ok_or_else(|| service(error))
            }
        }
    }

    /// gtk_tree_view_get_preferred_width/_height (minimum equals natural): the visible column
    /// widths summed, or the rows' height plus the effective header height.
    fn preferred_size(&self, axis: WidgetLayoutAxis) -> Result<u32, TreeViewError> {
        let header = self.refresh_header_measurement()?;
        let rows = self.visible_rows()?;
        let visible = self
            .get_columns()
            .into_iter()
            .any(|column| column.get_visible());
        let context = if visible {
            Some(self.layout_context()?)
        } else {
            None
        };
        let Some(context) = context else {
            return Ok(match axis {
                WidgetLayoutAxis::Horizontal => 0,
                WidgetLayoutAxis::Vertical => self.effective_header_height(),
            });
        };
        let validation = self.validate_rows(&context, &rows)?;
        let sum = |values: &[u32]| {
            values
                .iter()
                .try_fold(0_u32, |total, value| total.checked_add(*value))
                .ok_or(TreeViewError::InvalidValue)
        };
        match axis {
            WidgetLayoutAxis::Horizontal => sum(&validation.widths),
            WidgetLayoutAxis::Vertical => {
                let heights = validation.heights;
                let header = if self.get_headers_visible() {
                    header
                } else {
                    0
                };
                sum(&heights)?
                    .checked_add(header)
                    .ok_or(TreeViewError::InvalidValue)
            }
        }
    }

    /// gtk_tree_view_size_allocate with the measured row and header extents; false when nothing
    /// was laid out (no visible column and no render context to keep for drawing).
    fn allocate_for_widget(&self, allocation: GdkRectangle) -> Result<bool, TreeViewError> {
        let header = self.refresh_header_measurement()?;
        let context = match self.layout_context() {
            Ok(context) => context,
            Err(_) if !self.get_columns().iter().any(TreeViewColumn::get_visible) => {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let bounds = PixelRect::new(
            allocation.x.into(),
            allocation.y.into(),
            allocation.width.max(0).unsigned_abs(),
            allocation.height.max(0).unsigned_abs(),
        )
        .map_err(service)?;
        self.layout_rows(&context, bounds, TreeRowHeights::Measured, header)?;
        Ok(true)
    }

    fn allocate_headers(
        &self,
        columns: &[TreeViewColumn],
        widths: &[u32],
        header: u32,
    ) -> Result<(), TreeViewError> {
        // gtk_tree_view_column_allocate: buttons sit at their column offsets on the header
        // window, whatever the view's own position inside its parent window.
        let mut x = 0_i64;
        for (column, width) in columns.iter().zip(widths) {
            if *width > 0 {
                let rectangle = GdkRectangle {
                    x: narrow(x)?,
                    y: 0,
                    width: narrow(i64::from(*width))?,
                    height: narrow(i64::from(header))?,
                };
                column
                    .header()
                    .widget()
                    .set_allocation_unchecked(rectangle)
                    .map_err(service)?;
                column
                    .get_button()
                    .widget()
                    .set_allocation_unchecked(rectangle)
                    .map_err(service)?;
                column
                    .allocate_header_child(rectangle, -1)
                    .map_err(service)?;
            }
            x += i64::from(*width);
        }
        Ok(())
    }

    // gtk_tree_view_size_allocate child pass: the editor covers its bin-window cell area, grows
    // to its minimum size (right or RTL left, vertically centered), clamped into view.
    fn allocate_editor(&self) -> Result<(), TreeViewError> {
        let Some((iter, column, editor)) = self.0.editor.borrow().as_ref().map(|editing| {
            (
                editing.iter,
                editing.column.clone(),
                editing.editor.widget(),
            )
        }) else {
            return Ok(());
        };
        let Some(model) = self.get_model().filter(|model| model.iter_is_valid(&iter)) else {
            return Ok(());
        };
        let path = model.get_path(&iter).map_err(service)?;
        let mut rectangle = self.get_cell_area(Some(&path), Some(&column))?;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let width = editor.get_preferred_width().map_err(service)?.minimum;
        if width > rectangle.width {
            if rtl {
                rectangle.x -= width - rectangle.width;
            }
            rectangle.width = width;
        }
        let height = editor.get_preferred_height().map_err(service)?.minimum;
        if height > rectangle.height {
            rectangle.y -= (height - rectangle.height) / 2;
            rectangle.height = height;
        }
        let allocation = self.widget().allocation();
        let min_x = tree_native_coordinate(self.get_hadjustment().get_value()).map_err(service)?;
        let max_x = min_x + allocation.width - rectangle.width;
        let header = narrow(i64::from(self.effective_header_height()))?;
        let max_y = allocation.height - header - rectangle.height;
        rectangle.x = if rtl {
            rectangle.x.max(min_x).min(max_x)
        } else {
            rectangle.x.min(max_x).max(min_x)
        };
        rectangle.y = rectangle.y.min(max_y).max(0);
        editor.set_allocation(rectangle).map_err(service)
    }

    pub fn allocation(&self) -> Result<TreeViewAllocation, TreeViewError> {
        self.0
            .state
            .borrow()
            .allocation
            .clone()
            .ok_or(TreeViewError::MissingAllocation)
    }

    fn effective_header_height(&self) -> u32 {
        if self.get_headers_visible() {
            self.0.header_extent.get()
        } else {
            0
        }
    }

    /// Measures the tallest header button minimum height and uses it as the header extent.
    pub fn refresh_header_measurement(&self) -> Result<u32, TreeViewError> {
        let mut extent = 0;
        for column in self.get_columns() {
            let (minimum, _) = column
                .get_button()
                .widget()
                .get_preferred_size()
                .map_err(service)?;
            let height = u32::try_from(minimum.height).map_err(|_| TreeViewError::InvalidValue)?;
            extent = extent.max(height);
        }
        self.0.header_extent.set(extent);
        Ok(extent)
    }

    /// The failure of the last widget request (header or row measurement), if any.
    pub fn take_measurement_error(&self) -> Option<TreeViewError> {
        self.0.measurement_error.borrow_mut().take()
    }

    // GTK applies the floating horizontal adjustment before integer conversion;
    // tree/bin X coordinates coincide, while widget X includes that translation.
    fn horizontal_scroll_coordinate(
        &self,
        coordinate: i64,
        subtract: bool,
    ) -> Result<i64, TreeViewError> {
        let coordinate = f64::from(narrow(coordinate)?);
        let adjustment = self.get_hadjustment().get_value();
        let shifted = if subtract {
            coordinate - adjustment
        } else {
            coordinate + adjustment
        };
        whole_pixel(shifted).map(i64::from)
    }

    fn vertical_scroll_coordinate(&self) -> Result<i64, TreeViewError> {
        self.0
            .vertical_origin
            .get()
            .map(i64::from)
            .ok_or(TreeViewError::InvalidValue)
    }

    fn tree_to_widget_for(
        &self,
        allocation: &TreeViewAllocation,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((
            self.horizontal_scroll_coordinate(x, true)?,
            y - self.vertical_scroll_coordinate()? + i64::from(allocation.header_height),
        ))
    }

    pub fn convert_tree_to_widget_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((
            self.horizontal_scroll_coordinate(x, true)?,
            y - self.vertical_scroll_coordinate()? + i64::from(self.effective_header_height()),
        ))
    }

    pub fn convert_widget_to_tree_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        let (x, y) = self.convert_widget_to_bin_window_coords(x, y)?;
        self.convert_bin_window_to_tree_coords(x, y)
    }

    pub fn convert_widget_to_bin_window_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((
            self.horizontal_scroll_coordinate(x, false)?,
            y - i64::from(self.effective_header_height()),
        ))
    }

    pub fn convert_bin_window_to_widget_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((
            self.horizontal_scroll_coordinate(x, true)?,
            y + i64::from(self.effective_header_height()),
        ))
    }

    pub fn convert_bin_window_to_tree_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((x, y + self.vertical_scroll_coordinate()?))
    }

    pub fn convert_tree_to_bin_window_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), TreeViewError> {
        Ok((x, y - self.vertical_scroll_coordinate()?))
    }

    pub fn get_visible_rect(&self) -> Result<GdkRectangle, TreeViewError> {
        let allocation = self.widget().allocation();
        Ok(GdkRectangle {
            x: whole_pixel(self.get_hadjustment().get_value())?,
            y: whole_pixel(self.get_vadjustment().get_value())?,
            width: allocation.width,
            height: allocation.height - narrow(i64::from(self.effective_header_height()))?,
        })
    }

    fn visible_pixel_rect(&self) -> Result<PixelRect, TreeViewError> {
        let rectangle = self.get_visible_rect()?;
        PixelRect::new(
            i64::from(rectangle.x),
            i64::from(rectangle.y),
            rectangle.width.max(0) as u32,
            rectangle.height.max(0) as u32,
        )
        .map_err(service)
    }

    // Finds the row under a tree y coordinate and the offset within that row.
    fn row_at_tree_y(
        &self,
        allocation: &TreeViewAllocation,
        y: i64,
    ) -> Result<Option<(ColumnIter, i64)>, TreeViewError> {
        if y < 0 {
            return Ok(None);
        }
        if !allocation.cells.is_empty() {
            return Ok(allocation
                .cells
                .iter()
                .find(|cell| y >= cell.background.y() && y < cell.background.bottom())
                .map(|cell| (cell.iter, y - cell.background.y())));
        }
        let row_height = i64::from(allocation.row_height);
        Ok(self
            .visible_rows()?
            .get((y / row_height) as usize)
            .map(|(iter, _)| (*iter, y % row_height)))
    }

    pub fn get_visible_range(&self) -> Result<Option<(TreePath, TreePath)>, TreeViewError> {
        let Some(model) = self.get_model() else {
            return Ok(None);
        };
        if self.visible_rows()?.is_empty() {
            return Ok(None);
        }
        self.ensure_layout()?;
        let allocation = self.allocation()?;
        let first_y = self.vertical_scroll_coordinate()?;
        let page_size = self.get_vadjustment().get_page_size();
        let last_y = if f64::from(allocation.content_height) < page_size {
            i64::from(allocation.content_height) - 1
        } else {
            i64::from(whole_pixel(first_y as f64 + page_size - 1.0)?)
        };
        let (Some((first, _)), Some((last, _))) = (
            self.row_at_tree_y(&allocation, first_y)?,
            self.row_at_tree_y(&allocation, last_y)?,
        ) else {
            return Ok(None);
        };
        Ok(Some((
            model.get_path(&first).map_err(service)?,
            model.get_path(&last).map_err(service)?,
        )))
    }

    /// Returns the row path, column and cell-relative position at bin-window coordinates.
    pub fn get_path_at_pos(&self, x: i64, y: i64) -> Result<Option<TreePathHit>, TreeViewError> {
        if x < 0 || y < 0 || x as f64 > self.get_hadjustment().get_upper() {
            return Ok(None);
        }
        let Some(model) = self.get_model() else {
            return Ok(None);
        };
        if self.visible_rows()?.is_empty() || self.0.frame.borrow().is_none() {
            return Ok(None);
        }
        self.ensure_layout()?;
        let allocation = self.allocation()?;
        let mut columns = self.get_columns();
        if self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft {
            columns.reverse();
        }
        let mut remaining_x = x;
        let mut chosen = None;
        for column in columns.into_iter().filter(TreeViewColumn::get_visible) {
            let width = i64::from(column.get_width());
            chosen = Some((column, remaining_x));
            if remaining_x < width {
                break;
            }
            remaining_x -= width;
        }
        let Some((column, cell_x)) = chosen else {
            return Ok(None);
        };
        let tree_y = self.convert_bin_window_to_tree_coords(0, y)?.1;
        let Some((iter, cell_y)) = self.row_at_tree_y(&allocation, tree_y)? else {
            return Ok(None);
        };
        Ok(Some((
            model.get_path(&iter).map_err(service)?,
            column,
            cell_x,
            cell_y,
        )))
    }

    /// True when the bin-window position hits neither an expander arrow nor a renderer's
    /// aligned area; a row hit also returns get_path_at_pos's path, column and cell offsets.
    pub fn is_blank_at_pos(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(bool, Option<TreePathHit>), TreeViewError> {
        let Some(hit) = self.get_path_at_pos(x, y)? else {
            return Ok((true, None));
        };
        let blank = self.is_blank_at_hit(&hit, x, y)?;
        Ok((blank, Some(hit)))
    }

    // Drawing and input share the same column-relative slot. The full row
    // height is clickable, even when the triangle itself is small.
    fn expander_slot(
        &self,
        depth: usize,
        width: u32,
    ) -> Result<std::ops::Range<i64>, TreeViewError> {
        let extent = i64::from(self.tree_separators()?.expander);
        let indent = match self
            .widget()
            .style_get_property(TREE_INDENT_EXPANDERS_PROPERTY)
            .map_err(service)?
        {
            crate::style_values::StyleValue::Bool(indent) => indent,
            _ => return Err(TreeViewError::InvalidValue),
        };
        let level = depth.saturating_sub(1) as i64;
        let offset =
            level * (i64::from(self.get_level_indentation()) + if indent { extent } else { 0 });
        let width = i64::from(width);
        let start = if self.widget().direction() == WidgetLayoutDirection::RightToLeft {
            width - offset - extent
        } else {
            offset
        };
        Ok(start.max(0)..(start + extent).min(width))
    }

    fn expander_hit(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
        x: i64,
    ) -> Result<bool, TreeViewError> {
        if !self.get_show_expanders()
            || !self
                .get_expander_column()
                .is_some_and(|c| Self::same_column(&c, column))
        {
            return Ok(false);
        }
        let area = self.column_background_area(column)?;
        Ok(self
            .expander_slot(path.depth(), area.width())?
            .contains(&(x - area.x())))
    }

    fn is_blank_at_hit(&self, hit: &TreePathHit, x: i64, y: i64) -> Result<bool, TreeViewError> {
        let (path, column) = (&hit.0, &hit.1);
        let (model, iter) = self.resolve(path)?;
        let children = model.iter_has_child(&iter).map_err(service)?;
        let row = self.get_background_area(Some(path), Some(column))?;
        if children && self.expander_hit(path, column, x)? {
            return Ok(false);
        }
        let context = self
            .0
            .frame
            .borrow()
            .as_ref()
            .map(|frame| frame.context.clone())
            .ok_or(TreeViewError::MissingAllocation)?;
        let expanded = self.0.state.borrow().expanded.contains(&iter);
        column
            .cell_set_cell_data(&model, &iter, children, expanded)
            .map_err(service)?;
        let cell = self.get_cell_area(Some(path), Some(column))?;
        column
            .is_blank_at_position(&context, cell, row, x, y)
            .map_err(service)
    }

    pub(crate) fn column_background_area(
        &self,
        column: &TreeViewColumn,
    ) -> Result<PixelRect, TreeViewError> {
        let mut columns = self.get_columns();
        if self.widget().direction() == crate::widget_layout::WidgetLayoutDirection::RightToLeft {
            columns.reverse();
        }
        let mut x = 0_i64;
        for current in columns {
            let width = if current.get_visible() {
                current.get_width().max(0) as u32
            } else {
                0
            };
            if Self::same_column(&current, column) {
                return PixelRect::new(x, 0, width, 0).map_err(service);
            }
            x += i64::from(width);
        }
        Err(TreeViewError::InvalidValue)
    }

    // Signed rectangles retain spacing and undersized allocation results; the last frame
    // supplies row and column geometry.
    pub fn get_cell_area(
        &self,
        path: Option<&TreePath>,
        column: Option<&TreeViewColumn>,
    ) -> Result<GdkRectangle, TreeViewError> {
        self.ensure_layout()?;
        let allocation = self.allocation()?;
        let model = self.get_model();
        let horizontal = self.tree_style_integer(TREE_HORIZONTAL_SEPARATOR_PROPERTY)?;
        let vertical = self.tree_style_integer(TREE_VERTICAL_SEPARATOR_PROPERTY)?;
        let expander = self.get_expander_size()? + horizontal / 2;
        let mut area = GdkRectangle::default();
        if let Some(column) = column {
            if !self.owns_column(column) {
                return Err(TreeViewError::InvalidValue);
            }
            area.x = column.get_x_offset() + horizontal / 2;
            area.width = column.get_width() - horizontal;
        }
        let (Some(path), Some(model)) = (path, model.as_ref()) else {
            return Ok(area);
        };
        let Some((iter, row_y, row_height)) = self.row_extent(&allocation, model, path)? else {
            return Ok(area);
        };
        let (_, y) = self.convert_tree_to_bin_window_coords(0, row_y)?;
        let row_height = narrow(i64::from(row_height))?;
        let separator = self.is_separator(model, &iter);
        area.y = narrow(y + i64::from(if separator { 0 } else { vertical / 2 }))?;
        area.height = if separator {
            row_height
        } else {
            row_height.max(expander) - vertical
        };
        let is_expander = column.is_some_and(|column| {
            self.get_expander_column()
                .is_some_and(|current| Self::same_column(column, &current))
        });
        if is_expander {
            let depth = path.depth() as i64;
            let mut indent = (depth - 1) * i64::from(self.get_level_indentation());
            if self.get_show_expanders()
                && model.get_flags() & crate::column_store::COLUMN_MODEL_LIST_ONLY == 0
            {
                indent += depth * i64::from(expander);
            }
            if self.widget().direction() != crate::widget_layout::WidgetLayoutDirection::RightToLeft
            {
                area.x = narrow(i64::from(area.x) + indent)?;
            }
            area.width = narrow((i64::from(area.width) - indent).max(0))?;
        }
        Ok(area)
    }

    // Tree y and height of a visible row, from its allocated cells or the uniform row height.
    fn row_extent(
        &self,
        allocation: &TreeViewAllocation,
        model: &ColumnModel,
        path: &TreePath,
    ) -> Result<Option<(ColumnIter, i64, u32)>, TreeViewError> {
        let mut iter = ColumnIter::invalid();
        if !model.get_iter(&mut iter, path).map_err(service)? {
            return Ok(None);
        }
        let rows = self.visible_rows()?;
        let Some(index) = rows.iter().position(|(row, _)| *row == iter) else {
            return Ok(None);
        };
        let fallback_y = index as i64 * i64::from(allocation.row_height);
        let (y, height) = allocation
            .cells
            .iter()
            .find(|cell| cell.iter == iter)
            .map_or((fallback_y, allocation.row_height), |cell| {
                (cell.background.y(), cell.background.height())
            });
        Ok(Some((iter, y, height)))
    }

    pub fn get_background_area(
        &self,
        path: Option<&TreePath>,
        column: Option<&TreeViewColumn>,
    ) -> Result<GdkRectangle, TreeViewError> {
        let mut rectangle = GdkRectangle::default();
        // A path naming no visible row leaves the whole rectangle zero, column part included.
        if let Some(path) = path {
            let Some(model) = self.get_model() else {
                return Ok(rectangle);
            };
            let allocation = self.allocation()?;
            let Some((_, y, height)) = self.row_extent(&allocation, &model, path)? else {
                return Ok(rectangle);
            };
            rectangle.y = narrow(self.convert_tree_to_bin_window_coords(0, y)?.1)?;
            rectangle.height = narrow(i64::from(height))?;
        }
        if let Some(column) = column {
            let background = self.column_background_area(column)?;
            rectangle.x = narrow(background.x())?;
            rectangle.width = narrow(i64::from(background.width()))?;
        }
        Ok(rectangle)
    }

    /// Animates the adjustments toward a tree position; -1 leaves that axis unchanged.
    pub fn scroll_to_point(&self, x: i32, y: i32) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if !self.widget().get_realized() {
            return Err(TreeViewError::Unsupported);
        }
        if x != -1 {
            self.get_hadjustment()
                .animate_to_value(f64::from(x))
                .map_err(service)?;
        }
        if y != -1 {
            self.get_vadjustment()
                .animate_to_value(f64::from(y))
                .map_err(service)?;
        }
        Ok(())
    }

    /// Scrolls a row and/or column into view, optionally aligned (0 = start, 1 = end). Before
    /// the view is realized and allocated the request waits for the next allocation.
    pub fn scroll_to_cell(
        &self,
        path: Option<&TreePath>,
        column: Option<&TreeViewColumn>,
        alignment: Option<(f64, f64)>,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        if path.is_none() && column.is_none() {
            return Err(TreeViewError::InvalidValue);
        }
        if alignment.is_some_and(|(row, column)| {
            !(0.0..=1.0).contains(&row) || !(0.0..=1.0).contains(&column)
        }) {
            return Err(TreeViewError::InvalidValue);
        }
        if column.is_some_and(|column| !self.owns_column(column)) {
            return Err(TreeViewError::ForeignColumn);
        }
        let row = path
            .map(|path| self.resolve(path).map(|(_, row)| row))
            .transpose()?;
        let request = TreePendingScroll {
            model,
            row,
            column: column.cloned(),
            alignment,
        };
        let ready = self.widget().is_visible()
            && self.widget().get_realized()
            && !self.widget().needs_allocate()
            && self.allocation().is_ok();
        if !ready {
            *self.0.pending_scroll.borrow_mut() = Some(request);
            return self.widget().queue_allocate().map_err(service);
        }
        self.0.pending_scroll.take();
        self.apply_scroll_cell(&request, false)
    }

    pub fn has_pending_scroll(&self) -> bool {
        self.0.pending_scroll.borrow().is_some()
    }

    fn flush_pending_scroll(&self) -> Result<(), TreeViewError> {
        if !self.widget().is_visible() || !self.widget().get_realized() {
            return Ok(());
        }
        let Ok(allocation) = self.allocation() else {
            return Ok(());
        };
        if allocation.bounds.height() <= allocation.header_height {
            return Ok(());
        }
        let Some(request) = self.0.pending_scroll.take() else {
            return Ok(());
        };
        if !self
            .get_model()
            .is_some_and(|model| model.same_model(&request.model))
        {
            return Ok(());
        }
        self.apply_scroll_cell(&request, true)
    }

    // Immediate requests follow gtk_tree_view_scroll_to_cell; deferred ones place the row as
    // validate_visible_area does and set the vertical value without animation.
    fn apply_scroll_cell(
        &self,
        request: &TreePendingScroll,
        deferred: bool,
    ) -> Result<(), TreeViewError> {
        let row = request.row.filter(|row| request.model.iter_is_valid(row));
        let path = row
            .map(|row| request.model.get_path(&row).map_err(service))
            .transpose()?;
        let column = request
            .column
            .as_ref()
            .filter(|column| self.owns_column(column));
        if path.is_none() && column.is_none() {
            return Ok(());
        }
        let rectangle = self.get_background_area(path.as_ref(), column)?;
        let visible = self.get_visible_rect()?;
        let horizontal = if column.is_some() {
            scroll_cell_axis_destination(
                rectangle.x,
                rectangle.width,
                visible.x,
                visible.width,
                request.alignment.map(|(_, column)| column),
                BoxOrientation::Horizontal,
            )?
        } else {
            visible.x
        };
        if deferred {
            if column.is_some() {
                self.get_hadjustment()
                    .animate_to_value(f64::from(horizontal))
                    .map_err(service)?;
            }
            if path.is_some() {
                let (_, start) =
                    self.convert_bin_window_to_tree_coords(0, i64::from(rectangle.y))?;
                let above = self.deferred_area_above(
                    start,
                    i64::from(rectangle.height),
                    i64::from(visible.height),
                    request.alignment.map(|(row, _)| row),
                );
                self.get_vadjustment()
                    .set_value((start - above) as f64)
                    .map_err(service)?;
            }
            return Ok(());
        }
        let vertical = if path.is_some() {
            let (_, start) = self.convert_bin_window_to_tree_coords(0, i64::from(rectangle.y))?;
            scroll_cell_axis_destination(
                narrow(start)?,
                rectangle.height,
                visible.y,
                visible.height,
                request.alignment.map(|(row, _)| row),
                BoxOrientation::Vertical,
            )?
        } else {
            visible.y
        };
        self.scroll_to_point(horizontal, vertical)
    }

    // validate_visible_area's space above a deferred target: aligned rows split the spare height,
    // visible rows keep their place, first/last-page rows stay there, others go to the top.
    fn deferred_area_above(
        &self,
        start: i64,
        height: i64,
        total: i64,
        alignment: Option<f64>,
    ) -> i64 {
        if let Some(alignment) = alignment {
            return (((total - height) as f32 * alignment as f32) as i64).max(0);
        }
        let vertical = self.get_vadjustment();
        let value = vertical.get_value() as i64;
        let page = vertical.get_page_size() as i64;
        let upper = vertical.get_upper() as i64;
        if start >= value && start + height <= value + page {
            start - value
        } else if start >= 0 && start + height <= page {
            start
        } else if start >= upper - page {
            let above = start - (upper - page);
            if page - above - height < 0 {
                page - height
            } else {
                above
            }
        } else {
            0
        }
    }

    /// Paints visible cells clipped below the header, then grid and tree lines, drag feedback
    /// and the active cell editor.
    pub fn render(&self, context: &CellRenderContext) -> Result<CellPaint, TreeViewError> {
        let allocation = self.allocation()?;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let mut paint = CellPaint::default();
        let visible = self.visible_pixel_rect()?;
        let clip = crate::vector_render::VectorClipRect::from_rect(
            PixelRect::new(
                allocation.bounds.x(),
                allocation.bounds.y() + i64::from(allocation.header_height),
                allocation.bounds.width(),
                allocation.bounds.height() - allocation.header_height,
            )
            .map_err(service)?,
        )
        .map_err(service)?;
        let to_widget = |x: i64, y: i64, width: u32, height: u32| {
            let (x, y) = self.convert_tree_to_widget_coords(x, y)?;
            PixelRect::new(
                x + allocation.bounds.x(),
                y + allocation.bounds.y(),
                width,
                height,
            )
            .map_err(service)
        };
        for cell in &allocation.cells {
            if cell.background.intersection(visible).is_none() {
                continue;
            }
            // Separator rows draw one horizontal line through the middle of each cell area.
            if self.is_separator(&model, &cell.iter) {
                let area = to_widget(
                    cell.cell.x(),
                    cell.cell.y(),
                    cell.cell.width(),
                    cell.cell.height(),
                )?;
                if area.width() > 0 && area.height() > 0 {
                    let middle = area.y() + i64::from(area.height() / 2);
                    let line =
                        PixelRect::new(area.x(), middle, area.width(), 1).map_err(service)?;
                    append_tree_rectangle(
                        &mut paint,
                        line,
                        context.style.normal.border,
                        context,
                        clip,
                    )?;
                }
                continue;
            }
            let expanded = self.0.state.borrow().expanded.contains(&cell.iter);
            let has_child = model.iter_has_child(&cell.iter).map_err(service)?;
            cell.column
                .cell_set_cell_data(&model, &cell.iter, has_child, expanded)
                .map_err(service)?;
            let rect = to_widget(
                cell.cell.x(),
                cell.cell.y(),
                cell.cell.width(),
                cell.cell.height(),
            )?;
            let background = to_widget(
                cell.background.x(),
                cell.background.y(),
                cell.background.width(),
                cell.background.height(),
            )?;
            cell.column
                .allocate_cells(context, rect, background)
                .map_err(service)?;
            let mut flags = CellRendererFlags::default();
            if self.get_selection().iter_is_selected(&cell.iter) {
                flags = flags.union(CellRendererFlags::SELECTED);
                let palette = if context.widget.is_effectively_sensitive() {
                    context.style.active
                } else {
                    context.style.active_disabled
                };
                append_tree_rectangle(&mut paint, background, palette.background, context, clip)?;
            }
            let cursor = self.0.state.borrow().cursor == Some(cell.iter);
            if cursor {
                flags = flags.union(CellRendererFlags::FOCUSED);
            }
            let draw_focus = cursor
                && self.0.state.borrow().draw_keyfocus
                && self.widget().has_visible_focus().map_err(service)?
                && self
                    .0
                    .state
                    .borrow()
                    .focus_column
                    .as_ref()
                    .is_some_and(|column| Self::same_column(column, &cell.column));
            let rendered = cell
                .column
                .render_with_focus(context, flags, draw_focus)
                .map_err(service)?;
            paint
                .clipped_fills
                .extend(rendered.clipped_fills.into_iter().map(|mut fill| {
                    fill.clip = Some(fill.clip.map_or(clip, |old| old.intersection(clip)));
                    fill
                }));
        }
        self.paint_lines(&mut paint, &allocation, &model, visible, context, clip)?;
        self.paint_drag_feedback(&mut paint, &allocation, context, clip)?;
        self.paint_rubber_band(&mut paint, &allocation, context, clip)?;
        self.paint_column_drag(&mut paint, &allocation, context)?;
        self.paint_editor(&mut paint, &allocation, context, clip)?;
        Ok(paint)
    }

    fn paint_lines(
        &self,
        paint: &mut CellPaint,
        allocation: &TreeViewAllocation,
        model: &ColumnModel,
        visible: PixelRect,
        context: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), TreeViewError> {
        let grid = self.get_grid_lines();
        let horizontal = matches!(
            grid,
            TreeViewGridLines::Horizontal | TreeViewGridLines::Both
        );
        let vertical = matches!(grid, TreeViewGridLines::Vertical | TreeViewGridLines::Both);
        let expander = self.get_expander_column();
        let color = context.style.normal.border;
        for cell in &allocation.cells {
            if cell.background.intersection(visible).is_none() {
                continue;
            }
            let (x, y) =
                self.convert_tree_to_widget_coords(cell.background.x(), cell.background.y())?;
            let x = x + allocation.bounds.x();
            let y = y + allocation.bounds.y();
            let (width, height) = (cell.background.width(), cell.background.height());
            let mut lines = Vec::new();
            if horizontal && height > 0 {
                lines.push(PixelRect::new(x, y + i64::from(height) - 1, width, 1));
            }
            if vertical && width > 0 {
                lines.push(PixelRect::new(x + i64::from(width) - 1, y, 1, height));
            }
            if self.get_show_expanders()
                && expander
                    .as_ref()
                    .is_some_and(|column| Self::same_column(column, &cell.column))
                && !self.is_separator(model, &cell.iter)
            {
                let row = PixelRect::new(x, y, width, height).map_err(service)?;
                self.paint_branch(paint, model, &cell.iter, row, context, clip)?;
            }
            for line in lines {
                append_tree_rectangle(paint, line.map_err(service)?, color, context, clip)?;
            }
        }
        Ok(())
    }

    fn paint_branch(
        &self,
        paint: &mut CellPaint,
        model: &ColumnModel,
        iter: &ColumnIter,
        row: PixelRect,
        context: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), TreeViewError> {
        let depth = model.get_path(iter).map_err(service)?.depth();
        let children = model.iter_has_child(iter).map_err(service)?;
        let expanded = children && self.0.state.borrow().expanded.contains(iter);
        let rtl = context.direction == WidgetLayoutDirection::RightToLeft;
        let slot = self.expander_slot(depth, row.width())?;
        if slot.is_empty() || row.is_empty() {
            return Ok(());
        }
        let clip = clip
            .intersection(crate::vector_render::VectorClipRect::from_rect(row).map_err(service)?);
        let size = i64::from(self.get_expander_size()?)
            .min(slot.end - slot.start)
            .min(i64::from(row.height()));
        let x = row.x() + (slot.start + slot.end) / 2;
        let y = row.y() + i64::from(row.height() / 2);
        let palette = match (
            context.widget.is_effectively_sensitive(),
            self.get_selection().iter_is_selected(iter),
        ) {
            (true, false) => context.style.normal,
            (true, true) => context.style.active,
            (false, false) => context.style.disabled,
            (false, true) => context.style.active_disabled,
        };
        if children && size > 0 {
            let bounds = PixelRect::new(x - size / 2, y - size / 2, size as u32, size as u32)
                .map_err(service)?;
            let arrow = crate::widget_paint::directional_arrow_fill(
                bounds,
                if expanded {
                    BoxOrientation::Vertical
                } else {
                    BoxOrientation::Horizontal
                },
                !expanded && rtl,
                palette.text,
                context.flatten,
            )
            .map_err(service)?;
            paint.clipped_fills.push(arrow.with_clip(clip).into());
        }
        if !self.get_enable_tree_lines() || (depth == 1 && !expanded) {
            return Ok(());
        }
        let style = TreeLineStyle::from_widget(
            &self.widget(),
            TREE_LINE_WIDTH_PROPERTY,
            TREE_LINE_PATTERN_PROPERTY,
        )?;
        let text = palette.text;
        let color =
            crate::color::ProfiledColor::new(text.channels(), text.alpha() * 0.32, text.profile())
                .map_err(service)?;
        let mut line = |x1: i64, y1: i64, x2: i64, y2: i64| -> Result<(), TreeViewError> {
            for rect in style.dash_rectangles((x1 as f64, y1 as f64), (x2 as f64, y2 as f64)) {
                append_tree_fraction(paint, rect, color, context, clip)?;
            }
            Ok(())
        };
        // Carry the stem from below the open arrow to the first child.
        let gap = (size + 3) / 4 + 2;
        if expanded && y + gap < row.bottom() {
            line(x, y + gap, x, row.bottom())?;
        }
        let mut child = *iter;
        for level in (1..depth).rev() {
            let parent = self.expander_slot(level, row.width())?;
            let stem = row.x() + (parent.start + parent.end) / 2;
            let mut sibling = child;
            let continues = model.iter_next(&mut sibling).map_err(service)?;
            if level == depth - 1 {
                let end = if !children {
                    x
                } else if rtl {
                    x + gap
                } else {
                    x - gap
                };
                line(stem, y, end, y)?;
                line(
                    stem,
                    row.y(),
                    stem,
                    if continues { row.bottom() } else { y },
                )?;
            } else if continues {
                line(stem, row.y(), stem, row.bottom())?;
            }
            if level > 1 {
                let mut ancestor = ColumnIter::invalid();
                if !model.iter_parent(&mut ancestor, &child).map_err(service)? {
                    break;
                }
                child = ancestor;
            }
        }
        Ok(())
    }

    fn paint_editor(
        &self,
        paint: &mut CellPaint,
        allocation: &TreeViewAllocation,
        context: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), TreeViewError> {
        let editing = self
            .0
            .editor
            .borrow()
            .as_ref()
            .map(|editing| (editing.iter, editing.column.clone(), editing.editor.clone()));
        let Some((iter, column, editor)) = editing else {
            return Ok(());
        };
        let Some(cell) = allocation
            .cells
            .iter()
            .find(|cell| cell.iter == iter && Self::same_column(&cell.column, &column))
        else {
            return Ok(());
        };
        let (x, y) = self.tree_to_widget_for(allocation, cell.cell.x(), cell.cell.y())?;
        let rectangle = PixelRect::new(
            x + allocation.bounds.x(),
            y + allocation.bounds.y(),
            cell.cell.width(),
            cell.cell.height(),
        )
        .map_err(service)?;
        let image = crate::widget_paint::WidgetPaintSnapshot::capture_entry_with_context(
            &editor.entry(),
            rectangle,
            true,
            context.direction,
        )
        .map_err(service)?
        .paint_entry(
            context.font.clone(),
            context.style,
            context.flatten,
            context.style.disabled.text,
        )
        .map_err(service)?;
        let clips = image.clips();
        for (index, fill) in image.fills().iter().enumerate() {
            let own_clip = clips
                .and_then(|clips| clips[index])
                .map_or(clip, |own| own.intersection(clip));
            paint
                .clipped_fills
                .push((fill.clone().with_clip(own_clip)).into());
        }
        Ok(())
    }

    pub(crate) fn invalidate_column_layout(
        &self,
        column: &TreeViewColumn,
    ) -> Result<(), TreeViewError> {
        if !self.owns_column(column) {
            return Err(TreeViewError::ForeignColumn);
        }
        self.0.state.borrow_mut().allocation = None;
        self.invalidate_row_cache();
        self.widget().queue_resize().map_err(service)?;
        self.widget().queue_draw().map_err(service)
    }

    /// Marks every non-autosize column's cell sizes dirty and queues a new layout.
    pub fn columns_autosize(&self) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        let mut dirty = None;
        for column in self.get_columns() {
            if column.get_sizing() != TreeColumnSizing::Autosize {
                column.mark_cell_sizes_dirty().map_err(service)?;
                dirty.get_or_insert(column);
            }
        }
        match dirty {
            Some(column) => self.invalidate_column_layout(&column),
            None => Ok(()),
        }
    }
}

// The row icon has a one-pixel frame; its device offset places the hotspot two pixels in.
const TREE_DRAG_ICON_BORDER: u32 = 1;
pub const TREE_DRAG_ICON_DEVICE_OFFSET: i32 = 2;

fn append_tree_fraction(
    paint: &mut CellPaint,
    [x, y, width, height]: [f64; 4],
    color: crate::color::ProfiledColor,
    context: &CellRenderContext,
    clip: crate::vector_render::VectorClipRect,
) -> Result<(), TreeViewError> {
    use crate::vector_path::{PathBuilder, PathCommand, PathPoint};
    let mut path = PathBuilder::new();
    let corners = [
        (x, y),
        (x + width, y),
        (x + width, y + height),
        (x, y + height),
    ];
    for (index, (px, py)) in corners.into_iter().enumerate() {
        let point = PathPoint::new(px, py).map_err(service)?;
        path.push(if index == 0 {
            PathCommand::Move(point)
        } else {
            PathCommand::Line(point)
        })
        .map_err(service)?;
    }
    path.push(PathCommand::Close).map_err(service)?;
    let fill = crate::vector_render::VectorFill {
        path: std::sync::Arc::new(path.snapshot().flatten(context.flatten).map_err(service)?),
        color,
        rule: crate::vector_path::PathFillRule::NonZero,
    };
    paint.clipped_fills.push(fill.with_clip(clip).into());
    Ok(())
}

fn append_tree_rectangle(
    paint: &mut CellPaint,
    rectangle: PixelRect,
    color: crate::color::ProfiledColor,
    context: &CellRenderContext,
    clip: crate::vector_render::VectorClipRect,
) -> Result<(), TreeViewError> {
    if rectangle.is_empty() {
        return Ok(());
    }
    let fill = crate::widget_paint::rectangle_fill(rectangle, color, context.flatten)
        .map_err(service)?
        .with_clip(clip);
    paint.clipped_fills.push(fill.into());
    Ok(())
}

// A pressed or active rubber band: press and current points in tree coordinates, the last
// pointer in widget coordinates, modifier intents and the covered rows in display order.
struct TreeRubberBand {
    press: (i64, i64),
    pointer: (i64, i64),
    current: (i64, i64),
    active: bool,
    modify: bool,
    extend: bool,
    covered: Vec<ColumnIter>,
    node: Option<crate::style_context::StyleContext>,
}

// Tree or grid line stroke: width and cairo dashes from the style pattern; the first byte is the
// on length and, when nonzero, the second the off length; a zero first byte strokes solid.
struct TreeLineStyle {
    width: f64,
    dashes: Option<(f64, f64)>,
}

impl TreeLineStyle {
    fn from_widget(
        widget: &WidgetState,
        width_property: &str,
        pattern_property: &str,
    ) -> Result<Self, TreeViewError> {
        let width = match widget.style_get_property(width_property).map_err(service)? {
            crate::style_values::StyleValue::Number(value) if value.is_finite() && value >= 0.0 => {
                value.trunc()
            }
            _ => return Err(TreeViewError::InvalidValue),
        };
        let pattern = match widget
            .style_get_property(pattern_property)
            .map_err(service)?
        {
            crate::style_values::StyleValue::Text(value) => value.into_bytes(),
            _ => return Err(TreeViewError::InvalidValue),
        };
        let on = f64::from(pattern.first().copied().unwrap_or(0));
        let off = f64::from(pattern.get(1).copied().unwrap_or(0));
        Ok(Self {
            width,
            dashes: (on > 0.0).then_some((on, off)),
        })
    }

    // Covered rectangles (x, y, width, height) of an axis-aligned stroke from start to finish
    // through pixel centers, with butt caps and the dash pattern starting at its offset.
    fn dash_rectangles(&self, start: (f64, f64), finish: (f64, f64)) -> Vec<[f64; 4]> {
        let (x1, y1) = (start.0 + TREE_LINE_CENTER, start.1 + TREE_LINE_CENTER);
        let (x2, y2) = (finish.0 + TREE_LINE_CENTER, finish.1 + TREE_LINE_CENTER);
        let length = (x2 - x1).abs() + (y2 - y1).abs();
        if length <= 0.0 || self.width <= 0.0 {
            return Vec::new();
        }
        let mut spans = Vec::new();
        match self.dashes {
            Some((on, off)) if off > 0.0 => {
                let period = on + off;
                let mut position = TREE_LINE_DASH_OFFSET % period;
                let mut travelled = 0.0;
                while travelled < length {
                    if position < on {
                        let stop = (travelled + on - position).min(length);
                        spans.push((travelled, stop));
                        travelled = stop;
                        position = on;
                    } else {
                        travelled += period - position;
                        position = 0.0;
                    }
                }
            }
            _ => spans.push((0.0, length)),
        }
        let half = self.width / 2.0;
        let horizontal = y1 == y2;
        let direction = if horizontal {
            (x2 - x1).signum()
        } else {
            (y2 - y1).signum()
        };
        spans
            .into_iter()
            .map(|(from, to)| {
                if horizontal {
                    let (a, b) = (x1 + direction * from, x1 + direction * to);
                    [a.min(b), y1 - half, (b - a).abs(), self.width]
                } else {
                    let (a, b) = (y1 + direction * from, y1 + direction * to);
                    [x1 - half, a.min(b), self.width, (b - a).abs()]
                }
            })
            .collect()
    }
}

// The main, bin and header windows, in creation order; dropping destroys them child-first.
// vertical holds the bin scroll origin last applied to the native windows.
struct TreeNativeWindows {
    vertical: Cell<Option<i32>>,
    windows: Vec<(crate::gdk_window::GdkWindow, crate::x11::X11Request)>,
}

impl Drop for TreeNativeWindows {
    fn drop(&mut self) {
        for (window, _) in self.windows.drain(..).rev() {
            let _ = window.destroy_queued();
        }
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum TreeNativeUpdate {
    Allocate,
    Adjustment,
    PrepareMap,
}

// Marks a native operation in progress; adjustment changes during one queue an allocation.
struct TreeNativeScope<'a>(&'a Cell<bool>);

impl Drop for TreeNativeScope<'_> {
    fn drop(&mut self) {
        self.0.set(false);
    }
}

fn tree_native_coordinate(value: f64) -> Result<i32, WidgetNativeError> {
    let value = value.trunc();
    if !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value) {
        return Err(crate::gdk_window::GdkWindowError::CoordinateRange.into());
    }
    Ok(value as i32)
}

impl TreeView {
    fn native_scope(&self) -> Result<TreeNativeScope<'_>, WidgetNativeError> {
        if self.0.native_busy.replace(true) {
            return Err(WidgetNativeError::StaleOperation);
        }
        Ok(TreeNativeScope(&self.0.native_busy))
    }

    // Where sync_native_geometry puts the window holding a child: the header window at the
    // horizontal scroll, the bin window there below the visible header; the raster stand-in.
    fn child_window_origin(
        &self,
        child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        let x = tree_native_coordinate(-self.get_hadjustment().get_value()).ok()?;
        let editor = self
            .get_edit_widget()
            .is_some_and(|editor| editor.widget().shares_state_with(child));
        let y = if editor || self.0.rows.widget().shares_state_with(child) {
            i32::try_from(self.effective_header_height()).ok()?
        } else if self.0.headers.widget().shares_state_with(child) {
            0
        } else {
            return Some(crate::widget::WidgetWindowOrigin::default());
        };
        Some(crate::widget::WidgetWindowOrigin { x, y })
    }

    fn native_window_set(
        &self,
    ) -> Result<[crate::gdk_window::GdkWindow; TREE_NATIVE_WINDOW_COUNT], WidgetNativeError> {
        let native = self.0.native_windows.borrow();
        let native = native
            .as_ref()
            .filter(|native| native.windows.len() == TREE_NATIVE_WINDOW_COUNT)
            .ok_or(WidgetNativeError::MissingWindow)?;
        Ok(std::array::from_fn(|index| native.windows[index].0.clone()))
    }

    fn set_native_vertical(&self, vertical: Option<i32>) {
        if let Some(native) = self.0.native_windows.borrow().as_ref() {
            native.vertical.set(vertical);
            self.0.vertical_origin.set(vertical);
        }
    }

    pub fn get_bin_window(&self) -> Option<crate::gdk_window::GdkWindow> {
        if !self.widget().get_realized() {
            return None;
        }
        self.0
            .native_windows
            .borrow()
            .as_ref()
            .and_then(|native| native.windows.get(TREE_NATIVE_BIN))
            .filter(|(window, _)| !window.is_destroyed())
            .map(|(window, _)| window.clone())
    }

    // Creates the main window over the allocation, the bin window below the header and the
    // header window, sharing the parent's visual.
    async fn create_native_windows(&self) -> Result<TreeNativeWindows, WidgetNativeError> {
        let widget = self.widget();
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let allocation = widget.allocation();
        if widget.get_visual().await? != parent.get_visual().await? {
            return Err(crate::gdk_window::GdkWindowError::UnsupportedVisual.into());
        }
        let input = widget.get_events();
        let bin_events = input.union(TREE_NATIVE_BIN_EVENTS);
        let header_events = input.union(TREE_NATIVE_HEADER_EVENTS);
        let main_events = crate::gdk_event::GdkEventMask::VISIBILITY_NOTIFY;
        let range = |value: u32| {
            i32::try_from(value).map_err(|_| crate::gdk_window::GdkWindowError::CoordinateRange)
        };
        let header = range(self.0.header_extent.get())?;
        let effective_header = range(self.effective_header_height())?;
        let content_width = self
            .0
            .state
            .borrow()
            .allocation
            .as_ref()
            .map_or(0, |frame| frame.content_width);
        let width = range(content_width)?.max(allocation.width).max(1);
        let mut staged = TreeNativeWindows {
            vertical: Cell::new(Some(tree_native_coordinate(
                self.get_vadjustment().get_value(),
            )?)),
            windows: Vec::with_capacity(TREE_NATIVE_WINDOW_COUNT),
        };
        let geometries = [
            (
                GdkRectangle {
                    width: allocation.width.max(1),
                    height: allocation.height.max(1),
                    ..allocation
                },
                main_events,
            ),
            (
                GdkRectangle {
                    x: 0,
                    y: effective_header,
                    width,
                    height: allocation.height.max(1),
                },
                bin_events,
            ),
            (
                GdkRectangle {
                    x: 0,
                    y: 0,
                    width,
                    height: header.max(1),
                },
                header_events,
            ),
        ];
        for (index, (geometry, events)) in geometries.into_iter().enumerate() {
            let native_parent = if index == TREE_NATIVE_MAIN {
                &parent
            } else {
                &staged.windows[TREE_NATIVE_MAIN].0
            };
            let created = parent
                .native_display()
                .create_child_logical(native_parent, geometry, events, false)
                .await?;
            staged.windows.push((created.window, created.request));
        }
        Ok(staged)
    }

    // On failure the adopted windows stay owned until unrealization, which also tears down any
    // descendants realized by callbacks.
    fn realize_native(&self) -> Result<(), WidgetNativeError> {
        let _scope = self.native_scope()?;
        let widget = self.widget();
        let parent = widget
            .get_parent_window()?
            .ok_or(WidgetNativeError::MissingWindow)?;
        let native = parent
            .native_display()
            .worker()
            .wait_native(self.create_native_windows())
            .map_err(|error| {
                WidgetNativeError::Native(crate::gdk_window::GdkWindowError::Worker(error))
            })??;
        let retired = self.0.native_windows.replace(Some(native));
        drop(retired);
        let windows = self.native_window_set()?;
        widget.set_realized(true)?;
        for window in &windows {
            widget.register_window(window.clone())?;
        }
        widget.set_window(Some(windows[TREE_NATIVE_MAIN].clone()))?;
        self.0
            .rows
            .widget()
            .set_parent_window(Some(windows[TREE_NATIVE_BIN].clone()))?;
        self.0
            .headers
            .widget()
            .set_parent_window(Some(windows[TREE_NATIVE_HEADER].clone()))?;
        if let Some(editor) = self.get_edit_widget() {
            editor
                .widget()
                .set_parent_window(Some(windows[TREE_NATIVE_BIN].clone()))?;
        }
        self.sync_vertical_origin();
        Ok(())
    }

    // Below a raster toplevel the view is realized without windows: nothing to move.
    fn update_native_geometry(&self, update: TreeNativeUpdate) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let raster = self.0.native_windows.borrow().is_none() && widget.in_raster_toplevel();
        if !widget.get_realized() || raster {
            return Ok(());
        }
        let _scope = self.native_scope()?;
        let windows = self.native_window_set()?;
        let worker = windows[TREE_NATIVE_MAIN].native_display().worker();
        let mut requests = Vec::new();
        worker
            .wait_native(self.sync_native_geometry(&windows, update, &mut requests))
            .map_err(|error| {
                WidgetNativeError::Native(crate::gdk_window::GdkWindowError::Worker(error))
            })?
    }

    // Moves and resizes the windows for the allocation, or only repositions bin and header for an
    // adjustment change; vertical scrolling scrolls the bin window contents by the delta.
    async fn sync_native_geometry(
        &self,
        windows: &[crate::gdk_window::GdkWindow; TREE_NATIVE_WINDOW_COUNT],
        update: TreeNativeUpdate,
        requests: &mut Vec<crate::x11::X11Request>,
    ) -> Result<(), WidgetNativeError> {
        let widget = self.widget();
        let allocation = widget.allocation();
        let range = |value: i64| {
            i32::try_from(value).map_err(|_| crate::gdk_window::GdkWindowError::CoordinateRange)
        };
        let x = tree_native_coordinate(-self.get_hadjustment().get_value())?;
        let vertical_position = tree_native_coordinate(self.get_vadjustment().get_value())?;
        let previous_vertical = self
            .0
            .native_windows
            .borrow()
            .as_ref()
            .and_then(|native| native.vertical.get());
        let delta = range(
            i64::from(previous_vertical.unwrap_or(vertical_position))
                - i64::from(vertical_position),
        )?;
        let content_width = self
            .0
            .state
            .borrow()
            .allocation
            .as_ref()
            .map_or(0, |frame| frame.content_width);
        let width = range(i64::from(content_width))?
            .max(allocation.width)
            .max(1);
        let header_height = range(i64::from(self.0.header_extent.get()))?;
        let headers_visible = self.get_headers_visible();
        let effective_header = if headers_visible { header_height } else { 0 };
        let bin_height =
            range((i64::from(allocation.height) - i64::from(effective_header)).max(1))?;
        if update != TreeNativeUpdate::Adjustment {
            requests.push(
                windows[TREE_NATIVE_MAIN]
                    .move_resize(
                        f64::from(allocation.x),
                        f64::from(allocation.y),
                        f64::from(allocation.width.max(1)),
                        f64::from(allocation.height.max(1)),
                    )
                    .await?,
            );
        }
        for (index, y, height) in [
            (TREE_NATIVE_BIN, effective_header, bin_height),
            (TREE_NATIVE_HEADER, 0, header_height.max(1)),
        ] {
            let window = &windows[index];
            let request = if update == TreeNativeUpdate::Adjustment {
                window.move_window(f64::from(x), f64::from(y)).await?
            } else {
                window
                    .move_resize(
                        f64::from(x),
                        f64::from(y),
                        f64::from(width),
                        f64::from(height),
                    )
                    .await?
            };
            requests.push(request);
        }
        if delta != 0 {
            if let Err(error) = windows[TREE_NATIVE_BIN].scroll(0, delta).await {
                // A partially scrolled child set leaves the origin unknown until the next pass.
                self.set_native_vertical(None);
                return Err(error.into());
            }
        }
        self.set_native_vertical(Some(vertical_position));
        if update == TreeNativeUpdate::Allocate {
            if headers_visible && widget.get_mapped() {
                windows[TREE_NATIVE_HEADER].show().await?;
            } else if !headers_visible {
                requests.push(windows[TREE_NATIVE_HEADER].hide().await?);
            }
        }
        Ok(())
    }

    // gtk_tree_view_map is atomic: the windows are shown inside the native scope and mapped is
    // published after it ends, so observers of mapped can do native geometry work at once.
    async fn map_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let first = self.show_native_windows().await?;
        self.widget().set_mapped(true)?;
        self.forward(self.flush_pending_scroll());
        Ok(first)
    }

    async fn show_native_windows(
        &self,
    ) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let _scope = self.native_scope()?;
        let windows = self.native_window_set()?;
        let mut requests = Vec::new();
        self.sync_native_geometry(&windows, TreeNativeUpdate::PrepareMap, &mut requests)
            .await?;
        let rows = self.0.rows.widget();
        if rows.is_visible() && rows.is_child_visible() && !rows.get_mapped() {
            requests.extend(rows.map().await?);
        }
        for index in [TREE_NATIVE_BIN, TREE_NATIVE_HEADER, TREE_NATIVE_MAIN] {
            if index == TREE_NATIVE_HEADER {
                if !self.get_headers_visible() {
                    continue;
                }
                let headers = self.0.headers.widget();
                if headers.is_visible() && headers.is_child_visible() && !headers.get_mapped() {
                    requests.extend(headers.map().await?);
                }
            }
            windows[index].show().await?;
        }
        Ok(requests.first().copied())
    }

    // Unrealizes children first, then destroys the bin and header windows before the main one.
    async fn unrealize_native(&self) -> Result<Option<crate::x11::X11Request>, WidgetNativeError> {
        let _scope = self.native_scope()?;
        let widget = self.widget();
        let windows = self.native_window_set()?;
        let owner = OwnedWidget::new(self.clone());
        let mut requests = Vec::new();
        for child in owner.all_children()? {
            let child = child.widget_state();
            if child.get_realized() {
                requests.extend(child.unrealize().await?);
            }
        }
        for index in [TREE_NATIVE_BIN, TREE_NATIVE_HEADER] {
            let window = &windows[index];
            if widget.owns_registered_window(window) {
                widget.unregister_window(window)?;
            }
            requests.extend(window.destroy().await?);
        }
        requests.extend(widget.unrealize_default().await?);
        for (child, window) in [
            (self.0.rows.widget(), &windows[TREE_NATIVE_BIN]),
            (self.0.headers.widget(), &windows[TREE_NATIVE_HEADER]),
        ] {
            if !child.get_realized()
                && child
                    .get_parent_window()?
                    .is_some_and(|now| now.shares_object_with(window))
            {
                child.set_parent_window(None)?;
            }
        }
        let retired = self.0.native_windows.take();
        drop(retired);
        self.sync_vertical_origin();
        Ok(requests.first().copied())
    }
}

struct TreeViewWidgetClass {
    parent: Rc<dyn WidgetClass>,
    view: Rc<RefCell<Weak<ViewInner>>>,
}

fn drawing_error(error: impl std::error::Error + 'static) -> WidgetClassError {
    WidgetClassError::Drawing(Box::new(error))
}

impl TreeViewWidgetClass {
    fn view(&self) -> Option<TreeView> {
        self.view.borrow().upgrade().map(TreeView)
    }

    // Paints the window being exposed: the bin window gets the background and rows, the main
    // window its background, and the header window the visible column headers.
    fn draw_frame(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        let view = self.view().ok_or(WidgetClassError::StaleOperation)?;
        let frame = view
            .0
            .frame
            .borrow()
            .clone()
            .ok_or_else(|| drawing_error(TreeViewError::MissingAllocation))?;
        let actual = draw.widget.allocation();
        if frame.bounds.x() != i64::from(actual.x)
            || frame.bounds.y() != i64::from(actual.y)
            || i64::from(frame.bounds.width()) != i64::from(actual.width)
            || i64::from(frame.bounds.height()) != i64::from(actual.height)
        {
            return Err(WidgetClassError::StaleOperation);
        }
        let windows = if draw.widget.get_realized() {
            Some(
                view.native_window_set()
                    .map_err(|error| WidgetClassError::Native(Box::new(error)))?,
            )
        } else {
            None
        };
        let target = draw.context.target_window()?;
        let is_target = |index: usize| {
            target.as_ref().is_none_or(|target| {
                windows
                    .as_ref()
                    .is_some_and(|windows| windows[index].shares_object_with(target))
            })
        };
        let mut context = frame.context.clone();
        context.widget = draw.widget.clone();
        context.has_focus = draw.widget.has_focus();
        context.direction = draw.widget.direction();
        context.state =
            crate::widget_path::WidgetPathState::from_bits(draw.widget.get_state_flags().bits())
                .map_err(drawing_error)?;
        let palette = if draw.widget.is_effectively_sensitive() {
            context.style.normal
        } else {
            context.style.disabled
        };
        if is_target(TREE_NATIVE_BIN) {
            let allocation = view.allocation().map_err(drawing_error)?;
            let rectangle = PixelRect::new(
                allocation.bounds.x(),
                allocation.bounds.y() + i64::from(allocation.header_height),
                allocation.bounds.width(),
                allocation
                    .bounds
                    .height()
                    .saturating_sub(allocation.header_height),
            )
            .map_err(drawing_error)?;
            let clip = crate::vector_render::VectorClipRect::from_rect(rectangle)
                .map_err(drawing_error)?;
            let mut paint = CellPaint::default();
            append_tree_rectangle(&mut paint, rectangle, palette.background, &context, clip)
                .map_err(drawing_error)?;
            if view.get_model().is_some() {
                let content = view.render(&context).map_err(drawing_error)?;
                paint.clipped_fills.extend(content.clipped_fills);
            }
            // A single viewport can contain more icon and glyph fills than
            // one vector scene accepts. Keep the original drawing order.
            for batch in paint.clipped_fills.chunks(crate::vector_render::MAX_VECTOR_FILL_JOBS) {
                draw.context.paint_vector_paints(batch).map_err(drawing_error)?;
            }
            self.draw_bin_children(&view, draw, &frame)?;
        } else if is_target(TREE_NATIVE_MAIN) {
            let clip = crate::vector_render::VectorClipRect::from_rect(frame.bounds)
                .map_err(drawing_error)?;
            let mut paint = CellPaint::default();
            append_tree_rectangle(&mut paint, frame.bounds, palette.background, &context, clip)
                .map_err(drawing_error)?;
            draw.context
                .paint_vector_paints(&paint.clipped_fills)
                .map_err(drawing_error)?;
        }
        if is_target(TREE_NATIVE_HEADER) && view.get_headers_visible() {
            let shift = tree_native_coordinate(-view.get_hadjustment().get_value())
                .map_err(|error| WidgetClassError::Native(Box::new(error)))?;
            let header_context = draw
                .context
                .translated(i64::from(shift) + frame.bounds.x(), frame.bounds.y())
                .map_err(drawing_error)?;
            for column in view.get_columns() {
                let header = column.header();
                if column.get_visible() && header.widget().is_drawable() {
                    header.widget().draw_checked(&header_context)?;
                }
            }
        }
        Ok(false)
    }

    // gtk_container_propagate_draw of the cell editor after the rows, at the bin window's origin
    // (view origin moved by the horizontal scroll and the visible header).
    fn draw_bin_children(
        &self,
        view: &TreeView,
        draw: &crate::widget::WidgetDraw,
        frame: &TreeViewFrame,
    ) -> Result<(), WidgetClassError> {
        let Some(editor) = view.get_edit_widget().map(|editor| editor.widget()) else {
            return Ok(());
        };
        if !editor.is_visible() || !editor.get_mapped() {
            return Ok(());
        }
        let Some(origin) = view.child_window_origin(&editor) else {
            return Ok(());
        };
        let context = draw
            .context
            .translated(
                frame.bounds.x() + i64::from(origin.x),
                frame.bounds.y() + i64::from(origin.y),
            )
            .map_err(drawing_error)?;
        editor.draw_checked(&context).map(drop)
    }

    // The GTK request along axis, minimum equal to natural; a failure is kept for the caller.
    fn measure(&self, axis: WidgetLayoutAxis) -> crate::widget_layout::WidgetAxisSize {
        let Some(view) = self.view() else {
            return UNMEASURED;
        };
        let result = view
            .preferred_size(axis)
            .and_then(|size| i32::try_from(size).map_err(|_| TreeViewError::InvalidValue));
        let request = match &result {
            Ok(size) => crate::widget_layout::WidgetAxisSize {
                minimum: *size,
                natural: *size,
            },
            Err(_) => UNMEASURED,
        };
        *view.0.measurement_error.borrow_mut() = result.err();
        request
    }
}

const UNMEASURED: crate::widget_layout::WidgetAxisSize = crate::widget_layout::WidgetAxisSize {
    minimum: -1,
    natural: -1,
};

impl WidgetClass for TreeViewWidgetClass {
    fn can_draw_directly(&self) -> bool {
        true
    }
    fn draw_checked(&self, draw: &crate::widget::WidgetDraw) -> Result<bool, WidgetClassError> {
        self.draw_frame(draw)
    }

    // gtk_tree_view_grab_focus: the parent grab, then gtk_tree_view_focus_to_cursor.
    fn grab_focus(&self, widget: &WidgetState) -> Result<bool, WidgetError> {
        let grabbed = self.parent.grab_focus(widget)?;
        if let Some(view) = self.view() {
            let focused = view.focus_to_cursor();
            view.forward(focused);
        }
        Ok(grabbed)
    }

    fn raster_child_window_origin(
        &self,
        _widget: &WidgetState,
        child: &WidgetState,
    ) -> Option<crate::widget::WidgetWindowOrigin> {
        self.view()?.child_window_origin(child)
    }

    fn realize(&self, _widget: &WidgetState) -> Result<(), WidgetNativeError> {
        self.view()
            .ok_or(WidgetNativeError::StaleOperation)?
            .realize_native()
    }

    fn map<'a>(&'a self, _widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            self.view()
                .ok_or(WidgetNativeError::StaleOperation)?
                .map_native()
                .await
        })
    }

    fn unmap<'a>(&'a self, widget: &'a WidgetState) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(widget.unmap_container_default())
    }

    fn unrealize<'a>(
        &'a self,
        _widget: &'a WidgetState,
    ) -> crate::widget::WidgetNativeClassFuture<'a> {
        Box::pin(async move {
            self.view()
                .ok_or(WidgetNativeError::StaleOperation)?
                .unrealize_native()
                .await
        })
    }

    fn destroy(&self, widget: &WidgetState) {
        if let Some(view) = self.view() {
            view.retire_view_owners();
            let native = view.0.native_windows.take();
            drop(native);
            view.disconnect_view_handlers();
        }
        self.parent.destroy(widget);
    }

    // GtkTreeView keeps the constant-size request mode and has no baseline.
    fn get_request_mode(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetRequestMode {
        crate::widget_layout::WidgetRequestMode::ConstantSize
    }

    fn get_preferred_width(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height(&self, _widget: &WidgetState) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn get_preferred_width_for_height(
        &self,
        _widget: &WidgetState,
        _height: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Horizontal)
    }

    fn get_preferred_height_for_width(
        &self,
        _widget: &WidgetState,
        _width: i32,
    ) -> crate::widget_layout::WidgetAxisSize {
        self.measure(WidgetLayoutAxis::Vertical)
    }

    fn has_baseline_support(&self, _widget: &WidgetState) -> bool {
        false
    }

    fn get_preferred_height_and_baseline_for_width(
        &self,
        _widget: &WidgetState,
        _width: i32,
    ) -> (
        crate::widget_layout::WidgetAxisSize,
        crate::widget_layout::WidgetBaselines,
    ) {
        let baselines = crate::widget_layout::WidgetBaselines {
            minimum: -1,
            natural: -1,
        };
        (self.measure(WidgetLayoutAxis::Vertical), baselines)
    }

    fn adjust_size_request(
        &self,
        widget: &WidgetState,
        axis: crate::widget_layout::WidgetLayoutAxis,
        request: crate::widget_layout::WidgetAxisSize,
    ) -> Result<crate::widget_layout::WidgetAxisSize, crate::widget_layout::WidgetLayoutError> {
        self.parent.adjust_size_request(widget, axis, request)
    }

    fn adjust_size_allocation(
        &self,
        widget: &WidgetState,
        axis: crate::widget_layout::WidgetLayoutAxis,
        allocation: crate::widget_layout::WidgetAxisAllocation,
    ) -> Result<crate::widget_layout::WidgetAxisAllocation, crate::widget_layout::WidgetLayoutError>
    {
        self.parent.adjust_size_allocation(widget, axis, allocation)
    }

    fn adjust_baseline_request(
        &self,
        widget: &WidgetState,
        baselines: crate::widget_layout::WidgetBaselines,
    ) -> Result<crate::widget_layout::WidgetBaselines, crate::widget_layout::WidgetLayoutError>
    {
        self.parent.adjust_baseline_request(widget, baselines)
    }

    fn adjust_baseline_allocation(
        &self,
        widget: &WidgetState,
        baseline: i32,
    ) -> Result<i32, crate::widget_layout::WidgetLayoutError> {
        self.parent.adjust_baseline_allocation(widget, baseline)
    }

    fn size_allocate(
        &self,
        widget: &WidgetState,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), WidgetClassError> {
        self.parent.size_allocate(widget, allocation, baseline)?;
        let view = self.view().ok_or(WidgetClassError::StaleOperation)?;
        // A native failure inside the layout also stays available from take_native_failure.
        if view
            .allocate_for_widget(allocation)
            .map_err(drawing_error)?
        {
            return Ok(());
        }
        view.update_native_geometry(TreeNativeUpdate::Allocate)
            .map_err(|error| WidgetClassError::Native(Box::new(error)))
    }

    fn focus(&self, request: &crate::widget::WidgetFocusRequest) -> Result<bool, WidgetError> {
        let Some(view) = self.view() else {
            return Ok(false);
        };
        view.focus_class(request.direction).map_err(|error| {
            view.forward(Err(error));
            WidgetError::HierarchyUnavailable
        })
    }

    // Key bindings run first; unhandled keys may start the interactive search.
    fn key_press_event(&self, event: &WidgetEvent) -> bool {
        let Some(view) = self.view() else {
            return self.parent.key_press_event(event);
        };
        view.with_search_device(event.event.get_device().as_ref(), || {
            self.parent.key_press_event(event)
                || view
                    .search_keypress_after_bindings(&event.event)
                    .unwrap_or_else(|error| {
                        view.forward(Err(error));
                        false
                    })
        })
    }
}

// Search data is released before the destroy notifier returns.
fn retire_tree_search_data(data: Option<Rc<dyn Any>>, destroy: Option<TreeSearchDestroyFunction>) {
    if let Some(destroy) = destroy {
        destroy(data.as_deref());
    }
}

// Like GTK, the equal function returns false for a match: the row text, compatibility
// casefolded, starts with the casefolded key.
fn tree_search_equal_default(
    model: &ColumnModel,
    column: usize,
    key: &str,
    iter: &ColumnIter,
    _user_data: Option<&dyn Any>,
) -> bool {
    let matched = || -> Result<bool, TreeViewError> {
        let value = model.get_value(iter, column).map_err(service)?;
        let Some(text) = model.transform_to_string(&value).map_err(service)? else {
            return Ok(false);
        };
        let fold = crate::unicode_normalization::compatibility_casefold;
        Ok(fold(&text).starts_with(&fold(key)))
    };
    !matched().unwrap_or(false)
}

fn tree_search_equal_closure(
    model: &ColumnModel,
    column: usize,
    key: &str,
    iter: &ColumnIter,
    user_data: Option<&dyn Any>,
) -> bool {
    let data = user_data
        .and_then(|data| data.downcast_ref::<TreeSearchClosureData>())
        .expect("search closure requires its original explicit userdata");
    (data.callback)(model, column, key, iter)
}

// Captures key presses in the visible search popup entry for navigation and dismissal.
struct TreeSearchKeyController(WeakTreeView);

impl EventControllerClass for TreeSearchKeyController {
    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        if event.get_event_type() != GdkEventType::KeyPress {
            return Ok(false);
        }
        let crate::gdk_event::GdkEventPayload::Key {
            keyval,
            hardware_keycode,
            state,
            ..
        } = event.payload()
        else {
            return Ok(false);
        };
        let view = self.0.upgrade().ok_or(ControllerError::Expired)?;
        let Some(popup) = view.visible_search_popup() else {
            return Ok(false);
        };
        *popup.focus_device.borrow_mut() = event
            .get_device()
            .as_ref()
            .map(crate::gdk_device::GdkDevice::downgrade);
        let key = crate::event_controller::ControllerKeyEvent {
            keyval: *keyval,
            keycode: *hardware_keycode,
            state: *state,
        };
        Ok(view.search_popup_key(&popup, &key).unwrap_or_else(|error| {
            view.forward(Err(error));
            false
        }))
    }
}

fn event_point(event: &GdkEvent) -> Result<Option<(i64, i64)>, TreeViewError> {
    let Some(point) = event.get_coords() else {
        return Ok(None);
    };
    if !point.x.is_finite() || !point.y.is_finite() {
        return Err(TreeViewError::InvalidValue);
    }
    Ok(Some((point.x as i64, point.y as i64)))
}

// GDK reports pointer coordinates relative to the event window; rows receive theirs on the bin
// window, so those are moved into the widget space the row handlers take.
fn view_event_point(
    view: &TreeView,
    event: &GdkEvent,
) -> Result<Option<(i64, i64)>, TreeViewError> {
    let Some((x, y)) = event_point(event)? else {
        return Ok(None);
    };
    let on_bin = event.get_window().is_some_and(|window| {
        view.get_bin_window()
            .is_some_and(|bin| window.native_id() == u64::from(bin.native_window().id()))
    });
    if on_bin {
        return view.convert_bin_window_to_widget_coords(x, y).map(Some);
    }
    Ok(Some((x, y)))
}

// Routes Ctrl+F, hover, rubber banding and pointer motion to the view.
struct TreePointerController(WeakTreeView);

const TREE_KEY_SPACE: u32 = 0x20;
const TREE_KEY_ASTERISK: u32 = 0x2a;
const TREE_KEY_PLUS: u32 = 0x2b;
const TREE_KEY_MINUS: u32 = 0x2d;
const TREE_KEY_SLASH: u32 = 0x2f;
const TREE_KEY_UPPER_A: u32 = 0x41;
const TREE_KEY_BACKSLASH: u32 = 0x5c;
const TREE_KEY_LOWER_A: u32 = 0x61;
const TREE_KEY_LOWER_N: u32 = 0x6e;
const TREE_KEY_LOWER_P: u32 = 0x70;
const TREE_KEY_ISO_ENTER: u32 = 0xfe34;
const TREE_KEY_BACKSPACE: u32 = 0xff08;
const TREE_KEY_RETURN: u32 = 0xff0d;
const TREE_KEY_HOME: u32 = 0xff50;
const TREE_KEY_LEFT: u32 = 0xff51;
const TREE_KEY_RIGHT: u32 = 0xff53;
const TREE_KEY_PAGE_UP: u32 = 0xff55;
const TREE_KEY_PAGE_DOWN: u32 = 0xff56;
const TREE_KEY_END: u32 = 0xff57;
const TREE_KEY_KP_SPACE: u32 = 0xff80;
const TREE_KEY_KP_ENTER: u32 = 0xff8d;
const TREE_KEY_KP_HOME: u32 = 0xff95;
const TREE_KEY_KP_LEFT: u32 = 0xff96;
const TREE_KEY_KP_RIGHT: u32 = 0xff98;
const TREE_KEY_KP_PAGE_UP: u32 = 0xff9a;
const TREE_KEY_KP_PAGE_DOWN: u32 = 0xff9b;
const TREE_KEY_KP_END: u32 = 0xff9c;
const TREE_KEY_KP_MULTIPLY: u32 = 0xffaa;
const TREE_KEY_KP_ADD: u32 = 0xffab;
const TREE_KEY_KP_SUBTRACT: u32 = 0xffad;
const TREE_KEY_KP_DIVIDE: u32 = 0xffaf;
const TREE_BINDING_MODIFIERS: u32 = crate::accelerator::ACCEL_SHIFT
    | crate::accelerator::ACCEL_CONTROL
    | crate::accelerator::ACCEL_ALT
    | crate::accelerator::ACCEL_SUPER
    | crate::accelerator::ACCEL_HYPER;

// GTK's TreeView binding set. Shift carries the extend intent and Control the modify intent
// for move-cursor; select-cursor-parent reads only the modify intent.
fn tree_key_binding(event: &GdkEvent) -> Option<(TreeViewAction, TreeViewActionArguments)> {
    use crate::accelerator::{ACCEL_CONTROL as CONTROL, ACCEL_SHIFT as SHIFT};
    let crate::gdk_event::GdkEventPayload::Key { keyval, state, .. } = event.payload() else {
        return None;
    };
    let modifiers = state & TREE_BINDING_MODIFIERS;
    let (shift, control) = (modifiers & SHIFT != 0, modifiers & CONTROL != 0);
    let plain_or = |allowed: &[u32]| modifiers == 0 || allowed.contains(&modifiers);
    let moving = |step, count| {
        Some((
            TreeViewAction::MoveCursor,
            TreeViewActionArguments {
                step,
                count,
                extend_selection: shift,
                modify_selection: control,
                ..TreeViewActionArguments::default()
            },
        ))
    };
    let expanding = |logical, expand, open_all| {
        Some((
            TreeViewAction::ExpandCollapseCursorRow,
            TreeViewActionArguments {
                logical,
                expand,
                open_all,
                ..TreeViewActionArguments::default()
            },
        ))
    };
    let plain = TreeViewActionArguments::default();
    let all_moves = [SHIFT, CONTROL, SHIFT | CONTROL];
    match *keyval {
        TREE_SEARCH_UP_KEYVAL | TREE_SEARCH_KP_UP_KEYVAL if plain_or(&all_moves) => {
            moving(TreeMovementStep::DisplayLines, -1)
        }
        TREE_SEARCH_DOWN_KEYVAL | TREE_SEARCH_KP_DOWN_KEYVAL if plain_or(&all_moves) => {
            moving(TreeMovementStep::DisplayLines, 1)
        }
        TREE_KEY_LOWER_P if modifiers == CONTROL => moving(TreeMovementStep::DisplayLines, -1),
        TREE_KEY_LOWER_N if modifiers == CONTROL => moving(TreeMovementStep::DisplayLines, 1),
        TREE_KEY_HOME | TREE_KEY_KP_HOME if plain_or(&all_moves) => {
            moving(TreeMovementStep::BufferEnds, -1)
        }
        TREE_KEY_END | TREE_KEY_KP_END if plain_or(&all_moves) => {
            moving(TreeMovementStep::BufferEnds, 1)
        }
        TREE_KEY_PAGE_UP | TREE_KEY_KP_PAGE_UP if plain_or(&all_moves) => {
            moving(TreeMovementStep::Pages, -1)
        }
        TREE_KEY_PAGE_DOWN | TREE_KEY_KP_PAGE_DOWN if plain_or(&all_moves) => {
            moving(TreeMovementStep::Pages, 1)
        }
        TREE_KEY_RIGHT | TREE_KEY_KP_RIGHT if plain_or(&[CONTROL]) => {
            moving(TreeMovementStep::VisualPositions, 1)
        }
        TREE_KEY_LEFT | TREE_KEY_KP_LEFT if plain_or(&[CONTROL]) => {
            moving(TreeMovementStep::VisualPositions, -1)
        }
        TREE_KEY_RIGHT | TREE_KEY_KP_RIGHT if shift && modifiers & !(SHIFT | CONTROL) == 0 => {
            expanding(false, true, true)
        }
        TREE_KEY_LEFT | TREE_KEY_KP_LEFT if shift && modifiers & !(SHIFT | CONTROL) == 0 => {
            expanding(false, false, true)
        }
        TREE_KEY_SPACE | TREE_KEY_KP_SPACE if modifiers == CONTROL => {
            Some((TreeViewAction::ToggleCursorRow, plain))
        }
        TREE_KEY_SPACE | TREE_KEY_KP_SPACE if plain_or(&[SHIFT]) => Some((
            TreeViewAction::SelectCursorRow,
            TreeViewActionArguments {
                start_editing: true,
                ..plain
            },
        )),
        TREE_KEY_RETURN | TREE_KEY_ISO_ENTER | TREE_KEY_KP_ENTER if modifiers == 0 => Some((
            TreeViewAction::SelectCursorRow,
            TreeViewActionArguments {
                start_editing: true,
                ..plain
            },
        )),
        TREE_KEY_LOWER_A | TREE_KEY_SLASH if modifiers == CONTROL => {
            Some((TreeViewAction::SelectAll, plain))
        }
        TREE_KEY_UPPER_A if modifiers == SHIFT | CONTROL => {
            Some((TreeViewAction::UnselectAll, plain))
        }
        TREE_KEY_BACKSLASH if modifiers == CONTROL => Some((TreeViewAction::UnselectAll, plain)),
        // Shift producing these symbols counts as consumed by the keymap translation.
        TREE_KEY_PLUS if modifiers & !SHIFT == 0 => expanding(true, true, false),
        TREE_KEY_ASTERISK if modifiers & !SHIFT == 0 => expanding(true, true, true),
        TREE_KEY_KP_MULTIPLY if modifiers == 0 => expanding(true, true, true),
        TREE_KEY_KP_ADD if modifiers == 0 => expanding(true, true, false),
        TREE_KEY_KP_ADD if modifiers == SHIFT => expanding(true, true, true),
        TREE_KEY_SLASH | TREE_KEY_KP_DIVIDE if modifiers == 0 => expanding(true, false, false),
        TREE_KEY_MINUS | TREE_KEY_KP_SUBTRACT if modifiers == 0 => expanding(true, false, false),
        TREE_KEY_MINUS | TREE_KEY_KP_SUBTRACT if modifiers == SHIFT => expanding(true, false, true),
        TREE_KEY_BACKSPACE if plain_or(&[CONTROL]) => Some((
            TreeViewAction::SelectCursorParent,
            TreeViewActionArguments {
                modify_selection: control,
                ..plain
            },
        )),
        _ => None,
    }
}

// Grab and state-change crossings do not end hover prelight or hover selection.
fn grab_crossing(event: &GdkEvent) -> bool {
    use crate::gdk_event::GdkCrossingMode as Mode;
    let crate::gdk_event::GdkEventPayload::Crossing { mode, .. } = event.payload() else {
        return false;
    };
    [
        Mode::Grab,
        Mode::GtkGrab,
        Mode::GtkUngrab,
        Mode::StateChanged,
    ]
    .iter()
    .any(|grab| *grab as u32 == *mode)
}

impl EventControllerClass for TreePointerController {
    fn set_runtime_timing(
        &self,
        _controller: &EventController,
        service: WeakRuntimeTimingService,
    ) -> Result<(), ControllerError> {
        let view = self.0.upgrade().ok_or(ControllerError::Expired)?;
        view.forward(view.bind_hover_timing(service));
        Ok(())
    }

    fn handle_event(
        &self,
        _controller: &EventController,
        event: &GdkEvent,
    ) -> Result<bool, ControllerError> {
        let Some(view) = self.0.upgrade() else {
            return Ok(false);
        };
        let search_key = event
            .get_keyval()
            .is_some_and(|value| value == u32::from('f') || value == u32::from('F'))
            && event.get_state().is_some_and(|state| {
                state & !(crate::accelerator::ACCEL_LOCK | crate::accelerator::ACCEL_MOD2)
                    == crate::accelerator::ACCEL_CONTROL
            });
        let result = (|| match event.get_event_type() {
            GdkEventType::KeyPress if search_key => {
                view.with_search_device(event.get_device().as_ref(), || {
                    view.dispatch_action(
                        TreeViewAction::StartInteractiveSearch,
                        TreeViewActionArguments::default(),
                    )
                })
            }
            GdkEventType::KeyPress => match tree_key_binding(event) {
                Some((action, arguments)) => view.dispatch_action(action, arguments),
                None => Ok(false),
            },
            GdkEventType::LeaveNotify if !grab_crossing(event) => {
                view.hover_select_row(None)?;
                view.update_hover_prelight(None)?;
                Ok(false)
            }
            GdkEventType::ButtonRelease if event.get_button() == Some(1) => {
                view.end_rubber_band();
                Ok(false)
            }
            GdkEventType::ButtonPress | GdkEventType::DoubleButtonPress
                if event.get_button() == Some(1) =>
            {
                let Some((x, y)) = view_event_point(&view, event)? else {
                    return Ok(false);
                };
                let modifiers = event.get_state().unwrap_or(0);
                let double = event.get_event_type() == GdkEventType::DoubleButtonPress;
                // The band arms only on a row that was unselected before this press.
                let armed = !double
                    && view.begin_rubber_band(
                        x,
                        y,
                        modifiers & crate::accelerator::ACCEL_CONTROL != 0,
                        modifiers & crate::accelerator::ACCEL_SHIFT != 0,
                    )?;
                let press = TreeRowPress {
                    x,
                    y,
                    state: modifiers,
                    time: event.get_time(),
                    double,
                };
                Ok(view.press_row(press)? || armed)
            }
            GdkEventType::MotionNotify => {
                let Some((x, y)) = view_event_point(&view, event)? else {
                    return Ok(false);
                };
                if view.0.state.borrow().rubber_band.is_some() {
                    view.update_rubber_band(x, y)?;
                    Ok(view.is_rubber_banding_active())
                } else {
                    let (x, y) = view.convert_widget_to_bin_window_coords(x, y)?;
                    view.pointer_motion(x, y, u64::from(event.get_time()))?;
                    Ok(false)
                }
            }
            _ => Ok(false),
        })();
        Ok(result.unwrap_or_else(|error| {
            view.forward(Err(error));
            false
        }))
    }

    fn reset(&self, _controller: &EventController) -> Result<(), ControllerError> {
        if let Some(view) = self.0.upgrade() {
            view.end_header_resize();
            view.end_rubber_band();
            view.cancel_hover_timeout();
            view.forward(view.update_hover_prelight(None));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum TreeViewDropPosition {
    #[default]
    Before,
    After,
    IntoOrBefore,
    IntoOrAfter,
}

#[derive(Clone)]
pub struct TreeViewDragConfiguration {
    pub start_button_mask: u32,
    pub targets: crate::selection_data::SelectionTargetList,
    pub actions: crate::gdk_drag::GdkDragActions,
}

/// A row dragged out of a view, with the data its model provided; it can be dropped once.
pub struct TreeViewRowDrag {
    source: WeakTreeView,
    model: ColumnModel,
    iter: ColumnIter,
    selection: TreeDragSelectionData,
    pub info: u32,
    actions: crate::gdk_drag::GdkDragActions,
    completed: bool,
}

impl TreeViewRowDrag {
    pub fn model(&self) -> ColumnModel {
        self.model.clone()
    }

    pub fn source_path(&self) -> Result<TreePath, TreeViewError> {
        self.model.get_path(&self.iter).map_err(service)
    }

    pub fn actions(&self) -> crate::gdk_drag::GdkDragActions {
        self.actions
    }

    pub fn selection(&self) -> &TreeDragSelectionData {
        &self.selection
    }
}

fn accepts_target(
    configuration: &TreeViewDragConfiguration,
    target: &crate::selection_data::SelectionTarget,
    action: crate::gdk_drag::GdkDragAction,
    same_widget: bool,
) -> bool {
    configuration.actions.contains(action)
        && configuration
            .targets
            .entries()
            .iter()
            .any(|entry| entry.target == *target && entry.flags.permits(true, same_widget))
}

impl TreeView {
    pub fn get_reorderable(&self) -> bool {
        self.0.state.borrow().reorderable
    }

    /// Reorderable views drag and drop their own rows with a same-widget row target. Enabling
    /// installs both model drag sites; disabling unsets them, each step notifying as in GTK.
    pub fn set_reorderable(&self, value: bool) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.get_reorderable() == value {
            return Ok(());
        }
        if value {
            let target = crate::selection_data::SelectionTargetEntry::new(
                TREE_MODEL_ROW_TARGET,
                crate::selection_data::SelectionTargetFlags::new(
                    crate::selection_data::SelectionTargetFlags::SAME_WIDGET,
                )
                .map_err(service)?,
                0,
            )
            .map_err(service)?;
            let actions =
                crate::gdk_drag::GdkDragActions::new([crate::gdk_drag::GdkDragAction::Move]);
            let targets = [target];
            self.enable_model_drag_source(TREE_REORDER_BUTTON_MASK, &targets, actions)?;
            self.enable_model_drag_dest(&targets, actions)?;
        } else {
            self.unset_rows_drag_source()?;
            self.unset_rows_drag_dest()?;
        }
        self.0.state.borrow_mut().reorderable = value;
        self.notify_property(TreeViewProperty::Reorderable);
        Ok(())
    }

    /// Registers the view as a widget drag source without a start button; the view starts row
    /// drags itself under start_button_mask.
    pub fn enable_model_drag_source(
        &self,
        start_button_mask: u32,
        targets: &[crate::selection_data::SelectionTargetEntry],
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.widget()
            .drag_source_set(0, targets, actions)
            .map_err(service)?;
        let configuration = TreeViewDragConfiguration {
            start_button_mask,
            targets: crate::selection_data::SelectionTargetList::from_table(targets),
            actions,
        };
        self.update_drag_configuration(true, Some(configuration))
    }

    /// Registers the view as a widget drag destination with no default drop handling.
    pub fn enable_model_drag_dest(
        &self,
        targets: &[crate::selection_data::SelectionTargetEntry],
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        self.widget()
            .drag_dest_set(
                crate::widget::WidgetDragDefaults::default(),
                Some(targets),
                actions,
            )
            .map_err(service)?;
        let configuration = TreeViewDragConfiguration {
            start_button_mask: 0,
            targets: crate::selection_data::SelectionTargetList::from_table(targets),
            actions,
        };
        self.update_drag_configuration(false, Some(configuration))
    }

    // Explicit drag configuration turns the reorderable shortcut off, notifying when it was on.
    fn update_drag_configuration(
        &self,
        source: bool,
        configuration: Option<TreeViewDragConfiguration>,
    ) -> Result<(), TreeViewError> {
        let was_reorderable = {
            let mut state = self.0.state.borrow_mut();
            if source {
                state.drag_source = configuration;
            } else {
                state.drag_dest = configuration;
            }
            std::mem::replace(&mut state.reorderable, false)
        };
        if was_reorderable {
            self.notify_property(TreeViewProperty::Reorderable);
        }
        Ok(())
    }

    pub fn model_drag_source(&self) -> Option<TreeViewDragConfiguration> {
        self.0.state.borrow().drag_source.clone()
    }

    pub fn model_drag_dest(&self) -> Option<TreeViewDragConfiguration> {
        self.0.state.borrow().drag_dest.clone()
    }

    /// Unregisters a model drag source installed by this view; the drop highlight row stays.
    pub fn unset_rows_drag_source(&self) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.model_drag_source().is_some() {
            self.widget().drag_source_unset().map_err(service)?;
        }
        self.update_drag_configuration(true, None)
    }

    pub fn unset_rows_drag_dest(&self) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        if self.model_drag_dest().is_some() {
            self.widget().drag_dest_unset().map_err(service)?;
        }
        self.update_drag_configuration(false, None)
    }

    /// Path [0] in an empty model marks the empty-view drop destination.
    pub fn set_drag_dest_row(
        &self,
        path: Option<&TreePath>,
        position: TreeViewDropPosition,
    ) -> Result<(), TreeViewError> {
        self.ensure_writable()?;
        // Only a Before drop at [0] marks an empty model; a path naming no row clears the row.
        let (iter, empty) = match path {
            Some(path) => {
                let model = self.get_model().ok_or(TreeViewError::NoModel)?;
                let empty = position == TreeViewDropPosition::Before
                    && path.indices() == [0]
                    && model.is_empty();
                let iter = match self.resolve(path) {
                    Ok((_, iter)) => Some(iter),
                    Err(TreeViewError::InvalidPath) => None,
                    Err(error) => return Err(error),
                };
                (iter, empty)
            }
            None => (None, false),
        };
        {
            let mut state = self.0.state.borrow_mut();
            if state.drag_destination == iter
                && state.drag_empty_destination == empty
                && state.drag_position == position
            {
                return Ok(());
            }
            state.drag_destination = iter;
            state.drag_empty_destination = empty;
            state.drag_position = position;
        }
        self.widget().queue_draw().map_err(service)
    }

    pub fn get_drag_dest_row(
        &self,
    ) -> Result<(Option<TreePath>, TreeViewDropPosition), TreeViewError> {
        let (iter, empty, position) = {
            let state = self.0.state.borrow();
            (
                state.drag_destination,
                state.drag_empty_destination,
                state.drag_position,
            )
        };
        let path = match self.get_model() {
            Some(model) if iter.is_none() && empty => Some(TreePath::new_first()),
            Some(model) => iter
                .filter(|iter| model.iter_is_valid(iter))
                .map(|iter| model.get_path(&iter).map_err(service))
                .transpose()?,
            None => None,
        };
        Ok((path, position))
    }

    /// Splits the row under a widget point into quarters: before, into-or-before,
    /// into-or-after and after.
    pub fn get_dest_row_at_pos(
        &self,
        x: i64,
        y: i64,
    ) -> Result<Option<(TreePath, TreeViewDropPosition)>, TreeViewError> {
        if x < 0 || y < 0 || self.get_model().is_none() {
            return Ok(None);
        }
        let (bin_x, bin_y) = self.convert_widget_to_bin_window_coords(x, y)?;
        let Some((path, _, _, cell_y)) = self.get_path_at_pos(bin_x, bin_y)? else {
            return Ok(None);
        };
        let height = f64::from(self.get_background_area(Some(&path), None)?.height);
        let offset = cell_y as f64;
        let position = if offset < height / 4.0 {
            TreeViewDropPosition::Before
        } else if offset < height / 2.0 {
            TreeViewDropPosition::IntoOrBefore
        } else if offset < height - height / 4.0 {
            TreeViewDropPosition::IntoOrAfter
        } else {
            TreeViewDropPosition::After
        };
        Ok(Some((path, position)))
    }

    /// Starts a row drag when the target is configured and the model allows dragging the row.
    pub fn prepare_model_drag(
        &self,
        path: &TreePath,
        target: &crate::selection_data::SelectionTarget,
    ) -> Result<Option<TreeViewRowDrag>, TreeViewError> {
        let configuration = self.model_drag_source().ok_or(TreeViewError::Unsupported)?;
        let Some(entry) = configuration
            .targets
            .entries()
            .iter()
            .find(|entry| entry.target == *target)
        else {
            return Ok(None);
        };
        let (model, iter) = self.resolve(path)?;
        if !model.row_draggable(path).map_err(service)? {
            return Ok(None);
        }
        let mut selection = TreeDragSelectionData::new(target.clone());
        if !model.drag_data_get(path, &mut selection).map_err(service)? {
            return Ok(None);
        }
        Ok(Some(TreeViewRowDrag {
            source: self.downgrade(),
            model,
            iter,
            selection,
            info: entry.info,
            actions: configuration.actions,
            completed: false,
        }))
    }

    /// Drops a dragged row at path (Into positions become the first child when allowed); a move
    /// deletes the source once accepted. Returns whether the destination model accepted it.
    pub fn drop_model_row(
        &self,
        drag: &mut TreeViewRowDrag,
        path: &TreePath,
        position: TreeViewDropPosition,
        action: crate::gdk_drag::GdkDragAction,
    ) -> Result<bool, TreeViewError> {
        if drag.completed {
            return Err(TreeViewError::Unsupported);
        }
        let source = drag.source.upgrade().ok_or(TreeViewError::Destroyed)?;
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        if !matches!(
            action,
            crate::gdk_drag::GdkDragAction::Move | crate::gdk_drag::GdkDragAction::Copy
        ) || !drag.actions.contains(action)
        {
            return Err(TreeViewError::Unsupported);
        }
        let same_widget = Rc::ptr_eq(&self.0, &source.0);
        let target = drag.selection.target().clone();
        let destination_configuration = self.model_drag_dest().ok_or(TreeViewError::Unsupported)?;
        let source_configuration = source
            .model_drag_source()
            .ok_or(TreeViewError::Unsupported)?;
        if !accepts_target(&source_configuration, &target, action, same_widget)
            || !accepts_target(&destination_configuration, &target, action, same_widget)
        {
            return Err(TreeViewError::Unsupported);
        }
        let source_path = drag.source_path()?;
        let mut selection = TreeDragSelectionData::new(target);
        if !drag
            .model
            .drag_data_get(&source_path, &mut selection)
            .map_err(service)?
        {
            return Ok(false);
        }
        let mut destination = path.clone();
        if matches!(
            position,
            TreeViewDropPosition::IntoOrBefore | TreeViewDropPosition::IntoOrAfter
        ) {
            destination.append_index(0).map_err(service)?;
            if !model
                .row_drop_possible(&destination, &selection)
                .map_err(service)?
            {
                destination = path.clone();
                if position == TreeViewDropPosition::IntoOrAfter {
                    destination.next().map_err(service)?;
                }
            }
        } else if position == TreeViewDropPosition::After {
            destination.next().map_err(service)?;
        }
        if !model
            .row_drop_possible(&destination, &selection)
            .map_err(service)?
        {
            return Ok(false);
        }
        let accepted = model.drag_data_received(&destination, &selection);
        drag.completed = true;
        let accepted = accepted.map_err(service)?;
        if accepted && action == crate::gdk_drag::GdkDragAction::Move {
            let source_path = drag.source_path()?;
            drag.model.drag_data_delete(&source_path).map_err(service)?;
        }
        self.set_drag_dest_row(None, TreeViewDropPosition::Before)?;
        Ok(accepted)
    }
}

// Clears the drop highlight when a drag leaves the view or the controller resets.
struct TreeDragLifecycle(WeakTreeView);

impl EventControllerClass for TreeDragLifecycle {
    fn handle_event(&self, _: &EventController, event: &GdkEvent) -> Result<bool, ControllerError> {
        if event.get_event_type() == GdkEventType::DragLeave {
            if let Some(view) = self.0.upgrade() {
                view.forward(view.set_drag_dest_row(None, TreeViewDropPosition::Before));
            }
        }
        Ok(false)
    }

    fn reset(&self, _: &EventController) -> Result<(), ControllerError> {
        if let Some(view) = self.0.upgrade() {
            view.forward(view.set_drag_dest_row(None, TreeViewDropPosition::Before));
        }
        Ok(())
    }
}

impl TreeView {
    // Before/After draw a line at the row edge; Into positions outline the whole row.
    fn paint_drag_feedback(
        &self,
        paint: &mut CellPaint,
        allocation: &TreeViewAllocation,
        context: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), TreeViewError> {
        let (destination, empty, position) = {
            let state = self.0.state.borrow();
            (
                state.drag_destination,
                state.drag_empty_destination,
                state.drag_position,
            )
        };
        let rectangle = if let Some(destination) = destination {
            let Some(cell) = allocation
                .cells
                .iter()
                .find(|cell| cell.iter == destination)
            else {
                return Ok(());
            };
            let (x, y) = self.tree_to_widget_for(allocation, 0, cell.background.y())?;
            PixelRect::new(
                allocation.bounds.x() + x,
                allocation.bounds.y() + y,
                allocation.content_width,
                cell.background.height(),
            )
            .map_err(service)?
        } else if empty && self.get_model().is_some_and(|model| model.is_empty()) {
            PixelRect::new(
                allocation.bounds.x(),
                allocation.bounds.y() + i64::from(allocation.header_height),
                allocation.bounds.width(),
                1,
            )
            .map_err(service)?
        } else {
            return Ok(());
        };
        let (width, height) = (rectangle.width(), rectangle.height());
        if width == 0 || height == 0 {
            return Ok(());
        }
        let (x, y, bottom) = (rectangle.x(), rectangle.y(), rectangle.bottom() - 1);
        let mut lines = Vec::new();
        match position {
            TreeViewDropPosition::Before => lines.push((x, y, width, 1)),
            TreeViewDropPosition::After => lines.push((x, bottom, width, 1)),
            TreeViewDropPosition::IntoOrBefore | TreeViewDropPosition::IntoOrAfter => {
                lines.push((x, y, width, 1));
                if height > 1 {
                    lines.push((x, bottom, width, 1));
                }
                if height > 2 {
                    lines.push((x, y + 1, 1, height - 2));
                    if width > 1 {
                        lines.push((rectangle.right() - 1, y + 1, 1, height - 2));
                    }
                }
            }
        }
        for (x, y, width, height) in lines {
            let line = PixelRect::new(x, y, width, height).map_err(service)?;
            append_tree_rectangle(paint, line, context.style.active.border, context, clip)?;
        }
        Ok(())
    }

    /// GTK's row drag icon: view background, the row's cells or separator one pixel in, a black
    /// one-pixel frame; the hotspot is TREE_DRAG_ICON_DEVICE_OFFSET pixels in on both axes.
    pub fn create_row_drag_icon(
        &self,
        path: &TreePath,
        context: &CellRenderContext,
        renderer: &crate::renderer::Renderer,
        output_profile: crate::color::RgbProfile,
        coverage: crate::vector_render::VectorCoverage,
    ) -> Result<crate::renderer::VectorRenderedFrame, TreeViewError> {
        if !self.widget().get_realized() {
            return Err(TreeViewError::Unsupported);
        }
        let (model, iter) = self.resolve(path)?;
        let allocation = self.allocation()?;
        let cells: Vec<_> = allocation
            .cells
            .iter()
            .filter(|cell| cell.iter == iter)
            .collect();
        let first = cells.first().ok_or(TreeViewError::MissingAllocation)?;
        let border = TREE_DRAG_ICON_BORDER;
        // The bin window spans the wider of the content and the widget allocation.
        let row = PixelRect::new(
            0,
            first.background.y(),
            allocation.content_width.max(allocation.bounds.width()),
            first.background.height(),
        )
        .map_err(service)?;
        let icon = PixelRect::new(
            0,
            0,
            row.width().saturating_add(2 * border),
            row.height().saturating_add(2 * border),
        )
        .map_err(service)?;
        let icon_clip = crate::vector_render::VectorClipRect::from_rect(icon).map_err(service)?;
        let clip = crate::vector_render::VectorClipRect::from_rect(row).map_err(service)?;
        let expanded = self.0.state.borrow().expanded.contains(&iter);
        let has_child = model.iter_has_child(&iter).map_err(service)?;
        let separator = self.is_separator(&model, &iter);
        let mut paint = CellPaint::default();
        for cell in cells {
            if separator {
                let middle = cell.cell.y() + i64::from(cell.cell.height() / 2);
                let line =
                    PixelRect::new(cell.cell.x(), middle, cell.cell.width(), 1).map_err(service)?;
                append_tree_rectangle(
                    &mut paint,
                    line,
                    context.style.normal.border,
                    context,
                    clip,
                )?;
                continue;
            }
            cell.column
                .cell_set_cell_data(&model, &iter, has_child, expanded)
                .map_err(service)?;
            cell.column
                .allocate_cells(context, cell.cell, cell.background)
                .map_err(service)?;
            let rendered = cell
                .column
                .render(context, CellRendererFlags::default())
                .map_err(service)?;
            paint
                .clipped_fills
                .extend(rendered.clipped_fills.into_iter().map(|mut fill| {
                    fill.clip = Some(fill.clip.map_or(clip, |own| own.intersection(clip)));
                    fill
                }));
        }
        let transform = crate::vector_transform::VectorTransform::translation(
            -(row.x() as f64) + f64::from(border),
            -(row.y() as f64) + f64::from(border),
        )
        .map_err(service)?;
        let mut icon_paint = CellPaint::default();
        append_tree_rectangle(
            &mut icon_paint,
            icon,
            context.style.normal.background,
            context,
            icon_clip,
        )?;
        for fill in &paint.clipped_fills {
            icon_paint
                .clipped_fills
                .push(fill.transformed(transform).map_err(service)?);
        }
        let black = crate::color::ProfiledColor::new([0.0; 3], 1.0, crate::color::RgbProfile::Srgb)
            .map_err(service)?;
        let (width, height) = (icon.width(), icon.height());
        for (x, y, line_width, line_height) in [
            (0, 0, width, 1),
            (0, i64::from(height) - 1, width, 1),
            (0, 0, 1, height),
            (i64::from(width) - 1, 0, 1, height),
        ] {
            let line = PixelRect::new(x, y, line_width, line_height).map_err(service)?;
            append_tree_rectangle(&mut icon_paint, line, black, context, icon_clip)?;
        }
        let dimensions = crate::geometry::PixelDimensions::new(width, height).map_err(service)?;
        let scene = crate::vector_render::VectorScene::prepare_clipped_paints(
            dimensions,
            crate::surface::RgbaPixel::TRANSPARENT,
            output_profile,
            coverage,
            &icon_paint.clipped_fills,
        )
        .map_err(service)?;
        renderer.render_vector(&scene).map_err(service)
    }

    pub fn set_destroy_count_func(&self, function: Option<TreeDestroyCountFunction>) {
        if self.write_refused() {
            return;
        }
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().destroy_count, function);
        drop(retired);
    }

    fn emit_destroy_count(&self, path: &TreePath, count: usize) {
        let function = self.0.state.borrow().destroy_count.clone();
        if let Some(function) = function {
            function(self, path, count);
        }
    }

    // A deleted visible row reports how many visible rows below it went away with it.
    fn forward_destroy_count(
        &self,
        event: &crate::column_store::ColumnModelEvent,
    ) -> Result<(), TreeViewError> {
        let model = self.get_model().ok_or(TreeViewError::NoModel)?;
        let rows = self.0.state.borrow().destroy_rows.clone();
        let deleted = event.kind == ColumnSignalKind::RowDeleted
            && rows
                .iter()
                .any(|(_, path)| path.as_ref() == event.path.as_ref());
        let mut retained = Vec::with_capacity(rows.len());
        let mut count = 0;
        for (iter, path) in rows {
            if deleted && event.path.is_ancestor(&path) {
                count += 1;
            }
            if model.iter_is_valid(&iter) {
                retained.push((iter, Rc::new(model.get_path(&iter).map_err(service)?)));
            }
        }
        self.0.state.borrow_mut().destroy_rows = retained;
        if deleted {
            self.emit_destroy_count(&event.path, count);
        }
        Ok(())
    }

    pub fn set_column_drag_function(&self, function: Option<TreeColumnDropFunction>) {
        if self.write_refused() {
            return;
        }
        let retired = std::mem::replace(&mut self.0.state.borrow_mut().column_drop, function);
        drop(retired);
    }

    /// Lists the drop positions between other visible columns that the drag function permits.
    pub fn column_drop_positions(
        &self,
        column: &TreeViewColumn,
    ) -> Result<Vec<TreeColumnDropRequest>, TreeViewError> {
        if !self.owns_column(column) {
            return Err(TreeViewError::ForeignColumn);
        }
        if !column.get_reorderable() || !column.get_visible() {
            return Ok(Vec::new());
        }
        let function = self.0.state.borrow().column_drop.clone();
        let columns: Vec<_> = self
            .get_columns()
            .into_iter()
            .filter(|current| current.get_visible() && !Self::same_column(column, current))
            .collect();
        let mut allowed = Vec::new();
        for position in 0..=columns.len() {
            let request = TreeColumnDropRequest {
                view: self.clone(),
                column: column.clone(),
                left: position.checked_sub(1).map(|index| columns[index].clone()),
                right: columns.get(position).cloned(),
            };
            if function.as_ref().is_none_or(|function| function(&request)) {
                allowed.push(request);
            }
        }
        Ok(allowed)
    }

    pub fn drop_column_after(
        &self,
        column: &TreeViewColumn,
        after: Option<&TreeViewColumn>,
    ) -> Result<bool, TreeViewError> {
        let permitted = self.column_drop_positions(column)?.iter().any(|position| {
            match (&position.left, after) {
                (None, None) => true,
                (Some(left), Some(after)) => Self::same_column(left, after),
                _ => false,
            }
        });
        if permitted {
            self.move_column_after(column, after)?;
        }
        Ok(permitted)
    }
}

// GtkTreeViewColumnReorder: a slot between two visible columns that the drop function admits,
// selected while the pointer's tree x lies in [left_align, right_align).
struct TreeColumnReorder {
    left: Option<TreeViewColumn>,
    right: Option<TreeViewColumn>,
    left_align: i64,
    right_align: i64,
}

// A header press on a reorderable column; past the drag threshold it holds the drop slots.
struct TreeColumnDrag {
    column: TreeViewColumn,
    press: (i64, i64),
    active: bool,
    slots: Vec<TreeColumnReorder>,
    current: Option<usize>,
}

#[derive(Clone)]
struct TreeHeaderResize {
    column: TreeViewColumn,
    origin_x: i64,
    original_width: i32,
    direction: WidgetLayoutDirection,
}

impl TreeView {
    // The visible resizable column whose header edge lies within the grab width of x.
    fn header_resize_column_at(
        &self,
        x: i64,
        y: i64,
    ) -> Result<Option<(TreeViewColumn, WidgetLayoutDirection)>, TreeViewError> {
        if !self.get_headers_visible() {
            return Ok(None);
        }
        let allocation = self.allocation()?;
        if y < 0 || y >= i64::from(allocation.header_height) {
            return Ok(None);
        }
        let direction = self
            .0
            .frame
            .borrow()
            .as_ref()
            .map(|frame| frame.context.direction)
            .ok_or(TreeViewError::MissingAllocation)?;
        let tree_x = x + i64::from(whole_pixel(self.get_hadjustment().get_value())?);
        for column in self.get_columns() {
            if !column.get_visible() || !column.get_resizable() {
                continue;
            }
            let edge = i64::from(column.get_x_offset())
                + if direction == WidgetLayoutDirection::RightToLeft {
                    0
                } else {
                    i64::from(column.get_width())
                };
            if tree_x.abs_diff(edge) <= TREE_HEADER_RESIZE_EDGE_WIDTH as u64 {
                return Ok(Some((column, direction)));
            }
        }
        Ok(None)
    }

    /// A double press on a resize handle returns a column that is not autosized to its
    /// natural width: fixed width unset, expand off and its cell sizes measured again.
    pub fn autosize_header_column_at(&self, x: i64, y: i64) -> Result<bool, TreeViewError> {
        let Some((column, _)) = self.header_resize_column_at(x, y)? else {
            return Ok(false);
        };
        if column.get_sizing() == TreeColumnSizing::Autosize {
            return Ok(false);
        }
        self.end_header_resize();
        column.set_fixed_width(-1).map_err(service)?;
        column.set_expand(false);
        column.mark_cell_sizes_dirty().map_err(service)?;
        self.invalidate_column_layout(&column)?;
        Ok(true)
    }

    /// The header window shows the col-resize cursor while the pointer is over a resize
    /// handle and the default cursor elsewhere; unrealized views keep no cursor.
    pub fn update_header_cursor(&self, x: i64, y: i64) -> Result<(), TreeViewError> {
        let over = self.header_resize_active() || self.header_resize_column_at(x, y)?.is_some();
        if self.0.header_cursor.get() == over || !self.widget().get_realized() {
            return Ok(());
        }
        let Ok(windows) = self.native_window_set() else {
            return Ok(());
        };
        let window = windows[TREE_NATIVE_HEADER].clone();
        let cursor = if over {
            Some(
                crate::gdk_desktop::GdkCursor::new_from_name(
                    &window.get_display(),
                    TREE_HEADER_RESIZE_CURSOR,
                    &crate::gdk_desktop::GdkCursorTheme::default(),
                )
                .map_err(service)?,
            )
        } else {
            None
        };
        let target = window.clone();
        window
            .native_display()
            .worker()
            .wait_native(async move { target.set_cursor(cursor.as_ref()).await })
            .map_err(service)?
            .map_err(service)?;
        self.0.header_cursor.set(over);
        Ok(())
    }

    /// Arms a column drag for a primary press on the header of a visible reorderable column;
    /// the press itself stays with the header button.
    pub fn begin_column_drag_at(&self, x: i64, y: i64) -> Result<bool, TreeViewError> {
        if !self.get_headers_visible() || self.header_resize_active() {
            return Ok(false);
        }
        let allocation = self.allocation()?;
        if y < 0 || y >= i64::from(allocation.header_height) {
            return Ok(false);
        }
        let tree_x = x + i64::from(whole_pixel(self.get_hadjustment().get_value())?);
        let column = self.get_columns().into_iter().find(|column| {
            let start = i64::from(column.get_x_offset());
            column.get_visible()
                && column.get_reorderable()
                && start <= tree_x
                && tree_x < start + i64::from(column.get_width())
        });
        let Some(column) = column else {
            return Ok(false);
        };
        *self.0.column_drag.borrow_mut() = Some(TreeColumnDrag {
            column,
            press: (x, y),
            active: false,
            slots: Vec::new(),
            current: None,
        });
        Ok(true)
    }

    /// Past the drag threshold the drag starts when a slot other than the column's own exists,
    /// then each motion selects the slot under the pointer; returns whether a drag is active.
    pub fn update_column_drag(&self, x: i64, y: i64) -> Result<bool, TreeViewError> {
        let Some((column, press, active)) = self
            .0
            .column_drag
            .borrow()
            .as_ref()
            .map(|drag| (drag.column.clone(), drag.press, drag.active))
        else {
            return Ok(false);
        };
        if !active {
            let narrow = |value| i32::try_from(value).map_err(|_| TreeViewError::InvalidValue);
            if !self
                .widget()
                .drag_check_threshold(narrow(press.0)?, narrow(press.1)?, narrow(x)?, narrow(y)?)
                .map_err(service)?
            {
                return Ok(false);
            }
            let slots = self.column_drag_slots(&column)?;
            if slots.is_empty() {
                self.0.column_drag.take();
                return Ok(false);
            }
            if let Some(drag) = self.0.column_drag.borrow_mut().as_mut() {
                drag.active = true;
                drag.slots = slots;
            }
        }
        let tree_x = x + i64::from(whole_pixel(self.get_hadjustment().get_value())?);
        if let Some(drag) = self.0.column_drag.borrow_mut().as_mut() {
            drag.current = drag
                .slots
                .iter()
                .position(|slot| tree_x >= slot.left_align && tree_x < slot.right_align);
        }
        self.widget().queue_draw().map_err(service)?;
        Ok(true)
    }

    /// Ends a column drag: an active drag over a slot whose left column is not the dragged
    /// one moves the column after that left column. Returns whether a drag was active.
    pub fn end_column_drag(&self) -> Result<bool, TreeViewError> {
        let Some(drag) = self.0.column_drag.take() else {
            return Ok(false);
        };
        if !drag.active {
            return Ok(false);
        }
        self.widget().queue_draw().map_err(service)?;
        let Some(slot) = drag.current.and_then(|index| drag.slots.get(index)) else {
            return Ok(true);
        };
        let onto_self = slot
            .left
            .as_ref()
            .is_some_and(|left| Self::same_column(left, &drag.column));
        if !onto_self {
            self.move_column_after(&drag.column, slot.left.as_ref())?;
        }
        Ok(true)
    }

    // gtk_tree_view_set_column_drag_info: admitted slots between visible columns in visual order,
    // none if only the own place remains; ranges split at midpoints between neighbour buttons.
    fn column_drag_slots(
        &self,
        column: &TreeViewColumn,
    ) -> Result<Vec<TreeColumnReorder>, TreeViewError> {
        let allocation = self.allocation()?;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let mut columns = self.get_columns();
        if rtl {
            columns.reverse();
        }
        let function = self.0.state.borrow().column_drop.clone();
        let admits = |left: &Option<TreeViewColumn>, right: Option<&TreeViewColumn>| {
            function.as_ref().is_none_or(|function| {
                function(&TreeColumnDropRequest {
                    view: self.clone(),
                    column: column.clone(),
                    left: left.clone(),
                    right: right.cloned(),
                })
            })
        };
        let is_column = |candidate: &Option<TreeViewColumn>| {
            candidate
                .as_ref()
                .is_some_and(|candidate| Self::same_column(candidate, column))
        };
        let mut slots = Vec::new();
        let mut left: Option<TreeViewColumn> = None;
        for current in columns.into_iter().filter(TreeViewColumn::get_visible) {
            if !is_column(&left)
                && !Self::same_column(&current, column)
                && !admits(&left, Some(&current))
            {
                left = Some(current);
                continue;
            }
            slots.push(TreeColumnReorder {
                left: left.clone(),
                right: Some(current.clone()),
                left_align: 0,
                right_align: 0,
            });
            left = Some(current);
        }
        if function.is_none() || !is_column(&left) && admits(&left, None) {
            slots.push(TreeColumnReorder {
                left,
                right: None,
                left_align: 0,
                right_align: 0,
            });
        }
        let own_place_only = slots.len() == 2
            && slots[0]
                .right
                .as_ref()
                .is_some_and(|right| Self::same_column(right, column))
            && is_column(&slots[1].left);
        if slots.len() < 2 || own_place_only {
            return Ok(Vec::new());
        }
        let dead = TREE_COLUMN_DRAG_DEAD_MULTIPLIER * i64::from(allocation.header_height);
        let header_width = i64::from(allocation.content_width.max(allocation.bounds.width()));
        let mut edge = -dead;
        for index in 0..slots.len() {
            slots[index].left_align = edge;
            edge = match (slots[index].right.as_ref(), slots.get(index + 1)) {
                (Some(right), Some(next)) => {
                    let left = next.left.as_ref().ok_or(TreeViewError::InvalidValue)?;
                    (i64::from(left.get_x_offset())
                        + i64::from(left.get_width())
                        + i64::from(right.get_x_offset()))
                        / 2
                }
                _ => header_width + dead,
            };
            slots[index].right_align = edge;
        }
        Ok(slots)
    }

    // The active drag's insertion point: a marker over the header at the boundary of the
    // selected slot.
    fn paint_column_drag(
        &self,
        paint: &mut CellPaint,
        allocation: &TreeViewAllocation,
        context: &CellRenderContext,
    ) -> Result<(), TreeViewError> {
        let boundary = {
            let drag = self.0.column_drag.borrow();
            let Some(slot) = drag
                .as_ref()
                .filter(|drag| drag.active)
                .and_then(|drag| drag.current.and_then(|index| drag.slots.get(index)))
            else {
                return Ok(());
            };
            match (&slot.right, &slot.left) {
                (Some(right), _) => i64::from(right.get_x_offset()),
                (None, Some(left)) => i64::from(left.get_x_offset()) + i64::from(left.get_width()),
                (None, None) => return Ok(()),
            }
        };
        if allocation.header_height == 0 {
            return Ok(());
        }
        let x = boundary
            - i64::from(whole_pixel(self.get_hadjustment().get_value())?)
            - i64::from(TREE_COLUMN_DROP_MARKER_WIDTH / 2);
        let header = PixelRect::new(
            allocation.bounds.x(),
            allocation.bounds.y(),
            allocation.bounds.width(),
            allocation.header_height,
        )
        .map_err(service)?;
        let clip = crate::vector_render::VectorClipRect::from_rect(header).map_err(service)?;
        let marker = PixelRect::new(
            allocation.bounds.x() + x,
            allocation.bounds.y(),
            TREE_COLUMN_DROP_MARKER_WIDTH,
            allocation.header_height,
        )
        .map_err(service)?;
        append_tree_rectangle(paint, marker, context.style.normal.border, context, clip)
    }

    pub fn header_resize_active(&self) -> bool {
        self.0.header_resize.borrow().is_some()
    }

    pub fn end_header_resize(&self) -> bool {
        self.0.header_resize.take().is_some()
    }

    /// Starts resizing the resizable column whose header edge is within the grab width of x.
    /// Coordinates are local to the view allocation; grabs and cursors stay with the backend.
    pub fn begin_header_resize_at(&self, x: i64, y: i64) -> Result<bool, TreeViewError> {
        self.widget().ensure_interactive().map_err(service)?;
        if self.header_resize_active() {
            return Ok(false);
        }
        let Some((column, direction)) = self.header_resize_column_at(x, y)? else {
            return Ok(false);
        };
        let original_width = column.get_width();
        *self.0.header_resize.borrow_mut() = Some(TreeHeaderResize {
            column,
            origin_x: x,
            original_width,
            direction,
        });
        self.end_rubber_band();
        self.0.column_drag.take();
        Ok(true)
    }

    /// Fixes the dragged column at its original width plus the pointer travel and relayouts;
    /// any failure ends the resize.
    pub fn update_header_resize(&self, x: i64) -> Result<(), TreeViewError> {
        let drag = self
            .0
            .header_resize
            .borrow()
            .clone()
            .ok_or(TreeViewError::MissingAllocation)?;
        let result = (|| {
            if !drag.column.get_resizable()
                || !drag.column.get_visible()
                || !self.get_headers_visible()
                || !self.owns_column(&drag.column)
            {
                return Err(TreeViewError::InvalidValue);
            }
            let delta = x - drag.origin_x;
            let width = match drag.direction {
                WidgetLayoutDirection::LeftToRight => i64::from(drag.original_width) + delta,
                WidgetLayoutDirection::RightToLeft => i64::from(drag.original_width) - delta,
            };
            drag.column
                .set_fixed_width(narrow(width.max(0))?)
                .map_err(service)?;
            drag.column.set_expand(false);
            let frame = self
                .0
                .frame
                .borrow()
                .clone()
                .ok_or(TreeViewError::MissingAllocation)?;
            self.layout_frame(&frame)?;
            Ok(())
        })();
        if result.is_err() {
            self.end_header_resize();
        }
        result
    }
}

// Captures primary-button presses on header edges and drives the resize.
struct TreeHeaderResizeController(WeakTreeView);

impl EventControllerClass for TreeHeaderResizeController {
    fn handle_event(&self, _: &EventController, event: &GdkEvent) -> Result<bool, ControllerError> {
        let Some(view) = self.0.upgrade() else {
            return Ok(false);
        };
        let result = (|| match event.get_event_type() {
            GdkEventType::ButtonRelease if event.get_button() == Some(1) => {
                let dragged = view.end_column_drag()?;
                Ok(view.end_header_resize() || dragged)
            }
            GdkEventType::GrabBroken => {
                view.0.column_drag.take();
                Ok(view.end_header_resize())
            }
            GdkEventType::DoubleButtonPress if event.get_button() == Some(1) => {
                match event_point(event)? {
                    Some((x, y)) => view.autosize_header_column_at(x, y),
                    None => Ok(false),
                }
            }
            GdkEventType::ButtonPress if event.get_button() == Some(1) => match event_point(event)?
            {
                Some((x, y)) => {
                    if view.begin_header_resize_at(x, y)? {
                        return Ok(true);
                    }
                    view.begin_column_drag_at(x, y)?;
                    Ok(false)
                }
                None => Ok(false),
            },
            GdkEventType::MotionNotify if view.header_resize_active() => {
                let Some((x, _)) = event_point(event)? else {
                    return Ok(false);
                };
                view.update_header_resize(x)?;
                Ok(true)
            }
            GdkEventType::MotionNotify => {
                let Some((x, y)) = event_point(event)? else {
                    return Ok(false);
                };
                view.forward(view.update_header_cursor(x, y));
                view.update_column_drag(x, y)
            }
            _ => Ok(false),
        })();
        Ok(result.unwrap_or_else(|error| {
            view.forward(Err(error));
            true
        }))
    }

    fn reset(&self, _: &EventController) -> Result<(), ControllerError> {
        if let Some(view) = self.0.upgrade() {
            view.end_header_resize();
            view.0.column_drag.take();
        }
        Ok(())
    }
}

#[cfg(test)]
mod branch_tests {
    use super::*;

    #[test]
    fn default_tree_has_connected_branches_and_distinct_nested_arrow_targets() {
        let tree = TreeView::new().unwrap();
        assert!(tree.get_show_expanders());
        assert!(tree.get_enable_tree_lines());
        let root = tree.expander_slot(1, 200).unwrap();
        let child = tree.expander_slot(2, 200).unwrap();
        assert!(!root.is_empty());
        assert_eq!(root.end, child.start);
        assert_eq!(tree.expander_slot(3, 200).unwrap().start, child.end);
        tree.set_enable_tree_lines(false).unwrap();
        assert!(tree.get_show_expanders());
    }
}
