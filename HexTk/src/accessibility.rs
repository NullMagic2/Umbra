//! Module: hex_toolkit.accessibility
//! Purpose: Expose actual widgets, view cells and top-level windows through accessibility objects.
//! Created: 2026-10-27
//! Architecture: Weak views and motion controllers supply selection, hover, focus and geometry;
//! parent class methods feed view actions and relation sets. Child projection reuses widget
//! caches and weak selection sources; child notifications use a weak inventory snapshot.
//! Transport and native coordinate discovery are services; no ATK bindings or fake desktop tree.
//! Provenance: GTK3.24.52 gtkcellaccessibleparent.c/gtktreeviewaccessible.c.

use crate::cell_renderer::{CellRenderer, CellRendererFlags};
use crate::column_store::{ColumnIter, ColumnModel, ColumnSignalKind};
use crate::container::Container;
use crate::event_controller::EventControllerMotion;
use crate::geometry::GdkRectangle;
use crate::identity::OwnerId;
use crate::signal::{HandlerId, Signal};
use crate::tree_path::TreePath;
use crate::tree_view::{TreeView, WeakTreeView};
use crate::tree_view_column::TreeViewColumn;
use crate::widget::{WeakWidgetState, WidgetChange, WidgetState};
use crate::widget_object::OwnedWidget;
use crate::window::{WeakWindow, Window};
use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

const ACCESSIBLE_CHILD_NOT_FOUND: i32 = -1;
const ACCESSIBLE_EXPANDER_PADDING: i32 = 4;

#[derive(Debug)]
pub enum CellAccessibleError {
    ParentDropped,
    InvalidCell,
    MissingGeometry,
    Widget(Box<crate::widget::WidgetAccessibleError>),
    Container(Box<crate::container::ContainerError>),
    Source(String),
    Unsupported(&'static str),
}

impl std::fmt::Display for CellAccessibleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "accessible cell: {self:?}")
    }
}

impl std::error::Error for CellAccessibleError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Widget(error) => Some(error.as_ref()),
            Self::Container(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

fn source(error: impl std::fmt::Display) -> CellAccessibleError {
    CellAccessibleError::Source(error.to_string())
}

fn widget_error(error: crate::widget::WidgetAccessibleError) -> CellAccessibleError {
    CellAccessibleError::Widget(Box::new(error))
}

fn clamp_i32(value: i64) -> i32 {
    value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CellAccessibleId(OwnerId);

pub trait CellAccessibleClass {
    fn update_cache(
        &self,
        _cell: &CellAccessible,
        _emit_signal: bool,
    ) -> Result<(), CellAccessibleError> {
        Ok(())
    }
}

type CellClassFactory =
    Rc<dyn Fn() -> Result<Option<Rc<dyn CellAccessibleClass>>, CellAccessibleError>>;

// The renderer-cell root and its descendants. A factory supplies a possibly shared class;
// model, renderer and cache identities stay in each cell.
#[derive(Clone)]
pub struct CellAccessibleType(Rc<CellClassFactory>);

impl CellAccessibleType {
    pub fn renderer() -> Self {
        Self(Rc::new(Rc::new(|| Ok(None))))
    }

    pub fn same_type(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn derive(
        &self,
        factory: impl Fn() -> Result<Option<Rc<dyn CellAccessibleClass>>, CellAccessibleError> + 'static,
    ) -> Self {
        Self(Rc::new(Rc::new(factory)))
    }

    fn create_class(&self) -> Result<Option<Rc<dyn CellAccessibleClass>>, CellAccessibleError> {
        (self.0)()
    }
}

struct CellInner {
    id: CellAccessibleId,
    parent: OwnerId,
    model: ColumnModel,
    iter: ColumnIter,
    column: TreeViewColumn,
    renderer: Option<CellRenderer>,
    accessible_type: Option<CellAccessibleType>,
    class: Option<Rc<dyn CellAccessibleClass>>,
    parent_owner: Weak<ParentInner>,
    accessible: Accessible,
    parent_changed: Signal<CellAccessibleParentChange>,
}

#[derive(Clone)]
pub struct CellAccessible(Rc<CellInner>);

impl CellAccessible {
    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn container_parent(&self) -> Option<ContainerCellAccessible> {
        CellAccessibleNode::Cell(self.clone()).parent()
    }

    pub fn accessible_type(&self) -> Option<CellAccessibleType> {
        self.0.accessible_type.clone()
    }

    pub fn update_cache(&self, emit_signal: bool) -> Result<(), CellAccessibleError> {
        match &self.0.class {
            Some(class) => class.update_cache(self, emit_signal),
            None => Ok(()),
        }
    }

    pub fn parent(&self) -> Option<CellAccessibleParent> {
        self.0.parent_owner.upgrade().map(CellAccessibleParent)
    }

    pub fn id(&self) -> CellAccessibleId {
        self.0.id
    }

    pub fn path(&self) -> Result<TreePath, CellAccessibleError> {
        self.0.model.get_path(&self.0.iter).map_err(source)
    }

    pub fn column(&self) -> TreeViewColumn {
        self.0.column.clone()
    }

    pub fn renderer(&self) -> Option<CellRenderer> {
        self.0.renderer.clone()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessibleCoordinates {
    Widget,
    Window,
    Screen,
}

pub trait AccessibleCoordinateMapper {
    // Origin of TreeView widget coordinates in the requested coordinate space.
    fn origin(
        &self,
        view: &TreeView,
        coordinates: AccessibleCoordinates,
    ) -> Result<(i64, i64), CellAccessibleError>;
}

#[derive(Clone)]
pub enum AccessibleRelationTarget {
    Parent,
    Cell(CellAccessible),
}

#[derive(Clone, Default)]
pub struct CellRelationSet {
    pub node_child_of: Vec<AccessibleRelationTarget>,
    pub node_parent_of: Vec<CellAccessible>,
}

/// Overridable GtkCellAccessibleParent methods; defaults act on the parent's TreeView.
pub trait CellAccessibleParentClass {
    fn activate(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<bool, CellAccessibleError> {
        parent.activate_default(cell)
    }

    // GTK 3.24 grabs the cell focus, then emits a signal TreeView does not have, so no editing
    // starts; the answer says whether editing is running.
    fn edit(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<bool, CellAccessibleError> {
        parent.grab_focus_default(cell)?;
        let view = parent.resolve(cell)?;
        Ok(view.get_edit_widget().is_some() || view.has_pending_cell_editing())
    }

    fn expand_collapse(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<bool, CellAccessibleError> {
        parent.expand_collapse_default(cell)
    }

    fn get_cell_area(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        parent.get_cell_area_default(cell)
    }

    fn get_cell_extents(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
        coordinates: AccessibleCoordinates,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        parent.get_cell_extents_default(cell, coordinates)
    }

    fn get_cell_position(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<(usize, usize), CellAccessibleError> {
        parent.get_cell_position_default(cell)
    }

    // Row zero holds the column headers, so cells start one row down.
    fn get_child_index(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<usize, CellAccessibleError> {
        let (row, column) = parent.get_cell_position_default(cell)?;
        let view = parent.resolve(cell)?;
        let columns = view
            .get_columns()
            .iter()
            .filter(|column| column.get_visible())
            .count();
        Ok((row + 1) * columns + column)
    }

    fn get_column_header_cells(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<Vec<OwnedWidget>, CellAccessibleError> {
        parent.resolve(cell)?;
        Ok(vec![OwnedWidget::new(cell.0.column.get_button())])
    }

    fn get_renderer_state(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<CellRendererFlags, CellAccessibleError> {
        parent.get_renderer_state_default(cell)
    }

    fn get_row_header_cells(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<Vec<OwnedWidget>, CellAccessibleError> {
        parent.resolve(cell)?;
        Ok(Vec::new())
    }

    fn grab_focus(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
    ) -> Result<bool, CellAccessibleError> {
        parent.grab_focus_default(cell)
    }

    fn update_relationset(
        &self,
        parent: &CellAccessibleParent,
        cell: &CellAccessible,
        relations: &mut CellRelationSet,
    ) -> Result<(), CellAccessibleError> {
        parent.update_relationset_default(cell, relations)
    }
}

struct TreeCellAccessibleClass;

impl CellAccessibleParentClass for TreeCellAccessibleClass {}

struct ParentInner {
    id: OwnerId,
    view: WeakTreeView,
    class: Rc<dyn CellAccessibleParentClass>,
    mapper: RefCell<Option<Rc<dyn AccessibleCoordinateMapper>>>,
    cells: RefCell<Vec<Weak<CellInner>>>,
    motion: EventControllerMotion,
    motion_handlers: Cell<[Option<HandlerId>; 3]>,
    prelit: RefCell<Option<(ColumnModel, ColumnIter)>>,
    cache_model: RefCell<Option<(ColumnModel, HandlerId)>>,
}

impl Drop for ParentInner {
    fn drop(&mut self) {
        if let Some((model, handler)) = self.cache_model.get_mut().take() {
            model.disconnect(ColumnSignalKind::RowChanged, handler);
        }
        for handler in self.motion_handlers.take().into_iter().flatten() {
            self.motion.disconnect(handler);
        }
        let _ = self.motion.controller().detach();
    }
}

/// Cell accessibility for one TreeView. Cells are cached weakly per model row, column and
/// renderer; pointer motion tracks the prelit row and model row changes refresh cell caches.
#[derive(Clone)]
pub struct CellAccessibleParent(Rc<ParentInner>);

impl CellAccessibleParent {
    pub fn for_tree_view(view: &TreeView) -> Result<Self, CellAccessibleError> {
        Self::with_class(view, Rc::new(TreeCellAccessibleClass))
    }

    pub fn with_class(
        view: &TreeView,
        class: Rc<dyn CellAccessibleParentClass>,
    ) -> Result<Self, CellAccessibleError> {
        let motion = EventControllerMotion::new(&view.widget()).map_err(source)?;
        let parent = Self(Rc::new(ParentInner {
            id: OwnerId::new(),
            view: view.downgrade(),
            class,
            mapper: RefCell::new(None),
            cells: RefCell::new(Vec::new()),
            motion,
            motion_handlers: Cell::new([None; 3]),
            prelit: RefCell::new(None),
            cache_model: RefCell::new(None),
        }));
        let weak = Rc::downgrade(&parent.0);
        let enter = parent.0.motion.connect_enter(move |point| {
            if let Some(inner) = weak.upgrade() {
                CellAccessibleParent(inner).motion(point.x, point.y);
            }
        });
        parent.0.motion_handlers.set([Some(enter), None, None]);
        let weak = Rc::downgrade(&parent.0);
        let motion = parent.0.motion.connect_motion(move |point| {
            if let Some(inner) = weak.upgrade() {
                CellAccessibleParent(inner).motion(point.x, point.y);
            }
        });
        parent
            .0
            .motion_handlers
            .set([Some(enter), Some(motion), None]);
        let weak = Rc::downgrade(&parent.0);
        let leave = parent.0.motion.connect_leave(move |_| {
            if let Some(inner) = weak.upgrade() {
                inner.prelit.replace(None);
            }
        });
        parent
            .0
            .motion_handlers
            .set([Some(enter), Some(motion), Some(leave)]);
        Ok(parent)
    }

    fn view(&self) -> Result<TreeView, CellAccessibleError> {
        self.0
            .view
            .upgrade()
            .filter(|view| !view.widget().is_destroyed())
            .ok_or(CellAccessibleError::ParentDropped)
    }

    // The row under the pointer becomes prelit; lookups that fail clear nothing.
    fn motion(&self, x: f64, y: f64) {
        let Ok(view) = self.view() else {
            return;
        };
        let Ok((x, y)) =
            view.convert_widget_to_bin_window_coords(x.floor() as i64, y.floor() as i64)
        else {
            return;
        };
        let prelit = match view.get_path_at_pos(x, y) {
            Ok(None) => None,
            Ok(Some((path, _, _, _))) => {
                let Some(model) = view.get_model() else {
                    return;
                };
                let mut iter = ColumnIter::invalid();
                if !matches!(model.get_iter(&mut iter, &path), Ok(true)) {
                    return;
                }
                Some((model, iter))
            }
            Err(_) => return,
        };
        self.0.prelit.replace(prelit);
    }

    pub fn set_coordinate_mapper(&self, mapper: Option<Rc<dyn AccessibleCoordinateMapper>>) {
        self.0.mapper.replace(mapper);
    }

    fn cached_cell(
        &self,
        model: &ColumnModel,
        iter: ColumnIter,
        column: &TreeViewColumn,
        renderer: Option<&CellRenderer>,
    ) -> Option<CellAccessible> {
        self.0
            .cells
            .borrow()
            .iter()
            .filter_map(Weak::upgrade)
            .find(|cell| {
                cell.model.same_model(model)
                    && cell.iter == iter
                    && same_column(&cell.column, column)
                    && cell.renderer.as_ref().map(CellRenderer::id)
                        == renderer.map(CellRenderer::id)
            })
            .map(CellAccessible)
    }

    // Applies the row's attributes to the column renderers before the class refreshes its cache.
    fn update_cell_cache(
        &self,
        cell: &CellAccessible,
        emit: bool,
    ) -> Result<(), CellAccessibleError> {
        let view = self.resolve(cell)?;
        let path = cell.path()?;
        let expander = view
            .get_expander_column()
            .is_some_and(|column| same_column(&column, &cell.0.column));
        let expanded = view.row_expanded(&path).map_err(source)?;
        cell.0
            .column
            .cell_set_cell_data(&cell.0.model, &cell.0.iter, expander, expanded)
            .map_err(source)?;
        cell.update_cache(emit)
    }

    fn observe_cache_model(&self, model: &ColumnModel) -> Result<(), CellAccessibleError> {
        let observed = self
            .0
            .cache_model
            .borrow()
            .as_ref()
            .map(|(current, _)| current.clone());
        if observed
            .as_ref()
            .is_some_and(|current| current.same_model(model))
        {
            return Ok(());
        }
        if let Some((current, handler)) = self.0.cache_model.borrow_mut().take() {
            current.disconnect(ColumnSignalKind::RowChanged, handler);
        }
        let weak = Rc::downgrade(&self.0);
        let handler = model.connect(ColumnSignalKind::RowChanged, move |event| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let parent = CellAccessibleParent(inner);
            let cells: Vec<_> = parent
                .0
                .cells
                .borrow()
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|cell| event.iter == Some(cell.iter))
                .map(CellAccessible)
                .collect();
            for cell in &cells {
                let _ = parent.update_cell_cache(cell, true);
            }
        });
        self.0.cache_model.replace(Some((model.clone(), handler)));
        Ok(())
    }

    /// Returns the cached cell for the row, column and renderer, or creates one whose class comes
    /// from the renderer's accessible type.
    pub fn cell(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
        renderer: Option<&CellRenderer>,
    ) -> Result<CellAccessible, CellAccessibleError> {
        let view = self.view()?;
        let model = view.get_model().ok_or(CellAccessibleError::InvalidCell)?;
        if !view
            .get_columns()
            .iter()
            .any(|candidate| same_column(candidate, column))
            || renderer.is_some_and(|renderer| !renderer_in_column(column, renderer))
        {
            return Err(CellAccessibleError::InvalidCell);
        }
        let mut iter = ColumnIter::invalid();
        if !model.get_iter(&mut iter, path).map_err(source)? {
            return Err(CellAccessibleError::InvalidCell);
        }
        if let Some(cell) = self.cached_cell(&model, iter, column, renderer) {
            return Ok(cell);
        }
        let accessible_type = renderer.map(|renderer| renderer.class_type().accessible_type());
        let class = match &accessible_type {
            Some(type_) => type_.create_class()?,
            None => None,
        };
        self.observe_cache_model(&model)?;
        let accessible = Accessible::default();
        accessible.0.role.set(AccessibleRole::TABLE_CELL);
        accessible.set_widget(Some(&view.widget()))?;
        let cell = CellAccessible(Rc::new(CellInner {
            id: CellAccessibleId(OwnerId::new()),
            parent: self.0.id,
            model,
            iter,
            column: column.clone(),
            renderer: renderer.cloned(),
            accessible_type,
            class,
            parent_owner: Rc::downgrade(&self.0),
            accessible,
            parent_changed: Signal::new(),
        }));
        {
            let mut cells = self.0.cells.borrow_mut();
            cells.retain(|cell| cell.strong_count() != 0);
            cells.push(Rc::downgrade(&cell.0));
        }
        self.update_cell_cache(&cell, false)?;
        Ok(cell)
    }

    // A cell is defunct once its view, model row, column or renderer leaves the view.
    fn resolve(&self, cell: &CellAccessible) -> Result<TreeView, CellAccessibleError> {
        let view = self.view()?;
        if cell.0.parent != self.0.id
            || !view
                .get_model()
                .is_some_and(|model| model.same_model(&cell.0.model))
            || !cell.0.model.iter_is_valid(&cell.0.iter)
            || !view
                .get_columns()
                .iter()
                .any(|column| same_column(column, &cell.0.column))
            || cell
                .0
                .renderer
                .as_ref()
                .is_some_and(|renderer| !renderer_in_column(&cell.0.column, renderer))
        {
            return Err(CellAccessibleError::InvalidCell);
        }
        Ok(view)
    }

    fn invoke<T>(
        &self,
        _cell: &CellAccessible,
        operation: impl FnOnce(&dyn CellAccessibleParentClass) -> Result<T, CellAccessibleError>,
    ) -> Result<T, CellAccessibleError> {
        // GtkCellAccessibleParent dispatches to the class for any cell; the default methods
        // resolve the cell themselves and refuse a defunct or foreign one.
        let class = self.0.class.clone();
        operation(class.as_ref())
    }

    fn activate_default(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        let view = self.resolve(cell)?;
        view.row_activated(&cell.path()?, Some(&cell.0.column))
            .map_err(source)?;
        Ok(true)
    }

    fn grab_focus_default(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        let view = self.resolve(cell)?;
        view.set_cursor(&cell.path()?, Some(&cell.0.column), false)
            .map_err(source)?;
        // GTK answers TRUE once a valid cell got the cursor, even when focus cannot move.
        view.widget().grab_focus().map_err(source)?;
        Ok(true)
    }

    fn is_expander(&self, view: &TreeView, column: &TreeViewColumn) -> bool {
        view.get_expander_column()
            .is_some_and(|expander| same_column(&expander, column))
    }

    fn expand_collapse_default(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        let view = self.resolve(cell)?;
        if !self.is_expander(&view, &cell.0.column) {
            return Ok(false);
        }
        let path = cell.path()?;
        if view.row_expanded(&path).map_err(source)? {
            view.collapse_row(&path).map_err(source)
        } else {
            view.expand_row(&path, false).map_err(source)
        }
    }

    fn get_cell_position_default(
        &self,
        cell: &CellAccessible,
    ) -> Result<(usize, usize), CellAccessibleError> {
        let view = self.resolve(cell)?;
        let row = view
            .visible_rows()
            .map_err(source)?
            .iter()
            .position(|(iter, _)| *iter == cell.0.iter)
            .ok_or(CellAccessibleError::InvalidCell)?;
        let column = view
            .get_columns()
            .iter()
            .filter(|column| column.get_visible())
            .position(|column| same_column(column, &cell.0.column))
            .ok_or(CellAccessibleError::InvalidCell)?;
        Ok((row, column))
    }

    // Bin-window area of the cell; the expander column loses its expander, and a renderer cell
    // inside a container cell narrows to its renderer's position.
    fn get_cell_area_default(
        &self,
        cell: &CellAccessible,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        let view = self.resolve(cell)?;
        let container = cell.container_parent();
        let info = match &container {
            Some(parent) => parent
                .0
                .row_info
                .borrow()
                .clone()
                .ok_or(CellAccessibleError::InvalidCell)?,
            None => CellRowInfo {
                parent: cell.0.parent,
                model: cell.0.model.clone(),
                iter: cell.0.iter,
                column: cell.0.column.clone(),
            },
        };
        if info.parent != self.0.id
            || !info.model.iter_is_valid(&info.iter)
            || view
                .get_model()
                .is_none_or(|model| !model.same_model(&info.model))
            || !view
                .get_columns()
                .iter()
                .any(|column| same_column(column, &info.column))
        {
            return Err(CellAccessibleError::InvalidCell);
        }
        let path = info.model.get_path(&info.iter).map_err(source)?;
        let mut area = view
            .get_cell_area(Some(&path), Some(&info.column))
            .map_err(source)?;
        if self.is_expander(&view, &info.column) {
            let padding = view.get_expander_size().map_err(source)? + ACCESSIBLE_EXPANDER_PADDING;
            area.x += padding;
            area.width -= padding;
        }
        if container.is_some() {
            let index = CellAccessibleNode::Cell(cell.clone())
                .index_in_parent()
                .ok_or(CellAccessibleError::InvalidCell)?;
            if let Some(renderer) = info.column.layout().get_cells().get(index) {
                let position = info.column.cell_get_position(renderer).map_err(source)?;
                if let Some((x, width)) = position {
                    area.x += x;
                    area.width = i32::try_from(width).unwrap_or(i32::MAX);
                }
            }
        }
        Ok(area)
    }

    // Widget, window or screen extents; cells scrolled out of view report i32::MIN coordinates.
    fn get_cell_extents_default(
        &self,
        cell: &CellAccessible,
        coordinates: AccessibleCoordinates,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        let view = self.resolve(cell)?;
        let area = self.get_cell_area_default(cell)?;
        let (x, y) = view
            .convert_bin_window_to_widget_coords(i64::from(area.x), i64::from(area.y))
            .map_err(source)?;
        let (dx, dy) = if coordinates == AccessibleCoordinates::Widget {
            (0, 0)
        } else {
            let mapper = self.0.mapper.borrow().clone();
            mapper
                .ok_or(CellAccessibleError::Unsupported("native coordinate mapper"))?
                .origin(&view, coordinates)?
        };
        let visible = view.get_visible_rect().map_err(source)?;
        let (bx, by) = view
            .convert_tree_to_bin_window_coords(i64::from(visible.x), i64::from(visible.y))
            .map_err(source)?;
        let showing = !(i64::from(area.x) + i64::from(area.width) < bx
            || i64::from(area.y) + i64::from(area.height) < by
            || i64::from(area.x) > bx + i64::from(visible.width)
            || i64::from(area.y) > by + i64::from(visible.height));
        let (x, y) = if showing {
            (clamp_i32(x + dx), clamp_i32(y + dy))
        } else {
            (i32::MIN, i32::MIN)
        };
        Ok(GdkRectangle {
            x,
            y,
            width: area.width,
            height: area.height,
        })
    }

    fn get_renderer_state_default(
        &self,
        cell: &CellAccessible,
    ) -> Result<CellRendererFlags, CellAccessibleError> {
        let view = self.resolve(cell)?;
        let mut flags = CellRendererFlags::default();
        if view.get_selection().iter_is_selected(&cell.0.iter) {
            flags = flags.union(CellRendererFlags::SELECTED);
        }
        if self
            .0
            .prelit
            .borrow()
            .as_ref()
            .is_some_and(|(model, iter)| model.same_model(&cell.0.model) && *iter == cell.0.iter)
        {
            flags = flags.union(CellRendererFlags::PRELIT);
        }
        if cell.0.column.get_sort_indicator() {
            flags = flags.union(CellRendererFlags::SORTED);
        }
        if self.is_expander(&view, &cell.0.column) {
            if cell.0.model.iter_has_child(&cell.0.iter).map_err(source)? {
                flags = flags.union(CellRendererFlags::EXPANDABLE);
            }
            if view.row_expanded(&cell.path()?).map_err(source)? {
                flags = flags.union(CellRendererFlags::EXPANDED);
            }
        }
        if view.widget().has_focus() {
            let (path, column) = view.get_cursor().map_err(source)?;
            if path == Some(cell.path()?)
                && column
                    .as_ref()
                    .is_some_and(|column| same_column(column, &cell.0.column))
            {
                flags = flags.union(CellRendererFlags::FOCUSED);
            }
        }
        Ok(flags)
    }

    // Expander-column row cells relate to their parent row (or the view) and expanded children.
    fn update_relationset_default(
        &self,
        cell: &CellAccessible,
        relations: &mut CellRelationSet,
    ) -> Result<(), CellAccessibleError> {
        let view = self.resolve(cell)?;
        // Only top cells of the expander column relate; a container's renderer cells do not.
        if cell.container_parent().is_some() || !self.is_expander(&view, &cell.0.column) {
            return Ok(());
        }
        let renderer = cell.0.renderer.as_ref();
        let model = &cell.0.model;
        let mut parent = ColumnIter::invalid();
        relations.node_child_of = if model
            .iter_parent(&mut parent, &cell.0.iter)
            .map_err(source)?
        {
            let path = model.get_path(&parent).map_err(source)?;
            vec![AccessibleRelationTarget::Cell(self.cell(
                &path,
                &cell.0.column,
                renderer,
            )?)]
        } else {
            vec![AccessibleRelationTarget::Parent]
        };
        let mut children = Vec::new();
        if view.row_expanded(&cell.path()?).map_err(source)? {
            let count = model.iter_n_children(Some(&cell.0.iter)).map_err(source)?;
            for index in 0..count {
                let mut iter = ColumnIter::invalid();
                if model
                    .iter_nth_child(&mut iter, Some(&cell.0.iter), index)
                    .map_err(source)?
                {
                    let path = model.get_path(&iter).map_err(source)?;
                    children.push(self.cell(&path, &cell.0.column, renderer)?);
                }
            }
        }
        relations.node_parent_of = children;
        Ok(())
    }

    pub fn activate(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        self.invoke(cell, |class| class.activate(self, cell))
    }

    pub fn edit(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        self.invoke(cell, |class| class.edit(self, cell))
    }

    pub fn expand_collapse(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        self.invoke(cell, |class| class.expand_collapse(self, cell))
    }

    pub fn get_cell_area(
        &self,
        cell: &CellAccessible,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        self.invoke(cell, |class| class.get_cell_area(self, cell))
    }

    pub fn get_cell_extents(
        &self,
        cell: &CellAccessible,
        coordinates: AccessibleCoordinates,
    ) -> Result<GdkRectangle, CellAccessibleError> {
        self.invoke(cell, |class| {
            class.get_cell_extents(self, cell, coordinates)
        })
    }

    pub fn get_cell_position(
        &self,
        cell: &CellAccessible,
    ) -> Result<(usize, usize), CellAccessibleError> {
        self.invoke(cell, |class| class.get_cell_position(self, cell))
    }

    pub fn get_child_index(&self, cell: &CellAccessible) -> Result<usize, CellAccessibleError> {
        self.invoke(cell, |class| class.get_child_index(self, cell))
    }

    pub fn get_column_header_cells(
        &self,
        cell: &CellAccessible,
    ) -> Result<Vec<OwnedWidget>, CellAccessibleError> {
        self.invoke(cell, |class| class.get_column_header_cells(self, cell))
    }

    pub fn get_renderer_state(
        &self,
        cell: &CellAccessible,
    ) -> Result<CellRendererFlags, CellAccessibleError> {
        self.invoke(cell, |class| class.get_renderer_state(self, cell))
    }

    pub fn get_row_header_cells(
        &self,
        cell: &CellAccessible,
    ) -> Result<Vec<OwnedWidget>, CellAccessibleError> {
        self.invoke(cell, |class| class.get_row_header_cells(self, cell))
    }

    pub fn grab_focus(&self, cell: &CellAccessible) -> Result<bool, CellAccessibleError> {
        self.invoke(cell, |class| class.grab_focus(self, cell))
    }

    pub fn update_relationset(
        &self,
        cell: &CellAccessible,
        relations: &mut CellRelationSet,
    ) -> Result<(), CellAccessibleError> {
        self.invoke(cell, |class| {
            class.update_relationset(self, cell, relations)
        })
    }

    /// A container cell for the row and column holding one renderer cell per column renderer.
    pub fn container_cell(
        &self,
        path: &TreePath,
        column: &TreeViewColumn,
    ) -> Result<ContainerCellAccessible, CellAccessibleError> {
        let view = self.view()?;
        let model = view.get_model().ok_or(CellAccessibleError::InvalidCell)?;
        let mut iter = ColumnIter::invalid();
        if !model.get_iter(&mut iter, path).map_err(source)? {
            return Err(CellAccessibleError::InvalidCell);
        }
        let container = ContainerCellAccessible::new();
        container.0.row_info.replace(Some(CellRowInfo {
            parent: self.0.id,
            model,
            iter,
            column: column.clone(),
        }));
        for renderer in column.layout().get_cells() {
            let cell = self.cell(path, column, Some(&renderer))?;
            container.add_child(&CellAccessibleNode::Cell(cell))?;
        }
        container.accessible().set_widget(Some(&view.widget()))?;
        Ok(container)
    }
}

fn same_column(first: &TreeViewColumn, second: &TreeViewColumn) -> bool {
    first
        .get_button()
        .widget()
        .shares_state_with(second.get_button().widget())
}

fn renderer_in_column(column: &TreeViewColumn, renderer: &CellRenderer) -> bool {
    column
        .layout()
        .get_cells()
        .iter()
        .any(|candidate| candidate.id() == renderer.id())
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AccessibleRole(pub i32);

impl AccessibleRole {
    pub const INVALID: Self = Self(0);
    pub const UNKNOWN: Self = Self(66);
    pub const DRAWING_AREA: Self = Self(18);
    pub const FILLER: Self = Self(20);
    pub const ICON: Self = Self(25);
    pub const LAYERED_PANE: Self = Self(29);
    pub const TABLE: Self = Self(54);
    pub const TABLE_CELL: Self = Self(55);
    pub const TEAR_OFF_MENU_ITEM: Self = Self(58);
    pub const PAGE_TAB: Self = Self(36);
    pub const PANEL: Self = Self(38);
    pub const PUSH_BUTTON: Self = Self(42);
    pub const SEPARATOR: Self = Self(49);
    pub const STATUSBAR: Self = Self(53);
    pub const TOGGLE_BUTTON: Self = Self(61);
    pub const LEVEL_BAR: Self = Self(101);
    pub const TOOL_TIP: Self = Self(63);
    pub const APPLICATION: Self = Self(73);
    pub const REDUNDANT_OBJECT: Self = Self(84);
    pub const INFO_BAR: Self = Self(100);
}

struct AccessibleTypeInner {
    parent: Option<AccessibleType>,
    factory: Box<dyn Fn() -> Result<Accessible, CellAccessibleError>>,
}

/// Accessible subtype chain; each type's factory builds the accessible objects of its widgets.
#[derive(Clone)]
pub struct AccessibleType(Rc<AccessibleTypeInner>);

impl std::fmt::Debug for AccessibleType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("AccessibleType")
            .field(&Rc::as_ptr(&self.0))
            .finish()
    }
}

impl AccessibleType {
    pub(crate) fn base() -> Self {
        Self(Rc::new(AccessibleTypeInner {
            parent: None,
            factory: Box::new(|| Ok(Accessible::default())),
        }))
    }

    pub fn derive(
        &self,
        factory: impl Fn() -> Result<Accessible, CellAccessibleError> + 'static,
    ) -> Self {
        Self(Rc::new(AccessibleTypeInner {
            parent: Some(self.clone()),
            factory: Box::new(factory),
        }))
    }

    pub fn is_a(&self, ancestor: &Self) -> bool {
        let mut current = Some(self);
        while let Some(type_) = current {
            if Rc::ptr_eq(&type_.0, &ancestor.0) {
                return true;
            }
            current = type_.0.parent.as_ref();
        }
        false
    }

    pub(crate) fn create(&self) -> Result<Accessible, CellAccessibleError> {
        let accessible = (self.0.factory)()?;
        accessible.0.type_.replace(Some(self.clone()));
        Ok(accessible)
    }
}

/// Overridable AtkObject and GtkAccessible class methods.
pub trait AccessibleClass {
    fn get_name(&self, accessible: &Accessible) -> Result<Option<String>, CellAccessibleError> {
        Ok(accessible.explicit_name())
    }

    fn n_children(&self, _accessible: &Accessible) -> Result<usize, CellAccessibleError> {
        Ok(0)
    }

    fn ref_child(
        &self,
        _accessible: &Accessible,
        _index: i32,
    ) -> Result<Option<Accessible>, CellAccessibleError> {
        Ok(None)
    }

    fn is_selected(&self, accessible: &Accessible) -> Result<bool, CellAccessibleError> {
        Ok(accessible.get_widget().is_some_and(|widget| {
            widget
                .get_state_flags()
                .contains(crate::widget::WidgetStateFlags::SELECTED)
        }))
    }

    fn initialize(
        &self,
        _accessible: &Accessible,
        _widget: &WidgetState,
    ) -> Result<(), CellAccessibleError> {
        Ok(())
    }

    fn widget_set(&self, accessible: &Accessible) -> Result<(), CellAccessibleError> {
        accessible.notify_defunct(false);
        Ok(())
    }

    fn widget_unset(&self, accessible: &Accessible) -> Result<(), CellAccessibleError> {
        accessible.notify_defunct(true);
        Ok(())
    }

    fn connect_widget_destroyed(&self, accessible: &Accessible) -> Result<(), CellAccessibleError> {
        accessible.connect_widget_destroyed_default();
        Ok(())
    }

    fn container_child_added(
        &self,
        _accessible: &Accessible,
        _container: &Container,
        _child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        Ok(())
    }

    fn container_child_removed(
        &self,
        _accessible: &Accessible,
        _container: &Container,
        _child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        Ok(())
    }
}

struct DefaultAccessibleClass;

impl AccessibleClass for DefaultAccessibleClass {}

struct AccessibleWidgetBinding {
    widget: WeakWidgetState,
    destroyed: Option<HandlerId>,
}

impl Drop for AccessibleWidgetBinding {
    fn drop(&mut self) {
        if let (Some(widget), Some(handler)) = (self.widget.upgrade(), self.destroyed.take()) {
            widget.disconnect_changed(handler);
        }
    }
}

#[derive(Clone)]
pub struct AccessibleWidgetChange {
    pub previous: Option<WidgetState>,
    pub current: Option<WidgetState>,
}

// Selection and active-descendant events carry the same cached objects as lookup; current
// state remains in the concrete widget and selection sources.
#[derive(Clone)]
pub struct AccessibleSelectedChange {
    pub accessible: Accessible,
    pub selected: bool,
}

#[derive(Clone)]
pub struct AccessibleActiveDescendantChange {
    pub accessible: Accessible,
    pub descendant: Option<Accessible>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessibleChildChangeKind {
    Added,
    Removed,
}

#[derive(Clone)]
pub struct AccessibleChildChange {
    pub accessible: Accessible,
    pub child: Accessible,
    pub index: i32,
    pub kind: AccessibleChildChangeKind,
}

#[derive(Clone)]
pub struct AccessibleParentChange {
    pub previous: Option<Accessible>,
    pub current: Option<Accessible>,
}

struct AccessibleInner {
    type_: RefCell<Option<AccessibleType>>,
    widget: RefCell<Option<AccessibleWidgetBinding>>,
    class: Rc<dyn AccessibleClass>,
    defunct: Cell<bool>,
    role: Cell<AccessibleRole>,
    role_changed: Signal<AccessibleRole>,
    name: RefCell<Option<String>>,
    name_changed: Signal<Option<String>>,
    widget_changed: Signal<AccessibleWidgetChange>,
    state_changed: Signal<bool>,
    selection_changed: Signal<Accessible>,
    selected_changed: Signal<AccessibleSelectedChange>,
    active_descendant_changed: Signal<AccessibleActiveDescendantChange>,
    children_changed: Signal<AccessibleChildChange>,
    parent: RefCell<WeakAccessible>,
    parent_changed: Signal<AccessibleParentChange>,
    container_parent: RefCell<Weak<ContainerCellInner>>,
    description: RefCell<Option<String>>,
    relations: RefCell<Vec<(AccessibleRelationType, WeakAccessible)>>,
    action_descriptions: RefCell<Vec<(String, String)>>,
}

/// ATK relation kinds, named by their AtkRelationType nicks.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccessibleRelationType {
    ControlledBy,
    ControllerFor,
    LabelFor,
    LabelledBy,
    MemberOf,
    NodeChildOf,
    FlowsTo,
    FlowsFrom,
    SubwindowOf,
    Embeds,
    EmbeddedBy,
    PopupFor,
    ParentWindowOf,
    DescribedBy,
    DescriptionFor,
    NodeParentOf,
    Details,
    DetailsFor,
    ErrorMessage,
    ErrorFor,
}

const RELATION_NICKS: [(&str, AccessibleRelationType); 20] = [
    ("controlled-by", AccessibleRelationType::ControlledBy),
    ("controller-for", AccessibleRelationType::ControllerFor),
    ("label-for", AccessibleRelationType::LabelFor),
    ("labelled-by", AccessibleRelationType::LabelledBy),
    ("member-of", AccessibleRelationType::MemberOf),
    ("node-child-of", AccessibleRelationType::NodeChildOf),
    ("flows-to", AccessibleRelationType::FlowsTo),
    ("flows-from", AccessibleRelationType::FlowsFrom),
    ("subwindow-of", AccessibleRelationType::SubwindowOf),
    ("embeds", AccessibleRelationType::Embeds),
    ("embedded-by", AccessibleRelationType::EmbeddedBy),
    ("popup-for", AccessibleRelationType::PopupFor),
    ("parent-window-of", AccessibleRelationType::ParentWindowOf),
    ("described-by", AccessibleRelationType::DescribedBy),
    ("description-for", AccessibleRelationType::DescriptionFor),
    ("node-parent-of", AccessibleRelationType::NodeParentOf),
    ("details", AccessibleRelationType::Details),
    ("details-for", AccessibleRelationType::DetailsFor),
    ("error-message", AccessibleRelationType::ErrorMessage),
    ("error-for", AccessibleRelationType::ErrorFor),
];

impl AccessibleRelationType {
    /// atk_relation_type_for_name: the nick, as GtkBuilder accessibility elements spell it.
    pub fn for_name(name: &str) -> Option<Self> {
        RELATION_NICKS
            .iter()
            .find(|(nick, _)| *nick == name)
            .map(|(_, kind)| *kind)
    }

    pub fn name(self) -> &'static str {
        RELATION_NICKS
            .iter()
            .find(|(_, kind)| *kind == self)
            .map_or("", |(nick, _)| nick)
    }
}

// Association with the widget is weak; class hooks see the old association unset before the
// new one is set. Parents are weak too, so retained child handles cannot form cycles.
#[derive(Clone)]
pub struct Accessible(Rc<AccessibleInner>);

#[derive(Clone)]
pub struct WeakAccessible(Weak<AccessibleInner>);

impl WeakAccessible {
    pub fn upgrade(&self) -> Option<Accessible> {
        self.0.upgrade().map(Accessible)
    }
}

impl Default for Accessible {
    fn default() -> Self {
        Self::with_class(Rc::new(DefaultAccessibleClass))
    }
}

impl Accessible {
    pub fn with_class(class: Rc<dyn AccessibleClass>) -> Self {
        Self(Rc::new(AccessibleInner {
            type_: RefCell::new(None),
            widget: RefCell::new(None),
            class,
            defunct: Cell::new(true),
            role: Cell::new(AccessibleRole::INVALID),
            role_changed: Signal::new(),
            name: RefCell::new(None),
            name_changed: Signal::new(),
            widget_changed: Signal::new(),
            state_changed: Signal::new(),
            selection_changed: Signal::new(),
            selected_changed: Signal::new(),
            active_descendant_changed: Signal::new(),
            children_changed: Signal::new(),
            parent: RefCell::new(WeakAccessible(Weak::new())),
            parent_changed: Signal::new(),
            container_parent: RefCell::new(Weak::new()),
            description: RefCell::new(None),
            relations: RefCell::new(Vec::new()),
            action_descriptions: RefCell::new(Vec::new()),
        }))
    }

    fn class(&self) -> Rc<dyn AccessibleClass> {
        self.0.class.clone()
    }

    pub fn downgrade(&self) -> WeakAccessible {
        WeakAccessible(Rc::downgrade(&self.0))
    }

    pub fn get_parent(&self) -> Option<Accessible> {
        self.0.parent.borrow().upgrade()
    }

    /// Refuses a parent that is this object or one of its descendants.
    pub fn set_parent(&self, parent: Option<&Accessible>) -> Result<(), CellAccessibleError> {
        self.set_parent_with_container(parent, Weak::new())
    }

    fn set_parent_with_container(
        &self,
        parent: Option<&Accessible>,
        container: Weak<ContainerCellInner>,
    ) -> Result<(), CellAccessibleError> {
        let mut ancestor = parent.cloned();
        while let Some(current) = ancestor {
            if self.same_object(&current) {
                return Err(CellAccessibleError::InvalidCell);
            }
            ancestor = current.get_parent();
        }
        let previous = self.get_parent();
        self.0
            .parent
            .replace(parent.map_or_else(|| WeakAccessible(Weak::new()), Accessible::downgrade));
        self.0.container_parent.replace(container);
        self.0.parent_changed.emit(&AccessibleParentChange {
            previous,
            current: parent.cloned(),
        });
        Ok(())
    }

    /// Clears the parent only while it is still the expected one.
    pub(crate) fn retire_parent(&self, expected: &Accessible) -> Result<(), CellAccessibleError> {
        if self
            .get_parent()
            .is_some_and(|parent| parent.same_object(expected))
        {
            self.set_parent(None)?;
        }
        Ok(())
    }

    pub fn connect_parent_changed(
        &self,
        callback: impl Fn(&AccessibleParentChange) + 'static,
    ) -> HandlerId {
        self.0.parent_changed.connect(callback)
    }

    pub fn disconnect_parent_changed(&self, handler: HandlerId) -> bool {
        self.0.parent_changed.disconnect(handler)
    }

    pub fn accessible_type(&self) -> Option<AccessibleType> {
        self.0.type_.borrow().clone()
    }

    pub fn get_role(&self) -> AccessibleRole {
        self.0.role.get()
    }

    /// The class name, falling back to the explicit name when the class fails.
    pub fn get_name(&self) -> Option<String> {
        self.class()
            .get_name(self)
            .unwrap_or_else(|_| self.explicit_name())
    }

    pub fn explicit_name(&self) -> Option<String> {
        self.0.name.borrow().clone()
    }

    pub(crate) fn notify_name_changed(&self) {
        let name = self.get_name();
        self.0.name_changed.emit(&name);
    }

    pub fn set_name(&self, name: Option<&str>) {
        let name = name.map(str::to_owned);
        if *self.0.name.borrow() == name {
            return;
        }
        self.0.name.replace(name);
        self.notify_name_changed();
    }

    pub fn connect_name_changed(&self, callback: impl Fn(&Option<String>) + 'static) -> HandlerId {
        self.0.name_changed.connect(callback)
    }

    pub fn disconnect_name_changed(&self, handler: HandlerId) -> bool {
        self.0.name_changed.disconnect(handler)
    }

    pub fn get_description(&self) -> Option<String> {
        self.0.description.borrow().clone()
    }

    pub fn set_description(&self, description: Option<&str>) {
        self.0.description.replace(description.map(str::to_owned));
    }

    /// atk_object_add_relationship: false when the same relation to the target already exists.
    /// Targets are held weakly, so relations never keep another accessible alive.
    pub fn add_relationship(&self, kind: AccessibleRelationType, target: &Accessible) -> bool {
        let mut relations = self.0.relations.borrow_mut();
        let known = relations.iter().any(|(existing, weak)| {
            *existing == kind
                && weak
                    .upgrade()
                    .is_some_and(|other| other.same_object(target))
        });
        if !known {
            relations.push((kind, target.downgrade()));
        }
        !known
    }

    /// The live targets of one relation kind, in the order they were added.
    pub fn relation_targets(&self, kind: AccessibleRelationType) -> Vec<Accessible> {
        self.0
            .relations
            .borrow()
            .iter()
            .filter(|(existing, _)| *existing == kind)
            .filter_map(|(_, target)| target.upgrade())
            .collect()
    }

    /// atk_action_set_description by action name; a later description replaces an earlier one.
    pub fn set_action_description(&self, action: &str, description: &str) {
        let mut descriptions = self.0.action_descriptions.borrow_mut();
        match descriptions.iter_mut().find(|(name, _)| name == action) {
            Some(entry) => entry.1 = description.to_owned(),
            None => descriptions.push((action.to_owned(), description.to_owned())),
        }
    }

    pub fn action_description(&self, action: &str) -> Option<String> {
        self.0
            .action_descriptions
            .borrow()
            .iter()
            .find(|(name, _)| name == action)
            .map(|(_, description)| description.clone())
    }

    pub fn set_role(&self, role: AccessibleRole) {
        if self.0.role.replace(role) != role {
            self.0.role_changed.emit(&role);
        }
    }

    /// GtkWidgetAccessible's initialize, which every widget accessible chains to, starts a role
    /// no type chose at ATK_ROLE_UNKNOWN (without a role notification), then the class runs.
    pub fn initialize(&self, widget: &WidgetState) -> Result<(), CellAccessibleError> {
        if self.0.role.get() == AccessibleRole::INVALID {
            self.0.role.set(AccessibleRole::UNKNOWN);
        }
        self.class().initialize(self, widget)
    }

    pub fn same_object(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }

    pub fn connect_role_changed(&self, callback: impl Fn(&AccessibleRole) + 'static) -> HandlerId {
        self.0.role_changed.connect(callback)
    }

    pub fn connect_selection_changed(&self, callback: impl Fn(&Accessible) + 'static) -> HandlerId {
        self.0.selection_changed.connect(callback)
    }

    pub fn notify_selection_changed(&self) {
        self.0.selection_changed.emit(self);
    }

    pub fn ref_child(&self, index: i32) -> Result<Option<Accessible>, CellAccessibleError> {
        self.class().ref_child(self, index)
    }

    pub fn n_children(&self) -> Result<usize, CellAccessibleError> {
        self.class().n_children(self)
    }

    pub fn connect_children_changed(
        &self,
        callback: impl Fn(&AccessibleChildChange) + 'static,
    ) -> HandlerId {
        self.0.children_changed.connect(callback)
    }

    pub fn disconnect_children_changed(&self, handler: HandlerId) -> bool {
        self.0.children_changed.disconnect(handler)
    }

    pub fn container_child_added(
        &self,
        container: &Container,
        child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        self.class().container_child_added(self, container, child)
    }

    pub fn container_child_removed(
        &self,
        container: &Container,
        child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        self.class().container_child_removed(self, container, child)
    }

    // GTK notifies the parent property here without assigning a new parent.
    fn notify_parent_property(&self) {
        let parent = self.get_parent();
        self.0.parent_changed.emit(&AccessibleParentChange {
            previous: parent.clone(),
            current: parent,
        });
    }

    /// GTK's explicit child replacement: notify the child's accessible-parent, then emit
    /// children-changed for this object at index.
    pub(crate) fn emit_child_change(
        &self,
        child: &Accessible,
        index: i32,
        kind: AccessibleChildChangeKind,
    ) {
        child.notify_parent_property();
        self.notify_child_change(child, index, kind);
    }

    fn notify_child_change(&self, child: &Accessible, index: i32, kind: AccessibleChildChangeKind) {
        self.0.children_changed.emit(&AccessibleChildChange {
            accessible: self.clone(),
            child: child.clone(),
            index,
            kind,
        });
    }

    pub fn is_selected(&self) -> Result<bool, CellAccessibleError> {
        self.class().is_selected(self)
    }

    pub fn connect_selected_changed(
        &self,
        callback: impl Fn(&AccessibleSelectedChange) + 'static,
    ) -> HandlerId {
        self.0.selected_changed.connect(callback)
    }

    pub fn notify_selected(&self, selected: bool) {
        self.0.selected_changed.emit(&AccessibleSelectedChange {
            accessible: self.clone(),
            selected,
        });
    }

    pub fn connect_active_descendant_changed(
        &self,
        callback: impl Fn(&AccessibleActiveDescendantChange) + 'static,
    ) -> HandlerId {
        self.0.active_descendant_changed.connect(callback)
    }

    pub fn notify_active_descendant(&self, descendant: Option<&Accessible>) {
        self.0
            .active_descendant_changed
            .emit(&AccessibleActiveDescendantChange {
                accessible: self.clone(),
                descendant: descendant.cloned(),
            });
    }

    pub fn get_widget(&self) -> Option<WidgetState> {
        self.0
            .widget
            .borrow()
            .as_ref()
            .and_then(|binding| binding.widget.upgrade())
    }

    /// Runs widget_unset for an old widget, binds the new one, runs widget_set and then emits
    /// widget-changed. Rebinding the same widget does nothing.
    pub fn set_widget(&self, widget: Option<&WidgetState>) -> Result<(), CellAccessibleError> {
        let previous = self.get_widget();
        let same = match (&previous, widget) {
            (None, None) => true,
            (Some(old), Some(new)) => old.shares_state_with(new),
            _ => false,
        };
        if same {
            return Ok(());
        }
        if previous.is_some() {
            self.class().widget_unset(self)?;
        }
        let binding = widget.map(|widget| AccessibleWidgetBinding {
            widget: widget.downgrade(),
            destroyed: None,
        });
        self.0.widget.replace(binding);
        if widget.is_some() {
            self.class().widget_set(self)?;
        }
        self.0.widget_changed.emit(&AccessibleWidgetChange {
            previous,
            current: widget.cloned(),
        });
        Ok(())
    }

    pub fn connect_widget_destroyed(&self) -> Result<(), CellAccessibleError> {
        self.class().connect_widget_destroyed(self)
    }

    /// Unbinds the widget when it is destroyed while still associated; installs once per binding.
    pub fn connect_widget_destroyed_default(&self) {
        let Some(widget) = self.get_widget() else {
            return;
        };
        if self
            .0
            .widget
            .borrow()
            .as_ref()
            .is_some_and(|binding| binding.destroyed.is_some())
        {
            return;
        }
        let weak = Rc::downgrade(&self.0);
        let watched = widget.downgrade();
        let handler = widget.connect_retained_changed(move |change| {
            if !matches!(change, WidgetChange::Destroyed) {
                return;
            }
            let (Some(inner), Some(widget)) = (weak.upgrade(), watched.upgrade()) else {
                return;
            };
            let accessible = Accessible(inner);
            if accessible
                .get_widget()
                .is_some_and(|current| current.shares_state_with(&widget))
            {
                let _ = accessible.set_widget(None);
            }
        });
        if let Some(binding) = self.0.widget.borrow_mut().as_mut() {
            binding.destroyed = Some(handler);
        }
    }

    pub fn is_defunct(&self) -> bool {
        self.get_widget().is_none() || self.0.defunct.get()
    }

    pub fn notify_defunct(&self, defunct: bool) {
        self.0.defunct.set(defunct);
        self.0.state_changed.emit(&defunct);
    }

    pub fn connect_widget_changed(
        &self,
        callback: impl Fn(&AccessibleWidgetChange) + 'static,
    ) -> HandlerId {
        self.0.widget_changed.connect(callback)
    }

    pub fn connect_defunct_changed(&self, callback: impl Fn(&bool) + 'static) -> HandlerId {
        self.0.state_changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.widget_changed.disconnect(handler)
            || self.0.state_changed.disconnect(handler)
            || self.0.role_changed.disconnect(handler)
            || self.0.selection_changed.disconnect(handler)
            || self.0.selected_changed.disconnect(handler)
            || self.0.active_descendant_changed.disconnect(handler)
            || self.0.children_changed.disconnect(handler)
    }
}

// The cache keeps weak widgets for the previous child index of removed children; live
// enumeration always comes from the canonical Container.
struct ContainerAccessibleClass {
    children: RefCell<Vec<WeakWidgetState>>,
}

impl ContainerAccessibleClass {
    fn source(accessible: &Accessible) -> Result<Option<Container>, CellAccessibleError> {
        let Some(widget) = accessible.get_widget() else {
            return Ok(None);
        };
        widget
            .tagged_container()
            .map(Some)
            .ok_or(CellAccessibleError::InvalidCell)
    }

    fn children(container: &Container) -> Result<Vec<OwnedWidget>, CellAccessibleError> {
        container
            .children()
            .map_err(|error| CellAccessibleError::Container(Box::new(error)))
    }

    fn remember(&self, children: &[OwnedWidget]) {
        let weak = children
            .iter()
            .map(|child| child.widget_state().downgrade())
            .collect();
        self.children.replace(weak);
    }

    // Removal never constructs a child accessible; children without one are not announced.
    fn mutate(
        &self,
        accessible: &Accessible,
        container: &Container,
        child: &OwnedWidget,
        added: bool,
    ) -> Result<(), CellAccessibleError> {
        let actual = Self::source(accessible)?;
        if actual.is_none_or(|actual| !actual.widget().shares_state_with(&container.widget())) {
            return Err(CellAccessibleError::InvalidCell);
        }
        let widget = child.widget_state();
        let child_accessible = if added {
            Some(widget.get_accessible().map_err(widget_error)?)
        } else {
            widget.peek_accessible()
        };
        let Some(child_accessible) = child_accessible else {
            return Ok(());
        };
        let previous = self.children.borrow().iter().position(|known| {
            known
                .upgrade()
                .is_some_and(|known| known.shares_state_with(&widget))
        });
        let children = Self::children(container)?;
        let index = if added {
            children
                .iter()
                .position(|candidate| candidate.widget_state().shares_state_with(&widget))
        } else {
            previous
        };
        self.remember(&children);
        if added || index.is_some() {
            let index = index.map_or(ACCESSIBLE_CHILD_NOT_FOUND, |index| {
                i32::try_from(index).unwrap_or(i32::MAX)
            });
            let kind = if added {
                AccessibleChildChangeKind::Added
            } else {
                AccessibleChildChangeKind::Removed
            };
            child_accessible.notify_parent_property();
            accessible.notify_child_change(&child_accessible, index, kind);
        }
        Ok(())
    }
}

impl AccessibleClass for ContainerAccessibleClass {
    fn initialize(
        &self,
        accessible: &Accessible,
        widget: &WidgetState,
    ) -> Result<(), CellAccessibleError> {
        let container = widget
            .tagged_container()
            .ok_or(CellAccessibleError::InvalidCell)?;
        self.remember(&Self::children(&container)?);
        accessible.0.role.set(AccessibleRole::PANEL);
        Ok(())
    }

    fn n_children(&self, accessible: &Accessible) -> Result<usize, CellAccessibleError> {
        match Self::source(accessible)? {
            Some(container) => Ok(Self::children(&container)?.len()),
            None => Ok(0),
        }
    }

    fn ref_child(
        &self,
        accessible: &Accessible,
        index: i32,
    ) -> Result<Option<Accessible>, CellAccessibleError> {
        let Some(container) = Self::source(accessible)? else {
            return Ok(None);
        };
        let children = Self::children(&container)?;
        let child = usize::try_from(index)
            .ok()
            .and_then(|index| children.get(index));
        child
            .map(|child| child.widget_state().get_accessible())
            .transpose()
            .map_err(widget_error)
    }

    fn container_child_added(
        &self,
        accessible: &Accessible,
        container: &Container,
        child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        self.mutate(accessible, container, child, true)
    }

    fn container_child_removed(
        &self,
        accessible: &Accessible,
        container: &Container,
        child: &OwnedWidget,
    ) -> Result<(), CellAccessibleError> {
        self.mutate(accessible, container, child, false)
    }
}

#[derive(Clone)]
pub struct ContainerAccessible(Accessible);

impl Default for ContainerAccessible {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainerAccessible {
    pub fn new() -> Self {
        Self(Accessible::with_class(Rc::new(ContainerAccessibleClass {
            children: RefCell::new(Vec::new()),
        })))
    }

    pub fn accessible(&self) -> Accessible {
        self.0.clone()
    }

    pub fn derive_type(parent: &AccessibleType) -> AccessibleType {
        parent.derive(|| Ok(Self::new().accessible()))
    }
}

#[derive(Clone)]
pub struct RendererCellAccessible {
    renderer: CellRenderer,
    accessible: Accessible,
}

impl RendererCellAccessible {
    pub fn new(renderer: &CellRenderer) -> Self {
        let accessible = Accessible::default();
        accessible.set_role(AccessibleRole::TABLE_CELL);
        Self {
            renderer: renderer.clone(),
            accessible,
        }
    }

    pub fn renderer(&self) -> CellRenderer {
        self.renderer.clone()
    }

    pub fn accessible(&self) -> Accessible {
        self.accessible.clone()
    }
}

#[derive(Clone)]
pub enum CellAccessibleNode {
    Cell(CellAccessible),
    Container(ContainerCellAccessible),
}

impl From<CellAccessible> for CellAccessibleNode {
    fn from(cell: CellAccessible) -> Self {
        Self::Cell(cell)
    }
}

impl From<ContainerCellAccessible> for CellAccessibleNode {
    fn from(cell: ContainerCellAccessible) -> Self {
        Self::Container(cell)
    }
}

#[derive(Clone)]
pub struct CellAccessibleParentChange {
    pub child: CellAccessibleNode,
    pub previous: Option<ContainerCellAccessible>,
    pub current: Option<ContainerCellAccessible>,
}

impl CellAccessibleNode {
    pub fn id(&self) -> CellAccessibleId {
        match self {
            Self::Cell(cell) => cell.id(),
            Self::Container(cell) => cell.0.id,
        }
    }

    pub fn accessible(&self) -> Accessible {
        match self {
            Self::Cell(cell) => cell.accessible(),
            Self::Container(cell) => cell.accessible(),
        }
    }

    fn parent_signal(&self) -> &Signal<CellAccessibleParentChange> {
        match self {
            Self::Cell(cell) => &cell.0.parent_changed,
            Self::Container(cell) => &cell.0.parent_changed,
        }
    }

    /// The container cell that is also the accessible parent, if any.
    pub fn parent(&self) -> Option<ContainerCellAccessible> {
        let accessible = self.accessible();
        let container = accessible.0.container_parent.borrow().upgrade()?;
        let container = ContainerCellAccessible(container);
        accessible
            .get_parent()
            .filter(|parent| parent.same_object(&container.accessible()))?;
        Some(container)
    }

    pub fn index_in_parent(&self) -> Option<usize> {
        let parent = self.parent()?;
        let index = parent
            .0
            .children
            .borrow()
            .iter()
            .position(|child| child.id() == self.id());
        index
    }

    pub fn update_cache(&self, emit_signal: bool) -> Result<(), CellAccessibleError> {
        match self {
            Self::Cell(cell) => cell.update_cache(emit_signal),
            Self::Container(cell) => cell.update_cache(emit_signal),
        }
    }

    pub fn connect_parent_changed(
        &self,
        callback: impl Fn(&CellAccessibleParentChange) + 'static,
    ) -> HandlerId {
        self.parent_signal().connect(callback)
    }

    pub fn disconnect_parent_changed(&self, handler: HandlerId) -> bool {
        self.parent_signal().disconnect(handler)
    }

    fn set_parent(
        &self,
        parent: Option<&ContainerCellAccessible>,
    ) -> Result<(), CellAccessibleError> {
        let previous = self.parent();
        let parent_accessible = parent.map(ContainerCellAccessible::accessible);
        let container = parent.map_or_else(Weak::new, |parent| Rc::downgrade(&parent.0));
        self.accessible()
            .set_parent_with_container(parent_accessible.as_ref(), container)?;
        self.parent_signal().emit(&CellAccessibleParentChange {
            child: self.clone(),
            previous,
            current: parent.cloned(),
        });
        Ok(())
    }
}

#[derive(Clone)]
struct CellRowInfo {
    parent: OwnerId,
    model: ColumnModel,
    iter: ColumnIter,
    column: TreeViewColumn,
}

struct ContainerCellInner {
    id: CellAccessibleId,
    weak_self: Weak<ContainerCellInner>,
    accessible: Accessible,
    parent_changed: Signal<CellAccessibleParentChange>,
    children: RefCell<Vec<CellAccessibleNode>>,
    row_info: RefCell<Option<CellRowInfo>>,
}

impl Drop for ContainerCellInner {
    fn drop(&mut self) {
        for child in std::mem::take(self.children.get_mut()) {
            let accessible = child.accessible();
            let belongs = Weak::ptr_eq(&accessible.0.container_parent.borrow(), &self.weak_self);
            if belongs {
                let _ = child.set_parent(None);
            }
        }
    }
}

// Propagates widget association changes to the container cell's children.
struct ContainerCellClass(RefCell<Weak<ContainerCellInner>>);

impl ContainerCellClass {
    fn propagate(&self, accessible: &Accessible, defunct: bool) -> Result<(), CellAccessibleError> {
        let owner = self.0.borrow().upgrade();
        if let Some(inner) = owner {
            let widget = accessible.get_widget();
            let children = inner.children.borrow().clone();
            for child in children {
                child.accessible().set_widget(widget.as_ref())?;
            }
        }
        accessible.notify_defunct(defunct);
        Ok(())
    }
}

impl AccessibleClass for ContainerCellClass {
    fn widget_set(&self, accessible: &Accessible) -> Result<(), CellAccessibleError> {
        self.propagate(accessible, false)
    }

    fn widget_unset(&self, accessible: &Accessible) -> Result<(), CellAccessibleError> {
        self.propagate(accessible, true)
    }
}

// Child entries own cell bodies and allow duplicates; parent links are weak and ancestor
// cycles are refused.
#[derive(Clone)]
pub struct ContainerCellAccessible(Rc<ContainerCellInner>);

impl Default for ContainerCellAccessible {
    fn default() -> Self {
        Self::new()
    }
}

impl ContainerCellAccessible {
    pub fn new() -> Self {
        let class = Rc::new(ContainerCellClass(RefCell::new(Weak::new())));
        let accessible = Accessible::with_class(class.clone());
        accessible.0.role.set(AccessibleRole::TABLE_CELL);
        let inner = Rc::new_cyclic(|weak| ContainerCellInner {
            id: CellAccessibleId(OwnerId::new()),
            weak_self: weak.clone(),
            accessible,
            parent_changed: Signal::new(),
            children: RefCell::new(Vec::new()),
            row_info: RefCell::new(None),
        });
        class.0.replace(Rc::downgrade(&inner));
        Self(inner)
    }

    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn as_node(&self) -> CellAccessibleNode {
        CellAccessibleNode::Container(self.clone())
    }

    pub fn n_children(&self) -> usize {
        self.0.children.borrow().len()
    }

    pub fn ref_child(&self, index: i32) -> Option<CellAccessibleNode> {
        let index = usize::try_from(index).ok()?;
        self.0.children.borrow().get(index).cloned()
    }

    pub fn get_children(&self) -> Vec<CellAccessibleNode> {
        self.0.children.borrow().clone()
    }

    fn reject_cycle(&self, child: &CellAccessibleNode) -> Result<(), CellAccessibleError> {
        let mut pending = vec![child.clone()];
        while let Some(child) = pending.pop() {
            if child.id() == self.0.id {
                return Err(CellAccessibleError::InvalidCell);
            }
            if let CellAccessibleNode::Container(container) = child {
                pending.extend(container.0.children.borrow().iter().cloned());
            }
        }
        Ok(())
    }

    /// Appends the child and makes this container its parent.
    pub fn add_child(&self, child: &CellAccessibleNode) -> Result<(), CellAccessibleError> {
        self.reject_cycle(child)?;
        self.0.children.borrow_mut().push(child.clone());
        child.set_parent(Some(self))
    }

    /// Clears the child's parent, then removes its first entry.
    pub fn remove_child(&self, child: &CellAccessibleNode) -> Result<(), CellAccessibleError> {
        let present = self
            .0
            .children
            .borrow()
            .iter()
            .any(|entry| entry.id() == child.id());
        if !present {
            return Err(CellAccessibleError::InvalidCell);
        }
        child.set_parent(None)?;
        let removed = {
            let mut children = self.0.children.borrow_mut();
            let index = children.iter().position(|entry| entry.id() == child.id());
            index.map(|index| children.remove(index))
        };
        drop(removed);
        Ok(())
    }

    pub fn update_cache(&self, emit_signal: bool) -> Result<(), CellAccessibleError> {
        let children = self.0.children.borrow().clone();
        for child in children {
            child.update_cache(emit_signal)?;
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotebookPageAccessibleState {
    pub selectable: bool,
    pub selected: bool,
    pub visible: bool,
    pub enabled: bool,
    pub showing: bool,
    pub defunct: bool,
}

struct NotebookPageAccessibleInner {
    accessible: Accessible,
    notebook: RefCell<Option<crate::notebook::WeakNotebook>>,
    notebook_accessible: RefCell<Option<WeakAccessible>>,
    page: crate::notebook::NotebookPageId,
    child: RefCell<Option<WeakWidgetState>>,
    child_accessible: RefCell<Option<WeakAccessible>>,
    hook: Cell<Option<HandlerId>>,
    invalidated: Cell<bool>,
    name: RefCell<Option<String>>,
    name_changed: Signal<()>,
    visible_data_changed: Signal<()>,
}

impl Drop for NotebookPageAccessibleInner {
    fn drop(&mut self) {
        invalidate_notebook_page(self);
    }
}

/// The page-tab accessible between a notebook's accessible and its page child's accessible.
/// Destroying the notebook or invalidate detaches both links.
#[derive(Clone)]
pub struct NotebookPageAccessible(Rc<NotebookPageAccessibleInner>);

impl NotebookPageAccessible {
    pub fn new(
        notebook: &crate::notebook::Notebook,
        page: crate::notebook::NotebookPageId,
    ) -> Result<Self, CellAccessibleError> {
        let child = notebook
            .snapshot()
            .pages
            .iter()
            .find(|entry| entry.id == page)
            .map(|entry| entry.content.widget.clone())
            .ok_or(CellAccessibleError::InvalidCell)?;
        let parent_accessible = notebook.widget().get_accessible().map_err(source)?;
        let child_accessible = child.get_accessible().map_err(source)?;
        let accessible = Accessible::default();
        accessible.0.role.set(AccessibleRole::PAGE_TAB);
        accessible.0.defunct.set(false);
        let owner = Self(Rc::new(NotebookPageAccessibleInner {
            accessible,
            notebook: RefCell::new(Some(notebook.downgrade())),
            notebook_accessible: RefCell::new(Some(parent_accessible.downgrade())),
            page,
            child: RefCell::new(Some(child.downgrade())),
            child_accessible: RefCell::new(Some(child_accessible.downgrade())),
            hook: Cell::new(None),
            invalidated: Cell::new(false),
            name: RefCell::new(None),
            name_changed: Signal::new(),
            visible_data_changed: Signal::new(),
        }));
        child_accessible.set_parent(Some(&owner.0.accessible))?;
        owner.0.accessible.set_parent(Some(&parent_accessible))?;
        let weak = Rc::downgrade(&owner.0);
        let hook = notebook.connect_changed(move |change| {
            use crate::notebook::NotebookChangeKind as Kind;
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let owner = NotebookPageAccessible(inner);
            // A page accessible made by hand outlives its page's removal (GTK invalidates only
            // the ones its notebook accessible tracks).
            match change.kind {
                Kind::Destroyed => owner.invalidate(),
                Kind::TabLabel(id) if id == owner.0.page => owner.notify_tab_label(),
                _ => {}
            }
        });
        owner.0.hook.set(Some(hook));
        Ok(owner)
    }

    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn get_parent(&self) -> Option<Accessible> {
        self.0.notebook_accessible.borrow().as_ref()?.upgrade()
    }

    pub const fn n_children(&self) -> usize {
        1
    }

    pub fn ref_child(&self, index: i32) -> Result<Option<Accessible>, CellAccessibleError> {
        let child = self
            .0
            .child
            .borrow()
            .as_ref()
            .and_then(WeakWidgetState::upgrade);
        match child {
            Some(child) if index == 0 => child.get_accessible().map(Some).map_err(source),
            _ => Ok(None),
        }
    }

    pub fn index_in_parent(&self) -> Option<usize> {
        self.notebook()?.page_num(self.0.page).ok()
    }

    fn notebook(&self) -> Option<crate::notebook::Notebook> {
        self.0.notebook.borrow().as_ref()?.upgrade()
    }

    // The first Label in a depth-first walk of the tab label, when tabs are shown.
    fn label(&self) -> Result<Option<crate::widget::Label>, CellAccessibleError> {
        let notebook = self.notebook().ok_or(CellAccessibleError::ParentDropped)?;
        if !notebook.show_tabs() {
            return Ok(None);
        }
        let Some(root) = notebook.get_tab_label(self.0.page).map_err(source)? else {
            return Ok(None);
        };
        let mut pending = vec![root];
        while let Some(object) = pending.pop() {
            if let Some(label) = object.downcast_ref::<crate::widget::Label>() {
                return Ok(Some(label.clone()));
            }
            let children = object.children().map_err(source)?;
            pending.extend(children.into_iter().rev());
        }
        Ok(None)
    }

    /// The explicit name, else the tab label text while valid.
    pub fn get_name(&self) -> Result<Option<String>, CellAccessibleError> {
        if let Some(name) = self.0.name.borrow().clone() {
            return Ok(Some(name));
        }
        if self.0.invalidated.get() {
            return Ok(None);
        }
        Ok(self.label()?.map(|label| label.text()))
    }

    pub fn set_name(&self, name: Option<&str>) {
        self.0.name.replace(name.map(str::to_owned));
        self.0.name_changed.emit(&());
    }

    // A new tab label renames automatically named pages and changes visible data.
    fn notify_tab_label(&self) {
        if self.0.invalidated.get() {
            return;
        }
        if self.0.name.borrow().is_none() {
            self.0.name_changed.emit(&());
        }
        if !self.0.invalidated.get() {
            self.0.visible_data_changed.emit(&());
        }
    }

    /// GTK's set: SELECTABLE, SELECTED for the current page, then the tab label's (else the
    /// child's) visible/enabled/showing bits; invalidated pages keep SELECTABLE only.
    pub fn state(&self) -> Result<NotebookPageAccessibleState, CellAccessibleError> {
        let mut state = NotebookPageAccessibleState {
            selectable: true,
            selected: false,
            visible: false,
            enabled: false,
            showing: false,
            defunct: false,
        };
        if self.0.invalidated.get() {
            return Ok(state);
        }
        let notebook = self.notebook().ok_or(CellAccessibleError::ParentDropped)?;
        let snapshot = notebook.snapshot();
        let listed = snapshot.pages.iter().any(|page| page.id == self.0.page);
        state.selected = listed && snapshot.current == Some(self.0.page);
        let label = if listed { self.label()? } else { None };
        let child = self
            .0
            .child
            .borrow()
            .as_ref()
            .and_then(WeakWidgetState::upgrade);
        let widget = match (&label, &child) {
            (Some(label), _) => label.widget(),
            (None, Some(child)) => child,
            (None, None) => return Ok(state),
        };
        if widget.is_visible() {
            state.visible = true;
            state.enabled = widget.is_sensitive();
            state.showing = widget.get_mapped();
        }
        Ok(state)
    }

    pub fn connect_name_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.name_changed.connect(callback)
    }

    pub fn connect_visible_data_changed(&self, callback: impl Fn(&()) + 'static) -> HandlerId {
        self.0.visible_data_changed.connect(callback)
    }

    pub fn disconnect(&self, handler: HandlerId) -> bool {
        self.0.name_changed.disconnect(handler) || self.0.visible_data_changed.disconnect(handler)
    }

    pub fn invalidate(&self) {
        invalidate_notebook_page(&self.0);
    }
}

// Marks the page defunct, unlinks it from the notebook accessible and releases its child when
// the child's parent is still this page. Runs once; reentrant calls return immediately.
fn invalidate_notebook_page(inner: &NotebookPageAccessibleInner) {
    if inner.invalidated.replace(true) {
        return;
    }
    if let Some(handler) = inner.hook.take() {
        let notebook = inner
            .notebook
            .borrow()
            .as_ref()
            .and_then(|notebook| notebook.upgrade());
        if let Some(notebook) = notebook {
            notebook.disconnect_changed(handler);
        }
    }
    let child = inner
        .child_accessible
        .borrow()
        .as_ref()
        .and_then(WeakAccessible::upgrade);
    inner.accessible.notify_defunct(true);
    let _ = inner.accessible.set_parent(None);
    inner.notebook.take();
    inner.notebook_accessible.take();
    if let Some(child) = child {
        let _ = child.retire_parent(&inner.accessible);
    }
    inner.child.take();
    inner.child_accessible.take();
}

struct ToplevelWindowObserver {
    window: WeakWindow,
    widget: WeakWidgetState,
    handler: HandlerId,
}

impl Drop for ToplevelWindowObserver {
    fn drop(&mut self) {
        if let Some(widget) = self.widget.upgrade() {
            widget.disconnect_changed(self.handler);
        }
    }
}

struct ToplevelAccessibleInner {
    environment: crate::window_group::WindowEnvironment,
    registration: Cell<Option<HandlerId>>,
    accessible: Accessible,
    name: Rc<str>,
    windows: RefCell<Vec<ToplevelWindowObserver>>,
    children: RefCell<Vec<(OwnerId, WeakWindow)>>,
    changed: Signal<ToplevelAccessibleChildChange>,
}

impl Drop for ToplevelAccessibleInner {
    fn drop(&mut self) {
        if let Some(handler) = self.registration.take() {
            self.environment.disconnect_registered(handler);
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ToplevelAccessibleChildKind {
    Added,
    Removed,
}

#[derive(Clone)]
pub struct ToplevelAccessibleChildChange {
    pub kind: ToplevelAccessibleChildKind,
    pub index: usize,
    pub window: Window,
    pub accessible: Accessible,
}

// The application accessible: shown, eligible top-level windows of an environment are its
// children. Initial visible windows skip the later show-hook role filter.
#[derive(Clone)]
pub struct ToplevelAccessible(Rc<ToplevelAccessibleInner>);

impl ToplevelAccessible {
    pub fn new(
        environment: &crate::window_group::WindowEnvironment,
        program_name: &str,
    ) -> Result<Self, CellAccessibleError> {
        let accessible = Accessible::default();
        accessible.set_role(AccessibleRole::APPLICATION);
        accessible.notify_defunct(false);
        let result = Self(Rc::new(ToplevelAccessibleInner {
            environment: environment.clone(),
            registration: Cell::new(None),
            accessible,
            name: Rc::from(program_name),
            windows: RefCell::new(Vec::new()),
            children: RefCell::new(Vec::new()),
            changed: Signal::new(),
        }));
        let weak = Rc::downgrade(&result.0);
        let handler = environment.connect_registered(move |window| {
            if let Some(inner) = weak.upgrade() {
                let _ = ToplevelAccessible(inner).watch(window, false);
            }
        });
        result.0.registration.set(Some(handler));
        for window in environment.list_toplevels() {
            result.watch(&window, true)?;
        }
        Ok(result)
    }

    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn get_name(&self) -> Rc<str> {
        self.0.name.clone()
    }

    pub fn get_children(&self) -> Vec<Window> {
        self.0
            .children
            .borrow()
            .iter()
            .filter_map(|(_, window)| window.upgrade())
            .filter(|window| !window.widget().is_destroyed())
            .collect()
    }

    pub fn n_children(&self) -> usize {
        self.get_children().len()
    }

    pub fn ref_child(&self, index: i32) -> Result<Option<Accessible>, CellAccessibleError> {
        let window = usize::try_from(index)
            .ok()
            .and_then(|index| self.get_children().get(index).cloned());
        let Some(window) = window else {
            return Ok(None);
        };
        window.widget().get_accessible().map(Some).map_err(source)
    }

    pub fn connect_children_changed(
        &self,
        callback: impl Fn(&ToplevelAccessibleChildChange) + 'static,
    ) -> HandlerId {
        self.0.changed.connect(callback)
    }

    pub fn disconnect_children_changed(&self, handler: HandlerId) -> bool {
        self.0.changed.disconnect(handler)
    }

    fn has_child(&self, window: &Window) -> bool {
        self.0
            .children
            .borrow()
            .iter()
            .any(|(id, _)| *id == window.owner_id())
    }

    // Observes show, hide and destroy of a newly known window; visible eligible windows join.
    fn watch(&self, window: &Window, initial: bool) -> Result<(), CellAccessibleError> {
        let known = self.0.windows.borrow().iter().any(|watch| {
            watch
                .window
                .upgrade()
                .is_some_and(|known| known.owner_id() == window.owner_id())
        });
        if known {
            return Ok(());
        }
        let expired: Vec<_> = {
            let mut windows = self.0.windows.borrow_mut();
            let (expired, live) = std::mem::take(&mut *windows)
                .into_iter()
                .partition(|watch| watch.window.upgrade().is_none());
            *windows = live;
            expired
        };
        drop(expired);
        let weak = Rc::downgrade(&self.0);
        let weak_window = window.downgrade();
        let handler = window
            .widget()
            .connect_changed(move |change| {
                let (Some(inner), Some(window)) = (weak.upgrade(), weak_window.upgrade()) else {
                    return;
                };
                let owner = ToplevelAccessible(inner);
                let _ = match change {
                    WidgetChange::Visible(change) if change.current => owner.show(&window),
                    WidgetChange::Visible(_) | WidgetChange::Destroyed => owner.remove(&window),
                    _ => Ok(()),
                };
            })
            .map_err(source)?;
        self.0.windows.borrow_mut().push(ToplevelWindowObserver {
            window: window.downgrade(),
            widget: window.widget().downgrade(),
            handler,
        });
        if window.widget().is_visible() && toplevel_window_eligible(window) {
            if initial {
                self.0
                    .children
                    .borrow_mut()
                    .push((window.owner_id(), window.downgrade()));
            } else {
                self.show(window)?;
            }
        }
        Ok(())
    }

    // Tooltips and redundant objects never become application children.
    fn show(&self, window: &Window) -> Result<(), CellAccessibleError> {
        if !window.widget().is_visible()
            || !toplevel_window_eligible(window)
            || self.has_child(window)
        {
            return Ok(());
        }
        let accessible = window.widget().get_accessible().map_err(source)?;
        if matches!(
            accessible.get_role(),
            AccessibleRole::REDUNDANT_OBJECT | AccessibleRole::TOOL_TIP
        ) || self.has_child(window)
        {
            return Ok(());
        }
        let index = {
            let mut children = self.0.children.borrow_mut();
            children.retain(|(_, window)| window.upgrade().is_some());
            children.push((window.owner_id(), window.downgrade()));
            children.len() - 1
        };
        accessible.set_parent(Some(&self.0.accessible))?;
        self.0.changed.emit(&ToplevelAccessibleChildChange {
            kind: ToplevelAccessibleChildKind::Added,
            index,
            window: window.clone(),
            accessible,
        });
        Ok(())
    }

    fn remove(&self, window: &Window) -> Result<(), CellAccessibleError> {
        let index = {
            let mut children = self.0.children.borrow_mut();
            let Some(index) = children.iter().position(|(id, _)| *id == window.owner_id()) else {
                return Ok(());
            };
            children.remove(index);
            index
        };
        let accessible = window.widget().get_accessible().map_err(source)?;
        self.0.changed.emit(&ToplevelAccessibleChildChange {
            kind: ToplevelAccessibleChildKind::Removed,
            index,
            window: window.clone(),
            accessible: accessible.clone(),
        });
        if !self.has_child(window) {
            accessible.retire_parent(&self.0.accessible)?;
        }
        Ok(())
    }
}

// Plugs, embedded windows and menus attached to menu items or buttons are not application
// children, as in GTK's toplevel accessible.
fn toplevel_window_eligible(window: &Window) -> bool {
    let widget = window.widget();
    if widget.is_destroyed() || widget.has_container_parent() {
        return false;
    }
    let mut type_ = Some(widget.style_path_type());
    while let Some(current) = type_ {
        if current.name() == "GtkPlug" {
            return false;
        }
        type_ = current.parent();
    }
    let child = window
        .child()
        .and_then(|child| child.widget_state().owned_body());
    let Some(menu) = child
        .as_ref()
        .and_then(|child| child.downcast_ref::<crate::menu::Menu>())
    else {
        return true;
    };
    let Some(attached) = menu.get_attach_widget() else {
        return true;
    };
    let mut type_ = Some(attached.style_path_type());
    while let Some(current) = type_ {
        if matches!(current.name(), "GtkMenuItem" | "GtkButton") {
            return false;
        }
        type_ = current.parent();
    }
    true
}

// The selection adapter reads and edits the actual weakly associated FlowBox; its returned
// child accessibility objects are the same per-widget cache entries.
#[derive(Clone)]
pub struct FlowBoxAccessible {
    accessible: Accessible,
    flow: crate::flow_box::WeakFlowBox,
}

impl FlowBoxAccessible {
    pub fn new(flow: &crate::flow_box::FlowBox) -> Result<Self, CellAccessibleError> {
        let accessible = flow.widget().get_accessible().map_err(source)?;
        Ok(Self {
            accessible,
            flow: flow.downgrade(),
        })
    }

    pub fn accessible(&self) -> Accessible {
        self.accessible.clone()
    }

    // The FlowBox while it is alive and still this accessible's widget.
    fn current(&self) -> Option<crate::flow_box::FlowBox> {
        let flow = self.flow.upgrade()?;
        let bound = self
            .accessible
            .get_widget()
            .is_some_and(|widget| widget.shares_state_with(&flow.widget()));
        (bound && !flow.widget().is_destroyed()).then_some(flow)
    }

    pub fn selection_count(&self) -> usize {
        self.current()
            .map_or(0, |flow| flow.selected_children().len())
    }

    pub fn is_child_selected(&self, index: i32) -> bool {
        let Some(flow) = self.current() else {
            return false;
        };
        usize::try_from(index)
            .ok()
            .and_then(|index| flow.children().get(index).cloned())
            .is_some_and(|child| child.is_selected())
    }

    pub fn ref_selection(&self, index: i32) -> Result<Option<Accessible>, CellAccessibleError> {
        let Some(flow) = self.current() else {
            return Ok(None);
        };
        let child = usize::try_from(index)
            .ok()
            .and_then(|index| flow.selected_children().get(index).cloned());
        let Some(child) = child else {
            return Ok(None);
        };
        child.widget().get_accessible().map(Some).map_err(source)
    }

    // Returns false when the FlowBox or the indexed child is gone.
    fn mutate(&self, index: Option<i32>, selected: bool) -> Result<bool, CellAccessibleError> {
        let Some(flow) = self.current() else {
            return Ok(false);
        };
        let result = match index {
            Some(index) => {
                let child = usize::try_from(index)
                    .ok()
                    .and_then(|index| flow.children().get(index).cloned());
                let Some(child) = child else {
                    return Ok(false);
                };
                if selected {
                    flow.select_child(&child)
                } else {
                    flow.unselect_child(&child)
                }
            }
            None if selected => flow.select_all(),
            None => flow.unselect_all(),
        };
        result.map_err(source)?;
        Ok(true)
    }

    pub fn add_selection(&self, index: i32) -> Result<bool, CellAccessibleError> {
        self.mutate(Some(index), true)
    }

    pub fn remove_selection(&self, index: i32) -> Result<bool, CellAccessibleError> {
        self.mutate(Some(index), false)
    }

    pub fn clear_selection(&self) -> Result<bool, CellAccessibleError> {
        self.mutate(None, false)
    }

    pub fn select_all(&self) -> Result<bool, CellAccessibleError> {
        self.mutate(None, true)
    }
}

/// Bridge hooks that the AT-SPI bridge installs on the AtkPlug and AtkSocket classes: the plug
/// object id lookup and the socket embedding call. Without a bridge both stay unset.
pub type AccessiblePlugIdFunction = Rc<dyn Fn(&Accessible) -> Option<String>>;

pub type AccessibleSocketEmbedFunction = Rc<dyn Fn(&Accessible, &str)>;

struct PlugAccessibleInner {
    accessible: Accessible,
    atk_plug: Accessible,
    plug_id: RefCell<Option<AccessiblePlugIdFunction>>,
}

/// Window accessible of a Plug. Initialization creates its AtkPlug object whose child is this
/// accessible; get_id asks the bridge hook for that AtkPlug's id.
#[derive(Clone)]
pub struct PlugAccessible(Rc<PlugAccessibleInner>);

impl PlugAccessible {
    pub fn new(plug: &crate::xembed::Plug) -> Result<Self, CellAccessibleError> {
        let accessible = Accessible::default();
        accessible.set_role(AccessibleRole::PANEL);
        accessible.set_widget(Some(&plug.widget()))?;
        let atk_plug =
            Accessible::with_class(Rc::new(SingleChildAccessibleClass(accessible.downgrade())));
        atk_plug.set_role(AccessibleRole::FILLER);
        Ok(Self(Rc::new(PlugAccessibleInner {
            accessible,
            atk_plug,
            plug_id: RefCell::new(None),
        })))
    }

    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn atk_plug(&self) -> Accessible {
        self.0.atk_plug.clone()
    }

    pub fn set_plug_id_function(&self, function: Option<AccessiblePlugIdFunction>) {
        let retired = self.0.plug_id.replace(function);
        drop(retired);
    }

    /// The bridge id of the AtkPlug, or None when no bridge hook is installed.
    pub fn get_id(&self) -> Option<String> {
        let function = self.0.plug_id.borrow().clone();
        function.and_then(|function| function(&self.0.atk_plug))
    }
}

// The AtkPlug object reports its one child, the plug window accessible.
struct SingleChildAccessibleClass(WeakAccessible);

impl AccessibleClass for SingleChildAccessibleClass {
    fn n_children(&self, _accessible: &Accessible) -> Result<usize, CellAccessibleError> {
        Ok(usize::from(self.0.upgrade().is_some()))
    }

    fn ref_child(
        &self,
        _accessible: &Accessible,
        index: i32,
    ) -> Result<Option<Accessible>, CellAccessibleError> {
        Ok(self.0.upgrade().filter(|_| index == 0))
    }
}

struct SocketAccessibleInner {
    accessible: Accessible,
    atk_socket: Accessible,
    embed: RefCell<Option<AccessibleSocketEmbedFunction>>,
    embedded_plug_id: RefCell<Option<String>>,
}

/// Container accessible of a Socket. Its only child is an AtkSocket object; embedding a plug
/// id goes through the bridge hook and marks that socket occupied.
#[derive(Clone)]
pub struct SocketAccessible(Rc<SocketAccessibleInner>);

struct SocketAccessibleClass(Accessible);

impl AccessibleClass for SocketAccessibleClass {
    fn n_children(&self, _accessible: &Accessible) -> Result<usize, CellAccessibleError> {
        Ok(1)
    }

    fn ref_child(
        &self,
        _accessible: &Accessible,
        index: i32,
    ) -> Result<Option<Accessible>, CellAccessibleError> {
        Ok((index == 0).then(|| self.0.clone()))
    }
}

impl SocketAccessible {
    pub fn new(socket: &crate::xembed::Socket) -> Result<Self, CellAccessibleError> {
        let atk_socket = Accessible::default();
        atk_socket.set_role(AccessibleRole::FILLER);
        let accessible = Accessible::with_class(Rc::new(SocketAccessibleClass(atk_socket.clone())));
        accessible.set_widget(Some(&socket.widget()))?;
        atk_socket.set_parent(Some(&accessible))?;
        Ok(Self(Rc::new(SocketAccessibleInner {
            accessible,
            atk_socket,
            embed: RefCell::new(None),
            embedded_plug_id: RefCell::new(None),
        })))
    }

    pub fn accessible(&self) -> Accessible {
        self.0.accessible.clone()
    }

    pub fn atk_socket(&self) -> Accessible {
        self.0.atk_socket.clone()
    }

    pub fn set_embed_function(&self, function: Option<AccessibleSocketEmbedFunction>) {
        let retired = self.0.embed.replace(function);
        drop(retired);
    }

    /// Without a bridge embed hook nothing is recorded, as in ATK; otherwise the id is stored
    /// before the hook runs.
    pub fn embed(&self, path: &str) {
        let function = self.0.embed.borrow().clone();
        if let Some(function) = function {
            self.0.embedded_plug_id.replace(Some(path.to_owned()));
            function(&self.0.atk_socket, path);
        }
    }

    pub fn embedded_plug_id(&self) -> Option<String> {
        self.0.embedded_plug_id.borrow().clone()
    }

    pub fn is_occupied(&self) -> bool {
        self.0.embedded_plug_id.borrow().is_some()
    }
}
