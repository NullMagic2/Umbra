//! Module: hex_toolkit.icon_view
//! Purpose: Own model-backed icon cells, wrapping geometry, selection and local actions.
//! Created: 2026-10-26
//! Architecture: FlowBox supplies the widget, its own GdkWindow and adjustments; items are
//! plain records (selection, accessible) laid out, hit-tested and drawn through the view's
//! CellArea with per-row contexts, as GTK does. IconView owns presses (double-click test,
//! rubber band, cell activation), key bindings, cursor and action signals. Managed renderers
//! are packed into the area; disposal releases the area and its context.
//! Provenance: GTK3.24 IconView API and GTK contributors, LGPL-2.0-or-later.

use crate::adjustment::Adjustment;
use crate::box_layout::BoxOrientation;
use crate::cell_area::{CellArea, CellAreaBox, CellAreaContext, CellFocusDirection};
use crate::cell_renderer::{
    CellPaint, CellRenderContext, CellRenderer, CellRendererFlags, CellRendererPixbuf,
    CellRendererText, CellValue,
};
use crate::column_store::{
    ColumnIter, ColumnModel, ColumnSignalKind, ColumnType, TREE_MODEL_ROW_TARGET,
    TreeDragSelectionData, tree_get_row_drag_data, tree_set_row_drag_data,
};
use crate::context::RuntimeTimer;
use crate::event_controller::{
    ControllerError, ControllerKeyEvent, EventController, EventControllerClass, EventControllerKey,
    PropagationPhase,
};
use crate::flow_box::{FlowBox, FlowBoxClass, FlowBoxError, FlowBoxMovementStep, selection_masks};
use crate::gdk_drag::GdkDragAction;
use crate::gdk_event::{GdkEvent, GdkEventType};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::legacy_style::{StylePrimitive, StyleRenderRequest};
use crate::list_selection::ListSelectionMode;
use crate::selection_data::{SelectionFormat, SelectionTarget, SelectionTargetEntry};
use crate::signal::{HandlerId, Signal};
use crate::tree_path::TreePath;
use crate::widget::{WidgetDragDataContext, WidgetError, WidgetFocusDirection, WidgetState};
use crate::widget_layout::{WidgetAxisSize, WidgetLayoutAxis, WidgetLayoutDirection};
use crate::widget_object::{OwnedWidget, WidgetObject};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::rc::{Rc, Weak};

const DEFAULT_ICON_PADDING: u32 = 6;
const DEFAULT_ICON_MARGIN: u32 = 6;
const DEFAULT_ICON_SPACING: u32 = 6;
const ICON_VIEW_STYLE_CLASS: &str = "view";
const ICON_RUBBER_BAND_NODE: &str = "rubberband";
const ICON_DROP_MARKER_WIDTH: u32 = 2;
const ICON_DROP_MARKER_OVERHANG: i64 = 1;
const ICON_DROP_REGION_PARTS: i64 = 4;
const ICON_DROP_FAR_PART: i64 = 3;
const ICON_SCROLL_STEP_FRACTION: f64 = 0.1;
const ICON_SCROLL_PAGE_FRACTION: f64 = 0.9;
const ICON_CELL_CENTER_ALIGNMENT: f32 = 0.5;
const ICON_CELL_ALIGNMENT_CENTER: i32 = 1;
const ICON_CELL_WRAP_WORD_CHARACTER: i32 = 2;
const ICON_TEXT_MINIMUM_WRAP_WIDTH: i64 = 50;
/// The invalid request a failed measurement reports; the error is kept for the caller.
const FAILED_ICON_REQUEST: WidgetAxisSize = WidgetAxisSize {
    minimum: -1,
    natural: -1,
};
// GTK's drag autoscroll interval and the edge band in item paddings; row data is read from the
// XDND selection.
const ICON_DRAG_SCROLL_INTERVAL_MS: u64 = 50;
const ICON_DRAG_SCROLL_EDGE_PADDINGS: i64 = 2;
const ICON_MODEL_SIGNALS: [ColumnSignalKind; 5] = [
    ColumnSignalKind::RowChanged,
    ColumnSignalKind::RowDeleted,
    ColumnSignalKind::RowInserted,
    ColumnSignalKind::RowsReordered,
    ColumnSignalKind::RowHasChildToggled,
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum IconViewError {
    Destroyed,
    MissingModel,
    InvalidPath,
    InvalidColumn,
    InvalidValue,
    StaleOperation,
    MissingAllocation,
    Unsupported,
    Source(String),
}

impl fmt::Display for IconViewError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "icon view operation failed: {self:?}")
    }
}

impl std::error::Error for IconViewError {}

fn source(error: impl fmt::Display) -> IconViewError {
    IconViewError::Source(error.to_string())
}

pub struct IconViewItemEvent {
    pub view: IconView,
    pub model: ColumnModel,
    pub path: TreePath,
    pub iter: ColumnIter,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconViewAction {
    SelectAll,
    UnselectAll,
    SelectCursorItem,
    ToggleCursorItem,
    ActivateCursorItem,
    MoveCursor,
}

/// One action-signal emission; step and count are the move-cursor arguments and are
/// ignored by the other actions.
#[derive(Clone)]
pub struct IconViewActionRequest {
    pub view: IconView,
    pub action: IconViewAction,
    pub step: FlowBoxMovementStep,
    pub count: i32,
}

struct ActiveIconAction {
    action: IconViewAction,
    stopped: Cell<bool>,
}

// One item to paint: its layout entry, row context and focus flags.
struct IconPaintItem<'a> {
    allocated: &'a IconViewItemAllocation,
    context: &'a CellAreaContext,
    focused: bool,
    draw_focus: bool,
}

#[derive(Clone, Copy, Default)]
struct CursorModifiers {
    extend: bool,
    modify: bool,
}

pub trait IconViewClass {
    fn item_activated(&self, _event: &IconViewItemEvent) {}

    fn selection_changed(&self, _view: &IconView) {}

    fn select_all(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }

    fn unselect_all(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }

    fn select_cursor_item(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }

    fn toggle_cursor_item(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }

    fn activate_cursor_item(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }

    fn move_cursor(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        request.view.default_action(request)
    }
}

struct DefaultIconClass;

impl IconViewClass for DefaultIconClass {}

// Items never take focus: like GTK's container default, the focusable view grabs focus
// once and lets it move on when it already has it.
struct IconFlowClass(RefCell<WeakIconView>);

impl FlowBoxClass for IconFlowClass {
    // Widget-driven allocation runs the IconView grid layout with the last render context, or
    // with the view's own style and inherited text services, as GTK cells use the owner's.
    fn size_allocate(&self, _: &FlowBox, allocation: GdkRectangle) -> bool {
        let Some(view) = self.0.borrow().upgrade() else {
            return false;
        };
        let known = view.0.frame_context.borrow().clone();
        let Some(host) = known.or_else(|| CellRenderContext::for_widget(&view.widget()).ok())
        else {
            return false;
        };
        let bounds = match PixelRect::new(
            allocation.x.into(),
            allocation.y.into(),
            allocation.width.max(0).unsigned_abs(),
            allocation.height.max(0).unsigned_abs(),
        ) {
            Ok(bounds) => bounds,
            Err(error) => {
                view.record(source(error));
                return true;
            }
        };
        if let Err(error) = view.allocate(&host, bounds) {
            view.record(error);
        }
        true
    }

    // The IconView request replaces the flow request; a failure is kept for the caller.
    fn measure(
        &self,
        _: &FlowBox,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Option<WidgetAxisSize> {
        let view = self.0.borrow().upgrade()?;
        match view.request(axis, for_size) {
            Ok(request) => request,
            Err(error) => {
                view.record(error);
                Some(FAILED_ICON_REQUEST)
            }
        }
    }

    fn draw(&self, _: &FlowBox, draw: &crate::widget::WidgetDraw) -> Option<bool> {
        let view = self.0.borrow().upgrade()?;
        if let Err(error) = view.draw_view(draw) {
            view.record(error);
        }
        Some(false)
    }

    fn focus(&self, flow: &FlowBox, _: WidgetFocusDirection) -> Result<bool, FlowBoxError> {
        let widget = flow.widget();
        if !widget.can_focus() || widget.has_focus() {
            return Ok(false);
        }
        widget.grab_focus()?;
        Ok(true)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum IconViewDropPosition {
    #[default]
    NoDrop,
    Into,
    Left,
    Right,
    Above,
    Below,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IconViewProperty {
    ActivateOnSingleClick,
    CellArea,
    ColumnSpacing,
    Columns,
    ItemOrientation,
    ItemPadding,
    ItemWidth,
    Margin,
    Model,
    RowSpacing,
    SelectionMode,
    Spacing,
    TextColumn,
    MarkupColumn,
    TooltipColumn,
    PixbufColumn,
    Reorderable,
}

impl IconViewProperty {
    /// The GObject property name its widget notify carries.
    pub fn name(self) -> &'static str {
        match self {
            Self::ActivateOnSingleClick => "activate-on-single-click",
            Self::CellArea => "cell-area",
            Self::ColumnSpacing => "column-spacing",
            Self::Columns => "columns",
            Self::ItemOrientation => "item-orientation",
            Self::ItemPadding => "item-padding",
            Self::ItemWidth => "item-width",
            Self::Margin => "margin",
            Self::Model => "model",
            Self::RowSpacing => "row-spacing",
            Self::SelectionMode => "selection-mode",
            Self::Spacing => "spacing",
            Self::TextColumn => "text-column",
            Self::MarkupColumn => "markup-column",
            Self::TooltipColumn => "tooltip-column",
            Self::PixbufColumn => "pixbuf-column",
            Self::Reorderable => "reorderable",
        }
    }
}

#[derive(Clone)]
pub enum IconViewValue {
    Bool(bool),
    I32(i32),
    Orientation(BoxOrientation),
    SelectionMode(ListSelectionMode),
    Model(Option<ColumnModel>),
    Area(Option<CellArea>),
}

#[derive(Clone)]
pub struct IconViewPropertyChange {
    pub property: IconViewProperty,
    pub value: IconViewValue,
}

/// GtkIconViewItem: a plain record per model row, laid out and drawn through the view's cell
/// area. The record is shared by clones; its accessible is created on first query.
#[derive(Clone)]
struct Item {
    iter: ColumnIter,
    record: Rc<ItemRecord>,
}

#[derive(Default)]
struct ItemRecord {
    selected: Cell<bool>,
    selected_before_rubberband: Cell<bool>,
    accessible: RefCell<Option<crate::accessibility::Accessible>>,
}

impl Item {
    fn new(iter: ColumnIter) -> Self {
        Self {
            iter,
            record: Rc::new(ItemRecord::default()),
        }
    }

    fn is_selected(&self) -> bool {
        self.record.selected.get()
    }
}

// GtkIconViewItemAccessible selection: an item accessible answers from its record.
struct IconItemAccessibleClass(Weak<ItemRecord>);

impl crate::accessibility::AccessibleClass for IconItemAccessibleClass {
    fn is_selected(
        &self,
        _: &crate::accessibility::Accessible,
    ) -> Result<bool, crate::accessibility::CellAccessibleError> {
        Ok(self.0.upgrade().is_some_and(|record| record.selected.get()))
    }
}

/// gtk_icon_view_start_rubberbanding: the band from the press point to the pointer, in bin
/// coordinates, and its rubberband CSS node.
struct IconRubberBand {
    start: (i64, i64),
    end: (i64, i64),
    node: crate::style_context::StyleContext,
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

#[derive(Clone, Copy)]
struct IconViewScrollRequest {
    iter: ColumnIter,
    alignment: Option<(f32, f32)>,
}

// gtk_icon_view_compute_n_items_for_size: how many items fit along one axis when every item
// takes its natural (min) or minimum (max) size, and the padded-out item size for each count.
struct IconItemFit {
    min_items: i64,
    min_item_size: i64,
    max_items: i64,
    max_item_size: i64,
}

#[derive(Clone)]
pub struct IconViewItemAllocation {
    pub iter: ColumnIter,
    pub background: PixelRect,
    pub cell: PixelRect,
    pub row: usize,
    pub column: usize,
}

/// Item rectangles in frame coordinates; bounds is the widget allocation and the content
/// size is the laid-out width and height before scrolling, as GTK's bin window holds them.
#[derive(Clone)]
pub struct IconViewAllocation {
    pub bounds: PixelRect,
    pub items: Vec<IconViewItemAllocation>,
    pub content_width: u32,
    pub content_height: u32,
}

#[derive(Clone)]
pub struct IconViewDragConfiguration {
    pub start_button_mask: u32,
    pub targets: crate::selection_data::SelectionTargetList,
    pub actions: crate::gdk_drag::GdkDragActions,
}

/// GTK's gtk-icon-view-source-row: the dragged model row, tracked through reorders, bound to
/// the drag context that the view began from its own motion handler.
pub struct IconViewModelDrag {
    model: ColumnModel,
    iter: ColumnIter,
    context: crate::widget::WeakWidgetDragContext,
}

impl IconViewModelDrag {
    pub fn source_path(&self) -> Result<TreePath, IconViewError> {
        if !self.model.iter_is_valid(&self.iter) {
            return Err(IconViewError::StaleOperation);
        }
        self.model.get_path(&self.iter).map_err(source)
    }
}

// GTK's gtk-icon-view-dest-row: the drop row recorded by drag-drop, the empty-view case and
// whether the data goes after the row.
#[derive(Clone, Copy)]
struct IconDestRow {
    iter: Option<ColumnIter>,
    empty_view_drop: bool,
    drop_append_mode: bool,
}

/// Destination state GTK keeps on the drag context: the action a motion data request waits
/// for, the last status action (the selected action) and the drop row.
#[derive(Default)]
struct IconDropRecord {
    context: Option<IconDropBinding>,
    status_pending: Option<GdkDragAction>,
    status: Option<GdkDragAction>,
    dest_row: Option<IconDestRow>,
}

/// The drag a destination record belongs to: a native XDND drop, or an in-process source
/// context dispatched directly; held weakly so the record never keeps a drag alive.
enum IconDropBinding {
    Source(crate::widget::WeakWidgetDragContext),
    Destination(crate::gdk_drag::WeakGdkDropContext),
}

impl IconDropBinding {
    fn new(context: &WidgetDragDataContext) -> Self {
        match context {
            WidgetDragDataContext::Source(drag) => Self::Source(drag.downgrade()),
            WidgetDragDataContext::Destination(drop) => Self::Destination(drop.downgrade()),
        }
    }

    fn matches(&self, context: &WidgetDragDataContext) -> bool {
        match (self, context) {
            (Self::Source(bound), WidgetDragDataContext::Source(drag)) => {
                bound.same_context(drag.native())
            }
            (Self::Destination(bound), WidgetDragDataContext::Destination(drop)) => bound
                .upgrade()
                .is_some_and(|bound| bound.same_context(drop)),
            _ => false,
        }
    }
}

fn row_target() -> Result<SelectionTarget, IconViewError> {
    SelectionTarget::new(TREE_MODEL_ROW_TARGET).map_err(source)
}

impl IconView {
    pub fn model_drag_source(&self) -> Option<IconViewDragConfiguration> {
        self.0.state.borrow().drag_source.clone()
    }

    pub fn model_drag_dest(&self) -> Option<IconViewDragConfiguration> {
        self.0.state.borrow().drag_dest.clone()
    }

    /// gtk_icon_view_enable_model_drag_source: a drag site without start buttons, since the view
    /// begins row drags from its own motion handler; reorderable turns off.
    pub fn enable_model_drag_source(
        &self,
        start_button_mask: u32,
        targets: &[SelectionTargetEntry],
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let widget = self.widget();
        widget.ensure_live().map_err(source)?;
        widget
            .drag_source_set(0, targets, actions)
            .map_err(source)?;
        self.0.state.borrow_mut().drag_source = Some(IconViewDragConfiguration {
            start_button_mask,
            targets: crate::selection_data::SelectionTargetList::from_table(targets),
            actions,
        });
        self.unset_reorderable();
        Ok(())
    }

    /// gtk_icon_view_enable_model_drag_dest: a drop site without default behavior, handled by
    /// the view's drag-motion, drag-drop and drag-data-received; reorderable turns off.
    pub fn enable_model_drag_dest(
        &self,
        targets: &[SelectionTargetEntry],
        actions: crate::gdk_drag::GdkDragActions,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let widget = self.widget();
        widget.ensure_live().map_err(source)?;
        let defaults = crate::widget::WidgetDragDefaults::default();
        widget
            .drag_dest_set(defaults, Some(targets), actions)
            .map_err(source)?;
        self.0.state.borrow_mut().drag_dest = Some(IconViewDragConfiguration {
            start_button_mask: 0,
            targets: crate::selection_data::SelectionTargetList::from_table(targets),
            actions,
        });
        self.unset_reorderable();
        Ok(())
    }

    pub fn unset_model_drag_source(&self) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let widget = self.widget();
        widget.ensure_live().map_err(source)?;
        if self.0.state.borrow_mut().drag_source.take().is_some() {
            widget.drag_source_unset().map_err(source)?;
        }
        self.unset_reorderable();
        Ok(())
    }

    pub fn unset_model_drag_dest(&self) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let widget = self.widget();
        widget.ensure_live().map_err(source)?;
        if self.0.state.borrow_mut().drag_dest.take().is_some() {
            widget.drag_dest_unset().map_err(source)?;
        }
        self.unset_reorderable();
        Ok(())
    }

    fn unset_reorderable(&self) {
        let was_reorderable = std::mem::replace(&mut self.0.state.borrow_mut().reorderable, false);
        if was_reorderable {
            self.notify(IconViewProperty::Reorderable);
        }
    }

    fn event_bin_point(
        &self,
        point: crate::gdk_event::GdkEventPoint,
    ) -> Result<(i64, i64), IconViewError> {
        if !point.x.is_finite() || !point.y.is_finite() {
            return Err(IconViewError::InvalidValue);
        }
        self.convert_widget_to_bin_window_coords(point.x.trunc() as i64, point.y.trunc() as i64)
    }

    // gtk_icon_view_button_press: select by mode, activate an activatable cell, rubber band on
    // empty space; GDK's double-press test runs on the view's own presses.
    fn press_item(&self, event: &GdkEvent) -> Result<(), IconViewError> {
        let (Some(button), Some(point)) = (event.get_button(), event.get_coords()) else {
            return Ok(());
        };
        let laid_out = self.0.state.borrow().allocation.is_some();
        let Some(model) = self.get_model().filter(|_| laid_out) else {
            return Ok(());
        };
        if button != crate::gdk_event::GDK_BUTTON_PRIMARY
            || event.get_event_type() == GdkEventType::DoubleButtonPress
        {
            return Ok(());
        }
        let widget = self.widget();
        if widget.can_focus() && !widget.has_focus() {
            widget.grab_focus().map_err(source)?;
        }
        let (x, y) = self.event_bin_point(point)?;
        let state = event.get_state().unwrap_or(0);
        let masks = selection_masks(&widget);
        let extend = state & masks.extend == masks.extend;
        let modify = state & masks.modify == masks.modify;
        let mode = self.get_selection_mode();
        let cell = self.item_at_coords(x, y, true)?.and_then(|(_, cell)| cell);
        let target = self
            .item_at_coords(x, y, false)?
            .and_then(|(allocated, _)| Some((self.item_for(allocated.iter)?, allocated)))
            .filter(|(item, _)| cell.is_some() || item.is_selected());
        let mut dirty = false;
        match &target {
            Some((item, allocated)) => {
                let cursor_cell = cell.clone().filter(CellRenderer::is_activatable);
                self.scroll_to_item(item.iter, None)?;
                if mode == ListSelectionMode::None {
                    self.set_cursor_item(item.iter, cursor_cell.as_ref())?;
                } else if mode == ListSelectionMode::Multiple && extend {
                    dirty = self.unselect_all_internal()?;
                    self.set_cursor_item(item.iter, cursor_cell.as_ref())?;
                    dirty |= self.select_from_anchor(item, allocated)?;
                } else {
                    let selected = item.is_selected();
                    let toggles = mode == ListSelectionMode::Multiple
                        || (mode == ListSelectionMode::Single && selected);
                    if toggles && modify {
                        dirty |= self.set_item_selected(item, !selected)?;
                    } else {
                        dirty |= self.unselect_all_internal()?;
                        dirty |= self.set_item_selected(item, true)?;
                    }
                    self.set_cursor_item(item.iter, cursor_cell.as_ref())?;
                    self.0.state.borrow_mut().anchor = Some(item.iter);
                }
                self.0.state.borrow_mut().last_single_clicked = Some(item.iter);
                self.stop_editing()?;
                if cursor_cell.is_some() {
                    self.activate_item(item, false)?;
                }
            }
            None => {
                if mode != ListSelectionMode::Browse && !modify {
                    dirty = self.unselect_all_internal()?;
                }
                if mode == ListSelectionMode::Multiple {
                    self.start_rubber_band(x, y)?;
                }
            }
        }
        self.0.state.borrow_mut().draw_focus = false;
        if dirty {
            self.selection_changed();
        }
        if self.second_press(event.get_time(), x, y) {
            self.double_press(&model, x, y)?;
        }
        Ok(())
    }

    // The GDK_2BUTTON_PRESS branch: without activate-on-single-click, a second press on the
    // item of the last single press activates it; the press record is cleared either way.
    fn double_press(&self, model: &ColumnModel, x: i64, y: i64) -> Result<(), IconViewError> {
        let hit = self.item_at_coords(x, y, false)?.map(|(item, _)| item.iter);
        let first = self.0.state.borrow_mut().last_single_clicked.take();
        self.0.pressed_button.set(None);
        if let (false, Some(iter)) = (self.get_activate_on_single_click(), hit) {
            if first == Some(iter) {
                self.item_activated(&model.get_path(&iter).map_err(source)?)?;
            }
        }
        Ok(())
    }

    // GDK's double-click test on first-press events: within gtk-double-click-time and
    // gtk-double-click-distance of the last unmatched press; a match forgets that press.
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

    // gtk_icon_view_select_all_between from the anchor (or a new anchor) to the pressed item.
    fn select_from_anchor(
        &self,
        item: &Item,
        allocated: &IconViewItemAllocation,
    ) -> Result<bool, IconViewError> {
        let layout = self.layout_items();
        let anchor = self.0.state.borrow().anchor;
        let anchor = anchor
            .and_then(|anchor| layout.iter().find(|other| other.iter == anchor))
            .cloned();
        let Some(anchor) = anchor else {
            self.0.state.borrow_mut().anchor = Some(item.iter);
            return self.set_item_selected(item, true);
        };
        let rows = anchor.row.min(allocated.row)..=anchor.row.max(allocated.row);
        let columns = anchor.column.min(allocated.column)..=anchor.column.max(allocated.column);
        let mut dirty = false;
        for other in &layout {
            if rows.contains(&other.row) && columns.contains(&other.column) {
                if let Some(other) = self.item_for(other.iter) {
                    dirty |= self.set_item_selected(&other, true)?;
                }
            }
        }
        Ok(dirty)
    }

    // gtk_icon_view_start_rubberbanding: items remember their selection and the band starts
    // at the press point with its rubberband CSS node.
    fn start_rubber_band(&self, x: i64, y: i64) -> Result<(), IconViewError> {
        if self.0.rubber_band.borrow().is_some() {
            return Ok(());
        }
        for item in &self.0.state.borrow().items {
            item.record
                .selected_before_rubberband
                .set(item.record.selected.get());
        }
        let parent = self.widget().get_style_context().map_err(source)?;
        let node = crate::style_context::StyleContext::new(
            &self.widget(),
            ICON_RUBBER_BAND_NODE,
            None,
            &[],
            parent.get_state().css_state(),
        )
        .map_err(source)?;
        node.set_parent(Some(&parent)).map_err(source)?;
        self.0.rubber_band.replace(Some(IconRubberBand {
            start: (x, y),
            end: (x, y),
            node,
        }));
        Ok(())
    }

    // gtk_icon_view_update_rubberband: the band end follows the pointer clamped at the bin
    // origin; every item whose cells meet the band flips from its selection before the band.
    fn update_rubber_band(&self, x: i64, y: i64) -> Result<(), IconViewError> {
        let band = {
            let mut band = self.0.rubber_band.borrow_mut();
            let Some(band) = band.as_mut() else {
                return Ok(());
            };
            band.end = (x.max(0), y.max(0));
            (band.start, band.end)
        };
        let ((x1, y1), (x2, y2)) = band;
        let rect = (x1.min(x2), y1.min(y2), x1.abs_diff(x2), y1.abs_diff(y2));
        let layout = self.stored_layout()?;
        let mut dirty = false;
        for allocated in &layout.items {
            let Some(item) = self.item_for(allocated.iter) else {
                continue;
            };
            let inside = self.item_hit_test(&layout, allocated, rect)?;
            let selected = inside ^ item.record.selected_before_rubberband.get();
            dirty |= self.set_item_selected(&item, selected)?;
        }
        self.widget().queue_draw().map_err(source)?;
        if dirty {
            self.selection_changed();
        }
        Ok(())
    }

    // gtk_icon_view_item_hit_test: the band (bin coordinates) must overlap the item's cell area
    // and the allocation of one of its cells.
    fn item_hit_test(
        &self,
        layout: &IconViewAllocation,
        allocated: &IconViewItemAllocation,
        (x, y, width, height): (i64, i64, u64, u64),
    ) -> Result<bool, IconViewError> {
        let to_i64 = |value: u64| i64::try_from(value).map_err(|_| IconViewError::InvalidValue);
        let (width, height) = (to_i64(width)?, to_i64(height)?);
        let (origin_x, origin_y) = (layout.bounds.x(), layout.bounds.y());
        let overlaps = |rect: PixelRect| {
            let (left, top) = (rect.x() - origin_x, rect.y() - origin_y);
            let right = left + i64::from(rect.width());
            let bottom = top + i64::from(rect.height());
            (x + width).min(right) - x.max(left) > 0 && (y + height).min(bottom) - y.max(top) > 0
        };
        if !overlaps(allocated.cell) {
            return Ok(false);
        }
        let context = self
            .0
            .state
            .borrow()
            .row_contexts
            .get(allocated.row)
            .cloned();
        let host = self.0.frame_context.borrow().clone();
        let (Some(context), Some(host)) = (context, host) else {
            return Ok(false);
        };
        self.apply_item(&allocated.iter)?;
        let area = self.area()?;
        for renderer in area.layout().get_cells() {
            let found = area
                .get_cell_allocation(&context, &host, &renderer, allocated.cell)
                .map_err(source)?;
            if found.is_some_and(overlaps) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    // gtk_icon_view_stop_rubberbanding: the band ends without touching the selection.
    fn stop_rubber_band(&self) -> Result<(), IconViewError> {
        if self.0.rubber_band.take().is_some() {
            self.widget().queue_draw().map_err(source)?;
        }
        Ok(())
    }

    // gtk_icon_view_button_press saves a primary press on an item (on a cell, or anywhere in a
    // selected item) for a later drag; button_release forgets it and stops autoscroll.
    fn track_drag_press(&self, event: &GdkEvent) -> Result<(), IconViewError> {
        let (Some(button), Some(point)) = (event.get_button(), event.get_coords()) else {
            return Ok(());
        };
        if event.get_event_type() == GdkEventType::ButtonRelease {
            if self.0.pressed_button.get() == Some(button) {
                self.0.pressed_button.set(None);
            }
            self.stop_rubber_band()?;
            self.remove_scroll_timeout();
            return self.release_item(event, button, point);
        }
        let laid_out = self.0.state.borrow().allocation.is_some();
        if button != crate::gdk_event::GDK_BUTTON_PRIMARY
            || self.0.pressed_button.get().is_some()
            || self.get_model().is_none()
            || !laid_out
        {
            return Ok(());
        }
        let (x, y) = self.event_bin_point(point)?;
        let Some((item, _)) = self.item_at_coords(x, y, false)? else {
            return Ok(());
        };
        let on_cell = self.item_at_coords(x, y, true)?.is_some();
        let selected = self
            .item_for(item.iter)
            .is_some_and(|item| item.is_selected());
        if on_cell || selected {
            self.0.pressed_button.set(Some(button));
            self.0.press_start.set((x, y));
        }
        Ok(())
    }

    // gtk_icon_view_motion: a rubber band follows the pointer, else a saved press may begin a
    // drag.
    fn motion(&self, event: &GdkEvent) -> Result<bool, IconViewError> {
        if self.0.rubber_band.borrow().is_none() {
            return self.maybe_begin_drag(event);
        }
        let Some(point) = event.get_coords() else {
            return Ok(false);
        };
        let (x, y) = self.event_bin_point(point)?;
        self.update_rubber_band(x, y)?;
        Ok(true)
    }

    // gtk_icon_view_button_release: with activate-on-single-click, a plain primary release on
    // the item of the last single press activates it; the press record is cleared.
    fn release_item(
        &self,
        event: &GdkEvent,
        button: u32,
        point: crate::gdk_event::GdkEventPoint,
    ) -> Result<(), IconViewError> {
        let state = event.get_state().unwrap_or(0);
        let plain = state & (crate::accelerator::ACCEL_SHIFT | crate::accelerator::ACCEL_CONTROL);
        let last = self.0.state.borrow().last_single_clicked;
        let (Some(first), true) = (last, self.get_activate_on_single_click()) else {
            return Ok(());
        };
        if button != crate::gdk_event::GDK_BUTTON_PRIMARY || plain != 0 {
            return Ok(());
        }
        self.0.state.borrow_mut().last_single_clicked = None;
        let laid_out = self.0.state.borrow().allocation.is_some();
        let Some(model) = self.get_model().filter(|_| laid_out) else {
            return Ok(());
        };
        let (x, y) = self.event_bin_point(point)?;
        let hit = self.item_at_coords(x, y, false)?.map(|(item, _)| item.iter);
        if hit == Some(first) {
            self.item_activated(&model.get_path(&first).map_err(source)?)?;
        }
        Ok(())
    }

    // gtk_icon_view_maybe_begin_drag: past the threshold from the saved press, a draggable row
    // under the press point begins a site drag; the row is recorded on the drag once begun.
    fn maybe_begin_drag(&self, event: &GdkEvent) -> Result<bool, IconViewError> {
        let Some(configuration) = self.model_drag_source() else {
            return Ok(false);
        };
        let (Some(button), Some(point)) = (self.0.pressed_button.get(), event.get_coords()) else {
            return Ok(false);
        };
        let narrow = |value: i64| i32::try_from(value).map_err(|_| IconViewError::InvalidValue);
        let (x, y) = self.event_bin_point(point)?;
        let (start_x, start_y) = self.0.press_start.get();
        let widget = self.widget();
        let passed = widget
            .drag_check_threshold(narrow(start_x)?, narrow(start_y)?, narrow(x)?, narrow(y)?)
            .map_err(source)?;
        let Some(model) = self.get_model().filter(|_| passed) else {
            return Ok(false);
        };
        self.0.pressed_button.set(None);
        let Some(path) = self.get_path_at_pos(start_x, start_y)? else {
            return Ok(false);
        };
        if !model.row_draggable(&path).map_err(source)? {
            return Ok(false);
        }
        let (_, iter) = self.resolve(&path)?;
        let Some(runtime) = widget.current_event_runtime().map_err(source)? else {
            return Ok(false);
        };
        let targets = widget.drag_source_get_target_list();
        let (event, weak) = (event.clone(), self.downgrade());
        let (start_x, start_y) = (narrow(start_x)?, narrow(start_y)?);
        runtime.context().spawn_local(async move {
            let begun = widget
                .drag_begin_with_coordinates(
                    targets.as_ref(),
                    configuration.actions,
                    button,
                    Some(&event),
                    start_x,
                    start_y,
                )
                .await;
            if let Some(view) = weak.upgrade() {
                match begun {
                    Ok(context) => view.set_source_row(&context, model, iter),
                    Err(error) => view.record(source(error)),
                }
            }
        });
        Ok(true)
    }

    fn set_source_row(
        &self,
        context: &crate::widget::WidgetDragContext,
        model: ColumnModel,
        iter: ColumnIter,
    ) {
        let drag = IconViewModelDrag {
            model,
            iter,
            context: context.downgrade(),
        };
        drop(self.0.model_drag.replace(Some(drag)));
    }

    // GTK's get_source_row: the row recorded for this drag context, if it is still in a model.
    fn source_row(&self, context: &crate::widget::WidgetDragContext) -> Option<TreePath> {
        let active = self.0.model_drag.borrow();
        let drag = active.as_ref()?;
        if !drag.context.same_context(context.native()) {
            return None;
        }
        drag.source_path().ok()
    }

    // gtk_icon_view_drag_begin: a model drag shows the pressed item's drag icon with the hotspot
    // at the press point; without a laid-out item under it the site's icon stays.
    fn class_drag_begin(
        &self,
        event: &crate::widget::WidgetDragSourceEvent,
    ) -> Result<(), IconViewError> {
        {
            let state = self.0.state.borrow();
            let model_drag = state.drag_source.is_some() || state.drag_dest.is_some();
            if !model_drag || state.allocation.is_none() {
                return Ok(());
            }
        }
        let (x, y) = self.0.press_start.get();
        let Some((item, _)) = self.item_at_coords(x, y, true)? else {
            return Ok(());
        };
        let Some(host) = self.0.frame_context.borrow().clone() else {
            return Ok(());
        };
        let path = self.item_path(&item.iter)?;
        let profile = crate::color::RgbProfile::Srgb;
        let renderer = crate::renderer::Renderer::software();
        let coverage = crate::vector_render::VectorCoverage::default();
        let frame = self.create_drag_icon(&path, &host, &renderer, profile, coverage)?;
        let bounds = self.stored_layout()?.bounds;
        let padding = i64::from(self.get_item_padding());
        let hotspot = |press: i64, cell: i64, origin: i64| {
            i16::try_from(press - (cell - origin) + padding)
                .map_err(|_| IconViewError::InvalidValue)
        };
        let hotspot = (
            hotspot(x, item.cell.x(), bounds.x())?,
            hotspot(y, item.cell.y(), bounds.y())?,
        );
        let pixels = crate::image::ImagePixels::new(frame.into_surface(), profile);
        let image = crate::image::Image::new_from_pixels(std::sync::Arc::new(pixels));
        event.context.set_icon(&image, hotspot).map_err(source)
    }

    // gtk_icon_view_drag_data_get: the model's GtkTreeDragSource fills the target for the source
    // row, else GTK_TREE_MODEL_ROW gets the generic row data; the row travels as its path.
    fn source_row_text(
        &self,
        context: &crate::widget::WidgetDragContext,
        target: &SelectionTarget,
    ) -> Result<Option<String>, IconViewError> {
        let Some(model) = self.get_model() else {
            return Ok(None);
        };
        let source_row = self.source_row(context);
        let Some(path) = source_row.filter(|_| self.model_drag_source().is_some()) else {
            return Ok(None);
        };
        let mut row = TreeDragSelectionData::new(target.clone());
        if !model.drag_data_get(&path, &mut row).map_err(source)? {
            tree_set_row_drag_data(&mut row, &model, &path).map_err(source)?;
        }
        if tree_get_row_drag_data(&row).map_err(source)?.is_none() {
            return Ok(None);
        }
        path.to_path_string()
            .map(Some)
            .ok_or(IconViewError::InvalidPath)
    }

    fn class_drag_data_get(
        &self,
        request: &crate::widget::WidgetDragDataRequest,
    ) -> Result<(), IconViewError> {
        let mut data = request.data().map_err(source)?;
        let target = data.target().clone();
        if let Some(text) = self.source_row_text(&request.event.context, &target)? {
            data.set(row_target()?, SelectionFormat::Bits8, text.as_bytes());
            request.set_data(data).map_err(source)?;
        }
        Ok(())
    }

    // gtk_icon_view_drag_data_delete: the model deletes the source row, which is then forgotten.
    fn class_drag_data_delete(
        &self,
        context: &crate::widget::WidgetDragContext,
    ) -> Result<(), IconViewError> {
        let Some(model) = self.get_model() else {
            return Ok(());
        };
        let source_row = self.source_row(context);
        let Some(path) = source_row.filter(|_| self.model_drag_source().is_some()) else {
            return Ok(());
        };
        model.drag_data_delete(&path).map_err(source)?;
        drop(self.0.model_drag.take());
        Ok(())
    }

    // The model of the in-process source IconView or TreeView whose row paths the
    // GTK_TREE_MODEL_ROW data names.
    fn local_source_model(context: &WidgetDragDataContext) -> Option<ColumnModel> {
        let body = context.source_widget()?.capture_owned_body().ok()??;
        if let Some(view) = body.downcast_ref::<IconView>() {
            return view.get_model();
        }
        body.downcast_ref::<crate::tree_view::TreeView>()?
            .get_model()
    }

    // The destination record belongs to one drag; another context starts a fresh record.
    fn bind_drop_record(&self, context: &WidgetDragDataContext) {
        if self.drop_record_matches(context) {
            return;
        }
        *self.0.drop_record.borrow_mut() = IconDropRecord {
            context: Some(IconDropBinding::new(context)),
            ..IconDropRecord::default()
        };
    }

    fn drop_record_matches(&self, context: &WidgetDragDataContext) -> bool {
        let record = self.0.drop_record.borrow();
        record
            .context
            .as_ref()
            .is_some_and(|bound| bound.matches(context))
    }

    // Runs drag work on the view's event runtime; failures are recorded on the view.
    fn spawn_drag_work(
        &self,
        work: impl std::future::Future<Output = Result<(), IconViewError>> + 'static,
    ) {
        let Some(runtime) = self.widget().current_event_runtime().ok().flatten() else {
            return;
        };
        let weak = self.downgrade();
        runtime.context().spawn_local(async move {
            if let Err(error) = work.await {
                if let Some(view) = weak.upgrade() {
                    view.record(error);
                }
            }
        });
    }

    // gdk_drag_status for the bound drag: the accepted action, None refusing the drop. A native
    // drop answers its source with XdndStatus.
    fn drag_status(
        &self,
        context: &WidgetDragDataContext,
        action: Option<GdkDragAction>,
        time: u32,
    ) {
        self.0.drop_record.borrow_mut().status = action;
        if let WidgetDragDataContext::Destination(drop) = context {
            let drop = drop.clone();
            self.spawn_drag_work(
                async move { drop.drag_status(action, time).await.map_err(source) },
            );
        }
    }

    // gdk_drag_context_get_selected_action on the destination side.
    fn selected_action(&self, context: &WidgetDragDataContext) -> Option<GdkDragAction> {
        match context {
            WidgetDragDataContext::Source(_) => self.0.drop_record.borrow().status,
            WidgetDragDataContext::Destination(drop) => drop.get_selected_action(),
        }
    }

    fn remove_scroll_timeout(&self) {
        drop(self.0.scroll_timer.take());
    }

    // GTK's drag_scroll_timeout repeats every interval until motion leaves or drops.
    fn add_scroll_timeout(&self) {
        if self.0.scroll_timer.borrow().is_some() {
            return;
        }
        let runtime = self.widget().timer_event_runtime().ok().flatten();
        let service = runtime.and_then(|runtime| runtime.timing_service());
        let Some(timing) = service.and_then(|service| service.upgrade()) else {
            return;
        };
        let weak = self.downgrade();
        let timer = timing.timeout(ICON_DRAG_SCROLL_INTERVAL_MS, move || {
            if let Some(view) = weak.upgrade() {
                drop(view.0.scroll_timer.take());
                if let Err(error) = view.autoscroll() {
                    view.record(error);
                }
                view.add_scroll_timeout();
            }
        });
        self.0.scroll_timer.replace(timer.ok());
    }

    // gtk_icon_view_autoscroll: within two item paddings of an edge of the view the matching
    // adjustment moves by the distance into that band.
    fn autoscroll(&self) -> Result<(), IconViewError> {
        let (x, y) = self.0.event_last.get();
        let widget = self.widget();
        let band = ICON_DRAG_SCROLL_EDGE_PADDINGS * i64::from(self.get_item_padding());
        let offset = |point: i64, extent: i32| {
            let near = point - band;
            if near > 0 {
                (point - (i64::from(extent) - band)).max(0)
            } else {
                near
            }
        };
        let [horizontal, vertical] = self.axes()?;
        let vertical_offset = offset(y, widget.allocated_height());
        let horizontal_offset = offset(x, widget.allocated_width());
        for (adjustment, delta) in [(vertical, vertical_offset), (horizontal, horizontal_offset)] {
            if delta != 0 {
                let value = adjustment.get_value() + delta as f64;
                adjustment.set_value(value).map_err(source)?;
            }
        }
        Ok(())
    }

    // GTK's set_destination: the item under the point, else after the last item or the empty
    // view's first slot; MOVE is suggested for own drags. None without drop site or target.
    fn set_destination(
        &self,
        context: &WidgetDragDataContext,
        position: crate::gdk_event::GdkEventPoint,
    ) -> Result<Option<(Option<GdkDragAction>, SelectionTargetEntry)>, IconViewError> {
        if self.model_drag_dest().is_none() {
            self.set_drag_dest_item(None, IconViewDropPosition::Left)?;
            self.remove_scroll_timeout();
            return Ok(None);
        }
        let widget = self.widget();
        let list = widget.drag_dest_get_target_list();
        let found = widget.drag_dest_find_target(context, list.as_ref());
        let Some(target) = found.map_err(source)? else {
            return Ok(None);
        };
        if !position.x.is_finite() || !position.y.is_finite() {
            return Err(IconViewError::InvalidValue);
        }
        let (x, y) = (position.x.trunc() as i64, position.y.trunc() as i64);
        let laid_out = self.0.state.borrow().allocation.is_some();
        let item = if x >= 0 && y >= 0 && laid_out {
            self.get_dest_item_at_pos(x, y)?
        } else {
            None
        };
        let (path, drop_position) = match item {
            Some(item) => item,
            None => {
                let count = match self.get_model() {
                    Some(model) => model.iter_n_children(None).map_err(source)?,
                    None => 0,
                };
                match count.checked_sub(1) {
                    Some(last) => {
                        let last = i32::try_from(last).map_err(|_| IconViewError::InvalidPath)?;
                        let path = TreePath::from_indices(&[last]).map_err(source)?;
                        (path, IconViewDropPosition::Below)
                    }
                    None => (TreePath::new_first(), IconViewDropPosition::Above),
                }
            }
        };
        let mut suggested = context.get_suggested_action();
        let from_here = context
            .source_widget()
            .is_some_and(|source| source.shares_state_with(&widget));
        if from_here && context.get_actions().contains(GdkDragAction::Move) {
            suggested = Some(GdkDragAction::Move);
        }
        self.set_drag_dest_item(Some(&path), drop_position)?;
        Ok(Some((suggested, target)))
    }

    // GTK's get_logical_destination: the row the drop goes before, or the last row with append
    // mode when a Right/Below drop has no next row.
    fn logical_destination(&self) -> Result<Option<(TreePath, bool)>, IconViewError> {
        let (path, position) = self.get_drag_dest_item()?;
        let Some(mut path) = path else {
            return Ok(None);
        };
        if !matches!(
            position,
            IconViewDropPosition::Right | IconViewDropPosition::Below
        ) {
            return Ok(Some((path, false)));
        }
        let mut next = path.clone();
        next.next().map_err(source)?;
        let has_next = match self.get_model() {
            Some(model) => {
                let mut iter = ColumnIter::default();
                model.get_iter(&mut iter, &path).map_err(source)?
                    && model.get_iter(&mut iter, &next).map_err(source)?
            }
            None => false,
        };
        if !has_next {
            return Ok(Some((path, true)));
        }
        path = next;
        Ok(Some((path, false)))
    }

    // gtk_drag_get_data: a native drop reads the target from its source (in process, through its
    // drag-data-get), a source context asks its widget; the data arrives as drag-data-received.
    fn request_drag_data(
        &self,
        context: &WidgetDragDataContext,
        entry: &SelectionTargetEntry,
        position: crate::gdk_event::GdkEventPoint,
        time: u32,
    ) -> Result<(), IconViewError> {
        let widget = self.widget();
        match context {
            WidgetDragDataContext::Destination(drop) => {
                let service = widget
                    .drop_selection_service(drop)
                    .ok_or(IconViewError::StaleOperation)?;
                let transfer = widget
                    .drag_get_data(drop, &service, entry.target.clone(), position, time)
                    .map_err(source)?;
                self.spawn_drag_work(async move { transfer.await.map_err(source) });
            }
            WidgetDragDataContext::Source(drag) => {
                let Some(source_widget) = drag.source_widget() else {
                    return Ok(());
                };
                let data = source_widget
                    .drag_source_get_data(drag, &entry.target, time)
                    .map_err(source)?;
                widget
                    .dispatch_drag_data_received(drag, position, data, entry.info, time)
                    .map_err(source)?;
            }
        }
        Ok(())
    }

    // gtk_icon_view_drag_motion: highlights the drop item and starts autoscroll; row targets
    // request the data so drag-data-received can check the drop before answering the status.
    fn class_drag_motion(
        &self,
        event: &crate::widget::WidgetDragDestinationEvent,
    ) -> Result<bool, IconViewError> {
        let context = &event.context;
        self.bind_drop_record(context);
        let Some((suggested, target)) = self.set_destination(context, event.position)? else {
            return Ok(false);
        };
        let (x, y) = (event.position.x.trunc(), event.position.y.trunc());
        self.0.event_last.set((x as i64, y as i64));
        let (path, _) = self.get_drag_dest_item()?;
        let empty = self.0.state.borrow().empty_view_drop;
        if path.is_none() && !empty {
            self.drag_status(context, None, event.time);
            return Ok(true);
        }
        self.add_scroll_timeout();
        if target.target.name() == TREE_MODEL_ROW_TARGET {
            self.0.drop_record.borrow_mut().status_pending = suggested;
            self.request_drag_data(context, &target, event.position, event.time)?;
        } else {
            self.0.drop_record.borrow_mut().status_pending = None;
            self.drag_status(context, suggested, event.time);
        }
        Ok(true)
    }

    // gtk_icon_view_drag_drop: stops autoscroll, records the logical drop row on the drag,
    // clears the highlight and requests the data, whose arrival performs the drop.
    fn class_drag_drop(
        &self,
        event: &crate::widget::WidgetDragDestinationEvent,
    ) -> Result<bool, IconViewError> {
        let context = &event.context;
        self.bind_drop_record(context);
        self.remove_scroll_timeout();
        self.0.drop_record.borrow_mut().status_pending = None;
        if self.model_drag_dest().is_none() || self.get_model().is_none() {
            return Ok(false);
        }
        let Some((_, target)) = self.set_destination(context, event.position)? else {
            return Ok(false);
        };
        if let Some((path, drop_append_mode)) = self.logical_destination()? {
            let empty_view_drop = self.0.state.borrow().empty_view_drop;
            let iter = self.resolve(&path).ok().map(|(_, iter)| iter);
            self.0.drop_record.borrow_mut().dest_row = Some(IconDestRow {
                iter,
                empty_view_drop,
                drop_append_mode,
            });
        }
        self.set_drag_dest_item(None, IconViewDropPosition::Left)?;
        self.request_drag_data(context, &target, event.position, event.time)?;
        Ok(true)
    }

    // gtk_icon_view_drag_leave: no highlighted item and no autoscroll.
    fn class_drag_leave(&self) -> Result<(), IconViewError> {
        self.set_drag_dest_item(None, IconViewDropPosition::Left)?;
        self.remove_scroll_timeout();
        Ok(())
    }

    /// Widget drag data as GtkTreeDragDest reads it: GTK_TREE_MODEL_ROW names a path of the
    /// in-process source IconView or TreeView model, whose drag_data_get fills the row.
    pub fn row_drag_data(
        event: &crate::widget::WidgetDragDataReceived,
    ) -> Result<TreeDragSelectionData, IconViewError> {
        let data = event.data().map_err(source)?;
        let mut row = TreeDragSelectionData::new(data.target().clone());
        let is_row = data
            .data_type()
            .is_some_and(|data_type| data_type.name() == TREE_MODEL_ROW_TARGET);
        let model = Self::local_source_model(&event.event.context).filter(|_| is_row);
        let text = data
            .data()
            .and_then(|bytes| std::str::from_utf8(bytes).ok());
        if let (Some(model), Some(text)) = (model, text) {
            let path = TreePath::from_string(text).map_err(source)?;
            if !model.drag_data_get(&path, &mut row).map_err(source)? {
                tree_set_row_drag_data(&mut row, &model, &path).map_err(source)?;
            }
        }
        Ok(row)
    }

    fn dest_row_path(
        model: &ColumnModel,
        row: IconDestRow,
    ) -> Result<Option<TreePath>, IconViewError> {
        let path = match row.iter {
            Some(iter) if model.iter_is_valid(&iter) => {
                Some(model.get_path(&iter).map_err(source)?)
            }
            _ if row.empty_view_drop => Some(TreePath::new_first()),
            _ => None,
        };
        let Some(mut path) = path else {
            return Ok(None);
        };
        if row.drop_append_mode {
            path.next().map_err(source)?;
        }
        Ok(Some(path))
    }

    // gtk_icon_view_drag_data_received: motion data answers the status (refusal unhighlights);
    // drop data is inserted at the drop row, then the drop finishes, deleting an accepted move.
    fn class_drag_data_received(
        &self,
        event: &crate::widget::WidgetDragDataReceived,
    ) -> Result<(), IconViewError> {
        let Some(model) = self.get_model() else {
            return Ok(());
        };
        let context = &event.event.context;
        if self.model_drag_dest().is_none() || !self.drop_record_matches(context) {
            return Ok(());
        }
        let row = Self::row_drag_data(event)?;
        let pending = self.0.drop_record.borrow().status_pending;
        if let Some(action) = pending {
            let possible = match self.logical_destination()? {
                Some((path, _)) => model.row_drop_possible(&path, &row).map_err(source)?,
                None => false,
            };
            let status = possible.then_some(action);
            self.drag_status(context, status, event.event.time);
            if status.is_none() {
                self.set_drag_dest_item(None, IconViewDropPosition::Left)?;
            }
            return Ok(());
        }
        let Some(dest_row) = self.0.drop_record.borrow().dest_row else {
            return Ok(());
        };
        let Some(path) = Self::dest_row_path(&model, dest_row)? else {
            return Ok(());
        };
        let has_data = event.data().map_err(source)?.get_length() >= 0;
        let accepted = has_data && model.drag_data_received(&path, &row).map_err(source)?;
        let delete = self.selected_action(context) == Some(GdkDragAction::Move);
        self.drag_finish(context, accepted, delete, event.event.time)?;
        self.0.drop_record.borrow_mut().dest_row = None;
        Ok(())
    }

    // gtk_drag_finish: a native drop converts DELETE on an accepted move (the source then emits
    // drag-data-delete) and sends XdndFinished; a source context emits drag-data-delete itself.
    fn drag_finish(
        &self,
        context: &WidgetDragDataContext,
        success: bool,
        delete: bool,
        time: u32,
    ) -> Result<(), IconViewError> {
        match context {
            WidgetDragDataContext::Destination(drop) => {
                let service = self
                    .widget()
                    .drop_selection_service(drop)
                    .ok_or(IconViewError::StaleOperation)?;
                let drop = drop.clone();
                self.spawn_drag_work(async move {
                    drop.finish(&service, success, delete, time)
                        .await
                        .map_err(source)
                });
            }
            WidgetDragDataContext::Source(drag) => {
                if let Some(source_widget) = drag.source_widget().filter(|_| success && delete) {
                    source_widget
                        .dispatch_drag_data_delete(drag)
                        .map_err(source)?;
                }
            }
        }
        Ok(())
    }

    fn report(&self, result: Result<(), IconViewError>) {
        if let Err(error) = result {
            self.record(error);
        }
    }

    fn decide(&self, result: Result<bool, IconViewError>) -> bool {
        result.unwrap_or_else(|error| {
            self.record(error);
            false
        })
    }

    // GTK's class handlers run after normal handlers and before after handlers; connecting
    // first to the after phases at construction gives these handlers that position.
    fn install_drag_class_handlers(&self) -> Result<(), IconViewError> {
        let widget = self.widget();
        let mut handlers = Vec::new();
        let weak = self.downgrade();
        let begin = widget.connect_drag_begin_after(move |event| {
            if let Some(view) = weak.upgrade() {
                view.report(view.class_drag_begin(event));
            }
        });
        handlers.push(begin.map_err(source)?);
        let weak = self.downgrade();
        let get = widget.connect_drag_data_get_after(move |request| {
            if let Some(view) = weak.upgrade() {
                view.report(view.class_drag_data_get(request));
            }
        });
        handlers.push(get.map_err(source)?);
        let weak = self.downgrade();
        let delete = widget.connect_drag_data_delete_after(move |event| {
            if let Some(view) = weak.upgrade() {
                view.report(view.class_drag_data_delete(&event.context));
            }
        });
        handlers.push(delete.map_err(source)?);
        let weak = self.downgrade();
        let motion = widget.connect_drag_motion(true, move |event| {
            weak.upgrade()
                .is_some_and(|view| view.decide(view.class_drag_motion(event)))
        });
        handlers.push(motion.map_err(source)?);
        let weak = self.downgrade();
        let dropped = widget.connect_drag_drop(true, move |event| {
            weak.upgrade()
                .is_some_and(|view| view.decide(view.class_drag_drop(event)))
        });
        handlers.push(dropped.map_err(source)?);
        let weak = self.downgrade();
        let leave = widget.connect_drag_leave(true, move |_| {
            if let Some(view) = weak.upgrade() {
                view.report(view.class_drag_leave());
            }
        });
        handlers.push(leave.map_err(source)?);
        let weak = self.downgrade();
        let received = widget.connect_drag_data_received(true, move |event| {
            if let Some(view) = weak.upgrade() {
                view.report(view.class_drag_data_received(event));
            }
        });
        handlers.push(received.map_err(source)?);
        self.0.model_drag_handlers.borrow_mut().extend(handlers);
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum ManagedIconCell {
    Text,
    Pixbuf,
}

struct State {
    model: Option<ModelBinding>,
    items: Vec<Item>,
    cursor: Option<ColumnIter>,
    anchor: Option<ColumnIter>,
    /// The item of the last single primary press, which a double press activates.
    last_single_clicked: Option<ColumnIter>,
    draw_focus: bool,
    empty_view_drop: bool,
    row_contexts: Vec<CellAreaContext>,
    item_orientation: BoxOrientation,
    item_width: i32,
    spacing: i32,
    columns: i32,
    padding: u32,
    margin: u32,
    text_column: i32,
    markup_column: i32,
    tooltip_column: i32,
    pixbuf_column: i32,
    drag_destination: Option<ColumnIter>,
    drag_position: IconViewDropPosition,
    reorderable: bool,
    drag_source: Option<IconViewDragConfiguration>,
    drag_dest: Option<IconViewDragConfiguration>,
    allocation: Option<IconViewAllocation>,
    scroll_request: Option<IconViewScrollRequest>,
}

struct Inner {
    flow: FlowBox,
    area: RefCell<Option<CellArea>>,
    context: RefCell<Option<CellAreaContext>>,
    disposed: Cell<bool>,
    lifecycle: Cell<Option<HandlerId>>,
    text: RefCell<Option<CellRendererText>>,
    pixbuf: RefCell<Option<CellRendererPixbuf>>,
    class: Rc<dyn IconViewClass>,
    state: RefCell<State>,
    syncing: Cell<bool>,
    frame_context: RefCell<Option<CellRenderContext>>,
    source_error: RefCell<Option<IconViewError>>,
    tooltip_handler: Cell<Option<HandlerId>>,
    selection: Signal<IconView>,
    activated: Signal<IconViewItemEvent>,
    action: Signal<IconViewActionRequest, bool>,
    action_after: Signal<IconViewActionRequest, bool>,
    active_actions: RefCell<Vec<Rc<ActiveIconAction>>>,
    keys: RefCell<Option<EventControllerKey>>,
    property: Signal<IconViewPropertyChange>,
    drag_controller: RefCell<Option<EventController>>,
    model_drag: RefCell<Option<IconViewModelDrag>>,
    model_drag_handlers: RefCell<Vec<HandlerId>>,
    pressed_button: Cell<Option<u32>>,
    press_start: Cell<(i64, i64)>,
    /// Time and bin position of the last unmatched primary press, for the double-click test.
    last_press: Cell<Option<(u32, i64, i64)>>,
    rubber_band: RefCell<Option<IconRubberBand>>,
    event_last: Cell<(i64, i64)>,
    scroll_timer: RefCell<Option<RuntimeTimer>>,
    drop_record: RefCell<IconDropRecord>,
    editor: RefCell<Option<IconEditorChild>>,
    area_handlers: RefCell<Vec<HandlerId>>,
    scroll_policies: crate::viewport::ScrollablePolicies,
}

// GtkIconViewChild: the cell editor adopted as a child of the view over its cell area.
struct IconEditorChild {
    editor: crate::cell_renderer::CellEditable,
    area: PixelRect,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let widget = self.flow.widget();
        if let Some(area) = self.area.get_mut().as_ref() {
            let handlers = std::mem::take(self.area_handlers.get_mut());
            if let [added, removed] = handlers[..] {
                area.disconnect_add_editable(added);
                area.disconnect_remove_editable(removed);
            }
        }
        if let Some(handler) = self.tooltip_handler.take() {
            widget.disconnect_query_tooltip(handler);
        }
        for handler in self.model_drag_handlers.get_mut().drain(..) {
            widget.disconnect_drag_handler(handler);
        }
        if let Some(handler) = self.lifecycle.take() {
            widget.disconnect_changed(handler);
        }
        if let Some(controller) = self.drag_controller.get_mut().take() {
            let _ = controller.detach();
        }
        if let Some(keys) = self.keys.get_mut().take() {
            let _ = keys.controller().detach();
        }
        for item in std::mem::take(&mut self.state.get_mut().items) {
            let _ = IconView::detach_item_accessible(&widget, &item);
        }
    }
}

#[derive(Clone)]
pub struct IconView(Rc<Inner>);

#[derive(Clone)]
pub struct WeakIconView(Weak<Inner>);

impl WeakIconView {
    pub fn upgrade(&self) -> Option<IconView> {
        self.0.upgrade().map(IconView)
    }
}

struct IconAccessibleClass(WeakIconView);

impl crate::accessibility::AccessibleClass for IconAccessibleClass {
    fn ref_child(
        &self,
        accessible: &crate::accessibility::Accessible,
        index: i32,
    ) -> Result<Option<crate::accessibility::Accessible>, crate::accessibility::CellAccessibleError>
    {
        let Some(view) = self.0.upgrade() else {
            return Ok(None);
        };
        view.accessible_child(accessible, index)
            .map_err(|error| crate::accessibility::CellAccessibleError::Source(error.to_string()))
    }
}

impl WidgetObject for IconView {
    fn widget_state(&self) -> WidgetState {
        self.widget()
    }

    // gtk_icon_view_forall: items are records, so the only children are cell editors.
    fn show_all_children(&self) -> Result<Vec<OwnedWidget>, WidgetError> {
        let editor = self.0.editor.borrow();
        Ok(editor.iter().map(|child| child.editor.object()).collect())
    }

    fn scrollable(&self) -> Option<&dyn crate::viewport::Scrollable> {
        Some(self)
    }
}

// GtkScrollable: a destroyed view reports a detached zero adjustment.
impl crate::viewport::Scrollable for IconView {
    fn scroll_adjustment(&self, axis: crate::widget_layout::WidgetLayoutAxis) -> Adjustment {
        let current = match axis {
            crate::widget_layout::WidgetLayoutAxis::Horizontal => self.get_hadjustment(),
            crate::widget_layout::WidgetLayoutAxis::Vertical => self.get_vadjustment(),
        };
        current.unwrap_or_else(|| {
            Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).expect("zero adjustment is finite")
        })
    }

    fn set_scroll_adjustment(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
        adjustment: Option<Adjustment>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let horizontal = axis == crate::widget_layout::WidgetLayoutAxis::Horizontal;
        Ok(self.set_scroll_adjustment(horizontal, adjustment.as_ref())?)
    }

    fn scroll_policy(
        &self,
        axis: crate::widget_layout::WidgetLayoutAxis,
    ) -> crate::viewport::ViewportScrollPolicy {
        self.0.scroll_policies.get(axis)
    }
}

// GtkScrollable hscroll-policy/vscroll-policy; ScrolledWindow sizes the view by them.
impl IconView {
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
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.0
            .scroll_policies
            .set(&self.widget(), axis, policy)
            .map_err(source)
    }
}

impl IconView {
    pub fn new() -> Result<Self, IconViewError> {
        Self::new_with_area(&CellAreaBox::new().map_err(source)?.area())
    }

    pub fn new_with_area(area: &CellArea) -> Result<Self, IconViewError> {
        Self::with_class(area, Rc::new(DefaultIconClass))
    }

    pub fn new_with_model(model: &ColumnModel) -> Result<Self, IconViewError> {
        let view = Self::new()?;
        view.set_model(Some(model))?;
        Ok(view)
    }

    pub fn with_class(
        area: &CellArea,
        class: Rc<dyn IconViewClass>,
    ) -> Result<Self, IconViewError> {
        let flow_class = Rc::new(IconFlowClass(RefCell::new(WeakIconView(Weak::new()))));
        let flow = FlowBox::with_class(flow_class.clone());
        flow.widget()
            .set_constructed_type("GtkIconView", "iconview");
        flow.widget().set_can_focus(true).map_err(source)?;
        flow.widget().set_has_window(true).map_err(source)?;
        flow.widget()
            .get_style_context()
            .map_err(source)?
            .add_class(ICON_VIEW_STYLE_CLASS)
            .map_err(source)?;
        flow.detach_cursor_keys().map_err(source)?;
        flow.detach_pointer_input().map_err(source)?;
        let empty = || Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(source);
        flow.set_hadjustment(Some(empty()?)).map_err(source)?;
        flow.set_vadjustment(Some(empty()?)).map_err(source)?;
        flow.set_activate_on_single_click(false).map_err(source)?;
        flow.set_selection_mode(ListSelectionMode::Single)
            .map_err(source)?;
        flow.set_column_spacing(DEFAULT_ICON_SPACING)
            .map_err(source)?;
        flow.set_row_spacing(DEFAULT_ICON_SPACING).map_err(source)?;
        area.set_orientation(BoxOrientation::Vertical);
        let context = area.create_context();
        let view = Self(Rc::new(Inner {
            flow,
            area: RefCell::new(Some(area.clone())),
            context: RefCell::new(Some(context)),
            disposed: Cell::new(false),
            lifecycle: Cell::new(None),
            text: RefCell::new(None),
            pixbuf: RefCell::new(None),
            class,
            state: RefCell::new(State {
                model: None,
                items: Vec::new(),
                cursor: None,
                anchor: None,
                last_single_clicked: None,
                draw_focus: true,
                empty_view_drop: false,
                row_contexts: Vec::new(),
                item_orientation: BoxOrientation::Vertical,
                item_width: -1,
                spacing: 0,
                columns: -1,
                padding: DEFAULT_ICON_PADDING,
                margin: DEFAULT_ICON_MARGIN,
                text_column: -1,
                markup_column: -1,
                tooltip_column: -1,
                pixbuf_column: -1,
                drag_destination: None,
                drag_position: IconViewDropPosition::NoDrop,
                reorderable: false,
                drag_source: None,
                drag_dest: None,
                allocation: None,
                scroll_request: None,
            }),
            syncing: Cell::new(false),
            frame_context: RefCell::new(None),
            source_error: RefCell::new(None),
            tooltip_handler: Cell::new(None),
            selection: Signal::new(),
            activated: Signal::new(),
            action: Signal::new(),
            action_after: Signal::new(),
            active_actions: RefCell::new(Vec::new()),
            keys: RefCell::new(None),
            property: Signal::new(),
            drag_controller: RefCell::new(None),
            model_drag: RefCell::new(None),
            model_drag_handlers: RefCell::new(Vec::new()),
            pressed_button: Cell::new(None),
            press_start: Cell::new((0, 0)),
            last_press: Cell::new(None),
            rubber_band: RefCell::new(None),
            event_last: Cell::new((0, 0)),
            scroll_timer: RefCell::new(None),
            drop_record: RefCell::new(IconDropRecord::default()),
            editor: RefCell::new(None),
            area_handlers: RefCell::new(Vec::new()),
            scroll_policies: crate::viewport::ScrollablePolicies::default(),
        }));
        flow_class.0.replace(view.downgrade());
        let widget = view.widget();
        let weak = view.downgrade();
        let metadata = widget.style_class();
        let accessible_type = metadata.accessible_type().derive(move || {
            let class = Rc::new(IconAccessibleClass(weak.clone()));
            Ok(crate::accessibility::Accessible::with_class(class))
        });
        metadata
            .set_accessible_type(&accessible_type)
            .map_err(source)?;
        metadata.set_accessible_role(crate::accessibility::AccessibleRole::LAYERED_PANE);
        let weak = view.downgrade();
        widget
            .set_owned_body_capture(move || weak.upgrade().map(OwnedWidget::new))
            .map_err(source)?;
        let weak = view.downgrade();
        let lifecycle = widget.connect_changed(move |change| {
            if matches!(change, crate::widget::WidgetChange::Destroyed) {
                if let Some(view) = weak.upgrade() {
                    view.dispose_services();
                }
            }
        });
        view.0.lifecycle.set(Some(lifecycle.map_err(source)?));
        let drag_class = Rc::new(IconDragPointer(view.downgrade()));
        let mask = crate::gdk_event::GdkEventMask::BUTTON_PRESS
            .union(crate::gdk_event::GdkEventMask::BUTTON_RELEASE)
            .union(crate::gdk_event::GdkEventMask::POINTER_MOTION);
        let drag = EventController::with_class_mask(&widget, drag_class, mask).map_err(source)?;
        drag.set_propagation_phase(PropagationPhase::Target)
            .map_err(source)?;
        view.0.drag_controller.replace(Some(drag));
        let keys = EventControllerKey::new(&widget).map_err(source)?;
        // GtkIconView's cursor keys are class bindings, run after the bubble controllers.
        keys.controller()
            .run_as_class_handler(crate::event_controller::ClassHandlerSlot::AfterChainUp);
        let weak = view.downgrade();
        keys.connect_key_pressed(move |event| {
            weak.upgrade().is_some_and(|view| view.route_key(event))
        });
        view.0.keys.replace(Some(keys));
        view.install_drag_class_handlers()?;
        let weak = view.downgrade();
        let added = area.connect_add_editable(move |event| {
            if let Some(view) = weak.upgrade() {
                if let Err(error) = view.add_editable(event) {
                    view.record(error);
                }
            }
        });
        let weak = view.downgrade();
        let removed = area.connect_remove_editable(move |event| {
            if let Some(view) = weak.upgrade() {
                if let Err(error) = view.remove_editable(&event.editor) {
                    view.record(error);
                }
            }
        });
        view.0.area_handlers.borrow_mut().extend([added, removed]);
        Ok(view)
    }

    // gtk_icon_view_add_editable: the editor becomes a child of the view allocated over the
    // cell area the area reports.
    fn add_editable(
        &self,
        event: &crate::cell_area::CellAreaAddEditable,
    ) -> Result<(), IconViewError> {
        let editor = event.editor.widget();
        editor
            .set_parent(&self.widget())
            .map_err(|error| IconViewError::Source(format!("{error:?}")))?;
        let narrow = |value: i64| i32::try_from(value).map_err(|_| IconViewError::InvalidValue);
        editor
            .set_allocation_unchecked(GdkRectangle {
                x: narrow(event.cell.x())?,
                y: narrow(event.cell.y())?,
                width: narrow(i64::from(event.cell.width()))?,
                height: narrow(i64::from(event.cell.height()))?,
            })
            .map_err(source)?;
        let retired = self.0.editor.replace(Some(IconEditorChild {
            editor: event.editor.clone(),
            area: event.cell,
        }));
        drop(retired);
        self.widget().queue_draw().map_err(source)
    }

    // gtk_icon_view_remove_editable: focus returns to the view when the editor had it, the
    // editor leaves the view and the edited item is redrawn.
    fn remove_editable(
        &self,
        editor: &crate::cell_renderer::CellEditable,
    ) -> Result<(), IconViewError> {
        let widget = editor.widget();
        if widget.has_focus() {
            self.widget().grab_focus().map_err(source)?;
        }
        let adopted = self
            .0
            .editor
            .borrow()
            .as_ref()
            .is_some_and(|child| child.editor.widget().shares_state_with(&widget));
        if adopted {
            self.0.editor.take();
        }
        widget
            .unparent()
            .map_err(|error| IconViewError::Source(format!("{error:?}")))?;
        self.widget().queue_draw().map_err(source)
    }

    // Draws the adopted editor over its cell area, as the container draw of GTK's child.
    fn paint_editor(
        &self,
        paint: &mut CellPaint,
        host: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), IconViewError> {
        let Some((editor, area)) = self
            .0
            .editor
            .borrow()
            .as_ref()
            .map(|child| (child.editor.clone(), child.area))
        else {
            return Ok(());
        };
        let image = crate::widget_paint::WidgetPaintSnapshot::capture_entry_with_context(
            &editor.entry(),
            area,
            true,
            host.direction,
        )
        .map_err(source)?
        .paint_entry(
            host.font.clone(),
            host.style,
            host.flatten,
            host.style.disabled.text,
        )
        .map_err(source)?;
        let clips = image.clips();
        for (index, fill) in image.fills().iter().enumerate() {
            let own = clips
                .and_then(|clips| clips[index])
                .map_or(clip, |own| own.intersection(clip));
            paint.clipped_fills.push(fill.clone().with_clip(own).into());
        }
        Ok(())
    }

    /// Terminal destroy (HexTk design, tests/widgets): a destroyed view refuses every public
    /// write before any change or notify; dispose_services writes its state directly.
    fn write_refused(&self) -> bool {
        self.widget().is_destroyed()
    }

    fn ensure_writable(&self) -> Result<(), IconViewError> {
        if self.write_refused() {
            return Err(IconViewError::Destroyed);
        }
        Ok(())
    }

    pub fn widget(&self) -> WidgetState {
        self.0.flow.widget()
    }

    pub fn downgrade(&self) -> WeakIconView {
        WeakIconView(Rc::downgrade(&self.0))
    }

    /// Absent after disposal, like the GTK cell-area property.
    pub fn cell_area(&self) -> Option<CellArea> {
        self.0.area.borrow().clone()
    }

    fn area(&self) -> Result<CellArea, IconViewError> {
        self.cell_area().ok_or(IconViewError::Destroyed)
    }

    fn area_context(&self) -> Result<CellAreaContext, IconViewError> {
        self.0
            .context
            .borrow()
            .clone()
            .ok_or(IconViewError::Destroyed)
    }

    // Stores an error raised inside a signal callback for take_forwarding_error.
    fn record(&self, error: IconViewError) {
        self.0.source_error.replace(Some(error));
    }

    fn dispose_services(&self) {
        if self.0.disposed.replace(true) {
            return;
        }
        let (model, items) = {
            let mut state = self.0.state.borrow_mut();
            state.cursor = None;
            state.anchor = None;
            state.row_contexts.clear();
            state.drag_destination = None;
            state.allocation = None;
            state.scroll_request = None;
            (state.model.take(), std::mem::take(&mut state.items))
        };
        let mut first_error = None;
        for item in &items {
            if let Err(error) = Self::detach_item_accessible(&self.widget(), item) {
                first_error.get_or_insert(error);
            }
        }
        let had_model = model.is_some();
        let had_selection = items.iter().any(|item| item.record.selected.get());
        drop(model);
        if had_model {
            self.notify(IconViewProperty::Model);
        }
        // gtk_icon_view_set_model (NULL) in dispose: selection-changed follows the model notify
        // when anything was selected; GObject then destroys every handler.
        if had_selection {
            self.0.selection.emit(self);
        }
        self.0.selection.disconnect_all();
        self.0.activated.disconnect_all();
        self.0.action.disconnect_all();
        self.0.action_after.disconnect_all();
        self.0.property.disconnect_all();
        drop(items);
        self.0.context.take();
        self.0.frame_context.take();
        self.0.model_drag.take();
        self.0.scroll_timer.take();
        self.0.drop_record.take();
        self.0.flow.retire_scroll_adjustments();
        // The area stays observable while editing stops and is released afterwards.
        if let Some(Err(error)) = self.cell_area().map(|area| area.stop_editing(true)) {
            first_error.get_or_insert(source(error));
        }
        let handlers = self.0.area_handlers.take();
        if let (Some(area), [added, removed]) = (self.cell_area(), &handlers[..]) {
            area.disconnect_add_editable(*added);
            area.disconnect_remove_editable(*removed);
        }
        self.0.editor.take();
        self.0.area.take();
        self.0.text.take();
        self.0.pixbuf.take();
        if let Some(error) = first_error {
            self.record(error);
        }
    }

    pub fn get_model(&self) -> Option<ColumnModel> {
        let state = self.0.state.borrow();
        state.model.as_ref().map(|binding| binding.model.clone())
    }

    pub fn take_forwarding_error(&self) -> Option<IconViewError> {
        self.0.source_error.take()
    }

    fn resolve(&self, path: &TreePath) -> Result<(ColumnModel, ColumnIter), IconViewError> {
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        if path.depth() != 1 {
            return Err(IconViewError::InvalidPath);
        }
        let mut iter = ColumnIter::invalid();
        if !model.get_iter(&mut iter, path).map_err(source)? {
            return Err(IconViewError::InvalidPath);
        }
        Ok((model, iter))
    }

    // The item at a list path: its index first, as GTK's item list is in model order.
    fn item(&self, path: &TreePath) -> Result<Item, IconViewError> {
        let (_, iter) = self.resolve(path)?;
        let index = path.indices().first().copied().unwrap_or(-1);
        let state = self.0.state.borrow();
        let indexed = usize::try_from(index)
            .ok()
            .and_then(|index| state.items.get(index))
            .filter(|item| item.iter == iter);
        let item = indexed.or_else(|| state.items.iter().find(|item| item.iter == iter));
        item.cloned().ok_or(IconViewError::InvalidPath)
    }

    fn model_rows(model: &ColumnModel) -> Result<Vec<(ColumnIter, TreePath)>, IconViewError> {
        let count = model.iter_n_children(None).map_err(source)?;
        let mut rows = Vec::with_capacity(count);
        for index in 0..count {
            let mut iter = ColumnIter::invalid();
            if !model
                .iter_nth_child(&mut iter, None, index)
                .map_err(source)?
            {
                return Err(IconViewError::InvalidPath);
            }
            rows.push((iter, model.get_path(&iter).map_err(source)?));
        }
        Ok(rows)
    }

    fn validate_string_column(model: &ColumnModel, column: i32) -> Result<(), IconViewError> {
        if column >= 0
            && model.get_column_type(column as usize).map_err(source)? != ColumnType::String
        {
            return Err(IconViewError::InvalidColumn);
        }
        Ok(())
    }

    fn validate_pixbuf_column(model: &ColumnModel, column: i32) -> Result<(), IconViewError> {
        if column < 0 {
            return Ok(());
        }
        let pixel_type = std::any::TypeId::of::<std::sync::Arc<crate::image::ImagePixels>>();
        match model.get_column_type(column as usize).map_err(source)? {
            ColumnType::Object(Some(type_)) | ColumnType::Boxed(type_) if type_ == pixel_type => {
                Ok(())
            }
            _ => Err(IconViewError::InvalidColumn),
        }
    }

    /// GTK order: pending scroll and editing end, the selection is cleared silently, rows
    /// rebuild, model is notified and selection-changed follows when anything was selected.
    pub fn set_model(&self, model: Option<&ColumnModel>) -> Result<(), IconViewError> {
        self.widget().ensure_live().map_err(source)?;
        let unchanged = match (self.get_model(), model) {
            (None, None) => true,
            (Some(current), Some(model)) => current.same_model(model),
            _ => false,
        };
        if unchanged {
            return Ok(());
        }
        self.0.state.borrow_mut().scroll_request = None;
        self.stop_editing()?;
        let dirty = self.unselect_all_internal()?;
        if let Some(model) = model {
            Self::validate_pixbuf_column(model, self.get_pixbuf_column())?;
            for column in [self.get_text_column(), self.get_markup_column()] {
                Self::validate_string_column(model, column)?;
            }
        }
        drop(self.0.model_drag.take());
        let (retired, items) = {
            let mut state = self.0.state.borrow_mut();
            state.cursor = None;
            state.anchor = None;
            state.drag_destination = None;
            state.drag_position = IconViewDropPosition::NoDrop;
            state.empty_view_drop = false;
            state.allocation = None;
            state.row_contexts.clear();
            (state.model.take(), std::mem::take(&mut state.items))
        };
        drop(retired);
        self.retire_items(items)?;
        if let Some(model) = model {
            let handlers = ICON_MODEL_SIGNALS.map(|kind| {
                let weak = self.downgrade();
                let handler = model.connect(kind, move |_| {
                    if let Some(view) = weak.upgrade() {
                        if let Err(error) = view.synchronize() {
                            view.record(error);
                        }
                    }
                });
                (kind, handler)
            });
            self.0.state.borrow_mut().model = Some(ModelBinding {
                model: model.clone(),
                handlers: handlers.to_vec(),
            });
        }
        self.synchronize()?;
        self.notify(IconViewProperty::Model);
        if dirty {
            self.selection_changed();
        }
        self.widget().queue_resize().map_err(source)
    }

    // Detaches the accessibles of retired items; reports the first failure.
    fn retire_items(&self, items: Vec<Item>) -> Result<(), IconViewError> {
        let mut first_error = None;
        for item in items {
            if let Err(error) = Self::detach_item_accessible(&self.widget(), &item) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    fn detach_item_accessible(widget: &WidgetState, item: &Item) -> Result<(), IconViewError> {
        let child = item.record.accessible.borrow_mut().take();
        if let (Some(parent), Some(child)) = (widget.peek_accessible(), child) {
            child.retire_parent(&parent).map_err(source)?;
        }
        Ok(())
    }

    /// Item records in model order, surviving rows keep theirs; nested calls are ignored and a
    /// deleted selected item emits selection-changed (gtk_icon_view_row_deleted).
    pub fn synchronize(&self) -> Result<(), IconViewError> {
        if self.0.syncing.replace(true) {
            return Ok(());
        }
        let result = self.synchronize_items();
        self.0.syncing.set(false);
        let lost_selection = result?;
        if lost_selection {
            self.selection_changed();
        }
        Ok(())
    }

    fn synchronize_items(&self) -> Result<bool, IconViewError> {
        let rows = match self.get_model() {
            Some(model) => Self::model_rows(&model)?,
            None => Vec::new(),
        };
        let present: BTreeSet<ColumnIter> = rows.iter().map(|(iter, _)| *iter).collect();
        let retired = {
            let mut state = self.0.state.borrow_mut();
            state.allocation = None;
            let mut known: BTreeMap<ColumnIter, Item> = std::mem::take(&mut state.items)
                .into_iter()
                .map(|item| (item.iter, item))
                .collect();
            state.items = rows
                .iter()
                .map(|(iter, _)| known.remove(iter).unwrap_or_else(|| Item::new(*iter)))
                .collect();
            let live = |iter: &Option<ColumnIter>| iter.is_some_and(|iter| present.contains(&iter));
            if !live(&state.cursor) {
                state.cursor = None;
            }
            if !live(&state.anchor) {
                state.anchor = None;
            }
            if !live(&state.last_single_clicked) {
                state.last_single_clicked = None;
            }
            known.into_values().collect::<Vec<_>>()
        };
        let lost_selection = retired.iter().any(Item::is_selected);
        self.retire_items(retired)?;
        self.widget().queue_resize().map_err(source)?;
        Ok(lost_selection)
    }

    pub fn get_selection_mode(&self) -> ListSelectionMode {
        self.0.flow.selection_mode()
    }

    pub fn get_accessible(&self) -> Result<crate::accessibility::Accessible, IconViewError> {
        self.widget().get_accessible().map_err(source)
    }

    pub fn set_selection_mode(&self, mode: ListSelectionMode) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let previous = self.get_selection_mode();
        if previous == mode {
            return Ok(());
        }
        if previous != ListSelectionMode::Browse
            && (mode == ListSelectionMode::None || previous == ListSelectionMode::Multiple)
        {
            self.clear_selection_for_mode()?;
        }
        self.0.flow.commit_selection_mode(mode);
        self.notify(IconViewProperty::SelectionMode);
        Ok(())
    }

    fn accessible_child(
        &self,
        parent: &crate::accessibility::Accessible,
        index: i32,
    ) -> Result<Option<crate::accessibility::Accessible>, IconViewError> {
        let item = usize::try_from(index)
            .ok()
            .and_then(|index| self.0.state.borrow().items.get(index).cloned());
        let Some(item) = item else {
            return Ok(None);
        };
        let created = item.record.accessible.borrow().clone();
        let accessible = created.unwrap_or_else(|| {
            let class = Rc::new(IconItemAccessibleClass(Rc::downgrade(&item.record)));
            let accessible = crate::accessibility::Accessible::with_class(class);
            accessible.set_role(crate::accessibility::AccessibleRole::ICON);
            item.record.accessible.replace(Some(accessible.clone()));
            accessible
        });
        if !accessible
            .get_parent()
            .is_some_and(|current| current.same_object(parent))
        {
            accessible.set_parent(Some(parent)).map_err(source)?;
        }
        Ok(Some(accessible))
    }

    // Unlike FlowBox, IconView clears and reports every selected item while observers still
    // see the old mode.
    fn clear_selection_for_mode(&self) -> Result<(), IconViewError> {
        if self.unselect_all_internal()? {
            self.selection_changed();
        }
        Ok(())
    }

    // Clears every selected item without selection signals; true when any item changed.
    fn unselect_all_internal(&self) -> Result<bool, IconViewError> {
        let items = self.0.state.borrow().items.clone();
        let mut dirty = false;
        for item in &items {
            dirty |= self.set_item_selected(item, false)?;
        }
        Ok(dirty)
    }

    // One item's selection without selection signals, with GTK's per-item accessible
    // state notification and redraw; true when it changed.
    fn set_item_selected(&self, item: &Item, value: bool) -> Result<bool, IconViewError> {
        if item.record.selected.replace(value) == value {
            return Ok(false);
        }
        if self.widget().get_realized() {
            self.widget().queue_draw().map_err(source)?;
        }
        let accessible = item.record.accessible.borrow().clone();
        if let Some(accessible) = accessible {
            accessible.notify_selected(value);
        }
        Ok(true)
    }

    pub fn get_selected_items(&self) -> Result<Vec<TreePath>, IconViewError> {
        let Some(model) = self.get_model() else {
            return Ok(Vec::new());
        };
        let items = self.0.state.borrow().items.clone();
        let selected = |iter: &ColumnIter| {
            items
                .iter()
                .any(|item| item.iter == *iter && item.is_selected())
        };
        let rows = Self::model_rows(&model)?;
        Ok(rows
            .into_iter()
            .filter(|(iter, _)| selected(iter))
            .map(|(_, path)| path)
            .collect())
    }

    /// The item at the path's first index: GTK's select, unselect and query look up
    /// g_list_nth (items, indices[0]) and ignore deeper indices.
    fn item_at_first_index(&self, path: &TreePath) -> Result<Item, IconViewError> {
        let index = path
            .indices()
            .first()
            .copied()
            .ok_or(IconViewError::InvalidPath)?;
        let state = self.0.state.borrow();
        usize::try_from(index)
            .ok()
            .and_then(|index| state.items.get(index))
            .cloned()
            .ok_or(IconViewError::InvalidPath)
    }

    pub fn path_is_selected(&self, path: &TreePath) -> Result<bool, IconViewError> {
        match self.item_at_first_index(path) {
            Ok(item) => Ok(item.is_selected()),
            Err(IconViewError::InvalidPath | IconViewError::MissingModel) => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn select_path(&self, path: &TreePath) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.get_model().ok_or(IconViewError::MissingModel)?;
        let item = self.item_at_first_index(path)?;
        self.select_item(&item)
    }

    pub fn unselect_path(&self, path: &TreePath) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.get_model().ok_or(IconViewError::MissingModel)?;
        let item = self.item_at_first_index(path)?;
        self.unselect_item(&item)
    }

    // Single and Browse modes replace the selection; every change emits selection-changed.
    fn select_item(&self, item: &Item) -> Result<(), IconViewError> {
        let mode = self.get_selection_mode();
        if item.is_selected() || mode == ListSelectionMode::None {
            return Ok(());
        }
        if mode != ListSelectionMode::Multiple {
            self.unselect_all_internal()?;
        }
        self.set_item_selected(item, true)?;
        self.selection_changed();
        Ok(())
    }

    fn unselect_item(&self, item: &Item) -> Result<(), IconViewError> {
        if !item.is_selected()
            || matches!(
                self.get_selection_mode(),
                ListSelectionMode::None | ListSelectionMode::Browse
            )
        {
            return Ok(());
        }
        self.set_item_selected(item, false)?;
        self.selection_changed();
        Ok(())
    }

    pub fn select_all(&self) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_selection_mode() != ListSelectionMode::Multiple {
            return Ok(());
        }
        let items = self.0.state.borrow().items.clone();
        let mut dirty = false;
        for item in &items {
            dirty |= self.set_item_selected(item, true)?;
        }
        if dirty {
            self.selection_changed();
        }
        Ok(())
    }

    pub fn unselect_all(&self) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_selection_mode() == ListSelectionMode::Browse {
            return Ok(());
        }
        if self.unselect_all_internal()? {
            self.selection_changed();
        }
        Ok(())
    }

    pub fn selected_foreach(
        &self,
        mut function: impl FnMut(&IconView, &TreePath),
    ) -> Result<(), IconViewError> {
        for path in &self.get_selected_items()? {
            function(self, path);
        }
        Ok(())
    }

    fn selection_changed(&self) {
        self.0.class.selection_changed(self);
        self.0.selection.emit(self);
    }

    pub fn item_activated(&self, path: &TreePath) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let (model, iter) = self.resolve(path)?;
        let event = IconViewItemEvent {
            view: self.clone(),
            model,
            path: path.clone(),
            iter,
        };
        self.0.activated.emit(&event);
        self.0.class.item_activated(&event);
        Ok(())
    }

    /// A synthetic click of the given count: the item becomes the cursor and is selected; the
    /// click that activates (single with activate-on-single-click, else double) also activates.
    pub fn click_item(&self, path: &TreePath, clicks: u32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.widget().ensure_interactive().map_err(source)?;
        let item = self.item(path)?;
        self.0.state.borrow_mut().draw_focus = false;
        self.set_cursor_item(item.iter, None)?;
        let single = self.get_activate_on_single_click();
        let activates = (clicks == 1 && single) || (clicks == 2 && !single);
        if clicks == 1 || activates {
            self.select_item(&item)?;
        }
        if activates {
            self.item_activated(path)?;
        }
        Ok(())
    }

    pub fn get_activate_on_single_click(&self) -> bool {
        self.0.flow.activate_on_single_click()
    }

    pub fn set_activate_on_single_click(&self, value: bool) {
        if self.write_refused() {
            return;
        }
        if self.get_activate_on_single_click() != value {
            self.0.flow.commit_activate_on_single_click(value);
            self.notify(IconViewProperty::ActivateOnSingleClick);
        }
    }

    pub fn get_item_orientation(&self) -> BoxOrientation {
        self.0.state.borrow().item_orientation
    }

    pub fn set_item_orientation(&self, value: BoxOrientation) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_item_orientation() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().item_orientation = value;
        if let Some(area) = self.cell_area() {
            area.set_orientation(value);
            self.area_context()?.reset();
        }
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        if self.cell_area().is_some() {
            self.update_text_cell()?;
            self.update_pixbuf_cell()?;
        }
        self.notify(IconViewProperty::ItemOrientation);
        Ok(())
    }

    fn managed_renderer(&self, kind: ManagedIconCell) -> Option<CellRenderer> {
        match kind {
            ManagedIconCell::Text => self.text_renderer().map(|cell| cell.renderer()),
            ManagedIconCell::Pixbuf => self.pixbuf_renderer().map(|cell| cell.renderer()),
        }
    }

    fn clear_managed(&self, kind: ManagedIconCell) {
        match kind {
            ManagedIconCell::Text => drop(self.0.text.take()),
            ManagedIconCell::Pixbuf => drop(self.0.pixbuf.take()),
        }
    }

    // The managed renderer, created on first use and packed like GTK: text at the end,
    // pixbuf at the start.
    fn ensure_managed_cell(&self, kind: ManagedIconCell) -> Result<CellRenderer, IconViewError> {
        if let Some(renderer) = self.managed_renderer(kind) {
            return Ok(renderer);
        }
        let area = self.area()?;
        let (renderer, packed) = match kind {
            ManagedIconCell::Text => {
                let cell = CellRendererText::new();
                let renderer = cell.renderer();
                self.0.text.replace(Some(cell));
                let packed = area.layout_pack_end(&renderer, false);
                (renderer, packed)
            }
            ManagedIconCell::Pixbuf => {
                let cell = CellRendererPixbuf::new();
                let renderer = cell.renderer();
                self.0.pixbuf.replace(Some(cell));
                let packed = area.layout_pack_start(&renderer, false);
                (renderer, packed)
            }
        };
        if let Err(error) = packed {
            self.clear_managed(kind);
            return Err(source(error));
        }
        Ok(renderer)
    }

    fn remove_managed_cell(&self, kind: ManagedIconCell) -> Result<(), IconViewError> {
        let Some(renderer) = self.managed_renderer(kind) else {
            return Ok(());
        };
        let removed = self.area()?.remove(&renderer).map_err(source);
        self.clear_managed(kind);
        removed
    }

    // Binds the text or markup column and applies orientation-dependent alignment; the
    // renderer's notifications are frozen so observers see one committed presentation.
    fn update_text_cell(&self) -> Result<(), IconViewError> {
        let (column, property) = if self.get_markup_column() >= 0 {
            (self.get_markup_column(), "markup")
        } else {
            (self.get_text_column(), "text")
        };
        if column < 0 {
            return self.remove_managed_cell(ManagedIconCell::Text);
        }
        let renderer = self.ensure_managed_cell(ManagedIconCell::Text)?;
        let layout = self.area()?.layout();
        layout.clear_attributes(&renderer).map_err(source)?;
        layout
            .add_attribute(&renderer, property, column as usize)
            .map_err(source)?;
        let vertical = self.get_item_orientation() == BoxOrientation::Vertical;
        let (alignment, xalign, yalign) = if vertical {
            (ICON_CELL_ALIGNMENT_CENTER, ICON_CELL_CENTER_ALIGNMENT, 0.0)
        } else {
            (0, 0.0, ICON_CELL_CENTER_ALIGNMENT)
        };
        let _freeze = renderer.freeze_notifications();
        for (name, value) in [
            ("alignment", CellValue::I32(alignment)),
            ("wrap-mode", CellValue::I32(ICON_CELL_WRAP_WORD_CHARACTER)),
            ("xalign", CellValue::F32(xalign)),
            ("yalign", CellValue::F32(yalign)),
        ] {
            renderer.set_property(name, value).map_err(source)?;
        }
        Ok(())
    }

    fn update_pixbuf_cell(&self) -> Result<(), IconViewError> {
        let column = self.get_pixbuf_column();
        if column < 0 {
            return self.remove_managed_cell(ManagedIconCell::Pixbuf);
        }
        let renderer = self.ensure_managed_cell(ManagedIconCell::Pixbuf)?;
        let layout = self.area()?.layout();
        layout.clear_attributes(&renderer).map_err(source)?;
        layout
            .add_attribute(&renderer, "pixbuf", column as usize)
            .map_err(source)?;
        let vertical = self.get_item_orientation() == BoxOrientation::Vertical;
        let _freeze = renderer.freeze_notifications();
        if vertical {
            renderer.set_alignment(ICON_CELL_CENTER_ALIGNMENT, 1.0)
        } else {
            renderer.set_alignment(0.0, 0.0)
        }
        .map_err(source)
    }

    // GTK's first-item heuristic writes wrap-width and then width, in separate calls.
    fn adjust_wrap_width(&self, host: &CellRenderContext) -> Result<(), IconViewError> {
        let Some(text) = self.text_renderer() else {
            return Ok(());
        };
        let mut host = host.clone();
        host.widget = self.widget();
        let pixbuf = self.pixbuf_renderer();
        let pixbuf_width = match &pixbuf {
            Some(pixbuf) => {
                let size = pixbuf
                    .renderer()
                    .get_preferred_width(&host)
                    .map_err(source)?;
                i64::from(size.minimum)
            }
            None => 0,
        };
        let item_width = i64::from(self.get_item_width());
        let mut width = if item_width >= 0 {
            let available = if self.get_item_orientation() == BoxOrientation::Vertical {
                item_width
            } else {
                item_width - pixbuf_width
            };
            available - i64::from(self.get_item_padding()) * 4
        } else {
            (pixbuf_width * 2).max(ICON_TEXT_MINIMUM_WRAP_WIDTH)
        };
        if pixbuf.is_some() {
            width = (width * 2).max(ICON_TEXT_MINIMUM_WRAP_WIDTH);
        }
        let width = i32::try_from(width).map_err(|_| IconViewError::InvalidValue)?;
        let renderer = text.renderer();
        for property in ["wrap-width", "width"] {
            renderer
                .set_property(property, CellValue::I32(width))
                .map_err(source)?;
        }
        Ok(())
    }

    fn stop_editing(&self) -> Result<(), IconViewError> {
        match self.cell_area() {
            Some(area) => area.stop_editing(true).map_err(source),
            None => Ok(()),
        }
    }

    fn invalidate_item_sizes(&self) -> Result<(), IconViewError> {
        self.0.state.borrow_mut().allocation = None;
        self.widget().queue_resize().map_err(source)
    }

    pub fn get_spacing(&self) -> i32 {
        self.0.state.borrow().spacing
    }

    pub fn set_spacing(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_spacing() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().spacing = value;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::Spacing);
        Ok(())
    }

    pub fn get_column_spacing(&self) -> u32 {
        self.0.flow.column_spacing()
    }

    pub fn set_column_spacing(&self, value: u32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_column_spacing() == value {
            return Ok(());
        }
        // The flow base notifies the same property on the shared widget: one notify, as GTK.
        let _freeze = self.widget().freeze_notify();
        self.0.flow.set_column_spacing(value).map_err(source)?;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::ColumnSpacing);
        Ok(())
    }

    pub fn get_row_spacing(&self) -> u32 {
        self.0.flow.row_spacing()
    }

    pub fn set_row_spacing(&self, value: u32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_row_spacing() == value {
            return Ok(());
        }
        // The flow base notifies the same property on the shared widget: one notify, as GTK.
        let _freeze = self.widget().freeze_notify();
        self.0.flow.set_row_spacing(value).map_err(source)?;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::RowSpacing);
        Ok(())
    }

    pub fn get_columns(&self) -> i32 {
        self.0.state.borrow().columns
    }

    pub fn set_columns(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        // The direct setter stores any value (the property's paramspec stops at -1).
        if self.get_columns() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().columns = value;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::Columns);
        Ok(())
    }

    pub fn get_item_width(&self) -> i32 {
        self.0.state.borrow().item_width
    }

    pub fn set_item_width(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_item_width() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().item_width = value;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        if self.cell_area().is_some() {
            self.update_text_cell()?;
        }
        self.notify(IconViewProperty::ItemWidth);
        Ok(())
    }

    pub fn get_item_padding(&self) -> u32 {
        self.0.state.borrow().padding
    }

    pub fn set_item_padding(&self, value: u32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_item_padding() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().padding = value;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::ItemPadding);
        Ok(())
    }

    pub fn get_margin(&self) -> u32 {
        self.0.state.borrow().margin
    }

    pub fn set_margin(&self, value: u32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_margin() == value {
            return Ok(());
        }
        self.0.state.borrow_mut().margin = value;
        self.stop_editing()?;
        self.invalidate_item_sizes()?;
        self.notify(IconViewProperty::Margin);
        Ok(())
    }

    pub fn get_text_column(&self) -> i32 {
        self.0.state.borrow().text_column
    }

    pub fn set_text_column(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.set_text_source_column(value, false)
    }

    pub fn get_markup_column(&self) -> i32 {
        self.0.state.borrow().markup_column
    }

    pub fn set_markup_column(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.set_text_source_column(value, true)
    }

    pub fn text_renderer(&self) -> Option<CellRendererText> {
        self.0.text.borrow().clone()
    }

    pub fn pixbuf_renderer(&self) -> Option<CellRendererPixbuf> {
        self.0.pixbuf.borrow().clone()
    }

    fn set_text_source_column(&self, value: i32, markup: bool) -> Result<(), IconViewError> {
        let (current, property) = if markup {
            (self.get_markup_column(), IconViewProperty::MarkupColumn)
        } else {
            (self.get_text_column(), IconViewProperty::TextColumn)
        };
        if current == value {
            return Ok(());
        }
        if value < -1 {
            return Err(IconViewError::InvalidColumn);
        }
        if let Some(model) = self.get_model() {
            Self::validate_string_column(&model, value)?;
        }
        {
            let mut state = self.0.state.borrow_mut();
            if markup {
                state.markup_column = value;
            } else {
                state.text_column = value;
            }
            state.allocation = None;
        }
        if !self.0.disposed.get() {
            self.stop_editing()?;
            self.update_text_cell()?;
            self.widget().queue_resize().map_err(source)?;
        }
        self.notify(property);
        Ok(())
    }

    pub fn get_pixbuf_column(&self) -> i32 {
        self.0.state.borrow().pixbuf_column
    }

    pub fn set_pixbuf_column(&self, column: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if self.get_pixbuf_column() == column {
            return Ok(());
        }
        if column < -1 {
            return Err(IconViewError::InvalidColumn);
        }
        if let Some(model) = self.get_model() {
            Self::validate_pixbuf_column(&model, column)?;
        }
        {
            let mut state = self.0.state.borrow_mut();
            state.pixbuf_column = column;
            state.allocation = None;
        }
        if !self.0.disposed.get() {
            self.stop_editing()?;
            self.update_pixbuf_cell()?;
            self.widget().queue_resize().map_err(source)?;
        }
        self.notify(IconViewProperty::PixbufColumn);
        Ok(())
    }

    /// GTK's drag icon: the padded item area filled with the view background and the item
    /// painted inside without focus outlines (no frame; probe gtk2-r04 drag_icons).
    pub fn create_drag_icon(
        &self,
        path: &TreePath,
        context: &CellRenderContext,
        renderer: &crate::renderer::Renderer,
        output_profile: crate::color::RgbProfile,
        coverage: crate::vector_render::VectorCoverage,
    ) -> Result<crate::renderer::VectorRenderedFrame, IconViewError> {
        // gtk_icon_view_create_drag_icon looks the item up by the path's first index.
        let item = self.item_at_first_index(path)?;
        let laid_out = self.laid_out_item(item.iter)?;
        let (allocated, row_context, _) = laid_out.ok_or(IconViewError::MissingAllocation)?;
        let mut host = context.clone();
        host.widget = self.widget();
        let style = self.widget().get_style_context().map_err(source)?;
        let outer = allocated.background;
        let outer_clip = crate::vector_render::VectorClipRect::from_rect(outer).map_err(source)?;
        let mut request = StyleRenderRequest::new(host.clone(), outer);
        request.clip = Some(outer_clip);
        let mut paint = request
            .paint_default(StylePrimitive::Background, Some(&style))
            .map_err(source)?;
        let focused = self.widget().has_focus() && self.0.state.borrow().cursor == Some(item.iter);
        let painted = IconPaintItem {
            allocated: &allocated,
            context: &row_context,
            focused,
            draw_focus: false,
        };
        let inside = self.paint_item(&painted, &host, &style, outer_clip)?;
        paint.clipped_fills.extend(inside.clipped_fills);
        let (x, y) = (outer.x(), outer.y());
        let (width, height) = (outer.width(), outer.height());
        let transform =
            crate::vector_transform::VectorTransform::translation(-(x as f64), -(y as f64))
                .map_err(source)?;
        let fills = paint
            .clipped_fills
            .into_iter()
            .map(|fill| fill.transformed(transform).map_err(source))
            .collect::<Result<Vec<_>, _>>()?;
        let dimensions = crate::geometry::PixelDimensions::new(width, height).map_err(source)?;
        let scene = crate::vector_render::VectorScene::prepare_clipped_paints(
            dimensions,
            crate::surface::RgbaPixel::BLACK,
            output_profile,
            coverage,
            &fills,
        )
        .map_err(source)?;
        renderer.render_vector(&scene).map_err(source)
    }

    pub fn get_reorderable(&self) -> bool {
        self.0.state.borrow().reorderable
    }

    pub fn set_reorderable(&self, value: bool) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.widget().ensure_live().map_err(source)?;
        if self.get_reorderable() == value {
            return Ok(());
        }
        if value {
            use crate::selection_data::{SelectionTargetEntry, SelectionTargetFlags};
            let flags = SelectionTargetFlags::new(SelectionTargetFlags::SAME_WIDGET);
            let row = crate::column_store::TREE_MODEL_ROW_TARGET;
            let targets =
                [SelectionTargetEntry::new(row, flags.map_err(source)?, 0).map_err(source)?];
            let actions = crate::gdk_drag::GdkDragActions::new([GdkDragAction::Move]);
            let mask = crate::gdk_event::GDK_BUTTON1_MASK;
            self.enable_model_drag_source(mask, &targets, actions)?;
            self.enable_model_drag_dest(&targets, actions)?;
        } else {
            self.unset_model_drag_source()?;
            self.unset_model_drag_dest()?;
        }
        self.0.state.borrow_mut().reorderable = value;
        self.notify(IconViewProperty::Reorderable);
        Ok(())
    }

    /// A path without a row stores no destination. Above the first row of an empty model
    /// marks an empty-view drop, which get_drag_dest_item reports as the first path.
    pub fn set_drag_dest_item(
        &self,
        path: Option<&TreePath>,
        position: IconViewDropPosition,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let empty_view_drop = match (path, self.get_model()) {
            (Some(path), Some(model)) => {
                position == IconViewDropPosition::Above
                    && path.indices() == [0]
                    && model.iter_n_children(None).map_err(source)? == 0
            }
            _ => false,
        };
        let iter = path.and_then(|path| self.resolve(path).ok().map(|(_, iter)| iter));
        {
            let mut state = self.0.state.borrow_mut();
            if state.drag_destination == iter
                && state.drag_position == position
                && state.empty_view_drop == empty_view_drop
            {
                return Ok(());
            }
            state.drag_destination = iter;
            state.drag_position = position;
            state.empty_view_drop = empty_view_drop;
        }
        self.widget().queue_draw().map_err(source)
    }

    pub fn get_drag_dest_item(
        &self,
    ) -> Result<(Option<TreePath>, IconViewDropPosition), IconViewError> {
        let (iter, position, empty_view_drop) = {
            let state = self.0.state.borrow();
            (
                state.drag_destination,
                state.drag_position,
                state.empty_view_drop,
            )
        };
        let path = match (iter, self.get_model()) {
            (Some(iter), Some(model)) if model.iter_is_valid(&iter) => {
                Some(model.get_path(&iter).map_err(source)?)
            }
            _ if empty_view_drop => Some(TreePath::new_first()),
            _ => None,
        };
        Ok((path, position))
    }

    // Widget point plus scroll values hit-tests items; as in GTK, the unshifted point against
    // the bin-window cell picks the side: outer quarters give a side, the middle Into.
    pub fn get_dest_item_at_pos(
        &self,
        x: i64,
        y: i64,
    ) -> Result<Option<(TreePath, IconViewDropPosition)>, IconViewError> {
        if x < 0 || y < 0 {
            return Err(IconViewError::InvalidValue);
        }
        let [horizontal, vertical] = self.axes()?;
        let shifted_x = (x as f64 + horizontal.get_value()).trunc() as i64;
        let shifted_y = (y as f64 + vertical.get_value()).trunc() as i64;
        let Some((item, _)) = self.item_at_coords(shifted_x, shifted_y, false)? else {
            return Ok(None);
        };
        let bounds = self.stored_layout()?.bounds;
        let (left, top) = (item.cell.x() - bounds.x(), item.cell.y() - bounds.y());
        let (width, height) = (i64::from(item.cell.width()), i64::from(item.cell.height()));
        let position = if x < left + width / ICON_DROP_REGION_PARTS {
            IconViewDropPosition::Left
        } else if x > left + width * ICON_DROP_FAR_PART / ICON_DROP_REGION_PARTS {
            IconViewDropPosition::Right
        } else if y < top + height / ICON_DROP_REGION_PARTS {
            IconViewDropPosition::Above
        } else if y > top + height * ICON_DROP_FAR_PART / ICON_DROP_REGION_PARTS {
            IconViewDropPosition::Below
        } else {
            IconViewDropPosition::Into
        };
        Ok(Some((self.item_path(&item.iter)?, position)))
    }

    pub fn get_tooltip_column(&self) -> i32 {
        self.0.state.borrow().tooltip_column
    }

    pub fn set_tooltip_column(&self, value: i32) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let previous = self.get_tooltip_column();
        if previous == value {
            return Ok(());
        }
        let widget = self.widget();
        if value == -1 {
            if let Some(handler) = self.0.tooltip_handler.take() {
                widget.disconnect_query_tooltip(handler);
            }
            widget.set_has_tooltip(false).map_err(source)?;
        } else if previous == -1 {
            if self.0.tooltip_handler.get().is_none() {
                let weak = self.downgrade();
                let handler = widget.connect_query_tooltip(move |query| {
                    let Some(view) = weak.upgrade() else {
                        return false;
                    };
                    view.query_column_tooltip(query).unwrap_or_else(|error| {
                        view.record(error);
                        false
                    })
                });
                self.0.tooltip_handler.set(Some(handler.map_err(source)?));
            }
            widget.set_has_tooltip(true).map_err(source)?;
        }
        self.0.state.borrow_mut().tooltip_column = value;
        self.notify(IconViewProperty::TooltipColumn);
        Ok(())
    }

    fn query_column_tooltip(
        &self,
        query: &crate::widget::WidgetTooltipQuery,
    ) -> Result<bool, IconViewError> {
        let column = self.get_tooltip_column();
        if column < 0 {
            return Ok(false);
        }
        let (x, y) = (i64::from(query.x), i64::from(query.y));
        let Some(item) = self.get_tooltip_context(x, y, query.keyboard)? else {
            return Ok(false);
        };
        let value = item
            .model
            .get_value(&item.iter, column as usize)
            .map_err(source)?;
        let crate::column_store::ColumnValue::String(Some(markup)) = value else {
            return Ok(false);
        };
        query.tooltip.set_markup(Some(&markup)).map_err(source)?;
        self.set_tooltip_item(&query.tooltip, &item.path)?;
        Ok(true)
    }

    pub fn tooltip_text(&self, path: &TreePath) -> Result<Option<String>, IconViewError> {
        let column = self.get_tooltip_column();
        if column < 0 {
            return Ok(None);
        }
        let (model, iter) = self.resolve(path)?;
        match model.get_value(&iter, column as usize).map_err(source)? {
            crate::column_store::ColumnValue::String(text) => Ok(text),
            _ => Err(IconViewError::InvalidColumn),
        }
    }

    /// Keyboard tooltips use the cursor; pointer tooltips convert widget coordinates to the
    /// bin window and need a renderer under the point.
    pub fn get_tooltip_context(
        &self,
        x: i64,
        y: i64,
        keyboard: bool,
    ) -> Result<Option<IconViewItemEvent>, IconViewError> {
        let path = if keyboard {
            self.get_cursor()?.0
        } else {
            let (x, y) = self.convert_widget_to_bin_window_coords(x, y)?;
            self.get_path_at_pos(x, y)?
        };
        let Some(path) = path else {
            return Ok(None);
        };
        let (model, iter) = self.resolve(&path)?;
        Ok(Some(IconViewItemEvent {
            view: self.clone(),
            model,
            path,
            iter,
        }))
    }

    pub fn set_tooltip_item(
        &self,
        tooltip: &crate::tooltip::Tooltip,
        path: &TreePath,
    ) -> Result<(), IconViewError> {
        self.set_tooltip_cell(tooltip, path, None)
    }

    /// The tip area is the cell rectangle in widget coordinates; nothing is set before the
    /// item is laid out.
    pub fn set_tooltip_cell(
        &self,
        tooltip: &crate::tooltip::Tooltip,
        path: &TreePath,
        renderer: Option<&CellRenderer>,
    ) -> Result<(), IconViewError> {
        let Some(rectangle) = self.get_cell_rect(path, renderer)? else {
            return Ok(());
        };
        tooltip
            .set_tip_area(Some(gdk_rectangle(rectangle)?))
            .map_err(source)
    }

    /// The cursor path and the area's focus cell, as GTK reports them.
    pub fn get_cursor(&self) -> Result<(Option<TreePath>, Option<CellRenderer>), IconViewError> {
        let cursor = self.0.state.borrow().cursor;
        let (Some(model), Some(iter)) = (self.get_model(), cursor) else {
            return Ok((None, None));
        };
        if !model.iter_is_valid(&iter) {
            return Ok((None, None));
        }
        let path = model.get_path(&iter).map_err(source)?;
        let cell = self.cell_area().and_then(|area| area.get_focus_cell());
        Ok((Some(path), cell))
    }

    /// Editing stops, the cursor and focus cell move and the item scrolls into view;
    /// start_editing then activates the item's editable cells at its laid-out cell area.
    pub fn set_cursor(
        &self,
        path: &TreePath,
        cell: Option<&CellRenderer>,
        start_editing: bool,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        let area = self.area()?;
        area.stop_editing(true).map_err(source)?;
        if let Some(cell) = cell {
            if !area
                .layout()
                .get_cells()
                .iter()
                .any(|other| other.id() == cell.id())
            {
                return Err(IconViewError::InvalidValue);
            }
        }
        let item = self.item(path)?;
        self.set_cursor_item(item.iter, cell)?;
        self.scroll_to_path(path, false, 0.0, 0.0)?;
        if start_editing {
            self.activate_item(&item, true)?;
        }
        Ok(())
    }

    // Port of the private cursor setter: redraw, cursor and focus-cell update (the first
    // focusable cell when none has focus) and the accessible active-descendant notice.
    fn set_cursor_item(
        &self,
        iter: ColumnIter,
        cell: Option<&CellRenderer>,
    ) -> Result<(), IconViewError> {
        let area = self.area()?;
        if self.widget().get_realized() {
            self.widget().queue_draw().map_err(source)?;
        }
        let focus = area.get_focus_cell();
        let same_cell = cell.is_none_or(|cell| focus.is_some_and(|focus| focus.id() == cell.id()));
        if self.0.state.borrow().cursor == Some(iter) && same_cell {
            return Ok(());
        }
        self.0.state.borrow_mut().cursor = Some(iter);
        match cell {
            Some(cell) => area.set_focus_cell(Some(cell)),
            None if area.get_focus_cell().is_none() => {
                area.focus(CellFocusDirection::TabForward).map_err(source)?;
            }
            None => {}
        }
        let index = self
            .0
            .state
            .borrow()
            .items
            .iter()
            .position(|item| item.iter == iter);
        let Some(index) = index.and_then(|index| i32::try_from(index).ok()) else {
            return Ok(());
        };
        let accessible = self.get_accessible()?;
        if let Some(child) = accessible.ref_child(index).map_err(source)? {
            accessible.notify_active_descendant(Some(&child));
        }
        Ok(())
    }

    fn cursor_item(&self) -> Option<Item> {
        let state = self.0.state.borrow();
        let cursor = state.cursor?;
        state.items.iter().find(|item| item.iter == cursor).cloned()
    }

    fn item_for(&self, iter: ColumnIter) -> Option<Item> {
        let state = self.0.state.borrow();
        state.items.iter().find(|item| item.iter == iter).cloned()
    }

    // The scrolled layout entry of an item with its row context and render host.
    fn laid_out_item(
        &self,
        iter: ColumnIter,
    ) -> Result<Option<(IconViewItemAllocation, CellAreaContext, CellRenderContext)>, IconViewError>
    {
        if self.0.state.borrow().allocation.is_none() {
            return Ok(None);
        }
        let allocation = self.allocation()?;
        let Some(item) = allocation.items.into_iter().find(|item| item.iter == iter) else {
            return Ok(None);
        };
        let context = self.0.state.borrow().row_contexts.get(item.row).cloned();
        let host = self.0.frame_context.borrow().clone();
        Ok(context
            .zip(host)
            .map(|(context, host)| (item, context, host)))
    }

    fn apply_item(&self, iter: &ColumnIter) -> Result<(), IconViewError> {
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        self.area()?
            .apply_attributes(&model, iter, false, false)
            .map_err(source)
    }

    // Activates an item's cells with its row context at the laid-out cell area; an item
    // that has no layout yet has no cell area to activate.
    fn activate_item(&self, item: &Item, edit_only: bool) -> Result<bool, IconViewError> {
        let Some((allocated, context, host)) = self.laid_out_item(item.iter)? else {
            return Ok(false);
        };
        self.apply_item(&item.iter)?;
        let flags = CellRendererFlags::default();
        self.area()?
            .activate(&context, &host, allocated.cell, flags, edit_only)
            .map_err(source)
    }

    /// Run-last action emission without accumulator: handlers, class handler, after handlers;
    /// the last one run gives the result (defined for move-cursor and activate-cursor-item).
    pub fn dispatch_action(
        &self,
        action: IconViewAction,
        step: FlowBoxMovementStep,
        count: i32,
    ) -> Result<bool, IconViewError> {
        self.ensure_writable()?;
        let active = Rc::new(ActiveIconAction {
            action,
            stopped: Cell::new(false),
        });
        self.0.active_actions.borrow_mut().push(active.clone());
        let result = self.run_action(&active, step, count);
        self.0
            .active_actions
            .borrow_mut()
            .retain(|other| !Rc::ptr_eq(other, &active));
        result
    }

    fn run_action(
        &self,
        active: &ActiveIconAction,
        step: FlowBoxMovementStep,
        count: i32,
    ) -> Result<bool, IconViewError> {
        let request = IconViewActionRequest {
            view: self.clone(),
            action: active.action,
            step,
            count,
        };
        let stopped = || active.stopped.get();
        let mut result = false;
        let ids = self.0.action.snapshot_ids();
        let record = |_, returned| {
            result = returned;
            false
        };
        self.0.action.emit_in(&request, &ids, record, stopped);
        if !stopped() {
            let class = &self.0.class;
            result = match active.action {
                IconViewAction::SelectAll => class.select_all(&request),
                IconViewAction::UnselectAll => class.unselect_all(&request),
                IconViewAction::SelectCursorItem => class.select_cursor_item(&request),
                IconViewAction::ToggleCursorItem => class.toggle_cursor_item(&request),
                IconViewAction::ActivateCursorItem => class.activate_cursor_item(&request),
                IconViewAction::MoveCursor => class.move_cursor(&request),
            }?;
        }
        if !stopped() {
            let ids = self.0.action_after.snapshot_ids();
            let record = |_, returned| {
                result = returned;
                false
            };
            self.0.action_after.emit_in(&request, &ids, record, stopped);
        }
        Ok(result)
    }

    /// Stops the innermost running emission of the action; false when none runs.
    pub fn stop_action_emission(&self, action: IconViewAction) -> bool {
        let active = self
            .0
            .active_actions
            .borrow()
            .iter()
            .rev()
            .find(|active| active.action == action)
            .cloned();
        active.inspect(|active| active.stopped.set(true)).is_some()
    }

    /// The class handlers GTK installs for the action signals.
    pub fn default_action(&self, request: &IconViewActionRequest) -> Result<bool, IconViewError> {
        match request.action {
            IconViewAction::SelectAll => self.select_all()?,
            IconViewAction::UnselectAll => self.unselect_all()?,
            IconViewAction::SelectCursorItem => self.select_cursor_item()?,
            IconViewAction::ToggleCursorItem => self.toggle_cursor_item()?,
            IconViewAction::ActivateCursorItem => return self.activate_cursor_item(),
            IconViewAction::MoveCursor => return self.move_cursor(request.step, request.count),
        }
        Ok(false)
    }

    fn select_cursor_item(&self) -> Result<(), IconViewError> {
        let Some(item) = self.cursor_item() else {
            return Ok(());
        };
        self.unselect_all_internal()?;
        self.select_item(&item)
    }

    fn toggle_cursor_item(&self) -> Result<(), IconViewError> {
        let Some(item) = self.cursor_item() else {
            return Ok(());
        };
        match self.get_selection_mode() {
            ListSelectionMode::None => Ok(()),
            ListSelectionMode::Browse => self.select_item(&item),
            ListSelectionMode::Single if item.is_selected() => self.unselect_item(&item),
            ListSelectionMode::Single => self.select_item(&item),
            ListSelectionMode::Multiple => {
                self.set_item_selected(&item, !item.is_selected())?;
                self.selection_changed();
                Ok(())
            }
        }
    }

    fn activate_cursor_item(&self) -> Result<bool, IconViewError> {
        let Some(item) = self.cursor_item() else {
            return Ok(false);
        };
        self.activate_item(&item, false)?;
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        self.item_activated(&model.get_path(&item.iter).map_err(source)?)?;
        Ok(true)
    }

    /// Without focus nothing moves; otherwise editing stops, focus is grabbed and the step
    /// runs with the extend/modify state of the event being dispatched.
    fn move_cursor(&self, step: FlowBoxMovementStep, count: i32) -> Result<bool, IconViewError> {
        let widget = self.widget();
        if !widget.has_focus() {
            return Ok(false);
        }
        self.area()?.stop_editing(false).map_err(source)?;
        widget.grab_focus().map_err(source)?;
        let modifiers = self.current_selection_modifiers()?;
        match step {
            FlowBoxMovementStep::LogicalPositions | FlowBoxMovementStep::VisualPositions => {
                self.move_cursor_line(count, false, modifiers)?
            }
            FlowBoxMovementStep::DisplayLines => self.move_cursor_line(count, true, modifiers)?,
            FlowBoxMovementStep::Pages => self.move_cursor_page(count, modifiers)?,
            FlowBoxMovementStep::BufferEnds => self.move_cursor_end(count, modifiers)?,
        }
        self.0.state.borrow_mut().draw_focus = true;
        Ok(true)
    }

    // Extend and modify state of the event being dispatched; neither outside dispatch.
    fn current_selection_modifiers(&self) -> Result<CursorModifiers, IconViewError> {
        let widget = self.widget();
        let runtime = widget.current_event_runtime().map_err(source)?;
        let state = runtime
            .and_then(|runtime| runtime.get_current_event())
            .and_then(|event| event.get_state());
        let Some(state) = state else {
            return Ok(CursorModifiers::default());
        };
        let masks = selection_masks(&widget);
        Ok(CursorModifiers {
            extend: state & masks.extend == masks.extend,
            modify: state & masks.modify == masks.modify,
        })
    }

    /// Laid-out items in model order, with unscrolled frame rectangles.
    fn layout_items(&self) -> Vec<IconViewItemAllocation> {
        let state = self.0.state.borrow();
        state
            .allocation
            .as_ref()
            .map_or_else(Vec::new, |allocation| allocation.items.clone())
    }

    // Area focus moves between cells first, then the cursor steps a row or column until an
    // item takes focus; failure runs keynav-failed, a toplevel tab and restores the cell.
    fn move_cursor_line(
        &self,
        count: i32,
        vertical: bool,
        modifiers: CursorModifiers,
    ) -> Result<(), IconViewError> {
        let widget = self.widget();
        let rtl = widget.direction() == WidgetLayoutDirection::RightToLeft;
        let count = if !vertical && rtl { -count } else { count };
        let (direction, focus) = match (vertical, count < 0) {
            (true, true) => (CellFocusDirection::Up, WidgetFocusDirection::Up),
            (true, false) => (CellFocusDirection::Down, WidgetFocusDirection::Down),
            (false, true) => (CellFocusDirection::Left, WidgetFocusDirection::Left),
            (false, false) => (CellFocusDirection::Right, WidgetFocusDirection::Right),
        };
        let area = self.area()?;
        let layout = self.layout_items();
        let cursor = self.0.state.borrow().cursor;
        let mut saved = None;
        let target = match cursor {
            None => {
                let first = if count > 0 {
                    layout.first()
                } else {
                    layout.last()
                };
                if let Some(first) = first {
                    self.apply_item(&first.iter)?;
                    area.focus(direction).map_err(source)?;
                }
                first.cloned()
            }
            Some(cursor) => {
                saved = area.get_focus_cell();
                let step = if count > 0 { 1 } else { -1 };
                let (rows, columns) = if vertical { (step, 0) } else { (0, step) };
                let mut current = layout.iter().find(|item| item.iter == cursor);
                while let Some(item) = current {
                    self.apply_item(&item.iter)?;
                    if area.focus(direction).map_err(source)? {
                        break;
                    }
                    current = find_item(&layout, item, rows, columns);
                }
                current.cloned()
            }
        };
        let Some(target) = target else {
            if !widget.keynav_failed(focus).map_err(source)? {
                let tab = if count < 0 {
                    WidgetFocusDirection::TabBackward
                } else {
                    WidgetFocusDirection::TabForward
                };
                widget
                    .get_toplevel()
                    .map_err(source)?
                    .child_focus(tab)
                    .map_err(source)?;
            }
            area.set_focus_cell(saved.as_ref());
            return Ok(());
        };
        let cell = area.get_focus_cell();
        self.finish_cursor_move(&layout, &target, cell.as_ref(), modifiers)
    }

    // Walks the cursor column until the next item would pass one vertical page.
    fn move_cursor_page(
        &self,
        count: i32,
        modifiers: CursorModifiers,
    ) -> Result<(), IconViewError> {
        let layout = self.layout_items();
        let cursor = self.0.state.borrow().cursor;
        let Some(start) =
            cursor.and_then(|cursor| layout.iter().position(|item| item.iter == cursor))
        else {
            return Ok(());
        };
        let column = layout[start].column;
        let page = self
            .get_vadjustment()
            .map_or(0.0, |axis| axis.get_page_size());
        let limit = (layout[start].cell.y() as f64 + f64::from(count) * page).trunc() as i64;
        let mut index = start;
        loop {
            let next = if count > 0 {
                (index + 1..layout.len()).find(|&next| layout[next].column == column)
            } else {
                (0..index).rev().find(|&next| layout[next].column == column)
            };
            let Some(next) = next else { break };
            let y = layout[next].cell.y();
            if (count > 0 && y > limit) || (count <= 0 && y < limit) {
                break;
            }
            index = next;
        }
        if index == start {
            self.error_bell();
        }
        self.finish_cursor_move(&layout, &layout[index], None, modifiers)
    }

    fn move_cursor_end(&self, count: i32, modifiers: CursorModifiers) -> Result<(), IconViewError> {
        let layout = self.layout_items();
        let target = if count < 0 {
            layout.first()
        } else {
            layout.last()
        };
        let Some(target) = target else {
            return Ok(());
        };
        if self.0.state.borrow().cursor == Some(target.iter) {
            self.error_bell();
        }
        self.finish_cursor_move(&layout, target, None, modifiers)
    }

    fn error_bell(&self) {
        if let Err(error) = self.widget().request_error_bell() {
            self.record(IconViewError::Source(format!("{error:?}")));
        }
    }

    // Shared tail of keyboard moves: anchor, cursor, the anchor-to-cursor rectangle
    // selection unless modify is held, scrolling and one selection-changed emission.
    fn finish_cursor_move(
        &self,
        layout: &[IconViewItemAllocation],
        target: &IconViewItemAllocation,
        cell: Option<&CellRenderer>,
        modifiers: CursorModifiers,
    ) -> Result<(), IconViewError> {
        let mode = self.get_selection_mode();
        {
            let mut state = self.0.state.borrow_mut();
            if modifiers.modify
                || !modifiers.extend
                || state.anchor.is_none()
                || mode != ListSelectionMode::Multiple
            {
                state.anchor = Some(target.iter);
            }
        }
        self.set_cursor_item(target.iter, cell)?;
        let mut dirty = false;
        if !modifiers.modify && mode != ListSelectionMode::None {
            dirty = self.unselect_all_internal()?;
            let anchor = self.0.state.borrow().anchor;
            let anchor = anchor
                .and_then(|anchor| layout.iter().find(|item| item.iter == anchor))
                .unwrap_or(target);
            let rows = anchor.row.min(target.row)..=anchor.row.max(target.row);
            let columns = anchor.column.min(target.column)..=anchor.column.max(target.column);
            for allocated in layout {
                if !rows.contains(&allocated.row) || !columns.contains(&allocated.column) {
                    continue;
                }
                if let Some(item) = self.item_for(allocated.iter) {
                    dirty |= self.set_item_selected(&item, true)?;
                }
            }
        }
        self.scroll_to_item(target.iter, None)?;
        if dirty {
            self.selection_changed();
        }
        Ok(())
    }

    pub fn get_hadjustment(&self) -> Option<Adjustment> {
        self.0.flow.hadjustment()
    }

    pub fn get_vadjustment(&self) -> Option<Adjustment> {
        self.0.flow.vadjustment()
    }

    fn axes(&self) -> Result<[Adjustment; 2], IconViewError> {
        let horizontal = self.get_hadjustment().ok_or(IconViewError::Destroyed)?;
        let vertical = self.get_vadjustment().ok_or(IconViewError::Destroyed)?;
        Ok([horizontal, vertical])
    }

    pub fn set_hadjustment(&self, adjustment: Option<&Adjustment>) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.set_scroll_adjustment(true, adjustment)
    }

    pub fn set_vadjustment(&self, adjustment: Option<&Adjustment>) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        self.set_scroll_adjustment(false, adjustment)
    }

    fn set_scroll_adjustment(
        &self,
        horizontal: bool,
        adjustment: Option<&Adjustment>,
    ) -> Result<(), IconViewError> {
        let adjustment = match adjustment {
            Some(adjustment) => adjustment.clone(),
            None => Adjustment::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0).map_err(source)?,
        };
        let old = if horizontal {
            self.get_hadjustment()
        } else {
            self.get_vadjustment()
        };
        if old.is_some_and(|old| old.same_owner(&adjustment)) {
            return Ok(());
        }
        if horizontal {
            self.0.flow.set_hadjustment(Some(adjustment))
        } else {
            self.0.flow.set_vadjustment(Some(adjustment))
        }
        .map_err(source)?;
        // GtkScrollable's adjustment properties notify on every replacement.
        self.widget().notify_property(if horizontal {
            "hadjustment"
        } else {
            "vadjustment"
        });
        self.invalidate_item_sizes()
    }

    // GTK's adjustment values: upper covers the content or the allocation and pages are the
    // allocation; in RTL the right edge of the visible area stays fixed.
    fn configure_viewport(&self, allocation: &IconViewAllocation) -> Result<(), IconViewError> {
        let [horizontal, vertical] = self.axes()?;
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let bounds = allocation.bounds;
        for (axis, page, content, mirrored) in [
            (horizontal, bounds.width(), allocation.content_width, rtl),
            (vertical, bounds.height(), allocation.content_height, false),
        ] {
            let page = f64::from(page);
            let upper = page.max(f64::from(content));
            let value = if mirrored {
                (upper - page) - (axis.get_upper() - axis.get_value() - axis.get_page_size())
            } else {
                axis.get_value()
            };
            let value = value.min(upper - page).max(0.0);
            let (step, page_increment) = (
                page * ICON_SCROLL_STEP_FRACTION,
                page * ICON_SCROLL_PAGE_FRACTION,
            );
            axis.configure(value, 0.0, upper, step, page_increment, page)
                .map_err(source)?;
        }
        Ok(())
    }

    /// Scrolls now when realized and laid out, else waits for the next allocation following
    /// its row; a path without a row is ignored like GTK's empty row reference.
    pub fn scroll_to_path(
        &self,
        path: &TreePath,
        use_align: bool,
        row_align: f32,
        col_align: f32,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        if !(0.0..=1.0).contains(&row_align) || !(0.0..=1.0).contains(&col_align) {
            return Err(IconViewError::InvalidValue);
        }
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        let mut iter = ColumnIter::invalid();
        let found = match path.indices().first() {
            Some(&first) => {
                let first = TreePath::from_indices(&[first]).map_err(source)?;
                model.get_iter(&mut iter, &first).map_err(source)?
            }
            None => false,
        };
        let alignment = use_align.then_some((row_align, col_align));
        let laid_out = found && self.laid_out_item(iter)?.is_some();
        if !laid_out || !self.widget().get_realized() {
            let request = found.then_some(IconViewScrollRequest { iter, alignment });
            self.0.state.borrow_mut().scroll_request = request;
            return Ok(());
        }
        self.scroll_to_item(iter, alignment)
    }

    pub fn resume_logical_scroll(&self) -> Result<(), IconViewError> {
        if self.widget().get_realized() && self.0.state.borrow().allocation.is_some() {
            self.apply_scroll_request()?;
        }
        Ok(())
    }

    fn apply_scroll_request(&self) -> Result<(), IconViewError> {
        let Some(request) = self.0.state.borrow_mut().scroll_request.take() else {
            return Ok(());
        };
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        if !model.iter_is_valid(&request.iter) {
            return Ok(());
        }
        self.scroll_to_item(request.iter, request.alignment)
    }

    // GTK's scroll arithmetic on the padded item area in widget coordinates: an alignment
    // sets both values, otherwise each axis animates the nearest edge into view.
    fn scroll_to_item(
        &self,
        iter: ColumnIter,
        alignment: Option<(f32, f32)>,
    ) -> Result<(), IconViewError> {
        let Some((item, _, _)) = self.laid_out_item(iter)? else {
            return Ok(());
        };
        let bounds = self.stored_layout()?.bounds;
        let background = item.background;
        let [horizontal, vertical] = self.axes()?;
        for (axis, leading, size, viewport, align) in [
            (
                vertical,
                background.y() - bounds.y(),
                background.height(),
                bounds.height(),
                alignment.map(|(row, _)| row),
            ),
            (
                horizontal,
                background.x() - bounds.x(),
                background.width(),
                bounds.width(),
                alignment.map(|(_, column)| column),
            ),
        ] {
            let (size, viewport) = (i64::from(size), i64::from(viewport));
            let value = axis.get_value();
            if let Some(align) = align {
                let offset = leading as f64 - f64::from(align) * (viewport - size) as f64;
                axis.set_value(value + offset).map_err(source)?;
            } else if leading < 0 {
                axis.animate_to_value(value + leading as f64)
                    .map_err(source)?;
            } else if leading + size > viewport {
                let overflow = (leading + size - viewport) as f64;
                axis.animate_to_value(value + overflow).map_err(source)?;
            }
        }
        Ok(())
    }

    /// GTK layout: columns and the clamped item width come from fresh-context item widths;
    /// each row measures heights in a shared-context copy and stacks its minimum, RTL mirrored.
    pub fn allocate(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
    ) -> Result<IconViewAllocation, IconViewError> {
        self.widget().ensure_live().map_err(source)?;
        let mut host = context.clone();
        host.widget = self.widget();
        let items = self.ordered_items()?;
        let area = self.area()?;
        let shared = self.area_context()?;
        let padding = i64::from(self.get_item_padding());
        let margin = i64::from(self.get_margin());
        let column_spacing = i64::from(self.get_column_spacing());
        let row_spacing = i64::from(self.get_row_spacing());
        let width = i64::from(bounds.width());
        let rtl = self.widget().direction() == WidgetLayoutDirection::RightToLeft;
        let to_i32 = |value: i64| i32::try_from(value).map_err(|_| IconViewError::InvalidValue);
        let to_u32 = |value: i64| u32::try_from(value).map_err(|_| IconViewError::InvalidValue);
        let mut cells = Vec::with_capacity(items.len());
        let mut row_contexts = Vec::new();
        let mut content_width = width;
        let mut content_height = i64::from(bounds.height());
        let mut n_columns = 1;
        if !items.is_empty() {
            let probe = area.create_context();
            for (index, item) in items.iter().enumerate() {
                self.apply_item(&item.iter)?;
                if index == 0 {
                    self.adjust_wrap_width(&host)?;
                }
                area.get_preferred_width(&probe, &host).map_err(source)?;
            }
            let (mut minimum, mut natural) = probe.get_preferred_width();
            let fixed = self.get_item_width();
            if fixed >= 0 {
                minimum = minimum.max(fixed);
                natural = minimum;
            }
            let minimum = (i64::from(minimum) + 2 * padding).max(1) + column_spacing;
            let natural = (i64::from(natural) + 2 * padding).max(1) + column_spacing;
            let size = width - 2 * margin + column_spacing;
            n_columns = match self.get_columns() {
                columns if columns > 0 => i64::from(columns),
                _ if size <= minimum => 1,
                _ => size / minimum,
            };
            let share = size / n_columns;
            let share = if share > natural {
                natural
            } else if share < minimum {
                minimum
            } else {
                share
            };
            let item_width = share - column_spacing - 2 * padding;
            let item_width_u32 = to_u32(item_width)?;
            let stride = item_width + 2 * padding + column_spacing;
            content_width = (n_columns * stride - column_spacing + 2 * margin).max(width);
            shared.reset();
            for item in &items {
                self.apply_item(&item.iter)?;
                area.get_preferred_width(&shared, &host).map_err(source)?;
            }
            let mut y = margin;
            let per_row = usize::try_from(n_columns).map_err(|_| IconViewError::InvalidValue)?;
            for (row, chunk) in items.chunks(per_row).enumerate() {
                let row_context = area.copy_context(&shared).map_err(source)?;
                for item in chunk {
                    self.apply_item(&item.iter)?;
                    area.get_preferred_height_for_width(&row_context, &host, item_width_u32)
                        .map_err(source)?;
                }
                let height = row_context
                    .get_preferred_height_for_width(item_width_u32)
                    .map_err(source)?
                    .minimum;
                row_context.allocate(to_i32(item_width)?, to_i32(height.into())?);
                for (column, item) in chunk.iter().enumerate() {
                    let mut x = margin + column as i64 * stride + padding;
                    if rtl {
                        x = content_width - item_width - x;
                    }
                    let cell = PixelRect::new(
                        bounds.x() + x,
                        bounds.y() + y + padding,
                        item_width_u32,
                        height,
                    )
                    .map_err(source)?;
                    let background = PixelRect::new(
                        cell.x() - padding,
                        cell.y() - padding,
                        to_u32(item_width + 2 * padding)?,
                        to_u32(i64::from(height) + 2 * padding)?,
                    )
                    .map_err(source)?;
                    cells.push(IconViewItemAllocation {
                        iter: item.iter,
                        background,
                        cell,
                        row,
                        column,
                    });
                }
                row_contexts.push(row_context);
                y += i64::from(height) + 2 * padding + row_spacing;
            }
            content_height = y - row_spacing + margin;
        }
        let per_line = usize::try_from(n_columns).map_err(|_| IconViewError::InvalidValue)?;
        self.0
            .flow
            .allocate_explicit(gdk_rectangle(bounds)?, &[], per_line)
            .map_err(source)?;
        let allocation = IconViewAllocation {
            bounds,
            items: cells,
            content_width: to_u32(content_width)?,
            content_height: to_u32(content_height.max(0))?,
        };
        {
            let mut state = self.0.state.borrow_mut();
            state.allocation = Some(allocation.clone());
            state.row_contexts = row_contexts;
        }
        self.0.frame_context.replace(Some(host));
        self.configure_viewport(&allocation)?;
        if self.widget().get_realized() {
            self.apply_scroll_request()?;
        }
        self.allocation()
    }

    /// gtk_icon_view_get_preferred_* and their for-size forms; None while no render context is
    /// known, so the flow request applies as the flow layout does then.
    fn request(
        &self,
        axis: WidgetLayoutAxis,
        for_size: i32,
    ) -> Result<Option<WidgetAxisSize>, IconViewError> {
        self.widget().ensure_live().map_err(source)?;
        let to_i32 = |value: i64| i32::try_from(value).map_err(|_| IconViewError::InvalidValue);
        let margins = 2 * i64::from(self.get_margin());
        let items = self.ordered_items()?;
        let Some(first) = items.first() else {
            let both = to_i32(margins)?;
            return Ok(Some(WidgetAxisSize {
                minimum: both,
                natural: both,
            }));
        };
        let known = self.0.frame_context.borrow().clone();
        let Some(mut host) = known.or_else(|| CellRenderContext::for_widget(&self.widget()).ok())
        else {
            return Ok(None);
        };
        host.widget = self.widget();
        self.apply_item(&first.iter)?;
        self.adjust_wrap_width(&host)?;
        let n_items = i64::try_from(items.len()).map_err(|_| IconViewError::InvalidValue)?;
        let columns = i64::from(self.get_columns());
        let column_spacing = i64::from(self.get_column_spacing());
        let row_spacing = i64::from(self.get_row_spacing());
        let lines = |count: i64, per_line: i64| (count + per_line - 1) / per_line;
        let stacked = |(minimum, natural): (i64, i64), count: i64, spacing: i64| {
            (
                (minimum + spacing) * count - spacing,
                (natural + spacing) * count - spacing,
            )
        };
        let (minimum, natural) = match (axis, for_size < 0) {
            (WidgetLayoutAxis::Horizontal, true) => {
                let item = self.preferred_item_size(&host, &items, axis, -1)?;
                if columns > 0 {
                    stacked(item, columns, column_spacing)
                } else {
                    (item.0, stacked(item, n_items, column_spacing).1)
                }
            }
            (WidgetLayoutAxis::Horizontal, false) => {
                let fit = self.items_for_size(
                    &host,
                    &items,
                    WidgetLayoutAxis::Vertical,
                    for_size.into(),
                )?;
                let item = self.preferred_item_size(&host, &items, axis, fit.min_item_size)?;
                stacked(item, lines(n_items, fit.min_items), column_spacing)
            }
            (WidgetLayoutAxis::Vertical, true) => {
                let item = self.preferred_item_size(&host, &items, axis, -1)?;
                if columns > 0 {
                    stacked(item, lines(n_items, columns), row_spacing)
                } else {
                    (item.0, stacked(item, n_items, row_spacing).1)
                }
            }
            (WidgetLayoutAxis::Vertical, false) => {
                let fit = self.items_for_size(
                    &host,
                    &items,
                    WidgetLayoutAxis::Horizontal,
                    for_size.into(),
                )?;
                let item = self.preferred_item_size(&host, &items, axis, fit.max_item_size)?;
                stacked(item, lines(n_items, fit.max_items), row_spacing)
            }
        };
        Ok(Some(WidgetAxisSize {
            minimum: to_i32(minimum + margins)?,
            natural: to_i32(natural + margins)?,
        }))
    }

    /// gtk_icon_view_get_preferred_item_size, including GTK subtracting the padding again from
    /// a fitted for_size; a fixed item width raises the width, then both paddings are added.
    fn preferred_item_size(
        &self,
        host: &CellRenderContext,
        items: &[Item],
        axis: WidgetLayoutAxis,
        for_size: i64,
    ) -> Result<(i64, i64), IconViewError> {
        let area = self.area()?;
        let context = area.create_context();
        let padding = 2 * i64::from(self.get_item_padding());
        let constrained = u32::try_from(for_size - padding)
            .ok()
            .filter(|size| *size > 0);
        if constrained.is_some() {
            for item in items {
                self.apply_item(&item.iter)?;
                area.get_preferred_width(&context, host).map_err(source)?;
            }
        }
        let horizontal = axis == WidgetLayoutAxis::Horizontal;
        for item in items {
            self.apply_item(&item.iter)?;
            match (horizontal, constrained) {
                (true, None) => area.get_preferred_width(&context, host),
                (true, Some(size)) => area.get_preferred_width_for_height(&context, host, size),
                (false, None) => area.get_preferred_height(&context, host),
                (false, Some(size)) => area.get_preferred_height_for_width(&context, host, size),
            }
            .map_err(source)?;
        }
        let pair = |(minimum, natural): (i32, i32)| (i64::from(minimum), i64::from(natural));
        let (mut minimum, mut natural) = match (horizontal, constrained) {
            (true, None) => pair(context.get_preferred_width()),
            (false, None) => pair(context.get_preferred_height()),
            (true, Some(size)) => {
                let request = context
                    .get_preferred_width_for_height(size)
                    .map_err(source)?;
                (request.minimum.into(), request.natural.into())
            }
            (false, Some(size)) => {
                let request = context
                    .get_preferred_height_for_width(size)
                    .map_err(source)?;
                (request.minimum.into(), request.natural.into())
            }
        };
        let fixed = i64::from(self.get_item_width());
        if horizontal && fixed >= 0 {
            minimum = minimum.max(fixed);
            natural = minimum;
        }
        Ok(((minimum + padding).max(1), (natural + padding).max(1)))
    }

    // GLib CLAMP order: above the natural size gives natural, then below minimum gives minimum.
    fn items_for_size(
        &self,
        host: &CellRenderContext,
        items: &[Item],
        axis: WidgetLayoutAxis,
        size: i64,
    ) -> Result<IconItemFit, IconViewError> {
        let (minimum, natural) = self.preferred_item_size(host, items, axis, -1)?;
        let horizontal = axis == WidgetLayoutAxis::Horizontal;
        let spacing = i64::from(if horizontal {
            self.get_column_spacing()
        } else {
            self.get_row_spacing()
        });
        let size = size - 2 * i64::from(self.get_margin()) + spacing;
        let (minimum, natural) = (minimum + spacing, natural + spacing);
        let columns = i64::from(self.get_columns());
        let (min_items, max_items) = if columns > 0 {
            let n_items = i64::try_from(items.len()).map_err(|_| IconViewError::InvalidValue)?;
            let count = if horizontal {
                columns
            } else {
                (n_items + columns - 1) / columns
            };
            (count, count)
        } else {
            let fitting = |item: i64| if size <= item { 1 } else { size / item };
            (fitting(natural), fitting(minimum))
        };
        let padding = 2 * i64::from(self.get_item_padding());
        let item_size = |count: i64| {
            let share = size / count;
            let share = if share > natural {
                natural
            } else if share < minimum {
                minimum
            } else {
                share
            };
            share - spacing - padding
        };
        Ok(IconItemFit {
            min_items,
            min_item_size: item_size(min_items),
            max_items,
            max_item_size: item_size(max_items),
        })
    }

    // Items in model order, as GTK's item list holds them (synchronize keeps that order).
    fn ordered_items(&self) -> Result<Vec<Item>, IconViewError> {
        let Some(model) = self.get_model() else {
            return Ok(Vec::new());
        };
        let state = self.0.state.borrow();
        let live = state
            .items
            .iter()
            .filter(|item| model.iter_is_valid(&item.iter));
        Ok(live.cloned().collect())
    }

    fn stored_layout(&self) -> Result<IconViewAllocation, IconViewError> {
        let state = self.0.state.borrow();
        state
            .allocation
            .clone()
            .ok_or(IconViewError::MissingAllocation)
    }

    /// The last allocation, translated by the current scroll offsets.
    pub fn allocation(&self) -> Result<IconViewAllocation, IconViewError> {
        let mut allocation = self.stored_layout()?;
        let [horizontal, vertical] = self.axes()?;
        let x = -horizontal.get_value().trunc() as i64;
        let y = -vertical.get_value().trunc() as i64;
        for item in &mut allocation.items {
            item.background = item.background.translated(x, y).map_err(source)?;
            item.cell = item.cell.translated(x, y).map_err(source)?;
        }
        Ok(allocation)
    }

    fn allocated_item(
        &self,
        path: &TreePath,
    ) -> Result<Option<IconViewItemAllocation>, IconViewError> {
        let (_, iter) = self.resolve(path)?;
        Ok(self
            .stored_layout()?
            .items
            .into_iter()
            .find(|item| item.iter == iter))
    }

    pub fn get_item_row(&self, path: &TreePath) -> Result<i32, IconViewError> {
        self.item_grid_index(path, |item| item.row)
    }

    pub fn get_item_column(&self, path: &TreePath) -> Result<i32, IconViewError> {
        self.item_grid_index(path, |item| item.column)
    }

    // GTK reads the zero-initialized item record: an item not laid out yet sits at row and
    // column zero, and a path naming no item gives -1.
    fn item_grid_index(
        &self,
        path: &TreePath,
        select: impl Fn(&IconViewItemAllocation) -> usize,
    ) -> Result<i32, IconViewError> {
        match self.allocated_item(path) {
            Ok(item) => Ok(item.map_or(-1, |item| select(&item) as i32)),
            Err(IconViewError::MissingAllocation) => Ok(0),
            Err(IconViewError::InvalidPath | IconViewError::MissingModel) => Ok(-1),
            Err(error) => Err(error),
        }
    }

    // The bin window's offset inside the widget once realized: the scroll values negated
    // and truncated as GTK's window move does.
    fn bin_window_position(&self) -> Result<(i64, i64), IconViewError> {
        if !self.widget().get_realized() {
            return Ok((0, 0));
        }
        let [horizontal, vertical] = self.axes()?;
        Ok((
            -(horizontal.get_value().trunc() as i64),
            -(vertical.get_value().trunc() as i64),
        ))
    }

    pub fn convert_widget_to_bin_window_coords(
        &self,
        x: i64,
        y: i64,
    ) -> Result<(i64, i64), IconViewError> {
        self.widget().ensure_live().map_err(source)?;
        let (left, top) = self.bin_window_position()?;
        Ok((x - left, y - top))
    }

    // GTK hit test in bin coordinates: the first cell area widened by half spacings decides
    // (inclusive); only_in_cell also needs a renderer under the point.
    fn item_at_coords(
        &self,
        x: i64,
        y: i64,
        only_in_cell: bool,
    ) -> Result<Option<(IconViewItemAllocation, Option<CellRenderer>)>, IconViewError> {
        let layout = self.stored_layout()?;
        let (origin_x, origin_y) = (layout.bounds.x(), layout.bounds.y());
        let half_column = i64::from(self.get_column_spacing() / 2);
        let half_row = i64::from(self.get_row_spacing() / 2);
        for item in &layout.items {
            let cell = item.cell;
            let (left, top) = (cell.x() - origin_x, cell.y() - origin_y);
            let right = left + i64::from(cell.width());
            let bottom = top + i64::from(cell.height());
            if x < left - half_column
                || x > right + half_column
                || y < top - half_row
                || y > bottom + half_row
            {
                continue;
            }
            if !only_in_cell {
                return Ok(Some((item.clone(), None)));
            }
            let mut found = None;
            if x >= left && x <= right && y >= top && y <= bottom {
                let context = self.0.state.borrow().row_contexts.get(item.row).cloned();
                let host = self.0.frame_context.borrow().clone();
                if let (Some(context), Some(host)) = (context, host) {
                    self.apply_item(&item.iter)?;
                    found = self
                        .area()?
                        .get_cell_at_position(&context, &host, cell, origin_x + x, origin_y + y)
                        .map_err(source)?
                        .map(|cell| cell.renderer);
                }
            }
            return Ok(found.map(|renderer| (item.clone(), Some(renderer))));
        }
        Ok(None)
    }

    fn item_path(&self, iter: &ColumnIter) -> Result<TreePath, IconViewError> {
        let model = self.get_model().ok_or(IconViewError::MissingModel)?;
        model.get_path(iter).map_err(source)
    }

    /// Hit test in bin-window coordinates; the point must lie on a cell renderer.
    pub fn get_path_at_pos(&self, x: i64, y: i64) -> Result<Option<TreePath>, IconViewError> {
        match self.item_at_coords(x, y, true)? {
            Some((item, _)) => self.item_path(&item.iter).map(Some),
            None => Ok(None),
        }
    }

    /// Like get_path_at_pos, also naming the renderer under the point.
    pub fn get_item_at_pos(
        &self,
        x: i64,
        y: i64,
    ) -> Result<Option<(TreePath, Option<CellRenderer>)>, IconViewError> {
        match self.item_at_coords(x, y, true)? {
            Some((item, cell)) => Ok(Some((self.item_path(&item.iter)?, cell))),
            None => Ok(None),
        }
    }

    /// The padded item area, or the renderer's allocation inside the cell area, in widget
    /// coordinates; None before the item is laid out or for a hidden renderer.
    pub fn get_cell_rect(
        &self,
        path: &TreePath,
        renderer: Option<&CellRenderer>,
    ) -> Result<Option<PixelRect>, IconViewError> {
        let item = self.item(path)?;
        let layout = self.stored_layout()?;
        let Some(allocated) = layout.items.iter().find(|cell| cell.iter == item.iter) else {
            return Ok(None);
        };
        let rect = match renderer {
            None => allocated.background,
            Some(renderer) => {
                let context = self
                    .0
                    .state
                    .borrow()
                    .row_contexts
                    .get(allocated.row)
                    .cloned();
                let context = context.ok_or(IconViewError::MissingAllocation)?;
                let host = self.0.frame_context.borrow().clone();
                let host = host.ok_or(IconViewError::MissingAllocation)?;
                self.apply_item(&item.iter)?;
                let found = self
                    .area()?
                    .get_cell_allocation(&context, &host, renderer, allocated.cell)
                    .map_err(source)?;
                let Some(found) = found else {
                    return Ok(None);
                };
                found
            }
        };
        let (left, top) = self.bin_window_position()?;
        let (x, y) = (left - layout.bounds.x(), top - layout.bounds.y());
        rect.translated(x, y).map(Some).map_err(source)
    }

    /// First and last items whose cell areas touch the scrolled page, compared inclusively
    /// against the truncated adjustment values as GTK does; None before the first layout.
    pub fn get_visible_range(&self) -> Result<Option<(TreePath, TreePath)>, IconViewError> {
        let layout = match self.stored_layout() {
            Ok(layout) => layout,
            Err(IconViewError::MissingAllocation) => return Ok(None),
            Err(error) => return Err(error),
        };
        let [horizontal, vertical] = self.axes()?;
        let left = horizontal.get_value().trunc() as i64;
        let top = vertical.get_value().trunc() as i64;
        let right = (horizontal.get_value() + horizontal.get_page_size()).trunc() as i64;
        let bottom = (vertical.get_value() + vertical.get_page_size()).trunc() as i64;
        let mut visible = layout.items.iter().filter(|item| {
            let x = item.cell.x() - layout.bounds.x();
            let y = item.cell.y() - layout.bounds.y();
            x + i64::from(item.cell.width()) >= left
                && y + i64::from(item.cell.height()) >= top
                && x <= right
                && y <= bottom
        });
        let Some(first) = visible.next() else {
            return Ok(None);
        };
        let last = visible.last().unwrap_or(first);
        Ok(Some((
            self.item_path(&first.iter)?,
            self.item_path(&last.iter)?,
        )))
    }

    /// Paints visible items in scrolled frame coordinates (FOCUSED on the cursor while focused,
    /// outlines after keyboard moves), then the drop indicator.
    pub fn render(&self, context: &CellRenderContext) -> Result<CellPaint, IconViewError> {
        let allocation = self.allocation()?;
        let (cursor, destination, position, draw_focus, row_contexts) = {
            let state = self.0.state.borrow();
            (
                state.cursor,
                state.drag_destination,
                state.drag_position,
                state.draw_focus,
                state.row_contexts.clone(),
            )
        };
        let mut host = context.clone();
        host.widget = self.widget();
        let style = self.widget().get_style_context().map_err(source)?;
        let has_focus = self.widget().has_focus();
        let bounds = allocation.bounds;
        let clip = crate::vector_render::VectorClipRect::from_rect(bounds).map_err(source)?;
        let mut paint = CellPaint::default();
        let visible = allocation
            .items
            .iter()
            .filter(|item| item.background.intersection(bounds).is_some());
        for allocated in visible {
            let row_context = row_contexts.get(allocated.row);
            let row_context = row_context.ok_or(IconViewError::MissingAllocation)?;
            let focused = has_focus && cursor == Some(allocated.iter);
            let item = IconPaintItem {
                allocated,
                context: row_context,
                focused,
                draw_focus,
            };
            let next = self.paint_item(&item, &host, &style, clip)?;
            paint.clipped_fills.extend(next.clipped_fills);
        }
        let marked =
            destination.and_then(|iter| allocation.items.iter().find(|item| item.iter == iter));
        if let Some(item) = marked {
            let marker = icon_drop_marker(item.cell, position, &host, &style, clip)?;
            paint.clipped_fills.extend(marker.clipped_fills);
        }
        self.paint_rubber_band(&mut paint, &host, clip)?;
        self.paint_editor(&mut paint, &host, clip)?;
        Ok(paint)
    }

    // gtk_icon_view_paint_rubberband: background and frame of the rubberband node over the band
    // (both corners inclusive), moved from bin to scrolled frame coordinates.
    fn paint_rubber_band(
        &self,
        paint: &mut CellPaint,
        host: &CellRenderContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<(), IconViewError> {
        let band = self.0.rubber_band.borrow();
        let Some(band) = band.as_ref() else {
            return Ok(());
        };
        let layout = self.stored_layout()?;
        let (left, top) = self.bin_window_position()?;
        let ((x1, y1), (x2, y2)) = (band.start, band.end);
        let to_u32 = |value: u64| u32::try_from(value + 1).map_err(|_| IconViewError::InvalidValue);
        let rectangle = PixelRect::new(
            layout.bounds.x() + left + x1.min(x2),
            layout.bounds.y() + top + y1.min(y2),
            to_u32(x1.abs_diff(x2))?,
            to_u32(y1.abs_diff(y2))?,
        )
        .map_err(source)?;
        let mut request = StyleRenderRequest::new(host.clone(), rectangle);
        let own = crate::vector_render::VectorClipRect::from_rect(rectangle).map_err(source)?;
        request.clip = Some(own.intersection(clip));
        for primitive in [StylePrimitive::Background, StylePrimitive::Frame] {
            let fills = request
                .paint_default(primitive, Some(&band.node))
                .map_err(source)?;
            paint.clipped_fills.extend(fills.clipped_fills);
        }
        Ok(())
    }

    /// gtk_icon_view_draw: the view background over the allocation, then the items, drop
    /// marker, rubber band and editor through render; nothing before the first layout.
    fn draw_view(&self, draw: &crate::widget::WidgetDraw) -> Result<(), IconViewError> {
        if self.0.state.borrow().allocation.is_none() {
            return Ok(());
        }
        let Some(mut host) = self.0.frame_context.borrow().clone() else {
            return Ok(());
        };
        let widget = draw.widget.clone();
        host.widget = widget.clone();
        host.has_focus = widget.has_focus();
        host.direction = widget.direction();
        host.state =
            crate::widget_path::WidgetPathState::from_bits(widget.get_state_flags().bits())
                .map_err(source)?;
        let bounds = self.stored_layout()?.bounds;
        let style = widget.get_style_context().map_err(source)?;
        let mut request = StyleRenderRequest::new(host.clone(), bounds);
        request.clip =
            Some(crate::vector_render::VectorClipRect::from_rect(bounds).map_err(source)?);
        let mut paint = request
            .paint_default(StylePrimitive::Background, Some(&style))
            .map_err(source)?;
        paint
            .clipped_fills
            .extend(self.render(&host)?.clipped_fills);
        draw.context
            .paint_vector_paints(&paint.clipped_fills)
            .map_err(source)
    }

    // GTK's item painter: background and frame over the padded area in the item state, then
    // the cells over the cell area, all clipped.
    fn paint_item(
        &self,
        item: &IconPaintItem<'_>,
        host: &CellRenderContext,
        style: &crate::style_context::StyleContext,
        clip: crate::vector_render::VectorClipRect,
    ) -> Result<CellPaint, IconViewError> {
        let allocated = item.allocated;
        let body = self.item_for(allocated.iter);
        let body = body.ok_or(IconViewError::MissingAllocation)?;
        let mut flags = CellRendererFlags::default();
        if body.is_selected() {
            flags = flags.union(CellRendererFlags::SELECTED);
        }
        if item.focused {
            flags = flags.union(CellRendererFlags::FOCUSED);
        }
        let mut paint = CellPaint::default();
        for primitive in [StylePrimitive::Background, StylePrimitive::Frame] {
            let mut request = StyleRenderRequest::new(host.clone(), allocated.background);
            request.context.state = CellRenderer::host_state(host, flags);
            request.clip = Some(clip);
            let next = request
                .paint_default(primitive, Some(style))
                .map_err(source)?;
            paint.clipped_fills.extend(next.clipped_fills);
        }
        self.apply_item(&allocated.iter)?;
        let cell = allocated.cell;
        let rendered = self
            .area()?
            .render(item.context, host, cell, cell, flags, item.draw_focus)
            .map_err(source)?;
        paint
            .clipped_fills
            .extend(rendered.clipped_fills.into_iter().map(|mut fill| {
                fill.clip = Some(fill.clip.map_or(clip, |old| old.intersection(clip)));
                fill
            }));
        Ok(paint)
    }

    pub fn get_property(&self, property: IconViewProperty) -> IconViewValue {
        use IconViewProperty as P;
        use IconViewValue as V;
        match property {
            P::ActivateOnSingleClick => V::Bool(self.get_activate_on_single_click()),
            P::CellArea => V::Area(self.cell_area()),
            P::ColumnSpacing => V::I32(self.get_column_spacing() as i32),
            P::Columns => V::I32(self.get_columns()),
            P::ItemOrientation => V::Orientation(self.get_item_orientation()),
            P::ItemPadding => V::I32(self.get_item_padding() as i32),
            P::ItemWidth => V::I32(self.get_item_width()),
            P::Margin => V::I32(self.get_margin() as i32),
            P::Model => V::Model(self.get_model()),
            P::RowSpacing => V::I32(self.get_row_spacing() as i32),
            P::SelectionMode => V::SelectionMode(self.get_selection_mode()),
            P::Spacing => V::I32(self.get_spacing()),
            P::TextColumn => V::I32(self.get_text_column()),
            P::MarkupColumn => V::I32(self.get_markup_column()),
            P::TooltipColumn => V::I32(self.get_tooltip_column()),
            P::PixbufColumn => V::I32(self.get_pixbuf_column()),
            P::Reorderable => V::Bool(self.get_reorderable()),
        }
    }

    pub fn set_property(
        &self,
        property: IconViewProperty,
        value: IconViewValue,
    ) -> Result<(), IconViewError> {
        self.ensure_writable()?;
        // g_object_set_property freezes the widget's notifications (thawed last-queued first);
        // GtkIconView's model lacks explicit-notify, so a well-typed write always notifies it.
        let _freeze = self.widget().freeze_notify();
        let always_notified = matches!(
            (property, &value),
            (IconViewProperty::Model, IconViewValue::Model(_))
        );
        let result = self.set_property_frozen(property, value);
        if always_notified {
            self.notify(IconViewProperty::Model);
        }
        result
    }

    fn set_property_frozen(
        &self,
        property: IconViewProperty,
        value: IconViewValue,
    ) -> Result<(), IconViewError> {
        use IconViewProperty as P;
        use IconViewValue as V;
        match (property, value) {
            (P::Reorderable, V::Bool(value)) => self.set_reorderable(value),
            (P::ActivateOnSingleClick, V::Bool(value)) => {
                self.set_activate_on_single_click(value);
                Ok(())
            }
            (P::ColumnSpacing, V::I32(value)) if value >= 0 => {
                self.set_column_spacing(value as u32)
            }
            (P::Columns, V::I32(value)) if value >= -1 => self.set_columns(value),
            (P::ItemOrientation, V::Orientation(value)) => self.set_item_orientation(value),
            (P::ItemPadding, V::I32(value)) if value >= 0 => self.set_item_padding(value as u32),
            (P::ItemWidth, V::I32(value)) if value >= -1 => self.set_item_width(value),
            (P::Margin, V::I32(value)) if value >= 0 => self.set_margin(value as u32),
            (P::Model, V::Model(value)) => self.set_model(value.as_ref()),
            (P::RowSpacing, V::I32(value)) if value >= 0 => self.set_row_spacing(value as u32),
            (P::SelectionMode, V::SelectionMode(value)) => self.set_selection_mode(value),
            (P::Spacing, V::I32(value)) if value >= 0 => self.set_spacing(value),
            (P::TextColumn, V::I32(value)) => self.set_text_column(value),
            (P::MarkupColumn, V::I32(value)) => self.set_markup_column(value),
            (P::PixbufColumn, V::I32(value)) => self.set_pixbuf_column(value),
            (P::TooltipColumn, V::I32(value)) => self.set_tooltip_column(value),
            _ => Err(IconViewError::InvalidValue),
        }
    }

    // GObject notify on the widget, then the typed property signal.
    fn notify(&self, property: IconViewProperty) {
        self.widget().notify_property(property.name());
        let change = IconViewPropertyChange {
            property,
            value: self.get_property(property),
        };
        self.0.property.emit(&change);
    }

    pub fn connect_property_changed(
        &self,
        callback: impl Fn(&IconViewPropertyChange) + 'static,
    ) -> HandlerId {
        self.0.property.connect(callback)
    }

    pub fn connect_item_activated(
        &self,
        callback: impl Fn(&IconViewItemEvent) + 'static,
    ) -> HandlerId {
        self.0.activated.connect(callback)
    }

    pub fn connect_selection_changed(&self, callback: impl Fn(&IconView) + 'static) -> HandlerId {
        self.0.selection.connect(callback)
    }

    pub fn connect_action(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.action.connect(callback)
    }

    fn connect_action_kind(
        &self,
        kind: IconViewAction,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action(move |request| request.action == kind && callback(request))
    }

    pub fn connect_select_all(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::SelectAll, callback)
    }

    pub fn connect_unselect_all(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::UnselectAll, callback)
    }

    pub fn connect_select_cursor_item(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::SelectCursorItem, callback)
    }

    pub fn connect_toggle_cursor_item(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::ToggleCursorItem, callback)
    }

    pub fn connect_activate_cursor_item(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::ActivateCursorItem, callback)
    }

    pub fn connect_move_cursor(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.connect_action_kind(IconViewAction::MoveCursor, callback)
    }

    /// Runs after the class handler of every action signal, like a connect-after handler.
    pub fn connect_action_after(
        &self,
        callback: impl Fn(&IconViewActionRequest) -> bool + 'static,
    ) -> HandlerId {
        self.0.action_after.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.property.disconnect(handler)
            || self.0.activated.disconnect(handler)
            || self.0.selection.disconnect(handler)
            || self.0.action.disconnect(handler)
            || self.0.action_after.disconnect(handler)
    }

    // A matched binding emits its action; void actions count as handled, move-cursor and
    // activate-cursor-item by their result. Failures are kept for take_forwarding_error.
    fn route_key(&self, event: &ControllerKeyEvent) -> bool {
        let masks = selection_masks(&self.widget());
        let Some((action, step, count)) = icon_key_binding(event, masks.default) else {
            return false;
        };
        match self.dispatch_action(action, step, count) {
            Ok(handled) => {
                handled
                    || !matches!(
                        action,
                        IconViewAction::MoveCursor | IconViewAction::ActivateCursorItem
                    )
            }
            Err(error) => {
                self.record(error);
                true
            }
        }
    }
}

// GTK binding set: movement keys bare, Shift, Control or both; Control/Shift p and n move
// lines; Control(-Shift)-a select or unselect all, Control-space toggles, space/Enter activate.
fn icon_key_binding(
    event: &ControllerKeyEvent,
    default_mask: u32,
) -> Option<(IconViewAction, FlowBoxMovementStep, i32)> {
    use crate::accelerator::{ACCEL_CONTROL, ACCEL_SHIFT};
    use FlowBoxMovementStep::{BufferEnds, DisplayLines, LogicalPositions, Pages, VisualPositions};
    let state = event.state & default_mask;
    let keyval = crate::keysym::lower_keyval(event.keyval);
    let is = |names: &[&str]| {
        names
            .iter()
            .any(|name| crate::keysym::keyval_from_name(name) == keyval)
    };
    if is(&["a"]) && state == ACCEL_CONTROL {
        return Some((IconViewAction::SelectAll, LogicalPositions, 0));
    }
    if is(&["a"]) && state == ACCEL_CONTROL | ACCEL_SHIFT {
        return Some((IconViewAction::UnselectAll, LogicalPositions, 0));
    }
    if is(&["space", "KP_Space"]) && state == ACCEL_CONTROL {
        return Some((IconViewAction::ToggleCursorItem, LogicalPositions, 0));
    }
    let activate = ["space", "KP_Space", "Return", "ISO_Enter", "KP_Enter"];
    if is(&activate) && state == 0 {
        return Some((IconViewAction::ActivateCursorItem, LogicalPositions, 0));
    }
    if is(&["p", "n"]) {
        let count = if is(&["p"]) { -1 } else { 1 };
        let bound = state == ACCEL_CONTROL || state == ACCEL_SHIFT;
        return bound.then_some((IconViewAction::MoveCursor, DisplayLines, count));
    }
    if ![0, ACCEL_SHIFT, ACCEL_CONTROL, ACCEL_CONTROL | ACCEL_SHIFT].contains(&state) {
        return None;
    }
    let (step, count) = if is(&["Up", "KP_Up"]) {
        (DisplayLines, -1)
    } else if is(&["Down", "KP_Down"]) {
        (DisplayLines, 1)
    } else if is(&["Home", "KP_Home"]) {
        (BufferEnds, -1)
    } else if is(&["End", "KP_End"]) {
        (BufferEnds, 1)
    } else if is(&["Page_Up", "KP_Page_Up"]) {
        (Pages, -1)
    } else if is(&["Page_Down", "KP_Page_Down"]) {
        (Pages, 1)
    } else if is(&["Right", "KP_Right"]) {
        (VisualPositions, 1)
    } else if is(&["Left", "KP_Left"]) {
        (VisualPositions, -1)
    } else {
        return None;
    };
    Some((IconViewAction::MoveCursor, step, count))
}

// The laid-out item at a row and column offset from another, as GTK's find_item.
fn find_item<'a>(
    layout: &'a [IconViewItemAllocation],
    from: &IconViewItemAllocation,
    rows: isize,
    columns: isize,
) -> Option<&'a IconViewItemAllocation> {
    let row = from.row.checked_add_signed(rows)?;
    let column = from.column.checked_add_signed(columns)?;
    layout
        .iter()
        .find(|item| item.row == row && item.column == column)
}

fn gdk_rectangle(rect: PixelRect) -> Result<GdkRectangle, IconViewError> {
    let to_i32 = |value: i64| i32::try_from(value).map_err(|_| IconViewError::InvalidValue);
    Ok(GdkRectangle {
        x: to_i32(rect.x())?,
        y: to_i32(rect.y())?,
        width: to_i32(rect.width().into())?,
        height: to_i32(rect.height().into())?,
    })
}

// The view's own pointer handling for model drags: presses are saved, motion may begin a drag.
struct IconDragPointer(WeakIconView);

impl EventControllerClass for IconDragPointer {
    fn handle_event(
        &self,
        _: &EventController,
        event: &crate::gdk_event::GdkEvent,
    ) -> Result<bool, ControllerError> {
        let Some(view) = self.0.upgrade() else {
            return Ok(false);
        };
        let result = match event.get_event_type() {
            GdkEventType::ButtonPress | GdkEventType::DoubleButtonPress => view
                .track_drag_press(event)
                .and_then(|()| view.press_item(event))
                .map(|()| false),
            GdkEventType::ButtonRelease => view.track_drag_press(event).map(|()| false),
            GdkEventType::MotionNotify => view.motion(event),
            _ => Ok(false),
        };
        Ok(view.decide(result))
    }
}

// GTK draws the drop indicator as a focus outline: around the whole cell area for Into,
// otherwise a band straddling the matching cell edge.
fn icon_drop_marker(
    cell: PixelRect,
    position: IconViewDropPosition,
    host: &CellRenderContext,
    style: &crate::style_context::StyleContext,
    clip: crate::vector_render::VectorClipRect,
) -> Result<CellPaint, IconViewError> {
    let band = ICON_DROP_MARKER_WIDTH;
    let (x, y, width, height) = (cell.x(), cell.y(), cell.width(), cell.height());
    let (right, bottom) = (cell.right(), cell.bottom());
    let marker = match position {
        IconViewDropPosition::NoDrop => return Ok(CellPaint::default()),
        IconViewDropPosition::Into => Ok(cell),
        IconViewDropPosition::Above => {
            PixelRect::new(x, y - ICON_DROP_MARKER_OVERHANG, width, band)
        }
        IconViewDropPosition::Left => {
            PixelRect::new(x - ICON_DROP_MARKER_OVERHANG, y, band, height)
        }
        IconViewDropPosition::Below => {
            PixelRect::new(x, bottom - ICON_DROP_MARKER_OVERHANG, width, band)
        }
        IconViewDropPosition::Right => {
            PixelRect::new(right - ICON_DROP_MARKER_OVERHANG, y, band, height)
        }
    }
    .map_err(source)?;
    let mut request = StyleRenderRequest::new(host.clone(), marker);
    request.clip = Some(clip);
    request
        .paint_default(StylePrimitive::Focus, Some(style))
        .map_err(source)
}
