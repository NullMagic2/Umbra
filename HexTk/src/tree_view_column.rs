//! Module: hex_toolkit.tree_view_column
//! Purpose: Own column headers, packed renderers, model attributes and cell geometry.
//! Created: 2026-10-25
//! Architecture: CellLayout owns cell admissions; ColumnModel supplies live rows and sorting;
//! Button/Box headers expose input and presentation. Size invalidation resets cached width and
//! cell contexts; TreeView supplies focus-paint policy. Native TreeView attachment, header drag
//! windows and accessibility remain external.
//! Provenance: GTK3.24.52 gtktreeviewcolumn.c (Jonathan Blandford and GTK contributors,
//! LGPL-2.0-or-later); storage and algorithms are independent Rust.

use crate::alignment::{Alignment, AlignmentError};
use crate::box_layout::BoxOrientation;
use crate::cell_area::{CellArea, CellAreaContext};
use crate::cell_renderer::{
    CellAttribute, CellLayout, CellPaint, CellRenderContext, CellRenderer, CellRendererError,
    CellRendererFlags,
};
use crate::column_store::{ColumnIter, ColumnModel, ColumnSortColumn, ColumnStoreError};
use crate::gdk_event::{GDK_BUTTON_PRIMARY, GdkEventMask, GdkEventType};
use crate::geometry::{GdkRectangle, PixelRect};
use crate::icon_set::IconSize;
use crate::image::{Image, ImageError, ImageIconProvider};
use crate::layout::{MAX_PIXEL_COUNT, RequestedSize};
use crate::settings::{SettingValue, Settings, SettingsError};
use crate::signal::{HandlerId, Signal};
use crate::tree_model_sort::TreeSortOrder;
use crate::tree_view::{TreeView, WeakTreeView};
use crate::widget::{Button, Label, WidgetError, WidgetEvent, WidgetNativeError};
use crate::widget_box::{WidgetBox, WidgetBoxChildId, WidgetBoxError};
use crate::widget_layout::WidgetLayoutDirection;
use crate::widget_object::OwnedWidget;
use std::cell::{Cell, RefCell};
use std::fmt;
use std::rc::{Rc, Weak};

const UNSET_COLUMN_SIZE: i32 = -1;
const SORT_ARROW_SETTING: &str = "gtk-alternative-sort-arrows";
const HEADER_CENTER: f32 = 0.5;
const HEADER_CONTENT_SPACING: i16 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeColumnSizing {
    GrowOnly,
    Autosize,
    Fixed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeColumnProperty {
    Alignment,
    Clickable,
    Expand,
    FixedWidth,
    MaxWidth,
    MinWidth,
    Reorderable,
    Resizable,
    Sizing,
    SortColumnId,
    SortIndicator,
    SortOrder,
    Spacing,
    Title,
    Visible,
    Widget,
    Width,
    XOffset,
    CellArea,
}

#[derive(Clone)]
pub enum TreeColumnValue {
    Bool(bool),
    I32(i32),
    F32(f32),
    String(String),
    NullableString(Option<String>),
    Sizing(TreeColumnSizing),
    SortOrder(TreeSortOrder),
    Widget(Option<OwnedWidget>),
    CellArea(CellArea),
}

// Property values; -1 marks an unset width bound or sort column, as in GTK.
#[derive(Clone)]
struct ColumnState {
    alignment: f32,
    clickable: bool,
    expand: bool,
    fixed_width: i32,
    min_width: i32,
    max_width: i32,
    reorderable: bool,
    resizable: bool,
    sizing: TreeColumnSizing,
    sort_column_id: i32,
    sort_indicator: bool,
    sort_order: TreeSortOrder,
    spacing: i32,
    title: Option<String>,
    visible: bool,
    width: i32,
    x_offset: i32,
}

impl Default for ColumnState {
    fn default() -> Self {
        Self {
            alignment: 0.0,
            clickable: false,
            expand: false,
            fixed_width: UNSET_COLUMN_SIZE,
            min_width: UNSET_COLUMN_SIZE,
            max_width: UNSET_COLUMN_SIZE,
            reorderable: false,
            resizable: false,
            sizing: TreeColumnSizing::GrowOnly,
            sort_column_id: UNSET_COLUMN_SIZE,
            sort_indicator: false,
            sort_order: TreeSortOrder::Ascending,
            spacing: 0,
            title: None,
            visible: true,
            width: 0,
            x_offset: 0,
        }
    }
}

#[derive(Debug)]
pub enum TreeColumnError {
    InvalidValue,
    ReadOnlyProperty,
    ForeignCell,
    MissingAllocation,
    InvalidHeader,
    Cell(CellRendererError),
    Sort(ColumnStoreError),
    Widget(WidgetError),
    Header(String),
}

impl fmt::Display for TreeColumnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "tree column operation failed: {self:?}")
    }
}

impl std::error::Error for TreeColumnError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Cell(error) => Some(error),
            Self::Sort(error) => Some(error),
            Self::Widget(error) => Some(error),
            _ => None,
        }
    }
}

fn header_error(error: impl fmt::Debug) -> TreeColumnError {
    TreeColumnError::Header(format!("{error:?}"))
}

macro_rules! header_service_error {
    ($($error:ty),*) => {
        $(impl From<$error> for TreeColumnError {
            fn from(error: $error) -> Self {
                header_error(error)
            }
        })*
    };
}

header_service_error!(
    ImageError,
    AlignmentError,
    WidgetBoxError,
    SettingsError,
    crate::window::WindowError,
    WidgetNativeError
);

impl From<CellRendererError> for TreeColumnError {
    fn from(error: CellRendererError) -> Self {
        Self::Cell(error)
    }
}

impl From<ColumnStoreError> for TreeColumnError {
    fn from(error: ColumnStoreError) -> Self {
        Self::Sort(error)
    }
}

impl From<WidgetError> for TreeColumnError {
    fn from(error: WidgetError) -> Self {
        Self::Widget(error)
    }
}

#[derive(Clone)]
pub struct TreeColumnCellAllocation {
    pub renderer: CellRenderer,
    pub area: PixelRect,
    pub background: PixelRect,
}

/// The last allocation: cell and background bounds, the layout direction and each renderer's
/// cell area. Any property change or size reset discards it.
#[derive(Clone)]
pub struct TreeColumnGeometry {
    pub area: PixelRect,
    pub direction: WidgetLayoutDirection,
    pub cells: Vec<TreeColumnCellAllocation>,
    background: PixelRect,
    render_context: CellRenderContext,
}

pub struct TreeColumnMeasurement {
    pub width: RequestedSize,
    pub height: RequestedSize,
}

pub trait TreeViewColumnClass {
    fn clicked(&self, _column: &TreeViewColumn) {}
}

struct SortBinding {
    model: ColumnModel,
    handler: Option<HandlerId>,
}

impl Drop for SortBinding {
    fn drop(&mut self) {
        if let Some(handler) = self.handler {
            self.model.disconnect_sort_column_changed(handler);
        }
    }
}

struct ColumnSettingsBinding {
    settings: Settings,
    handler: HandlerId,
}

impl Drop for ColumnSettingsBinding {
    fn drop(&mut self) {
        self.settings.disconnect(self.handler);
    }
}

struct ColumnViewSettingsBinding {
    view: WeakTreeView,
    handler: HandlerId,
}

impl Drop for ColumnViewSettingsBinding {
    fn drop(&mut self) {
        if let Some(view) = self.view.upgrade() {
            view.widget().disconnect_settings_changed(self.handler);
        }
    }
}

// The header is Box > Button > Box(Alignment(title or custom widget), sort arrow).
struct ColumnInner {
    state: RefCell<ColumnState>,
    layout: CellLayout,
    area: CellArea,
    area_context: CellAreaContext,
    custom_header: RefCell<Option<OwnedWidget>>,
    alignment: Alignment,
    content: WidgetBox,
    arrow: Image,
    arrow_admission: WidgetBoxChildId,
    header: WidgetBox,
    button: Button,
    settings_binding: RefCell<Option<ColumnSettingsBinding>>,
    view_settings_binding: RefCell<Option<ColumnViewSettingsBinding>>,
    header_failure: RefCell<Option<TreeColumnError>>,
    event_handler: Cell<Option<HandlerId>>,
    button_handler: Cell<Option<HandlerId>>,
    view: RefCell<Option<WeakTreeView>>,
    clicked: Signal<TreeViewColumn>,
    changed: Signal<TreeColumnProperty>,
    /// g_object_freeze_notify depth of set_property and the queued notifications, delivered
    /// last-queued first at the thaw, once per property, as GObject's notify queue does.
    notify_freeze: Cell<u32>,
    notify_pending: RefCell<Vec<TreeColumnProperty>>,
    resize_requested: Signal<TreeViewColumn>,
    sort_binding: RefCell<Option<SortBinding>>,
    sorting_handler: Cell<Option<HandlerId>>,
    geometry: RefCell<Option<TreeColumnGeometry>>,
    class: RefCell<Option<Rc<dyn TreeViewColumnClass>>>,
}

impl Drop for ColumnInner {
    fn drop(&mut self) {
        if let Some(handler) = self.event_handler.take() {
            self.button.widget().disconnect_event(handler);
        }
        if let Some(handler) = self.button_handler.take() {
            self.button.disconnect_clicked(handler);
        }
    }
}

#[derive(Clone)]
pub struct TreeViewColumn(Rc<ColumnInner>);

#[derive(Clone)]
pub struct WeakTreeViewColumn(Weak<ColumnInner>);

impl WeakTreeViewColumn {
    pub fn upgrade(&self) -> Option<TreeViewColumn> {
        self.0.upgrade().map(TreeViewColumn)
    }
}

impl TreeViewColumn {
    pub fn new() -> Result<Self, TreeColumnError> {
        let area = crate::cell_area::CellAreaBox::new()
            .map_err(header_error)?
            .area();
        Self::new_with_cell_area(&area)
    }

    /// Uses the layout's own area, which must share that layout, or wraps it in a box area.
    pub fn new_with_area(layout: CellLayout) -> Result<Self, TreeColumnError> {
        let area = match layout.get_area() {
            Some(area) if !area.layout().shares_layout_with(&layout) => {
                return Err(TreeColumnError::InvalidValue);
            }
            Some(area) => area,
            None => crate::cell_area::CellAreaBox::with_layout(layout)
                .map_err(header_error)?
                .area(),
        };
        Self::new_with_cell_area(&area)
    }

    pub fn new_with_cell_area(area: &CellArea) -> Result<Self, TreeColumnError> {
        let area_context = area.create_context();
        let button = Button::new_empty();
        let caption = Label::new("");
        caption.widget().set_visible(true)?;
        let alignment = Alignment::new(0.0, HEADER_CENTER, 0.0, 0.0)?;
        alignment.set_child(Some(OwnedWidget::new(caption)))?;
        alignment.widget().set_visible(true)?;
        let content = WidgetBox::new(BoxOrientation::Horizontal, HEADER_CONTENT_SPACING);
        content.widget().set_visible(true)?;
        content.pack_start(OwnedWidget::new(alignment.clone()), true, true, 0)?;
        let arrow = Image::new();
        let arrow_admission =
            content.pack_start(OwnedWidget::new(arrow.clone()), false, false, 0)?;
        button.set_child(Some(&OwnedWidget::new(content.clone())))?;
        let events = button
            .widget()
            .get_events()
            .union(GdkEventMask::POINTER_MOTION);
        button.widget().set_events(events)?;
        button.widget().set_visible(true)?;
        button.widget().set_focus_on_click(false)?;
        button.widget().set_can_focus(false)?;
        let header = WidgetBox::new(BoxOrientation::Horizontal, 0);
        header.widget().set_visible(true)?;
        header.pack_start(OwnedWidget::new(button.clone()), true, true, 0)?;
        let column = Self(Rc::new(ColumnInner {
            state: RefCell::new(ColumnState::default()),
            layout: area.layout(),
            area: area.clone(),
            area_context,
            custom_header: RefCell::new(None),
            alignment,
            content,
            arrow,
            arrow_admission,
            header,
            button,
            settings_binding: RefCell::new(None),
            view_settings_binding: RefCell::new(None),
            header_failure: RefCell::new(None),
            event_handler: Cell::new(None),
            button_handler: Cell::new(None),
            view: RefCell::new(None),
            clicked: Signal::new(),
            changed: Signal::new(),
            notify_freeze: Cell::new(0),
            notify_pending: RefCell::new(Vec::new()),
            resize_requested: Signal::new(),
            sort_binding: RefCell::new(None),
            sorting_handler: Cell::new(None),
            geometry: RefCell::new(None),
            class: RefCell::new(None),
        }));
        let weak = column.downgrade();
        let handler = column.0.button.widget().connect_event(move |event| {
            weak.upgrade()
                .is_some_and(|column| column.header_event(event))
        })?;
        column.0.event_handler.set(Some(handler));
        let weak = column.downgrade();
        let handler = column.0.button.connect_clicked(move |_| {
            if let Some(column) = weak.upgrade() {
                column.emit_clicked();
            }
        })?;
        column.0.button_handler.set(Some(handler));
        Ok(column)
    }

    pub fn new_with_attributes(
        title: &str,
        renderer: &CellRenderer,
        attributes: &[(&str, usize)],
    ) -> Result<Self, TreeColumnError> {
        let column = Self::new()?;
        column.set_title(title)?;
        column.pack_start(renderer, true)?;
        column.set_attributes(renderer, attributes)?;
        Ok(column)
    }

    pub fn downgrade(&self) -> WeakTreeViewColumn {
        WeakTreeViewColumn(Rc::downgrade(&self.0))
    }

    pub fn set_class(&self, class: Option<Rc<dyn TreeViewColumnClass>>) {
        let retired = self.0.class.replace(class);
        drop(retired);
    }

    pub fn layout(&self) -> CellLayout {
        self.0.layout.clone()
    }

    pub fn get_cell_area(&self) -> CellArea {
        self.0.area.clone()
    }

    pub fn header(&self) -> WidgetBox {
        self.0.header.clone()
    }

    pub fn get_tree_view(&self) -> Option<TreeView> {
        self.0.view.borrow().as_ref()?.upgrade()
    }

    // The view's settings drive the sort-arrow style; rebinding follows settings replacement.
    pub(crate) fn bind_tree_view(&self, view: Option<&TreeView>) {
        *self.0.view.borrow_mut() = view.map(TreeView::downgrade);
        let retired = (
            self.0.view_settings_binding.take(),
            self.0.settings_binding.take(),
        );
        drop(retired);
        let result = (|| {
            if let Some(view) = view {
                let weak = self.downgrade();
                let handler = view.widget().connect_settings_changed(move |_| {
                    if let Some(column) = weak.upgrade() {
                        let result = column.bind_header_settings();
                        column.retain_header_result(result);
                    }
                })?;
                *self.0.view_settings_binding.borrow_mut() = Some(ColumnViewSettingsBinding {
                    view: view.downgrade(),
                    handler,
                });
            }
            self.bind_header_settings()
        })();
        self.retain_header_result(result);
    }

    fn retain_header_result(&self, result: Result<(), TreeColumnError>) {
        if let Err(error) = result {
            *self.0.header_failure.borrow_mut() = Some(error);
        }
    }

    fn bind_header_settings(&self) -> Result<(), TreeColumnError> {
        let settings = match self.get_tree_view() {
            Some(view) => view.widget().bound_settings()?,
            None => None,
        };
        let binding = match settings {
            Some(settings) => {
                let weak = self.downgrade();
                let handler = settings.connect_changed(move |event| {
                    if event.name == SORT_ARROW_SETTING {
                        if let Some(column) = weak.upgrade() {
                            column.refresh();
                        }
                    }
                });
                Some(ColumnSettingsBinding { settings, handler })
            }
            None => None,
        };
        let retired = self.0.settings_binding.replace(binding);
        drop(retired);
        self.refresh_header()
    }

    pub fn get_button(&self) -> Button {
        self.0.button.clone()
    }

    pub fn get_widget(&self) -> Option<OwnedWidget> {
        self.0.custom_header.borrow().clone()
    }

    pub fn header_indicator(&self) -> Image {
        self.0.arrow.clone()
    }

    /// Returns the last error from a header refresh, settings binding or sort click.
    pub fn take_header_error(&self) -> Option<TreeColumnError> {
        self.0.header_failure.borrow_mut().take()
    }

    // Reorderable headers take focus on a primary press; non-clickable headers swallow pointer
    // events so the button does not react.
    fn header_event(&self, event: &WidgetEvent) -> bool {
        if !event.widget.shares_state_with(&self.0.button.widget()) {
            return false;
        }
        let kind = event.event.get_event_type();
        if kind == GdkEventType::ButtonPress
            && self.get_reorderable()
            && event.event.get_button() == Some(GDK_BUTTON_PRIMARY)
        {
            // The focus request precedes the clickable read; its callbacks may change that policy.
            if let Err(error) = event.widget.grab_focus() {
                self.retain_header_result(Err(error.into()));
                return true;
            }
        }
        !self.get_clickable()
            && matches!(
                kind,
                GdkEventType::ButtonPress
                    | GdkEventType::DoubleButtonPress
                    | GdkEventType::TripleButtonPress
                    | GdkEventType::MotionNotify
                    | GdkEventType::ButtonRelease
                    | GdkEventType::EnterNotify
                    | GdkEventType::LeaveNotify
            )
    }

    pub fn set_header_icon_provider(
        &self,
        provider: Option<Rc<dyn ImageIconProvider>>,
    ) -> Result<(), TreeColumnError> {
        self.0.arrow.set_icon_provider(provider)?;
        self.refresh_header()
    }

    fn get<T>(&self, field: impl FnOnce(&ColumnState) -> T) -> T {
        field(&self.0.state.borrow())
    }

    pub fn get_alignment(&self) -> f32 {
        self.get(|state| state.alignment)
    }

    pub fn get_clickable(&self) -> bool {
        self.get(|state| state.clickable)
    }

    pub fn get_expand(&self) -> bool {
        self.get(|state| state.expand)
    }

    pub fn get_fixed_width(&self) -> i32 {
        self.get(|state| state.fixed_width)
    }

    pub fn get_min_width(&self) -> i32 {
        self.get(|state| state.min_width)
    }

    pub fn get_max_width(&self) -> i32 {
        self.get(|state| state.max_width)
    }

    pub fn get_reorderable(&self) -> bool {
        self.get(|state| state.reorderable)
    }

    pub fn get_resizable(&self) -> bool {
        self.get(|state| state.resizable)
    }

    pub fn get_sizing(&self) -> TreeColumnSizing {
        self.get(|state| state.sizing)
    }

    pub fn get_sort_column_id(&self) -> i32 {
        self.get(|state| state.sort_column_id)
    }

    pub fn get_sort_indicator(&self) -> bool {
        self.get(|state| state.sort_indicator)
    }

    pub fn get_sort_order(&self) -> TreeSortOrder {
        self.get(|state| state.sort_order)
    }

    pub fn get_spacing(&self) -> i32 {
        self.get(|state| state.spacing)
    }

    pub fn get_title(&self) -> String {
        self.get_title_value().unwrap_or_default()
    }

    pub fn get_title_value(&self) -> Option<String> {
        self.get(|state| state.title.clone())
    }

    pub fn get_visible(&self) -> bool {
        self.get(|state| state.visible)
    }

    pub fn get_width(&self) -> i32 {
        self.get(|state| state.width)
    }

    pub fn get_x_offset(&self) -> i32 {
        self.get(|state| state.x_offset)
    }

    /// Notifies each changed property after the header reflects it.
    pub fn connect_changed(&self, callback: impl Fn(&TreeColumnProperty) + 'static) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    pub fn connect_clicked(&self, callback: impl Fn(&TreeViewColumn) + 'static) -> HandlerId {
        self.0.clicked.connect(callback)
    }

    pub fn disconnect_clicked(&self, handler: HandlerId) -> bool {
        self.0.clicked.disconnect(handler)
    }

    // Applies an edit that returns the properties it changed; any change discards the
    // allocation and refreshes the header before notifying.
    fn update(&self, edit: impl FnOnce(&mut ColumnState) -> Vec<TreeColumnProperty>) {
        let properties = edit(&mut self.0.state.borrow_mut());
        if properties.is_empty() {
            return;
        }
        self.0.geometry.take();
        self.refresh();
        for property in properties {
            self.notify(property);
        }
    }

    fn notify(&self, property: TreeColumnProperty) {
        if self.0.notify_freeze.get() == 0 {
            self.0.changed.emit(&property);
            return;
        }
        let mut pending = self.0.notify_pending.borrow_mut();
        if !pending.contains(&property) {
            pending.insert(0, property);
        }
    }

    fn thaw_notify(&self) {
        let depth = self.0.notify_freeze.get().saturating_sub(1);
        self.0.notify_freeze.set(depth);
        if depth == 0 {
            let pending = std::mem::take(&mut *self.0.notify_pending.borrow_mut());
            for property in pending {
                self.0.changed.emit(&property);
            }
        }
    }

    fn set_field<T: PartialEq>(
        &self,
        property: TreeColumnProperty,
        value: T,
        field: impl FnOnce(&mut ColumnState) -> &mut T,
    ) {
        self.update(|state| {
            let slot = field(state);
            if *slot == value {
                return Vec::new();
            }
            *slot = value;
            vec![property]
        });
    }

    fn refresh(&self) {
        let result = self.refresh_header();
        self.retain_header_result(result);
    }

    // Brings the header widgets in line with the state: alignment, title label or custom
    // child, sort arrow direction/visibility, focusability and visibility.
    fn refresh_header(&self) -> Result<(), TreeColumnError> {
        let state = self.0.state.borrow().clone();
        let view = self.get_tree_view();
        let reserved = view.as_ref().is_some_and(|view| view.get_model().is_some())
            && state.sort_column_id >= 0;
        let setting = match (&view, self.0.settings_binding.borrow().as_ref()) {
            (Some(_), Some(binding)) => Some(binding.settings.get(SORT_ARROW_SETTING)?),
            _ => None,
        };
        let alternative = match setting {
            Some(SettingValue::Boolean(value)) => value,
            None => false,
            Some(_) => return Err(TreeColumnError::InvalidValue),
        };
        self.0
            .alignment
            .set(state.alignment, HEADER_CENTER, 0.0, 0.0)?;
        let custom = self.get_widget();
        let current = self.0.alignment.child();
        match &custom {
            Some(custom) => {
                let installed = current.as_ref().is_some_and(|current| {
                    current
                        .widget_state()
                        .shares_state_with(&custom.widget_state())
                });
                if !installed {
                    self.0.alignment.set_child(Some(custom.clone()))?;
                }
            }
            None if current.is_none() => {
                let caption = Label::new("");
                caption.widget().set_visible(true)?;
                self.0
                    .alignment
                    .set_child(Some(OwnedWidget::new(caption)))?;
            }
            None => {}
        }
        if custom.is_none() {
            // GTK updates the current Label in place; any other child type is an invalid header.
            let child = self
                .0
                .alignment
                .child()
                .ok_or(TreeColumnError::InvalidHeader)?;
            let owner = if child.downcast_ref::<Label>().is_some() {
                Some(child)
            } else {
                child.widget_state().capture_typed_owned_body::<Label>()?
            };
            let label = owner
                .as_ref()
                .and_then(|owner| owner.downcast_ref::<Label>())
                .ok_or(TreeColumnError::InvalidHeader)?;
            label.set_text_with_mnemonic(state.title.clone().unwrap_or_default())?;
        }
        // The arrow follows the order even while hidden; opacity zero keeps its space.
        let icon_name = if (state.sort_order == TreeSortOrder::Ascending) == alternative {
            "pan-up-symbolic"
        } else {
            "pan-down-symbolic"
        };
        // Missing theme assets fail explicitly; the former arrow never outlives a change.
        self.0.arrow.clear()?;
        let icon = self
            .0
            .arrow
            .set_from_icon_name(Some(icon_name), IconSize::BUTTON)
            .map(drop)
            .map_err(TreeColumnError::from);
        let arrow_position = if state.alignment <= HEADER_CENTER {
            1
        } else {
            0
        };
        self.0
            .content
            .reorder_child(self.0.arrow_admission, arrow_position)?;
        self.0
            .arrow
            .widget()
            .set_visible(state.sort_indicator || reserved)?;
        self.0
            .arrow
            .widget()
            .set_opacity(if state.sort_indicator { 1.0 } else { 0.0 })?;
        let focusable = state.clickable || state.reorderable;
        self.0.button.widget().set_can_focus(focusable)?;
        if !focusable && self.0.button.widget().has_focus() {
            if let Some(view) = &view {
                if let Some(window) = view.widget().containing_window()? {
                    window.set_focus(None)?;
                }
            }
        }
        self.0.header.widget().set_visible(state.visible)?;
        // gtk_tree_view_column_update_button hides the header button of an invisible column.
        self.0.button.widget().set_visible(state.visible)?;
        icon
    }

    pub fn set_alignment(&self, alignment: f32) -> Result<(), TreeColumnError> {
        if !alignment.is_finite() {
            return Err(TreeColumnError::InvalidValue);
        }
        self.set_field(
            TreeColumnProperty::Alignment,
            alignment.clamp(0.0, 1.0),
            |state| &mut state.alignment,
        );
        Ok(())
    }

    pub fn set_title(&self, title: &str) -> Result<(), TreeColumnError> {
        self.set_title_value(Some(title))
    }

    /// Always notifies, even for an unchanged title, as GTK does.
    pub fn set_title_value(&self, title: Option<&str>) -> Result<(), TreeColumnError> {
        if title.is_some_and(|title| title.contains('\0')) {
            return Err(TreeColumnError::InvalidValue);
        }
        self.update(|state| {
            state.title = title.map(str::to_owned);
            vec![TreeColumnProperty::Title]
        });
        Ok(())
    }

    pub fn set_visible(&self, value: bool) {
        self.set_field(TreeColumnProperty::Visible, value, |state| {
            &mut state.visible
        });
    }

    pub fn set_clickable(&self, value: bool) {
        self.set_field(TreeColumnProperty::Clickable, value, |state| {
            &mut state.clickable
        });
    }

    pub fn set_expand(&self, value: bool) {
        self.set_field(TreeColumnProperty::Expand, value, |state| &mut state.expand);
    }

    pub fn set_reorderable(&self, value: bool) {
        self.set_field(TreeColumnProperty::Reorderable, value, |state| {
            &mut state.reorderable
        });
    }

    /// A resizable column cannot autosize; enabling resizing switches it to grow-only.
    pub fn set_resizable(&self, value: bool) {
        self.update(|state| {
            if state.resizable == value {
                return Vec::new();
            }
            let mut properties = Vec::new();
            state.resizable = value;
            if value && state.sizing == TreeColumnSizing::Autosize {
                state.sizing = TreeColumnSizing::GrowOnly;
                properties.push(TreeColumnProperty::Sizing);
            }
            properties.push(TreeColumnProperty::Resizable);
            properties
        });
    }

    /// Autosizing turns resizing off first, so resizable notifies before sizing.
    pub fn set_sizing(&self, value: TreeColumnSizing) -> Result<(), TreeColumnError> {
        self.update(|state| {
            if state.sizing == value {
                return Vec::new();
            }
            let mut properties = Vec::new();
            if value == TreeColumnSizing::Autosize && state.resizable {
                state.resizable = false;
                properties.push(TreeColumnProperty::Resizable);
            }
            state.sizing = value;
            properties.push(TreeColumnProperty::Sizing);
            properties
        });
        Ok(())
    }

    pub fn set_fixed_width(&self, width: i32) -> Result<(), TreeColumnError> {
        check_size(width)?;
        self.set_field(TreeColumnProperty::FixedWidth, width, |state| {
            &mut state.fixed_width
        });
        Ok(())
    }

    /// Raising the minimum above a set maximum raises the maximum too.
    pub fn set_min_width(&self, width: i32) -> Result<(), TreeColumnError> {
        check_size(width)?;
        self.update(|state| {
            if state.min_width == width {
                return Vec::new();
            }
            let mut properties = vec![TreeColumnProperty::MinWidth];
            state.min_width = width;
            if state.max_width != UNSET_COLUMN_SIZE && state.max_width < width {
                state.max_width = width;
                properties.push(TreeColumnProperty::MaxWidth);
            }
            properties
        });
        Ok(())
    }

    /// Lowering the maximum below the minimum lowers the minimum too.
    pub fn set_max_width(&self, width: i32) -> Result<(), TreeColumnError> {
        check_size(width)?;
        self.update(|state| {
            if state.max_width == width {
                return Vec::new();
            }
            let mut properties = vec![TreeColumnProperty::MaxWidth];
            state.max_width = width;
            if width != UNSET_COLUMN_SIZE && width < state.min_width {
                state.min_width = width;
                properties.push(TreeColumnProperty::MinWidth);
            }
            properties
        });
        Ok(())
    }

    pub fn set_spacing(&self, spacing: i32) -> Result<(), TreeColumnError> {
        if spacing < 0 {
            return Err(TreeColumnError::InvalidValue);
        }
        self.set_field(TreeColumnProperty::Spacing, spacing, |state| {
            &mut state.spacing
        });
        Ok(())
    }

    pub fn set_sort_order(&self, order: TreeSortOrder) {
        self.set_field(TreeColumnProperty::SortOrder, order, |state| {
            &mut state.sort_order
        });
    }

    pub fn set_sort_indicator(&self, visible: bool) {
        self.set_field(TreeColumnProperty::SortIndicator, visible, |state| {
            &mut state.sort_indicator
        });
    }

    /// Replaces the title label with a custom header widget, or restores the label for None.
    pub fn set_widget(&self, widget: Option<&OwnedWidget>) {
        self.0.geometry.take();
        let retired = self.0.custom_header.replace(widget.cloned());
        drop(retired);
        self.refresh();
        self.notify(TreeColumnProperty::Widget);
        self.0.resize_requested.emit(self);
    }

    pub fn allocate_header_child(
        &self,
        allocation: GdkRectangle,
        baseline: i32,
    ) -> Result<(), TreeColumnError> {
        self.0
            .button
            .allocate_child(allocation, baseline)
            .map_err(header_error)?;
        Ok(())
    }

    /// Resets cell sizes and asks the owning view for a new layout.
    pub fn queue_resize(&self) -> Result<(), TreeColumnError> {
        let Some(view) = self.get_tree_view() else {
            return Ok(());
        };
        self.mark_cell_sizes_dirty()?;
        view.invalidate_column_layout(self).map_err(header_error)?;
        self.0.resize_requested.emit(self);
        Ok(())
    }

    // The width reads zero until the next allocation; the shared cell context is reset without
    // a width notification.
    pub(crate) fn mark_cell_sizes_dirty(&self) -> Result<(), TreeColumnError> {
        self.0.state.borrow_mut().width = 0;
        self.0.geometry.take();
        self.0.area_context.reset();
        Ok(())
    }

    pub fn connect_resize_requested(
        &self,
        callback: impl Fn(&TreeViewColumn) + 'static,
    ) -> HandlerId {
        self.0.resize_requested.connect(callback)
    }

    pub fn disconnect_resize_requested(&self, handler: HandlerId) -> bool {
        self.0.resize_requested.disconnect(handler)
    }

    pub fn pack_start(&self, renderer: &CellRenderer, expand: bool) -> Result<(), TreeColumnError> {
        self.0.layout.pack_start(renderer, expand)?;
        self.queue_resize()
    }

    pub fn pack_end(&self, renderer: &CellRenderer, expand: bool) -> Result<(), TreeColumnError> {
        self.0.layout.pack_end(renderer, expand)?;
        self.queue_resize()
    }

    pub fn clear(&self) -> Result<(), TreeColumnError> {
        self.0.layout.clear()?;
        self.queue_resize()
    }

    pub fn add_attribute(
        &self,
        renderer: &CellRenderer,
        attribute: &str,
        column: usize,
    ) -> Result<(), TreeColumnError> {
        self.0.layout.add_attribute(renderer, attribute, column)?;
        Ok(())
    }

    pub fn clear_attributes(&self, renderer: &CellRenderer) -> Result<(), TreeColumnError> {
        self.0.layout.clear_attributes(renderer)?;
        Ok(())
    }

    pub fn set_attributes(
        &self,
        renderer: &CellRenderer,
        attributes: &[(&str, usize)],
    ) -> Result<(), TreeColumnError> {
        let attributes: Vec<_> = attributes
            .iter()
            .map(|(property, column)| CellAttribute {
                property: (*property).to_owned(),
                column: *column,
            })
            .collect();
        self.0.layout.set_attributes(renderer, &attributes)?;
        Ok(())
    }

    pub fn set_cell_data_func(
        &self,
        renderer: &CellRenderer,
        callback: Option<Rc<dyn Fn(&CellLayout, &CellRenderer, &ColumnModel, &ColumnIter)>>,
    ) -> Result<(), TreeColumnError> {
        self.0.layout.set_cell_data_func(renderer, callback)?;
        Ok(())
    }

    /// Applies the row's model values to every renderer through attributes and data functions.
    pub fn cell_set_cell_data(
        &self,
        model: &ColumnModel,
        iter: &ColumnIter,
        is_expander: bool,
        expanded: bool,
    ) -> Result<(), TreeColumnError> {
        self.0
            .area
            .apply_attributes(model, iter, is_expander, expanded)
            .map_err(header_error)?;
        Ok(())
    }

    pub fn cell_is_visible(&self) -> bool {
        self.0
            .layout
            .get_cells()
            .iter()
            .any(CellRenderer::get_visible)
    }

    fn owns_renderer(&self, renderer: &CellRenderer) -> bool {
        self.0
            .layout
            .get_cells()
            .iter()
            .any(|cell| cell.id() == renderer.id())
    }

    pub fn focus_cell(&self, renderer: &CellRenderer) -> Result<(), TreeColumnError> {
        if !self.owns_renderer(renderer) {
            return Err(TreeColumnError::ForeignCell);
        }
        self.0.area.set_focus_cell(Some(renderer));
        Ok(())
    }

    fn sort_model(&self) -> Option<ColumnModel> {
        self.0
            .sort_binding
            .borrow()
            .as_ref()
            .map(|binding| binding.model.clone())
    }

    /// A nonnegative id makes the header clickable and sorts the bound model by that column;
    /// -1 removes sorting and resets order, indicator and clickability.
    pub fn set_sort_column_id(&self, id: i32) -> Result<(), TreeColumnError> {
        if id < UNSET_COLUMN_SIZE {
            return Err(TreeColumnError::InvalidValue);
        }
        if self.get_sort_column_id() == id {
            return Ok(());
        }
        self.0.state.borrow_mut().sort_column_id = id;
        self.0.geometry.take();
        let model = self.sort_model();
        if id == UNSET_COLUMN_SIZE {
            if let Some(handler) = self.0.sorting_handler.take() {
                self.0.clicked.disconnect(handler);
            }
            let result = self.bind_sort_model(model.as_ref());
            self.retain_header_result(result);
            self.set_sort_order(TreeSortOrder::Ascending);
            self.set_sort_indicator(false);
            self.set_clickable(false);
        } else {
            self.set_clickable(true);
            if self.0.sorting_handler.get().is_none() {
                let weak = self.downgrade();
                let handler = self.0.clicked.connect(move |_| {
                    if let Some(column) = weak.upgrade() {
                        column.sort_clicked();
                    }
                });
                self.0.sorting_handler.set(Some(handler));
            }
            let result = self.bind_sort_model(model.as_ref());
            self.retain_header_result(result);
        }
        self.refresh();
        self.notify(TreeColumnProperty::SortColumnId);
        Ok(())
    }

    /// Binds the sortable model whose sort column drives the indicator and order.
    pub fn bind_sort_model(&self, model: Option<&ColumnModel>) -> Result<(), TreeColumnError> {
        let interest = self.get_sort_column_id() >= 0;
        let (same, previous) = {
            let binding = self.0.sort_binding.borrow();
            let same = match (binding.as_ref(), model) {
                (Some(binding), Some(model)) => {
                    binding.model.same_model(model) && binding.handler.is_some() == interest
                }
                (None, None) => true,
                _ => false,
            };
            (same, binding.as_ref().map(|binding| binding.model.clone()))
        };
        if same {
            if interest && model.is_some() {
                self.update_sort_indicator();
            }
            return Ok(());
        }
        let model_changed =
            previous.is_some_and(|previous| model.is_none_or(|model| !previous.same_model(model)));
        let retired = self.0.sort_binding.take();
        drop(retired);
        if let Some(model) = model {
            let handler = if interest {
                let weak = self.downgrade();
                Some(model.connect_sort_column_changed(move |_| {
                    if let Some(column) = weak.upgrade() {
                        column.update_sort_indicator();
                    }
                }))
            } else {
                None
            };
            *self.0.sort_binding.borrow_mut() = Some(SortBinding {
                model: model.clone(),
                handler,
            });
        }
        if interest && model.is_some() {
            self.update_sort_indicator();
        } else if model_changed {
            self.set_sort_indicator(false);
        }
        Ok(())
    }

    fn update_sort_indicator(&self) {
        let id = self.get_sort_column_id();
        let Some(model) = self.sort_model().filter(|_| id >= 0) else {
            return;
        };
        let selected = model.get_sort_column_id();
        let active = selected.column == ColumnSortColumn::Column(id as usize);
        self.set_sort_indicator(active);
        if active {
            self.set_sort_order(selected.order);
        }
    }

    // Clicking cycles ascending, descending, then the default order when the model has one.
    // A model that is not sortable (a filter) ignores the click, as GTK does.
    fn sort_clicked(&self) {
        let id = self.get_sort_column_id();
        let Some(model) = self
            .sort_model()
            .filter(|model| id >= 0 && model.is_sortable())
        else {
            return;
        };
        let own = ColumnSortColumn::Column(id as usize);
        let selected = model.get_sort_column_id();
        let (column, order) = match selected.order {
            _ if selected.column != own => (own, TreeSortOrder::Ascending),
            TreeSortOrder::Ascending => (own, TreeSortOrder::Descending),
            TreeSortOrder::Descending if model.has_default_sort_func() => {
                (ColumnSortColumn::Default, TreeSortOrder::Ascending)
            }
            TreeSortOrder::Descending => (own, TreeSortOrder::Ascending),
        };
        if let Err(error) = model.set_sort_column_id(column, order) {
            self.retain_header_result(Err(error.into()));
        }
    }

    fn emit_clicked(&self) {
        self.0.clicked.emit(self);
        let class = self.0.class.borrow().clone();
        if let Some(class) = class {
            class.clicked(self);
        }
    }

    /// Activates the header button of a visible, clickable column.
    pub fn clicked(&self) -> Result<(), TreeColumnError> {
        if self.get_visible() && self.get_clickable() {
            self.0.button.clicked()?;
        }
        Ok(())
    }

    fn sized_area(&self) -> &CellArea {
        self.0.area.set_spacing(self.get_spacing());
        &self.0.area
    }

    pub fn measure(
        &self,
        context: &CellRenderContext,
    ) -> Result<TreeColumnMeasurement, TreeColumnError> {
        let area = self.sized_area();
        let sizes = &self.0.area_context;
        let row = area
            .get_preferred_width(sizes, context)
            .map_err(header_error)?;
        // gtk_tree_view_column_cell_get_size reads the width back from the cell area context,
        // which keeps the widest row since its last reset (grow-only columns never reset).
        let (context_minimum, context_natural) = sizes.get_preferred_width();
        let widest =
            |accumulated: i32, current: u32| u32::try_from(accumulated).unwrap_or(0).max(current);
        let width = crate::cell_renderer::CellRequisition {
            minimum: widest(context_minimum, row.minimum),
            natural: widest(context_natural, row.natural),
        };
        let minimum = area
            .get_preferred_height_for_width(sizes, context, width.minimum)
            .map_err(header_error)?;
        let natural = area
            .get_preferred_height_for_width(sizes, context, width.natural)
            .map_err(header_error)?;
        let size = |minimum, natural| {
            RequestedSize::new(minimum, natural).map_err(|_| TreeColumnError::InvalidValue)
        };
        Ok(TreeColumnMeasurement {
            width: size(width.minimum, width.natural)?,
            height: size(minimum.minimum, natural.natural.max(minimum.minimum))?,
        })
    }

    // Stores the allocated extent; a new extent notifies XOffset then Width, both, as GTK's
    // _gtk_tree_view_column_allocate does whichever changed.
    fn store_extent(&self, offset: i32, width: i32) {
        let changed = {
            let mut state = self.0.state.borrow_mut();
            let changed = state.width != width || state.x_offset != offset;
            state.width = width;
            state.x_offset = offset;
            changed
        };
        if changed {
            self.notify(TreeColumnProperty::XOffset);
            self.notify(TreeColumnProperty::Width);
        }
    }

    pub(crate) fn set_view_allocation(
        &self,
        offset: i64,
        width: u32,
    ) -> Result<(), TreeColumnError> {
        let offset = i32::try_from(offset).map_err(|_| TreeColumnError::InvalidValue)?;
        let width = i32::try_from(width).map_err(|_| TreeColumnError::InvalidValue)?;
        if self.get_width() != width || self.get_x_offset() != offset {
            self.0.geometry.take();
            self.store_extent(offset, width);
        }
        Ok(())
    }

    // Autosize columns start each layout pass from fresh cell sizes.
    pub(crate) fn prepare_measurement_pass(&self) -> Result<(), TreeColumnError> {
        if self.get_sizing() == TreeColumnSizing::Autosize {
            self.0.area_context.reset();
            self.0.geometry.take();
        }
        Ok(())
    }

    /// Cell width, widened by a visible header, then fixed or clamped to the width bounds.
    pub fn requested_width(
        &self,
        context: &CellRenderContext,
    ) -> Result<RequestedSize, TreeColumnError> {
        self.requested_width_padded(context, 0)
    }

    /// _gtk_tree_view_column_get_requested_width: the cell width plus the padding the view
    /// pushed, at least the header button, clamped by the fixed, minimum and maximum widths.
    pub(crate) fn requested_width_padded(
        &self,
        context: &CellRenderContext,
        padding: u32,
    ) -> Result<RequestedSize, TreeColumnError> {
        let cells = self.measure(context)?.width;
        let mut measured = RequestedSize::new(
            cells.minimum().saturating_add(padding),
            cells.natural().saturating_add(padding),
        )
        .map_err(|_| TreeColumnError::InvalidValue)?;
        let state = self.0.state.borrow().clone();
        let invalid = |_| TreeColumnError::InvalidValue;
        if state.fixed_width < 0
            && self
                .get_tree_view()
                .is_some_and(|view| view.get_headers_visible())
        {
            let header = self.0.button.widget();
            header.ensure_computed_style().map_err(header_error)?;
            let request = header.get_preferred_width().map_err(header_error)?;
            let minimum = u32::try_from(request.minimum).map_err(invalid)?;
            let natural = u32::try_from(request.natural).map_err(invalid)?;
            measured = RequestedSize::new(
                measured.minimum().max(minimum),
                measured.natural().max(natural),
            )
            .map_err(|_| TreeColumnError::InvalidValue)?;
        }
        let lower = state.min_width.max(0) as u32;
        let upper = if state.max_width < 0 {
            MAX_PIXEL_COUNT
        } else {
            state.max_width as u32
        };
        let (minimum, natural) = if state.fixed_width >= 0 {
            let width = (state.fixed_width as u32).clamp(lower, upper);
            (width, width)
        } else {
            (
                measured.minimum().clamp(lower, upper),
                measured.natural().clamp(lower, upper),
            )
        };
        RequestedSize::new(minimum, natural).map_err(|_| TreeColumnError::InvalidValue)
    }

    pub fn allocate(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
    ) -> Result<TreeColumnGeometry, TreeColumnError> {
        self.allocate_with_background(context, bounds, bounds)
    }

    /// Allocates the cell area within bounds; the background sets the column width and offset.
    pub fn allocate_with_background(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
        background: PixelRect,
    ) -> Result<TreeColumnGeometry, TreeColumnError> {
        let geometry = self.allocate_cells(context, bounds, background)?;
        let offset = i32::try_from(background.x()).map_err(|_| TreeColumnError::InvalidValue)?;
        self.store_extent(offset, background.width() as i32);
        Ok(geometry)
    }

    /// Lays out the cells of one row for painting (_gtk_tree_view_column_cell_render): the
    /// column keeps the width and offset its view allocation gave it.
    pub(crate) fn allocate_cells(
        &self,
        context: &CellRenderContext,
        bounds: PixelRect,
        background: PixelRect,
    ) -> Result<TreeColumnGeometry, TreeColumnError> {
        if bounds.width() > MAX_PIXEL_COUNT || bounds.height() > MAX_PIXEL_COUNT {
            return Err(TreeColumnError::InvalidValue);
        }
        let area = self.sized_area();
        let sizes = &self.0.area_context;
        self.0.geometry.take();
        area.get_preferred_width(sizes, context)
            .map_err(header_error)?;
        area.get_preferred_height_for_width(sizes, context, bounds.width())
            .map_err(header_error)?;
        sizes.allocate(bounds.width() as i32, bounds.height() as i32);
        let mut cells = Vec::new();
        area.foreach_alloc(sizes, context, bounds, background, |cell| {
            cells.push(TreeColumnCellAllocation {
                renderer: cell.renderer.clone(),
                area: cell.cell,
                background: cell.background,
            });
            false
        })
        .map_err(header_error)?;
        let geometry = TreeColumnGeometry {
            area: bounds,
            direction: context.direction,
            cells,
            background,
            render_context: context.clone(),
        };
        *self.0.geometry.borrow_mut() = Some(geometry.clone());
        Ok(geometry)
    }

    fn geometry(&self) -> Result<TreeColumnGeometry, TreeColumnError> {
        self.0
            .geometry
            .borrow()
            .clone()
            .ok_or(TreeColumnError::MissingAllocation)
    }

    // A point inside the row background is blank unless it hits the aligned area of the renderer
    // the cell area places there.
    pub(crate) fn is_blank_at_position(
        &self,
        host: &CellRenderContext,
        cell: GdkRectangle,
        background: GdkRectangle,
        x: i64,
        y: i64,
    ) -> Result<bool, TreeColumnError> {
        if x < i64::from(background.x)
            || x > i64::from(background.x) + i64::from(background.width)
            || y < i64::from(background.y)
            || y > i64::from(background.y) + i64::from(background.height)
            || cell.width < 0
            || cell.height < 0
        {
            return Ok(false);
        }
        let area = &self.0.area;
        let sizes = &self.0.area_context;
        let bounds = PixelRect::new(
            i64::from(cell.x),
            i64::from(cell.y),
            cell.width as u32,
            cell.height as u32,
        )
        .map_err(header_error)?;
        let matched = area
            .get_cell_at_position(
                sizes,
                host,
                bounds,
                x.clamp(bounds.x(), bounds.right()),
                y.clamp(bounds.y(), bounds.bottom()),
            )
            .map_err(header_error)?;
        let Some(matched) = matched else {
            return Ok(false);
        };
        let allocation = match area
            .get_cell_allocation(sizes, host, &matched.renderer, bounds)
            .map_err(header_error)?
        {
            Some(allocation) => allocation,
            None => PixelRect::new(0, 0, 0, 0).map_err(header_error)?,
        };
        let inner = area
            .inner_cell_area(host, allocation)
            .map_err(header_error)?;
        let aligned = matched
            .renderer
            .get_aligned_area(host, CellRendererFlags::default(), inner)
            .map_err(header_error)?;
        Ok(x < aligned.x() || x > aligned.right() || y < aligned.y() || y > aligned.bottom())
    }

    /// Offset from the column start and width of a renderer's cell in the last allocation.
    pub fn cell_get_position(
        &self,
        renderer: &CellRenderer,
    ) -> Result<Option<(i32, u32)>, TreeColumnError> {
        if !self.owns_renderer(renderer) {
            return Ok(None);
        }
        // GTK reads the cell area's last allocation and reports any packed renderer; before
        // the first allocation there is no offset or width yet.
        let Ok(geometry) = self.geometry() else {
            return Ok(Some((0, 0)));
        };
        let background = match self.get_tree_view() {
            Some(view) => view.column_background_area(self).map_err(header_error)?,
            None => PixelRect::new(geometry.background.x(), 0, geometry.background.width(), 0)
                .map_err(header_error)?,
        };
        let allocation = self
            .0
            .area
            .get_cell_allocation(
                &self.0.area_context,
                &geometry.render_context,
                renderer,
                background,
            )
            .map_err(header_error)?;
        let (x, width) = allocation.map_or((0, 0), |cell| (cell.x(), cell.width()));
        let offset =
            i32::try_from(x - background.x()).map_err(|_| TreeColumnError::InvalidValue)?;
        Ok(Some((offset, width)))
    }

    /// Minimum cell width and the minimum height for that width.
    pub fn cell_get_size(
        &self,
        context: &CellRenderContext,
    ) -> Result<(u32, u32), TreeColumnError> {
        let area = self.sized_area();
        let sizes = &self.0.area_context;
        area.get_preferred_width(sizes, context)
            .map_err(header_error)?;
        let (minimum, _) = sizes.get_preferred_width();
        let minimum = u32::try_from(minimum).map_err(|_| TreeColumnError::InvalidValue)?;
        let height = area
            .get_preferred_height_for_width(sizes, context, minimum)
            .map_err(header_error)?;
        Ok((minimum, height.minimum))
    }

    pub fn render(
        &self,
        context: &CellRenderContext,
        flags: CellRendererFlags,
    ) -> Result<CellPaint, TreeColumnError> {
        self.render_with_focus(context, flags, false)
    }

    // Paints the last allocation, which must match the context direction.
    pub(crate) fn render_with_focus(
        &self,
        context: &CellRenderContext,
        flags: CellRendererFlags,
        draw_focus: bool,
    ) -> Result<CellPaint, TreeColumnError> {
        let geometry = self.geometry()?;
        if geometry.direction != context.direction {
            return Err(TreeColumnError::MissingAllocation);
        }
        if !self.get_visible() {
            return Ok(CellPaint::default());
        }
        self.0
            .area
            .render(
                &self.0.area_context,
                context,
                geometry.area,
                geometry.background,
                flags,
                draw_focus,
            )
            .map_err(header_error)
    }

    pub fn get_property(&self, property: TreeColumnProperty) -> TreeColumnValue {
        let s = self.0.state.borrow().clone();
        match property {
            TreeColumnProperty::Alignment => TreeColumnValue::F32(s.alignment),
            TreeColumnProperty::Clickable => TreeColumnValue::Bool(s.clickable),
            TreeColumnProperty::Expand => TreeColumnValue::Bool(s.expand),
            TreeColumnProperty::FixedWidth => TreeColumnValue::I32(s.fixed_width),
            TreeColumnProperty::MaxWidth => TreeColumnValue::I32(s.max_width),
            TreeColumnProperty::MinWidth => TreeColumnValue::I32(s.min_width),
            TreeColumnProperty::Reorderable => TreeColumnValue::Bool(s.reorderable),
            TreeColumnProperty::Resizable => TreeColumnValue::Bool(s.resizable),
            TreeColumnProperty::Sizing => TreeColumnValue::Sizing(s.sizing),
            TreeColumnProperty::SortColumnId => TreeColumnValue::I32(s.sort_column_id),
            TreeColumnProperty::SortIndicator => TreeColumnValue::Bool(s.sort_indicator),
            TreeColumnProperty::SortOrder => TreeColumnValue::SortOrder(s.sort_order),
            TreeColumnProperty::Spacing => TreeColumnValue::I32(s.spacing),
            TreeColumnProperty::Title => TreeColumnValue::NullableString(s.title),
            TreeColumnProperty::Visible => TreeColumnValue::Bool(s.visible),
            TreeColumnProperty::Widget => TreeColumnValue::Widget(self.get_widget()),
            TreeColumnProperty::Width => TreeColumnValue::I32(s.width),
            TreeColumnProperty::XOffset => TreeColumnValue::I32(s.x_offset),
            TreeColumnProperty::CellArea => TreeColumnValue::CellArea(self.get_cell_area()),
        }
    }

    pub fn set_property(
        &self,
        property: TreeColumnProperty,
        value: TreeColumnValue,
    ) -> Result<(), TreeColumnError> {
        self.0.notify_freeze.set(self.0.notify_freeze.get() + 1);
        let result = self.set_property_frozen(property, value);
        self.thaw_notify();
        result
    }

    // The paramspecs refuse what the direct setters clamp (alignment outside 0..1).
    fn set_property_frozen(
        &self,
        property: TreeColumnProperty,
        value: TreeColumnValue,
    ) -> Result<(), TreeColumnError> {
        use TreeColumnProperty as P;
        use TreeColumnValue as V;
        match (property, value) {
            (P::Alignment, V::F32(v)) if !(0.0..=1.0).contains(&v) => {
                return Err(TreeColumnError::InvalidValue);
            }
            (P::Alignment, V::F32(v)) => return self.set_alignment(v),
            (P::Clickable, V::Bool(v)) => self.set_clickable(v),
            (P::Expand, V::Bool(v)) => self.set_expand(v),
            (P::FixedWidth, V::I32(v)) => return self.set_fixed_width(v),
            (P::MaxWidth, V::I32(v)) => return self.set_max_width(v),
            (P::MinWidth, V::I32(v)) => return self.set_min_width(v),
            (P::Reorderable, V::Bool(v)) => self.set_reorderable(v),
            (P::Resizable, V::Bool(v)) => self.set_resizable(v),
            (P::Sizing, V::Sizing(v)) => return self.set_sizing(v),
            (P::SortColumnId, V::I32(v)) => return self.set_sort_column_id(v),
            (P::SortIndicator, V::Bool(v)) => self.set_sort_indicator(v),
            (P::SortOrder, V::SortOrder(v)) => self.set_sort_order(v),
            (P::Spacing, V::I32(v)) => return self.set_spacing(v),
            (P::Title, V::String(v)) => return self.set_title(&v),
            (P::Title, V::NullableString(v)) => return self.set_title_value(v.as_deref()),
            (P::Visible, V::Bool(v)) => self.set_visible(v),
            (P::Widget, V::Widget(v)) => self.set_widget(v.as_ref()),
            (P::Width | P::XOffset | P::CellArea, _) => {
                return Err(TreeColumnError::ReadOnlyProperty);
            }
            _ => return Err(TreeColumnError::InvalidValue),
        }
        Ok(())
    }
}

fn check_size(size: i32) -> Result<(), TreeColumnError> {
    if size < UNSET_COLUMN_SIZE {
        Err(TreeColumnError::InvalidValue)
    } else {
        Ok(())
    }
}
